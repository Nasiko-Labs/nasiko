//! Subagents (ACP v1, the `subagents` client capability): the sessions an agent opens under a
//! session, and so which of its notifications belong to a reader of that session.
//!
//! An agent announces a child with a `subagent_update` sent on the child's parent, and reports the
//! child's state (running, waiting on the user, idle) with later ones. From then on the child's own
//! activity (its messages, tool calls, plan, the model it runs) arrives as ordinary
//! `session/update`s under the child's session id, and a child can announce children of its own.
//! The protocol requires the announcement before any of the child's traffic, so the tree is learned
//! from the notifications as they arrive, in that order, whoever reads them later.
//! The agent sends none of this unless the client offered the capability at `initialize`
//! ([`AcpConnectConfig::subagents`](crate::AcpConnectConfig::subagents)).
//!
//! The tree belongs to the connection, not to one turn: a subagent announced during a prompt is
//! still read by the listener after it and by the next prompt. A connection that takes over a
//! session from another one learns the subagents announced on the old one by adoption
//! ([`AcpConnection::adopt_subagents`](crate::AcpConnection::adopt_subagents)), since the agent
//! announces each only once.

use std::collections::HashMap;

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    SessionId, SessionNotification, SessionUpdate, StateUpdate, SubagentUpdate,
};

/// Most subagent sessions one connection remembers at a time. A connection lives across many
/// turns, each of which may launch several subagents; the bound stops the map growing without
/// limit. Past it the subagent heard of least recently is forgotten, one that went idle first, so
/// the ones still working stay known; a forgotten one the agent reports on again is learned again.
const MAX_KNOWN_SUBAGENTS: usize = 256;

/// A connection's subagent tree: for each subagent the agent announced (or the caller adopted), the
/// root session it descends from, however deep. A reader of a root reads that root and its
/// subagents.
#[derive(Debug)]
pub(crate) struct SessionTree {
    /// Each known subagent; `None` when subagents are off. Keyed to the root rather than to the
    /// immediate parent, so membership is one lookup.
    known: Option<HashMap<SessionId, Known>>,
    /// Ticks once for every notification learned from, to order subagents by when they were last
    /// heard of.
    clock: u64,
    /// Whether a subagent still working was ever forgotten, so that is logged once.
    working_forgotten: bool,
}

/// What the tree keeps of one subagent.
#[derive(Debug)]
struct Known {
    root: SessionId,
    /// The [`SessionTree::clock`] when it last sent anything, or was reported on.
    last_heard: u64,
    /// Whether its parent last reported it idle: its work is over, until it is given more.
    idle: bool,
}

impl SessionTree {
    /// A tree with no subagents: a reader reads its root alone.
    pub(crate) fn root_only() -> Self {
        Self {
            known: None,
            clock: 0,
            working_forgotten: false,
        }
    }

    /// A tree that learns the subagents announced under each root.
    pub(crate) fn with_subagents() -> Self {
        Self {
            known: Some(HashMap::new()),
            clock: 0,
            working_forgotten: false,
        }
    }

    /// Learn from `notification` as it arrives: its session was heard from, and a `subagent_update`
    /// it carries announces a child, or reports on a known one. A child belongs to the root of the
    /// session that announced it: that session's own root when it is a known subagent, else the
    /// session itself, so a session outside a root's tree only ever grows a tree of its own.
    pub(crate) fn learn(&mut self, notification: &SessionNotification) {
        let Some(known) = self.known.as_mut() else {
            return;
        };
        self.clock += 1;
        let now = self.clock;
        let sender = &notification.session_id;
        let root = match known.get_mut(sender) {
            Some(subagent) => {
                subagent.last_heard = now;
                subagent.root.clone()
            }
            None => sender.clone(),
        };
        if let SessionUpdate::SubagentUpdate(reported) = &notification.update {
            self.heard_of(&root, reported, now);
        }
    }

