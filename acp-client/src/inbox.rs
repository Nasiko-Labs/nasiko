//! A connection's inbox: everything the agent sends on it (its `session/update` notifications, and
//! the answers to the prompts that bracket them), kept in the order it was sent until a reader
//! takes it.
//!
//! A connection has at most one reader at a time: the running prompt
//! ([`TurnStream`](crate::TurnStream)) or a listener ([`ListenStream`](crate::ListenStream)).
//! Whatever arrives while neither reads stays here until one does, so nothing is lost between
//! prompts: a subagent that keeps working after the prompt is answered, or an agent that acts on
//! its own, is read by whoever reads next. A reader that stops (a listener its caller dropped, a
//! turn its caller hung up on) leaves what it did not take for the next one.
//!
//! # Why the queue is unbounded
//!
//! Holding a fast agent back would take back-pressure on the transport, and the SDK reads the
//! transport into an unbounded channel of its own however fast its handlers run. Stalling the
//! notification handler would therefore save no memory: the same frames would wait in the SDK's
//! queue instead, and the dispatch loop would stall behind them, so the answer to a request the
//! command loop is waiting on (a mode switch, a session load, the prompt itself) or a permission
//! request could not arrive until someone read the updates queued ahead of it. Whenever that
//! someone waits on the command loop, that is a deadlock. So nothing on the way in ever waits: the
//! handlers add here and return, and the queue's length is logged as it grows, so a reader that
//! has stopped reading is visible.
//!
//! # What is kept, and what a reader is given
//!
//! As each update arrives, the connection's [`SessionTree`] learns the subagents it announces, and
//! an update that is part of a `session/load`'s replay of the session's history is consumed there
//! and then, never queued (see [`crate::replay`]); the state kept from the replay (each subagent's
//! latest report, the command list) is queued when the load is answered, flagged as held. A reader
//! of a root session is then given, in the order the agent sent them:
//! - the updates of its root and of the subagents under it. A session outside that tree is a
//!   stranger and its updates are dropped (one root session per connection is the expected use);
//! - flagged as held, the updates that were waiting when it began to read, and the state a load
//!   restored: they are not news of this reader's watch. A mode or command notice among them says
//!   what is, not what changed (it is often the agent's answer to the caller's own `session/new` or
//!   mode switch), and the root's latest command list among them is given once more, after them;
//! - a turn's reading ends at its prompt's answer, which lands right after the last update the
//!   agent sent before answering. What comes after belongs to the next reader.

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use agent_client_protocol::v1::schema::{SessionId, SessionNotification, StopReason};
use tokio::sync::Notify;
use tokio::sync::futures::Notified;

use crate::async_tasks::AsyncTaskNotification;
use crate::commands::{AgentCommand, commands_in};
use crate::error::AcpError;
use crate::replay::{LoadId, Replay};
use crate::subagents::SessionTree;

/// The queue length from which its growth is logged, at this length and each doubling of it. Well
/// above what a turn leaves waiting before it is read, so it marks a reader that stopped reading.
const BACKLOG_WARNING: usize = 16 * 1024;

/// One reader of an inbox (a turn or a listener), for as long as it reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReaderId(u64);

/// What a reader reads for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    /// A prompt: it reads until its answer, and no one can take the inbox from it meanwhile.
    Turn,
    /// A listener: it reads until another reader takes the inbox over, or its caller stops.
    Listener,
}

/// What a reader took from the inbox.
#[derive(Debug)]
pub(crate) enum Taken {
    /// An update of the reader's sessions. `held` when it was waiting before the reader began to
    /// read, or restates state a load restored: either way, not news of this reader's watch.
    Update {
        notification: Box<SessionNotification>,
        held: bool,
    },
    /// A background task update of the reader's sessions, `held` as an update is.
    Task {
        task: Box<AsyncTaskNotification>,
        held: bool,
    },
    /// The root's latest command list among the held updates.
    Commands(Vec<AgentCommand>),
    /// The turn's prompt was answered: the turn's last item.
    Answered(Result<StopReason, AcpError>),
    /// Another reader took the inbox over.
    Displaced,
    /// Nothing is left, and nothing more will come.
    Closed,
}

