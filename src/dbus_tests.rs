//! End-to-end tests of the hub's watch loop and dial requests against a fake
//! `PowerProfiles` provider on a private bus (see `test_support`). They need
//! `dbus-daemon` installed, nothing else - no system bus, no OpenDeck, and the
//! machine's real power profile is never touched.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::task::JoinHandle;

use crate::action::PowerProfileAction;

use crate::cooling::{CoolingSync, OpenLinkHub};
use crate::decision::{LONG_PRESS, Profile, ProfileState, Request};
use crate::hub::{Connector, HubConfig, ProfileHub, ProfileObserver, RequestError};
use crate::instances::Instances;
use crate::telemetry::Telemetry;
use crate::test_support::{
    Drawn, FakeOpenLinkHub, FakeProvider, FakeTile, PrivateBus, Rendered, panic_once_renderer,
    recording_renderer,
};

const RETRY: Duration = Duration::from_millis(100);
/// The production value: every test here confirms well within it.
const PENDING_TTL: Duration = Duration::from_secs(3);
/// Generous bound for anything event-driven.
const WITHIN: Duration = Duration::from_secs(3);

struct Running {
    hub: ProfileHub,
    instances: Arc<Instances>,
    rendered: Rendered,
    task: JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    /// Waits for the strip to show `profile`.
    async fn shows(&mut self, profile: Profile) {
        self.rendered.expect(known(profile), WITHIN).await;
    }

    /// Waits for the strip to show the provider as unavailable.
    async fn shows_unavailable(&mut self) {
        self.rendered
            .expect(ProfileState::Unavailable, WITHIN)
            .await;
    }
}

/// A private bus, a fake provider on `profile` and a hub with one dial,
/// once the dial shows `profile`. Bind all three in this order, so the hub
/// drops first and the bus last.
async fn connected(profile: Profile) -> (PrivateBus, FakeProvider, Running) {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, profile.dbus_name()).await;
    let mut running = start_hub(&bus, &["dial"]);
    running.shows(profile).await;
    (bus, provider, running)
}

/// Like [`connected`] on Balanced, but GameMode holds Balanced from before
/// the hub connected, and the dial shows the hold.
async fn held_by_gamemode() -> (PrivateBus, FakeProvider, Running) {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "balanced").await;
    provider.preset_holds(&[("gamemode", "balanced")]);
    let mut running = start_hub(&bus, &["dial"]);
    running
        .rendered
        .expect_status("Held by gamemode", WITHIN)
        .await;
    (bus, provider, running)
}

/// Steps up once and checks the provider's error comes back.
async fn assert_a_step_fails(hub: &ProfileHub) {
    let result = hub.request(Request::Step(1)).await;
    assert!(matches!(result, Err(RequestError::Dbus(_))), "{result:?}");
}

fn start_hub(bus: &PrivateBus, instances: &[&str]) -> Running {
    start_hub_with(bus.connector(), instances)
}

fn start_hub_with(connector: Connector, instances: &[&str]) -> Running {
    start_hub_observed(connector, instances, Vec::new())
}

fn start_hub_observed(
    connector: Connector,
    instances: &[&str],
    observers: Vec<Arc<dyn ProfileObserver>>,
) -> Running {
    start_hub_configured(
        connector,
        instances,
        observers,
        HubConfig {
            retry_interval: RETRY,
            pending_ttl: PENDING_TTL,
        },
    )
}

fn start_hub_configured(
    connector: Connector,
    instances: &[&str],
    observers: Vec<Arc<dyn ProfileObserver>>,
    config: HubConfig,
) -> Running {
    // Hub warnings show up in a failing test's captured output.
    crate::test_support::init_test_logging();
    let tracked = Arc::new(Instances::default());
    for id in instances {
        tracked.track(id);
    }
    let (renderer, rendered) = recording_renderer(tracked.clone());
    let hub = ProfileHub::new(renderer, observers, config);
    let task = tokio::spawn(hub.clone().run(connector));
    Running {
        hub,
        instances: tracked,
        rendered,
        task,
    }
}

const fn known(profile: Profile) -> ProfileState {
    ProfileState::Known(profile)
}

