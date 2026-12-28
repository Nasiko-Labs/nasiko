//! End-to-end coding-agent turn execution.
//!
//! Joins the three pieces built separately:
//!   - the container runtime's per-session stdio attach,
//!   - the ACP client that speaks JSON-RPC to the agent,
//!   - the session lifecycle lease/registry ([`super::lifecycle`]).
//!
//! One [`run_turn`] call: take the one-active-turn lease, make sure the agent
//! container is up, open a stdio pipe into a fresh per-session process, bridge it
//! to an `AcpConnection`, send the prompt, and stream the agent's updates back —
//! renewing the lease while the turn runs and releasing it when the turn ends.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::OnceLock;
use std::time::Duration;

use agent_client_protocol::ByteStreams;
use agent_client_protocol::v1::schema::{HttpHeader, McpServer, McpServerHttp, SessionId};
use chrono::Utc;
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, AcpError, Arrival, CapturePolicy, NewSessionParams,
    PermissionPolicy, SessionEvent, SessionUpdate, TurnEvent, TurnStream, TurnTelemetry,
};
use nasiko_runtime::{ContainerId, DeploymentSpec, RuntimeState, SessionAttach};
use nasiko_types::CodingAgentToolCall;
use nasiko_types::coding_agent::CODING_AGENT_TOOL_CALLS_MAX;
use tokio::sync::mpsc;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::lifecycle::{self, SessionRuntimeState, TurnLease};
use super::modes::event::ModeEvent;
use super::modes::gate::{GateSpec, ModeGate};
use super::questions::{
    Rejection, SessionQuestions, TurnQuestions, may_carry_feedback, note_passed_on,
    prompt_with_feedback,
};
use super::subagents::{KeptSubagent, SubagentRecorder, TurnSubagents};
use crate::state::AppState;

/// What [`run_turn`] needs to drive one turn.
///
/// The coding-agent *registration* model — how an image, launch command, and
/// owner are chosen for a session — is a separate concern; this struct is the
/// contract that model must satisfy, so the turn path stays agnostic to it.
pub struct CodingTurnRequest {
    /// The chat session (A2A contextId) — the `chat_sessions` primary key.
    pub session_id: String,
    /// Fully-specified container for the agent. Deployed idempotently, so a warm
    /// (already-running) container is reused and a parked one is started.
    pub spec: DeploymentSpec,
    /// The argv the container execs per session, e.g. `["opencode", "acp"]`.
    pub acp_command: Vec<String>,
    /// Per-session environment for the agent process. The session credential
    /// that binds the agent's calls to this user and flow is delivered here
    /// (as the agent's LLM-router key), rather than baked into the image.
    pub env: std::collections::HashMap<String, String>,
    /// The user the turn runs for, when known. Used to attribute the turn's
    /// telemetry event; `None` skips telemetry (the turn still runs).
    pub user_id: Option<uuid::Uuid>,
    /// The user's prompt for this turn.
    pub prompt: String,
    /// The session-bound token (NAS-839) for this turn, if the platform is
    /// configured to mint one. When present it is handed to the agent as its MCP
    /// gateway credential via `session/new`'s `mcpServers` (and to its model
    /// calls via [`env`](Self::env)); the gateway and router verify it instead
    /// of inferring identity from a `traceparent`.
    pub session_token: Option<String>,
    /// The minted token's revocation coordinates, when a token was minted. The
    /// turn revokes this `jti` when it ends, so the per-turn credential dies with
    /// the turn rather than lingering its full TTL inside the container (a copy
    /// that escaped the agent process can't then be replayed).
    pub session_token_id: Option<super::revocation::RevokedTokenId>,
    /// Whether this agent gates its tool use behind human approval (NAS-842).
    /// When set, the turn drives the agent with a [`HitlPermissionDelegate`]
    /// instead of auto-approving every permission request.
    pub hitl_enabled: bool,
}

/// What the coding-turn SSE layer consumes: either a raw ACP [`TurnEvent`], or a
/// control-plane notice that the turn is now blocked on a human HITL decision.
///
/// The HITL permission delegate runs off the ACP event loop and so never
/// produces a `TurnEvent`; without this the SSE stream would simply hang while a
/// human is asked. [`CodingTurnEvent::AwaitingApproval`] surfaces the pending
/// `hitl_requests` id to the client (as a `TASK_STATE_INPUT_REQUIRED` event — see
/// [`super::sse`]) so it can resolve it via `POST /api/hitl/{id}/resolve`.
pub enum CodingTurnEvent {
    /// A streamed ACP turn event (agent text, tool call, completion, failure).
    Turn(TurnEvent),
    /// A streamed update of one of the turn's subagents (`session_id`, its own session): its
    /// activity, or a subagent of its own. Non-terminal; the subagent's announcement itself is an
    /// update of its parent's.
    Subagent {
        session_id: String,
        update: Box<SessionUpdate>,
    },
    /// A background phase: a change to a tool call the turn that launched it left open, that
    /// turn's call going on (`metadata`-free: its `tool` event is marked `turn_call`), never work of
    /// the agent's own cycle. Non-terminal.
    TurnCall(Box<agent_client_protocol::v1::schema::ToolCallUpdate>),
    /// A background task the server knows whole: one a call the turn left open stands for
    /// (`coding::tasks::of_open_call`). Non-terminal.
    TaskKnown(Box<super::tasks::KeptTask>),
    /// A background task update (`coding::tasks`), sent on the session of the subagent `parent`
    /// (`None`: the turn's own). Non-terminal.
    Task {
        parent: Option<String>,
        update: nasiko_acp_client::AsyncTaskUpdate,
    },
    /// A tool-permission request is awaiting a human decision. Carries the
    /// `hitl_requests` id to resolve and the question payload (the tool call and
    /// the offered options) so the chat UI can render the approve/reject card
    /// inline from the stream — not just via the Waiting-queue poll.
    AwaitingApproval {
        hitl_id: uuid::Uuid,
        question: serde_json::Value,
        /// The turn's deadline, which ends the wait if no one answers first.
        expires_at: Option<chrono::DateTime<Utc>>,
    },
    /// A pending approval ended: answered, expired or cancelled. Non-terminal; the turn goes on.
    ApprovalSettled(super::events::ApprovalSettled),
    /// Something the client should know about the session's mode: it was applied, the agent
    /// changed its own, or the gate refused a tool call. Non-terminal.
    Mode(ModeEvent),
    /// Nasiko learned more of a command it runs for the agent (ACP `terminal/*`): what it is,
    /// what it wrote, how it ended, and the decision that let it run. Non-terminal.
    Terminal {
        block: super::events::TerminalBlock,
        authorization: Option<super::events::Authorization>,
    },
    /// Nasiko decided a write the agent asked it to make (ACP `fs/write_text_file`). Non-terminal.
    FileDecided {
        path: String,
        authorization: super::events::Authorization,
    },
    /// The agent took a person's message into the running turn, saved as `message_id`
    /// (`POST /api/sessions/{id}/steer`). Non-terminal.
    Steered {
        message_id: uuid::Uuid,
        text: String,
    },
    /// The turn ended because the caller cancelled the task (`tasks/cancel`). Terminal.
    Canceled,
    /// The turn's subagents work on after its answer, and a background phase follows them on the
    /// turn's connection (`sessions::background`) as the A2A task `task_id`, whose stream starts
    /// from `seed`: what the turn's stream said of its subagents. Sent right before the turn's
    /// terminal event; the turn's stream names the task at once, and on its terminal frame.
    /// Non-terminal.
    Background {
        task_id: String,
        seed: Box<super::events::StreamSeed>,
    },
    /// A background phase: the agent began a cycle of its own on the root session with `update`,
    /// whose first frame marks the cycle (`metadata.background_cycle`). Non-terminal.
    CycleOpened {
        cycle: CycleStart,
        update: Box<SessionUpdate>,
    },
    /// A background phase: the agent's cycle `cycle_id`, started by `origin`, was saved as the
    /// assistant message `message_id` (`None`: nothing of it was kept). Non-terminal.
    CycleSaved {
        cycle_id: String,
        origin: CycleOrigin,
        message_id: Option<uuid::Uuid>,
    },
    /// The background phase ended, for `reason`. Terminal.
    BackgroundEnded { reason: BackgroundEnd },
    /// The background phase gave its session up for another connection to take it up again under
    /// the same task id (its replica stops, or another replica took it up): its stream ends with
    /// no terminal frame, so a client following it reads on where it is taken up. Terminal.
    BackgroundReleased,
}

/// Why a background phase ended, as its clients read it (`background_ended.reason`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundEnd {
    /// Every subagent and the root went idle.
    Done,
    /// A new message took the session over; the subagents went on under its turn.
    HandedOver,
    /// It listened for `HARNESS_BACKGROUND_MAX_SECS`; the subagents go on.
    TimedOut,
    /// Nothing came for `HARNESS_BACKGROUND_IDLE_SECS`; the subagents go on.
    Idle,
    /// Its subagents were stopped (`tasks/cancel`, a suspend, a delete), or it lost its connection
    /// or its session.
    Stopped,
}

impl BackgroundEnd {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::HandedOver => "handed_over",
            Self::TimedOut => "timed_out",
            Self::Idle => "idle",
            Self::Stopped => "stopped",
        }
    }
}

/// A cycle of the agent's own as it opens: its id on the background phase's stream, and when.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CycleStart {
    pub id: String,
    pub started_at: chrono::DateTime<Utc>,
}

impl CodingTurnEvent {
    /// Whether the event ends the turn's stream: the turn finished, failed or was cancelled, or
    /// the background phase ended.
    pub fn is_terminal(&self) -> bool {
        match self {
            Self::Turn(event) => event.is_terminal(),
            Self::Canceled | Self::BackgroundEnded { .. } | Self::BackgroundReleased => true,
            _ => false,
        }
    }
}