/// The inbox one connection's handlers fill and its readers take from.
pub(crate) struct Inbox {
    state: Mutex<InboxState>,
    /// Woken whenever the inbox changes in a way a waiting reader must see.
    changed: Notify,
}

impl Inbox {
    /// An empty inbox whose readers read the sessions of `tree`.
    pub(crate) fn new(tree: SessionTree) -> Self {
        Self {
            state: Mutex::new(InboxState {
                queue: VecDeque::new(),
                tree,
                replay: None,
                reading: None,
                held_commands: None,
                next_id: 0,
                ending: Ending::Open,
            }),
            changed: Notify::new(),
        }
    }

    /// Add an update the agent sent (or one a permission request adds to its call). Never waits,
    /// so the SDK's dispatch loop never stalls on it. An update of a load's replay is consumed here.
    pub(crate) fn push_update(&self, notification: SessionNotification) {
        let queued = {
            let mut state = self.lock();
            let InboxState { replay, tree, .. } = &mut *state;
            let live = match replay.as_mut() {
                Some(replay) => replay.sift(notification, tree),
                None => Some(notification),
            };
            let Some(live) = live else {
                return;
            };
            state.enqueue(live, false)
        };
        if queued >= BACKLOG_WARNING && queued.is_power_of_two() {
            tracing::warn!(
                queued,
                "acp: the agent's updates are piling up unread; is the connection's reader reading?"
            );
        }
        self.changed.notify_waiters();
    }

    /// Add a background task update the agent sent, in its place among the updates. Never waits.
    /// A task is no part of a load's replay: it is queued as it comes.
    pub(crate) fn push_task(&self, task: AsyncTaskNotification) {
        self.lock().queue.push_back(Inbound::Task(Box::new(task)));
        self.changed.notify_waiters();
    }

    /// Add the answer to the prompt of the turn `turn`, after everything the agent sent before it.
    pub(crate) fn push_answer(&self, turn: ReaderId, result: Result<StopReason, AcpError>) {
        self.lock()
            .queue
            .push_back(Inbound::Answered { turn, result });
        self.changed.notify_waiters();
    }

    /// Mark a `session/load` of `session` as sent, before it is: what arrives from here until
    /// [`load_answered`](Self::load_answered) is sifted for its replay.
    pub(crate) fn load_sent(&self, session: SessionId) -> LoadId {
        let load = {
            let mut state = self.lock();
            let load = LoadId(state.next_id());
            // At most one load runs at a time; one still open was never answered, and ends here.
            if let Some(unanswered) = state.replay.replace(Replay::new(load, session)) {
                state.restore(unanswered);
            }
            load
        };
        self.changed.notify_waiters();
        load
    }

    /// Mark the load `load` as answered (or given up on): its replay ends, and the state kept from
    /// it is queued for the session's readers. Marking a load that already ended changes nothing.
    pub(crate) fn load_answered(&self, load: LoadId) {
        {
            let mut state = self.lock();
            let Some(replay) = state.replay.take_if(|replay| replay.load() == load) else {
                return;
            };
            state.restore(replay);
        }
        self.changed.notify_waiters();
    }

    /// The agent's input reached its end (clean EOF): a listener reads what is left and ends. A
    /// turn reads on to its answer, which the SDK still delivers, as the error every request still
    /// pending gets.
    pub(crate) fn input_ended(&self) {
        self.end(Ending::InputEnded);
    }

    /// The connection is gone: every reader reads what is left and ends.
    pub(crate) fn connection_ended(&self) {
        self.end(Ending::ConnectionEnded);
    }

    fn end(&self, ending: Ending) {
        {
            let mut state = self.lock();
            state.ending = state.ending.max(ending);
        }
        self.changed.notify_waiters();
    }

    /// Make a reader of `root`'s sessions for `role` the inbox's only reader. A listener reading
    /// now is displaced; a turn still reading is not, and the attach is refused. What is waiting
    /// now is the new reader's held backlog.
    pub(crate) fn attach(&self, role: Role, root: SessionId) -> Result<ReaderId, AcpError> {
        let id = {
            let mut state = self.lock();
            if state
                .reading
                .as_ref()
                .is_some_and(|reading| reading.role == Role::Turn)
            {
                return Err(AcpError::TurnInProgress);
            }
            let id = ReaderId(state.next_id());
            let held = state.queue.len();
            state.reading = Some(Reading {
                id,
                role,
                root,
                held,
            });
            id
        };
        // A listener this displaced learns it at once.
        self.changed.notify_waiters();
        Ok(id)
    }

