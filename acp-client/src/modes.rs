//! The agent's own session modes, as the rest of Nasiko sees them.
//!
//! ACP has two ways for an agent to say "I have modes": the legacy `modes` block, set with
//! `session/set_mode`, and a config option with `category: "mode"`, set with
//! `session/set_config_option`. Config options are the stable path (and the only one in ACP v2), yet
//! the adapters Nasiko ships do not agree — Claude Code's implements only the legacy form — so this
//! module reads both and prefers the config option when an agent sends both.
//!
//! Callers get [`SessionModes`], never SDK types, so a protocol revision touches this file alone.
//!
//! The state is tracked per session as responses and notifications arrive, and it is updated in the
//! notification handler — before the connection's pre-turn drain, which throws away updates that
//! belong to no turn, can lose a `current_mode_update` sent between a switch and the next prompt.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionId, SessionModeState, SessionNotification, SessionUpdate,
};

/// One mode an agent offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentMode {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// How an agent exposes its modes, which decides how one is set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeSurface {
    /// A config option with `category: "mode"`, set through `session/set_config_option`.
    ConfigOption { config_id: String },
    /// The legacy `modes` block, set through `session/set_mode`.
    Legacy,
}

/// An agent session's modes: what it offers, where it is now, and how to move it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionModes {
    /// The mode the agent is in, when it says.
    pub current: Option<String>,
    pub available: Vec<AgentMode>,
    pub surface: ModeSurface,
}

/// The result of asking an agent to switch modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetModeOutcome {
    /// The agent's modes after the switch.
    pub modes: SessionModes,
    /// Whether the agent's own reply shows the new mode. A config-option reply carries the full
    /// resulting state, so it can be checked; a legacy reply is empty, so all that is known is that
    /// the request was accepted.
    pub confirmed: bool,
}

impl SessionModes {
    /// The ids the agent offers.
    pub fn advertised_ids(&self) -> Vec<String> {
        self.available.iter().map(|mode| mode.id.clone()).collect()
    }

    /// These modes with the current one replaced.
    pub(crate) fn with_current(mut self, id: String) -> Self {
        self.current = Some(id);
        self
    }

    /// The surface to fall back to when the one [`from_response`](Self::from_response) picked is
    /// refused: the legacy block, when the response carried it beside a mode config option.
    pub(crate) fn alternate_in_response(
        modes: Option<&SessionModeState>,
        options: Option<&[SessionConfigOption]>,
    ) -> Option<ModeSurface> {
        let has_option = options.and_then(Self::from_config_options).is_some();
        (has_option && modes.is_some()).then_some(ModeSurface::Legacy)
    }

    /// The modes in a `session/new` or `session/load` response: the config option when there is
    /// one, else the legacy block, else none.
    pub(crate) fn from_response(
        modes: Option<&SessionModeState>,
        options: Option<&[SessionConfigOption]>,
    ) -> Option<Self> {
        options
            .and_then(Self::from_config_options)
            .or_else(|| modes.map(Self::from_legacy))
    }

    /// The agent's `category: "mode"` select option, if it has one.
    pub(crate) fn from_config_options(options: &[SessionConfigOption]) -> Option<Self> {
        let option = options
            .iter()
            .find(|option| option.category == Some(SessionConfigOptionCategory::Mode))?;
        // A mode option that is not a selector (a toggle) names no modes to switch between.
        let SessionConfigKind::Select(select) = &option.kind else {
            return None;
        };
        Some(Self {
            current: Some(select.current_value.0.to_string()),
            available: flatten(&select.options),
            surface: ModeSurface::ConfigOption {
                config_id: option.id.0.to_string(),
            },
        })
    }

    pub(crate) fn from_legacy(state: &SessionModeState) -> Self {
        Self {
            current: Some(state.current_mode_id.0.to_string()),
            available: state
                .available_modes
                .iter()
                .map(|mode| AgentMode {
                    id: mode.id.0.to_string(),
                    name: mode.name.clone(),
                    description: mode.description.clone(),
                })
                .collect(),
            surface: ModeSurface::Legacy,
        }
    }
}

/// The agent mode a `session/update` says the session is now in, when it is about modes: a
/// `current_mode_update`, or a config-option update that carries a mode option. How a caller
/// notices an agent changing its own mode.
pub fn current_mode_in(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::CurrentModeUpdate(update) => Some(update.current_mode_id.0.to_string()),
        SessionUpdate::ConfigOptionUpdate(update) => {
            SessionModes::from_config_options(&update.config_options)
                .and_then(|modes| modes.current)
        }
        _ => None,
    }
}

/// The modes of a select option, groups flattened away: a grouping is presentation.
fn flatten(options: &SessionConfigSelectOptions) -> Vec<AgentMode> {
    match options {
        SessionConfigSelectOptions::Ungrouped(list) => list.iter().map(agent_mode).collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .map(agent_mode)
            .collect(),
        _ => Vec::new(),
    }
}

