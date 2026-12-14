//! A turn's subagents (ACP `subagents`, offered on harness sessions): the sessions the agent opens
//! under the one the turn was prompted on, and what the turn's stream and its saved reply say of
//! them.
//!
//! The agent announces a child with a `subagent_update` on the child's parent (the turn's own
//! session, or another child); from then on the child's activity arrives under the child's own
//! session id (`TurnStream::recv_with_subagents`). The stream reports that activity as it reports
//! the turn's own, tagged with the child (`EventStream::subagent_update`). Beside it, a child is
//! described by:
//!
//! - its announcements: its title, its role (the announcement's description), its work state;
//! - its own `config_option_update`: the model it runs;
//! - the session messages between it and other sessions, on either transcript: the first one sent
//!   to it is the task it was given, the latest one it sent is its report;
//! - the tool call that launched it: a call that carries a `session` reference to it (ACP's session
//!   reference), made in its parent's transcript; else the call whose id its task's message took.
//!   Claude Code's adapter gives the message the launching Agent/Task call's id, and hides that
//!   call (the messages replace it) unless a permission request already showed it, so the id may
//!   name a call no `tool` event ever showed.
//!
//! [`SubagentLog`] folds those facts into the stream's `subagent` events, [`SubagentRecorder`] into
//! the reply row's `subagents`, and [`TurnSubagents`] tells the permission path which subagent
//! asked.
//!
//! A subagent's tool call goes by `<subagent session>:<call id>` everywhere off the ACP wire
//! ([`tool_key`]): every session numbers its own calls, so two sessions of a turn may use one id.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use agent_client_protocol::schema::MaybeUndefined;
use agent_client_protocol::v1::schema::{
    ContentBlock, SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory,
    SessionConfigSelectOptions, SessionId, SessionMessage, SessionMessageChunk, SessionUpdate,
    StateUpdate, SubagentUpdate, ToolCallContent,
};
use chrono::{DateTime, Utc};
use nasiko_acp_client::{CapturePolicy, TurnTelemetry};
use nasiko_types::{CodingAgentToolCall, CodingAgentToolCallStatus};
use serde::{Deserialize, Serialize};

use super::args;

/// Most subagents one turn reports and keeps. Past it a subagent's own activity is still streamed,
/// tagged with it, but it gets no `subagent` event and the reply row does not keep it.
pub(crate) const MAX_SUBAGENTS: usize = 50;
/// Most bytes of a subagent's task or report the stream sends and the reply row keeps; the rest is
/// cut, with an ellipsis.
pub(crate) const MAX_TEXT_BYTES: usize = 8 * 1024;
/// Most tool calls the reply row keeps of one subagent; `tool_call_count` counts them all.
pub(crate) const MAX_KEPT_TOOL_CALLS: usize = 100;
/// Most session messages remembered while their sender and recipient are read.
const MAX_MESSAGES: usize = 4 * MAX_SUBAGENTS;
/// The model option's id, for an agent that gives the option no `model` category.
const MODEL_OPTION_ID: &str = "model";
/// What a subagent's tool calls are attributed to in their telemetry accumulator.
const SUBAGENT_SOURCE: &str = "subagent";

/// The id of the tool call `acp_id` off the ACP wire: as it is for the turn's own session, prefixed
/// with the subagent's session for one of its subagents'.
pub fn tool_key(subagent: Option<&str>, acp_id: &str) -> String {
    match subagent {
        Some(child) => format!("{child}:{acp_id}"),
        None => acp_id.to_owned(),
    }
}

/// The subagent behind a permission request, as its approval names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asker {
    /// The subagent's session id.
    pub id: String,
    /// What its parent called it, when it said by the time it asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl Asker {
    /// The subagent a stored or streamed approval question names (its `subagent` field).
    pub(crate) fn of_question(question: &serde_json::Value) -> Option<Self> {
        serde_json::from_value(question.get("subagent")?.clone()).ok()
    }
}

/// Which session of a turn asked for permission: the turn's own, or one of its subagents. The
/// turn's driver fills it in, the root before the prompt goes out and each subagent's title as it
/// is announced; the permission delegate and the mode gate read it to name the subagent behind a
/// request. A request comes on the asking session, and that is all ACP says of who asked.
/// Cloning shares it.
#[derive(Clone, Debug, Default)]
pub struct TurnSubagents(Arc<Mutex<Directory>>);

#[derive(Debug, Default)]
struct Directory {
    /// The session the turn was prompted on; unknown until then, when every request is its own.
    root: Option<SessionId>,
    titles: HashMap<String, String>,
}

impl TurnSubagents {
    /// The turn is prompted on `root`: a request on any other session is a subagent's.
    pub fn set_root(&self, root: &SessionId) {
        self.lock().root = Some(root.clone());
    }

    /// A subagent was announced, or its announcement patched.
    pub fn learn(&self, update: &SubagentUpdate) {
        let id = update.session_id.0.to_string();
        let mut directory = self.lock();
        match update.title.as_opt_ref() {
            Some(Some(title))
                if directory.titles.len() < MAX_SUBAGENTS || directory.titles.contains_key(&id) =>
            {
                directory.titles.insert(id, title.clone());
            }
            Some(None) => {
                directory.titles.remove(&id);
            }
            _ => {}
        }
    }

    /// What a reply kept of a subagent says its title is: what an announcement of it would teach.
    fn name(&self, id: &str, title: &str) {
        let mut directory = self.lock();
        if directory.titles.len() < MAX_SUBAGENTS || directory.titles.contains_key(id) {
            directory.titles.insert(id.to_owned(), title.to_owned());
        }
    }

    /// The subagent `session` is; `None` for the turn's own session, or while the root is unknown.
    pub fn asker(&self, session: &SessionId) -> Option<Asker> {
        let directory = self.lock();
        if directory.root.as_ref().is_none_or(|root| root == session) {
            return None;
        }
        let id = session.0.to_string();
        Some(Asker {
            title: directory.titles.get(&id).cloned(),
            id,
        })
    }

    fn lock(&self) -> MutexGuard<'_, Directory> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What the stream says of one subagent (`event: "subagent"`): its whole current state, except its
/// task (`prompt`) and its `report`, each sent only when it changed. A client keeps one record per
/// `id`, takes an event's fields over its own, and keeps the `prompt` and `report` it holds when an
/// event carries none.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SubagentEvent {
    /// The subagent's session id: what its own events' `subagent` tag names.
    pub id: String,
    /// The session that announced it: `null` for the turn's own, else another subagent's `id`.
    pub parent_id: Option<String>,
    /// The tool call that launched it (see the module docs): in its parent's transcript, so for a
    /// subagent's subagent it is a subagent's tool id (`<parent>:<call>`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// What its parent says it is for (its type, as Claude Code's `Explore`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// ACP's work state: `running`, `idle`, `requires_action`, `unknown`, or an agent's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Why an `idle` subagent stopped: `end_turn`, `cancelled`, `error`, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    /// What failed, for `stop_reason: error`, masked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<SubagentModel>,
    /// When the stream first heard of it.
    pub started_at: DateTime<Utc>,
    /// When it last went idle; absent while it works.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    /// How many tool calls it has made so far.
    pub tool_calls: usize,
    /// The task it was given, cut to [`MAX_TEXT_BYTES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// What it reported back, cut to [`MAX_TEXT_BYTES`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
}

