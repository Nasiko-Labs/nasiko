//! A `session/load`'s replay, told apart from the live activity that can arrive with it.
//!
//! An agent answers `session/load` by first replaying the session's history as `session/update`s.
//! When the agent process is the one that ran the session (a harness that kept running behind its
//! shim), its background subagents go on working meanwhile, and their updates arrive among the
//! replay. Between the load request and its answer, then:
//! - what the loaded session itself sends is history. Two things in it are state and are kept: the
//!   latest report on each subagent (its `subagent_update`s, merged), and the latest command list.
//!   They are handed over once the load is answered, so a reader learns the subagents the history
//!   names and what each was last doing;
//! - what a subagent first announced in the replay sends is history too;
//! - what any other session sends is live: a subagent known before the load, or one never announced
//!   on this connection (one the caller may yet adopt).
//!
//! The loaded session's own live activity in that window (an agent acting on its own while it is
//! being loaded) cannot be told from its history: ACP marks neither. It is taken for history, and
//! only its subagent reports and command list survive, as state. A caller that knows the agent
//! process still holds the session can skip the load and avoid the window altogether.

use std::collections::{HashMap, HashSet};

use agent_client_protocol::v1::schema::{
    SessionId, SessionNotification, SessionUpdate, SubagentUpdate,
};

use crate::subagents::SessionTree;

/// One `session/load`, so that the answer to one load cannot end another's replay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LoadId(pub(crate) u64);

/// The replay of one load still in progress, and the state kept from it.
pub(crate) struct Replay {
    load: LoadId,
    /// The session being loaded.
    session: SessionId,
    /// Subagents first announced in the replay: what they send now is history too.
    replayed: HashSet<SessionId>,
    /// The subagents reported on in the replay, in the order they were first reported.
    reported: Vec<SessionId>,
    /// Each reported subagent's parent, and every report on it merged into one.
    states: HashMap<SessionId, (SessionId, SubagentUpdate)>,
    /// The loaded session's latest command list.
    commands: Option<SessionNotification>,
}

impl Replay {
    /// The replay of `session` the load `load` asked for.
    pub(crate) fn new(load: LoadId, session: SessionId) -> Self {
        Self {
            load,
            session,
            replayed: HashSet::new(),
            reported: Vec::new(),
            states: HashMap::new(),
            commands: None,
        }
    }

    pub(crate) fn load(&self) -> LoadId {
        self.load
    }

    /// `notification`, arriving while the load is open, back when it is live; `None` when it is
    /// history, kept as state where it is (see the module docs). `tree` is the subagent tree as it
    /// stood when the notification arrived.
    pub(crate) fn sift(
        &mut self,
        notification: SessionNotification,
        tree: &SessionTree,
    ) -> Option<SessionNotification> {
        let sender = &notification.session_id;
        if sender != &self.session && !self.replayed.contains(sender) {
            return Some(notification);
        }
        if sender == &self.session
            && matches!(
                notification.update,
                SessionUpdate::AvailableCommandsUpdate(_)
            )
        {
            self.commands = Some(notification);
            return None;
        }
        let parent = notification.session_id;
        if let SessionUpdate::SubagentUpdate(report) = notification.update {
            self.keep_report(parent, report, tree);
        }
        None
    }

    /// What the replay leaves its readers once the load is answered: each subagent's latest state,
    /// as a report on its parent, in the order they were first reported (a parent before its
    /// children), then the latest command list.
    pub(crate) fn into_state(mut self) -> Vec<SessionNotification> {
        let mut state: Vec<SessionNotification> = self
            .reported
            .iter()
            .filter_map(|child| self.states.remove(child))
            .map(|(parent, report)| {
                SessionNotification::new(parent, SessionUpdate::SubagentUpdate(report))
            })
            .collect();
        state.extend(self.commands);
        state
    }

    fn keep_report(&mut self, parent: SessionId, report: SubagentUpdate, tree: &SessionTree) {
        let child = report.session_id.clone();
        if !tree.is_known(&child) {
            self.replayed.insert(child.clone());
        }
        match self.states.get_mut(&child) {
            Some((_, kept)) => merge(kept, report),
            None => {
                self.reported.push(child.clone());
                self.states.insert(child, (parent, report));
            }
        }
    }
}

