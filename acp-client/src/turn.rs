//! Turn-level types: what a caller passes to open a session, and what streams
//! back while a prompt runs.

use std::path::PathBuf;

use agent_client_protocol::v1::schema::{McpServer, SessionId, SessionUpdate, StopReason};

use crate::async_tasks::AsyncTaskNotification;
use crate::commands::AgentCommand;
use crate::error::AcpError;
use crate::modes::SessionModes;
use crate::reader::{Read, Reader};

/// Parameters for `session/new`.
#[derive(Debug, Clone)]
pub struct NewSessionParams {
    /// Absolute working directory for the session (required by the protocol).
    pub cwd: PathBuf,
    /// MCP servers the agent should connect to. Empty for now; Issue 4 injects
    /// the Nasiko MCP gateway here with the session token in its headers.
    pub mcp_servers: Vec<McpServer>,
}

impl NewSessionParams {
    /// A session in `cwd` with no MCP servers.
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            mcp_servers: Vec::new(),
        }
    }

    /// Set the MCP servers for this session.
    pub fn with_mcp_servers(mut self, servers: Vec<McpServer>) -> Self {
        self.mcp_servers = servers;
        self
    }
}

/// An opened agent session (`session/new` or `session/load`): its id, and the modes the agent
/// advertised for it in that response (`None` when it advertised none). Later changes are read
/// with [`AcpConnection::modes`](crate::AcpConnection::modes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: SessionId,
    pub modes: Option<SessionModes>,
}

/// One event in a running turn (or, all but the terminal ones, of a listen:
/// [`ListenEvent`](crate::ListenEvent)).
///
/// A turn produces zero or more `Update`s, `ModeChanged`s and `CommandsAvailable`s followed by
/// exactly one terminal event (`Finished` or `Failed`). `SessionUpdate` is the SDK's own type, so
/// callers (telemetry, SSE translation) see the full detail, its `_meta` included.
#[derive(Debug)]
pub enum TurnEvent {
    /// A streamed `session/update` notification of the session the turn was prompted on (a
    /// subagent's arrive as [`SessionEvent::Subagent`]). Updates that were waiting unread when the
    /// stream began (sent while no prompt or listener read the connection) come first, in order;
    /// a `session/load`'s replay of the session's history is not among them. Boxed because
    /// `SessionUpdate` is large relative to the terminal variants.
    Update(Box<SessionUpdate>),
    /// The agent moved itself to another of its own modes while the stream read (a
    /// `current_mode_update`, or a `config_option_update` that carries the mode option). Sent right
    /// after the `Update` that carried it, which callers that render updates still receive. Not
    /// sent for an update that was waiting unread: that one says what the mode is (it is often the
    /// agent's answer to the caller's own switch), not that the agent changed it.
    ModeChanged {
        /// The agent mode it is in now.
        mode_id: String,
    },
    /// The commands the agent accepts now (an `available_commands_update`): the whole list, which
    /// replaces any earlier one. Sent right after the `Update` that carried it while the stream
    /// read. Of the lists that were waiting unread when it began (sent after `session/new`, in a
    /// `session/load` replay, or while no one read), the latest one is sent once, after the
    /// waiting updates.
    CommandsAvailable { commands: Vec<AgentCommand> },
    /// The turn ended; carries the agent's stop reason.
    Finished(StopReason),
    /// The turn failed (protocol error or dropped connection).
    Failed(AcpError),
}

impl TurnEvent {
    /// True for the terminal events (`Finished` / `Failed`).
    pub fn is_terminal(&self) -> bool {
        matches!(self, TurnEvent::Finished(_) | TurnEvent::Failed(_))
    }
}

/// One event of a turn read with [`TurnStream::recv_with_subagents`], or of a listen
/// ([`ListenEvent::Session`](crate::ListenEvent::Session)), with the session it came from.
#[derive(Debug)]
pub enum SessionEvent {
    /// An event of the session the turn was prompted on: everything [`TurnStream::recv`] yields,
    /// the terminal event included.
    Root(TurnEvent),
    /// A streamed `session/update` from one of the turn's subagents: a session the agent announced
    /// with a `subagent_update` on the root, or on another subagent (children have children).
    /// Read only when the connection offered subagents
    /// ([`AcpConnectConfig::subagents`](crate::AcpConnectConfig::subagents)).
    ///
    /// The announcement itself arrives as an update of the parent that sent it (a
    /// [`SessionUpdate::SubagentUpdate`] naming this `session_id`), so the tree and each
    /// subagent's title and state are read from the stream. A subagent's updates are passed on as
    /// they are: its mode or command list is not the root's, so none of them becomes a
    /// [`TurnEvent::ModeChanged`] or [`TurnEvent::CommandsAvailable`].
    Subagent {
        /// The subagent's own session id.
        session_id: SessionId,
        /// Boxed for the same reason as [`TurnEvent::Update`].
        update: Box<SessionUpdate>,
    },
    /// A background task update (the `asyncTasks` extension, read only when the connection
    /// declared it: [`AcpConnectConfig::async_tasks`](crate::AcpConnectConfig::async_tasks)), on the
    /// root session or a subagent's, as its `session_id` says. See [`crate::async_tasks`].
    AsyncTask(AsyncTaskNotification),
}