/// The model a subagent runs: the agent's value for it and that value's display name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubagentModel {
    pub id: String,
    pub name: String,
}

/// One subagent as the reply row keeps it (`coding_agent.subagents[]`). Its tool calls are its own
/// session's, with their ACP ids; the row masks them as it masks the turn's own.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct KeptSubagent {
    pub id: String,
    pub parent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_tool_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<SubagentModel>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub started_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report: Option<String>,
    /// Its first [`MAX_KEPT_TOOL_CALLS`] tool calls.
    pub tool_calls: Vec<CodingAgentToolCall>,
    pub tool_call_count: usize,
    /// Where in the reply's text it started (UTF-16 code units), for one the turn's own session
    /// announced; the reply's calls are placed the same way (`reply_offsets`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_offset: Option<usize>,
}

/// What is known of each subagent of a turn, folded from its updates.
#[derive(Debug, Default)]
pub(crate) struct SubagentLog {
    known: HashMap<String, Subagent>,
    /// Ids in the order they were announced.
    order: Vec<String>,
    /// Session messages by id. Both transcripts' views of one message share its id.
    messages: HashMap<String, Message>,
}

/// The subagents an update changed, and whether their task or report was among it. Handed back to
/// [`SubagentLog::events`] to say so.
#[derive(Debug, Default)]
pub(crate) struct Changes(Vec<Touched>);

#[derive(Debug, Default)]
struct Touched {
    id: String,
    prompt: bool,
    report: bool,
}

impl Changes {
    /// Whether no subagent changed.
    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn touch(&mut self, id: &str, what: Touched) {
        match self.0.iter_mut().find(|t| t.id == id) {
            Some(known) => {
                known.prompt |= what.prompt;
                known.report |= what.report;
            }
            None => self.0.push(Touched {
                id: id.to_owned(),
                ..what
            }),
        }
    }
}

#[derive(Debug)]
struct Subagent {
    id: String,
    parent_id: Option<String>,
    parent_tool: Option<ParentTool>,
    title: Option<String>,
    role: Option<String>,
    work: Option<WorkState>,
    model: Option<SubagentModel>,
    started_at: DateTime<Utc>,
    ended_at: Option<DateTime<Utc>>,
    prompt: Option<Delivered>,
    report: Option<Delivered>,
    tool_ids: HashSet<String>,
    /// Calls it made that a stream going on from an earlier one was told of but not by id (a
    /// launching reply keeps the first [`MAX_KEPT_TOOL_CALLS`]): counted, never matched.
    unlisted_calls: usize,
}

/// What a stream that goes on from an earlier one knows of a subagent from the start, so what it
/// says of the subagent goes on from what was said: when it started, what it is, the model it runs,
/// how it stands and the calls it made. A background phase's stream is told this by the turn that
/// launched it ([`SubagentRecorder::known`]); a phase taken up again later can be told it by the
/// reply that launched it ([`KnownSubagent::from_kept`]).
#[derive(Debug, Clone, PartialEq)]
pub struct KnownSubagent {
    pub id: String,
    pub parent_id: Option<String>,
    pub parent_tool_id: Option<String>,
    pub title: Option<String>,
    pub role: Option<String>,
    pub model: Option<SubagentModel>,
    pub state: Option<String>,
    pub stop_reason: Option<String>,
    pub started_at: DateTime<Utc>,
    pub ended_at: Option<DateTime<Utc>>,
    /// The ACP ids of the calls it made, as far as they are known.
    pub tool_ids: Vec<String>,
    /// How many calls it made: at least `tool_ids.len()`.
    pub tool_call_count: usize,
}