    /// Stop `reader` reading, if it still is: what it did not take waits for the next reader.
    pub(crate) fn release(&self, reader: ReaderId) {
        let mut state = self.lock();
        if state
            .reading
            .as_ref()
            .is_some_and(|reading| reading.id == reader)
        {
            state.reading = None;
        }
    }

    /// Give `commands`, a command list of `root` a reader took but never passed on, to the root's
    /// next reader, as the latest list held.
    pub(crate) fn keep_commands(&self, root: &SessionId, commands: Vec<AgentCommand>) {
        self.lock().held_commands = Some((root.clone(), commands));
    }

    /// Read `children` as subagents of `root` from now on, as if they had been announced here.
    pub(crate) fn adopt(&self, root: &SessionId, children: impl IntoIterator<Item = SessionId>) {
        let mut state = self.lock();
        for child in children {
            state.tree.adopt(root, &child);
        }
    }

    /// The next thing for `reader`, by the rules in the module docs; `None` when there is nothing
    /// for it yet.
    pub(crate) fn take(&self, reader: ReaderId) -> Option<Taken> {
        self.lock().take(reader)
    }

    /// A future that completes on the next change a waiting reader must see. Enable it before
    /// [`take`](Self::take) finds nothing, so a change between the two is not missed.
    pub(crate) fn changed(&self) -> Notified<'_> {
        self.changed.notified()
    }

    fn lock(&self) -> MutexGuard<'_, InboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One thing the connection received, in its place among the rest.
#[derive(Debug)]
enum Inbound {
    /// A `session/update`. `restored` when it restates state a load's replay kept, rather than
    /// something the agent sent then. Boxed: a notification is far larger than an answer.
    Update {
        notification: Box<SessionNotification>,
        restored: bool,
    },
    /// A background task update (`async_tasks`).
    Task(Box<AsyncTaskNotification>),
    /// The answer to the prompt of the turn `turn`.
    Answered {
        turn: ReaderId,
        result: Result<StopReason, AcpError>,
    },
}

/// How far the connection has ended. Ordered: a later ending replaces an earlier one only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Ending {
    Open,
    InputEnded,
    ConnectionEnded,
}

/// The reader taking from the inbox now.
struct Reading {
    id: ReaderId,
    role: Role,
    root: SessionId,
    /// How many of the items at the front of the queue were already waiting when it attached.
    held: usize,
}

struct InboxState {
    queue: VecDeque<Inbound>,
    /// The subagent tree, learned as updates arrive and kept across readers, so a prompt, a
    /// listener and the next prompt read the same subagents.
    tree: SessionTree,
    /// The replay of the load in progress, if one is.
    replay: Option<Replay>,
    reading: Option<Reading>,
    /// A root's latest command list among updates its readers did not see arrive, until one of
    /// them is given it.
    held_commands: Option<(SessionId, Vec<AgentCommand>)>,
    next_id: u64,
    ending: Ending,
}

impl InboxState {
    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Queue `notification` for the readers, learning what it says of the subagent tree first.
    /// Returns the queue's length.
    fn enqueue(&mut self, notification: SessionNotification, restored: bool) -> usize {
        self.tree.learn(&notification);
        self.queue.push_back(Inbound::Update {
            notification: Box::new(notification),
            restored,
        });
        self.queue.len()
    }

    /// Queue the state `replay` kept, once its load is answered.
    fn restore(&mut self, replay: Replay) {
        for notification in replay.into_state() {
            self.enqueue(notification, true);
        }
    }