    /// Whether `session` is `root` or a subagent known to descend from it.
    pub(crate) fn belongs(&self, root: &SessionId, session: &SessionId) -> bool {
        session == root
            || self
                .known
                .as_ref()
                .and_then(|known| known.get(session))
                .is_some_and(|subagent| &subagent.root == root)
    }

    /// Whether `session` is a known subagent (of any root).
    pub(crate) fn is_known(&self, session: &SessionId) -> bool {
        self.known
            .as_ref()
            .is_some_and(|known| known.contains_key(session))
    }

    /// Record `child` as a working subagent of `root` without an announcement (adoption). Nothing is
    /// recorded when subagents are off, for the root itself, or for a subagent already known.
    pub(crate) fn adopt(&mut self, root: &SessionId, child: &SessionId) {
        if child == root || self.is_known(child) {
            return;
        }
        self.clock += 1;
        let now = self.clock;
        self.remember(root, child, false, now);
    }

    /// A `subagent_update` naming `reported.session_id`, sent within `root`'s tree. A later report
    /// on a known subagent only patches its metadata (title, state, ...), never who owns it, so the
    /// first announcement stands; and the root is never its own subagent.
    fn heard_of(&mut self, root: &SessionId, reported: &SubagentUpdate, now: u64) {
        let child = &reported.session_id;
        if child == root {
            return;
        }
        let idle = idle_in(reported);
        if let Some(subagent) = self.known.as_mut().and_then(|known| known.get_mut(child)) {
            subagent.last_heard = now;
            if let Some(idle) = idle {
                subagent.idle = idle;
            }
            return;
        }
        self.remember(root, child, idle.unwrap_or(false), now);
    }

    fn remember(&mut self, root: &SessionId, child: &SessionId, idle: bool, now: u64) {
        if self
            .known
            .as_ref()
            .is_some_and(|known| known.len() >= MAX_KNOWN_SUBAGENTS)
        {
            self.forget_one();
        }
        if let Some(known) = self.known.as_mut() {
            let subagent = Known {
                root: root.clone(),
                last_heard: now,
                idle,
            };
            known.insert(child.clone(), subagent);
        }
    }

    /// Make room for one more subagent: forget the one heard of least recently among those that
    /// went idle, or among all of them when none did.
    fn forget_one(&mut self) {
        let Some(known) = self.known.as_mut() else {
            return;
        };
        // `false` orders first: idle subagents (`!idle == false`) go before working ones.
        let Some((session, working)) = known
            .iter()
            .min_by_key(|(_, subagent)| (!subagent.idle, subagent.last_heard))
            .map(|(session, subagent)| (session.clone(), !subagent.idle))
        else {
            return;
        };
        known.remove(&session);
        if working && !self.working_forgotten {
            self.working_forgotten = true;
            tracing::warn!(
                limit = MAX_KNOWN_SUBAGENTS,
                "acp: more subagents at work than tracked; forgot the one heard of least recently \
                 until the agent reports on it again"
            );
        }
    }
}