impl KnownSubagent {
    /// A subagent as a reply row keeps it (`coding_agent.subagents[]`, [`KeptSubagent`]); `None`
    /// for an entry with no id or no start.
    pub fn from_kept(kept: &serde_json::Value) -> Option<Self> {
        let text = |field: &str| kept[field].as_str().map(str::to_owned);
        let time = |field: &str| {
            kept[field]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
                .map(|at| at.with_timezone(&Utc))
        };
        let tool_ids: Vec<String> = kept["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|call| call["id"].as_str().map(str::to_owned))
            .collect();
        let model = kept["model"].as_object().and_then(|model| {
            Some(SubagentModel {
                id: model.get("id")?.as_str()?.to_owned(),
                name: model.get("name")?.as_str()?.to_owned(),
            })
        });
        let counted = kept["tool_call_count"]
            .as_u64()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or_default();
        Some(Self {
            id: text("id")?,
            parent_id: text("parent_id"),
            parent_tool_id: text("parent_tool_id"),
            title: text("title"),
            role: text("role"),
            model,
            state: text("state"),
            stop_reason: text("stop_reason"),
            started_at: time("started_at")?,
            ended_at: time("ended_at"),
            tool_call_count: counted.max(tool_ids.len()),
            tool_ids,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParentTool {
    id: String,
    /// Named by a session reference, which no message id overrides.
    by_reference: bool,
}

/// A work state as ACP reports it, flattened.
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkState {
    state: String,
    stop_reason: Option<String>,
    error: Option<String>,
}

/// A message's text, and which message it was.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Delivered {
    message_id: String,
    text: String,
}

#[derive(Debug, Default)]
struct Message {
    sender: Option<String>,
    recipient: Option<String>,
    text: String,
    /// The transcript whose chunks build the text: the same message can stream on the sender's
    /// transcript and on the recipient's, and is read once.
    chunked_on: Option<String>,
}

impl SubagentLog {
    /// Fold one update of the turn, from `transcript` (`None`: the turn's own session): which
    /// subagents it changed.
    pub(crate) fn observe(
        &mut self,
        transcript: Option<&str>,
        update: &SessionUpdate,
        now: DateTime<Utc>,
    ) -> Changes {
        match update {
            SessionUpdate::SubagentUpdate(announced) => self.announced(transcript, announced, now),
            SessionUpdate::ConfigOptionUpdate(config) => transcript
                .map(|child| self.configured(child, &config.config_options))
                .unwrap_or_default(),
            SessionUpdate::SessionMessage(message) => self.message(message),
            SessionUpdate::SessionMessageChunk(chunk) => self.chunk(transcript, chunk),
            SessionUpdate::ToolCall(call) => {
                self.tool_seen(transcript, &call.tool_call_id.0, Some(&call.content))
            }
            SessionUpdate::ToolCallUpdate(update) => self.tool_seen(
                transcript,
                &update.tool_call_id.0,
                update.fields.content.as_ref(),
            ),
            _ => Changes::default(),
        }
    }

    /// The `subagent` events that report `changes`.
    pub(crate) fn events(&self, changes: Changes) -> Vec<SubagentEvent> {
        changes
            .0
            .iter()
            .filter_map(|touched| Some(self.known.get(&touched.id)?.event(touched)))
            .collect()
    }

    /// Whether `id` is a subagent this log keeps.
    pub(crate) fn is_known(&self, id: &str) -> bool {
        self.known.contains_key(id)
    }

    /// Whether a subagent waits on a person (`requires_action`).
    pub(crate) fn any_asking(&self) -> bool {
        self.known.values().any(|subagent| {
            subagent
                .work
                .as_ref()
                .is_some_and(|work| work.state == "requires_action")
        })
    }

    /// The subagents still at work: `running`, or waiting on a person (`requires_action`). One
    /// whose state was never reported, or is `unknown` or an agent's own, is not counted.
    pub(crate) fn at_work(&self) -> HashSet<String> {
        self.known
            .values()
            .filter(|subagent| subagent.is_at_work())
            .map(|subagent| subagent.id.clone())
            .collect()
    }

    /// What `id`'s parent called it, when it is known and said.
    pub(crate) fn title(&self, id: &str) -> Option<&str> {
        self.known.get(id)?.title.as_deref()
    }

    /// A subagent announced on `parent`, or its announcement patched. A later announcement changes
    /// what it says, never who the parent is: the first one stands.
    fn announced(
        &mut self,
        parent: Option<&str>,
        update: &SubagentUpdate,
        now: DateTime<Utc>,
    ) -> Changes {
        let id = update.session_id.0.to_string();
        let mut changes = Changes::default();
        if parent == Some(id.as_str()) {
            return changes;
        }
        let mut changed = false;
        if !self.known.contains_key(&id) {
            if self.known.len() >= MAX_SUBAGENTS {
                return changes;
            }
            self.order.push(id.clone());
            self.known
                .insert(id.clone(), Subagent::new(&id, parent, now));
            changed = true;
        }
        let Some(subagent) = self.known.get_mut(&id) else {
            return changes;
        };
        changed |= patch(&mut subagent.title, &update.title);
        changed |= patch(&mut subagent.role, &update.description);
        if let Some(Some(state)) = update.state.as_opt_ref() {
            changed |= subagent.set_work(work_state(state), now);
        }
        if changed {
            changes.touch(&id, Touched::default());
        }
        changes
    }

    /// The subagent `child` reported its configuration: the model it runs.
    fn configured(&mut self, child: &str, options: &[SessionConfigOption]) -> Changes {
        let mut changes = Changes::default();
        let (Some(subagent), Some(model)) = (self.known.get_mut(child), model_of(options)) else {
            return changes;
        };
        if subagent.model.as_ref() != Some(&model) {
            subagent.model = Some(model);
            changes.touch(child, Touched::default());
        }
        changes
    }

    /// A session message's upsert: who sent it, to whom, and its whole content.
    fn message(&mut self, message: &SessionMessage) -> Changes {
        let id = message.message_id.0.to_string();
        let Some(entry) = self.message_entry(&id) else {
            return Changes::default();
        };
        patch_session(&mut entry.sender, &message.sender_session_id);
        patch_session(&mut entry.recipient, &message.recipient_session_id);
        match message.content.as_opt_ref() {
            Some(Some(blocks)) => {
                entry.text = text_of(blocks);
                keep_head(&mut entry.text);
            }
            Some(None) => entry.text.clear(),
            None => {}
        }
        self.classify(&id)
    }

    /// A piece of a session message's content, seen on `transcript`.
    fn chunk(&mut self, transcript: Option<&str>, chunk: &SessionMessageChunk) -> Changes {
        let ContentBlock::Text(text) = &chunk.content else {
            return Changes::default();
        };
        let id = chunk.message_id.0.to_string();
        let view = transcript.unwrap_or_default().to_owned();
        let Some(entry) = self.message_entry(&id) else {
            return Changes::default();
        };
        match &entry.chunked_on {
            Some(on) if *on != view => return Changes::default(),
            Some(_) => {}
            None => entry.chunked_on = Some(view),
        }
        if entry.text.len() <= MAX_TEXT_BYTES {
            entry.text.push_str(&text.text);
            keep_head(&mut entry.text);
        }
        self.classify(&id)
    }

    /// The message `id`, made if there is room for one more.
    fn message_entry(&mut self, id: &str) -> Option<&mut Message> {
        if !self.messages.contains_key(id) && self.messages.len() >= MAX_MESSAGES {
            return None;
        }
        Some(self.messages.entry(id.to_owned()).or_default())
    }

    /// What message `message_id` is to the subagents it names: a task to the one it was sent to,
    /// a report from the one that sent it. A message between a subagent and one of its own
    /// subagents is a task for the child or the child's report, never the other way round.
    fn classify(&mut self, message_id: &str) -> Changes {
        let mut changes = Changes::default();
        let Some(message) = self.messages.get(message_id) else {
            return changes;
        };
        let (sender, recipient) = (message.sender.as_deref(), message.recipient.as_deref());
        let is_child_of = |child: Option<&str>, parent: &str| {
            child
                .and_then(|child| self.known.get(child))
                .is_some_and(|child| child.parent_id.as_deref() == Some(parent))
        };
        let delegated_to = recipient.filter(|to| sender != Some(*to) && !is_child_of(sender, to));
        let reported_by =
            sender.filter(|from| recipient != Some(*from) && !is_child_of(recipient, from));
        if let Some(to) = delegated_to
            && let Some(subagent) = self.known.get_mut(to)
            && subagent.delegated(message_id, &message.text)
        {
            let prompt = Touched {
                prompt: true,
                ..Touched::default()
            };
            changes.touch(to, prompt);
        }
        if let Some(from) = reported_by
            && let Some(subagent) = self.known.get_mut(from)
            && subagent.reported(message_id, &message.text)
        {
            let report = Touched {
                report: true,
                ..Touched::default()
            };
            changes.touch(from, report);
        }
        changes
    }

    /// A tool call, or an update of one, in `transcript`: a subagent's call counts toward its
    /// calls, and a call that names a subagent's session in its content is the one that launched
    /// it when it was made in that subagent's parent's transcript.
    fn tool_seen(
        &mut self,
        transcript: Option<&str>,
        acp_id: &str,
        content: Option<&Vec<ToolCallContent>>,
    ) -> Changes {
        let mut changes = Changes::default();
        for reference in content.into_iter().flatten().filter_map(session_reference) {
            if let Some(subagent) = self.known.get_mut(reference)
                && subagent.parent_id.as_deref() == transcript
                && subagent.launched_by(tool_key(transcript, acp_id))
            {
                changes.touch(reference, Touched::default());
            }
        }
        if let Some(child) = transcript
            && let Some(subagent) = self.known.get_mut(child)
            && subagent.tool_ids.insert(acp_id.to_owned())
        {
            changes.touch(child, Touched::default());
        }
        changes
    }

    /// Start from `known`, what an earlier stream said of these subagents: one already known, or
    /// past [`MAX_SUBAGENTS`], is left out.
    pub(crate) fn seed(&mut self, known: &[KnownSubagent]) {
        for subagent in known {
            if self.known.contains_key(&subagent.id) || self.known.len() >= MAX_SUBAGENTS {
                continue;
            }
            self.order.push(subagent.id.clone());
            self.known
                .insert(subagent.id.clone(), Subagent::from_known(subagent));
        }
    }

    /// The subagents as a later stream is told of them, in the order they were announced.
    pub(crate) fn known_subagents(&self) -> Vec<KnownSubagent> {
        self.in_order().map(Subagent::known).collect()
    }

    /// The subagents in the order they were announced.
    fn in_order(&self) -> impl Iterator<Item = &Subagent> {
        self.order.iter().filter_map(|id| self.known.get(id))
    }
}

impl Subagent {
    fn new(id: &str, parent: Option<&str>, now: DateTime<Utc>) -> Self {
        Self {
            id: id.to_owned(),
            parent_id: parent.map(str::to_owned),
            parent_tool: None,
            title: None,
            role: None,
            work: None,
            model: None,
            started_at: now,
            ended_at: None,
            prompt: None,
            report: None,
            tool_ids: HashSet::new(),
            unlisted_calls: 0,
        }
    }

    /// `known`, as a stream going on from an earlier one is told of it.
    fn from_known(known: &KnownSubagent) -> Self {
        let tool_ids: HashSet<String> = known.tool_ids.iter().cloned().collect();
        Self {
            id: known.id.clone(),
            parent_id: known.parent_id.clone(),
            // As it was said: a later call naming it does not replace it.
            parent_tool: known.parent_tool_id.clone().map(|id| ParentTool {
                id,
                by_reference: true,
            }),
            title: known.title.clone(),
            role: known.role.clone(),
            work: known.state.clone().map(|state| WorkState {
                state,
                stop_reason: known.stop_reason.clone(),
                error: None,
            }),
            model: known.model.clone(),
            started_at: known.started_at,
            ended_at: known.ended_at,
            prompt: None,
            report: None,
            unlisted_calls: known.tool_call_count.saturating_sub(tool_ids.len()),
            tool_ids,
        }
    }

    /// What `self` is, as a later stream is told of it.
    fn known(&self) -> KnownSubagent {
        let work = self.work.as_ref();
        let mut tool_ids: Vec<String> = self.tool_ids.iter().cloned().collect();
        tool_ids.sort();
        KnownSubagent {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            parent_tool_id: self.parent_tool.as_ref().map(|tool| tool.id.clone()),
            title: self.title.clone(),
            role: self.role.clone(),
            model: self.model.clone(),
            state: work.map(|w| w.state.clone()),
            stop_reason: work.and_then(|w| w.stop_reason.clone()),
            started_at: self.started_at,
            ended_at: self.ended_at,
            tool_ids,
            tool_call_count: self.tool_calls(),
        }
    }

    /// How many calls it has made.
    fn tool_calls(&self) -> usize {
        self.tool_ids.len() + self.unlisted_calls
    }

    /// Whether it last reported working: `running` or `requires_action`.
    fn is_at_work(&self) -> bool {
        self.work
            .as_ref()
            .is_some_and(|work| matches!(work.state.as_str(), "running" | "requires_action"))
    }

    /// A new work state. Going idle ends a run; working again opens one.
    fn set_work(&mut self, work: WorkState, now: DateTime<Utc>) -> bool {
        if self.work.as_ref() == Some(&work) {
            return false;
        }
        match work.state.as_str() {
            "idle" => self.ended_at = Some(now),
            "running" | "requires_action" => self.ended_at = None,
            _ => {}
        }
        self.work = Some(work);
        true
    }

    /// A message sent to it. The first is the task it was given: a later one (more work for a
    /// subagent that went idle) does not replace it, but the first's text may still be streaming.
    /// Until a call names it by reference, the task's message id names the call that launched it.
    fn delegated(&mut self, message_id: &str, text: &str) -> bool {
        if let Some(first) = &self.prompt
            && (first.message_id != message_id || first.text == text)
        {
            return false;
        }
        self.prompt = Some(Delivered {
            message_id: message_id.to_owned(),
            text: text.to_owned(),
        });
        if self.parent_tool.is_none() {
            self.parent_tool = Some(ParentTool {
                id: tool_key(self.parent_id.as_deref(), message_id),
                by_reference: false,
            });
        }
        true
    }

    /// A message it sent: the latest one is its report.
    fn reported(&mut self, message_id: &str, text: &str) -> bool {
        let report = Delivered {
            message_id: message_id.to_owned(),
            text: text.to_owned(),
        };
        if self.report.as_ref() == Some(&report) {
            return false;
        }
        self.report = Some(report);
        true
    }

    /// A call in its parent's transcript names it: the first such call launched it.
    fn launched_by(&mut self, tool_id: String) -> bool {
        if self
            .parent_tool
            .as_ref()
            .is_some_and(|tool| tool.by_reference)
        {
            return false;
        }
        self.parent_tool = Some(ParentTool {
            id: tool_id,
            by_reference: true,
        });
        true
    }

    fn event(&self, touched: &Touched) -> SubagentEvent {
        let work = self.work.as_ref();
        SubagentEvent {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            parent_tool_id: self.parent_tool.as_ref().map(|tool| tool.id.clone()),
            title: self.title.clone(),
            role: self.role.clone(),
            state: work.map(|w| w.state.clone()),
            stop_reason: work.and_then(|w| w.stop_reason.clone()),
            error: work.and_then(|w| w.error.clone()),
            model: self.model.clone(),
            started_at: self.started_at,
            ended_at: self.ended_at,
            tool_calls: self.tool_calls(),
            prompt: touched
                .prompt
                .then(|| shown(self.prompt.as_ref()))
                .flatten(),
            report: touched
                .report
                .then(|| shown(self.report.as_ref()))
                .flatten(),
        }
    }

    fn kept(
        &self,
        tool_calls: Vec<CodingAgentToolCall>,
        reply_offset: Option<usize>,
    ) -> KeptSubagent {
        let work = self.work.as_ref();
        KeptSubagent {
            id: self.id.clone(),
            parent_id: self.parent_id.clone(),
            parent_tool_id: self.parent_tool.as_ref().map(|tool| tool.id.clone()),
            title: self.title.clone(),
            role: self.role.clone(),
            model: self.model.clone(),
            state: work.map(|w| w.state.clone()),
            stop_reason: work.and_then(|w| w.stop_reason.clone()),
            started_at: self.started_at,
            ended_at: self.ended_at,
            prompt: shown(self.prompt.as_ref()),
            report: shown(self.report.as_ref()),
            tool_calls: tool_calls.into_iter().take(MAX_KEPT_TOOL_CALLS).collect(),
            tool_call_count: self.tool_calls(),
            reply_offset,
        }
    }
}

/// The turn's driver's view of its background work: what the reply row keeps of its subagents and
/// of the background tasks it started (`coding::tasks`), and the [`TurnSubagents`] the permission
/// path reads, kept current from the same updates.
pub(crate) struct SubagentRecorder {
    directory: TurnSubagents,
    log: SubagentLog,
    /// The background tasks the reply keeps.
    tasks: super::tasks::TaskLog,
    /// Each kept subagent's tool calls, built as the turn's own are.
    calls: HashMap<String, TurnTelemetry>,
    /// The tool calls a reply kept of each subagent a recorder [`resumed`](Self::resumed) from it:
    /// what was heard of them before it, which its snapshot keeps.
    kept_calls: HashMap<String, Vec<CodingAgentToolCall>>,
}

impl SubagentRecorder {
    pub(crate) fn new(directory: TurnSubagents) -> Self {
        Self {
            directory,
            log: SubagentLog::default(),
            tasks: super::tasks::TaskLog::default(),
            calls: HashMap::new(),
            kept_calls: HashMap::new(),
        }
    }

    /// This recorder, going on from the background tasks a reply kept (`coding_agent.tasks`).
    pub(crate) fn with_tasks(mut self, kept: Vec<super::tasks::KeptTask>) -> Self {
        self.tasks = super::tasks::TaskLog::seeded(kept);
        self
    }

    /// Fold a background task update sent on the session of the subagent `parent` (`None`: the
    /// root). Whether what the reply keeps of the task changed.
    pub(crate) fn observe_task(
        &mut self,
        parent: Option<&str>,
        update: &nasiko_acp_client::AsyncTaskUpdate,
    ) -> bool {
        self.tasks.observe(parent, update, Utc::now()).is_some()
    }

    /// The task its turn's own call `id` left open stands for (`coding::tasks::of_open_call`),
    /// started `at`, recorded and as recorded; `None` past the reply's task limit.
    pub(crate) fn task_of_open_call(
        &mut self,
        id: &str,
        title: Option<&str>,
        at: chrono::DateTime<Utc>,
    ) -> Option<super::tasks::KeptTask> {
        let spawned = super::tasks::of_open_call(id, title);
        self.tasks.observe(None, &spawned, at);
        self.tasks.get(id).cloned()
    }

    /// Whether one of its background tasks still runs.
    pub(crate) fn tasks_running(&self) -> bool {
        self.tasks.any_running()
    }

    /// Its background tasks, as the reply row keeps them.
    pub(crate) fn kept_tasks(&self) -> Vec<super::tasks::KeptTask> {
        self.tasks.kept()
    }

    /// A recorder that goes on from the subagents a reply kept (`coding_agent.subagents`, as
    /// [`KeptSubagent`] wrote them), for a background phase taken up again on a new connection
    /// (`sessions::reattach`): its snapshot keeps what the reply kept of each (when it started, its
    /// task, its report, the calls it listed) and adds what is heard from now on, and `directory`
    /// learns their titles, so a request of theirs names them. An entry with no id or no start is
    /// left out, as [`KnownSubagent::from_kept`] leaves it.
    pub(crate) fn resumed(directory: TurnSubagents, kept: &[serde_json::Value]) -> Self {
        let mut recorder = Self::new(directory);
        for stored in kept {
            recorder.resume_one(stored);
        }
        recorder
    }

    fn resume_one(&mut self, stored: &serde_json::Value) {
        let Some(known) = KnownSubagent::from_kept(stored) else {
            return;
        };
        self.log.seed(std::slice::from_ref(&known));
        // Past `MAX_SUBAGENTS` the log keeps nothing more, as for one announced live.
        let Some(subagent) = self.log.known.get_mut(&known.id) else {
            return;
        };
        subagent.prompt = kept_text(stored, "prompt");
        subagent.report = kept_text(stored, "report");
        if let Some(title) = &known.title {
            self.directory.name(&known.id, title);
        }
        let calls: Vec<CodingAgentToolCall> = stored["tool_calls"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|call| serde_json::from_value(call.clone()).ok())
            .collect();
        if !calls.is_empty() {
            self.kept_calls.insert(known.id, calls);
        }
    }

    /// Fold one update of the turn, from `transcript` (`None`: the turn's own session). Whether
    /// what the reply row keeps of a subagent changed (its state, its report, a new call, ...).
    pub(crate) fn observe(&mut self, transcript: Option<&str>, update: &SessionUpdate) -> bool {
        let now = Utc::now();
        if let SessionUpdate::SubagentUpdate(announced) = update {
            self.directory.learn(announced);
        }
        let changed = !self.log.observe(transcript, update, now).is_empty();
        let is_call = matches!(
            update,
            SessionUpdate::ToolCall(_) | SessionUpdate::ToolCallUpdate(_)
        );
        if let Some(child) = transcript.filter(|child| is_call && self.log.is_known(child)) {
            self.calls
                .entry(child.to_owned())
                .or_insert_with(|| tool_call_record(child, now))
                .observe(update, now);
        }
        changed
    }

    /// The subagents still at work ([`SubagentLog::at_work`]).
    pub(crate) fn at_work(&self) -> HashSet<String> {
        self.log.at_work()
    }

    /// The subagents as a later stream is told of them ([`KnownSubagent`]).
    pub(crate) fn known(&self) -> Vec<KnownSubagent> {
        self.log.known_subagents()
    }

    /// Whether a subagent waits on a person (`requires_action`).
    pub(crate) fn any_asking(&self) -> bool {
        self.log.any_asking()
    }

    /// Whether `session` is a subagent this recorder keeps.
    pub(crate) fn knows(&self, session: &str) -> bool {
        self.log.is_known(session)
    }

    /// The subagents as the reply row keeps them, in the order they were announced, as they stand
    /// now: a reply whose subagents work on after it is rewritten with this while they do
    /// (`sessions::background`). `places` says where in the reply's text each one the turn's own
    /// session announced started.
    pub(crate) fn snapshot(&self, places: &HashMap<String, usize>) -> Vec<KeptSubagent> {
        let now = Utc::now();
        self.log
            .in_order()
            .map(|subagent| {
                let heard = self
                    .calls
                    .get(&subagent.id)
                    .cloned()
                    .and_then(|record| record.finish(now).ok())
                    .map(|event| event.turn.tool_calls)
                    .unwrap_or_default();
                let calls = with_kept_calls(self.kept_calls.get(&subagent.id), heard);
                subagent.kept(calls, places.get(&subagent.id).copied())
            })
            .collect()
    }
}

/// A subagent's calls for its reply: those the reply kept before a phase was taken up again, each
/// as it stands now when it was heard of since, then the calls heard since that it did not keep.
fn with_kept_calls(
    kept: Option<&Vec<CodingAgentToolCall>>,
    heard: Vec<CodingAgentToolCall>,
) -> Vec<CodingAgentToolCall> {
    let Some(kept) = kept else {
        return heard;
    };
    let mut calls: Vec<CodingAgentToolCall> = kept
        .iter()
        .map(
            |call| match heard.iter().find(|fresh| fresh.id == call.id) {
                Some(fresh) => brought_up_to_date(call, fresh),
                None => call.clone(),
            },
        )
        .collect();
    calls.extend(
        heard
            .into_iter()
            .filter(|fresh| kept.iter().all(|call| call.id != fresh.id)),
    );
    calls
}

/// `kept` with how `fresh`, an update heard of the same call since, says it stands: what it is
/// (its name, its kind) stays as kept, since an update of a call the stream never saw announced
/// knows neither.
fn brought_up_to_date(
    kept: &CodingAgentToolCall,
    fresh: &CodingAgentToolCall,
) -> CodingAgentToolCall {
    let mut call = kept.clone();
    if fresh.status != CodingAgentToolCallStatus::Unknown {
        call.status = fresh.status;
    }
    call.ended_at = fresh.ended_at.or(kept.ended_at);
    call.duration_ms = fresh.duration_ms.or(kept.duration_ms);
    call
}

/// A task or report a reply kept, as the log holds one: its message unknown, so a later message
/// with the same text is no news, and a later task (more work for it) does not replace it.
fn kept_text(stored: &serde_json::Value, field: &str) -> Option<Delivered> {
    stored[field].as_str().map(|text| Delivered {
        message_id: String::new(),
        text: text.to_owned(),
    })
}

/// An accumulator for one subagent's tool calls: the one the turn's own calls are built with, so
/// both are recorded alike. Metadata only, so no argument or output is held for the row.
fn tool_call_record(child: &str, now: DateTime<Utc>) -> TurnTelemetry {
    TurnTelemetry::new(
        SUBAGENT_SOURCE,
        SUBAGENT_SOURCE,
        child,
        child,
        String::new(),
        CapturePolicy::MetadataOnly,
        now,
    )
}

/// Apply an ACP patch to `field`: a value replaces it, `null` clears it, absent leaves it. Whether
/// it changed.
fn patch(field: &mut Option<String>, patch: &MaybeUndefined<String>) -> bool {
    let new = match patch.as_opt_ref() {
        None => return false,
        Some(value) => value.cloned(),
    };
    if *field == new {
        return false;
    }
    *field = new;
    true
}

/// [`patch`] for a session id.
fn patch_session(field: &mut Option<String>, patch: &MaybeUndefined<SessionId>) {
    if let Some(value) = patch.as_opt_ref() {
        *field = value.map(|id| id.0.to_string());
    }
}

/// A work state's name, stop reason and error, read from its wire form: the state and its stop
/// reason are open enums, so an agent's own values pass through.
fn work_state(state: &StateUpdate) -> WorkState {
    let wire = serde_json::to_value(state).unwrap_or_default();
    let text = |pointer: &str| wire.pointer(pointer).and_then(|v| v.as_str());
    WorkState {
        state: text("/state").unwrap_or("unknown").to_owned(),
        stop_reason: text("/stopReason").map(str::to_owned),
        error: text("/error/message").map(args::mask_text),
    }
}

/// The model a configuration names: its `model` select's current value, and that value's name.
fn model_of(options: &[SessionConfigOption]) -> Option<SubagentModel> {
    let option = options
        .iter()
        .find(|option| option.category == Some(SessionConfigOptionCategory::Model))
        .or_else(|| {
            options
                .iter()
                .find(|option| &*option.id.0 == MODEL_OPTION_ID)
        })?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    let id = select.current_value.0.to_string();
    let name = select_names(&select.options)
        .into_iter()
        .find(|(value, _)| *value == id)
        .map_or_else(|| id.clone(), |(_, name)| name);
    Some(SubagentModel { id, name })
}

/// Every value of a select, with its name, grouped or not.
fn select_names(options: &SessionConfigSelectOptions) -> Vec<(String, String)> {
    let pair = |option: &agent_client_protocol::v1::schema::SessionConfigSelectOption| {
        (option.value.0.to_string(), option.name.clone())
    };
    match options {
        SessionConfigSelectOptions::Ungrouped(list) => list.iter().map(pair).collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .map(pair)
            .collect(),
        _ => Vec::new(),
    }
}

/// The session a tool call's content refers to, if this item is a session reference.
fn session_reference(content: &ToolCallContent) -> Option<&str> {
    match content {
        ToolCallContent::Session(reference) => Some(&reference.session_id.0),
        _ => None,
    }
}

/// The text of a message's content: its text blocks, in order.
fn text_of(blocks: &[ContentBlock]) -> String {
    blocks
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(text) => Some(text.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Keep no more of `text` than [`shown`] can use: the cap, and a character past it so the cut is
/// marked.
fn keep_head(text: &mut String) {
    if text.len() <= MAX_TEXT_BYTES + 1 {
        return;
    }
    let mut end = MAX_TEXT_BYTES + 1;
    while !text.is_char_boundary(end) {
        end += 1;
    }
    text.truncate(end);
}

/// A task's or report's text as it leaves the server: cut to [`MAX_TEXT_BYTES`].
fn shown(delivered: Option<&Delivered>) -> Option<String> {
    delivered.map(|d| args::cut(&d.text, MAX_TEXT_BYTES))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn update(value: serde_json::Value) -> SessionUpdate {
        serde_json::from_value(value).expect("a valid session update")
    }

    fn announce(child: &str, extra: serde_json::Value) -> SessionUpdate {
        let mut value = json!({ "sessionUpdate": "subagent_update", "sessionId": child });
        if let (Some(fields), Some(more)) = (value.as_object_mut(), extra.as_object()) {
            fields.extend(more.clone());
        }
        update(value)
    }

    fn message(id: &str, from: &str, to: &str, text: &str) -> SessionUpdate {
        update(json!({
            "sessionUpdate": "session_message", "messageId": id,
            "senderSessionId": from, "recipientSessionId": to,
            "content": [{ "type": "text", "text": text }]
        }))
    }

    fn model_option(value: &str, name: &str) -> SessionUpdate {
        update(json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": value, "options": [{ "value": value, "name": name }]
            }]
        }))
    }

    fn tool_call(id: &str, content: serde_json::Value) -> SessionUpdate {
        update(json!({
            "sessionUpdate": "tool_call", "toolCallId": id, "title": "Read a.rs", "content": content
        }))
    }

    /// Fold `updates` (each with the transcript it came on) and return every event they made.
    fn fold(
        log: &mut SubagentLog,
        updates: &[(Option<&str>, SessionUpdate)],
    ) -> Vec<SubagentEvent> {
        updates
            .iter()
            .flat_map(|(on, u)| {
                let changes = log.observe(*on, u, Utc::now());
                log.events(changes)
            })
            .collect()
    }

    #[test]
    fn an_announcement_is_a_subagent_with_its_title_role_and_state() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[(
                None,
                announce(
                    "agent-1",
                    json!({ "title": "Find the router", "description": "Explore",
                            "state": { "state": "running" } }),
                ),
            )],
        );
        assert_eq!(events.len(), 1);
        let event = &events[0];
        assert_eq!(event.id, "agent-1");
        assert_eq!(event.parent_id, None, "announced on the turn's own session");
        assert_eq!(event.title.as_deref(), Some("Find the router"));
        assert_eq!(event.role.as_deref(), Some("Explore"));
        assert_eq!(event.state.as_deref(), Some("running"));
        assert_eq!(event.ended_at, None);
        assert_eq!(event.tool_calls, 0);
    }

