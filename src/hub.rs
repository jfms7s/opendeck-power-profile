//! The plugin's state hub: owns the D-Bus client, what the plugin knows about
//! the active profile, and the watch loop that keeps it in sync. Which
//! instances are on screen is the renderer's business (`instances.rs`).
//! `action.rs` only translates OpenDeck events into calls on this.
//!
//! The watch loop is the only thing that renders a profile change, whether
//! the change came from this plugin or from outside, so the two can never
//! disagree. Dial requests never render; they only ask the provider.

use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use thiserror::Error;
use zbus::Connection;

use crate::decision::{
    Available, Conditions, Profile, ProfileState, Request, Snapshot, state_for_profile, target_for,
};
use crate::power_profiles::{PowerProfilesClient, PowerProfilesError, ProfileUpdate};

/// Shows every change in what the dial displays, in order (the hub awaits
/// each render). Knows nothing the hub doesn't: which instances are on
/// screen is the renderer's business. The production renderer draws to
/// OpenDeck; tests record what would have been shown.
#[async_trait]
pub trait Renderer: Send + Sync + 'static {
    async fn render(&self, snapshot: &Snapshot);
}

/// Told about every change the touch strip shows, with what it showed
/// before. Knows nothing about instances or drawing; the cooling sync is one.
/// Runs on the watch loop, so it must not block or await: hand slow work to
/// a task of its own.
pub trait ProfileObserver: Send + Sync + 'static {
    fn changed(&self, previous: &Snapshot, current: &Snapshot);
}

/// Opens a fresh bus connection for each (re)connect attempt.
pub type Connector = Arc<dyn Fn() -> BoxFuture<'static, zbus::Result<Connection>> + Send + Sync>;

#[derive(Debug, Clone, Copy)]
pub struct HubConfig {
    /// How long to wait before reconnecting after a failed connect or a lost provider.
    pub retry_interval: Duration,
    /// How long an unconfirmed request keeps counting as the base the next
    /// rotation steps from. A provider that accepts a Set but never announces
    /// it would otherwise leave the dial stepping from a profile that isn't
    /// active. Keep it well above the provider's confirmation round trip.
    pub pending_ttl: Duration,
}

#[derive(Debug, Error)]
pub enum RequestError {
    #[error("no power profiles provider is connected")]
    NotConnected,
    #[error(transparent)]
    Dbus(#[from] PowerProfilesError),
}

/// What the dial shows, plus the profiles it asked for that the provider has
/// not confirmed yet. Pure bookkeeping: every method takes the time it acts
/// at, so the rules are unit-tested without a bus or a clock.
struct View {
    /// The last state the provider confirmed - what is rendered.
    confirmed: ProfileState,
    /// The provider's holds and degradation, rendered beside `confirmed`.
    /// Display only: the stepping rules never look at it.
    conditions: Conditions,
    /// The profiles the provider offers, read once per connection. Rotations
    /// clamp at the ones it doesn't.
    available: Available,
    /// Requested but unconfirmed profiles, oldest first, each with when it
    /// was requested. Rotations step from the newest one still younger than
    /// the TTL, so detents inside one D-Bus round trip each move a profile,
    /// and a reversal steps from the last request rather than from whatever
    /// the provider has confirmed so far. A confirmation of an in-flight
    /// profile drops it and everything requested before it; any other
    /// confirmation (an external change, Unknown, Unavailable) drops them
    /// all; a failed request drops only itself.
    in_flight: VecDeque<(Profile, Instant)>,
    ttl: Duration,
}

impl View {
    fn new(ttl: Duration) -> Self {
        Self {
            confirmed: ProfileState::Unavailable,
            conditions: Conditions::default(),
            available: Available::ALL,
            in_flight: VecDeque::new(),
            ttl,
        }
    }

    /// The state the next rotation steps from: the newest request younger
    /// than the TTL, else the confirmed state.
    fn base(&self, now: Instant) -> ProfileState {
        self.in_flight
            .back()
            .filter(|(_, at)| now.saturating_duration_since(*at) < self.ttl)
            .map_or(self.confirmed, |(profile, _)| ProfileState::Known(*profile))
    }