/// Why a turn could not be started.
#[derive(Debug, thiserror::Error)]
pub enum CodingTurnError {
    /// Another turn already holds this session's lock (one turn at a time).
    #[error("another turn is already running for this session")]
    Busy,
    /// The last turn's subagents still work in its background phase, which holds the session.
    #[error(
        "background agents are still working on this session's last turn; wait for them to finish, then send the message again"
    )]
    BackgroundBusy,
    /// The session's mode needs its agent restarted to ask before acting, which would stop the
    /// background agents still at work in its sandbox (`sessions::background::restarts`).
    #[error(
        "the session's mode needs its agent restarted to ask before acting, which would stop the background agents still at work; wait for them to finish, or suspend the session to stop them, then send the message again"
    )]
    BackgroundRunning,
    /// A suspend claim took this turn's lease and fence while it was starting; the turn stops
    /// before touching the sandbox and the client may retry once the suspend settles.
    #[error("the session is being suspended")]
    Superseded,
    /// The agent container never reached a serving state in time.
    #[error("agent container did not become ready in time")]
    NotReady,
    /// The turn needs the Nasiko MCP gateway (a session token + gateway URL are
    /// configured) but the agent did not advertise HTTP MCP support at
    /// `initialize`. We refuse rather than hand the agent a transport it would
    /// silently ignore, leaving it toolless with no clear cause.
    #[error("agent does not support HTTP MCP, required to attach the Nasiko gateway")]
    McpGatewayUnsupported,
    /// The turn could not be set up for a reason that is neither the runtime nor ACP: no session
    /// credential, an unusable catalog entry, a sandbox that offers the wrong transport.
    #[error("harness turn setup failed: {0}")]
    Setup(String),
    /// This server is not set up to run the turn: no session-signing secret, or a harness that is
    /// switched off. The message names what to change and is safe to show the caller, so it is
    /// answered as `503` with the message, never as an internal error.
    #[error("{0}")]
    NotConfigured(String),
    /// The user's harness agent already runs as many sessions as it may, and every other one is in
    /// use, so none could be suspended to make room (`sessions::room`): a turn or a background
    /// phase runs in it, it is starting, or its files or app preview were used in the last few
    /// minutes. Safe to show the caller, who can stop a turn or suspend a session.
    #[error(
        "all your running sessions of this harness are in use (working, starting, or their files or app preview were just used); stop a running turn or suspend a session, then try again"
    )]
    SessionLimit,
    #[error(transparent)]
    Runtime(#[from] nasiko_runtime::RuntimeError),
    #[error(transparent)]
    Acp(#[from] nasiko_acp_client::AcpError),
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// What the caller is told when coding sessions cannot run because no session-signing secret is set.
pub const SESSIONS_NOT_CONFIGURED: &str =
    "Coding sessions are not configured on this server (AGENT_JWT_SECRET is not set)";

impl CodingTurnError {
    /// A session credential could not be minted. A missing secret is a setup fault the caller can
    /// be told about; any other failure stays an internal setup error.
    pub fn from_credential(what: &str, error: nasiko_session_token::SessionTokenError) -> Self {
        match error {
            nasiko_session_token::SessionTokenError::SecretNotConfigured => {
                Self::NotConfigured(SESSIONS_NOT_CONFIGURED.to_owned())
            }
            other => Self::Setup(format!("{what}: {other}")),
        }
    }
}

/// How long to wait for a freshly-deployed container to report `Running` before
/// giving up on the attach (the cold path).
const READINESS_TIMEOUT: Duration = Duration::from_secs(60);
const READINESS_POLL: Duration = Duration::from_millis(500);

/// Run one coding-agent turn end to end.
///
/// Returns a receiver that yields the agent's [`TurnEvent`]s until a terminal
/// one. The turn's lease is held and renewed in the background for as long as the
/// turn runs, and released when it ends (which also stamps `last_turn_at`).
pub async fn run_turn(
    state: &AppState,
    req: CodingTurnRequest,
) -> Result<mpsc::UnboundedReceiver<CodingTurnEvent>, CodingTurnError> {
    let owner = replica_id();
    let turn_id = uuid::Uuid::new_v4().to_string();
    let lease_secs = state.config.coding_agent_turn_lease_secs;

    // One turn at a time per session: refuse rather than run a second concurrent
    // turn against the same agent process.
    let lease = lifecycle::acquire_turn(&state.db, &req.session_id, owner, &turn_id, lease_secs)
        .await?
        .ok_or(CodingTurnError::Busy)?;

    // Past this point a failure must release the lease, or the session would be
    // wedged until the lease lapses.
    match start_turn(state, &req, &lease, &turn_id).await {
        Ok(rx) => Ok(rx),
        Err(e) => {
            let _ = lifecycle::release_turn(&state.db, &lease).await;
            // `session/new` may already have handed the token to the container,
            // so a failed turn must still revoke it — the success path revokes in
            // `drive_turn`, but that never runs here.
            if let Some(id) = &req.session_token_id {
                let _ = super::revocation::revoke_session_token(&state.db, &id.jti, id.expires_at)
                    .await;
            }
            Err(e)
        }
    }
}

/// Everything between acquiring the lease and handing back the event stream.
async fn start_turn(
    state: &AppState,
    req: &CodingTurnRequest,
    lease: &TurnLease,
    turn_id: &str,
) -> Result<mpsc::UnboundedReceiver<CodingTurnEvent>, CodingTurnError> {
    let container_id = req.spec.container_id.clone();
    let handle = container_id.as_str().to_owned();

    // Make sure the container is up: deploy() is idempotent, so the warm path
    // (already running) is a near no-op and the cold path starts it. Then wait
    // for Running before attaching — a pod/container mid-start can't be exec'd.
    lifecycle::set_runtime_state(
        &state.db,
        &req.session_id,
        SessionRuntimeState::Starting,
        Some(&handle),
    )
    .await?;
    state.runtime.deploy(&req.spec).await?;
    wait_for_running(state, &container_id).await?;
    lifecycle::set_runtime_state(
        &state.db,
        &req.session_id,
        SessionRuntimeState::Running,
        None,
    )
    .await?;

    // Open the per-session stdio pipe, then bridge the runtime's tokio
    // AsyncRead/AsyncWrite halves to the futures-io the ACP SDK's ByteStreams
    // transport wants. ByteStreams::new(outgoing, incoming): outgoing is what we
    // write to the agent (its stdin), incoming is what we read (its stdout).
    //
    // The agent works out of the writable mount root (`/workspace`); how on-disk
    // state is partitioned per session is internal to the ACP agent, not ours, so
    // we deliberately do not carve a per-session subdirectory here. `session_label`
    // is an opaque, filesystem/shell-safe identifier carried only for tracing.
    let session_label = safe_session_label(&req.session_id);
    let attach = SessionAttach {
        session_id: session_label,
        command: req.acp_command.clone(),
        env: req.env.clone(),
    };
    let stdio = state.runtime.attach_stdio(&container_id, attach).await?;
    let transport = ByteStreams::new(stdio.stdin.compat_write(), stdio.stdout.compat());

    // Create the SSE channel up front so the HITL permission delegate (built
    // inside the connection below) can push `AwaitingApproval` notices onto the
    // same stream the turn's updates flow through — it runs off the ACP loop and
    // has no `TurnEvent` of its own to carry the pause.
    let (out_tx, out_rx) = mpsc::unbounded_channel::<CodingTurnEvent>();
    let questions = TurnQuestions::default();
    let conn = AcpConnection::connect(
        transport,
        AcpConnectConfig {
            permission_policy: hitl_permission_policy(
                state,
                policy_input(req, questions.clone(), state.config.agent_call_timeout_secs),
                out_tx.clone(),
            ),
            ..Default::default()
        },
    )
    .await?;

    // Open the agent session in the writable mount root (the same directory the
    // attach cd'd the process into), then send the prompt. Session-scoped file
    // layout is the ACP agent's own concern — the platform hands it one workspace.
    //
    // Cold-path restore: if this session already has an agent-side id from an
    // earlier turn *and* the agent advertised `session/load`, load it so the
    // agent resumes its conversation state instead of starting fresh. Otherwise
    // open a new session and record its id for next time.
    let cwd = std::path::PathBuf::from(DeploymentSpec::DEFAULT_WRITABLE_PATH);
    // Only attach the gateway over a transport the agent advertised — otherwise
    // fail loud instead of leaving the agent silently toolless.
    let params = session_params(state, &req.session_token, cwd, conn.capabilities().mcp_http)?;
    let acp_session = open_acp_session(&state.db, &conn, lease, params).await?;
    if req.hitl_enabled
        && super::proxy::classify_image(&req.spec.image)
            == Some(super::proxy::CodingAgentKind::Codex)
    {
        hold_codex_to_asking(&conn, &acp_session).await?;
    }

    // Accumulate a telemetry event from the turn's updates (NAS-841), attributed
    // to the user the proxy resolved. Metadata-only: the proxy already wrote the
    // chat session + user message, so this records the tool/turn metadata the
    // OTLP outbox exports without duplicating content.
    let telemetry = build_turn_telemetry(req, turn_id, &req.spec.name, &acp_session.0);

    // Keep the session id so the driver can `session/cancel` it if the turn runs
    // past its budget; `prompt` consumes the original.
    let cancel_session = acp_session.clone();
    let turn_timeout = Duration::from_secs(state.config.agent_call_timeout_secs);
    // The reasons people gave for rejecting this session's tool calls reach the agent with this
    // message: ACP's answer to a permission request carries no text (see `questions`).
    let rejections = unsent_rejections(state, req).await;
    let turn = conn.prompt(acp_session, prompt_with_feedback(&rejections, &req.prompt))?;

    // Drive the turn in the background: forward events to the caller, renew the
    // lease while it runs, and release it (and close the pipe) when it ends. The
    // `out_tx`/`out_rx` channel was created above so the delegate could share it.
    let db = state.db.clone();
    let lease = lease.clone();
    let lease_secs = state.config.coding_agent_turn_lease_secs;
    let heartbeat_secs = state.config.coding_agent_lease_heartbeat_secs.max(1);
    tokio::spawn(
        DriveTurn {
            conn,
            turn,
            out_tx,
            db,
            lease,
            lease_secs,
            heartbeat_secs,
            telemetry,
            session_token_id: req.session_token_id.clone(),
            cancel_session,
            turn_timeout,
            turn_id: turn_id.to_owned(),
            cancel: None,
            keep_alive: None,
            shim_restart: None,
            questions,
            terminals: None,
            rejections,
            // The exec path offers the agent no subagents, and never goes on in the background.
            subagents: TurnSubagents::default(),
            background: None,
            requests: None,
        }
        .run(),
    );

    Ok(out_rx)
}

/// Open the agent-side session on `conn`: restore the saved one when the agent can, else start
/// a fresh one, and record whichever id is now current.
///
/// Cold-path restore: if this session already has an agent-side id from an earlier turn *and*
/// the agent advertised `session/load`, load it so the agent resumes its conversation state
/// instead of starting fresh. A saved id can become unloadable (the sandbox was recreated and
/// the agent no longer holds it); letting that fail would wedge the conversation at a permanent
/// error, because the unchanged id is retried every turn. So a failed load falls back to a
/// fresh session — the `/workspace` files survive, only the agent's in-memory history is lost —
/// and the new id is re-recorded so later turns stop retrying the dead one.
///
/// Shared by the exec path and the harness path (`sessions::turn`).
/// Under HITL, put a deployed Codex agent in its Read-only mode before the prompt. Nothing else can
/// make it ask: `codex-acp` takes no `-c` flags, and Codex refuses `approval_policy = "untrusted"` in
/// its config. Nasiko's harness image patches Read-only to ask before every patch and every command
/// its rules do not allow (`agents/harnesses/codex/patch-modes.mjs`); an image without the patch runs
/// Codex's own read-only sandbox there, where an edit asks and a command asks or fails. An agent that
/// cannot be put there is refused rather than run unasked.
async fn hold_codex_to_asking(
    conn: &AcpConnection,
    session: &SessionId,
) -> Result<(), CodingTurnError> {
    let map = super::modes::harness_modes::HarnessModes::of(super::proxy::CodingAgentKind::Codex)
        .mode_map();
    super::modes::apply::hold_to_asking(conn, session, &map)
        .await
        .map_err(|why| {
            CodingTurnError::Setup(format!(
                "approvals are on, but the Codex agent could not be put in its read-only mode, so it would act without asking: {why}"
            ))
        })
}

pub(crate) async fn open_acp_session(
    db: &sqlx::PgPool,
    conn: &AcpConnection,
    lease: &TurnLease,
    params: NewSessionParams,
) -> Result<SessionId, CodingTurnError> {
    let session_id = lease.session_id.as_str();
    let prior = lifecycle::acp_session_id(db, session_id).await?;
    if let Some(prior_id) = prior
        && conn.capabilities().load_session
    {
        let session = SessionId::new(prior_id);
        match conn.load_session(session.clone(), params.clone()).await {
            Ok(_) => return Ok(session),
            Err(e) => tracing::warn!(
                error = %e,
                %session_id,
                acp_session_id = %session.0,
                "coding-agent: session/load failed; starting a fresh agent session"
            ),
        }
    }
    let session = conn.new_session(params).await?.id;
    // Recorded under the turn's fence: a suspend claim that took the lease since must not have its
    // session row written, and the turn stops rather than prompt on a session it no longer owns.
    if !lifecycle::record_acp_session_fenced(db, lease, &session.0).await? {
        return Err(CodingTurnError::Superseded);
    }
    Ok(session)
}

/// Per-turn telemetry accumulator plus the keys needed to persist it.
pub(crate) struct TurnTelemetryCtx {
    telemetry: TurnTelemetry,
    user_id: uuid::Uuid,
    agent_id: uuid::Uuid,
    session_id: String,
}

/// Build the telemetry accumulator for a turn, or `None` when the user isn't
/// known or the agent id can't be parsed (telemetry is best-effort, never a
/// reason to fail a turn).
fn build_turn_telemetry(
    req: &CodingTurnRequest,
    turn_id: &str,
    agent_name: &str,
    acp_session_id: &str,
) -> Option<TurnTelemetryCtx> {
    new_turn_telemetry(TelemetryKeys {
        user_id: req.user_id,
        agent_id: uuid::Uuid::parse_str(req.spec.container_id.as_str()).ok(),
        session_id: &req.session_id,
        turn_id,
        agent_name,
        acp_session_id,
        prompt: &req.prompt,
    })
}

/// What identifies one turn for telemetry.
pub(crate) struct TelemetryKeys<'a> {
    pub user_id: Option<uuid::Uuid>,
    pub agent_id: Option<uuid::Uuid>,
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub agent_name: &'a str,
    pub acp_session_id: &'a str,
    pub prompt: &'a str,
}

/// The accumulator for `keys`, or `None` when the user or agent is unknown.
pub(crate) fn new_turn_telemetry(keys: TelemetryKeys<'_>) -> Option<TurnTelemetryCtx> {
    let user_id = keys.user_id?;
    let agent_id = keys.agent_id?;
    let telemetry = TurnTelemetry::new(
        agent_id.to_string(),
        keys.agent_name.to_owned(),
        keys.acp_session_id.to_owned(),
        keys.turn_id.to_owned(),
        keys.prompt.to_owned(),
        CapturePolicy::MetadataOnly,
        Utc::now(),
    );
    Some(TurnTelemetryCtx {
        telemetry,
        user_id,
        agent_id,
        session_id: keys.session_id.to_owned(),
    })
}

/// Why a turn that can no longer renew its lease was ended, read from the session row: deleted,
/// being (or just) suspended, or reset by a reconciler or takeover. `turn_started` tells a
/// suspension that happened during this turn from an old one.
pub(crate) async fn lease_lost_message(
    db: &sqlx::PgPool,
    session_id: &str,
    turn_started: chrono::DateTime<Utc>,
) -> &'static str {
    type LostRow = (String, bool, Option<chrono::DateTime<Utc>>);
    let row: sqlx::Result<Option<LostRow>> = sqlx::query_as(
        "SELECT runtime_state, deleted_at IS NOT NULL, suspended_at FROM chat_sessions \
         WHERE session_id = $1",
    )
    .bind(session_id)
    .fetch_optional(db)
    .await;
    match row {
        Ok(None) => lost_reason(None, turn_started),
        Ok(Some((state, deleted, suspended_at))) => {
            lost_reason(Some((&state, deleted, suspended_at)), turn_started)
        }
        Err(_) => lost_reason(Some(("", false, None)), turn_started),
    }
}