/// The harness's own bus: an owner-only directory with a random name,
/// removed with the bus.
#[test]
fn the_private_bus_lives_in_an_owner_only_dir_removed_on_drop() {
    use std::os::unix::fs::PermissionsExt;

    let bus = PrivateBus::start();
    let dir = bus.dir().to_path_buf();
    let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700, "{}", dir.display());
    assert!(dir.join("bus.conf").is_file());
    drop(bus);
    assert!(!dir.exists(), "{} left behind", dir.display());
}

#[tokio::test]
async fn renders_the_providers_profile_on_connect() {
    let (_bus, _provider, _running) = connected(Profile::Balanced).await;
}

#[tokio::test]
async fn unrecognised_profile_names_render_as_unknown() {
    let bus = PrivateBus::start();
    let _provider = FakeProvider::start(&bus, "eco").await;
    let mut running = start_hub(&bus, &["dial"]);
    running.rendered.expect(ProfileState::Unknown, WITHIN).await;
}

#[tokio::test]
async fn renders_external_changes() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.change_externally("performance").await;
    running
        .rendered
        .expect_settled(known(Profile::Performance), WITHIN)
        .await;
}

/// A provider that dies after connect must be noticed (the owner-loss
/// path). The uncached proxy is guarded by
/// `resyncs_on_name_takeover_without_loss`.
#[tokio::test]
async fn renders_unavailable_when_the_provider_goes_away() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.stop().await;
    running.shows_unavailable().await;
}

/// Another process taking the bus name over (without the name ever being
/// free, and without announcing anything) must be picked up by re-reading
/// the profile. Guards the uncached proxy: with zbus's property
/// cache the re-read would answer the old provider's value.
#[tokio::test]
async fn resyncs_on_name_takeover_without_loss() {
    let bus = PrivateBus::start();
    let _first = FakeProvider::start(&bus, "power-saver").await;
    let mut running = start_hub(&bus, &["dial"]);
    running.shows(Profile::PowerSaver).await;

    let _second = FakeProvider::start(&bus, "performance").await;
    running.shows(Profile::Performance).await;
}

/// A provider that only invalidates `ActiveProfile` (no value) must make the
/// hub read it.
#[tokio::test]
async fn re_reads_when_the_provider_invalidates_the_profile() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.change_by_invalidation("performance").await;
    running.shows(Profile::Performance).await;
}

/// An `ActiveProfile` announced as a non-string is treated as an
/// invalidation: the hub reads the real value.
#[tokio::test]
async fn re_reads_when_the_provider_announces_a_non_string_profile() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider
        .change_with_a_malformed_announcement("power-saver")
        .await;
    running.shows(Profile::PowerSaver).await;
}

/// A provider restart (package update, `systemctl restart`) with a different
/// profile must not leave the dial showing - and stepping from - the old one.
#[tokio::test]
async fn resyncs_when_the_provider_restarts_with_a_different_profile() {
    let (bus, provider, mut running) = connected(Profile::PowerSaver).await;

    provider.stop().await;
    let restarted = FakeProvider::start(&bus, "performance").await;
    running.shows(Profile::Performance).await;

    // Clockwise from Performance is clamped: nothing may be requested.
    // Stepping from the stale Power Saver would *lower* it to Balanced.
    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(restarted.profile(), "performance");
}

/// After losing the provider the hub reconnects at once, without waiting a
/// retry interval first, so a restart that is already over (or a provider
/// D-Bus activates again) costs no wait.
#[tokio::test]
async fn reconnects_at_once_after_losing_the_provider() {
    // Long enough that waiting it out is unmistakable.
    const SLOW_RETRY: Duration = Duration::from_secs(2);
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "balanced").await;
    // Hold the reconnect (the second connect) until the new provider is up,
    // so the test doesn't race the hub's first attempt against its start.
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    let connects = Arc::new(AtomicUsize::new(0));
    let connector: Connector = {
        let inner = bus.connector();
        let gate = gate.clone();
        let connects = connects.clone();
        Arc::new(move || {
            let inner = inner.clone();
            let gate = gate.clone();
            let attempt = connects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if attempt == 1 {
                    gate.acquire().await.unwrap().forget();
                }
                inner().await
            })
        })
    };
    let mut running = start_hub_configured(
        connector,
        &["dial"],
        Vec::new(),
        HubConfig {
            retry_interval: SLOW_RETRY,
            pending_ttl: PENDING_TTL,
        },
    );
    running.shows(Profile::Balanced).await;

    provider.stop().await;
    running.shows_unavailable().await;
    let _restarted = FakeProvider::start(&bus, "performance").await;
    gate.add_permits(1);
    running
        .rendered
        .expect(known(Profile::Performance), SLOW_RETRY / 2)
        .await;
}