/// Patch `kept` with what `later` says: a field `later` omits keeps its value, one it sets or
/// clears (`null`) replaces it, as the protocol defines a report. A field the schema adds after
/// these is taken from the first report only.
fn merge(kept: &mut SubagentUpdate, later: SubagentUpdate) {
    if !later.title.is_undefined() {
        kept.title = later.title;
    }
    if !later.description.is_undefined() {
        kept.description = later.description;
    }
    if !later.capabilities.is_undefined() {
        kept.capabilities = later.capabilities;
    }
    if !later.state.is_undefined() {
        kept.state = later.state;
    }
    if !later.cwd.is_undefined() {
        kept.cwd = later.cwd;
    }
    if !later.additional_directories.is_undefined() {
        kept.additional_directories = later.additional_directories;
    }
    if !later.meta.is_undefined() {
        kept.meta = later.meta;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(session: &str, update: serde_json::Value) -> SessionNotification {
        SessionNotification::new(
            SessionId::new(session),
            serde_json::from_value(update).expect("a valid session update"),
        )
    }

    fn says(session: &str, text: &str) -> SessionNotification {
        notification(
            session,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": text }
            }),
        )
    }

    fn report(on: &str, child: &str, fields: serde_json::Value) -> SessionNotification {
        let mut update =
            serde_json::json!({ "sessionUpdate": "subagent_update", "sessionId": child });
        if let (Some(update), Some(fields)) = (update.as_object_mut(), fields.as_object()) {
            update.extend(fields.clone());
        }
        notification(on, update)
    }

    fn replay() -> Replay {
        Replay::new(LoadId(1), SessionId::new("root"))
    }

    fn tree_knowing(children: &[&str]) -> SessionTree {
        let mut tree = SessionTree::with_subagents();
        for child in children {
            tree.adopt(&SessionId::new("root"), &SessionId::new(*child));
        }
        tree
    }

    #[test]
    fn the_loaded_sessions_history_is_consumed_and_a_known_subagents_traffic_is_live() {
        let tree = tree_knowing(&["kid"]);
        let mut replay = replay();
        assert!(replay.sift(says("root", "an old reply"), &tree).is_none());
        assert!(replay.sift(says("kid", "working"), &tree).is_some());
        assert!(
            replay.sift(says("unannounced", "working"), &tree).is_some(),
            "a session never announced here may be adopted later"
        );
    }

    #[test]
    fn a_subagent_first_announced_in_the_replay_is_history_and_its_state_is_handed_over() {
        let tree = tree_knowing(&[]);
        let mut replay = replay();
        let announced = report(
            "root",
            "historic",
            serde_json::json!({ "title": "Scout", "state": { "state": "running" } }),
        );
        assert!(replay.sift(announced, &tree).is_none());
        assert!(replay.sift(says("historic", "old work"), &tree).is_none());
        let ended = report(
            "root",
            "historic",
            serde_json::json!({ "state": { "state": "idle", "stopReason": "end_turn" } }),
        );
        assert!(replay.sift(ended, &tree).is_none());

        let state = replay.into_state();
        assert_eq!(state.len(), 1);
        let value = serde_json::to_value(&state[0].update).unwrap();
        assert_eq!(state[0].session_id, SessionId::new("root"));
        assert_eq!(value["sessionId"], "historic");
        assert_eq!(value["title"], "Scout", "the first report's title stands");
        assert_eq!(value["state"]["state"], "idle", "the latest state wins");
    }

    #[test]
    fn reports_are_handed_over_parents_first_then_the_latest_command_list() {
        let tree = tree_knowing(&[]);
        let mut replay = replay();
        let commands = |names: &str| {
            notification(
                "root",
                serde_json::json!({
                    "sessionUpdate": "available_commands_update",
                    "availableCommands": [{ "name": names, "description": "d" }]
                }),
            )
        };
        replay.sift(commands("init"), &tree);
        replay.sift(report("root", "child", serde_json::json!({})), &tree);
        replay.sift(report("child", "grandchild", serde_json::json!({})), &tree);
        replay.sift(commands("review"), &tree);
        let handed: Vec<serde_json::Value> = replay
            .into_state()
            .iter()
            .map(|n| serde_json::json!({ "on": n.session_id.to_string(), "update": n.update }))
            .collect();
        assert_eq!(handed.len(), 3);
        assert_eq!(handed[0]["on"], "root");
        assert_eq!(handed[0]["update"]["sessionId"], "child");
        assert_eq!(handed[1]["on"], "child");
        assert_eq!(handed[1]["update"]["sessionId"], "grandchild");
        assert_eq!(
            handed[2]["update"]["availableCommands"][0]["name"],
            "review"
        );
    }

    #[test]
    fn a_known_subagents_state_in_the_replay_is_kept_and_its_traffic_stays_live() {
        let tree = tree_knowing(&["kid"]);
        let mut replay = replay();
        let idle = report(
            "root",
            "kid",
            serde_json::json!({ "state": { "state": "idle", "stopReason": "end_turn" } }),
        );
        assert!(replay.sift(idle, &tree).is_none());
        assert!(replay.sift(says("kid", "still here"), &tree).is_some());
        assert_eq!(replay.into_state().len(), 1);
    }
}