/// The wording for a lost lease from what the row says (`None`: the row is gone).
fn lost_reason(
    row: Option<(&str, bool, Option<chrono::DateTime<Utc>>)>,
    turn_started: chrono::DateTime<Utc>,
) -> &'static str {
    match row {
        None | Some((_, true, _)) => "session was deleted",
        Some((state, false, _)) if state == SessionRuntimeState::Stopping.as_str() => {
            "session was suspended"
        }
        // A suspend that has already settled while this turn was running.
        Some((state, false, Some(at)))
            if state == SessionRuntimeState::Parked.as_str() && at >= turn_started =>
        {
            "session was suspended"
        }
        Some(_) => "session was reset; the turn lost its lease",
    }
}

/// Everything the background driver of one running turn owns.
pub(crate) struct DriveTurn {
    pub conn: AcpConnection,
    pub turn: TurnStream,
    pub out_tx: mpsc::UnboundedSender<CodingTurnEvent>,
    pub db: sqlx::PgPool,
    pub lease: TurnLease,
    pub lease_secs: i64,
    pub heartbeat_secs: u64,
    pub telemetry: Option<TurnTelemetryCtx>,
    pub session_token_id: Option<super::revocation::RevokedTokenId>,
    pub cancel_session: SessionId,
    pub turn_timeout: Duration,
    /// The turn's id (its A2A task id), recorded with its outcome.
    pub turn_id: String,
    /// Fired by `tasks/cancel` on the replica running the turn. A cancel that lands on another
    /// replica reaches the turn through the row flag instead, on the next heartbeat.
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    /// Keeps the turn registered as a live task until the driver has finished and released the
    /// session's lease; dropped last. See `sessions::live`.
    pub keep_alive: Option<Arc<crate::sessions::live::LiveRegistration>>,
    /// How to ask the sandbox's shim to restart its harness, used when a cancelled turn had to be
    /// ended by force.
    pub shim_restart: Option<ShimRestart>,
    /// The questions the turn asked a person; the ones still open are closed when it ends.
    pub questions: TurnQuestions,
    /// The terminals the turn's agent opened through Nasiko; the ones still open are released
    /// when it ends. `None` when the agent was offered no terminals.
    pub terminals: Option<OpenTerminals>,
    /// The rejection notes the prompt carried. Marked as passed on once the agent answers the
    /// prompt (its first update, or the turn's end), never before: a prompt that never reaches the
    /// agent leaves them for the next turn.
    pub rejections: Vec<Rejection>,
    /// The turn's subagents as its permission path reads them; the driver keeps it current.
    pub subagents: TurnSubagents,
    /// How a harness turn whose subagents are still at work when its prompt is answered carries
    /// its connection into a background phase (`sessions::background`). `None` on the exec path,
    /// which never does.
    pub background: Option<crate::sessions::background::BackgroundEntry>,
    /// Where requests to stop one of a harness turn's subagents
    /// (`POST /api/sessions/{id}/subagents/{subagent_id}/stop`) or to steer it
    /// (`POST /api/sessions/{id}/steer`) reach it. `None` on the exec path.
    pub requests: Option<crate::sessions::background::TurnRequests>,
}

/// Whether `event` shows the agent working on the prompt it was sent: its reply, its thinking, its
/// plan or a tool call, or the turn's end. Not a notice the agent sends of its own accord (its
/// commands or modes, a session's title), which can arrive before it has read the prompt.
fn answers_the_prompt(event: &TurnEvent) -> bool {
    use agent_client_protocol::v1::schema::SessionUpdate;
    match event {
        TurnEvent::Finished(_) => true,
        TurnEvent::Update(update) => matches!(
            **update,
            SessionUpdate::AgentMessageChunk(_)
                | SessionUpdate::AgentThoughtChunk(_)
                | SessionUpdate::Plan(_)
                | SessionUpdate::ToolCall(_)
                | SessionUpdate::ToolCallUpdate(_)
        ),
        _ => false,
    }
}

/// The subagents a person asked a harness turn to stop and the messages they steer it with; never
/// wakes on the exec path, which has no way to be asked.
async fn next_requests(
    requests: Option<&mut crate::sessions::background::TurnRequests>,
) -> crate::sessions::background::Asked {
    match requests {
        Some(requests) => requests.next().await,
        None => std::future::pending().await,
    }
}

/// Send `session/cancel` naming each of `asked` still at work; one that is not is left alone.
fn stop_subagents(
    conn: &AcpConnection,
    asked: &[String],
    at_work: &std::collections::HashSet<String>,
) {
    for subagent in asked.iter().filter(|subagent| at_work.contains(*subagent)) {
        if let Err(e) = conn.cancel_session(SessionId::new(subagent.as_str())) {
            tracing::warn!(%subagent, error = %e, "coding-agent: could not cancel a subagent");
        }
    }
}

/// The terminals a turn's agent has open, and the sandbox they run in.
pub struct OpenTerminals {
    pub terminals: super::client_methods::TurnTerminals,
    pub commands: Arc<dyn super::files::SessionCommands>,
}

/// The shim's restart endpoint (`POST /control/restart`) and what it needs.
#[derive(Clone)]
pub struct ShimRestart {
    pub client: reqwest::Client,
    /// The WebSocket URL the sandbox attached us to; the control URL derives from it.
    pub ws_url: String,
    pub bearer: String,
    /// The sandbox's routing headers, sent on the control call as on the attach.
    pub headers: Vec<(String, String)>,
}

impl ShimRestart {
    /// Ask the shim to replace its harness child. Best-effort: the turn is over either way.
    /// Whether the shim did.
    async fn request(&self) -> bool {
        let control = crate::sessions::handshake::ControlClient {
            http: &self.client,
            base_ws_url: &self.ws_url,
            routing: &self.headers,
            bearer: &self.bearer,
        };
        match control.restart().await {
            Ok(_) => true,
            Err(e) => {
                tracing::warn!(error = %e, "shim restart failed");
                false
            }
        }
    }
}

/// How long a cancelled turn is given to wind down (the agent answering its `session/cancel`)
/// before it is ended anyway.
const CANCEL_GRACE: Duration = Duration::from_secs(10);

/// How long a turn ended by force (its deadline passed, or it lost its lease) keeps its connection
/// open once it has ended the permission waits in progress, so their answers reach the agent: the
/// delegate answers over the connection, and an answer not yet sent when it closes is lost.
const PERMISSION_ANSWER_GRACE: Duration = Duration::from_secs(2);

impl DriveTurn {
    /// Forward the turn's events, renew its lease, end it at its deadline, then persist what it
    /// produced and release the lease.
    pub(crate) async fn run(self) {
        let started_at = Utc::now();
        let DriveTurn {
            conn,
            mut turn,
            out_tx,
            db,
            lease,
            lease_secs,
            heartbeat_secs,
            telemetry,
            session_token_id,
            cancel_session,
            turn_timeout,
            turn_id,
            cancel,
            keep_alive,
            shim_restart,
            questions,
            terminals,
            rejections,
            subagents,
            mut background,
            mut requests,
        } = self;
        let process = background.as_ref().and_then(|entry| entry.process.clone());
        let mut cancelling = false;
        // Set when a cancelled turn had to be ended without the agent answering.
        let mut forced_end = false;
        // Until when the connection stays open for the answers a forced end gave the agent.
        let mut answers_due = None;
        let mut beat = tokio::time::interval(Duration::from_secs(heartbeat_secs));
        beat.tick().await; // the first tick fires immediately; skip it

        // Hard ceiling on the turn's wall-clock. The lease heartbeat keeps the *lock*
        // alive for as long as the turn runs, so nothing else bounds a runaway turn —
        // this does, by dispatching `session/cancel` and ending the turn (TRD §3.4).
        let deadline = tokio::time::sleep(turn_timeout);
        tokio::pin!(deadline);

        // What the permission path reads to name the subagent behind a request.
        let directory = subagents.clone();
        let mut record = TurnRecord {
            reply: super::reply::ReplyText::default(),
            telemetry,
            subagents: SubagentRecorder::new(subagents),
            open_calls: crate::sessions::background::OpenCalls::default(),
            rejections,
            outcome: lifecycle::TurnOutcome::Failed,
            error: None,
        };
        let at = TurnSite {
            db: &db,
            lease: &lease,
            lease_secs,
            heartbeat_secs,
            started_at,
        };
        // Set when the prompt is answered while subagents are still at work: the background phase
        // that carries the connection on from there, and its hold on the session.
        let mut background_task = None;
        let mut claim = None;

        loop {
            tokio::select! {
                event = turn.recv_with_arrival() => match event {
                    // A task the turn started is the turn's, news of one an earlier reply launched
                    // that reply's (the turn's stream starts knowing those: `StartedTurn::seed`);
                    // either is streamed.
                    Some((SessionEvent::AsyncTask(task), Arrival::Live)) => {
                        let parent = parent_of(&task.session_id, &cancel_session);
                        record.fold_task(parent.as_deref(), &task.update, background.as_mut());
                        if out_tx.send(CodingTurnEvent::Task { parent, update: task.update }).is_err() {
                            break;
                        }
                    }
                    Some((held, Arrival::Held)) => {
                        let routed = route_held(held, Held {
                            db: &db,
                            lease: &lease,
                            directory: &directory,
                            background: background.as_mut(),
                        })
                        .await;
                        if let Some(event) = routed
                            && out_tx.send(event).is_err()
                        {
                            break;
                        }
                    }
                    Some((SessionEvent::Subagent { session_id, update }, Arrival::Live)) => {
                        record.fold_subagent(&session_id.0, &update, background.as_mut());
                        let child = CodingTurnEvent::Subagent {
                            session_id: session_id.0.to_string(),
                            update,
                        };
                        // Stop if the caller hung up, as for the turn's own updates.
                        if out_tx.send(child).is_err() {
                            break;
                        }
                    }
                    Some((SessionEvent::Root(event), Arrival::Live)) => {
                        // A call an earlier turn left open, which a carried task stands for, ended.
                        let carried_end = match (&event, background.as_mut()) {
                            (TurnEvent::Update(update), Some(entry)) => entry.carried_call_end(update),
                            _ => None,
                        };
                        if let Some(update) = carried_end {
                            let _ = out_tx.send(CodingTurnEvent::Task { parent: None, update });
                        }
                        let event = record.fold_root(event, &at, background.as_mut()).await;
                        let terminal = event.is_terminal();
                        let out = record.settle(event, cancelling);
                        // A turn answered while subagents still work goes on in the background on
                        // this connection; its terminal frame names the phase.
                        if terminal && record.outcome == lifecycle::TurnOutcome::Completed {
                            background_task = background.as_ref().and_then(|entry| {
                                entry.task_for(&record.subagents, &record.open_calls)
                            });
                            if let (Some(task_id), Some(entry)) = (&background_task, &background) {
                                // Over as `tasks/get` reads the turn from now on: the lease about
                                // to be renamed no longer names it.
                                let _ = lifecycle::record_outcome(
                                    &db,
                                    &lease,
                                    &turn_id,
                                    lifecycle::TurnOutcome::Completed,
                                )
                                .await;
                                // Held for the phase before the client hears the turn is over: a
                                // message it sends at once takes the session over from the phase.
                                claim = Some(
                                    crate::sessions::background::claim(
                                        &db,
                                        &lease,
                                        lease_secs,
                                        task_id,
                                        entry.redis.as_ref(),
                                    )
                                    .await,
                                );
                                // Commands a harness not asked for its tasks left running, open
                                // calls at its answer: each a task of the phase's now.
                                for task in entry
                                    .tasks_of_open_calls(&mut record.subagents, &record.open_calls)
                                {
                                    let _ = out_tx.send(CodingTurnEvent::TaskKnown(Box::new(task)));
                                }
                                let seed = entry.stream_seed(&record.subagents, &questions);
                                let _ = out_tx.send(CodingTurnEvent::Background {
                                    task_id: task_id.clone(),
                                    seed: Box::new(seed),
                                });
                            }
                        }
                        // Stop if the caller hung up or the turn reached its end.
                        if out_tx.send(out).is_err() || terminal {
                            break;
                        }
                    }
                    None => {
                        // The event stream ended without a terminal event. During a cancel that
                        // is the agent going away in answer to it: still a cancelled turn.
                        if cancelling {
                            record.outcome = lifecycle::TurnOutcome::Canceled;
                            let _ = out_tx.send(CodingTurnEvent::Canceled);
                        }
                        break;
                    }
                },
                () = async {
                    match &cancel {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                }, if !cancelling => {
                    begin_cancel(&conn, &cancel_session, &mut cancelling, deadline.as_mut(), cancel.as_ref());
                }
                asked = next_requests(requests.as_mut()) => {
                    let at_work = match &background {
                        Some(entry) => entry.at_work(&record.subagents),
                        None => record.subagents.at_work(),
                    };
                    stop_subagents(&conn, &asked.stops, &at_work);
                    let site = super::steering::SteerSite {
                        conn: &conn,
                        stopping: cancelling,
                        root: &cancel_session,
                        db: &db,
                        redis: requests.as_ref().and_then(|requests| requests.redis()),
                        session_id: &lease.session_id,
                        turn_id: &turn_id,
                        out_tx: &out_tx,
                    };
                    for steer in asked.steers {
                        super::steering::steer_turn(&site, steer).await;
                    }
                }
                _ = beat.tick() => {
                    // Renew the lease, retrying a database error within the tick. Only a lease the
                    // database says is gone ends the turn — we no longer own the session and must
                    // not keep writing to its agent. An unreachable database is not that: the next
                    // tick tries again, and a takeover meanwhile shows up as a lost lease. The same
                    // statement says whether a `tasks/cancel` (possibly served by another replica)
                    // asked for this turn to stop.
                    let budget = Duration::from_secs(heartbeat_secs);
                    let (beat_result, cancel_requested) =
                        lifecycle::heartbeat_retrying_flag(&db, &lease, lease_secs, budget).await;
                    if beat_result == lifecycle::Beat::Lost {
                        // Stop the agent and say why, instead of the generic "ended without
                        // completing".
                        let _ = conn.cancel(cancel_session.clone());
                        answers_due = answer_waiting_permissions(cancel.as_ref(), &questions);
                        let message = lease_lost_message(&db, &lease.session_id, started_at).await;
                        let _ = out_tx.send(CodingTurnEvent::Turn(TurnEvent::Failed(
                            AcpError::Cancelled(message.to_owned()),
                        )));
                        break;
                    }
                    if cancel_requested && !cancelling {
                        begin_cancel(&conn, &cancel_session, &mut cancelling, deadline.as_mut(), cancel.as_ref());
                    }
                }
                _ = &mut deadline => {
                    // Over budget: tell the agent to stop, then end the turn. Dropping
                    // `conn` below closes the pipe as a backstop if cancel is ignored.
                    let _ = conn.cancel(cancel_session.clone());
                    if cancelling {
                        record.outcome = lifecycle::TurnOutcome::Canceled;
                        forced_end = true;
                        let _ = out_tx.send(CodingTurnEvent::Canceled);
                    } else {
                        answers_due = answer_waiting_permissions(cancel.as_ref(), &questions);
                        let message = format!("turn exceeded its {}s budget", turn_timeout.as_secs());
                        record.error = Some(AcpError::Cancelled(message.clone()).to_string());
                        let _ = out_tx.send(CodingTurnEvent::Turn(TurnEvent::Failed(
                            AcpError::Cancelled(message),
                        )));
                    }
                    break;
                }
            }
        }
        // The turn has read its last: whatever comes next is the background phase's, or nobody's.
        // A request to stop a subagent goes to the phase from here on.
        drop(turn);
        drop(requests);

        let end = TurnEnd {
            backlog: background
                .as_mut()
                .and_then(crate::sessions::background::BackgroundEntry::take_backlog),
            conn,
            db,
            lease,
            record,
            questions,
            terminals,
            turn_id,
            session_token_id,
            shim_restart,
            keep_alive,
            forced_end,
            answers_due,
            started_at,
            root: cancel_session,
            process,
        };
        match (background_task, background, claim) {
            (Some(task_id), Some(entry), Some(claim)) => {
                let handoff = Handoff {
                    task_id,
                    entry,
                    claim,
                    out_tx,
                    lease_secs,
                    heartbeat_secs,
                };
                end.into_background(handoff).await;
            }
            (_, background, _) => {
                let carried = background.and_then(|entry| entry.carried);
                end.finish(carried).await;
            }
        }
    }
}

/// What a turn keeps of its own live activity, and how it ended.
struct TurnRecord {
    /// The agent's visible reply, accumulated across streamed chunks so it can be persisted to
    /// `chat_messages` when the turn ends (NAS-C2): without it the reply only ever lives in the
    /// SSE stream and the UI shows "No reply saved" on reload. It also records where each call
    /// came in it, so a reload shows the turn in order.
    reply: super::reply::ReplyText,
    telemetry: Option<TurnTelemetryCtx>,
    /// What the reply row keeps of the turn's subagents and background tasks; it keeps the
    /// directory current too.
    subagents: SubagentRecorder,
    /// The turn's own tool calls not yet completed or failed, which a background phase that follows
    /// a harness whose work goes on in them waits for (`sessions::background`).
    open_calls: crate::sessions::background::OpenCalls,
    /// The rejection notes the prompt carried, until the agent shows it read them.
    rejections: Vec<Rejection>,
    outcome: lifecycle::TurnOutcome,
    /// Why the turn failed, as its stream said it, when the failure was its own: the agent's error,
    /// or its budget run out. Never set for a turn that lost its session to a suspend, a delete or
    /// another holder, nor for one cancelled.
    error: Option<String>,
}

/// Where a turn runs: what its bookkeeping writes to, and since when.
struct TurnSite<'a> {
    db: &'a sqlx::PgPool,
    lease: &'a TurnLease,
    lease_secs: i64,
    heartbeat_secs: u64,
    started_at: chrono::DateTime<Utc>,
}