/// The provider starting after OpenDeck (or coming back after an outage)
/// must be picked up by the next attempt: counted in connect attempts, not
/// time. At most one attempt can already be in flight when the provider is
/// up (and fail); the one after it must succeed. `WITHIN` only stops a hung
/// hub from hanging the test.
#[tokio::test]
async fn recovers_within_a_retry_interval_when_the_provider_starts_late() {
    let bus = PrivateBus::start();
    let attempts = Arc::new(AtomicUsize::new(0));
    let (tx, mut seen) = tokio::sync::mpsc::unbounded_channel();
    let connector: Connector = {
        let inner = bus.connector();
        let attempts = attempts.clone();
        Arc::new(move || {
            let inner = inner.clone();
            attempts.fetch_add(1, Ordering::SeqCst);
            let _ = tx.send(());
            Box::pin(async move { inner().await })
        })
    };
    let mut running = start_hub_with(connector, &["dial"]);
    // Two attempts without a provider: the hub retries on its interval.
    for _ in 0..2 {
        tokio::time::timeout(WITHIN, seen.recv())
            .await
            .expect("hub stopped retrying")
            .unwrap();
    }

    let _provider = FakeProvider::start(&bus, "balanced").await;
    let before = attempts.load(Ordering::SeqCst);
    running
        .rendered
        .expect(known(Profile::Balanced), WITHIN)
        .await;
    let after = attempts.load(Ordering::SeqCst);
    assert!(
        after <= before + 1,
        "{before} attempts when the provider was up, {after} when it showed"
    );
}

/// A bus that can't be reached at all (no system bus yet) is retried once
/// per retry interval - not in a tight loop - and requests are refused.
#[tokio::test]
async fn an_unreachable_bus_is_retried_every_retry_interval() {
    let connects = Arc::new(AtomicUsize::new(0));
    let connector: Connector = {
        let connects = connects.clone();
        Arc::new(move || {
            connects.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Err(zbus::Error::Address("no bus here".into())) })
        })
    };
    let running = start_hub_with(connector, &["dial"]);
    // Attempts at 0, RETRY and 2 * RETRY.
    tokio::time::sleep(RETRY * 5 / 2).await;
    let attempts = connects.load(Ordering::SeqCst);
    assert!((2..=4).contains(&attempts), "{attempts} connect attempts");
    assert!(matches!(
        running.hub.request(Request::Reset).await,
        Err(RequestError::NotConnected)
    ));
}

/// A `PropertiesChanged` for another interface, or one that can't be
/// parsed, changes nothing and doesn't end the session: the next real
/// change is the next thing rendered.
#[tokio::test]
async fn unusable_property_signals_are_skipped() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.send_unusable_property_signals("performance").await;
    provider.change_externally("power-saver").await;
    let (_, next) = running.rendered.next(WITHIN).await;
    assert_eq!(next.state, known(Profile::PowerSaver));
}

/// Two detents before the provider confirms the first one must still move
/// two profiles, not collapse into one.
#[tokio::test]
async fn quick_consecutive_detents_each_take_a_step() {
    let (_bus, provider, mut running) = connected(Profile::PowerSaver).await;

    provider.delay_signals_by(Duration::from_millis(500));
    running.hub.request(Request::Step(1)).await.unwrap();
    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "performance");
    running
        .rendered
        .expect_settled(known(Profile::Performance), WITHIN)
        .await;
}

/// Two key presses before the provider confirms the first one cycle twice
/// from the pending profile: Performance wraps to Power Saver, then Balanced.
#[tokio::test]
async fn quick_presses_cycle_from_the_pending_profile() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "performance").await;
    let mut running = start_hub(&bus, &["key"]);
    running.shows(Profile::Performance).await;

    provider.delay_signals_by(Duration::from_millis(500));
    running.hub.request(Request::Cycle).await.unwrap();
    running.hub.request(Request::Cycle).await.unwrap();
    assert_eq!(provider.profile(), "balanced");
    running
        .rendered
        .expect_settled(known(Profile::Balanced), WITHIN)
        .await;
}