    fn take(&mut self, reader: ReaderId) -> Option<Taken> {
        loop {
            let Some(reading) = self.reading.as_ref().filter(|r| r.id == reader) else {
                return Some(Taken::Displaced);
            };
            let backlog = reading.held > 0;
            let role = reading.role;
            let root = reading.root.clone();
            if !backlog && let Some(commands) = self.take_held_commands(&root) {
                return Some(Taken::Commands(commands));
            }
            let Some(item) = self.queue.pop_front() else {
                return self.nothing_for(role);
            };
            if let Some(reading) = self.reading.as_mut() {
                reading.held = reading.held.saturating_sub(1);
            }
            match item {
                Inbound::Answered { turn, result } if turn == reader => {
                    self.reading = None;
                    return Some(Taken::Answered(result));
                }
                // The answer to a turn whose reader left early: its updates went on to whoever
                // read next, and its end is no news to them.
                Inbound::Answered { .. } => {}
                Inbound::Update {
                    notification,
                    restored,
                } => {
                    if let Some(update) = self.admit(&root, notification, backlog || restored) {
                        return Some(update);
                    }
                }
                Inbound::Task(task) => {
                    if self.tree.belongs(&root, &task.session_id) {
                        return Some(Taken::Task {
                            task,
                            held: backlog,
                        });
                    }
                    tracing::debug!(session = %task.session_id, %root, "acp: dropped a task update of a session outside the reader's tree");
                }
            }
        }
    }

    /// What an empty queue means to a reader in `role`: the end, or nothing yet.
    fn nothing_for(&self, role: Role) -> Option<Taken> {
        match (self.ending, role) {
            (Ending::ConnectionEnded, _) | (Ending::InputEnded, Role::Listener) => {
                Some(Taken::Closed)
            }
            _ => None,
        }
    }

    /// `notification` as the reader of `root`'s sessions is given it, if it is given it at all.
    fn admit(
        &mut self,
        root: &SessionId,
        notification: Box<SessionNotification>,
        held: bool,
    ) -> Option<Taken> {
        if !self.tree.belongs(root, &notification.session_id) {
            tracing::debug!(
                session = %notification.session_id,
                %root,
                "acp: dropped an update of a session outside the reader's tree"
            );
            return None;
        }
        if held {
            self.hold_commands(root, &notification);
        }
        Some(Taken::Update { notification, held })
    }

    /// Remember `notification`'s command list, when it is the root's, as the latest one held.
    fn hold_commands(&mut self, root: &SessionId, notification: &SessionNotification) {
        if &notification.session_id == root
            && let Some(commands) = commands_in(&notification.update)
        {
            self.held_commands = Some((root.clone(), commands));
        }
    }

    /// The latest command list held for `root`, given once.
    fn take_held_commands(&mut self, root: &SessionId) -> Option<Vec<AgentCommand>> {
        match self.held_commands.take() {
            Some((session, commands)) if &session == root => Some(commands),
            other => {
                self.held_commands = other;
                None
            }
        }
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

    fn announces(on: &str, child: &str) -> SessionNotification {
        notification(
            on,
            serde_json::json!({ "sessionUpdate": "subagent_update", "sessionId": child }),
        )
    }

    fn commands(session: &str, names: &[&str]) -> SessionNotification {
        let listed: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({ "name": name, "description": "d" }))
            .collect();
        notification(
            session,
            serde_json::json!({
                "sessionUpdate": "available_commands_update", "availableCommands": listed
            }),
        )
    }

    fn root() -> SessionId {
        SessionId::new("root")
    }

    fn inbox() -> Inbox {
        Inbox::new(SessionTree::with_subagents())
    }