impl TurnRecord {
    /// A live update of one of the turn's subagents, or of one an earlier turn launched (the
    /// background entry's, kept by the reply that launched it).
    fn fold_subagent(
        &mut self,
        session: &str,
        update: &SessionUpdate,
        background: Option<&mut crate::sessions::background::BackgroundEntry>,
    ) {
        if !background.is_some_and(|entry| entry.carried_news(Some(session), update)) {
            self.subagents.observe(Some(session), update);
        }
    }

    /// A live background task update, from the subagent `parent` (`None`: the root): the turn's own
    /// task, or news of one an earlier turn launched (kept by the reply that launched it).
    fn fold_task(
        &mut self,
        parent: Option<&str>,
        update: &nasiko_acp_client::AsyncTaskUpdate,
        background: Option<&mut crate::sessions::background::BackgroundEntry>,
    ) {
        if !background.is_some_and(|entry| entry.carried_task_news(update)) {
            self.subagents.observe_task(parent, update);
        }
    }

    /// A live event of the turn's own session, folded into what the turn keeps: the notes it
    /// carried are passed on once the agent works on the prompt, an update joins the telemetry, the
    /// reply and the subagents' record (news of a carried subagent goes to its own reply), a
    /// command list is recorded. Returns the event to send on, a transport failure worded by what
    /// the session row says when the lease is in fact gone.
    async fn fold_root(
        &mut self,
        event: TurnEvent,
        at: &TurnSite<'_>,
        background: Option<&mut crate::sessions::background::BackgroundEntry>,
    ) -> TurnEvent {
        if answers_the_prompt(&event) && !self.rejections.is_empty() {
            note_passed_on(
                at.db,
                &at.lease.session_id,
                &std::mem::take(&mut self.rejections),
            )
            .await;
        }
        if let TurnEvent::Update(update) = &event {
            if let Some(ctx) = self.telemetry.as_mut() {
                ctx.telemetry.observe(update, Utc::now());
            }
            if !background.is_some_and(|entry| entry.carried_news(None, update)) {
                self.reply.observe(update);
                self.subagents.observe(None, update);
                self.open_calls.track(update);
            }
        }
        // Kept on the session, so its commands are known between turns: an agent may list them
        // only when the session opens.
        if let TurnEvent::CommandsAvailable { commands } = &event {
            let listed = super::commands::from_agent(commands.clone());
            super::commands::record(at.db, at.lease, &listed).await;
        }
        // A transport failure can be the first sign the session was deleted or suspended (the
        // provider closed the connection before the next heartbeat).
        match event {
            TurnEvent::Failed(err) if !matches!(err, AcpError::Cancelled(_)) => {
                let explained = explain_failure(
                    err,
                    at.db,
                    at.lease,
                    at.lease_secs,
                    at.heartbeat_secs,
                    at.started_at,
                )
                .await;
                // One its lease explains (a suspend, a delete, another holder) is no failure of the
                // turn's own, and is not kept with its reply.
                if let TurnEvent::Failed(err) = &explained
                    && !matches!(err, AcpError::Cancelled(_))
                {
                    self.error = Some(err.to_string());
                }
                explained
            }
            other => other,
        }
    }

    /// What the stream is sent for `event`, and the turn's outcome when it ends it: a turn being
    /// cancelled ends as canceled whatever the agent answered.
    fn settle(&mut self, event: TurnEvent, cancelling: bool) -> CodingTurnEvent {
        if event.is_terminal() && cancelling {
            self.outcome = lifecycle::TurnOutcome::Canceled;
            return CodingTurnEvent::Canceled;
        }
        if let TurnEvent::Finished(stop) = &event {
            self.outcome = if matches!(stop, nasiko_acp_client::StopReason::Cancelled) {
                lifecycle::TurnOutcome::Canceled
            } else {
                lifecycle::TurnOutcome::Completed
            };
        }
        CodingTurnEvent::Turn(event)
    }
}

/// What a turn's driver holds once the turn has ended, to settle it.
struct TurnEnd {
    /// What the agent did on its own before the turn, held on the turn's stream: saved apart.
    backlog: Option<TurnReply>,
    conn: AcpConnection,
    db: sqlx::PgPool,
    lease: TurnLease,
    record: TurnRecord,
    questions: TurnQuestions,
    terminals: Option<OpenTerminals>,
    turn_id: String,
    session_token_id: Option<super::revocation::RevokedTokenId>,
    shim_restart: Option<ShimRestart>,
    keep_alive: Option<Arc<crate::sessions::live::LiveRegistration>>,
    /// A cancelled turn had to be ended without the agent answering.
    forced_end: bool,
    /// Until when the connection stays open for the answers a forced end gave the agent.
    answers_due: Option<tokio::time::Instant>,
    started_at: chrono::DateTime<Utc>,
    /// The session the turn was prompted on.
    root: SessionId,
    /// The harness process a harness turn ran in; `None` on the exec path.
    process: Option<crate::sessions::process::HarnessProcess>,
}

/// What a turn hands the background phase that carries its connection on.
struct Handoff {
    task_id: String,
    entry: crate::sessions::background::BackgroundEntry,
    /// The hold on the session the turn took for the phase.
    claim: crate::sessions::background::PhaseClaim,
    out_tx: mpsc::UnboundedSender<CodingTurnEvent>,
    lease_secs: i64,
    heartbeat_secs: u64,
}

impl TurnEnd {
    /// Settle a turn that is over: close its connection, save its reply (and the news of the
    /// subagents earlier turns launched, `carried`, to their own replies), close what it left open
    /// (but the terminals and cards of a carried subagent still at work, which go on with it), and
    /// release its lease.
    async fn finish(self, carried: Option<crate::sessions::background::CarriedSubagents>) {
        let TurnEnd {
            backlog,
            conn,
            db,
            lease,
            record:
                TurnRecord {
                    reply,
                    telemetry,
                    subagents,
                    outcome,
                    error,
                    ..
                },
            questions,
            terminals,
            turn_id,
            session_token_id,
            shim_restart,
            keep_alive,
            forced_end,
            answers_due,
            started_at,
            root,
            process,
        } = self;
        let modes = process
            .as_ref()
            .and_then(|_| crate::sessions::process::modes_now(&conn, &root));
        // A forced end first lets the answers it gave the agent go out. Then the connection is
        // closed before anything is saved: nothing reads it any more, and a frame the shim hands
        // it now is lost, while one the agent sends once it is closed waits in the shim for the
        // next turn's connection. Closing the pipe also ends an exec agent's per-session process
        // (stdin EOF) while its container stays up for other sessions.
        if let Some(due) = answers_due {
            tokio::time::sleep_until(due).await;
        }
        drop(conn);
        save_backlog(&db, &lease, backlog).await;
        // What the turn heard of subagents earlier turns launched goes to the replies that did.
        let carried_at_work = match carried {
            Some(mut carried) => {
                carried.write(&db, &lease).await;
                carried.at_work()
            }
            None => std::collections::HashSet::new(),
        };
        let parts = reply.into_parts();
        // A failure of the turn's own is kept with its reply (one with nothing else is saved for
        // it), so a reload says why the turn ended.
        let failed = outcome == lifecycle::TurnOutcome::Failed;
        TurnReply {
            subagents: subagents.snapshot(&parts.subagent_places),
            tasks: subagents.kept_tasks(),
            text: parts.text,
            tool_calls: finish_telemetry(&db, telemetry).await,
            places: parts.places,
            duration_ms: elapsed_ms(started_at, Utc::now()),
            kind: ReplyKind::Turn,
            turn_error: error.filter(|_| failed).map(|error| turn_error(&error)),
        }
        .persist(&db, &lease.session_id)
        .await;
        // Nor does a terminal: with the connection gone, the agent can no longer read or release
        // it, and every one left open counts against the sandbox's terminal limit. A subagent an
        // earlier turn launched, still at work, keeps its own, as it keeps its cards: the next
        // connection takes them over.
        if let Some(open) = &terminals {
            release_open_terminals(&lease, open, &carried_at_work).await;
        }
        // A question lives no longer than its turn: nothing delivers an answer given after this.
        // A carried subagent's goes on with it: the shim hands its request to the next connection,
        // which takes the card up.
        let left_open = questions.asked_on(&carried_at_work);
        super::carried_cards::keep_for_the_next_connection(&db, None, &left_open).await;
        close_open_questions(&db, &lease, &questions, &carried_at_work).await;
        settle_harness_record(&db, &lease, process.is_some(), outcome, modes).await;
        // Outcome before release: release clears the live turn id, and `tasks/get` must always
        // find the task as one or the other. Release stamps `last_turn_at` for idle tracking.
        let _ = lifecycle::record_outcome(&db, &lease, &turn_id, outcome).await;
        let _ = lifecycle::release_turn(&db, &lease).await;
        revoke_turn_token(&db, session_token_id).await;
        // The agent never answered the cancel, so it may still be blocked on something (an
        // unanswered permission request): have the shim start the next turn on a fresh harness
        // rather than attach to this one. After the revoke: a restart can take
        // the shim's terminate grace, and the credential must not outlive the turn by that long.
        // The restart stops whatever still worked in that harness, background subagents an earlier
        // turn left included: they are written lost at once, rather than shown at work until the
        // next turn finds their process gone.
        if forced_end
            && let Some(restart) = &shim_restart
            && restart.request().await
            && let Some(process) = &process
        {
            crate::sessions::background::recovery::lose_in_process(&db, &lease.session_id, process)
                .await;
        }

        // The turn is over and its lease released: only now stop being a live task.
        drop(keep_alive);
    }