/// Forward, forward, back - with the first step confirmed before the reversal
/// but the second not yet - must land one below the *last request*
/// (Performance - 1 = Balanced), not one below the confirmed profile.
#[tokio::test]
async fn a_quick_reversal_steps_from_the_last_request() {
    let (_bus, provider, mut running) = connected(Profile::PowerSaver).await;

    provider.delay_signals_by(Duration::from_millis(300));
    let start = tokio::time::Instant::now();
    running.hub.request(Request::Step(1)).await.unwrap();
    tokio::time::sleep_until(start + Duration::from_millis(200)).await;
    running.hub.request(Request::Step(1)).await.unwrap();
    // Balanced (announced at ~300 ms) is confirmed; Performance (~500 ms) is not.
    running.shows(Profile::Balanced).await;
    tokio::time::sleep_until(start + Duration::from_millis(350)).await;
    running.hub.request(Request::Step(-1)).await.unwrap();
    assert_eq!(provider.profile(), "balanced");

    running.shows(Profile::Performance).await;
    running.shows(Profile::Balanced).await;
    running
        .rendered
        .expect_quiet(Duration::from_millis(500))
        .await;
}

#[tokio::test]
async fn requests_without_a_provider_are_refused() {
    let bus = PrivateBus::start();
    let running = start_hub(&bus, &["dial"]);
    tokio::time::sleep(RETRY * 2).await;
    for request in [Request::Step(1), Request::Reset] {
        assert!(matches!(
            running.hub.request(request).await,
            Err(RequestError::NotConnected)
        ));
    }
}

/// After a loss the hub must drop the dead client, so a detent is refused
/// (and alerts) rather than quietly doing nothing.
#[tokio::test]
async fn requests_after_losing_the_provider_are_refused() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.stop().await;
    running.shows_unavailable().await;
    for request in [Request::Step(1), Request::Reset] {
        assert!(matches!(
            running.hub.request(request).await,
            Err(RequestError::NotConnected)
        ));
    }
}

#[tokio::test]
async fn a_rejected_set_is_reported_and_changes_nothing() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.reject_sets();
    assert_a_step_fails(&running.hub).await;
    assert_eq!(provider.profile(), "balanced");
    running
        .rendered
        .expect_quiet(Duration::from_millis(300))
        .await;
}

/// A rejected Set must not stay the stepping base: the next rotation steps
/// from the confirmed profile, not from the profile that was never set.
#[tokio::test]
async fn a_failed_set_clears_the_pending_profile() {
    let (_bus, provider, running) = connected(Profile::Balanced).await;

    provider.reject_sets();
    assert_a_step_fails(&running.hub).await;
    provider.accept_sets();
    running.hub.request(Request::Step(-1)).await.unwrap();
    // Stepping down from the failed Performance would land on Balanced.
    assert_eq!(provider.profile(), "power-saver");
}

/// An external change while a request is still unconfirmed replaces the
/// stepping base: the next rotation steps from what the provider now says.
#[tokio::test]
async fn an_external_change_after_a_request_resets_the_base() {
    let (_bus, provider, mut running) = connected(Profile::PowerSaver).await;

    // Keep the request for Balanced unconfirmed while the external change lands.
    provider.delay_signals_by(WITHIN);
    running.hub.request(Request::Step(1)).await.unwrap();
    provider.change_externally("performance").await;
    running.shows(Profile::Performance).await;

    running.hub.request(Request::Step(-1)).await.unwrap();
    // Stepping down from the stale in-flight Balanced would land on Power Saver.
    assert_eq!(provider.profile(), "balanced");
}

/// A provider without `performance` (power-profiles-daemon on hardware
/// without a platform-profile driver): the dial clamps at Balanced and the
/// bolt hint dims, instead of sending a Set the provider rejects.
#[tokio::test]
async fn a_profile_the_provider_does_not_list_is_never_requested() {
    let bus = PrivateBus::start();
    let provider =
        FakeProvider::start_with_profiles(&bus, "balanced", &["power-saver", "balanced"]).await;
    let mut running = start_hub(&bus, &["dial"]);
    running
        .rendered
        .expect_where("Balanced without Performance", WITHIN, |s| {
            s.state == known(Profile::Balanced) && !s.available.contains(Profile::Performance)
        })
        .await;

    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "balanced");
    running.hub.request(Request::Step(-1)).await.unwrap();
    assert_eq!(provider.profile(), "power-saver");
}