    /// Records that `target` was just requested, forgetting requests past
    /// the TTL so a provider that never confirms can't grow the list.
    fn requested(&mut self, target: Profile, now: Instant) {
        self.in_flight
            .retain(|(_, at)| now.saturating_duration_since(*at) < self.ttl);
        self.in_flight.push_back((target, now));
    }

    /// Forgets the newest request if it is `target`, whose Set failed.
    /// Requests never overlap (openaction runs handlers one at a time), so
    /// the failing one is the newest unless a confirmation already dropped it.
    fn failed(&mut self, target: Profile) {
        if self.in_flight.back().is_some_and(|(p, _)| *p == target) {
            self.in_flight.pop_back();
        }
    }

    /// Records a state the provider confirmed; returns whether it differs
    /// from what was confirmed before (whether to render).
    fn confirm(&mut self, state: ProfileState) -> bool {
        let acknowledged = match state {
            ProfileState::Known(profile) => self.in_flight.iter().position(|(p, _)| *p == profile),
            ProfileState::Unknown | ProfileState::Unavailable => None,
        };
        match acknowledged {
            Some(index) => drop(self.in_flight.drain(..=index)),
            None => self.in_flight.clear(),
        }
        let changed = self.confirmed != state;
        self.confirmed = state;
        changed
    }

    /// Records the provider's holds and degradation; returns whether they
    /// differ from before (whether to render).
    fn set_conditions(&mut self, conditions: Conditions) -> bool {
        let changed = self.conditions != conditions;
        self.conditions = conditions;
        changed
    }

    /// Records which profiles the provider offers; returns whether that
    /// differs from before (whether to render).
    fn set_available(&mut self, available: Available) -> bool {
        let changed = self.available != available;
        self.available = available;
        changed
    }