    #[test]
    fn a_repeated_announcement_that_changes_nothing_sends_nothing() {
        let mut log = SubagentLog::default();
        let once = announce("agent-1", json!({ "title": "t" }));
        assert_eq!(fold(&mut log, &[(None, once.clone())]).len(), 1);
        assert!(fold(&mut log, &[(None, once)]).is_empty());
    }

    #[test]
    fn going_idle_ends_the_run_with_its_stop_reason_and_masked_error() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (
                    None,
                    announce("a", json!({ "state": { "state": "running" } })),
                ),
                (
                    None,
                    announce(
                        "a",
                        json!({ "state": { "state": "idle", "stopReason": "error",
                                "error": { "code": -32603, "message": "token sk-live-abcdefghijklmnop1234 refused" } } }),
                    ),
                ),
            ],
        );
        let ended = events.last().unwrap();
        assert_eq!(ended.state.as_deref(), Some("idle"));
        assert_eq!(ended.stop_reason.as_deref(), Some("error"));
        assert!(ended.ended_at.is_some());
        let error = ended.error.as_deref().unwrap();
        assert!(!error.contains("abcdefghijklmnop1234"), "{error}");
    }

    #[test]
    fn a_grandchild_names_the_subagent_that_announced_it() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), announce("grandchild", json!({}))),
            ],
        );
        assert_eq!(events[1].id, "grandchild");
        assert_eq!(events[1].parent_id.as_deref(), Some("child"));
    }

    #[test]
    fn the_first_parent_stands_and_a_session_is_never_its_own_subagent() {
        let mut log = SubagentLog::default();
        fold(&mut log, &[(None, announce("child", json!({})))]);
        let events = fold(
            &mut log,
            &[
                (
                    Some("other"),
                    announce("child", json!({ "title": "renamed" })),
                ),
                (Some("x"), announce("x", json!({}))),
            ],
        );
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].parent_id, None);
        assert_eq!(events[0].title.as_deref(), Some("renamed"));
        assert!(!log.is_known("x"));
    }

    #[test]
    fn the_model_comes_from_the_subagents_own_configuration() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (None, model_option("root-model", "Root")),
                (Some("child"), model_option("claude-haiku", "Haiku")),
            ],
        );
        assert_eq!(
            events.len(),
            2,
            "the root's own configuration is not a subagent's"
        );
        assert_eq!(
            events[1].model,
            Some(SubagentModel {
                id: "claude-haiku".into(),
                name: "Haiku".into()
            })
        );
    }

    #[test]
    fn the_task_is_the_first_message_to_it_and_the_report_the_latest_from_it() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (
                    Some("child"),
                    message("toolu_1", "root", "child", "Find the router."),
                ),
                // The parent's view of the same message, as Claude's adapter also sends it.
                (
                    None,
                    message("toolu_1", "root", "child", "Find the router."),
                ),
                (
                    Some("child"),
                    message("toolu_9", "root", "child", "Now the tests too."),
                ),
                (
                    None,
                    message("toolu_1:reply", "child", "root", "It is in src/router.rs."),
                ),
            ],
        );
        let tasks: Vec<_> = events.iter().filter_map(|e| e.prompt.as_deref()).collect();
        assert_eq!(tasks, ["Find the router."], "one task, sent once");
        let reports: Vec<_> = events.iter().filter_map(|e| e.report.as_deref()).collect();
        assert_eq!(reports, ["It is in src/router.rs."]);
        let last = events.last().unwrap();
        assert_eq!(last.parent_tool_id.as_deref(), Some("toolu_1"));
        assert_eq!(
            last.prompt, None,
            "a field that did not change is not sent again"
        );
    }

    #[test]
    fn a_streamed_message_is_read_once_whichever_transcripts_carry_it() {
        let mut log = SubagentLog::default();
        let chunk = |text: &str| {
            update(json!({
                "sessionUpdate": "session_message_chunk", "messageId": "m1",
                "content": { "type": "text", "text": text }
            }))
        };
        let participants = update(json!({
            "sessionUpdate": "session_message", "messageId": "m1",
            "senderSessionId": "child", "recipientSessionId": "root"
        }));
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), chunk("Found ")),
                (None, chunk("Found ")),
                (Some("child"), participants),
                (Some("child"), chunk("it.")),
                (None, chunk("it.")),
            ],
        );
        assert_eq!(events.last().unwrap().report.as_deref(), Some("Found it."));
    }

    #[test]
    fn a_task_past_the_cap_is_cut_and_marked() {
        let mut log = SubagentLog::default();
        let long = "é".repeat(MAX_TEXT_BYTES);
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), message("m", "root", "child", &long)),
            ],
        );
        let prompt = events[1].prompt.as_deref().unwrap();
        assert!(prompt.len() <= MAX_TEXT_BYTES + '…'.len_utf8());
        assert!(prompt.ends_with('…'));
    }

    #[test]
    fn a_shown_call_that_names_the_subagent_is_its_parent_tool_over_the_message_id() {
        let mut log = SubagentLog::default();
        let reference = json!([{ "type": "session", "sessionId": "child" }]);
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), message("msg-1", "root", "child", "task")),
                (None, tool_call("call_agent", reference.clone())),
                // A later call that only operates on it (a message to it) does not move the link.
                (None, tool_call("call_send", reference)),
            ],
        );
        assert_eq!(
            events.last().unwrap().parent_tool_id.as_deref(),
            Some("call_agent")
        );
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn a_grandchilds_launching_call_is_its_parents_namespaced_call() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), announce("grandchild", json!({}))),
                (
                    Some("grandchild"),
                    message("toolu_7", "child", "grandchild", "go"),
                ),
                (
                    Some("child"),
                    message("toolu_7:reply", "grandchild", "child", "done"),
                ),
            ],
        );
        let grandchild: Vec<_> = events.iter().filter(|e| e.id == "grandchild").collect();
        assert_eq!(
            grandchild.last().unwrap().parent_tool_id.as_deref(),
            Some("child:toolu_7")
        );
        assert_eq!(grandchild[1].prompt.as_deref(), Some("go"));
        assert_eq!(grandchild[2].report.as_deref(), Some("done"));
        assert!(
            events
                .iter()
                .filter(|e| e.id == "child")
                .all(|e| e.prompt.is_none() && e.report.is_none()),
            "the task the child gave and the report it got are its grandchild's"
        );
    }

    #[test]
    fn a_subagents_distinct_tool_calls_are_counted() {
        let mut log = SubagentLog::default();
        let events = fold(
            &mut log,
            &[
                (None, announce("child", json!({}))),
                (Some("child"), tool_call("c1", json!([]))),
                (Some("child"), tool_call("c1", json!([]))),
                (Some("child"), tool_call("c2", json!([]))),
                (None, tool_call("root-call", json!([]))),
            ],
        );
        assert_eq!(events.len(), 3, "a repeat of a known call changes nothing");
        assert_eq!(events.last().unwrap().tool_calls, 2);
    }

    #[test]
    fn only_a_subagent_that_last_reported_working_is_at_work() {
        let mut recorder = SubagentRecorder::new(TurnSubagents::default());
        let state = |id: &str, state: &str| announce(id, json!({ "state": { "state": state } }));
        recorder.observe(None, &state("running", "running"));
        recorder.observe(None, &state("asking", "requires_action"));
        recorder.observe(None, &state("done", "idle"));
        recorder.observe(None, &state("odd", "unknown"));
        recorder.observe(None, &announce("silent", json!({})));
        assert_eq!(
            recorder.at_work(),
            HashSet::from(["running".to_owned(), "asking".to_owned()])
        );
        assert!(
            recorder.observe(None, &state("running", "idle")),
            "a change of state is news"
        );
        assert!(!recorder.observe(None, &state("running", "idle")));
        assert_eq!(recorder.at_work(), HashSet::from(["asking".to_owned()]));
    }

    #[test]
    fn subagents_past_the_cap_are_not_kept() {
        let mut log = SubagentLog::default();
        for n in 0..=MAX_SUBAGENTS {
            log.observe(None, &announce(&format!("a{n}"), json!({})), Utc::now());
        }
        assert!(log.is_known("a0"));
        assert!(!log.is_known(&format!("a{MAX_SUBAGENTS}")));
    }

    #[test]
    fn the_directory_names_a_subagent_only_once_the_root_is_known() {
        let directory = TurnSubagents::default();
        let child = SessionId::new("child");
        assert_eq!(
            directory.asker(&child),
            None,
            "no root yet: every request is the turn's"
        );
        directory.set_root(&SessionId::new("root"));
        assert_eq!(directory.asker(&SessionId::new("root")), None);
        assert_eq!(
            directory.asker(&child),
            Some(Asker {
                id: "child".into(),
                title: None
            })
        );
        let SessionUpdate::SubagentUpdate(announced) =
            announce("child", json!({ "title": "Scout" }))
        else {
            unreachable!()
        };
        directory.learn(&announced);
        assert_eq!(
            directory.asker(&child).and_then(|a| a.title).as_deref(),
            Some("Scout")
        );
    }

    #[test]
    fn a_question_names_its_asker_and_a_tool_key_its_session() {
        let question = json!({ "subagent": { "id": "child", "title": "Scout" } });
        let asker = Asker::of_question(&question).unwrap();
        assert_eq!(asker.title.as_deref(), Some("Scout"));
        assert_eq!(tool_key(Some(&asker.id), "toolu_1"), "child:toolu_1");
        assert_eq!(tool_key(None, "toolu_1"), "toolu_1");
        assert_eq!(Asker::of_question(&json!({})), None);
    }

    #[test]
    fn the_recorder_keeps_each_subagent_with_its_calls_and_place() {
        let directory = TurnSubagents::default();
        directory.set_root(&SessionId::new("root"));
        let mut recorder = SubagentRecorder::new(directory.clone());
        recorder.observe(
            None,
            &announce(
                "child",
                json!({ "title": "Scout", "description": "Explore" }),
            ),
        );
        recorder.observe(Some("child"), &model_option("haiku", "Haiku"));
        recorder.observe(Some("child"), &message("toolu_1", "root", "child", "look"));
        recorder.observe(Some("child"), &tool_call("c1", json!([])));
        recorder.observe(
            Some("child"),
            &update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed" })),
        );
        recorder.observe(None, &message("toolu_1:reply", "child", "root", "found"));
        assert_eq!(
            directory
                .asker(&SessionId::new("child"))
                .and_then(|a| a.title)
                .as_deref(),
            Some("Scout"),
            "the directory learns from the same updates"
        );
        let kept = recorder.snapshot(&HashMap::from([("child".to_owned(), 7)]));
        assert_eq!(kept.len(), 1);
        let child = serde_json::to_value(&kept[0]).unwrap();
        assert_eq!(child["id"], "child");
        assert_eq!(child["parent_id"], serde_json::Value::Null);
        assert_eq!(child["parent_tool_id"], "toolu_1");
        assert_eq!(child["title"], "Scout");
        assert_eq!(child["role"], "Explore");
        assert_eq!(child["model"], json!({ "id": "haiku", "name": "Haiku" }));
        assert_eq!(child["prompt"], "look");
        assert_eq!(child["report"], "found");
        assert_eq!(child["tool_call_count"], 1);
        assert_eq!(child["tool_calls"][0]["id"], "c1");
        assert_eq!(child["tool_calls"][0]["status"], "succeeded");
        assert_eq!(child["reply_offset"], 7);
    }

    /// A phase taken up again on a new connection goes on from what its reply kept: its snapshot
    /// is the reply's until news comes, then the reply's with the news; a call it kept is brought
    /// up to date, never listed twice; and its requests are named for it.
    #[test]
    fn a_resumed_recorder_keeps_what_the_reply_kept_and_adds_the_news() {
        let mut first = SubagentRecorder::new(TurnSubagents::default());
        first.observe(
            None,
            &announce(
                "child",
                json!({ "title": "Scout", "description": "Explore", "state": { "state": "running" } }),
            ),
        );
        first.observe(Some("child"), &message("toolu_1", "root", "child", "look"));
        first.observe(
            Some("child"),
            &update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Read a.rs", "status": "in_progress" })),
        );
        let kept: Vec<serde_json::Value> = first
            .snapshot(&HashMap::new())
            .iter()
            .map(|subagent| serde_json::to_value(subagent).unwrap())
            .collect();

        let directory = TurnSubagents::default();
        directory.set_root(&SessionId::new("root"));
        let mut resumed = SubagentRecorder::resumed(directory.clone(), &kept);
        let again: Vec<serde_json::Value> = resumed
            .snapshot(&HashMap::new())
            .iter()
            .map(|subagent| serde_json::to_value(subagent).unwrap())
            .collect();
        assert_eq!(again, kept, "nothing heard: the reply as it was");
        assert_eq!(resumed.at_work(), HashSet::from(["child".to_owned()]));
        assert_eq!(
            directory
                .asker(&SessionId::new("child"))
                .and_then(|asker| asker.title)
                .as_deref(),
            Some("Scout")
        );

        resumed.observe(
            Some("child"),
            &update(json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "completed" })),
        );
        resumed.observe(
            Some("child"),
            &update(json!({ "sessionUpdate": "tool_call", "toolCallId": "c2", "title": "Run ls", "status": "completed" })),
        );
        resumed.observe(None, &message("toolu_1:reply", "child", "root", "found"));
        resumed.observe(
            None,
            &announce(
                "child",
                json!({ "state": { "state": "idle", "stopReason": "end_turn" } }),
            ),
        );
        let child = serde_json::to_value(&resumed.snapshot(&HashMap::new())[0]).unwrap();
        assert_eq!(child["state"], "idle");
        assert_eq!(child["prompt"], "look", "its task stays");
        assert_eq!(child["report"], "found");
        assert_eq!(child["started_at"], kept[0]["started_at"]);
        let calls: Vec<(&str, &str)> = child["tool_calls"]
            .as_array()
            .unwrap()
            .iter()
            .map(|call| {
                (
                    call["id"].as_str().unwrap(),
                    call["status"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(calls, [("c1", "succeeded"), ("c2", "succeeded")]);
        assert_eq!(
            child["tool_calls"][0]["name"],
            kept[0]["tool_calls"][0]["name"]
        );
        assert_eq!(child["tool_call_count"], 2);
        assert!(resumed.at_work().is_empty());
    }
}
