use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::decision::{Available, Conditions, ProfileState, Request, Snapshot, request_on_release};
use crate::format::{feedback_for, status_feedback, tile_image_for, title_for};
use crate::hub::{ProfileHub, Renderer, RequestError};
use crate::instances::Instances;
use crate::telemetry::{Telemetry, TelemetrySink};
use async_trait::async_trait;
use openaction::{Action, Instance, OpenActionResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The dial has nothing to configure per instance. Still a struct rather
/// than `()`: OpenDeck sends `"settings": {}` with every event, and a map
/// can't deserialize into `()` (openaction would log an ERROR each time).
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PowerProfileSettings {}

/// The OpenDeck calls the plugin makes on one instance: an
/// `openaction::Instance` in production, a recording fake in the tests.
#[async_trait]
pub trait Tile: Send + Sync {
    fn id(&self) -> &str;
    /// "Keypad" or "Encoder".
    fn controller(&self) -> &str;
    async fn set_image(&self, image: String) -> OpenActionResult<()>;
    async fn set_title(&self, title: &str) -> OpenActionResult<()>;
    async fn set_feedback(&self, feedback: &Value) -> OpenActionResult<()>;
    async fn show_alert(&self) -> OpenActionResult<()>;
}

#[async_trait]
impl Tile for Instance {
    fn id(&self) -> &str {
        &self.instance_id
    }

    fn controller(&self) -> &str {
        &self.controller
    }

    async fn set_image(&self, image: String) -> OpenActionResult<()> {
        Instance::set_image(self, Some(image), None).await
    }

    async fn set_title(&self, title: &str) -> OpenActionResult<()> {
        Instance::set_title(self, Some(title), None).await
    }

    async fn set_feedback(&self, feedback: &Value) -> OpenActionResult<()> {
        Instance::set_feedback(self, feedback).await
    }

    async fn show_alert(&self) -> OpenActionResult<()> {
        Instance::show_alert(self).await
    }
}

/// Looks up the instances the renderer draws to: OpenDeck's own registry in
/// production, a fixed set of fakes in the tests.
#[async_trait]
pub trait Screen: Send + Sync {
    /// The instance with this ID; `None` once it has disappeared.
    async fn find(&self, instance_id: String) -> Option<Arc<dyn Tile>>;
}

/// The instances OpenDeck has announced.
struct OpenDeck;

#[async_trait]
impl Screen for OpenDeck {
    async fn find(&self, instance_id: String) -> Option<Arc<dyn Tile>> {
        let instance: Arc<dyn Tile> = openaction::get_instance(instance_id).await?;
        Some(instance)
    }
}

fn is_key(tile: &dyn Tile) -> bool {
    tile.controller() == "Keypad"
}

/// Draws `snapshot` on one instance. The only place a whole instance is
/// drawn: the renderer calls it for every change, `will_appear` for a new
/// instance. A dial gets the touch-strip layout (with the CPU temperature,
/// `telemetry`, on its status line); a key gets the profile's glyph as its
/// image and the profile's name as its title.
async fn draw(
    tile: &dyn Tile,
    snapshot: &Snapshot,
    telemetry: Option<&str>,
) -> OpenActionResult<()> {
    if is_key(tile) {
        tile.set_image(tile_image_for(snapshot)).await?;
        tile.set_title(title_for(snapshot)).await
    } else {
        tile.set_feedback(&feedback_for(snapshot, telemetry)).await
    }
}

/// Renders hub state changes, and new temperature readings, onto every
/// tracked OpenDeck instance.
pub struct OpenDeckRenderer {
    screen: Box<dyn Screen>,
    instances: Arc<Instances>,
    telemetry: Arc<Telemetry>,
    /// The snapshot last rendered. Held across the draws so a temperature
    /// update and a state render never interleave: an update drawn between
    /// a render's reads and its writes could put the temperature over a
    /// "Held by" line that just arrived.
    shown: tokio::sync::Mutex<Snapshot>,
}

impl OpenDeckRenderer {
    pub fn new(instances: Arc<Instances>, telemetry: Arc<Telemetry>) -> Self {
        Self::drawing_on(Box::new(OpenDeck), instances, telemetry)
    }

    fn drawing_on(
        screen: Box<dyn Screen>,
        instances: Arc<Instances>,
        telemetry: Arc<Telemetry>,
    ) -> Self {
        Self {
            screen,
            instances,
            telemetry,
            // The hub's own starting view; it renders every change from it.
            shown: tokio::sync::Mutex::new(Snapshot {
                state: ProfileState::Unavailable,
                conditions: Conditions::default(),
                available: Available::ALL,
            }),
        }
    }

    /// The tracked instances that still exist.
    async fn on_screen(&self) -> Vec<Arc<dyn Tile>> {
        let mut found = Vec::new();
        for instance_id in self.instances.ids() {
            // None: disappeared since the IDs were read.
            if let Some(instance) = self.screen.find(instance_id).await {
                found.push(instance);
            }
        }
        found
    }
}

#[async_trait]
impl Renderer for OpenDeckRenderer {
    async fn render(&self, snapshot: &Snapshot) {
        let mut shown = self.shown.lock().await;
        *shown = snapshot.clone();
        let telemetry = self.telemetry.latest();
        for instance in self.on_screen().await {
            if let Err(e) = draw(&*instance, snapshot, telemetry.as_deref()).await {
                log::warn!("render to {} failed: {e}", instance.id());
            }
        }
    }
}

#[async_trait]
impl TelemetrySink for OpenDeckRenderer {
    /// Redraws the dials' status line only; keys show no temperature.
    async fn telemetry_changed(&self) {
        let shown = self.shown.lock().await;
        let update = status_feedback(&shown, self.telemetry.latest().as_deref());
        for instance in self.on_screen().await {
            if is_key(&*instance) {
                continue;
            }
            if let Err(e) = instance.set_feedback(&update).await {
                log::warn!("status update to {} failed: {e}", instance.id());
            }
        }
    }
}

/// The "Power Profile" action, on a dial or a key: translates OpenDeck
/// events into hub calls.
pub struct PowerProfileAction {
    hub: ProfileHub,
    instances: Arc<Instances>,
    telemetry: Arc<Telemetry>,
    /// When each key instance went down, to tell a press from a long press
    /// on release.
    key_downs: Mutex<HashMap<String, Instant>>,
}

impl PowerProfileAction {
    pub fn new(hub: ProfileHub, instances: Arc<Instances>, telemetry: Arc<Telemetry>) -> Self {
        Self {
            hub,
            instances,
            telemetry,
            key_downs: Mutex::new(HashMap::new()),
        }
    }

    fn key_downs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Instant>> {
        self.key_downs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Starts showing `tile`: tracks it, then draws what the hub shows.
    pub async fn appeared(&self, tile: &dyn Tile) -> OpenActionResult<()> {
        // Track first: a change from here on is rendered to it as well.
        self.instances.track(tile.id());
        let telemetry = self.telemetry.latest();
        draw(tile, &self.hub.snapshot(), telemetry.as_deref()).await
    }

    /// Stops showing an instance, forgetting any key-down it had.
    pub fn disappeared(&self, instance_id: &str) {
        self.instances.untrack(instance_id);
        self.key_downs().remove(instance_id);
    }

    /// Records that a key went down at `at`.
    pub fn pressed(&self, instance_id: &str, at: Instant) {
        self.key_downs().insert(instance_id.to_string(), at);
    }

    /// A key released at `at`: a press cycles to the next profile, a long
    /// press resets to Balanced. A release without a recorded key-down
    /// counts as a press.
    pub async fn released(&self, tile: &dyn Tile, at: Instant) -> OpenActionResult<()> {
        let held = self
            .key_downs()
            .remove(tile.id())
            .map(|down| at.saturating_duration_since(down));
        self.request(tile, request_on_release(held)).await
    }

    /// Asks the hub for `request`; a refused or failed one alerts `tile`.
    pub async fn request(&self, tile: &dyn Tile, request: Request) -> OpenActionResult<()> {
        if let Err(e) = self.hub.request(request).await {
            // A dimmed dial is refused on every detent; the alert is the
            // feedback, so don't also fill the log with it.
            match e {
                RequestError::NotConnected => log::debug!("{request:?} refused: {e}"),
                RequestError::Dbus(_) => log::warn!("{request:?} failed: {e}"),
            }
            return tile.show_alert().await;
        }
        Ok(())
    }
}

#[async_trait]
impl Action for PowerProfileAction {
    const UUID: &'static str = "com.jfms7s.powerprofile.dial";
    type Settings = PowerProfileSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.appeared(instance).await
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.disappeared(&instance.instance_id);
        Ok(())
    }

    async fn key_down(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.pressed(&instance.instance_id, Instant::now());
        Ok(())
    }

    async fn key_up(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.released(instance, Instant::now()).await
    }

    async fn dial_rotate(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
        ticks: i16,
        _pressed: bool,
    ) -> OpenActionResult<()> {
        self.request(instance, Request::Step(ticks)).await
    }

    async fn dial_up(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.request(instance, Request::Reset).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use serde_json::json;

    use super::*;
    use crate::decision::{Hold, Profile};
    use crate::hub::HubConfig;
    use crate::test_support::{Drawn, FakeScreen, FakeTile, recording_renderer};

    const TEMPERATURE: &str = "42 °C";

    fn telemetry() -> Arc<Telemetry> {
        let telemetry = Arc::new(Telemetry::default());
        telemetry.record(Some(TEMPERATURE.to_string()));
        telemetry
    }

    fn known(profile: Profile) -> Snapshot {
        Snapshot {
            state: ProfileState::Known(profile),
            conditions: Conditions::default(),
            available: Available::ALL,
        }
    }

    /// A renderer drawing to `tiles`, of which the ones in `tracked` are on
    /// screen, with the CPU at [`TEMPERATURE`].
    fn renderer(tiles: &[&Arc<FakeTile>], tracked: &[&str]) -> (OpenDeckRenderer, Arc<Telemetry>) {
        let instances = Arc::new(Instances::default());
        for id in tracked {
            instances.track(id);
        }
        let screen = FakeScreen(tiles.iter().map(|tile| Arc::clone(tile)).collect());
        let telemetry = telemetry();
        let renderer = OpenDeckRenderer::drawing_on(Box::new(screen), instances, telemetry.clone());
        (renderer, telemetry)
    }

    /// The action on a hub that never connects to a provider.
    fn unconnected_action() -> (PowerProfileAction, ProfileHub, Arc<Instances>) {
        let instances = Arc::new(Instances::default());
        let (renderer, _rendered) = recording_renderer(instances.clone());
        let config = HubConfig {
            retry_interval: Duration::from_secs(5),
            pending_ttl: Duration::from_secs(3),
        };
        let hub = ProfileHub::new(renderer, Vec::new(), config);
        let action = PowerProfileAction::new(hub.clone(), instances.clone(), telemetry());
        (action, hub, instances)
    }

    #[tokio::test]
    async fn render_draws_a_keys_glyph_and_name_and_a_dials_strip() {
        let (key, dial, elsewhere) = (
            FakeTile::key("key"),
            FakeTile::dial("dial"),
            FakeTile::dial("elsewhere"),
        );
        // "gone" is tracked but no longer on screen: skipped.
        let (renderer, _) = renderer(&[&key, &dial, &elsewhere], &["dial", "gone", "key"]);
        let snapshot = known(Profile::Performance);
        renderer.render(&snapshot).await;
        assert_eq!(
            key.take_drawn(),
            [
                Drawn::Image(tile_image_for(&snapshot)),
                Drawn::Title("Performance".into())
            ]
        );
        let strip = feedback_for(&snapshot, Some(TEMPERATURE));
        assert_eq!(strip["status"], TEMPERATURE);
        assert_eq!(dial.take_drawn(), [Drawn::Feedback(strip)]);
        assert_eq!(elsewhere.take_drawn(), []);
    }

    #[tokio::test]
    async fn a_failing_instance_does_not_stop_drawing_the_others() {
        let (broken_key, broken_dial, dial) =
            (FakeTile::key("a"), FakeTile::dial("b"), FakeTile::dial("c"));
        broken_key.break_it();
        broken_dial.break_it();
        let (renderer, _) = renderer(&[&broken_key, &broken_dial, &dial], &["a", "b", "c"]);
        let snapshot = known(Profile::Balanced);
        renderer.render(&snapshot).await;
        // The title is not attempted once the image failed.
        assert_eq!(
            broken_key.take_drawn(),
            [Drawn::Image(tile_image_for(&snapshot))]
        );
        assert_eq!(broken_dial.take_drawn().len(), 1);
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(feedback_for(&snapshot, Some(TEMPERATURE)))]
        );

        renderer.telemetry_changed().await;
        assert_eq!(broken_dial.take_drawn().len(), 1);
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(json!({ "status": TEMPERATURE }))]
        );
    }

    #[tokio::test]
    async fn a_new_reading_redraws_only_the_dials_status_line() {
        let (key, dial) = (FakeTile::key("key"), FakeTile::dial("dial"));
        let (renderer, telemetry) = renderer(&[&key, &dial], &["dial", "key"]);
        // Until the hub's first render the provider counts as unavailable,
        // and a dimmed dial shows no temperature.
        renderer.telemetry_changed().await;
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(json!({ "status": "" }))]
        );

        renderer.render(&known(Profile::Balanced)).await;
        dial.take_drawn();
        key.take_drawn();
        telemetry.record(Some("43 °C".into()));
        renderer.telemetry_changed().await;
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(json!({ "status": "43 °C" }))]
        );
        assert_eq!(key.take_drawn(), []);
    }

    #[tokio::test]
    async fn a_new_reading_never_covers_a_hold_rendered_before_it() {
        let dial = FakeTile::dial("dial");
        let (renderer, _) = renderer(&[&dial], &["dial"]);
        let mut held = known(Profile::Performance);
        held.conditions.holds = vec![Hold {
            application_id: "gamemode".into(),
            profile: "performance".into(),
            reason: String::new(),
        }];
        renderer.render(&held).await;
        dial.take_drawn();
        renderer.telemetry_changed().await;
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(json!({ "status": "Held by gamemode" }))]
        );
    }

    #[tokio::test]
    async fn an_appearing_instance_is_tracked_and_drawn_with_what_the_hub_shows() {
        let (action, hub, instances) = unconnected_action();
        let (key, dial) = (FakeTile::key("key"), FakeTile::dial("dial"));
        action.appeared(&*dial).await.unwrap();
        action.appeared(&*key).await.unwrap();
        assert_eq!(instances.ids(), ["dial", "key"]);
        let shown = hub.snapshot();
        assert_eq!(shown.state, ProfileState::Unavailable);
        assert_eq!(
            dial.take_drawn(),
            [Drawn::Feedback(feedback_for(&shown, Some(TEMPERATURE)))]
        );
        assert_eq!(
            key.take_drawn(),
            [
                Drawn::Image(tile_image_for(&shown)),
                Drawn::Title("Unavailable".into())
            ]
        );

        action.disappeared("dial");
        assert_eq!(instances.ids(), ["key"]);
    }

    #[tokio::test]
    async fn without_a_provider_every_gesture_alerts_the_instance() {
        let (action, _hub, _instances) = unconnected_action();
        let (key, dial) = (FakeTile::key("key"), FakeTile::dial("dial"));
        action.request(&*dial, Request::Step(1)).await.unwrap();
        action.request(&*dial, Request::Reset).await.unwrap();
        assert_eq!(dial.take_drawn(), [Drawn::Alert, Drawn::Alert]);
        let now = Instant::now();
        action.pressed("key", now);
        action.released(&*key, now).await.unwrap();
        // A release without a key-down still counts as a press.
        action.released(&*key, now).await.unwrap();
        assert_eq!(key.take_drawn(), [Drawn::Alert, Drawn::Alert]);
    }

    #[tokio::test]
    async fn an_alert_that_cannot_be_shown_is_an_error() {
        let (action, _hub, _instances) = unconnected_action();
        let dial = FakeTile::dial("dial");
        dial.break_it();
        assert!(action.request(&*dial, Request::Step(1)).await.is_err());
        assert_eq!(dial.take_drawn(), [Drawn::Alert]);
    }

    fn manifest() -> serde_json::Value {
        serde_json::from_str(include_str!("../assets/manifest.json")).unwrap()
    }

    #[test]
    fn action_uuid_matches_the_shipped_manifest() {
        let manifest_uuid = manifest()["Actions"][0]["UUID"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(manifest_uuid, <PowerProfileAction as Action>::UUID);
    }

    #[test]
    fn layout_id_belongs_to_this_plugin() {
        let layout: serde_json::Value =
            serde_json::from_str(include_str!("../assets/layouts/power-profile.json")).unwrap();
        let (plugin_uuid, _action) = <PowerProfileAction as Action>::UUID
            .rsplit_once('.')
            .unwrap();
        let layout_id = layout["id"].as_str().unwrap();
        assert!(
            layout_id.starts_with(&format!("{plugin_uuid}.")),
            "{layout_id}"
        );
    }

    #[test]
    fn the_action_is_offered_on_dials_and_keys() {
        assert_eq!(
            manifest()["Actions"][0]["Controllers"],
            serde_json::json!(["Encoder", "Keypad"])
        );
    }

    /// build.mjs checks this too, but only when packaging; this fails CI first.
    #[test]
    fn crate_version_matches_the_shipped_manifest() {
        assert_eq!(manifest()["Version"], env!("CARGO_PKG_VERSION"));
    }

    /// OpenDeck sends `"settings": {}` with every event; openaction logs an
    /// ERROR for every event whose settings fail to deserialize.
    #[test]
    fn settings_accept_what_opendeck_sends() {
        for sent in [serde_json::json!({}), serde_json::json!({"unexpected": 1})] {
            serde_json::from_value::<<PowerProfileAction as Action>::Settings>(sent.clone())
                .unwrap_or_else(|e| panic!("settings {sent} rejected: {e}"));
        }
    }
}