    /// What the touch strip shows.
    fn snapshot(&self) -> Snapshot {
        Snapshot {
            state: self.confirmed,
            conditions: self.conditions.clone(),
            available: self.available,
        }
    }
}

struct Inner {
    renderer: Arc<dyn Renderer>,
    observers: Vec<Arc<dyn ProfileObserver>>,
    config: HubConfig,
    // Plain mutexes: none of them is ever held across an `.await`.
    client: Mutex<Option<PowerProfilesClient>>,
    view: Mutex<View>,
}

#[derive(Clone)]
pub struct ProfileHub {
    inner: Arc<Inner>,
}

/// Why one connected session of the watch loop ended.
enum SessionEnd {
    /// No provider could be reached at all.
    NoProvider(PowerProfilesError),
    /// A provider was connected, then lost.
    Lost(String),
}

impl fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionEnd::NoProvider(e) => write!(f, "no power profiles provider reachable: {e}"),
            SessionEnd::Lost(reason) => write!(f, "power profiles provider lost: {reason}"),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // Nothing panics while holding these locks, but if something ever did,
    // the data is still consistent enough to keep the dial working.
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl ProfileHub {
    pub fn new(
        renderer: Arc<dyn Renderer>,
        observers: Vec<Arc<dyn ProfileObserver>>,
        config: HubConfig,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                renderer,
                observers,
                config,
                client: Mutex::new(None),
                view: Mutex::new(View::new(config.pending_ttl)),
            }),
        }
    }

    /// What the dial shows now: what to draw an instance that just appeared with.
    pub fn snapshot(&self) -> Snapshot {
        lock(&self.inner.view).snapshot()
    }

    /// Records a state the provider confirmed and renders it - unless it is
    /// what the dial already shows.
    async fn confirm(&self, state: ProfileState) {
        self.apply(Some(state), None, None).await;
    }

    /// Records the provider's holds and degradation and renders them, unless
    /// they are what the instances already show.
    async fn confirm_conditions(&self, conditions: Conditions) {
        self.apply(None, Some(conditions), None).await;
    }

    /// Records whichever of the three is given and renders once if any
    /// changed what the strip shows.
    async fn apply(
        &self,
        state: Option<ProfileState>,
        conditions: Option<Conditions>,
        available: Option<Available>,
    ) {
        let (previous, snapshot) = {
            let mut view = lock(&self.inner.view);
            let previous = view.snapshot();
            // Availability first, so a render shows the new state with it.
            let available_changed =
                available.is_some_and(|available| view.set_available(available));
            let state_changed = state.is_some_and(|state| view.confirm(state));
            let conditions_changed =
                conditions.is_some_and(|conditions| view.set_conditions(conditions));
            if !state_changed && !conditions_changed && !available_changed {
                return;
            }
            (previous, view.snapshot())
        };
        for observer in &self.inner.observers {
            observer.changed(&previous, &snapshot);
        }
        self.inner.renderer.render(&snapshot).await;
    }

    fn set_client(&self, client: Option<PowerProfilesClient>) {
        *lock(&self.inner.client) = client;
    }

    /// Asks the provider for the profile a dial gesture means. Never renders:
    /// the watch loop does that once the provider confirms the change.
    pub async fn request(&self, request: Request) -> Result<(), RequestError> {
        // Clone the client out so no lock is held across the D-Bus call.
        let client = lock(&self.inner.client)
            .clone()
            .ok_or(RequestError::NotConnected)?;
        let target = {
            let mut view = lock(&self.inner.view);
            let now = Instant::now();
            let Some(target) = target_for(view.base(now), request, view.available) else {
                return Ok(()); // clamped, a zero-tick rotation, or not offered
            };
            view.requested(target, now);
            target
        };
        if let Err(e) = client.set_active_profile(target).await {
            lock(&self.inner.view).failed(target);
            return Err(e.into());
        }
        Ok(())
    }

    /// Runs forever: connects to the provider, renders its profile, follows
    /// its changes, and on losing it renders "Unavailable" and reconnects -
    /// at once the first time (a restart is usually over by then, or the
    /// attempt D-Bus-activates the provider), then every `retry_interval`.
    /// `connector` opens the bus connection (the system bus in production).
    pub async fn run(self, connector: Connector) {
        let retry_interval = self.inner.config.retry_interval;
        let mut was_unreachable = false;
        // When the last reconnect skipped the wait. At most one skip per
        // `retry_interval`, so a provider that drops every session at once
        // can't make this spin.
        let mut last_immediate: Option<Instant> = None;
        loop {
            let end = self.session(&connector).await;
            let lost = matches!(end, SessionEnd::Lost(_));
            match end {
                end @ SessionEnd::NoProvider(_) if was_unreachable => log::debug!("{end}"),
                end @ SessionEnd::NoProvider(_) => {
                    log::warn!(
                        "{end}; retrying every {:?}",
                        self.inner.config.retry_interval
                    );
                    was_unreachable = true;
                }
                end @ SessionEnd::Lost(_) => {
                    log::warn!("{end}; reconnecting");
                    was_unreachable = false;
                }
            }
            self.set_client(None);
            // Holds and the profile list belong to the provider that is gone.
            self.apply(
                Some(ProfileState::Unavailable),
                Some(Conditions::default()),
                Some(Available::ALL),
            )
            .await;
            let now = Instant::now();
            let retry_at_once =
                lost && last_immediate.is_none_or(|at| now.duration_since(at) >= retry_interval);
            if retry_at_once {
                last_immediate = Some(now);
            } else {
                tokio::time::sleep(retry_interval).await;
            }
        }
    }

    /// Runs the watch loop forever, restarting it if it ever panics (`run`
    /// itself never returns). A restart first resets what the dead loop left
    /// behind - its client, the in-flight requests, the provider's conditions
    /// and profile list - and renders "Unavailable", as a lost provider does.
    pub async fn run_supervised(self, connector: Connector) {
        loop {
            let watcher = tokio::spawn(self.clone().run(connector.clone()));
            if let Err(e) = watcher.await {
                log::error!("power profile watcher stopped ({e}); restarting it");
            }
            self.set_client(None);
            // Confirming Unavailable also drops every in-flight request.
            self.apply(
                Some(ProfileState::Unavailable),
                Some(Conditions::default()),
                Some(Available::ALL),
            )
            .await;
            tokio::time::sleep(self.inner.config.retry_interval).await;
        }
    }

    /// One connect-and-follow cycle; returns when the provider is unreachable or lost.
    async fn session(&self, connector: &Connector) -> SessionEnd {
        let connected = async {
            let connection = connector().await?;
            PowerProfilesClient::connect(&connection).await
        };
        let client = match connected.await {
            Ok(client) => client,
            Err(e) => return SessionEnd::NoProvider(e),
        };
        log::info!("connected to {}", client.bus_name());
        self.follow(&client).await
    }

    /// Re-reads everything the strip shows - the active profile, the
    /// conditions and the offered profiles - and renders it.
    async fn resync(&self, client: &PowerProfilesClient) -> Result<(), PowerProfilesError> {
        let name = client.active_profile().await?;
        let conditions = client.conditions().await;
        let available = client.available().await;
        self.apply(
            Some(state_for_profile(&name)),
            Some(conditions),
            Some(available),
        )
        .await;
        Ok(())
    }

    /// Seeds the display from `client` and follows it until it goes away.
    /// A failure before the session is live (subscribing or the seed read)
    /// means no usable provider; anything after that is a loss.
    async fn follow(&self, client: &PowerProfilesClient) -> SessionEnd {
        // Subscribe before the seed read, so a change between the two is not missed.
        let subscribed = async {
            let owner_changes = client.owner_changes().await?;
            let profile_changes = client.profile_changes().await?;
            Ok::<_, PowerProfilesError>((owner_changes, profile_changes))
        };
        let (owner_changes, profile_changes) = match subscribed.await {
            Ok(streams) => streams,
            Err(e) => return SessionEnd::NoProvider(e),
        };
        let (mut owner_changes, mut profile_changes) =
            (Box::pin(owner_changes), Box::pin(profile_changes));
        // The client goes in before the seed render, so a detent during that
        // render's OpenDeck round trip steps from what is confirmed (nothing,
        // from Unavailable) instead of being refused with an alert.
        self.set_client(Some(client.clone()));
        if let Err(e) = self.resync(client).await {
            return SessionEnd::NoProvider(e);
        }

        loop {
            let handled = tokio::select! {
                owner = owner_changes.next() => self.on_owner_change(client, owner).await,
                update = profile_changes.next() => self.on_profile_update(client, update).await,
            };
            if let Err(end) = handled {
                return end;
            }
        }
    }

    /// Handles one name-owner change (`None`: the stream ended); an `Err`
    /// ends the session.
    async fn on_owner_change(
        &self,
        client: &PowerProfilesClient,
        owner: Option<bool>,
    ) -> Result<(), SessionEnd> {
        match owner {
            // Another process took the name over: whatever we knew is stale.
            Some(true) => self.resync_or_lose(client).await,
            Some(false) => Err(SessionEnd::Lost("its bus name lost its owner".into())),
            None => Err(SessionEnd::Lost("the name-owner stream ended".into())),
        }
    }

    /// Handles one property change (`None`: the stream ended); an `Err`
    /// ends the session.
    async fn on_profile_update(
        &self,
        client: &PowerProfilesClient,
        update: Option<ProfileUpdate>,
    ) -> Result<(), SessionEnd> {
        let Some(update) = update else {
            return Err(SessionEnd::Lost(
                "the PropertiesChanged stream ended".into(),
            ));
        };
        match update {
            ProfileUpdate::Changed(name) => self.confirm(state_for_profile(&name)).await,
            ProfileUpdate::Invalidated => return self.resync_or_lose(client).await,
            ProfileUpdate::Holds(holds) => {
                let degraded = lock(&self.inner.view).conditions.degraded.clone();
                self.confirm_conditions(Conditions { holds, degraded })
                    .await;
            }
            ProfileUpdate::Degraded(degraded) => {
                let holds = lock(&self.inner.view).conditions.holds.clone();
                self.confirm_conditions(Conditions { holds, degraded })
                    .await;
            }
            ProfileUpdate::ConditionsInvalidated => {
                self.confirm_conditions(client.conditions().await).await;
            }
        }
        Ok(())
    }

    /// Re-reads the provider mid-session, where a failed read is a loss.
    async fn resync_or_lose(&self, client: &PowerProfilesClient) -> Result<(), SessionEnd> {
        self.resync(client)
            .await
            .map_err(|e| SessionEnd::Lost(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Profile::*;

    const TTL: Duration = Duration::from_secs(3);

    fn known_view(profile: Profile) -> View {
        let mut view = View::new(TTL);
        view.confirm(ProfileState::Known(profile));
        view
    }

    /// Steps the way `ProfileHub::request` does, returning the target.
    fn step(view: &mut View, ticks: i16, now: Instant) -> Profile {
        let target = target_for(view.base(now), Request::Step(ticks), Available::ALL).unwrap();
        view.requested(target, now);
        target
    }

    #[test]
    fn a_reversal_after_a_partial_confirmation_steps_from_the_last_request() {
        let now = Instant::now();
        let mut view = known_view(PowerSaver);
        assert_eq!(step(&mut view, 1, now), Balanced);
        assert_eq!(step(&mut view, 1, now), Performance);
        view.confirm(ProfileState::Known(Balanced));
        assert_eq!(view.base(now), ProfileState::Known(Performance));
        assert_eq!(step(&mut view, -1, now), Balanced);
    }

    #[test]
    fn in_order_confirmations_empty_the_list() {
        let now = Instant::now();
        let mut view = known_view(PowerSaver);
        step(&mut view, 1, now);
        step(&mut view, 1, now);
        step(&mut view, -1, now);
        for profile in [Balanced, Performance, Balanced] {
            view.confirm(ProfileState::Known(profile));
        }
        assert!(view.in_flight.is_empty());
        assert_eq!(view.base(now), ProfileState::Known(Balanced));
    }

    #[test]
    fn a_confirmation_not_in_the_list_clears_it() {
        for external in [
            ProfileState::Known(PowerSaver),
            ProfileState::Unknown,
            ProfileState::Unavailable,
        ] {
            let now = Instant::now();
            let mut view = known_view(Balanced);
            step(&mut view, 1, now);
            view.confirm(external);
            assert!(view.in_flight.is_empty(), "{external:?}");
            assert_eq!(view.base(now), external);
        }
    }

    #[test]
    fn a_failed_newest_request_pops_only_itself() {
        let now = Instant::now();
        let mut view = known_view(PowerSaver);
        step(&mut view, 1, now);
        let newest = step(&mut view, 1, now);
        view.failed(newest);
        assert_eq!(view.in_flight.len(), 1);
        assert_eq!(view.base(now), ProfileState::Known(Balanced));
        // A target that is not the newest (already confirmed away) is left alone.
        view.failed(Performance);
        assert_eq!(view.in_flight.len(), 1);
    }

    #[test]
    fn a_request_older_than_the_ttl_is_not_the_base() {
        let then = Instant::now();
        let mut view = known_view(PowerSaver);
        step(&mut view, 1, then);
        assert_eq!(
            view.base(then + TTL - Duration::from_millis(1)),
            ProfileState::Known(Balanced)
        );
        assert_eq!(view.base(then + TTL), ProfileState::Known(PowerSaver));
        // The next request steps from the confirmed state and drops the stale one.
        assert_eq!(step(&mut view, 1, then + TTL), Balanced);
        assert_eq!(view.in_flight.len(), 1);
    }

    #[test]
    fn conditions_never_touch_the_stepping_base() {
        let now = Instant::now();
        let mut view = known_view(Balanced);
        step(&mut view, 1, now);
        let held = Conditions {
            holds: vec![crate::decision::Hold::default()],
            degraded: String::new(),
        };
        assert!(view.set_conditions(held.clone()));
        assert!(!view.set_conditions(held));
        assert_eq!(view.base(now), ProfileState::Known(Performance));
        assert_eq!(view.in_flight.len(), 1);
    }

    #[test]
    fn confirm_reports_whether_the_state_changed() {
        let mut view = known_view(Balanced);
        assert!(!view.confirm(ProfileState::Known(Balanced)));
        assert!(view.confirm(ProfileState::Known(Performance)));
    }
}