    /// Settle a completed turn whose subagents are still at work for its client, and carry its
    /// connection on into the background phase that follows them (`sessions::background`): the
    /// reply is saved, with no text too, as the one that launched the phase; what the turn's own
    /// session and its finished subagents left open is closed, the rest carried (its outcome was
    /// recorded as it handed over). The phase then takes the lease over, without a new fence, and
    /// settles the rest when it ends.
    async fn into_background(self, handoff: Handoff) {
        let TurnEnd {
            backlog,
            conn,
            db,
            lease,
            record:
                TurnRecord {
                    reply,
                    telemetry,
                    subagents,
                    open_calls,
                    ..
                },
            questions,
            terminals,
            session_token_id,
            keep_alive,
            started_at,
            root,
            process,
            ..
        } = self;
        save_backlog(&db, &lease, backlog).await;
        // The carried subagents still at work carry their questions and terminals too.
        let at_work = handoff.entry.at_work(&subagents);
        let parts = reply.into_parts();
        let launch = TurnReply {
            subagents: subagents.snapshot(&parts.subagent_places),
            tasks: subagents.kept_tasks(),
            text: parts.text,
            tool_calls: finish_telemetry(&db, telemetry).await,
            places: parts.places,
            duration_ms: elapsed_ms(started_at, Utc::now()),
            kind: ReplyKind::Launch {
                task_id: handoff.task_id.clone(),
                process: process.clone(),
            },
            turn_error: None,
        }
        .persist(&db, &lease.session_id)
        .await;
        if let Some(open) = &terminals {
            open.terminals
                .release_all_except(open.commands.as_ref(), &at_work)
                .await;
        }
        if let Err(e) = questions.close_open_except(&db, &at_work).await {
            tracing::warn!(session_id = %lease.session_id, error = %e, "coding HITL: could not close the turn's unanswered questions");
        }
        revoke_turn_token(&db, session_token_id).await;
        let open_calls = handoff.entry.followed_calls(open_calls);
        crate::sessions::background::BackgroundPhase {
            task_id: handoff.task_id,
            entry: handoff.entry,
            claim: handoff.claim,
            conn,
            root,
            out_tx: handoff.out_tx,
            db,
            lease,
            lease_secs: handoff.lease_secs,
            heartbeat_secs: handoff.heartbeat_secs,
            subagents,
            launch: crate::sessions::background::LaunchedReply {
                message_id: launch,
                places: parts.subagent_places,
            },
            questions,
            terminals,
            open_calls,
            turn_registration: keep_alive,
        }
        .run()
        .await;
    }
}

/// Save what the agent did on its own before the turn, which the turn's stream held, apart from
/// the turn's reply. It came before the turn's own answer, so it is saved first.
async fn save_backlog(db: &sqlx::PgPool, lease: &TurnLease, backlog: Option<TurnReply>) {
    if let Some(backlog) = backlog {
        backlog.persist(db, &lease.session_id).await;
    }
}

/// What routing a held event needs.
struct Held<'a> {
    db: &'a sqlx::PgPool,
    lease: &'a TurnLease,
    /// The subagent directory the permission path reads.
    directory: &'a TurnSubagents,
    /// Where a harness turn keeps the root's held work; `None` on the exec path, which drops it.
    background: Option<&'a mut crate::sessions::background::BackgroundEntry>,
}

/// An event the turn's stream holds from before the turn ([`Arrival::Held`]): what waited unread on
/// the connection, or state a `session/load` restated. It is never the turn's own activity, so never
/// its reply, its notes, its telemetry, its subagents' record or its stream, except the command
/// list, which is the session's current one: recorded and sent on (returned). The directory learns
/// the subagents a held announcement names, so a request one of them makes during the turn is
/// named; the root's own held work is kept apart and saved as a message of its own.
async fn route_held(event: SessionEvent, held: Held<'_>) -> Option<CodingTurnEvent> {
    match event {
        SessionEvent::Root(TurnEvent::CommandsAvailable { commands }) => {
            let listed = super::commands::from_agent(commands.clone());
            super::commands::record(held.db, held.lease, &listed).await;
            Some(CodingTurnEvent::Turn(TurnEvent::CommandsAvailable {
                commands,
            }))
        }
        SessionEvent::Root(TurnEvent::Update(update)) => {
            match (update.as_ref(), held.background) {
                (SessionUpdate::SubagentUpdate(announced), _) => held.directory.learn(announced),
                (other, Some(background)) => background.hold(other),
                (_, None) => {
                    tracing::debug!(session_id = %held.lease.session_id, "coding-agent: dropped a root update held from before the turn");
                }
            }
            None
        }
        // News of a task an earlier reply launched goes to that reply, and is streamed (the turn's
        // stream knows those tasks); any other is no one's.
        SessionEvent::AsyncTask(task) => {
            let carried = held
                .background
                .is_some_and(|background| background.carried_task_news(&task.update));
            carried.then_some(CodingTurnEvent::Task {
                parent: None,
                update: task.update,
            })
        }
        SessionEvent::Root(_) | SessionEvent::Subagent { .. } => None,
    }
}

/// The subagent `session` is, as a task update names its parent: `None` for the turn's own `root`.
fn parent_of(session: &SessionId, root: &SessionId) -> Option<String> {
    (session != root).then(|| session.0.to_string())
}

/// Revoke a turn's own session token: the turn is over, so the credential has no more legitimate
/// use, and revoking it caps a leaked copy's lifetime to the turn rather than the token's full TTL.
/// A harness turn carries none (its sandbox's token outlives it).
async fn revoke_turn_token(
    db: &sqlx::PgPool,
    session_token_id: Option<super::revocation::RevokedTokenId>,
) {
    if let Some(id) = session_token_id
        && let Err(e) = super::revocation::revoke_session_token(db, &id.jti, id.expires_at).await
    {
        tracing::warn!(error = %e, jti = %id.jti, "coding-agent: session-token revoke failed");
    }
}

/// Ask the agent to stop and give it [`CANCEL_GRACE`] to wind down: the turn then ends as
/// canceled whether the agent answered or not.
fn begin_cancel(
    conn: &AcpConnection,
    session: &SessionId,
    cancelling: &mut bool,
    deadline: std::pin::Pin<&mut tokio::time::Sleep>,
    token: Option<&tokio_util::sync::CancellationToken>,
) {
    *cancelling = true;
    // Here as well as by the request, so a cancel that arrived through the row flag also reaches a
    // pending permission wait.
    end_permission_waits(token);
    let _ = conn.cancel(session.clone());
    deadline.reset(tokio::time::Instant::now() + CANCEL_GRACE);
}

/// End every permission wait in progress, as `tasks/cancel` does: the delegate closes each pending
/// question as canceled and answers the agent `cancelled`. Without a token (the exec path) no wait
/// can be ended.
fn end_permission_waits(token: Option<&tokio_util::sync::CancellationToken>) {
    if let Some(token) = token {
        token.cancel();
    }
}

/// A turn ended by force, its deadline passed or its lease lost, answers the permission requests
/// still waiting on a person instead of closing the connection on them: ACP has a client that
/// cancels a turn answer each one `cancelled`, and the harness's adapter waits for an answer however
/// long it takes. Returns until when the connection must stay open for the answers to reach the
/// agent ([`PERMISSION_ANSWER_GRACE`]); `None` when the turn asked a person nothing or has no wait
/// to end.
fn answer_waiting_permissions(
    token: Option<&tokio_util::sync::CancellationToken>,
    questions: &TurnQuestions,
) -> Option<tokio::time::Instant> {
    end_permission_waits(token);
    if token.is_none() || questions.asked().is_empty() {
        return None;
    }
    Some(tokio::time::Instant::now() + PERMISSION_ANSWER_GRACE)
}

/// Finish the turn's telemetry event and persist it. Best-effort: a telemetry failure never
/// surfaces as a turn failure, and a turn cut short still emits a partial. Returns the turn's tool
/// calls for its reply row; none when the turn has no telemetry (unknown user or agent) or its
/// event could not be built.
async fn finish_telemetry(
    db: &sqlx::PgPool,
    telemetry: Option<TurnTelemetryCtx>,
) -> Vec<CodingAgentToolCall> {
    let Some(TurnTelemetryCtx {
        telemetry,
        user_id,
        agent_id,
        session_id,
    }) = telemetry
    else {
        return Vec::new();
    };
    let event = match telemetry.finish(Utc::now()) {
        Ok(event) => event,
        Err(e) => {
            tracing::warn!(error = %e, %agent_id, "coding-agent: telemetry event invalid");
            return Vec::new();
        }
    };
    if let Err(e) = crate::coding_agent_telemetry::persist_coding_turn_telemetry(
        db,
        user_id,
        agent_id,
        &session_id,
        &event,
    )
    .await
    {
        tracing::warn!(error = %e, %agent_id, "coding-agent: telemetry persist failed");
    }
    event.turn.tool_calls
}

/// What a turn saves to the transcript: the agent's reply, the tool calls it made on the way and
/// where in the reply each came, its subagents, and how long it ran, which the page shows as
/// "Worked for …" after a reload.
pub(crate) struct TurnReply {
    pub text: String,
    pub tool_calls: Vec<CodingAgentToolCall>,
    /// Each call's place in `text` (UTF-16 code units), by call id (`reply::ReplyText`).
    pub places: HashMap<String, usize>,
    pub subagents: Vec<KeptSubagent>,
    /// The background tasks it started (`coding::tasks`).
    pub tasks: Vec<super::tasks::KeptTask>,
    pub duration_ms: i32,
    pub kind: ReplyKind,
    /// Why its turn failed ([`turn_error`]), kept as `coding_agent.turn_error.message`; `None` for
    /// a turn that did not fail of its own.
    pub turn_error: Option<String>,
}

/// Most characters of a failed turn's error a reply keeps.
const TURN_ERROR_MAX_CHARS: usize = 500;

/// A failed turn's error as its reply keeps it: its first line (an agent's error can carry a whole
/// stack trace), masked as a tool's title is, and cut at [`TURN_ERROR_MAX_CHARS`].
fn turn_error(error: &str) -> String {
    let first = error
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    super::args::mask_title(first)
        .chars()
        .take(TURN_ERROR_MAX_CHARS)
        .collect()
}

/// Which reply a row is.
pub(crate) enum ReplyKind {
    /// A turn's answer.
    Turn,
    /// A turn's answer whose subagents work on after it, in the background phase `task_id`
    /// (`sessions::background`), which rewrites its `subagents` as they go; `process` is the
    /// harness process they live in (`coding_agent.process`).
    Launch {
        task_id: String,
        process: Option<crate::sessions::process::HarnessProcess>,
    },
    /// What the agent said and did on its own, with no prompt: a cycle of a background phase, or
    /// one that waited while no client was attached. `task_id` is the phase's when it is known,
    /// `origin` what started it.
    Background {
        task_id: Option<String>,
        origin: CycleOrigin,
    },
}

/// What started what the agent did on its own (`coding_agent.background.origin`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CycleOrigin {
    /// What its harness named (Claude Code's `task-notification`).
    Harness(String),
    /// Its harness named nothing: `agent`.
    Unnamed,
    /// It waited for the next connection while no client was attached, and was read before that
    /// turn's prompt: `backlog`. Saved just before that turn's message, which it came before.
    Backlog,
}