    /// What `reader` takes until the inbox has nothing for it, as short descriptions.
    fn drain(inbox: &Inbox, reader: ReaderId) -> Vec<String> {
        let mut read = Vec::new();
        loop {
            let Some(taken) = inbox.take(reader) else {
                return read;
            };
            match taken {
                Taken::Update { notification, held } => read.push(format!(
                    "{}{}: {}",
                    if held { "held " } else { "" },
                    notification.session_id,
                    describe(&notification)
                )),
                Taken::Task { task, held } => read.push(format!(
                    "{}{}: task {:?}",
                    if held { "held " } else { "" },
                    task.session_id,
                    task.update
                )),
                Taken::Commands(commands) => read.push(format!(
                    "commands {}",
                    commands
                        .iter()
                        .map(|c| c.name.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                )),
                Taken::Answered(result) => read.push(format!("answered {result:?}")),
                Taken::Displaced => {
                    read.push("displaced".into());
                    return read;
                }
                Taken::Closed => {
                    read.push("closed".into());
                    return read;
                }
            }
        }
    }

    fn describe(notification: &SessionNotification) -> String {
        let value = serde_json::to_value(&notification.update).expect("serializable");
        match value["sessionUpdate"].as_str() {
            Some("agent_message_chunk") => value["content"]["text"].as_str().unwrap().to_owned(),
            Some("subagent_update") => format!("reports {}", value["sessionId"].as_str().unwrap()),
            Some(kind) => kind.to_owned(),
            None => value.to_string(),
        }
    }

    #[test]
    fn what_arrives_with_no_reader_waits_for_the_next_one_in_order_flagged_held() {
        let inbox = inbox();
        inbox.push_update(says("root", "one"));
        inbox.push_update(says("root", "two"));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        inbox.push_update(says("root", "three"));
        assert_eq!(
            drain(&inbox, listener),
            ["held root: one", "held root: two", "root: three"]
        );
    }

    #[test]
    fn the_latest_held_command_list_follows_the_held_updates_once() {
        let inbox = inbox();
        inbox.push_update(commands("root", &["init"]));
        inbox.push_update(commands("root", &["init", "review"]));
        inbox.push_update(commands("other", &["theirs"]));
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        inbox.push_update(commands("root", &["compact"]));
        assert_eq!(
            drain(&inbox, turn),
            [
                "held root: available_commands_update",
                "held root: available_commands_update",
                "commands init,review",
                "root: available_commands_update",
            ],
            "a live list is the reader's own news, and another session's is a stranger's"
        );
    }

    #[test]
    fn a_load_replay_is_consumed_as_it_arrives_and_its_state_is_queued_at_the_answer() {
        let inbox = inbox();
        inbox.adopt(&root(), [SessionId::new("kid")]);
        let load = inbox.load_sent(root());
        inbox.push_update(says("root", "old reply"));
        inbox.push_update(announces("root", "historic"));
        inbox.push_update(says("historic", "old work"));
        inbox.push_update(commands("root", &["init"]));
        inbox.push_update(says("kid", "live work"));
        assert_eq!(
            inbox.lock().queue.len(),
            1,
            "only the live update is queued while the load runs"
        );
        inbox.load_answered(load);
        inbox.push_update(says("root", "new"));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(
            drain(&inbox, listener),
            [
                "held kid: live work",
                "held root: reports historic",
                "held root: available_commands_update",
                "held root: new",
                "commands init",
            ]
        );
        inbox.push_update(says("historic", "after the load"));
        assert_eq!(
            drain(&inbox, listener),
            ["historic: after the load"],
            "a subagent the replay named is known once the load is answered"
        );
    }

    #[test]
    fn restored_state_is_held_even_for_a_reader_that_was_reading() {
        let inbox = inbox();
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        let load = inbox.load_sent(root());
        inbox.push_update(commands("root", &["init"]));
        inbox.load_answered(load);
        inbox.load_answered(load);
        assert_eq!(
            drain(&inbox, listener),
            ["held root: available_commands_update", "commands init"]
        );
    }

    #[test]
    fn what_a_session_sent_before_its_load_is_not_replay() {
        let inbox = inbox();
        inbox.push_update(says("root", "before"));
        let load = inbox.load_sent(root());
        inbox.push_update(says("root", "replayed"));
        inbox.load_answered(load);
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(drain(&inbox, listener), ["held root: before"]);
    }

    #[test]
    fn a_new_load_ends_one_never_answered() {
        let inbox = inbox();
        let first = inbox.load_sent(root());
        inbox.push_update(commands("root", &["first"]));
        let second = inbox.load_sent(root());
        inbox.load_answered(first);
        inbox.push_update(says("root", "replayed by the second"));
        inbox.load_answered(second);
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(
            drain(&inbox, listener),
            ["held root: available_commands_update", "commands first"]
        );
    }

    #[test]
    fn a_turn_ends_at_its_answer_and_the_rest_waits_for_the_next_reader() {
        let inbox = inbox();
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        inbox.push_update(says("root", "working"));
        inbox.push_answer(turn, Ok(StopReason::EndTurn));
        inbox.push_update(says("root", "after"));
        assert_eq!(
            drain(&inbox, turn),
            ["root: working", "answered Ok(EndTurn)", "displaced"]
        );
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(drain(&inbox, listener), ["held root: after"]);
    }

    #[test]
    fn a_listener_is_displaced_by_the_next_reader_and_a_running_turn_is_not() {
        let inbox = inbox();
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        assert_eq!(drain(&inbox, listener), ["displaced"]);
        assert!(matches!(
            inbox.attach(Role::Listener, root()),
            Err(AcpError::TurnInProgress)
        ));
        assert!(matches!(
            inbox.attach(Role::Turn, root()),
            Err(AcpError::TurnInProgress)
        ));
        inbox.release(turn);
        assert!(inbox.attach(Role::Listener, root()).is_ok());
    }

    #[test]
    fn the_answer_to_a_turn_whose_reader_left_is_skipped_and_its_updates_kept() {
        let inbox = inbox();
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        inbox.release(turn);
        inbox.push_update(says("root", "unread"));
        inbox.push_answer(turn, Ok(StopReason::EndTurn));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(drain(&inbox, listener), ["held root: unread"]);
    }

    #[test]
    fn the_subagent_tree_outlives_its_reader_and_strangers_are_dropped() {
        let inbox = inbox();
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        inbox.push_update(announces("root", "child"));
        inbox.push_answer(turn, Ok(StopReason::EndTurn));
        drain(&inbox, turn);
        inbox.push_update(says("child", "still working"));
        inbox.push_update(says("stranger", "lost"));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(drain(&inbox, listener), ["held child: still working"]);
    }

    #[test]
    fn a_task_update_keeps_its_place_and_a_strangers_is_dropped() {
        use crate::async_tasks::{AsyncTaskNotification, AsyncTaskUpdate};
        let task = |session: &str| AsyncTaskNotification {
            session_id: SessionId::new(session),
            update: AsyncTaskUpdate::State {
                id: "t".into(),
                state: "completed".into(),
                tool_call_id: None,
            },
        };
        let inbox = inbox();
        inbox.push_update(says("root", "before"));
        inbox.push_task(task("root"));
        inbox.push_task(task("stranger"));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        inbox.push_task(task("root"));
        let state = r#"State { id: "t", state: "completed", tool_call_id: None }"#;
        assert_eq!(
            drain(&inbox, listener),
            [
                "held root: before".to_owned(),
                format!("held root: task {state}"),
                format!("root: task {state}"),
            ]
        );
    }

    #[test]
    fn an_adopted_child_is_read_without_an_announcement() {
        let inbox = inbox();
        inbox.adopt(&root(), [SessionId::new("child")]);
        inbox.push_update(says("child", "from before the handover"));
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(
            drain(&inbox, listener),
            ["held child: from before the handover"]
        );
    }

    #[test]
    fn a_command_list_a_reader_never_passed_on_goes_to_the_next_reader() {
        let inbox = inbox();
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        let unread = commands_in(&commands("root", &["init"]).update).expect("a command list");
        inbox.keep_commands(&root(), unread);
        inbox.release(listener);
        let next = inbox.attach(Role::Listener, root()).unwrap();
        assert_eq!(drain(&inbox, next), ["commands init"]);
    }

    #[test]
    fn the_end_of_input_ends_a_listener_but_a_turn_waits_for_its_answer() {
        let inbox = inbox();
        let turn = inbox.attach(Role::Turn, root()).unwrap();
        inbox.input_ended();
        assert!(inbox.take(turn).is_none());
        inbox.connection_ended();
        assert!(matches!(inbox.take(turn), Some(Taken::Closed)));

        let inbox = self::inbox();
        let listener = inbox.attach(Role::Listener, root()).unwrap();
        inbox.push_update(says("root", "last words"));
        inbox.input_ended();
        assert_eq!(
            drain(&inbox, listener),
            ["root: last words", "closed"],
            "what is left is read first"
        );
    }
}