/// A `Profiles` list naming none of the three is ignored: all three stay
/// reachable.
#[tokio::test]
async fn a_profiles_list_without_any_known_profile_offers_all_three() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start_with_profiles(&bus, "balanced", &["eco"]).await;
    let mut running = start_hub(&bus, &["dial"]);
    running.shows(Profile::Balanced).await;

    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "performance");
}

/// An unreadable `Profiles` (an older provider) offers all three, as before
/// the plugin read the list.
#[tokio::test]
async fn an_unreadable_profiles_list_offers_all_three() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "balanced").await;
    provider.fail_profiles_reads();
    let mut running = start_hub(&bus, &["dial"]);
    running.shows(Profile::Balanced).await;

    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "performance");
}

#[tokio::test]
async fn pressing_resets_to_balanced() {
    let (_bus, provider, mut running) = connected(Profile::Performance).await;

    running.hub.request(Request::Reset).await.unwrap();
    assert_eq!(provider.profile(), "balanced");
    running
        .rendered
        .expect_settled(known(Profile::Balanced), WITHIN)
        .await;
}

/// The action, on the hub `running` drives, with no temperature reading.
fn action_on(running: &Running) -> PowerProfileAction {
    PowerProfileAction::new(
        running.hub.clone(),
        running.instances.clone(),
        Arc::new(Telemetry::default()),
    )
}

/// On a key, a press cycles and a long press resets to Balanced; none of
/// it alerts.
/// A key named "key" on a hub connected at Balanced, and the moment it goes
/// down. Holds the bus and the hub so they outlive the test's requests.
struct KeyOnHub {
    _bus: PrivateBus,
    _running: Running,
    provider: FakeProvider,
    action: PowerProfileAction,
    key: Arc<FakeTile>,
    down: Instant,
}

async fn key_on_hub() -> KeyOnHub {
    let (bus, provider, running) = connected(Profile::Balanced).await;
    let action = action_on(&running);
    KeyOnHub {
        _bus: bus,
        _running: running,
        provider,
        action,
        key: FakeTile::key("key"),
        down: Instant::now(),
    }
}

impl KeyOnHub {
    /// Releases the key `held` after it went down.
    async fn release_after(&self, held: Duration) {
        self.action
            .released(&*self.key, self.down + held)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_key_press_cycles_and_a_long_press_resets_to_balanced() {
    let k = key_on_hub().await;

    k.action.pressed("key", k.down);
    k.release_after(LONG_PRESS - Duration::from_millis(1)).await;
    assert_eq!(k.provider.profile(), "performance");

    k.action.pressed("key", k.down);
    k.release_after(LONG_PRESS).await;
    assert_eq!(k.provider.profile(), "balanced");
    assert_eq!(k.key.take_drawn(), []);
}

/// A key that disappears while held forgets the key-down, so its release
/// (should one still arrive) counts as a press, however long ago it went down.
#[tokio::test]
async fn a_key_that_disappears_while_held_forgets_the_press() {
    let k = key_on_hub().await;

    k.action.pressed("key", k.down);
    k.action.disappeared("key");
    k.release_after(LONG_PRESS).await;
    assert_eq!(k.provider.profile(), "performance");
}

#[tokio::test]
async fn a_rejected_set_alerts_the_instance() {
    let (_bus, provider, running) = connected(Profile::Balanced).await;
    let action = action_on(&running);
    let dial = FakeTile::dial("dial");

    provider.reject_sets();
    action.request(&*dial, Request::Step(1)).await.unwrap();
    assert_eq!(dial.take_drawn(), [Drawn::Alert]);
    assert_eq!(provider.profile(), "balanced");
}

/// A Set that hangs (the provider stuck in polkit, say) must not hold up
/// noticing that the provider went away.
#[tokio::test]
async fn a_hung_set_does_not_delay_noticing_the_provider_is_gone() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.delay_sets_by(Duration::from_secs(10));
    let hub = running.hub.clone();
    let _hung = tokio::spawn(async move { hub.request(Request::Step(1)).await });
    tokio::time::sleep(Duration::from_millis(100)).await;

    provider.stop().await;
    running
        .rendered
        .expect(ProfileState::Unavailable, Duration::from_secs(1))
        .await;
}

/// A Set that outlasts the connection's method timeout fails like any other
/// failed Set, so the dial gets its alert and the next detent steps from
/// what the provider confirmed rather than from the abandoned target.
#[tokio::test]
async fn a_set_that_outlasts_the_method_timeout_fails() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "balanced").await;
    let mut running = start_hub_with(
        bus.connector_with_timeout(Duration::from_millis(300)),
        &["dial"],
    );
    running.shows(Profile::Balanced).await;

    let stall = Duration::from_secs(2);
    provider.delay_sets_by(stall);
    let stalled_at = tokio::time::Instant::now();
    let result = tokio::time::timeout(
        Duration::from_secs(1),
        running.hub.request(Request::Step(1)),
    )
    .await
    .expect("the Set was not bounded by the method timeout");
    assert!(
        matches!(result, Err(RequestError::Dbus(_))),
        "expected a D-Bus error, got {result:?}"
    );
    assert_eq!(provider.profile(), "balanced");

    // The provider still applies the abandoned Set once its stall ends; the
    // watch loop renders that, and the next detent steps from it.
    provider.delay_sets_by(Duration::ZERO);
    tokio::time::sleep_until(stalled_at + stall).await;
    running.shows(Profile::Performance).await;
    running.hub.request(Request::Step(-1)).await.unwrap();
    assert_eq!(provider.profile(), "balanced");
    running.shows(Profile::Balanced).await;
}