impl CycleOrigin {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Harness(origin) => origin,
            Self::Unnamed => "agent",
            Self::Backlog => "backlog",
        }
    }
}

/// Milliseconds from `started_at` to `now`, as the `chat_messages.duration_ms` column holds them:
/// never negative (a clock step back), and capped at the column's range.
pub(crate) fn elapsed_ms(started_at: chrono::DateTime<Utc>, now: chrono::DateTime<Utc>) -> i32 {
    let ms = (now - started_at).num_milliseconds().max(0);
    i32::try_from(ms).unwrap_or(i32::MAX)
}

/// Saves a reply unless the same text was saved for the session in the last 10 seconds, mirroring
/// the other transcript writers in case the client saved it too.
const INSERT_REPLY_ONCE: &str = "INSERT INTO chat_messages (session_id, role, content, metadata, duration_ms) \
     SELECT $1, 'assistant', $2, $3, $4 WHERE NOT EXISTS ( \
         SELECT 1 FROM chat_messages \
         WHERE session_id = $1 AND role = 'assistant' AND content = $2 \
           AND timestamp > now() - INTERVAL '10 seconds') \
     RETURNING id";
/// Saves a reply no client saves: the one that launched a background phase, or the agent's own.
const INSERT_REPLY: &str = "INSERT INTO chat_messages (session_id, role, content, metadata, duration_ms) \
     VALUES ($1, 'assistant', $2, $3, $4) RETURNING id";
/// [`INSERT_REPLY`] while the writer still holds the session's lease (owner `$5`, fence `$6`).
const INSERT_REPLY_HOLDING: &str = "INSERT INTO chat_messages (session_id, role, content, metadata, duration_ms) \
     SELECT $1, 'assistant', $2, $3, $4 WHERE EXISTS ( \
         SELECT 1 FROM chat_sessions WHERE session_id = $1 AND turn_owner = $5 AND turn_fence = $6) \
     RETURNING id";
/// Saves what waited for a turn's connection just before the turn's own message, which the proxy
/// saved already: it came first, and must not read as an answer to that message. A message that
/// steered an earlier turn is not the turn's own.
const INSERT_BEFORE_PROMPT: &str = "INSERT INTO chat_messages \
     (session_id, role, content, metadata, duration_ms, timestamp) \
     SELECT $1, 'assistant', $2, $3, $4, \
            COALESCE((SELECT max(timestamp) FROM chat_messages \
                      WHERE session_id = $1 AND role = 'user' \
                        AND metadata #> '{coding_agent,steered}' IS NULL), now()) \
            - INTERVAL '1 millisecond' \
     RETURNING id";

impl TurnReply {
    /// Save the reply so it survives a reload: the chat UI loads the transcript from
    /// `chat_messages`, but a coding turn only ever streamed its answer over SSE. Role `assistant`
    /// matches the normal agent path. A reply with nothing to show saves nothing
    /// ([`is_worth_saving`](Self::is_worth_saving)). Best-effort: a persistence failure never fails
    /// the turn. Returns the saved row's id.
    pub(crate) async fn persist(self, db: &sqlx::PgPool, session_id: &str) -> Option<uuid::Uuid> {
        if !self.is_worth_saving() {
            return None;
        }
        let insert = match &self.kind {
            // The client may have saved a turn's answer too.
            ReplyKind::Turn if !self.text.trim().is_empty() => INSERT_REPLY_ONCE,
            ReplyKind::Background {
                origin: CycleOrigin::Backlog,
                ..
            } => INSERT_BEFORE_PROMPT,
            // A launching reply always gets its own row: its phase rewrites it by id.
            ReplyKind::Turn | ReplyKind::Launch { .. } | ReplyKind::Background { .. } => {
                INSERT_REPLY
            }
        };
        let metadata = self.metadata().map(sqlx::types::Json);
        let saved = sqlx::query_scalar(insert)
            .bind(session_id)
            .bind(&self.text)
            .bind(metadata)
            .bind(self.duration_ms)
            .fetch_optional(db)
            .await;
        match saved {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(%session_id, error = %e, "coding-agent: reply not saved");
                None
            }
        }
    }

    /// [`persist`](Self::persist) the agent's own work for the background phase holding `lease`: a
    /// phase that lost the session (to a suspend, a delete, a takeover) saves nothing.
    pub(crate) async fn persist_holding(
        self,
        db: &sqlx::PgPool,
        lease: &TurnLease,
    ) -> Option<uuid::Uuid> {
        if !self.is_worth_saving() {
            return None;
        }
        let metadata = self.metadata().map(sqlx::types::Json);
        let saved = sqlx::query_scalar(INSERT_REPLY_HOLDING)
            .bind(&lease.session_id)
            .bind(&self.text)
            .bind(metadata)
            .bind(self.duration_ms)
            .bind(&lease.owner)
            .bind(lease.fence)
            .fetch_optional(db)
            .await;
        match saved {
            Ok(id) => id,
            Err(e) => {
                tracing::warn!(session_id = %lease.session_id, error = %e, "coding-agent: reply not saved");
                None
            }
        }
    }

    /// Whether the row would show anything: text; for a turn, also its subagents, which a reload
    /// shows even when the turn said nothing; the reply that launched a background phase always,
    /// since the phase rewrites it; and the agent's own work, its calls too.
    fn is_worth_saving(&self) -> bool {
        let said = !self.text.trim().is_empty();
        match self.kind {
            ReplyKind::Turn => {
                said || !self.subagents.is_empty()
                    || !self.tasks.is_empty()
                    || self.turn_error.is_some()
            }
            ReplyKind::Launch { .. } => true,
            ReplyKind::Background { .. } => said || !self.tool_calls.is_empty(),
        }
    }
}

impl TurnReply {
    /// The reply row's `metadata`: the turn's tool calls under `coding_agent`, in the shape recorded
    /// coding-agent chats carry (`coding_agent_telemetry::external_turn`), so the transcript still
    /// shows them after a reload, and `reply_offsets`: where in the row's `content` each came, as a
    /// UTF-16 index by call id, so the page shows text and calls in the order they happened; and,
    /// when the turn had any, its `subagents` ([`subagents_metadata`]). A reply that launched a
    /// background phase names it (`background_task_id`); one the agent made on its own says so
    /// (`background: {task_id, origin}`). Metadata only: each name is masked as the live stream
    /// masks a tool's title (a Codex command title can carry a secret), and no arguments, output,
    /// raw transcript or error is kept. A subagent's task and report are kept, as the reply's own
    /// text is. `None` for a turn's answer with no tool call and no subagent.
    pub(crate) fn metadata(&self) -> Option<serde_json::Value> {
        if matches!(self.kind, ReplyKind::Turn)
            && self.tool_calls.is_empty()
            && self.subagents.is_empty()
            && self.tasks.is_empty()
            && self.turn_error.is_none()
        {
            return None;
        }
        let tool_calls: Vec<CodingAgentToolCall> = self
            .tool_calls
            .iter()
            .take(CODING_AGENT_TOOL_CALLS_MAX)
            .cloned()
            .map(metadata_only)
            .collect();
        let offsets: serde_json::Map<String, serde_json::Value> = tool_calls
            .iter()
            .filter_map(|call| {
                let place = self.places.get(&call.id)?;
                Some((call.id.clone(), serde_json::Value::from(*place)))
            })
            .collect();
        let mut coding = serde_json::json!({
            "capture_policy": CapturePolicy::MetadataOnly,
            "tool_calls": tool_calls,
            "reply_offsets": offsets,
        });
        if let Some(fields) = coding.as_object_mut() {
            if !self.subagents.is_empty() {
                fields.insert(
                    "subagents".to_owned(),
                    subagents_metadata(self.subagents.clone()),
                );
            }
            if !self.tasks.is_empty() {
                fields.insert("tasks".to_owned(), serde_json::json!(self.tasks));
            }
            if let Some(message) = &self.turn_error {
                fields.insert(
                    "turn_error".to_owned(),
                    serde_json::json!({ "message": message }),
                );
            }
            match &self.kind {
                ReplyKind::Turn => {}
                ReplyKind::Launch { task_id, process } => {
                    fields.insert("background_task_id".to_owned(), task_id.clone().into());
                    if let Some(process) = process {
                        fields.insert("process".to_owned(), serde_json::json!(process));
                    }
                }
                ReplyKind::Background { task_id, origin } => {
                    fields.insert(
                        "background".to_owned(),
                        serde_json::json!({ "task_id": task_id, "origin": origin.as_str() }),
                    );
                }
            }
        }
        Some(serde_json::json!({ "coding_agent": coding }))
    }
}

/// The `coding_agent.subagents` a reply row keeps: each subagent with its tool calls kept as the
/// turn's own are ([`metadata_only`]).
pub(crate) fn subagents_metadata(subagents: Vec<KeptSubagent>) -> serde_json::Value {
    let kept: Vec<KeptSubagent> = subagents
        .into_iter()
        .map(|subagent| KeptSubagent {
            tool_calls: subagent.tool_calls.into_iter().map(metadata_only).collect(),
            ..subagent
        })
        .collect();
    serde_json::json!(kept)
}

/// `call` with no conversation in it: its name masked, its content dropped.
fn metadata_only(call: CodingAgentToolCall) -> CodingAgentToolCall {
    CodingAgentToolCall {
        name: super::args::mask_title(&call.name),
        arguments: None,
        output: None,
        raw: None,
        error: None,
        ..call
    }
}

/// Release the terminals the turn's agent left open, stopping what still runs in them.
/// What a harness turn that is over leaves on the session's record of its harness process
/// (`sessions::process`): the session's modes as they stand, or, after a turn that failed, no
/// record at all, so the next turn loads the session rather than trust the agent still holds it.
async fn settle_harness_record(
    db: &sqlx::PgPool,
    lease: &TurnLease,
    on_a_harness: bool,
    outcome: lifecycle::TurnOutcome,
    modes: Option<serde_json::Value>,
) {
    if !on_a_harness {
        return;
    }
    if outcome == lifecycle::TurnOutcome::Failed {
        crate::sessions::process::forget(db, lease).await;
    } else if let Some(modes) = modes {
        crate::sessions::process::record_modes(db, lease, &modes).await;
    }
}

/// Release the terminals the turn left open, but those the sessions in `kept_for` opened.
async fn release_open_terminals(
    lease: &TurnLease,
    open: &OpenTerminals,
    kept_for: &std::collections::HashSet<String>,
) {
    let released = open
        .terminals
        .release_all_except(open.commands.as_ref(), kept_for)
        .await;
    if released > 0 {
        tracing::info!(session_id = %lease.session_id, released, "released the terminals the turn left open");
    }
}

/// Close the questions the turn asked that nobody answered (`coding::questions`), but those the
/// sessions in `kept_for` asked. Best effort: a failure leaves them open, and a later suspend of
/// the session closes them.
async fn close_open_questions(
    db: &sqlx::PgPool,
    lease: &TurnLease,
    questions: &TurnQuestions,
    kept_for: &std::collections::HashSet<String>,
) {
    match questions.close_open_except(db, kept_for).await {
        Ok(0) => {}
        Ok(closed) => {
            tracing::info!(session_id = %lease.session_id, closed, "coding HITL: closed the questions the turn left unanswered");
        }
        Err(e) => {
            tracing::warn!(session_id = %lease.session_id, error = %e, "coding HITL: could not close the turn's unanswered questions");
        }
    }
}

/// A failed turn's terminal event, with the real reason when the turn's lease is gone.
async fn explain_failure(
    err: AcpError,
    db: &sqlx::PgPool,
    lease: &TurnLease,
    lease_secs: i64,
    heartbeat_secs: u64,
    started_at: chrono::DateTime<Utc>,
) -> TurnEvent {
    let budget = Duration::from_secs(heartbeat_secs);
    if lifecycle::heartbeat_retrying(db, lease, lease_secs, budget).await == lifecycle::Beat::Lost {
        let message = lease_lost_message(db, &lease.session_id, started_at).await;
        return TurnEvent::Failed(AcpError::Cancelled(message.to_owned()));
    }
    TurnEvent::Failed(err)
}

/// The reasons people gave for rejecting this session's tool calls that no turn has told the agent
/// yet. Only an agent that gates its tool use (`hitl_enabled`) asks anyone, and only a turn for a
/// known user and agent can be matched to its rows. None for a prompt that must reach the agent as
/// typed (a `/` command, [`may_carry_feedback`]): the notes wait for the next message.
async fn unsent_rejections(state: &AppState, req: &CodingTurnRequest) -> Vec<Rejection> {
    let agent_id = uuid::Uuid::parse_str(req.spec.container_id.as_str()).ok();
    match (req.hitl_enabled, req.user_id, agent_id) {
        (true, Some(owner), Some(agent_id)) if may_carry_feedback(&req.prompt) => {
            SessionQuestions {
                session_id: &req.session_id,
                owner,
            }
            .unsent_rejections(&state.db, agent_id)
            .await
        }
        _ => Vec::new(),
    }
}