fn agent_mode(option: &SessionConfigSelectOption) -> AgentMode {
    AgentMode {
        id: option.value.0.to_string(),
        name: option.name.clone(),
        description: option.description.clone(),
    }
}

/// One session's modes, and the other surface the agent is known to accept a switch on.
#[derive(Debug, Clone)]
struct Tracked {
    modes: SessionModes,
    alternate: Option<ModeSurface>,
}

/// What each session's agent says about its modes, kept current as responses and notifications
/// arrive. Cloning shares the state.
#[derive(Debug, Clone, Default)]
pub(crate) struct ModeTracker(Arc<Mutex<Sessions>>);

#[derive(Debug, Default)]
struct Sessions {
    tracked: HashMap<SessionId, Tracked>,
    /// The mode a notice named for a session not tracked yet: one the connection goes on with
    /// without opening it, whose modes are seeded later ([`ModeTracker::seed`]).
    noticed: HashMap<SessionId, String>,
}

impl ModeTracker {
    /// Record the modes a response or a switch reported for `session`, keeping what is known about
    /// its other surface.
    pub(crate) fn record(&self, session: &SessionId, modes: SessionModes) {
        let mut sessions = self.lock();
        let alternate = sessions
            .tracked
            .get(session)
            .and_then(|tracked| tracked.alternate.clone())
            .filter(|alternate| *alternate != modes.surface);
        sessions
            .tracked
            .insert(session.clone(), Tracked { modes, alternate });
    }

    /// Record a `session/new` or `session/load` response's modes, and the surface to fall back to.
    pub(crate) fn record_opened(
        &self,
        session: &SessionId,
        modes: SessionModes,
        alternate: Option<ModeSurface>,
    ) {
        let mut sessions = self.lock();
        sessions.noticed.remove(session);
        sessions
            .tracked
            .insert(session.clone(), Tracked { modes, alternate });
    }

    /// Take `modes` as `session`'s, kept from an earlier connection, unless this one learned them
    /// already (a mode option an update carried); a mode notice that came first names the current
    /// one, being newer than what was kept.
    pub(crate) fn seed(
        &self,
        session: &SessionId,
        mut modes: SessionModes,
        alternate: Option<ModeSurface>,
    ) {
        let mut sessions = self.lock();
        if sessions.tracked.contains_key(session) {
            return;
        }
        if let Some(noticed) = sessions.noticed.remove(session) {
            modes.current = Some(noticed);
        }
        sessions
            .tracked
            .insert(session.clone(), Tracked { modes, alternate });
    }

    pub(crate) fn get(&self, session: &SessionId) -> Option<SessionModes> {
        self.lock()
            .tracked
            .get(session)
            .map(|tracked| tracked.modes.clone())
    }

    /// The other surface `session`'s agent advertised, to retry a switch on when its preferred one
    /// is refused.
    pub(crate) fn alternate(&self, session: &SessionId) -> Option<ModeSurface> {
        self.lock()
            .tracked
            .get(session)
            .and_then(|tracked| tracked.alternate.clone())
    }

    /// Fold one `session/update` into the tracked state; updates that are not about modes pass.
    pub(crate) fn observe(&self, notification: &SessionNotification) {
        let session = &notification.session_id;
        match &notification.update {
            SessionUpdate::CurrentModeUpdate(update) => {
                self.set_current(session, update.current_mode_id.0.to_string());
            }
            SessionUpdate::ConfigOptionUpdate(update) => {
                if let Some(modes) = SessionModes::from_config_options(&update.config_options) {
                    self.adopt_config_option(session, modes);
                }
            }
            _ => {}
        }
    }

    /// An update names the new current mode but nothing about what is offered, so it can only
    /// change a session already known. One that arrives before the session is tracked is kept
    /// aside: the notification handler can run ahead of the command loop recording the response
    /// that introduces the session (which reports the agent's current mode anyway, and replaces
    /// it), and a session gone on with from an earlier connection is seeded after the notices the
    /// connection was handed first ([`seed`](Self::seed)). So `current` is for display; nothing
    /// safety-relevant may lean on it (a mode is applied afresh every turn rather than skipped
    /// because `current` already matches).
    fn set_current(&self, session: &SessionId, id: String) {
        let mut sessions = self.lock();
        match sessions.tracked.get_mut(session) {
            Some(tracked) => tracked.modes.current = Some(id),
            None => {
                sessions.noticed.insert(session.clone(), id);
            }
        }
    }