#[tokio::test]
async fn renders_only_to_tracked_instances() {
    let bus = PrivateBus::start();
    let running_hub_instances = ["a", "b"];
    let mut running = start_hub(&bus, &running_hub_instances);
    running.instances.untrack("b");
    let _provider = FakeProvider::start(&bus, "balanced").await;

    let (ids, snapshot) = running.rendered.next(WITHIN).await;
    assert_eq!(snapshot.state, known(Profile::Balanced));
    assert_eq!(ids, vec!["a".to_string()]);
}

#[tokio::test]
async fn an_unchanged_profile_is_not_re_rendered() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.change_externally("balanced").await;
    running
        .rendered
        .expect_quiet(Duration::from_millis(300))
        .await;
}

#[tokio::test]
async fn renders_the_holder_while_a_hold_is_active() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider.set_holds(&[("gamemode", "balanced")]).await;
    running
        .rendered
        .expect_status("Held by gamemode", WITHIN)
        .await;
}

/// Holds announced only as invalidated are read again.
#[tokio::test]
async fn re_reads_the_holds_when_the_provider_invalidates_them() {
    let (_bus, provider, mut running) = connected(Profile::Balanced).await;

    provider
        .change_holds_by_invalidation(&[("gamemode", "balanced")])
        .await;
    running
        .rendered
        .expect_status("Held by gamemode", WITHIN)
        .await;
}

#[tokio::test]
async fn renders_a_hold_that_existed_before_connecting() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "performance").await;
    provider.preset_holds(&[("gamemode", "performance")]);
    let mut running = start_hub(&bus, &["dial"]);
    running
        .rendered
        .expect_where("held Performance", WITHIN, |s| {
            s.state == known(Profile::Performance)
                && crate::format::status_text(s, None) == "Held by gamemode"
        })
        .await;
}

#[tokio::test]
async fn clears_the_holder_when_the_hold_is_released() {
    let (_bus, provider, mut running) = held_by_gamemode().await;

    provider.set_holds(&[]).await;
    let (_, snapshot) = running.rendered.next(WITHIN).await;
    assert_eq!(snapshot.state, known(Profile::Balanced));
    assert!(snapshot.conditions.holds.is_empty(), "{snapshot:?}");
}

#[tokio::test]
async fn a_step_during_a_hold_still_requests_the_next_profile() {
    let (_bus, provider, mut running) = held_by_gamemode().await;

    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "performance");
    // The provider releases the hold on a Set; the line clears.
    assert!(provider.holds().is_empty());
    running
        .rendered
        .expect_where("Performance, no hold", WITHIN, |s| {
            s.state == known(Profile::Performance) && s.conditions.holds.is_empty()
        })
        .await;
}

#[tokio::test]
async fn renders_the_degraded_reason_without_a_hold() {
    let (_bus, provider, mut running) = connected(Profile::Performance).await;

    provider.set_degraded("high-operating-temperature").await;
    running
        .rendered
        .expect_status("Limited: too hot", WITHIN)
        .await;
}