/// Poll the runtime until the container is `Running`, or fail if it crashes or
/// the readiness window elapses.
async fn wait_for_running(state: &AppState, id: &ContainerId) -> Result<(), CodingTurnError> {
    let deadline = tokio::time::Instant::now() + READINESS_TIMEOUT;
    loop {
        let status = state.runtime.status(id).await?;
        match status.state {
            RuntimeState::Running => return Ok(()),
            RuntimeState::Crashed | RuntimeState::Failed => return Err(CodingTurnError::NotReady),
            _ if tokio::time::Instant::now() >= deadline => return Err(CodingTurnError::NotReady),
            _ => tokio::time::sleep(READINESS_POLL).await,
        }
    }
}

/// Build the `session/new` parameters, attaching the Nasiko MCP gateway as an
/// HTTP MCP server when a session token and a gateway URL are both configured.
///
/// Per the ACP spec the agent uses each entry's `headers` to authenticate to the
/// MCP server, so the session token rides `Authorization: Bearer …` there — the
/// gateway verifies it exactly as it does for the agent's model calls (NAS-839).
/// With no token or no gateway URL the session simply has no MCP servers.
///
/// We only inject over a transport the agent advertised at `initialize`: if the
/// gateway is required but the agent didn't negotiate HTTP MCP
/// (`agent_supports_http_mcp`), we return [`CodingTurnError::McpGatewayUnsupported`]
/// rather than hand it a server it will ignore (the agent would then run with no
/// tools and no clear reason why). SSE fallback is future work (NAS-838).
pub(crate) fn session_params(
    state: &AppState,
    session_token: &Option<String>,
    cwd: std::path::PathBuf,
    agent_supports_http_mcp: bool,
) -> Result<NewSessionParams, CodingTurnError> {
    let servers = gateway_mcp_servers(
        session_token.as_deref(),
        state.config.mcp_gateway_public_url.as_deref(),
        agent_supports_http_mcp,
    )?;
    Ok(NewSessionParams::new(cwd).with_mcp_servers(servers))
}

/// Decide which MCP servers to attach to `session/new`: the Nasiko gateway over
/// HTTP when a session token and gateway URL are both present, otherwise none.
///
/// Returns [`CodingTurnError::McpGatewayUnsupported`] when the gateway is required
/// but the agent didn't advertise HTTP MCP — failing loud beats handing it a
/// transport it will silently ignore. Pure (no `AppState`) so it is unit-testable.
fn gateway_mcp_servers(
    session_token: Option<&str>,
    gateway_url: Option<&str>,
    agent_supports_http_mcp: bool,
) -> Result<Vec<McpServer>, CodingTurnError> {
    match (session_token, gateway_url) {
        (Some(token), Some(gateway_url)) => {
            if !agent_supports_http_mcp {
                tracing::warn!(
                    "coding-agent: MCP gateway configured but agent did not advertise \
                     HTTP MCP support; refusing to start a toolless turn"
                );
                return Err(CodingTurnError::McpGatewayUnsupported);
            }
            Ok(vec![McpServer::Http(
                McpServerHttp::new("nasiko-gateway", gateway_url).headers(vec![HttpHeader::new(
                    "Authorization",
                    format!("Bearer {token}"),
                )]),
            )])
        }
        _ => Ok(Vec::new()),
    }
}

/// A stable, filesystem- and shell-safe per-session label.
///
/// The ACP agent owns how it partitions on-disk state, so this value is not a
/// directory — it is the opaque per-session identifier the attach carries for
/// tracing. Most A2A context ids (`ses_<alnum>`, a UUID) are already valid
/// [`SessionAttach`] segments and pass through unchanged for readability;
/// anything else is mapped to a collision-resistant hash so the label stays a
/// safe, stable segment.
fn safe_session_label(session_id: &str) -> String {
    let already_safe = !session_id.is_empty()
        && session_id.len() <= 63
        && session_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if already_safe {
        session_id.to_owned()
    } else {
        use sha2::{Digest, Sha256};
        let digest = hex::encode(Sha256::digest(session_id.as_bytes()));
        format!("s-{}", &digest[..32])
    }
}

/// What decides how this turn answers the agent's `session/request_permission` requests
/// ([`hitl_permission_policy`]).
///
/// Auto mode (the default) approves everything so a turn runs unattended. When
/// the agent is `hitl_enabled`, route each request to the Nasiko HITL surface via
/// a [`super::permission::HitlPermissionDelegate`] — but only when the turn's user
/// and agent id are both known; if HITL is asked for and either is missing we
/// fail closed (reject every request) rather than silently auto-approving an
/// agent that was meant to be gated. Each question asked is noted in `questions`.
fn policy_input(
    req: &CodingTurnRequest,
    questions: TurnQuestions,
    turn_timeout_secs: u64,
) -> HitlPolicyInput<'_> {
    HitlPolicyInput {
        hitl_enabled: req.hitl_enabled,
        agent_id: uuid::Uuid::parse_str(req.spec.container_id.as_str()).ok(),
        user_id: req.user_id,
        session_id: &req.session_id,
        pending_sink: None,
        cancel: None,
        questions,
        // The exec path has no session modes: it keeps its HITL-or-approve-all rule.
        mode: None,
        // The exec path reads no workspace, so it has no card to hold an answer to.
        approvals: None,
        mcp: None,
        // Nor does it offer the agent subagents.
        subagents: TurnSubagents::default(),
        deadline: super::permission::TurnDeadline::after(Duration::from_secs(turn_timeout_secs)),
    }
}

/// What decides how a turn answers permission requests.
pub(crate) struct HitlPolicyInput<'a> {
    pub hitl_enabled: bool,
    pub agent_id: Option<uuid::Uuid>,
    pub user_id: Option<uuid::Uuid>,
    pub session_id: &'a str,
    /// Persists a pending approval across a suspend (harness sessions only).
    pub pending_sink: Option<Arc<dyn super::permission::PendingPermissionSink>>,
    /// Fired when the task is cancelled, so a pending approval is closed instead of left waiting.
    pub cancel: Option<tokio_util::sync::CancellationToken>,
    /// The turn's record of the questions it asks, which its driver closes when the turn ends.
    pub questions: super::questions::TurnQuestions,
    /// The session mode to hold the agent to. `None` keeps the legacy rule (HITL, else approve all)
    /// exactly as it was, so a session that never picked a mode changes nothing.
    pub mode: Option<GateSpec>,
    /// What each approval card was shown with, which an answer is held to (harness sessions only).
    pub approvals: Option<Arc<super::approval_guard::ApprovalGuard>>,
    /// Classes the MCP gateway's tools for the gate, and hands a person's approval of one on to
    /// the gateway; `None` leaves every MCP call an unknown tool.
    pub mcp: Option<Arc<dyn super::modes::mcp_call::McpTools>>,
    /// Which subagent asked: named on its approvals and on the gate's refusals.
    pub subagents: TurnSubagents,
    /// When the turn ends, shown on each approval card as its expiry.
    pub deadline: super::permission::TurnDeadline,
}

/// How a turn answers the agent's permission requests, over plain values so the exec path
/// ([`policy_input`]) and the harness path share it.
///
/// With a session mode, a [`ModeGate`] answers every request by the mode and puts only an `Ask` to
/// a person. Without one, the legacy rule: HITL on routes each request to a person, HITL off
/// approves everything.
pub(crate) fn hitl_permission_policy(
    state: &AppState,
    input: HitlPolicyInput<'_>,
    notice_tx: mpsc::UnboundedSender<CodingTurnEvent>,
) -> PermissionPolicy {
    match input.mode.clone() {
        Some(spec) => gated_policy(state, input, spec, notice_tx),
        None => legacy_policy(state, input, notice_tx),
    }
}

/// The rule before session modes: HITL on asks a person about everything, off approves everything.
fn legacy_policy(
    state: &AppState,
    input: HitlPolicyInput<'_>,
    notice_tx: mpsc::UnboundedSender<CodingTurnEvent>,
) -> PermissionPolicy {
    if !input.hitl_enabled {
        return PermissionPolicy::ApproveAll;
    }
    match (input.agent_id, input.user_id) {
        (Some(agent_id), Some(user_id)) => {
            let delegate = hitl_delegate(state, input, agent_id, user_id, notice_tx);
            PermissionPolicy::Delegate(Arc::new(delegate))
        }
        _ => {
            tracing::warn!(
                session_id = %input.session_id,
                "coding HITL enabled but the turn's user or agent id is unknown; denying all tool use"
            );
            PermissionPolicy::RejectAll
        }
    }
}

/// A session mode is in force: the gate answers, and a person is asked only where the mode says so.
/// With no known user or agent there is no one to ask, so an `Ask` is refused (see [`ModeGate`]).
fn gated_policy(
    state: &AppState,
    input: HitlPolicyInput<'_>,
    spec: GateSpec,
    notice_tx: mpsc::UnboundedSender<CodingTurnEvent>,
) -> PermissionPolicy {
    let mut gate = ModeGate::from_spec(spec)
        .with_notices(notice_tx.clone())
        .with_subagents(input.subagents.clone());
    if let Some(mcp) = input.mcp.clone() {
        gate = gate.with_mcp(mcp);
    }
    match (input.agent_id, input.user_id) {
        (Some(agent_id), Some(user_id)) => {
            let person = hitl_delegate(state, input, agent_id, user_id, notice_tx);
            gate = gate.with_person(Arc::new(person));
        }
        _ => tracing::warn!(
            session_id = %input.session_id,
            "session mode in force but the turn's user or agent id is unknown; every ask is refused"
        ),
    }
    PermissionPolicy::Delegate(Arc::new(gate))
}

/// The delegate that records each question as a `hitl_requests` row and waits for a person.
fn hitl_delegate(
    state: &AppState,
    input: HitlPolicyInput<'_>,
    agent_id: uuid::Uuid,
    user_id: uuid::Uuid,
    notice_tx: mpsc::UnboundedSender<CodingTurnEvent>,
) -> super::permission::HitlPermissionDelegate {
    let mut delegate = super::permission::HitlPermissionDelegate::new(
        state.hitl_store.clone(),
        agent_id,
        user_id,
        input.session_id.to_owned(),
        Some(notice_tx),
    )
    .with_turn_deadline(input.deadline.clone());
    // Only a harness session records its pending card on the row, and only its shim hands a
    // request the agent still waits on to the next connection.
    if let Some(sink) = input.pending_sink {
        delegate = delegate
            .with_pending_sink(sink)
            .taking_up_earlier_cards(state.db.clone());
    }
    if let Some(cancel) = input.cancel {
        delegate = delegate.with_cancel(cancel);
    }
    if let Some(approvals) = input.approvals {
        delegate = delegate.with_approval_guard(approvals);
    }
    delegate
        .with_questions(input.questions)
        .with_subagents(input.subagents)
}

/// This control-plane replica's stable identity, used as the lease owner so a
/// replica recognizes (and can renew) its own lease across turns.
pub(crate) fn replica_id() -> &'static str {
    static ID: OnceLock<String> = OnceLock::new();
    ID.get_or_init(|| {
        std::env::var("HOSTNAME")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("cp-{}", uuid::Uuid::new_v4()))
    })
}

#[cfg(test)]
mod tests {
    use super::{
        CODING_AGENT_TOOL_CALLS_MAX, CodingAgentToolCall, CodingTurnError, HashMap,
        PERMISSION_ANSWER_GRACE, TurnQuestions, TurnReply, Utc, answer_waiting_permissions,
        answers_the_prompt, elapsed_ms, gateway_mcp_servers, lost_reason, safe_session_label,
    };
    use nasiko_types::{
        CodingAgentTimestampQuality, CodingAgentToolAssociation, CodingAgentToolCallStatus,
    };
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    /// A finished tool call carrying every content field a content-captured event can hold.
    fn tool_call(name: &str) -> CodingAgentToolCall {
        let at = Utc::now();
        CodingAgentToolCall {
            id: "t1".into(),
            name: name.into(),
            kind: "execute".into(),
            model_call_id: None,
            status: CodingAgentToolCallStatus::Succeeded,
            arguments: Some(json!({"command": "ls"})),
            output: Some(json!("a.txt")),
            raw: Some("raw transcript".into()),
            error: Some("stderr".into()),
            started_at: Some(at),
            ended_at: Some(at),
            duration_ms: Some(0),
            association: CodingAgentToolAssociation::Turn,
            timestamp_quality: CodingAgentTimestampQuality::Inferred,
        }
    }

    /// The metadata of a reply with `tool_calls` placed at `places`, and no subagent.
    fn reply_metadata(
        tool_calls: Vec<CodingAgentToolCall>,
        places: &HashMap<String, usize>,
    ) -> Option<serde_json::Value> {
        TurnReply {
            text: "reply".into(),
            tool_calls,
            places: places.clone(),
            subagents: Vec::new(),
            tasks: Vec::new(),
            duration_ms: 0,
            kind: super::ReplyKind::Turn,
            turn_error: None,
        }
        .metadata()
    }