    /// A mode config option seen in an update becomes the session's surface; a legacy block the
    /// session had before stays known as the one to fall back to.
    fn adopt_config_option(&self, session: &SessionId, modes: SessionModes) {
        let mut sessions = self.lock();
        let alternate = match sessions.tracked.get(session) {
            Some(tracked) if tracked.modes.surface == ModeSurface::Legacy => {
                Some(ModeSurface::Legacy)
            }
            Some(tracked) => tracked.alternate.clone(),
            None => None,
        };
        sessions.noticed.remove(session);
        sessions
            .tracked
            .insert(session.clone(), Tracked { modes, alternate });
    }

    /// The tracker holds plain data, so a panic elsewhere while it was locked left nothing half
    /// written: take the guard rather than propagate the poison.
    fn lock(&self) -> MutexGuard<'_, Sessions> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn option(value: Value) -> SessionConfigOption {
        serde_json::from_value(value).expect("test config option is valid")
    }

    fn legacy_state() -> SessionModeState {
        serde_json::from_value(json!({
            "currentModeId": "default",
            "availableModes": [
                { "id": "default", "name": "Default" },
                { "id": "plan", "name": "Plan", "description": "Read only" }
            ]
        }))
        .expect("test mode state is valid")
    }

    fn mode_option(current: &str) -> SessionConfigOption {
        option(json!({
            "id": "mode", "name": "Mode", "category": "mode", "type": "select",
            "currentValue": current,
            "options": [
                { "value": "build", "name": "Build" },
                { "value": "plan", "name": "Plan", "description": "Plans only" }
            ]
        }))
    }

    fn notification(update: Value) -> SessionNotification {
        serde_json::from_value(json!({ "sessionId": "s1", "update": update }))
            .expect("test notification is valid")
    }

    fn session() -> SessionId {
        SessionId::new("s1")
    }

    #[test]
    fn a_legacy_block_becomes_legacy_modes() {
        let modes = SessionModes::from_legacy(&legacy_state());
        assert_eq!(modes.surface, ModeSurface::Legacy);
        assert_eq!(modes.current.as_deref(), Some("default"));
        assert_eq!(modes.advertised_ids(), ["default", "plan"]);
        assert_eq!(modes.available[1].description.as_deref(), Some("Read only"));
    }

    #[test]
    fn a_mode_config_option_becomes_config_option_modes() {
        let modes = SessionModes::from_config_options(&[mode_option("plan")]).expect("modes");
        assert_eq!(
            modes.surface,
            ModeSurface::ConfigOption {
                config_id: "mode".to_owned()
            }
        );
        assert_eq!(modes.current.as_deref(), Some("plan"));
        assert_eq!(modes.advertised_ids(), ["build", "plan"]);
    }

    #[test]
    fn grouped_options_are_flattened() {
        let grouped = option(json!({
            "id": "mode", "name": "Mode", "category": "mode", "type": "select",
            "currentValue": "a",
            "options": [
                { "group": "g1", "name": "One", "options": [{ "value": "a", "name": "A" }] },
                { "group": "g2", "name": "Two", "options": [{ "value": "b", "name": "B" }] }
            ]
        }));
        let modes = SessionModes::from_config_options(&[grouped]).expect("modes");
        assert_eq!(modes.advertised_ids(), ["a", "b"]);
    }

    #[test]
    fn the_config_option_wins_when_an_agent_sends_both() {
        let modes =
            SessionModes::from_response(Some(&legacy_state()), Some(&[mode_option("build")]))
                .expect("modes");
        assert!(matches!(modes.surface, ModeSurface::ConfigOption { .. }));
        assert_eq!(modes.advertised_ids(), ["build", "plan"]);
    }

    #[test]
    fn legacy_is_used_when_there_is_no_mode_option() {
        let model = option(json!({
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": "m1", "options": [{ "value": "m1", "name": "M1" }]
        }));
        let modes =
            SessionModes::from_response(Some(&legacy_state()), Some(&[model])).expect("modes");
        assert_eq!(modes.surface, ModeSurface::Legacy);
    }

    #[test]
    fn an_agent_with_no_modes_yields_none() {
        assert!(SessionModes::from_response(None, None).is_none());
        assert!(SessionModes::from_response(None, Some(&[])).is_none());
    }

    #[test]
    fn a_toggle_in_the_mode_category_names_no_modes() {
        let toggle = option(json!({
            "id": "mode", "name": "Mode", "category": "mode", "type": "boolean",
            "currentValue": true
        }));
        assert!(SessionModes::from_config_options(&[toggle]).is_none());
    }

    #[test]
    fn the_tracker_records_and_returns_per_session() {
        let tracker = ModeTracker::default();
        assert!(tracker.get(&session()).is_none());
        tracker.record(&session(), SessionModes::from_legacy(&legacy_state()));
        assert_eq!(
            tracker.get(&session()).and_then(|m| m.current),
            Some("default".to_owned())
        );
        assert!(tracker.get(&SessionId::new("other")).is_none());
    }

    #[test]
    fn a_current_mode_update_moves_a_tracked_session() {
        let tracker = ModeTracker::default();
        tracker.record(&session(), SessionModes::from_legacy(&legacy_state()));
        tracker.observe(&notification(
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
        ));
        let modes = tracker.get(&session()).expect("tracked");
        assert_eq!(modes.current.as_deref(), Some("plan"));
        assert_eq!(modes.advertised_ids(), ["default", "plan"]);
    }

    #[test]
    fn a_current_mode_update_for_an_unknown_session_is_ignored() {
        let tracker = ModeTracker::default();
        tracker.observe(&notification(
            json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }),
        ));
        assert!(tracker.get(&session()).is_none());
    }

    #[test]
    fn a_config_option_update_replaces_the_tracked_modes() {
        let tracker = ModeTracker::default();
        tracker.record(&session(), SessionModes::from_legacy(&legacy_state()));
        tracker.observe(&notification(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": "plan",
                "options": [{ "value": "build", "name": "Build" }, { "value": "plan", "name": "Plan" }]
            }]
        })));
        let modes = tracker.get(&session()).expect("tracked");
        assert!(matches!(modes.surface, ModeSurface::ConfigOption { .. }));
        assert_eq!(modes.current.as_deref(), Some("plan"));
    }

    #[test]
    fn updates_that_are_not_about_modes_change_nothing() {
        let tracker = ModeTracker::default();
        tracker.record(&session(), SessionModes::from_legacy(&legacy_state()));
        let before = tracker.get(&session());
        tracker.observe(&notification(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "hello" }
        })));
        assert_eq!(tracker.get(&session()), before);
    }

    #[test]
    fn a_mode_change_is_recognised_in_either_kind_of_update() {
        let update = |value: Value| notification(value).update;
        let legacy =
            update(json!({ "sessionUpdate": "current_mode_update", "currentModeId": "plan" }));
        assert_eq!(current_mode_in(&legacy).as_deref(), Some("plan"));
        let options = update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": "build",
                "options": [{ "value": "build", "name": "Build" }]
            }]
        }));
        assert_eq!(current_mode_in(&options).as_deref(), Some("build"));
    }

    #[test]
    fn an_update_that_is_not_about_modes_names_no_mode() {
        let chunk = notification(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "hi" }
        }))
        .update;
        assert_eq!(current_mode_in(&chunk), None);
        let model_only = notification(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "m1", "options": [{ "value": "m1", "name": "M1" }]
            }]
        }))
        .update;
        assert_eq!(current_mode_in(&model_only), None);
    }

    #[test]
    fn a_response_with_both_surfaces_keeps_the_legacy_one_to_fall_back_to() {
        assert_eq!(
            SessionModes::alternate_in_response(Some(&legacy_state()), Some(&[mode_option("b")])),
            Some(ModeSurface::Legacy)
        );
        assert_eq!(
            SessionModes::alternate_in_response(Some(&legacy_state()), None),
            None
        );
        assert_eq!(
            SessionModes::alternate_in_response(None, Some(&[mode_option("b")])),
            None
        );
    }

    #[test]
    fn a_config_option_update_on_a_legacy_session_keeps_legacy_as_the_fallback() {
        let tracker = ModeTracker::default();
        tracker.record_opened(&session(), SessionModes::from_legacy(&legacy_state()), None);
        assert_eq!(tracker.alternate(&session()), None);
        tracker.observe(&notification(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "mode", "name": "Mode", "category": "mode", "type": "select",
                "currentValue": "plan",
                "options": [{ "value": "build", "name": "Build" }, { "value": "plan", "name": "Plan" }]
            }]
        })));
        assert!(matches!(
            tracker.get(&session()).unwrap().surface,
            ModeSurface::ConfigOption { .. }
        ));
        assert_eq!(tracker.alternate(&session()), Some(ModeSurface::Legacy));
    }

    #[test]
    fn a_switch_recorded_on_the_fallback_surface_drops_it_as_the_alternate() {
        let tracker = ModeTracker::default();
        let options = SessionModes::from_config_options(&[mode_option("build")]).unwrap();
        tracker.record_opened(&session(), options, Some(ModeSurface::Legacy));
        tracker.record(&session(), SessionModes::from_legacy(&legacy_state()));
        assert_eq!(
            tracker.alternate(&session()),
            None,
            "the legacy surface is now the primary"
        );
    }

    #[test]
    fn with_current_changes_only_the_current_mode() {
        let modes = SessionModes::from_legacy(&legacy_state()).with_current("plan".to_owned());
        assert_eq!(modes.current.as_deref(), Some("plan"));
        assert_eq!(modes.advertised_ids(), ["default", "plan"]);
    }
}