/// A provider without `ActiveProfileHolds`/`PerformanceDegraded` (or one
/// whose reads fail) still shows its profile, with no status line.
#[tokio::test]
async fn failing_condition_reads_never_break_the_profile_display() {
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "power-saver").await;
    provider.fail_condition_reads();
    provider.preset_holds(&[("gamemode", "power-saver")]);
    let mut running = start_hub(&bus, &["dial"]);
    running
        .rendered
        .expect_where("plain Power Saver", WITHIN, |s| {
            s.state == known(Profile::PowerSaver) && s.conditions.holds.is_empty()
        })
        .await;
}

#[tokio::test]
async fn losing_the_provider_clears_its_holds() {
    let (_bus, provider, mut running) = held_by_gamemode().await;

    provider.stop().await;
    let (_, snapshot) = running.rendered.next(WITHIN).await;
    assert_eq!(
        snapshot,
        crate::decision::Snapshot::plain(ProfileState::Unavailable)
    );
}

const OPENLINKHUB_FIXTURE: &str = include_str!("../tests/fixtures/openlinkhub-api.json");

fn cooling(server: &FakeOpenLinkHub) -> Vec<Arc<dyn ProfileObserver>> {
    vec![Arc::new(CoolingSync::start(server.client()))]
}

/// The cooling sync writes on a real change, and never for the seed render
/// after connecting or after the provider comes back.
#[tokio::test]
async fn cooling_follows_changes_but_not_connects_or_reconnects() {
    let bus = PrivateBus::start();
    let server = FakeOpenLinkHub::start(OPENLINKHUB_FIXTURE).await;
    let provider = FakeProvider::start(&bus, "balanced").await;
    let mut running = start_hub_observed(bus.connector(), &["dial"], cooling(&server));
    running.shows(Profile::Balanced).await;

    provider.change_externally("performance").await;
    running.shows(Profile::Performance).await;
    let posts = server.wait_for_posts(1, WITHIN).await;
    assert!(posts[0].contains("\"Performance\""), "{posts:?}");

    // The provider restarts on another profile: Unavailable, then the seed.
    provider.stop().await;
    running.shows_unavailable().await;
    let _provider = FakeProvider::start(&bus, "power-saver").await;
    running.shows(Profile::PowerSaver).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.posts().len(), 1, "{:?}", server.posts());
}

/// An OpenLinkHub that accepts but never answers must not slow the dial.
#[tokio::test]
async fn a_hung_openlinkhub_never_delays_rendering() {
    let bus = PrivateBus::start();
    let server = FakeOpenLinkHub::silent().await;
    let observers: Vec<Arc<dyn ProfileObserver>> = vec![Arc::new(CoolingSync::start(
        OpenLinkHub::new(server.addr(), Duration::from_secs(30)),
    ))];
    let provider = FakeProvider::start(&bus, "balanced").await;
    let mut running = start_hub_observed(bus.connector(), &["dial"], observers);
    running.shows(Profile::Balanced).await;

    for (profile, state) in [
        ("performance", known(Profile::Performance)),
        ("power-saver", known(Profile::PowerSaver)),
        ("balanced", known(Profile::Balanced)),
    ] {
        provider.change_externally(profile).await;
        running
            .rendered
            .expect(state, Duration::from_millis(500))
            .await;
    }
    running.hub.request(Request::Step(1)).await.unwrap();
    assert_eq!(provider.profile(), "performance");
}

/// A panic in the watch loop must not leave the dial on a profile it no
/// longer tracks: the hub renders "Unavailable", then the restarted loop
/// re-reads the provider.
#[tokio::test]
async fn a_watcher_panic_renders_unavailable_and_recovers() {
    crate::test_support::init_test_logging();
    let bus = PrivateBus::start();
    let provider = FakeProvider::start(&bus, "balanced").await;
    let instances = Arc::new(Instances::default());
    instances.track("dial");
    let (renderer, rendered) = panic_once_renderer(instances.clone(), known(Profile::Performance));
    let hub = ProfileHub::new(
        renderer,
        Vec::new(),
        HubConfig {
            retry_interval: RETRY,
            pending_ttl: PENDING_TTL,
        },
    );
    let task = tokio::spawn(hub.clone().run_supervised(bus.connector()));
    let mut running = Running {
        hub,
        instances,
        rendered,
        task,
    };
    running.shows(Profile::Balanced).await;

    provider.change_externally("performance").await;
    running.shows_unavailable().await;
    running.shows(Profile::Performance).await;
    assert!(matches!(running.hub.request(Request::Reset).await, Ok(())));
}