    #[test]
    fn a_failed_turns_error_is_kept_on_its_reply_or_on_a_row_of_its_own() {
        let failed = |text: &str| TurnReply {
            text: text.into(),
            tool_calls: Vec::new(),
            places: HashMap::new(),
            subagents: Vec::new(),
            tasks: Vec::new(),
            duration_ms: 0,
            kind: super::ReplyKind::Turn,
            turn_error: Some(super::turn_error(
                "RequestError: Authentication required\n    at Object.<anonymous> (/usr/lib/codex-acp/dist/index.js:1:1)",
            )),
        };
        let alone = failed("");
        assert!(alone.is_worth_saving(), "saved for its error alone");
        let alone = alone.metadata().expect("its error is metadata");
        assert_eq!(
            alone["coding_agent"]["turn_error"],
            json!({ "message": "RequestError: Authentication required" }),
            "its first line only"
        );
        let with_text = failed("Half of it is done.").metadata().unwrap();
        assert_eq!(
            with_text["coding_agent"]["turn_error"]["message"],
            "RequestError: Authentication required"
        );
        assert!(
            !super::turn_error("failed: deploy --token hunter2-secret").contains("hunter2-secret")
        );
        assert_eq!(super::turn_error(&"x".repeat(600)).chars().count(), 500);
    }

    #[test]
    fn a_reply_with_no_tool_calls_carries_no_metadata() {
        assert_eq!(reply_metadata(Vec::new(), &HashMap::new()), None);
    }

    /// A subagent as the recorder keeps it, with one tool call that carries content.
    fn kept_subagent() -> crate::coding::subagents::KeptSubagent {
        crate::coding::subagents::KeptSubagent {
            id: "agent-1".into(),
            parent_id: None,
            parent_tool_id: Some("toolu_1".into()),
            title: Some("Scout".into()),
            role: Some("Explore".into()),
            model: None,
            state: Some("idle".into()),
            stop_reason: Some("end_turn".into()),
            started_at: Utc::now(),
            ended_at: Some(Utc::now()),
            prompt: Some("Find the router.".into()),
            report: Some("src/router.rs".into()),
            tool_calls: vec![tool_call("deploy --token hunter2-secret")],
            tool_call_count: 1,
            reply_offset: Some(3),
        }
    }

    #[test]
    fn a_replys_subagents_keep_their_text_and_their_calls_metadata_only() {
        let metadata = TurnReply {
            text: "reply".into(),
            tool_calls: Vec::new(),
            places: HashMap::new(),
            subagents: vec![kept_subagent()],
            tasks: Vec::new(),
            duration_ms: 0,
            kind: super::ReplyKind::Turn,
            turn_error: None,
        }
        .metadata()
        .expect("a subagent alone is worth keeping");
        let coding = &metadata["coding_agent"];
        assert_eq!(coding["tool_calls"], json!([]));
        let subagent = &coding["subagents"][0];
        assert_eq!(subagent["id"], "agent-1");
        assert_eq!(subagent["parent_id"], serde_json::Value::Null);
        assert_eq!(subagent["parent_tool_id"], "toolu_1");
        assert_eq!(subagent["title"], "Scout");
        assert_eq!(subagent["role"], "Explore");
        assert_eq!(subagent["state"], "idle");
        assert_eq!(subagent["prompt"], "Find the router.");
        assert_eq!(subagent["report"], "src/router.rs");
        assert_eq!(subagent["reply_offset"], 3);
        let call = &subagent["tool_calls"][0];
        assert_eq!(
            call["name"],
            format!("deploy --token {}", super::super::args::MASK)
        );
        for content in ["arguments", "output", "raw", "error"] {
            assert!(call.get(content).is_none(), "{content} kept: {call}");
        }
    }

    #[test]
    fn a_reply_without_subagents_has_no_subagents_key() {
        let metadata =
            reply_metadata(vec![tool_call("ls")], &HashMap::new()).expect("one tool call");
        assert!(metadata["coding_agent"].get("subagents").is_none());
    }

    #[test]
    fn a_replys_tool_calls_keep_their_facts_and_drop_their_content() {
        let metadata =
            reply_metadata(vec![tool_call("Read file")], &HashMap::new()).expect("one tool call");
        let coding = &metadata["coding_agent"];
        assert_eq!(coding["capture_policy"], "metadata_only");
        let call = &coding["tool_calls"][0];
        assert_eq!(call["id"], "t1");
        assert_eq!(call["name"], "Read file");
        assert_eq!(call["kind"], "execute");
        assert_eq!(call["status"], "succeeded");
        assert_eq!(call["duration_ms"], 0);
        for content in ["arguments", "output", "raw", "error"] {
            assert!(call.get(content).is_none(), "{content} kept: {call}");
        }
    }

    #[test]
    fn a_tool_calls_name_is_masked_like_the_streams_title() {
        let metadata = reply_metadata(
            vec![tool_call("deploy --token hunter2-secret")],
            &HashMap::new(),
        )
        .expect("one tool call");
        let name = &metadata["coding_agent"]["tool_calls"][0]["name"];
        assert_eq!(
            name,
            &format!("deploy --token {}", super::super::args::MASK)
        );
    }

    #[test]
    fn a_reply_says_where_each_call_it_kept_came_in_its_text() {
        let mut second = tool_call("ls");
        second.id = "t2".into();
        let places = HashMap::from([
            ("t1".to_owned(), 0),
            ("t2".to_owned(), 12),
            ("not-kept".to_owned(), 30),
        ]);
        let metadata =
            reply_metadata(vec![tool_call("Read file"), second], &places).expect("tool calls");
        assert_eq!(
            metadata["coding_agent"]["reply_offsets"],
            json!({"t1": 0, "t2": 12})
        );
    }

    #[test]
    fn a_reply_keeps_no_more_tool_calls_than_an_event_may_hold() {
        let calls = vec![tool_call("ls"); CODING_AGENT_TOOL_CALLS_MAX + 1];
        let metadata = reply_metadata(calls, &HashMap::new()).expect("tool calls");
        let kept = metadata["coding_agent"]["tool_calls"]
            .as_array()
            .map(Vec::len);
        assert_eq!(kept, Some(CODING_AGENT_TOOL_CALLS_MAX));
    }

    /// Rejection notes are marked as passed on once the agent works on the prompt that carried
    /// them, not on a notice it sends of its own accord before reading it.
    #[test]
    fn only_the_agent_working_on_the_prompt_marks_its_notes_passed_on() {
        use agent_client_protocol::v1::schema::{ContentChunk, CurrentModeUpdate, SessionUpdate};
        use nasiko_acp_client::{StopReason, TurnEvent};
        let update = |u: SessionUpdate| TurnEvent::Update(Box::new(u));
        assert!(answers_the_prompt(&update(
            SessionUpdate::AgentMessageChunk(ContentChunk::new("ok".into()))
        )));
        assert!(answers_the_prompt(&TurnEvent::Finished(
            StopReason::EndTurn
        )));
        assert!(!answers_the_prompt(&update(
            SessionUpdate::CurrentModeUpdate(CurrentModeUpdate::new("plan".to_owned()))
        )));
    }

    #[test]
    fn a_missing_signing_secret_is_named_to_the_caller() {
        let e = CodingTurnError::from_credential(
            "session credential",
            nasiko_session_token::SessionTokenError::SecretNotConfigured,
        );
        assert!(
            matches!(&e, CodingTurnError::NotConfigured(m) if m.contains("AGENT_JWT_SECRET")),
            "{e:?}"
        );
    }

    #[test]
    fn any_other_credential_failure_stays_an_internal_setup_error() {
        let e = CodingTurnError::from_credential(
            "session credential",
            nasiko_session_token::SessionTokenError::MissingToken,
        );
        assert!(matches!(e, CodingTurnError::Setup(_)), "{e:?}");
    }

    #[test]
    fn a_lost_lease_is_worded_by_what_the_row_says() {
        use chrono::Duration as D;
        let started = Utc::now();
        // Gone, or deleted: deleted.
        assert_eq!(lost_reason(None, started), "session was deleted");
        assert_eq!(
            lost_reason(Some(("running", true, None)), started),
            "session was deleted"
        );
        // Mid-suspend, or a suspend that settled during this turn: suspended.
        assert_eq!(
            lost_reason(Some(("stopping", false, None)), started),
            "session was suspended"
        );
        let during = Some(started + D::seconds(1));
        assert_eq!(
            lost_reason(Some(("parked", false, during)), started),
            "session was suspended"
        );
        // A suspension from before this turn started is not why it ended.
        let before = Some(started - D::seconds(60));
        assert_eq!(
            lost_reason(Some(("parked", false, before)), started),
            "session was reset; the turn lost its lease"
        );
        assert_eq!(
            lost_reason(Some(("running", false, None)), started),
            "session was reset; the turn lost its lease"
        );
    }

    #[test]
    fn gateway_attached_only_when_token_and_url_present() {
        // Both present and the agent speaks HTTP MCP: attach exactly the gateway.
        let servers = gateway_mcp_servers(Some("tok"), Some("https://gw"), true).unwrap();
        assert_eq!(servers.len(), 1);

        // Missing either half: no MCP servers, no error.
        assert!(
            gateway_mcp_servers(None, Some("https://gw"), true)
                .unwrap()
                .is_empty()
        );
        assert!(
            gateway_mcp_servers(Some("tok"), None, true)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn gateway_required_but_no_http_mcp_is_an_error() {
        // Token + URL mean the gateway is required; an agent without HTTP MCP must
        // fail loud rather than be handed a transport it will ignore.
        assert!(matches!(
            gateway_mcp_servers(Some("tok"), Some("https://gw"), false),
            Err(CodingTurnError::McpGatewayUnsupported)
        ));
    }

    #[test]
    fn no_gateway_configured_tolerates_a_non_http_mcp_agent() {
        // With nothing to inject, the agent's MCP support is irrelevant — no error.
        assert!(gateway_mcp_servers(None, None, false).unwrap().is_empty());
    }

    #[test]
    fn safe_session_ids_pass_through_unchanged() {
        // The common shapes — a "ses_" id and a UUID — are already valid path
        // segments, so they stay readable.
        for id in [
            "ses_01HX8ZP7Q9",
            "6b1f2c9a-0e4d-4a1b-9c3e-2f5a7d8e1b0c",
            "plain_name-1",
        ] {
            assert_eq!(safe_session_label(id), id);
        }
    }

    #[test]
    fn unsafe_session_ids_hash_to_a_safe_stable_name() {
        // Anything with a separator, colon, emptiness, or over-length becomes a
        // safe hashed label — deterministic and collision-resistant.
        for id in ["a/b", "has:colon", "", &"x".repeat(100)] {
            let name = safe_session_label(id);
            assert!(name.starts_with("s-"), "{id:?} -> {name:?}");
            assert_eq!(name.len(), 34);
            assert!(
                name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{name:?} must be a safe segment"
            );
            // Stable: same input always yields the same label.
            assert_eq!(safe_session_label(id), name);
        }
    }

    #[test]
    fn distinct_unsafe_ids_get_distinct_labels() {
        assert_ne!(safe_session_label("a/b"), safe_session_label("a/c"));
    }

    /// The questions of a turn that asked a person one.
    fn asked_once() -> TurnQuestions {
        let questions = TurnQuestions::default();
        questions.record(uuid::Uuid::new_v4(), "root");
        questions
    }

    #[test]
    fn a_forced_end_that_asked_a_person_ends_the_waits_and_keeps_the_connection_briefly() {
        let waits = CancellationToken::new();
        let before = tokio::time::Instant::now();
        let due = answer_waiting_permissions(Some(&waits), &asked_once())
            .expect("the answers are given time to go out");
        assert!(waits.is_cancelled(), "every wait in progress is ended");
        assert!(due > before && due <= tokio::time::Instant::now() + PERMISSION_ANSWER_GRACE);
    }

    #[test]
    fn a_forced_end_that_asked_nobody_ends_the_waits_and_closes_at_once() {
        let waits = CancellationToken::new();
        assert_eq!(
            answer_waiting_permissions(Some(&waits), &TurnQuestions::default()),
            None
        );
        assert!(waits.is_cancelled());
    }

    #[test]
    fn a_forced_end_with_no_wait_to_end_closes_at_once() {
        // The exec path: its permission delegate has no token to end a wait with.
        assert_eq!(answer_waiting_permissions(None, &asked_once()), None);
    }

    #[test]
    fn a_replys_duration_is_never_negative_and_fits_its_column() {
        let start = Utc::now();
        assert_eq!(
            elapsed_ms(start, start + chrono::Duration::milliseconds(1500)),
            1500
        );
        assert_eq!(elapsed_ms(start, start - chrono::Duration::seconds(3)), 0);
        assert_eq!(
            elapsed_ms(start, start + chrono::Duration::days(40)),
            i32::MAX
        );
    }
}