/// When an event's update came, relative to the stream that reads it
/// ([`TurnStream::recv_with_arrival`], [`ListenStream::recv_with_arrival`](crate::ListenStream::recv_with_arrival)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Arrival {
    /// It arrived while the stream read: the stream's own news. Every terminal event is live.
    Live,
    /// Not news of the stream's watch, so not its own activity: route it apart. Either it was
    /// waiting unread when the stream began (the agent sent it while no prompt or listener read
    /// the connection; in production, what the harness shim kept while no client was attached,
    /// such as a previous turn's background subagents or the agent acting on its own), or it
    /// restates state a `session/load` restored (each subagent's latest `subagent_update`, the
    /// command list). Held updates come before any live one of the same stream, except restored
    /// state, which comes where its load was answered. No `ModeChanged` or `CommandsAvailable` is
    /// derived from a held update; the latest held command list is one held `CommandsAvailable`,
    /// after the held updates.
    Held,
}

/// The stream of events for a single prompt. Drain with [`TurnStream::recv`]
/// until a terminal event arrives.
///
/// The turn reads what the agent sends on the connection from the moment it was prompted (and
/// what was waiting unread before it: [`Arrival::Held`]) up to the prompt's answer, which ends it.
/// Dropping the stream before then leaves what it did not read for the connection's next reader.
pub struct TurnStream {
    reader: Reader,
}

impl TurnStream {
    pub(crate) fn new(reader: Reader) -> Self {
        Self { reader }
    }

    /// Await the next event of the session the turn was prompted on, or `None` once the stream is
    /// exhausted. Its subagents' updates, when the connection offered subagents, and its background
    /// task updates are skipped; read them with [`recv_with_subagents`](Self::recv_with_subagents)
    /// instead. Cancel-safe.
    pub async fn recv(&mut self) -> Option<TurnEvent> {
        loop {
            match self.recv_with_subagents().await? {
                SessionEvent::Root(event) => return Some(event),
                SessionEvent::Subagent { .. } | SessionEvent::AsyncTask(_) => {}
            }
        }
    }

    /// Await the next event of the turn, its subagents' included, in the order the agent sent
    /// them; `None` once the stream is exhausted. Cancel-safe. Held updates come as any other: tell
    /// them apart with [`recv_with_arrival`](Self::recv_with_arrival).
    pub async fn recv_with_subagents(&mut self) -> Option<SessionEvent> {
        self.recv_with_arrival().await.map(|(event, _)| event)
    }

    /// [`recv_with_subagents`](Self::recv_with_subagents), with when each event's update came:
    /// [`Arrival::Held`] for what is not this turn's own activity. Cancel-safe.
    pub async fn recv_with_arrival(&mut self) -> Option<(SessionEvent, Arrival)> {
        let answered = |event| Some((SessionEvent::Root(event), Arrival::Live));
        match self.reader.next().await? {
            Read::Event(event, arrival) => Some((event, arrival)),
            Read::Answered(Ok(stop)) => answered(TurnEvent::Finished(stop)),
            Read::Answered(Err(error)) => answered(TurnEvent::Failed(error)),
            // A connection gone before the agent answered ends the stream with no terminal event.
            Read::Closed => None,
            Read::Yielded => {
                unreachable!(
                    "a running turn is never displaced: prompt and listen refuse while it reads"
                )
            }
        }
    }

    /// Convenience: drain the whole turn and return its stop reason,
    /// discarding the intermediate updates. Handy for tests and simple callers.
    pub async fn wait_for_stop(mut self) -> Result<StopReason, AcpError> {
        while let Some(event) = self.recv().await {
            match event {
                TurnEvent::Finished(reason) => return Ok(reason),
                TurnEvent::Failed(err) => return Err(err),
                TurnEvent::Update(_)
                | TurnEvent::ModeChanged { .. }
                | TurnEvent::CommandsAvailable { .. } => {}
            }
        }
        Err(AcpError::ConnectionClosed)
    }
}