/// What a `subagent_update` says of its subagent's work: `Some(true)` idle, `Some(false)` running,
/// waiting on the user or unknown, `None` when it does not say.
fn idle_in(reported: &SubagentUpdate) -> Option<bool> {
    match &reported.state {
        MaybeUndefined::Undefined => None,
        MaybeUndefined::Value(StateUpdate::Idle(_)) => Some(true),
        MaybeUndefined::Value(_) | MaybeUndefined::Null => Some(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announcement(on: &str, child: &str) -> SessionNotification {
        reported(on, child, serde_json::json!({ "state": "running" }))
    }

    fn reported(on: &str, child: &str, state: serde_json::Value) -> SessionNotification {
        notification(
            on,
            serde_json::json!({ "sessionUpdate": "subagent_update", "sessionId": child, "state": state }),
        )
    }

    fn message(on: &str) -> SessionNotification {
        notification(
            on,
            serde_json::json!({
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hi" }
            }),
        )
    }

    fn notification(on: &str, update: serde_json::Value) -> SessionNotification {
        SessionNotification::new(
            SessionId::new(on),
            serde_json::from_value(update).expect("a valid session update"),
        )
    }

    fn root() -> SessionId {
        SessionId::new("root")
    }

    fn id(session: &str) -> SessionId {
        SessionId::new(session)
    }

    #[test]
    fn with_subagents_off_only_the_root_belongs_and_announcements_teach_nothing() {
        let mut tree = SessionTree::root_only();
        tree.learn(&announcement("root", "child"));
        assert!(tree.belongs(&root(), &root()));
        assert!(!tree.belongs(&root(), &id("child")));
    }

    #[test]
    fn a_child_and_a_grandchild_belong_once_announced() {
        let mut tree = SessionTree::with_subagents();
        assert!(!tree.belongs(&root(), &id("child")), "unknown before");
        tree.learn(&announcement("root", "child"));
        assert!(tree.belongs(&root(), &id("child")));
        tree.learn(&announcement("child", "grandchild"));
        assert!(tree.belongs(&root(), &id("grandchild")));
    }

    #[test]
    fn a_session_outside_a_roots_tree_grows_only_a_tree_of_its_own() {
        let mut tree = SessionTree::with_subagents();
        tree.learn(&announcement("stranger", "child"));
        assert!(!tree.belongs(&root(), &id("child")));
        assert!(tree.belongs(&id("stranger"), &id("child")));
    }

    #[test]
    fn a_subagent_keeps_the_root_it_was_first_announced_under() {
        let mut tree = SessionTree::with_subagents();
        tree.learn(&announcement("root", "child"));
        tree.learn(&announcement("other-root", "child"));
        assert!(tree.belongs(&root(), &id("child")));
        assert!(!tree.belongs(&id("other-root"), &id("child")));
    }

    #[test]
    fn the_root_announced_as_a_subagent_stays_the_root() {
        let mut tree = SessionTree::with_subagents();
        tree.learn(&announcement("root", "root"));
        assert!(!tree.is_known(&root()));
    }

    #[test]
    fn an_adopted_child_belongs_without_an_announcement() {
        let mut tree = SessionTree::with_subagents();
        tree.adopt(&root(), &id("child"));
        assert!(tree.belongs(&root(), &id("child")));
        let mut off = SessionTree::root_only();
        off.adopt(&root(), &id("child"));
        assert!(!off.belongs(&root(), &id("child")));
    }

    /// Announce `count` working children of the root.
    fn announce_children(tree: &mut SessionTree, count: usize) -> Vec<SessionId> {
        (0..count)
            .map(|n| {
                let child = format!("child-{n}");
                tree.learn(&announcement("root", &child));
                id(&child)
            })
            .collect()
    }

    #[test]
    fn past_the_limit_an_idle_subagent_is_forgotten_before_a_working_one() {
        let mut tree = SessionTree::with_subagents();
        let children = announce_children(&mut tree, MAX_KNOWN_SUBAGENTS);
        tree.learn(&reported(
            "root",
            "child-100",
            serde_json::json!({
                "state": "idle", "stopReason": "end_turn"
            }),
        ));
        tree.learn(&announcement("root", "one-more"));
        assert!(tree.belongs(&root(), &id("one-more")));
        assert!(!tree.is_known(&children[100]), "the idle one made room");
        assert!(tree.is_known(&children[0]), "the oldest working one stays");
        assert!(!tree.working_forgotten);
    }

    #[test]
    fn past_the_limit_with_none_idle_the_one_heard_of_least_recently_is_forgotten() {
        let mut tree = SessionTree::with_subagents();
        let children = announce_children(&mut tree, MAX_KNOWN_SUBAGENTS);
        tree.learn(&message("child-0"));
        tree.learn(&announcement("root", "one-more"));
        assert!(tree.is_known(&children[0]), "it was heard from lately");
        assert!(!tree.is_known(&children[1]));
        assert!(tree.working_forgotten);
        tree.learn(&announcement("root", "child-1"));
        assert!(
            tree.belongs(&root(), &children[1]),
            "a report on a forgotten subagent teaches it again"
        );
    }
}
