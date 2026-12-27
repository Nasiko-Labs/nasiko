//! One turn of a harness session, run on the `SandboxProvider`: take the session's turn lease,
//! acquire (or resume) its sandbox, attach over WebSocket, drive the ACP turn, stream it as A2A
//! SSE.
//!
//! The exec-based coding path (`coding::turn`) does the same job against a container it execs
//! into; this one talks to the shim inside a per-session sandbox. Everything that does not
//! depend on the transport is shared with it: the lease, the permission policy, the ACP session
//! open/restore, the turn driver (heartbeat, deadline, reply persistence, telemetry) and the SSE
//! mapping.
//!
//! # The credential
//!
//! A sandbox's environment is applied whenever the provider creates or recreates it, and the
//! provider contract is that every acquire passes the full, stable env. So the *sandbox token*
//! is minted once, kept encrypted on the session row (`sessions::token`), and every acquire
//! decrypts it and rebuilds the whole env from it. It is replaced only when missing, unusable
//! (secret rotated) or within 24 h of expiry, and then the sandbox is stopped first so the new
//! env lands: suspended where the provider resumes it on the new env, released only where it
//! cannot (`sessions::token::stop_for_new_env`), so its files stay. The same token is the ACP
//! MCP header the harness reaches the MCP gateway with ([`begin_prompt`]): the harness and its MCP
//! client outlive a turn, so a credential of the turn's own would be dead on the next one. A
//! failed acquire revokes nothing: a container or pod that survived the failure still carries
//! the token.
//!
//! The token names the session's agent, the user's own harness agent (`sessions::own_agent`), so
//! the router and the gateway resolve the user's own settings.
//!
//! # The profile
//!
//! The model the harness asks the router for, and the per-harness settings that point it there,
//! are the session's *profile* (`sessions::profile`), rendered on every turn from the LLM config
//! the router resolves for the session's agent (the one attached to it, else its owner's
//! default) and the HITL toggle. It joins the env (and, for a harness that reads its
//! settings from disk, the `files` the shim writes before the harness starts). A handshake-mode
//! shim restarts the harness when the configuration changes, so a changed profile reaches a
//! running sandbox on the next turn; an env-mode sandbox carries the profile it was created with
//! until it is released and created again (Codex's HITL argv likewise).
//!
//! # Runtime state on failure
//!
//! The row says `starting` while a turn, or the start of a new session's sandbox
//! (`sessions::start`), is setting the sandbox up. A turn that fails before the sandbox
//! was acquired leaves the row as it found it when it already had a sandbox (`sandbox_ref` set),
//! and `parked` when it did not: parking a row whose sandbox is alive would orphan it. A turn
//! that fails after acquire leaves the row `running`, so the next turn re-attaches and the idle
//! reaper suspends it if nobody does.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::response::Response;
use futures::FutureExt as _;
use futures::future::BoxFuture;
use nasiko_acp_client::{AcpConnectConfig, AcpConnection, AcpError, SessionId, connect_ws};
use nasiko_runtime::{
    HARNESS_HOME_DIR, RuntimeError, SandboxHandle, SandboxKey, SandboxSpec, SandboxTransport,
    WORKSPACE_MOUNT,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::background::{
    self, BackgroundEntry, BackgroundOutlet, Backlog, LiveMode, SandboxRestarts, end::RootRule,
};
use super::catalog::{Harness, HarnessCatalog, spec_for_session};
use super::files::ShimFiles;
use super::handshake::{
    Configure, ControlClient, HandshakeError, Preparation, Prepared, START_WAIT, acp_tls,
    configure_body, control_http, first_start_wait, prepare, sanitize_routing, upgrade_headers,
};
use super::identity::{session_env, shim_token};
use super::keys::{session_key, set_sandbox_key};
use super::live::{LiveRegistration, LiveTurn};
use super::model::{SessionRow, SessionRuntimeState, SessionStore};
use super::modes as session_modes;
use super::pending::{clear_pending, set_pending};
use super::process::{self, HarnessProcess};
use super::profile::{Effort, HarnessProfile, ModelChoice, ProfileInputs, model_choice_for_agent};
use super::scratch::{add_scratch_env, session_scratch_dir};
use super::token::{TokenNeeds, confirm_lease, ensure_sandbox_token, stop_for_new_env};
use crate::coding::approval_guard::ApprovalGuard;
use crate::coding::lifecycle::{self, TurnLease};
use crate::coding::modes::apply::{Applied, Wanted, apply_session_mode};
use crate::coding::modes::approvals::Approvals;
use crate::coding::modes::event::{ModeActor, ModeEvent};
use crate::coding::modes::gate::{GateSpec, ModeLevel};
use crate::coding::modes::harness_modes::HarnessModes;
use crate::coding::modes::mapping::ModeMap;
use crate::coding::modes::scope::WorkspaceRoots;
use crate::coding::permission::{PendingPermissionSink, TurnDeadline};
use crate::coding::proxy::{CodexPosture, CodingAgentKind, HarnessTarget};
use crate::coding::questions::{
    SessionQuestions, TurnQuestions, may_carry_feedback, prompt_with_feedback,
};
use crate::coding::subagents::TurnSubagents;
use crate::coding::turn::{
    CodingTurnError, CodingTurnEvent, DriveTurn, HitlPolicyInput, ShimRestart, TelemetryKeys,
    hitl_permission_policy, new_turn_telemetry, replica_id, session_params,
};
use crate::state::AppState;
use sqlx::PgPool;

/// How many times a refused or unreachable shim is retried right after `acquire`: the sandbox
/// may still be booting its shim when the provider returns.
const MAX_CONNECT_ATTEMPTS: u32 = 3;
const CONNECT_BACKOFF: Duration = Duration::from_millis(500);

/// How long a turn waits for the reaper to finish suspending the session's sandbox before it
/// reports the session busy. 15 s covers the common case; a Docker stop can take up to its 10 s
/// grace plus the operation timeout, after which the turn is `Busy` and the client retries.
/// `acquire` is create-or-resume, so once the row is `parked` the turn simply resumes the
/// sandbox.
const SUSPEND_WAIT: Duration = Duration::from_secs(15);
/// How often a turn waiting for the lease looks again.
const LEASE_POLL: Duration = Duration::from_millis(250);

/// What one harness turn needs from its caller. The caller has already authorized the user,
/// resolved the session (`SessionStore::find_or_create_for_harness`) and opened the flow the
/// session token binds to.
pub struct HarnessTurnRequest<'a> {
    pub target: &'a HarnessTarget,
    pub session: SessionRow,
    pub user_id: Uuid,
    pub prompt: &'a str,
    pub flow_id: &'a str,
    pub task_id: &'a str,
}

/// Run the turn and return its events as A2A `message/stream` SSE. Its callers have asked the
/// session admission already (`super::admission`), before anything was written for the turn.
///
/// The turn is registered as a live task (its id is the request's task id) before it starts, so
/// `tasks/cancel` and `tasks/resubscribe` can reach it. It runs in a task of its own, which
/// publishes its frames to a broadcast; this response is the first subscriber. So the turn keeps
/// running if this client disconnects, while it starts too (and can be re-attached or cancelled);
/// the turn deadline still bounds it.
///
/// What this answers depends on how far the turn gets before it has to wait for its session's
/// sandbox ([`TurnOutlet`]):
/// - refused before then (another turn holds the session, a suspend took it, the session is gone):
///   the error, which the caller answers with its status as before;
/// - started without waiting (the sandbox was running): the stream, once the turn has started;
/// - waiting for the sandbox to be started or resumed, or for the session's own start to finish:
///   the stream at once, opening with a `sandbox` `starting` frame. Whatever stops the turn from
///   then on (no room on the user's harness agent included) ends that stream with an `error`
///   event and a `failed` frame.
pub async fn run_harness_turn_sse(
    state: &AppState,
    req: HarnessTurnRequest<'_>,
) -> Result<Response, CodingTurnError> {
    // Registered before anything is awaited. The turn's task holds the registration, and the
    // driver keeps it until the turn has finished; a start that fails drops it.
    let (live, first) = LiveTurn::register(req.task_id);
    let (outlet, early) = TurnOutlet::new(state, &req, &live);
    tokio::spawn(OwnedTurn::of(state, req).run(live, outlet));
    match early.await {
        Ok(Early::Started | Early::Waking) => Ok(super::live::sse(first)),
        Ok(Early::Refused(error)) => Err(error),
        // The task ended without a word: it panicked, and its registration went with it.
        Err(_) => Err(CodingTurnError::Setup(
            "the turn stopped before it started".into(),
        )),
    }
}

/// A turn's request, owned, so the turn runs in a task of its own.
struct OwnedTurn {
    state: AppState,
    target: HarnessTarget,
    session: SessionRow,
    user_id: Uuid,
    prompt: String,
    flow_id: String,
    task_id: String,
}

impl OwnedTurn {
    fn of(state: &AppState, req: HarnessTurnRequest<'_>) -> Self {
        Self {
            state: state.clone(),
            target: req.target.clone(),
            session: req.session,
            user_id: req.user_id,
            prompt: req.prompt.to_owned(),
            flow_id: req.flow_id.to_owned(),
            task_id: req.task_id.to_owned(),
        }
    }

    /// Start the turn, tell the request how the start went while it waits for that, and publish
    /// the turn's frames.
    async fn run(self, live: Arc<LiveRegistration>, outlet: TurnOutlet) {
        let Self {
            state,
            target,
            session,
            user_id,
            prompt,
            flow_id,
            task_id,
        } = self;
        let context_id = session.session_id.clone();
        let req = HarnessTurnRequest {
            target: &target,
            session,
            user_id,
            prompt: &prompt,
            flow_id: &flow_id,
            task_id: &task_id,
        };
        let started = match run_harness_turn(&state, req, live, Some(&outlet)).await {
            Ok(started) => started,
            Err(error) => {
                if let Some(error) = outlet.refused(error) {
                    outlet.not_started(&error).await;
                }
                return;
            }
        };
        outlet.started();
        let frames = crate::coding::sse::frames_seeded(
            started.events,
            crate::coding::sse::StreamIds {
                task_id,
                context_id,
                agent: target.harness_id.clone(),
                files: Some(started.files),
                roots: started.roots,
                approvals: Some(started.approvals),
                mcp: Some(Arc::new(super::mcp_catalog::GatewayCatalog {
                    db: state.db.clone(),
                    agent_id: target.agent_id,
                })),
            },
            started.seed,
        );
        futures::pin_mut!(frames);
        while let Some(frame) = futures::StreamExt::next(&mut frames).await {
            outlet.publish(frame).await;
        }
    }
}

/// How a turn's start reaches the request it came in on.
enum Early {
    /// The turn started; its frames follow on the stream.
    Started,
    /// The turn waits for its session's sandbox; the stream is open and says so.
    Waking,
    /// The turn was refused before it had to wait.
    Refused(CodingTurnError),
}

/// Where a turn's frames go (its subscribers on this replica, and other replicas through Redis),
/// and how the request it came in on learns how its start went. The request waits for the first
/// of: the turn started, it was refused, or it has to wait for its session's sandbox. The last
/// answers the request at once, with a `sandbox` `starting` frame first, so a client does not wait
/// in silence while a sandbox wakes; from then on the turn answers on its stream alone.
pub(super) struct TurnOutlet {
    early: std::sync::Mutex<Option<tokio::sync::oneshot::Sender<Early>>>,
    publisher: LiveTurn,
    /// Made on the first frame, so a refused turn opens no Redis connection.
    remote: std::sync::OnceLock<super::live::FramePublisher>,
    redis: redis::Client,
    task_id: String,
    context_id: String,
}

impl TurnOutlet {
    fn new(
        state: &AppState,
        req: &HarnessTurnRequest<'_>,
        live: &LiveRegistration,
    ) -> (Self, tokio::sync::oneshot::Receiver<Early>) {
        Self::to(
            LiveTurn::clone(live),
            state.redis.client().clone(),
            req.task_id,
            &req.session.session_id,
        )
    }

    fn to(
        publisher: LiveTurn,
        redis: redis::Client,
        task_id: &str,
        context_id: &str,
    ) -> (Self, tokio::sync::oneshot::Receiver<Early>) {
        let (early, answer) = tokio::sync::oneshot::channel();
        let outlet = Self {
            early: std::sync::Mutex::new(Some(early)),
            publisher,
            remote: std::sync::OnceLock::new(),
            redis,
            task_id: task_id.to_owned(),
            context_id: context_id.to_owned(),
        };
        (outlet, answer)
    }

    /// The request's answer, if it has not been given yet.
    fn take_early(&self) -> Option<tokio::sync::oneshot::Sender<Early>> {
        self.early
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    /// The turn is about to wait for its session's sandbox: answer the request now, with a frame
    /// that says so. Only the first call does anything.
    pub(super) async fn waking(&self) {
        let Some(early) = self.take_early() else {
            return;
        };
        let _ = early.send(Early::Waking);
        let frame = crate::coding::sse::sandbox_starting_sse(&self.task_id, &self.context_id);
        self.publish(frame).await;
    }

    fn started(&self) {
        if let Some(early) = self.take_early() {
            let _ = early.send(Early::Started);
        }
    }

    /// Give the refusal to the request while it waits for an answer; once the stream is open,
    /// give it back to be told there.
    fn refused(&self, error: CodingTurnError) -> Option<CodingTurnError> {
        let Some(early) = self.take_early() else {
            return Some(error);
        };
        // A request that stopped waiting has nobody to tell.
        let _ = early.send(Early::Refused(error));
        None
    }

    /// End an open stream whose turn stopped before it ran.
    async fn not_started(&self, error: &CodingTurnError) {
        let (code, message, retryable) = not_started_reason(error, &self.context_id);
        let frames = crate::coding::sse::not_started_sse(
            &self.task_id,
            &self.context_id,
            code,
            &message,
            retryable,
        );
        for frame in frames {
            self.publish(frame).await;
        }
    }

    /// Send one frame to every subscriber of the turn.
    async fn publish(&self, frame: String) {
        self.publisher.publish(frame.clone());
        // Other replicas follow this turn through Redis; the local subscribers never do.
        let remote = self
            .remote
            .get_or_init(|| super::live::FramePublisher::spawn(&self.redis, &self.task_id));
        remote.publish(frame).await;
    }
}

const START_FAILED: &str = "start_failed";

/// The code a client can act on for why a turn, or a session's start, did not run.
pub(super) fn not_started_code(error: &CodingTurnError) -> &'static str {
    match error {
        CodingTurnError::Busy | CodingTurnError::BackgroundBusy | CodingTurnError::Superseded => {
            "session_busy"
        }
        CodingTurnError::BackgroundRunning => "background_running",
        CodingTurnError::SessionLimit => "session_limit",
        CodingTurnError::NotConfigured(_) => "not_configured",
        _ => START_FAILED,
    }
}

/// What the stream says of a turn that stopped before it ran: its [`not_started_code`], the
/// text to show, and whether sending the message again may work. A failure inside the platform is
/// logged here and named in no detail.
fn not_started_reason(error: &CodingTurnError, session_id: &str) -> (&'static str, String, bool) {
    let code = not_started_code(error);
    match error {
        CodingTurnError::NotConfigured(message) => (code, message.clone(), false),
        other if code == START_FAILED => {
            tracing::error!(%session_id, error = %other, "harness turn failed to start");
            (
                code,
                "the session's sandbox could not be started".to_owned(),
                true,
            )
        }
        other => (code, other.to_string(), true),
    }
}

/// A turn that has started: its events, and its sandbox's workspace to read diffs from.
struct StartedTurn {
    events: mpsc::UnboundedReceiver<CodingTurnEvent>,
    /// What the turn's stream starts from: the tasks earlier replies left alive, as they stood
    /// before this connection read anything, so their news this turn reads goes out as theirs.
    seed: crate::coding::events::StreamSeed,
    files: Arc<dyn crate::coding::files::SessionFiles>,
    /// The session's own directories, which its calls' risk is judged against.
    roots: WorkspaceRoots,
    /// What the turn's approval cards were shown with, which its answers are held to.
    approvals: Arc<ApprovalGuard>,
}

/// A turn (or a start, `sessions::start`) that failed while setting the sandbox up, and the
/// state the session should be left in.
pub(super) struct StartFailure {
    pub(super) error: CodingTurnError,
    pub(super) leave: SessionRuntimeState,
}

impl StartFailure {
    /// Failed before a sandbox was acquired.
    fn before_acquire(session: &SessionRow, error: impl Into<CodingTurnError>) -> Self {
        Self {
            error: error.into(),
            leave: prior_state(session),
        }
    }

    /// Failed with the sandbox up.
    fn running(error: impl Into<CodingTurnError>) -> Self {
        Self {
            error: error.into(),
            leave: SessionRuntimeState::Running,
        }
    }
}

/// The state a session had before this turn began: its own state when it already owns a sandbox
/// (`running`, or `starting` when another attempt was mid-acquire; never `parked` while a sandbox
/// exists), `parked` when it has none.
fn prior_state(session: &SessionRow) -> SessionRuntimeState {
    if session.sandbox_ref.is_none() {
        return SessionRuntimeState::Parked;
    }
    match session.runtime_state.as_str() {
        "running" => SessionRuntimeState::Running,
        "starting" => SessionRuntimeState::Starting,
        _ => SessionRuntimeState::Parked,
    }
}

/// Start the turn. A turn that does not start (busy, superseded, or failed setup) withdraws its
/// flow, so the rejected message is not mistaken for the session's latest turn.
async fn run_harness_turn(
    state: &AppState,
    req: HarnessTurnRequest<'_>,
    live: Arc<LiveRegistration>,
    outlet: Option<&TurnOutlet>,
) -> Result<StartedTurn, CodingTurnError> {
    let (flow_id, agent_id) = (req.flow_id.to_owned(), req.target.agent_id);
    let started = start_harness_turn(state, req, live, outlet).await;
    if started.is_err() {
        crate::flows::abandon_rejected(&state.db, &flow_id, agent_id).await;
    }
    started
}

async fn start_harness_turn(
    state: &AppState,
    req: HarnessTurnRequest<'_>,
    live: Arc<LiveRegistration>,
    outlet: Option<&TurnOutlet>,
) -> Result<StartedTurn, CodingTurnError> {
    // The turn id is the A2A task id, so `tasks/*` find the turn by the id the client was given.
    let turn_id = req.task_id.to_owned();
    let session_id = req.session.session_id.clone();
    let lease = acquire_lease(state, &session_id, &turn_id, outlet).await?;

    // Past this point a failure must release the lease, or the session is wedged until it
    // lapses. The row the caller resolved may be stale by now (a suspend or a clear can have
    // settled while the lease was awaited), so every decision below reads it again.
    let session = match SessionStore::new(state.db.clone()).get(&session_id).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            let _ = lifecycle::release_turn(&state.db, &lease).await;
            return Err(CodingTurnError::Setup("session no longer exists".into()));
        }
        Err(e) => {
            let _ = lifecycle::release_turn(&state.db, &lease).await;
            return Err(e.into());
        }
    };
    let req = HarnessTurnRequest { session, ..req };

    let (setup_beat, lease_lost) = StartHeartbeat::spawn(state, &lease);
    let ctx = TurnCtx {
        state,
        req: &req,
        lease: &lease,
        turn_id: &turn_id,
        live,
        lease_lost,
        questions: TurnQuestions::default(),
        subagents: TurnSubagents::default(),
        outlet,
        deadline: TurnDeadline::after(harness_turn_timeout(state)),
    };
    let started = start_turn(&ctx).await;
    drop(setup_beat);
    match started {
        Ok(turn) => Ok(turn),
        Err(failure) => {
            // State first, then the lease: releasing it first would let another turn start in
            // between and have this write land on its row.
            let left = SessionStore::new(state.db.clone())
                .set_runtime_state_fenced(&lease, failure.leave)
                .await;
            warn_missed_write("leave state", &session_id, left);
            let _ = lifecycle::release_turn(&state.db, &lease).await;
            Err(failure.error)
        }
    }
}

/// Take the session's turn lease, waiting out an in-progress suspend (up to [`SUSPEND_WAIT`]) or
/// the start of the session's sandbox (`sessions::start`, up to the call timeout, since the turn
/// would otherwise start the sandbox itself). Either wait ends in a sandbox coming up, so the client
/// is told before it starts. A background phase (`sessions::background`) that holds the session is
/// asked to hand it over, once, and waited for (bounded): its subagents go on under this turn.
/// `Busy` when another turn holds it, or the wait runs out; `BackgroundBusy` when the phase did not
/// let the session go in time.
async fn acquire_lease(
    state: &AppState,
    session_id: &str,
    turn_id: &str,
    outlet: Option<&TurnOutlet>,
) -> Result<TurnLease, CodingTurnError> {
    let store = SessionStore::new(state.db.clone());
    let mut waiting_since = tokio::time::Instant::now();
    let start_wait = Duration::from_secs(state.config.agent_call_timeout_secs);
    let mut asked_to_hand_over = false;
    loop {
        let lease = lifecycle::acquire_turn(
            &state.db,
            session_id,
            replica_id(),
            turn_id,
            state.config.coding_agent_turn_lease_secs,
        )
        .await?;
        if let Some(lease) = lease {
            return Ok(lease);
        }
        let wait = match store.get(session_id).await? {
            Some(row) if is_suspending(&row) => SUSPEND_WAIT,
            Some(row) if super::start::is_starting(&row) => start_wait,
            // The phase is asked to hand the session over and waited for; once it has, the lease
            // is taken as any free lease is. Refused as a running turn is, saying why, when it
            // does not let go in time.
            Some(row) if background::is_background(&row) => {
                if asked_to_hand_over || !background::take_over(state, session_id).await? {
                    return Err(CodingTurnError::BackgroundBusy);
                }
                asked_to_hand_over = true;
                // A suspend or a start found next gets its whole wait, from now.
                waiting_since = tokio::time::Instant::now();
                continue;
            }
            _ => return Err(CodingTurnError::Busy),
        };
        if waiting_since.elapsed() >= wait {
            return Err(CodingTurnError::Busy);
        }
        if let Some(outlet) = outlet {
            outlet.waking().await;
        }
        tokio::time::sleep(LEASE_POLL).await;
    }
}

/// Log a failure-path state write that missed because a suspend claim took the lease: the row
/// now belongs to the claim, and there is nothing left for this turn to write.
pub(super) fn warn_missed_write(what: &str, session_id: &str, result: sqlx::Result<bool>) {
    match result {
        Ok(true) => {}
        Ok(false) => {
            tracing::warn!(%session_id, "{what}: turn superseded by a suspend; write skipped")
        }
        Err(e) => tracing::warn!(%session_id, error = %e, "{what}: write failed"),
    }
}

/// A fenced state write the turn depends on. A write that matched no row means a suspend claim
/// took the lease and fence, so the turn must stop before it touches the sandbox again.
pub(super) fn require_fence(result: sqlx::Result<bool>) -> Result<(), CodingTurnError> {
    if result? {
        Ok(())
    } else {
        Err(CodingTurnError::Superseded)
    }
}

/// Keeps the turn's lease alive while the turn is being set up (`acquire` can outlast a lease),
/// the way `drive_turn` does once it runs, and raises a flag when the lease is lost so the next
/// gate stops the turn even if the database cannot be asked. Stops when dropped.
pub(super) struct StartHeartbeat(tokio::task::JoinHandle<()>);

impl StartHeartbeat {
    pub(super) fn spawn(state: &AppState, lease: &TurnLease) -> (Self, Arc<AtomicBool>) {
        let db = state.db.clone();
        let lease = lease.clone();
        let lease_secs = state.config.coding_agent_turn_lease_secs;
        let every = Duration::from_secs(state.config.coding_agent_lease_heartbeat_secs.max(1));
        let lost = Arc::new(AtomicBool::new(false));
        let flag = lost.clone();
        let task = tokio::spawn(async move {
            let mut beat = tokio::time::interval(every);
            beat.tick().await;
            loop {
                beat.tick().await;
                if lifecycle::heartbeat_retrying(&db, &lease, lease_secs, every).await
                    == lifecycle::Beat::Lost
                {
                    flag.store(true, Ordering::SeqCst);
                    return;
                }
            }
        });
        (Self(task), lost)
    }
}

impl Drop for StartHeartbeat {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Whether the idle reaper is mid-suspend on this session.
fn is_suspending(row: &SessionRow) -> bool {
    row.runtime_state == SessionRuntimeState::Stopping.as_str()
}

/// What every step of starting a turn needs, so the steps take one argument for it.
struct TurnCtx<'a, 'r> {
    state: &'a AppState,
    req: &'a HarnessTurnRequest<'r>,
    lease: &'a TurnLease,
    turn_id: &'a str,
    /// The turn's place in the live registry: its cancel token, and the registration the driver
    /// keeps until the turn is over.
    live: Arc<LiveRegistration>,
    /// Raised by [`StartHeartbeat`] when the lease is lost.
    lease_lost: Arc<AtomicBool>,
    /// The questions the turn asks a person: the delegate notes each one, and the driver closes
    /// the ones still open when the turn ends.
    questions: TurnQuestions,
    /// The turn's subagents as its permission path reads them: the driver keeps it current, and
    /// the delegate and the gate name the subagent behind a request.
    subagents: TurnSubagents,
    /// Where the turn tells its request that it waits for the sandbox.
    outlet: Option<&'a TurnOutlet>,
    /// When the turn ends, as its approval cards show it; marked over if a background phase takes
    /// its connection on.
    deadline: TurnDeadline,
}

impl TurnCtx<'_, '_> {
    fn session_id(&self) -> &str {
        &self.req.session.session_id
    }

    /// What setting this turn's sandbox up needs, `restarts` saying whether it may stop it.
    fn sandbox_start(&self, restarts: SandboxRestarts) -> SandboxStart<'_> {
        SandboxStart {
            state: self.state,
            target: self.req.target,
            session: &self.req.session,
            user_id: self.req.user_id,
            flow_id: self.req.flow_id,
            lease: self.lease,
            lease_lost: &self.lease_lost,
            outlet: self.outlet,
            restarts,
        }
    }

    /// Stop here if the lease was lost while an earlier step ran.
    fn gate(&self) -> Result<(), CodingTurnError> {
        if self.lease_lost.load(Ordering::SeqCst) {
            Err(CodingTurnError::Superseded)
        } else {
            Ok(())
        }
    }

    /// Who the turn's agent acts for, and where what it asks goes.
    fn asking(&self) -> Asking<'_> {
        Asking {
            state: self.state,
            target: self.req.target,
            user_id: self.req.user_id,
            session_id: self.session_id(),
            flow_id: self.req.flow_id,
            lease: self.lease,
            cancel: Some(self.live.cancel.clone()),
            questions: &self.questions,
            subagents: &self.subagents,
            deadline: &self.deadline,
        }
    }

    /// A last lease check, immediately before the prompt goes out: the lease is renewed, or the
    /// turn is [`Superseded`](CodingTurnError::Superseded). An unreachable database does not
    /// stop it; the driver's own heartbeat takes over from here.
    async fn renew_before_prompt(&self) -> Result<(), CodingTurnError> {
        let budget =
            Duration::from_secs(self.state.config.coding_agent_lease_heartbeat_secs.max(1));
        let secs = self.state.config.coding_agent_turn_lease_secs;
        match lifecycle::heartbeat_retrying(&self.state.db, self.lease, secs, budget).await {
            lifecycle::Beat::Lost => Err(CodingTurnError::Superseded),
            lifecycle::Beat::Renewed | lifecycle::Beat::Unreachable => Ok(()),
        }
    }
}

/// Who a harness connection's agent acts for and where what it asks goes: what the connection's
/// permission policy is built from, for a turn's connection and for a background phase taken up
/// again on a new one (`sessions::reattach`).
pub(super) struct Asking<'a> {
    pub(super) state: &'a AppState,
    pub(super) target: &'a HarnessTarget,
    pub(super) user_id: Uuid,
    pub(super) session_id: &'a str,
    /// The flow an approval handed to the MCP gateway is keyed by (its session).
    pub(super) flow_id: &'a str,
    /// The lease a pending approval's pointer is written under.
    pub(super) lease: &'a TurnLease,
    /// Fired by `tasks/cancel` on the turn, closing a pending approval.
    pub(super) cancel: Option<tokio_util::sync::CancellationToken>,
    /// Where the questions put to a person are noted.
    pub(super) questions: &'a TurnQuestions,
    /// Which subagent asked.
    pub(super) subagents: &'a TurnSubagents,
    /// Shown on each approval card as its expiry.
    pub(super) deadline: &'a TurnDeadline,
}

/// Everything between holding the lease and handing back the event stream. What an earlier turn
/// left at work is found once, before anything else: it holds off whatever would stop the sandbox
/// (`background::restarts`), and goes on under this turn. A background phase given up without an
/// end (its replica stopped or died) is this turn's to carry on now: recorded handed over.
async fn start_turn(ctx: &TurnCtx<'_, '_>) -> Result<StartedTurn, StartFailure> {
    let carried =
        background::find_carried_subagents(&ctx.state.db, &ctx.req.session, &ctx.subagents).await;
    background::recovery::close_interrupted(&ctx.state.db, ctx.lease, None).await;
    let start = ctx.sandbox_start(SandboxRestarts::with(carried.as_ref()));
    mark_starting(&start).await?;
    let provisioned = provision_sandbox(&start).await?;
    ctx.gate().map_err(StartFailure::running)?;
    begin_prompt(ctx, provisioned, carried).await
}

/// What setting a session's sandbox up needs, under the session's lease: a turn's, or that of the
/// start of a new session's sandbox (`sessions::start`).
pub(super) struct SandboxStart<'a> {
    pub(super) state: &'a AppState,
    pub(super) target: &'a HarnessTarget,
    pub(super) session: &'a SessionRow,
    pub(super) user_id: Uuid,
    /// The flow a newly minted sandbox token names (`identity::mint_sandbox_token`).
    pub(super) flow_id: &'a str,
    pub(super) lease: &'a TurnLease,
    /// Raised by [`StartHeartbeat`] when the lease is lost.
    pub(super) lease_lost: &'a AtomicBool,
    /// A turn's: where it tells its request that it waits for the sandbox. `None` for the start of
    /// a new session's sandbox, which has no request waiting.
    pub(super) outlet: Option<&'a TurnOutlet>,
    /// Whether what would stop the sandbox or restart its harness may run (`background::restarts`).
    pub(super) restarts: SandboxRestarts,
}

impl SandboxStart<'_> {
    /// Stop here if the lease was lost while an earlier step ran.
    pub(super) fn gate(&self) -> Result<(), CodingTurnError> {
        if self.lease_lost.load(Ordering::SeqCst) {
            Err(CodingTurnError::Superseded)
        } else {
            Ok(())
        }
    }

    /// Tell the turn's request, if any, that the turn now waits for the sandbox.
    async fn waking(&self) {
        if let Some(outlet) = self.outlet {
            outlet.waking().await;
        }
    }
}

/// Mark the session `starting` and record which sandbox is about to be created, under the lease.
pub(super) async fn mark_starting(start: &SandboxStart<'_>) -> Result<(), StartFailure> {
    // The first fenced write is the gate: a suspend claim that took the lease since it was
    // acquired makes it miss, and the start stops here, before it touches the sandbox.
    let started = SessionStore::new(start.state.db.clone())
        .set_runtime_state_fenced(start.lease, SessionRuntimeState::Starting)
        .await;
    require_fence(started).map_err(|e| StartFailure::before_acquire(start.session, e))?;
    // Record which sandbox is about to be created, under the lease, before anything can create it:
    // `sandbox_ref` is only written after the provider answers, and the orphan pass must be able to
    // tell a first acquire's sandbox from an orphan.
    let keyed = set_sandbox_key(&start.state.db, start.lease, &session_key(start.session)).await;
    require_fence(keyed).map_err(|e| StartFailure::before_acquire(start.session, e))
}

/// What a turn knows about its session's mode.
pub(super) struct TurnMode {
    /// What the session's mode comes to this turn.
    resolved: session_modes::ResolvedMode,
    /// What it is decided from, which a background phase decides it from again when it changes.
    context: session_modes::ModeContext,
    /// The level the gate, the client methods and the MCP tools hold the agent to, shared so a
    /// background phase can change it.
    level: ModeLevel,
    /// The adapter mode that stands for each level (the harness's own modes, `harness_modes`).
    map: ModeMap,
    /// Where the gate judges paths; filled once the shim reports the workspace.
    roots: WorkspaceRoots,
    /// What a person approves this turn, shared by the permission gate and the client methods.
    approvals: Approvals,
}

impl TurnMode {
    /// Hold the agent's paths to the session's workspace at `cwd` and its scratch area, but the
    /// directories kept from it: what the gate judges once the shim has said where the workspace
    /// is, before the agent's first request.
    pub(super) fn hold_to(&self, cwd: &std::path::Path, session: &SessionRow) {
        self.roots
            .set_excluding(session_roots(cwd, session), kept_from_agent(cwd));
    }

    /// The mode the session runs in now, which the MCP gateway holds the agent's MCP calls to too
    /// (`SessionStore::set_turn_mode_fenced`).
    pub(super) fn effective(&self) -> nasiko_types::session_mode::SessionMode {
        self.resolved.effective
    }

    /// How a background phase follows the session's mode from this one: decided from `pick`, on a
    /// sandbox that `asks` (or not) before it acts.
    pub(super) fn into_live(self, pick: Option<String>, asks: bool) -> LiveMode {
        LiveMode::new(self.context, self.map, self.level, pick, asks)
    }
}

/// The mode the session's sandbox is set up for, from the row read after taking the lease: so a
/// mode set while a turn runs reaches the next turn and never one already running, for the MCP
/// gateway too (`record_turn_mode`). The start of a
/// new session's sandbox (`sessions::start`) reads it the same way, so a mode picked when the
/// session was opened is in place before its first message. A background phase taken up again
/// (`sessions::reattach`) starts from it too.
pub(super) fn turn_mode(
    target: &HarnessTarget,
    session: &SessionRow,
    harness: &Harness,
) -> TurnMode {
    let context = session_modes::ModeContext::new(target, harness);
    let resolved = session_modes::resolve(session.desired_mode.as_deref(), &context);
    TurnMode {
        level: ModeLevel::new(resolved.effective),
        resolved,
        map: context.map(),
        context,
        roots: WorkspaceRoots::default(),
        approvals: Approvals::default(),
    }
}

/// Record the mode this turn runs in, so the MCP gateway holds the turn's MCP calls to the same
/// mode as its own tools (`sessions::routes::enforced_mode`).
async fn record_turn_mode(
    start: &SandboxStart<'_>,
    resolved: &session_modes::ResolvedMode,
) -> Result<(), CodingTurnError> {
    let written = SessionStore::new(start.state.db.clone())
        .set_turn_mode_fenced(start.lease, resolved.effective)
        .await;
    require_fence(written)
}

/// The most sessions one start suspends to make room for its own. More than one is needed when
/// the limit dropped while several idle sessions ran.
const MAKE_ROOM_ROUNDS: usize = 8;

/// Acquire the session's sandbox. While what hosts it is full (the user's harness agent runs as
/// many sessions as it may), the user's least recently used idle session there is suspended and
/// the acquire tried again; when it stays full or there is none to suspend, the turn is refused
/// `SessionLimit`. A start that lost its lease suspends nothing more.
async fn acquire_making_room(
    start: &SandboxStart<'_>,
    spec: &SandboxSpec,
) -> Result<SandboxHandle, CodingTurnError> {
    let (state, session) = (start.state, start.session);
    let mut acquired = state.sandbox.acquire(spec).await;
    for _ in 0..MAKE_ROOM_ROUNDS {
        let Err(RuntimeError::SandboxHostFull(why)) = &acquired else {
            break;
        };
        tracing::info!(session_id = %session.session_id, %why, "harness agent full; making room");
        start.gate()?;
        if !super::room::make_room(start).await? {
            break;
        }
        acquired = state.sandbox.acquire(spec).await;
    }
    match acquired {
        Err(RuntimeError::SandboxHostFull(_)) => Err(CodingTurnError::SessionLimit),
        acquired => acquired.map_err(CodingTurnError::from),
    }
}

/// A session's sandbox, ready for its turn.
pub(super) struct Provisioned {
    handle: SandboxHandle,
    /// The env it runs with, the platform's additions included.
    env: HashMap<String, String>,
    /// The session's sandbox token, which the env carries too.
    token: String,
    /// The mode the sandbox was set up for, which the turn runs in.
    mode: TurnMode,
    /// Whether the harness may be restarted to take a changed configuration: not while background
    /// agents work in it.
    restarts: SandboxRestarts,
}

/// What a turn's mode warns of while a loosened posture waits for background agents.
const POSTURE_DEFERRED: &str = "the harness's own ask-before-acting settings change at the next turn that starts with no background agents at work";

/// Get the session a sandbox with its full env: harness, token, spec, acquire, record the ref.
/// Nothing here revokes a credential when `acquire` fails.
pub(super) async fn provision_sandbox(
    start: &SandboxStart<'_>,
) -> Result<Provisioned, StartFailure> {
    let (state, target, session) = (start.state, start.target, start.session);
    let early = |e: CodingTurnError| StartFailure::before_acquire(session, e);
    let harness = load_harness(state, target).await.map_err(early)?;
    let mut mode = turn_mode(target, session, &harness);
    // Nothing below stops the sandbox or restarts its harness while background agents work in it.
    let restarts = start.restarts;
    // Nasiko can only gate what the agent asks about, so a session held to a mode below `auto`
    // (or to HITL) needs its agent forced into the ask-everything posture.
    let asks = session_modes::needs_ask_posture(target.hitl_enabled, &mode.resolved);
    let hitl = hitl_kind(&target.harness_id, asks).map_err(early)?;
    let codex = codex_posture(target, asks);
    let wanted = session_modes::posture_key(asks, codex);
    let token = ensure_sandbox_token(&TokenNeeds {
        state,
        lease: start.lease,
        session,
        agent_id: target.agent_id,
        user_id: start.user_id,
        flow_id: start.flow_id,
        restarts,
    })
    .await
    .map_err(early)?;
    start.gate().map_err(early)?;
    // Before the agent can connect, so its first MCP call is held to this turn's mode.
    record_turn_mode(start, &mode.resolved)
        .await
        .map_err(early)?;
    let sandbox_exists = session.sandbox_ref.is_some();
    let recorded =
        session_modes::recorded_posture(session.sandbox_posture.as_deref(), session.ask_posture);
    let stale = session_modes::posture_is_stale(wanted.as_deref(), recorded, sandbox_exists);
    let held_off = stale && restarts == SandboxRestarts::Deferred;
    // Forcing the agent to ask is never put off: the turn is refused until the background agents
    // are done, or stopped. A posture that loosens what it asks about waits for the next turn.
    if held_off && asks {
        return Err(early(CodingTurnError::BackgroundRunning));
    }
    let posture_waits = held_off;
    if posture_waits {
        tracing::info!(session_id = %session.session_id, "the session's mode loosens the agent's posture; it waits while background agents work in the sandbox");
        mode.resolved.warnings.push(POSTURE_DEFERRED.to_owned());
    }
    let stale = stale && !posture_waits;
    // From here the turn can wait a while: for a sandbox to be started or resumed, or a harness to
    // restart on a new posture.
    if stale || prior_state(session) != SessionRuntimeState::Running {
        start.waking().await;
    }
    if stale {
        apply_posture(start).await.map_err(early)?;
    }
    let workspace = workspace_env(state, session, start.user_id).await;
    let gateway = nasiko_llm_router::GatewayConfig::from_env();
    let profile = turn_profile(state, target, &session.session_id, &gateway, hitl.is_some()).await;
    let env = sandbox_env(
        state,
        &session_key(session),
        &token,
        &gateway.llm_gateway_base_url,
        profile,
        workspace,
    )
    .map_err(early)?;
    let spec = spec_for_session(&harness, session, env, target.owner_id, &state.config);
    let handle = acquire_making_room(start, &spec).await.map_err(early)?;
    let recorded = SessionStore::new(state.db.clone())
        .set_sandbox_ref_fenced(start.lease, &handle.sandbox_ref())
        .await;
    require_fence(recorded).map_err(StartFailure::running)?;
    // A posture that waits is not carried by the sandbox, whatever its provider resumes it with.
    if !posture_waits {
        record_posture(
            start,
            &handle,
            Posture {
                asks,
                key: wanted,
                applied: stale,
            },
        )
        .await
        .map_err(StartFailure::running)?;
    }
    // The decorator adds the platform's OTEL env inside `acquire`; a shim configured over HTTP
    // gets the same additions here.
    let mut env = spec.env;
    env.extend(crate::sandbox_wiring::session_env_additions(
        &state.config,
        &spec.key,
    ));
    Ok(Provisioned {
        handle,
        env,
        token,
        mode,
        restarts,
    })
}

/// How an existing sandbox comes to run the env of a changed ask posture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PostureChange {
    /// The sandbox takes the new env as it is: a stopped one whose provider applies the env it is
    /// resumed with, or a running shim configured over the handshake, which restarts only the
    /// harness when the env it is sent differs (`handshake::prepare`).
    InPlace,
    /// The sandbox keeps the env it runs with, so it is stopped and the next acquire brings it up
    /// on the new one (`stop_for_new_env`).
    Recreate,
}

/// Whether a sandbox in `state` is up, so that what it runs with is decided by its shim rather
/// than by the next resume.
fn is_up(state: nasiko_runtime::SandboxState) -> bool {
    !matches!(
        state,
        nasiko_runtime::SandboxState::Suspended | nasiko_runtime::SandboxState::Absent
    )
}

/// What the sandbox's state calls for. `handshake` is whether a sandbox that is up runs a shim
/// configured over the handshake; it is `false` when that cannot be told, so whatever cannot be
/// told is recreated.
fn posture_change(
    state: nasiko_runtime::SandboxState,
    resume_takes_new_env: bool,
    handshake: bool,
) -> PostureChange {
    let takes_new_env = if is_up(state) {
        handshake
    } else {
        resume_takes_new_env
    };
    if takes_new_env {
        PostureChange::InPlace
    } else {
        PostureChange::Recreate
    }
}

/// The session's sandbox was set up before the agent was forced to ask. Where it can take the new
/// env as it is, it is left alone: a stopped one is resumed on it, and a running handshake shim
/// restarts only the harness when the connect sends it (`handshake::prepare`). Elsewhere (a
/// running Docker container or pod, whose env was fixed when it was created, or a sandbox whose
/// state cannot be read) it is stopped and the next acquire brings it up with the posture. Its
/// files stay either way (`stop_for_new_env`). Stopping destroys on this start's say-so, so the
/// lease is confirmed first.
async fn apply_posture(start: &SandboxStart<'_>) -> Result<(), CodingTurnError> {
    let (state, session) = (start.state, start.session);
    let change = match session_sandbox_state(state, session).await {
        Ok((handle, found)) => {
            let resumes_with_new_env = state.sandbox.resume_takes_new_env(&handle).await?;
            let handshake = is_up(found) && shim_takes_new_config(state, session, &handle).await;
            posture_change(found, resumes_with_new_env, handshake)
        }
        Err(e) => {
            tracing::info!(session_id = %session.session_id, error = %e, "sandbox state unreadable");
            PostureChange::Recreate
        }
    };
    if change == PostureChange::InPlace {
        tracing::info!(
            session_id = %session.session_id,
            "the session's mode needs the agent to ask before acting; applying it without stopping the sandbox"
        );
        return Ok(());
    }
    tracing::info!(
        session_id = %session.session_id,
        "recreating the sandbox: the session's mode needs the agent to ask before acting"
    );
    confirm_lease(state, start.lease).await?;
    stop_for_new_env(state.sandbox.as_ref(), session).await
}

/// The sandbox the session's row records, and its state.
async fn session_sandbox_state(
    state: &AppState,
    session: &SessionRow,
) -> Result<(SandboxHandle, nasiko_runtime::SandboxState), CodingTurnError> {
    let sandbox_ref = session
        .sandbox_ref
        .as_deref()
        .ok_or_else(|| CodingTurnError::Setup("the session records no sandbox".into()))?;
    let handle = SandboxHandle::parse(sandbox_ref, session_key(session))?;
    let found = state.sandbox.status(&handle).await?;
    Ok((handle, found))
}

/// Whether the session's running shim takes its configuration over the handshake, so a changed
/// env reaches the harness by a restart of the harness alone. `false` whenever that cannot be
/// told (the shim does not answer, or predates `/control/status`): stopping is always correct.
async fn shim_takes_new_config(
    state: &AppState,
    session: &SessionRow,
    handle: &SandboxHandle,
) -> bool {
    match shim_mode(state, session, handle).await {
        Ok(mode) => mode == "handshake",
        Err(e) => {
            tracing::info!(session_id = %session.session_id, error = %e, "could not read the shim's mode");
            false
        }
    }
}

/// The mode the session's shim reports (`env` or `handshake`).
async fn shim_mode(
    state: &AppState,
    session: &SessionRow,
    handle: &SandboxHandle,
) -> Result<String, CodingTurnError> {
    let bearer = shim_token(&state.config.agent_jwt_secret, &session_key(session))
        .map_err(|e| CodingTurnError::Setup(format!("shim bearer: {e}")))?;
    let SandboxTransport::WebSocket { url, headers, tls } = state.sandbox.attach(handle).await?
    else {
        return Err(CodingTurnError::Setup(
            "the sandbox offers no WebSocket transport".into(),
        ));
    };
    let routing = sanitize_routing(headers, &session.session_id);
    let http = control_http(&state.http_client, tls.as_ref())?;
    let control = ControlClient {
        http: &http,
        base_ws_url: &url,
        routing: &routing,
        bearer: &bearer,
    };
    Ok(control.status().await?.mode)
}

/// What setting the sandbox up did about its ask posture.
struct Posture {
    /// Whether the session needs the agent forced to ask before it acts.
    asks: bool,
    /// The posture the sandbox must run with (`session_modes::posture_key`).
    key: Option<String>,
    /// Whether this start made sure the sandbox it acquires runs on that env.
    applied: bool,
}

/// Remember whether the sandbox just acquired carries the ask posture, when this acquire decided
/// that: a sandbox recreated, reconfigured or created now, or one on a provider that applies the
/// new env on resume. A resumed Docker container keeps the env it was created with, so what it
/// carries is unchanged and the flag is left alone.
async fn record_posture(
    start: &SandboxStart<'_>,
    handle: &SandboxHandle,
    posture: Posture,
) -> Result<(), CodingTurnError> {
    let session = start.session;
    let created_now = session.sandbox_ref.as_deref() != Some(handle.sandbox_ref().as_str());
    let carried =
        posture.applied || created_now || start.state.sandbox.resume_takes_new_env(handle).await?;
    let unchanged = session.ask_posture == posture.asks
        && session.sandbox_posture.as_deref() == posture.key.as_deref();
    if !carried || unchanged {
        return Ok(());
    }
    let written = SessionStore::new(start.state.db.clone())
        .set_posture_fenced(start.lease, posture.asks, posture.key.as_deref())
        .await;
    require_fence(written)
}

/// Attach to the sandbox, open the agent session, send the prompt and hand the turn to its driver.
///
/// The MCP gateway is attached with the session's sandbox token, not a token of this turn's: the
/// shim keeps the harness, and the MCP client it opened, from one turn to the next, so a
/// credential revoked when its turn ended would leave every later turn without tools. The
/// sandbox token lives as long as the session's sandbox, which carries it already; replacing it
/// stops the sandbox (`token::ensure_sandbox_token`), so the harness that next opens or loads
/// the session connects with the new one. The gateway attributes each call to the turn it falls
/// in, whichever token carried it.
async fn begin_prompt(
    ctx: &TurnCtx<'_, '_>,
    provisioned: Provisioned,
    carried: Option<background::CarriedSubagents>,
) -> Result<StartedTurn, StartFailure> {
    let Provisioned {
        handle,
        env,
        token: sandbox_token,
        mut mode,
        restarts,
    } = provisioned;
    let (state, req, lease) = (ctx.state, ctx.req, ctx.lease);
    // The delegate runs off the ACP loop and announces approvals on the same channel the turn's
    // updates flow through. What is sent after the turn's end is its background phase's: the
    // channel is split once the workspace the phase's stream reads is known.
    let (out_tx, out_rx) = mpsc::unbounded_channel::<CodingTurnEvent>();
    // The delegate is built before the shim is reached, so the guard it holds learns the
    // workspace once the connection is made.
    let approvals = ApprovalGuard::new();
    let policy = turn_policy(&ctx.asking(), &mode, out_tx.clone(), approvals.clone());
    let client = client_side(&req.target.harness_id, &mode, &out_tx);
    let offers_terminals = client.offer.terminal;
    let terminals = client.terminals.clone();
    let sandbox = ReadySandbox {
        handle: &handle,
        env,
        restarts,
    };
    let (
        Attached {
            conn,
            url,
            routing,
            http,
            workspace,
            process,
            restart_deferred,
        },
        bearer,
    ) = connect_shim(ctx, sandbox, policy, client)
        .await
        .map_err(StartFailure::running)?;
    // Before anything reads the connection, so the subagents' traffic the shim kept is not
    // dropped: the subagents an earlier turn left at work, when this connection reaches the harness
    // process they live in, and the terminals they hold.
    let reached = process.as_ref().map(|reached| &reached.process);
    let mut carried = background::confirm_carried(&state.db, lease, carried, reached).await;
    let seed = crate::coding::events::StreamSeed {
        tasks: carried
            .as_ref()
            .map(background::CarriedSubagents::alive_tasks)
            .unwrap_or_default(),
        ..Default::default()
    };
    if let Some(carried) = &carried {
        background::adopt_carried_subagents(&conn, &req.session, carried);
        background::adopt_kept_terminals(&state.db, ctx.session_id(), carried, &terminals).await;
    }
    if restart_deferred && !mode.resolved.warnings.iter().any(|w| w == POSTURE_DEFERRED) {
        mode.resolved.warnings.push(CONFIG_DEFERRED.to_owned());
    }
    // The workspace reads, and the release of the terminals a turn leaves open, go through the
    // same shim, on the same client and routing.
    let shim = Arc::new(ShimFiles::new(
        http.clone(),
        url.clone(),
        routing.clone(),
        bearer.clone(),
    ));
    let files: Arc<dyn crate::coding::files::SessionFiles> = shim.clone();
    approvals.bind(files.clone());
    let events = background::split_at_terminal(
        out_rx,
        BackgroundOutlet::live(phase_stream(
            state,
            req.target,
            ctx.session_id(),
            &files,
            &mode,
            &approvals,
        )),
    );
    let open_terminals = offers_terminals.then(|| crate::coding::turn::OpenTerminals {
        terminals,
        commands: shim,
    });
    let shim_restart = ShimRestart {
        client: http,
        ws_url: url,
        bearer,
        headers: routing,
    };
    ctx.gate().map_err(StartFailure::running)?;
    let running = SessionStore::new(state.db.clone())
        .set_runtime_state_fenced(lease, SessionRuntimeState::Running)
        .await;
    require_fence(running).map_err(StartFailure::running)?;

    let cwd = session_cwd(workspace.as_deref());
    // The gate was built before the shim reported where the workspace is; it learns it here, before
    // the agent can send its first request.
    mode.hold_to(&cwd, &req.session);
    let params = session_params(
        state,
        &Some(sandbox_token),
        cwd,
        conn.capabilities().mcp_http,
    )
    .map_err(StartFailure::running)?;
    let acp_session = take_session_up(
        ctx,
        SessionUp {
            conn: &conn,
            params,
            reached: process.as_ref(),
            mode: &mode,
            out_tx: &out_tx,
            carried: carried.as_mut(),
        },
    )
    .await?;

    let telemetry = new_turn_telemetry(TelemetryKeys {
        user_id: Some(req.user_id),
        agent_id: Some(req.target.agent_id),
        session_id: ctx.session_id(),
        turn_id: ctx.turn_id,
        agent_name: &req.target.name,
        acp_session_id: &acp_session.0,
        prompt: req.prompt,
    });
    let cancel_session = acp_session.clone();
    // A person's reason for rejecting a tool call cannot go back with the rejection (ACP's answer
    // to a permission request carries no text), so the next message is where the agent hears it,
    // unless that message is a `/` command, which must reach the agent as typed.
    // Telemetry above keeps the message as the person sent it.
    let questions = SessionQuestions {
        session_id: ctx.session_id(),
        owner: req.user_id,
    };
    let rejections = if may_carry_feedback(req.prompt) {
        questions
            .unsent_rejections(&state.db, req.target.agent_id)
            .await
    } else {
        Vec::new()
    };
    let turn = conn
        .prompt(acp_session, prompt_with_feedback(&rejections, req.prompt))
        .map_err(StartFailure::running)?;
    let roots = mode.roots.clone();
    let entry = background_entry(
        ctx,
        mode,
        carried,
        process.map(|reached| reached.process),
        approvals.clone(),
    );
    let driver = DriveTurn {
        conn,
        turn,
        out_tx,
        db: state.db.clone(),
        lease: lease.clone(),
        lease_secs: state.config.coding_agent_turn_lease_secs,
        heartbeat_secs: state.config.coding_agent_lease_heartbeat_secs.max(1),
        telemetry,
        session_token_id: None,
        cancel_session,
        turn_timeout: harness_turn_timeout(state),
        turn_id: ctx.turn_id.to_owned(),
        cancel: Some(ctx.live.cancel.clone()),
        keep_alive: Some(ctx.live.clone()),
        shim_restart: Some(shim_restart),
        questions: ctx.questions.clone(),
        terminals: open_terminals,
        rejections,
        subagents: ctx.subagents.clone(),
        background: Some(entry),
        requests: Some(background::TurnRequests::register(
            ctx.session_id(),
            Some(&state.redis),
        )),
    };
    tokio::spawn(driver.run());
    Ok(StartedTurn {
        events,
        seed,
        files,
        roots,
        approvals,
    })
}

/// How a background phase of `session_id`'s harness `target` is published as its own A2A task (the
/// one that may follow a turn, or one taken up again): on the session, reading its workspace
/// through `files`, its calls' risk judged against the roots `mode` holds them to, and its approval
/// cards as `approvals` holds them, its frames reaching other replicas through Redis.
pub(super) fn phase_stream(
    state: &AppState,
    target: &HarnessTarget,
    session_id: &str,
    files: &Arc<dyn crate::coding::files::SessionFiles>,
    mode: &TurnMode,
    approvals: &Arc<ApprovalGuard>,
) -> background::PhaseStream {
    background::PhaseStream {
        context_id: session_id.to_owned(),
        agent: target.harness_id.clone(),
        files: Some(files.clone()),
        roots: mode.roots.clone(),
        approvals: Some(approvals.clone()),
        mcp: Some(Arc::new(super::mcp_catalog::GatewayCatalog {
            db: state.db.clone(),
            agent_id: target.agent_id,
        })),
        redis: Some(state.redis.client().clone()),
    }
}

/// What a turn's mode warns of while a changed configuration waits for background agents.
const CONFIG_DEFERRED: &str = "the harness's changed settings (its model or profile) apply at the next turn that starts with no background agents at work";

/// What taking the agent session up on a new connection needs.
struct SessionUp<'a> {
    conn: &'a AcpConnection,
    params: nasiko_acp_client::NewSessionParams,
    /// The harness process the connection reaches.
    reached: Option<&'a process::Reached>,
    mode: &'a TurnMode,
    out_tx: &'a mpsc::UnboundedSender<CodingTurnEvent>,
    /// The subagents an earlier turn left at work, whose news the backlog may hold.
    carried: Option<&'a mut background::CarriedSubagents>,
}

/// On the connection just made, up to the prompt: open (or go on with) the agent session, put it
/// in the session's mode, record which harness process holds it, check the lease once more, and
/// read what waited for the connection so none of it lands in this turn's reply. The agent session.
async fn take_session_up(
    ctx: &TurnCtx<'_, '_>,
    up: SessionUp<'_>,
) -> Result<SessionId, StartFailure> {
    let (state, req, lease) = (ctx.state, ctx.req, ctx.lease);
    let held = process::Held {
        recorded: req.session.runtime_handle.as_deref(),
        acp_session_id: req.session.acp_session_id.as_deref(),
        reached: up.reached,
    };
    let acp_session = process::open_root_session(&state.db, up.conn, lease, up.params, &held)
        .await
        .map_err(StartFailure::running)?;
    // Before the prompt goes out: a permission request on any other session is a subagent's.
    ctx.subagents.set_root(&acp_session);
    prepare_session_mode(ctx, up.conn, &acp_session, up.mode, up.out_tx)
        .await
        .map_err(StartFailure::running)?;
    // So the next turn that reaches this harness process goes on with the session as it stands.
    process::record(&state.db, lease, up.conn, &acp_session, up.reached).await;
    // The session may have been loaded, which writes nothing fenced: check the lease directly.
    ctx.gate().map_err(StartFailure::running)?;
    ctx.renew_before_prompt()
        .await
        .map_err(StartFailure::running)?;
    background::drain_backlog(Backlog {
        db: &state.db,
        conn: up.conn,
        root: &acp_session,
        lease,
        rule: RootRule::for_harness(&req.target.harness_id),
        carried: up.carried,
        directory: &ctx.subagents,
        out_tx: Some(up.out_tx),
    })
    .await;
    Ok(acp_session)
}

/// What carries this turn's connection on into a background phase: the subagents earlier turns
/// left at work, the session's mode to follow, the turn's deadline to mark over, its cancel, the
/// harness process it runs in, and what its approval cards were shown with.
fn background_entry(
    ctx: &TurnCtx<'_, '_>,
    mode: TurnMode,
    carried: Option<background::CarriedSubagents>,
    process: Option<HarnessProcess>,
    approvals: Arc<ApprovalGuard>,
) -> BackgroundEntry {
    let mut entry =
        BackgroundEntry::for_harness(&ctx.state.config.harness_runs, &ctx.req.target.harness_id);
    entry.carried = carried;
    entry.mode = Some(live_mode(ctx.req, mode));
    entry.deadline = Some(ctx.deadline.clone());
    entry.turn_cancel = Some(ctx.live.cancel.clone());
    entry.redis = Some(ctx.state.redis.client().clone());
    entry.process = process;
    entry.approvals = Some(approvals);
    entry.shutdown = Some(ctx.state.shutdown.clone());
    entry
}

/// How a background phase after this turn follows the session's mode: from the one the turn runs
/// in, on a sandbox started with the posture the turn needed.
fn live_mode(req: &HarnessTurnRequest<'_>, mode: TurnMode) -> LiveMode {
    let asks = session_modes::needs_ask_posture(req.target.hitl_enabled, &mode.resolved);
    mode.into_live(req.session.desired_mode.clone(), asks)
}

/// A harness turn's deadline (`HARNESS_TURN_TIMEOUT_SECS`). It carries the session's sandbox token,
/// not a per-turn one, so `AGENT_CALL_TIMEOUT_SECS` does not bound it.
pub(super) fn harness_turn_timeout(state: &AppState) -> Duration {
    Duration::from_secs(state.config.harness_runs.turn_timeout_secs)
}

/// The permission policy of a harness connection's agent session, for whom `asking` names.
pub(super) fn turn_policy(
    asking: &Asking<'_>,
    mode: &TurnMode,
    out_tx: mpsc::UnboundedSender<CodingTurnEvent>,
    approvals: Arc<ApprovalGuard>,
) -> nasiko_acp_client::PermissionPolicy {
    let state = asking.state;
    hitl_permission_policy(
        state,
        HitlPolicyInput {
            hitl_enabled: asking.target.hitl_enabled,
            agent_id: Some(asking.target.agent_id),
            user_id: Some(asking.user_id),
            session_id: asking.session_id,
            pending_sink: Some(Arc::new(SessionPendingSink {
                db: state.db.clone(),
                lease: asking.lease.clone(),
            })),
            cancel: asking.cancel.clone(),
            questions: asking.questions.clone(),
            mode: Some(mode_gate(mode)),
            mcp: Some(mcp_tools(asking, mode)),
            approvals: Some(approvals),
            subagents: asking.subagents.clone(),
            deadline: asking.deadline.clone(),
        },
        out_tx,
    )
}

/// The gateway's tools as the connection's gate sees them.
fn mcp_tools(
    asking: &Asking<'_>,
    mode: &TurnMode,
) -> Arc<dyn crate::coding::modes::mcp_call::McpTools> {
    let state = asking.state;
    Arc::new(super::mcp_tools::GatewayMcpTools {
        db: state.db.clone(),
        agent_id: asking.target.agent_id,
        user_id: asking.user_id,
        mode: mode.level.clone(),
        flow_id: asking.flow_id.to_owned(),
        ttl_days: state.config.hitl_request_ttl_days,
        questions: asking.questions.clone(),
    })
}

/// What the agent of the harness `harness_id` is offered of ACP's file and terminal methods, and
/// who answers them.
pub(super) fn client_side(
    harness_id: &str,
    mode: &TurnMode,
    events: &mpsc::UnboundedSender<CodingTurnEvent>,
) -> ClientSide {
    ClientSide {
        offer: crate::coding::client_methods::offer_for(harness_id),
        async_tasks: crate::coding::client_methods::reports_async_tasks(harness_id),
        gate: Some(mode_gate(mode)),
        events: events.clone(),
        terminals: crate::coding::client_methods::TurnTerminals::default(),
    }
}

/// The gate to hold the agent to: the session's mode, picked or its default.
fn mode_gate(mode: &TurnMode) -> GateSpec {
    GateSpec {
        mode: mode.level.clone(),
        roots: mode.roots.clone(),
        approvals: mode.approvals.clone(),
    }
}

/// The directories the agent may change without asking: the session's workspace, and its scratch
/// area (package caches and build output the harness writes through its own tools).
fn session_roots(cwd: &std::path::Path, session: &SessionRow) -> Vec<PathBuf> {
    vec![
        cwd.to_path_buf(),
        PathBuf::from(session_scratch_dir(&session_key(session))),
    ]
}

/// The directories inside the workspace that the gate still counts as outside it, so a write there
/// is never allowed unasked:
/// - the harness's `HOME` where it is in the workspace (`<cwd>/home`; in a harness agent it is
///   beside the sessions' folders, so outside already): its settings, credentials and rules decide
///   what the harness asks about (Claude Code's permission rules, Codex's exec-policy rules,
///   OpenCode's config);
/// - the repository's `.git` (the shim clones the session's repository into the workspace itself):
///   its config and hooks name programs git runs, and Codex runs `git status` unasked
///   (`agents/harnesses/codex/read-only.rules`).
fn kept_from_agent(cwd: &std::path::Path) -> Vec<PathBuf> {
    vec![cwd.join(HARNESS_HOME_DIR), cwd.join(GIT_DIR)]
}

/// A git repository's own directory, in its working tree.
const GIT_DIR: &str = ".git";

/// Record what the agent says about its modes and put the agent in the native mode that stands for
/// the session's. A session that cannot be held to its mode does not run: the turn stops here,
/// before the prompt.
async fn prepare_session_mode(
    ctx: &TurnCtx<'_, '_>,
    conn: &AcpConnection,
    session: &SessionId,
    mode: &TurnMode,
    events: &mpsc::UnboundedSender<CodingTurnEvent>,
) -> Result<(), CodingTurnError> {
    let wanted = Wanted {
        effective: mode.resolved.effective,
        map: &mode.map,
    };
    // Never refused: an agent that could not be put in its mapped mode runs under the gate for the
    // session's mode, and the `applied` event carries the warning (TECH-2026-019 §11).
    let applied = apply_session_mode(conn, session, &wanted).await;
    log_mode_drift(ctx, applied.modes.as_ref());
    remember_modes(
        ctx,
        applied.modes.as_ref(),
        applied.agent_mode_id.as_deref(),
    )
    .await?;
    // Best effort: a closed receiver means no one is watching the stream.
    let _ = events.send(CodingTurnEvent::Mode(applied_event(
        &mode.resolved,
        &applied,
    )));
    Ok(())
}

/// Say when what the agent advertises parts from its harness's table of modes: an adapter upgrade
/// the table has not followed. The turn runs on regardless: the gate holds it to its mode's level
/// whatever mode the agent reports being in.
fn log_mode_drift(ctx: &TurnCtx<'_, '_>, modes: Option<&nasiko_acp_client::SessionModes>) {
    let harness_id = &ctx.req.target.harness_id;
    let (Some(modes), Some(table)) = (modes, HarnessModes::for_harness(harness_id)) else {
        return;
    };
    let drift = table.drift(&modes.advertised_ids());
    if !drift.unknown.is_empty() {
        tracing::warn!(
            session_id = %ctx.session_id(),
            harness = %harness_id,
            unknown = ?drift.unknown,
            "the agent advertises modes the harness's table does not know"
        );
    }
    // Expected at times (OpenCode's `auto-edit` exists only under the ask posture), so not a warning.
    if !drift.not_advertised.is_empty() {
        tracing::debug!(
            session_id = %ctx.session_id(),
            harness = %harness_id,
            not_advertised = ?drift.not_advertised,
            "the agent does not advertise modes the harness's table switches to"
        );
    }
}

/// Write the modes the agent advertised, and the one it is in, to the session row so the modes API
/// can show them between turns. An agent that advertised none leaves the row as it was.
async fn remember_modes(
    ctx: &TurnCtx<'_, '_>,
    modes: Option<&nasiko_acp_client::SessionModes>,
    current: Option<&str>,
) -> Result<(), CodingTurnError> {
    let Some(modes) = modes else {
        return Ok(());
    };
    let written = SessionStore::new(ctx.state.db.clone())
        .record_agent_modes_fenced(
            ctx.lease,
            current.or(modes.current.as_deref()),
            &session_modes::stored_modes_json(modes),
        )
        .await;
    require_fence(written)
}

/// The `mode` event announcing what a turn started in.
pub(super) fn applied_event(
    resolved: &session_modes::ResolvedMode,
    applied: &Applied,
) -> ModeEvent {
    let warnings: Vec<&str> = resolved
        .warnings
        .iter()
        .map(String::as_str)
        .chain(applied.warning.as_deref())
        .collect();
    ModeEvent::Applied {
        canonical: resolved.effective,
        mode_id: resolved.harness_mode.map(|mode| mode.id.to_owned()),
        mode_name: resolved.harness_mode.map(|mode| mode.name.to_owned()),
        agent_mode_id: applied.agent_mode_id.clone(),
        by: if resolved.requested.is_some() {
            ModeActor::User
        } else {
            ModeActor::Nasiko
        },
        warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
    }
}

/// The sandbox a turn connects to: its handle, the env its shim is configured with, and whether
/// its harness may be restarted to take it.
struct ReadySandbox<'a> {
    handle: &'a SandboxHandle,
    env: HashMap<String, String>,
    restarts: SandboxRestarts,
}

/// Mint the shim bearer, build the configuration once, and connect to the shim.
async fn connect_shim(
    ctx: &TurnCtx<'_, '_>,
    sandbox: ReadySandbox<'_>,
    policy: nasiko_acp_client::PermissionPolicy,
    client: ClientSide,
) -> Result<(Attached, String), CodingTurnError> {
    let (state, req) = (ctx.state, ctx.req);
    let (bearer, configure) = shim_configuration(state, &req.session, sandbox.env)?;
    let target = ShimTarget {
        state,
        handle: sandbox.handle,
        session_id: ctx.session_id(),
        bearer: &bearer,
        configure: &configure,
        lease_lost: &ctx.lease_lost,
        restarts: sandbox.restarts,
        first_start_wait: first_start_wait(&configure),
        outlet: ctx.outlet,
    };
    let attached = with_shim_retries(target.session_id, || {
        attach_once(&target, &client, policy.clone()).boxed()
    })
    .await?;
    Ok((attached, bearer))
}

/// The session's shim bearer, and the configuration a handshake shim is sent: `env` in the shape
/// of a configure body.
fn shim_configuration(
    state: &AppState,
    session: &SessionRow,
    env: HashMap<String, String>,
) -> Result<(String, Configure), CodingTurnError> {
    let bearer = shim_token(&state.config.agent_jwt_secret, &session_key(session))
        .map_err(|e| CodingTurnError::Setup(format!("shim bearer: {e}")))?;
    let configure = configure_body(&bearer, env);
    Ok((bearer, configure))
}

/// Bring the shim of the sandbox a start just provisioned to the session's configuration, as a
/// turn does before it connects: a handshake shim clones the session's repository and starts its
/// harness now, not at the first message. The harness is waited for only briefly ([`START_WAIT`]):
/// the start holds the session's lease, and a shim still cloning goes on without it, which the
/// first turn waits out. A shim configured by its environment is only asked its status.
pub(super) async fn configure_started(
    start: &SandboxStart<'_>,
    provisioned: Provisioned,
) -> Result<(), CodingTurnError> {
    let (bearer, configure) = shim_configuration(start.state, start.session, provisioned.env)?;
    let target = ShimTarget {
        state: start.state,
        handle: &provisioned.handle,
        session_id: &start.session.session_id,
        bearer: &bearer,
        configure: &configure,
        lease_lost: start.lease_lost,
        restarts: provisioned.restarts,
        first_start_wait: START_WAIT,
        outlet: start.outlet,
    };
    with_shim_retries(target.session_id, || configure_shim(&target).boxed()).await
}

/// [`prepare_shim`] for a start: a shim still on its first start is configured, which is enough.
async fn configure_shim(target: &ShimTarget<'_>) -> Result<(), AttachFailure> {
    match prepare_shim(target).await {
        Ok(_) => Ok(()),
        Err(AttachFailure::Handshake(e @ HandshakeError::StillStarting(_))) => {
            tracing::info!(session_id = %target.session_id, reason = %e, "session start done before its harness runs");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// The approval mode a gated harness needs, from its catalog id. `None` when the session needs no
/// gating (`asks` is false). A harness whose kind is unknown cannot be gated, so a session that
/// needs gating on it (HITL, or a session mode below `auto`) is an error rather than a turn that
/// runs unguarded.
fn hitl_kind(harness_id: &str, asks: bool) -> Result<Option<CodingAgentKind>, CodingTurnError> {
    if !asks {
        return Ok(None);
    }
    CodingAgentKind::from_harness_id(harness_id)
        .map(Some)
        .map_err(|_| {
            CodingTurnError::Setup(format!(
                "the session needs its agent to ask before acting (HITL or a session mode) but \
                 harness {harness_id} has no approval mode"
            ))
        })
}

/// The catalog entry a turn runs. A harness an operator withdrew (`enabled = false`) or that is
/// not in the catalog is not configured on this server.
pub(super) async fn load_harness(
    state: &AppState,
    target: &HarnessTarget,
) -> Result<Harness, CodingTurnError> {
    HarnessCatalog::new(state.db.clone())
        .get(&target.harness_id)
        .await?
        .filter(|h| h.enabled)
        .ok_or_else(|| {
            CodingTurnError::NotConfigured(format!(
                "Harness '{}' is not enabled on this server",
                target.harness_id
            ))
        })
}

/// What a Codex harness must be started with for this turn (its web search, [`CodexPosture`]), or
/// `None` for any other harness. Its modes switch per turn and need no restart; the profile
/// carries the posture in its `CODEX_CONFIG` (`profile::render`). The kind comes from the catalog
/// id, not the image name.
fn codex_posture(target: &HarnessTarget, asks: bool) -> Option<CodexPosture> {
    let codex = CodingAgentKind::from_harness_id(&target.harness_id).ok()?;
    (codex == CodingAgentKind::Codex).then(|| CodexPosture::for_session(asks))
}

/// The session's profile for this turn: the user's model choice rendered for the harness's
/// kind. A harness whose kind is unknown gets no profile (its image's own defaults apply).
async fn turn_profile(
    state: &AppState,
    target: &HarnessTarget,
    session_id: &str,
    gateway: &nasiko_llm_router::GatewayConfig,
    hitl: bool,
) -> HarnessProfile {
    let Ok(kind) = CodingAgentKind::from_harness_id(&target.harness_id) else {
        tracing::info!(harness = %target.harness_id, "harness has no known kind; no profile rendered");
        return HarnessProfile::default();
    };
    let (model_pick, effort) = chat_pick(&state.db, session_id).await;
    let choice = model_choice_for_agent(
        &state.db,
        state.key_grants.as_ref(),
        target.agent_id,
        target.owner_id,
        model_pick.as_deref(),
        gateway,
    )
    .await;
    let platform = ModelChoice {
        provider: gateway.default_provider.clone(),
        model: gateway.default_model.clone(),
        source: super::profile::ModelSource::PlatformDefault,
    };
    tracing::debug!(
        harness = %target.harness_id,
        provider = %choice.provider,
        model = %choice.model,
        source = ?choice.source,
        "harness profile: model choice"
    );
    super::profile::render(ProfileInputs {
        kind,
        choice: &choice,
        platform: &platform,
        llm_base_url: &gateway.llm_gateway_base_url,
        hitl,
        effort,
    })
}

/// The model and effort the session's owner picked for the chat
/// (`PUT /api/chat/sessions/{id}/model`). A pick is a preference: one that cannot be read, or an
/// effort that is none of the three stored values, is none, and the turn runs on the defaults.
async fn chat_pick(db: &PgPool, session_id: &str) -> (Option<String>, Option<Effort>) {
    let row = sqlx::query_as::<_, (Option<String>, Option<String>)>(
        "SELECT desired_model, desired_effort FROM chat_sessions WHERE session_id = $1",
    )
    .bind(session_id)
    .fetch_optional(db)
    .await;
    match row {
        Ok(Some((model, effort))) => (model, effort.as_deref().and_then(Effort::parse)),
        Ok(None) => (None, None),
        Err(e) => {
            tracing::warn!(session_id, error = %e, "harness profile: could not read the chat's model pick; using the defaults");
            (None, None)
        }
    }
}

/// The sandbox's full env, rebuilt on every acquire from the stored token: its credentials and
/// gateway wiring, the shim's bearer, the session's profile (the harness's model and
/// permission settings, including any files the shim writes for it), and the scratch folders
/// its package caches and build output go to (`sessions::scratch`), each unless the profile
/// already sets it.
///
/// Deliberately not the agent's deploy-time env (`agents::deploy_env::build`): the sandbox token
/// is the sandbox's identity for the router and the MCP gateway, and the agent's own rotating
/// agent-scoped tokens have no place in it.
fn sandbox_env(
    state: &AppState,
    key: &SandboxKey,
    sandbox_token: &str,
    llm_gateway_base_url: &str,
    profile: HarnessProfile,
    workspace: std::collections::HashMap<String, String>,
) -> Result<std::collections::HashMap<String, String>, CodingTurnError> {
    let mcp_url = state.config.mcp_gateway_public_url.as_deref().unwrap_or("");
    let mut env = session_env(sandbox_token, llm_gateway_base_url, mcp_url);
    env.insert(
        "HARNESS_SHIM_TOKEN".to_owned(),
        shim_token(&state.config.agent_jwt_secret, key)
            .map_err(|e| CodingTurnError::Setup(format!("shim bearer: {e}")))?,
    );
    profile.apply_to(&mut env);
    env.extend(workspace);
    add_scratch_env(&mut env, key);
    Ok(env)
}

/// The env that has the shim clone the session's repository into the workspace on the
/// sandbox's first start: `WORKSPACE_REPO` from the row, and `WORKSPACE_REPO_TOKEN` when the
/// repository is on `github.com` and the session's user has connected GitHub.
///
/// That token is the user's own credential going into the user's own sandbox. It is stored
/// encrypted at rest like the user's other GitHub token, but in the sandbox it is readable by any
/// process in it, as the sandbox token is, and the shim keeps it from the harness's environment.
/// Every other repository is cloned anonymously.
async fn workspace_env(
    state: &AppState,
    session: &SessionRow,
    user_id: Uuid,
) -> std::collections::HashMap<String, String> {
    let mut env = std::collections::HashMap::new();
    let Some(repo) = session
        .workspace_repo
        .as_deref()
        .filter(|r| !r.trim().is_empty())
    else {
        return env;
    };
    env.insert("WORKSPACE_REPO".to_owned(), repo.to_owned());
    if is_github_https(repo)
        && let Some(token) = crate::github::load_github_token(&state.db, user_id).await
    {
        env.insert("WORKSPACE_REPO_TOKEN".to_owned(), token);
    }
    env
}

/// Whether `repo` is an `https://github.com/` URL, the only host the user's GitHub token is for.
fn is_github_https(repo: &str) -> bool {
    repo.trim()
        .to_ascii_lowercase()
        .starts_with("https://github.com/")
}

/// The directory the ACP session runs in: what the shim reported, else the fixed mount.
pub(super) fn session_cwd(reported: Option<&str>) -> std::path::PathBuf {
    reported
        .filter(|w| !w.trim().is_empty())
        .map(Into::into)
        .unwrap_or_else(|| std::path::PathBuf::from(WORKSPACE_MOUNT))
}

/// An open ACP connection to a sandbox's shim, with what the control calls on the same shim need.
struct Attached {
    conn: AcpConnection,
    /// The WebSocket URL the sandbox attached us to.
    url: String,
    /// The provider's routing headers (without any `Authorization`), repeated on every control call.
    routing: Vec<(String, String)>,
    /// The client that reached the shim's control endpoints, trusting the sandbox's CA if it has
    /// one; the restart of a cancelled turn reuses it.
    http: reqwest::Client,
    /// The directory the shim reported serving, if any: the ACP session's cwd (see [`session_cwd`]).
    workspace: Option<String>,
    /// The harness process the connection reaches, when the shim names it.
    process: Option<process::Reached>,
    /// Whether a changed configuration was left for later, background agents being at work.
    restart_deferred: bool,
}

/// What reaching one session's shim needs.
struct ShimTarget<'a> {
    state: &'a AppState,
    handle: &'a SandboxHandle,
    session_id: &'a str,
    bearer: &'a str,
    /// The session's configuration, built once for every attempt.
    configure: &'a Configure,
    lease_lost: &'a AtomicBool,
    /// Whether the running harness may be restarted to take the configuration.
    restarts: SandboxRestarts,
    /// How long to wait for the shim's first start of the harness.
    first_start_wait: Duration,
    /// Where a turn tells its request that it waits for the shim.
    outlet: Option<&'a TurnOutlet>,
}

/// The agent's file and terminal requests: what is offered, the mode they are held to, and where
/// what Nasiko learns of them is reported (TECH-2026-019 §4, §7).
pub(super) struct ClientSide {
    pub(super) offer: nasiko_acp_client::ClientOffer,
    /// Whether the agent's adapter is asked to report its background tasks (`coding::tasks`).
    async_tasks: bool,
    gate: Option<GateSpec>,
    events: mpsc::UnboundedSender<CodingTurnEvent>,
    /// The terminals the agent opens this turn, released when the turn ends.
    pub(super) terminals: crate::coding::client_methods::TurnTerminals,
}

impl ClientSide {
    /// Who answers the requests, through the same shim and credentials as the turn; `None` when
    /// the agent is offered none.
    fn methods(
        &self,
        http: &reqwest::Client,
        url: &str,
        routing: &[(String, String)],
        bearer: &str,
    ) -> Option<Arc<dyn nasiko_acp_client::ClientMethods>> {
        if !(self.offer.fs || self.offer.terminal) {
            return None;
        }
        let shim = Arc::new(ShimFiles::new(
            http.clone(),
            url.to_owned(),
            routing.to_vec(),
            bearer.to_owned(),
        ));
        Some(Arc::new(
            crate::coding::client_methods::NasikoClientMethods::new(
                shim.clone(),
                shim,
                self.gate.clone(),
                self.events.clone(),
            )
            .with_terminals(self.terminals.clone()),
        ))
    }
}

/// Why one attempt to reach the shim failed.
#[derive(Debug, thiserror::Error)]
pub(super) enum AttachFailure {
    #[error("{0}")]
    Handshake(HandshakeError),
    #[error("{0}")]
    Acp(AcpError),
    /// The sandbox could not be attached or offers no WebSocket: never retried.
    #[error("{0}")]
    Other(CodingTurnError),
}

impl AttachFailure {
    /// Whether a fresh attempt could succeed: only a shim that is not listening yet.
    fn is_retryable(&self) -> bool {
        match self {
            AttachFailure::Handshake(e) => e.is_retryable(),
            AttachFailure::Acp(e) => e.is_retryable(),
            AttachFailure::Other(_) => false,
        }
    }
}

impl From<AttachFailure> for CodingTurnError {
    fn from(f: AttachFailure) -> Self {
        match f {
            AttachFailure::Handshake(e) => e.into(),
            AttachFailure::Acp(e) => e.into(),
            AttachFailure::Other(e) => e,
        }
    }
}

/// Reach the session's shim by `reach`, retrying while it may still be coming up.
async fn with_shim_retries<'a, T>(
    session_id: &str,
    reach: impl Fn() -> BoxFuture<'a, Result<T, AttachFailure>>,
) -> Result<T, CodingTurnError> {
    let mut attempt = 1;
    loop {
        match reach().await {
            Ok(reached) => return Ok(reached),
            Err(failure) => match retry_delay(&failure, attempt) {
                Some(delay) => {
                    tracing::info!(%session_id, attempt, error = %failure, "harness shim not reachable yet; retrying");
                    tokio::time::sleep(delay).await;
                    attempt += 1;
                }
                None => {
                    if let AttachFailure::Handshake(e) = &failure {
                        tracing::warn!(%session_id, error = %e, "harness shim control call failed");
                    }
                    return Err(failure.into());
                }
            },
        }
    }
}

/// Attach to the sandbox and bring its shim to the session's configuration.
async fn prepare_shim(target: &ShimTarget<'_>) -> Result<(ShimLink, Prepared), AttachFailure> {
    let transport = target
        .state
        .sandbox
        .attach(target.handle)
        .await
        .map_err(|e| AttachFailure::Other(e.into()))?;
    let link = ShimLink::of(target.state, transport, target.session_id)?;
    let preparation = Preparation {
        body: target.configure,
        lease_lost: target.lease_lost,
        restarts: target.restarts,
        first_start_wait: target.first_start_wait,
        outlet: target.outlet,
    };
    let prepared = prepare(&link.control(target.bearer), &preparation)
        .await
        .map_err(AttachFailure::Handshake)?;
    Ok((link, prepared))
}

/// One attempt at a turn's connection: [`prepare_shim`], then open the ACP connection.
async fn attach_once(
    target: &ShimTarget<'_>,
    client: &ClientSide,
    policy: nasiko_acp_client::PermissionPolicy,
) -> Result<Attached, AttachFailure> {
    let (link, prepared) = prepare_shim(target).await?;
    if prepared.evicting {
        tracing::warn!(session_id = %target.session_id, "turn started on a sandbox its backend is evicting");
    }
    let conn = link
        .connect(target.state, target.bearer, client, policy)
        .await
        .map_err(AttachFailure::Acp)?;
    let ShimLink {
        url, routing, http, ..
    } = link;
    Ok(Attached {
        conn,
        url,
        routing,
        http,
        workspace: prepared.workspace,
        process: prepared.process,
        restart_deferred: prepared.restart_deferred,
    })
}

/// A sandbox's shim, as its provider attached it: its WebSocket URL, the provider's routing headers
/// (without any `Authorization`), the TLS material its endpoint needs, and the client its control
/// calls go through. What a turn and a background phase taken up again (`sessions::reattach`)
/// reach the shim by.
pub(super) struct ShimLink {
    pub(super) url: String,
    pub(super) routing: Vec<(String, String)>,
    tls: Option<nasiko_runtime::TransportTls>,
    pub(super) http: reqwest::Client,
}

impl ShimLink {
    /// The link `transport`, which `session_id`'s sandbox offered, makes to its shim. A harness
    /// needs a WebSocket.
    pub(super) fn of(
        state: &AppState,
        transport: SandboxTransport,
        session_id: &str,
    ) -> Result<Self, AttachFailure> {
        let (url, routing, tls) = match transport {
            SandboxTransport::WebSocket { url, headers, tls } => {
                (url, sanitize_routing(headers, session_id), tls)
            }
            other => {
                return Err(AttachFailure::Other(CodingTurnError::Setup(format!(
                    "sandbox offered {other:?}, a harness needs a WebSocket transport"
                ))));
            }
        };
        let http =
            control_http(&state.http_client, tls.as_ref()).map_err(AttachFailure::Handshake)?;
        Ok(Self {
            url,
            routing,
            tls,
            http,
        })
    }

    /// The shim's control endpoints, under the shim's `bearer`.
    pub(super) fn control<'a>(&'a self, bearer: &'a str) -> ControlClient<'a> {
        ControlClient {
            http: &self.http,
            base_ws_url: &self.url,
            routing: &self.routing,
            bearer,
        }
    }

    /// The shim's workspace and terminals, under the shim's `bearer`.
    pub(super) fn files(&self, bearer: &str) -> ShimFiles {
        ShimFiles::new(
            self.http.clone(),
            self.url.clone(),
            self.routing.clone(),
            bearer.to_owned(),
        )
    }

    /// Open the ACP connection to the shim's harness, under the shim's `bearer`: its agent offered
    /// what `client` offers and answered by `policy`, and offered subagents.
    pub(super) async fn connect(
        &self,
        state: &AppState,
        bearer: &str,
        client: &ClientSide,
        policy: nasiko_acp_client::PermissionPolicy,
    ) -> Result<AcpConnection, AcpError> {
        let (handshake_timeout, request_timeout) =
            startup_timeouts(state.config.agent_wake_budget_secs());
        let config = AcpConnectConfig {
            permission_policy: policy,
            tls: self.tls.as_ref().map(acp_tls),
            client_offer: client.offer,
            client_methods: client.methods(&self.http, &self.url, &self.routing, bearer),
            handshake_timeout,
            request_timeout,
            // A harness that runs subagents (Claude Code) shows them as their own sessions, which
            // the turn streams and keeps; one that does not ignores the offer.
            subagents: true,
            async_tasks: client.async_tasks,
            ..Default::default()
        };
        let headers = upgrade_headers(&self.routing, bearer);
        connect_ws(&self.url, &headers, config).await
    }
}

/// How long the harness may take to answer `initialize`, and then `session/new` or `session/load`,
/// on a freshly started sandbox: the agent startup budget (`AGENT_STARTUP_BUDGET_SECS`, held under
/// the call timeout), never less than the ACP client's own defaults. A harness's first answer
/// after its container starts can take well over the client's 30 s default (an `amd64` image
/// emulated on an `arm64` host, a cold node or bun runtime), and a turn that gave up then failed
/// the session's first message although the harness was only slow.
fn startup_timeouts(startup_budget_secs: u64) -> (Duration, Duration) {
    let defaults = AcpConnectConfig::default();
    let budget = Duration::from_secs(startup_budget_secs);
    (
        budget.max(defaults.handshake_timeout),
        budget.max(defaults.request_timeout),
    )
}

/// How long to wait before the next attempt, or `None` to give up. Only an unreachable shim is
/// worth retrying, and only [`MAX_CONNECT_ATTEMPTS`] times in all.
fn retry_delay(failure: &AttachFailure, attempt: u32) -> Option<Duration> {
    (failure.is_retryable() && attempt < MAX_CONNECT_ATTEMPTS).then_some(CONNECT_BACKOFF)
}

/// Persists a pending HITL approval pointer on the session row, so a suspend mid-wait does not
/// lose it.
struct SessionPendingSink {
    db: PgPool,
    /// The turn's lease: a pointer written under a superseded turn must not land.
    lease: TurnLease,
}

#[async_trait]
impl PendingPermissionSink for SessionPendingSink {
    async fn set_pending(&self, hitl_id: Uuid, tool_call_id: &str) {
        if let Err(e) = set_pending(&self.db, &self.lease, hitl_id, tool_call_id).await {
            tracing::warn!(error = %e, session_id = %self.lease.session_id, "could not persist pending permission");
        }
    }

    async fn clear_pending(&self, hitl_id: Uuid) {
        if let Err(e) = clear_pending(&self.db, &self.lease, hitl_id).await {
            tracing::warn!(error = %e, session_id = %self.lease.session_id, "could not clear pending permission");
        }
    }
}

#[cfg(test)]
mod tests {
    use nasiko_runtime::SandboxState;

    #[test]
    fn the_applied_mode_event_names_the_harness_mode_beside_its_level() {
        use crate::coding::modes::harness_modes::HarnessModes;
        use crate::coding::proxy::CodingAgentKind;
        let context = super::session_modes::ModeContext {
            hitl_enabled: false,
            max_session_mode: None,
            modes: Some(HarnessModes::of(CodingAgentKind::ClaudeCode)),
        };
        let resolved = super::session_modes::resolve(None, &context);
        let applied = super::Applied {
            agent_mode_id: Some("default".to_owned()),
            modes: None,
            warning: None,
        };
        let event = super::applied_event(&resolved, &applied).to_json();
        assert_eq!(event["canonical"], "ask");
        assert_eq!(event["mode_id"], "default");
        assert_eq!(
            event["mode_name"], "Manual",
            "what the turn shows, not `ask`"
        );
    }

    #[test]
    fn a_stopped_sandbox_takes_the_posture_on_resume_only_where_the_provider_applies_new_env() {
        for stopped in [SandboxState::Suspended, SandboxState::Absent] {
            // Pod and harness-agent: the resume brings it up on the new env.
            assert_eq!(
                super::posture_change(stopped, true, false),
                super::PostureChange::InPlace
            );
            // Docker: the container keeps the env it was created with.
            assert_eq!(
                super::posture_change(stopped, false, true),
                super::PostureChange::Recreate
            );
        }
    }

    #[test]
    fn a_running_sandbox_is_kept_only_when_its_shim_is_configured_over_the_handshake() {
        for up in [SandboxState::Running, SandboxState::Starting] {
            assert_eq!(
                super::posture_change(up, false, true),
                super::PostureChange::InPlace
            );
            // A running pod resumes on new env but runs on the env it started with until then.
            assert_eq!(
                super::posture_change(up, true, false),
                super::PostureChange::Recreate
            );
        }
    }

    use super::*;
    use crate::sessions::token::{RENEW_WITHIN_SECS, has_life};
    use nasiko_acp_client::ConnectFailure;
    use std::path::PathBuf;

    #[test]
    fn the_permission_gate_and_the_client_methods_share_one_ledger_per_turn() {
        use nasiko_types::session_mode::SessionMode;
        let context = session_modes::ModeContext {
            hitl_enabled: false,
            max_session_mode: None,
            modes: Some(HarnessModes::of(CodingAgentKind::ClaudeCode)),
        };
        let resolved = session_modes::resolve(Some("ask"), &context);
        let turn = TurnMode {
            level: ModeLevel::new(resolved.effective),
            resolved,
            context,
            map: ModeMap::default(),
            roots: WorkspaceRoots::default(),
            approvals: Approvals::default(),
        };
        // The turn builds one spec for the permission policy and one for the client methods.
        let recorded_by_gate = mode_gate(&turn);
        let spent_by_client = mode_gate(&turn);
        spent_by_client.mode.set(SessionMode::Plan);
        assert_eq!(
            recorded_by_gate.mode.get(),
            SessionMode::Plan,
            "and one level, which a background phase can change for both"
        );
        assert!(
            recorded_by_gate
                .approvals
                .record(Some(&serde_json::json!({ "command": "make" })))
        );
        assert!(spent_by_client.approvals.take_command_line("make"));
        assert!(
            !recorded_by_gate.approvals.take_command_line("make"),
            "spent once"
        );
    }

    #[test]
    fn the_acp_cwd_is_the_reported_workspace_else_the_mount() {
        assert_eq!(session_cwd(None), PathBuf::from("/workspace"));
        assert_eq!(session_cwd(Some("  ")), PathBuf::from("/workspace"));
        assert_eq!(
            session_cwd(Some("/workspace/s-x")),
            PathBuf::from("/workspace/s-x")
        );
    }

    fn connect_failed(kind: ConnectFailure) -> AcpError {
        AcpError::ConnectFailed {
            kind,
            message: String::new(),
        }
    }

    fn unreachable() -> AttachFailure {
        AttachFailure::Acp(connect_failed(ConnectFailure::Unreachable))
    }

    #[test]
    fn a_slow_harness_start_gets_the_agent_startup_budget() {
        // The default budget (120 s) covers a cold or emulated harness's first answer.
        assert_eq!(
            startup_timeouts(120),
            (Duration::from_secs(120), Duration::from_secs(120))
        );
        // A small budget never cuts below the ACP client's own defaults.
        assert_eq!(
            startup_timeouts(10),
            (Duration::from_secs(30), Duration::from_secs(60))
        );
    }

    #[test]
    fn unreachable_is_retried_until_the_attempts_run_out() {
        assert_eq!(retry_delay(&unreachable(), 1), Some(CONNECT_BACKOFF));
        assert_eq!(
            retry_delay(&unreachable(), MAX_CONNECT_ATTEMPTS - 1),
            Some(CONNECT_BACKOFF)
        );
        assert_eq!(retry_delay(&unreachable(), MAX_CONNECT_ATTEMPTS), None);
    }

    #[test]
    fn other_failures_are_not_retried() {
        for kind in [
            ConnectFailure::Tls,
            ConnectFailure::Rejected { status: 401 },
            ConnectFailure::InvalidRequest,
        ] {
            let failure = AttachFailure::Acp(connect_failed(kind));
            assert_eq!(retry_delay(&failure, 1), None, "{kind:?}");
        }
        let closed = AttachFailure::Acp(AcpError::ConnectionClosed);
        assert_eq!(retry_delay(&closed, 1), None);
        let superseded = AttachFailure::Handshake(HandshakeError::Superseded);
        assert_eq!(retry_delay(&superseded, 1), None);
    }

    fn stopping_row() -> SessionRow {
        SessionRow {
            session_id: "s".into(),
            user_id: Uuid::nil(),
            agent_id: None,
            acp_session_id: None,
            runtime_handle: None,
            runtime_state: "stopping".into(),
            volume_ref: None,
            turn_owner: None,
            lease_expires_at: None,
            lease_live: false,
            turn_fence: 0,
            last_turn_at: None,
            active_turn_id: None,
            sandbox_ref: None,
            suspended_at: None,
            workspace_repo: None,
            pending_permission: None,
            desired_mode: None,
            current_agent_mode_id: None,
            available_modes: None,
            ask_posture: false,
            sandbox_posture: None,
            available_commands: None,
            last_turn_state: None,
            last_start_error: None,
            created_at: chrono::Utc::now(),
        }
    }

    #[test]
    fn only_a_stopping_row_is_suspending() {
        let mut row = stopping_row();
        assert!(is_suspending(&row));
        row.runtime_state = "running".into();
        assert!(!is_suspending(&row));
    }

    #[test]
    fn only_github_https_urls_get_the_users_github_token() {
        assert!(is_github_https("https://github.com/acme/app.git"));
        assert!(is_github_https("  HTTPS://GitHub.com/acme/app"));
        assert!(!is_github_https("https://github.com.evil.example/acme/app"));
        assert!(!is_github_https("git@github.com:acme/app.git"));
        assert!(!is_github_https("https://gitlab.com/acme/app"));
    }

    #[test]
    fn only_codex_runs_a_posture_of_its_own_in_every_mode() {
        let target = |harness_id: &str| HarnessTarget {
            agent_id: Uuid::nil(),
            name: "harness".into(),
            owner_id: Uuid::nil(),
            harness_id: harness_id.into(),
            hitl_enabled: false,
            max_session_mode: None,
        };
        assert_eq!(codex_posture(&target("opencode"), true), None);
        assert_eq!(codex_posture(&target("claude-code"), false), None);
        assert_eq!(
            codex_posture(&target("codex"), false),
            Some(CodexPosture::for_session(false)),
            "a session that need not ask searches the web"
        );
        assert_eq!(
            codex_posture(&target("codex"), true),
            Some(CodexPosture::for_session(true))
        );
    }

    #[test]
    fn the_harness_home_and_the_repositorys_git_are_kept_from_the_agent() {
        // The images set `HOME=/workspace/home` and the shim clones into the workspace itself; a
        // harness agent's supervisor gives each session `<its folder>/home`, and the shim reports
        // that folder as the workspace.
        assert_eq!(
            kept_from_agent(std::path::Path::new("/workspace")),
            [
                PathBuf::from("/workspace/home"),
                PathBuf::from("/workspace/.git")
            ]
        );
        assert_eq!(
            kept_from_agent(std::path::Path::new("/workspace/s-1")),
            [
                PathBuf::from("/workspace/s-1/home"),
                PathBuf::from("/workspace/s-1/.git")
            ]
        );
    }

    #[test]
    fn hitl_on_an_unknown_harness_fails_closed() {
        assert_eq!(hitl_kind("mystery", false).unwrap(), None);
        assert_eq!(
            hitl_kind("codex", true).unwrap(),
            Some(CodingAgentKind::Codex)
        );
        let err = hitl_kind("mystery", true).unwrap_err().to_string();
        assert!(err.contains("has no approval mode"), "{err}");
    }

    #[test]
    fn a_token_near_expiry_is_not_reused() {
        let now = 1_000_000;
        assert!(has_life(now + RENEW_WITHIN_SECS + 1, now));
        assert!(!has_life(now + RENEW_WITHIN_SECS, now));
        assert!(!has_life(now, now));
    }

    fn session(sandbox_ref: Option<&str>, state: &str) -> SessionRow {
        SessionRow {
            sandbox_ref: sandbox_ref.map(str::to_owned),
            runtime_state: state.into(),
            ..stopping_row()
        }
    }

    #[test]
    fn a_starting_row_with_a_sandbox_keeps_its_state_and_never_parks() {
        assert_eq!(
            prior_state(&session(Some("fake:x"), "starting")),
            SessionRuntimeState::Starting
        );
        assert_eq!(
            prior_state(&session(None, "starting")),
            SessionRuntimeState::Parked
        );
    }

    #[test]
    fn a_failed_start_leaves_a_live_sandbox_running_and_parks_a_fresh_session() {
        assert_eq!(
            prior_state(&session(None, "parked")),
            SessionRuntimeState::Parked
        );
        assert_eq!(
            prior_state(&session(Some("fake:x"), "running")),
            SessionRuntimeState::Running
        );
        assert_eq!(
            prior_state(&session(Some("fake:x"), "parked")),
            SessionRuntimeState::Parked
        );
        // A row with no sandbox is never reported running, whatever it claimed.
        assert_eq!(
            prior_state(&session(None, "running")),
            SessionRuntimeState::Parked
        );
    }

    /// An outlet for a turn registered under `task_id`, publishing to no Redis (port 1 refuses), and
    /// the turn's first subscriber.
    fn outlet(
        task_id: &str,
    ) -> (
        TurnOutlet,
        tokio::sync::oneshot::Receiver<Early>,
        Arc<LiveRegistration>,
        tokio::sync::broadcast::Receiver<String>,
    ) {
        let (live, first) = LiveTurn::register(task_id);
        let redis = redis::Client::open("redis://127.0.0.1:1/").unwrap();
        let (outlet, answer) = TurnOutlet::to(LiveTurn::clone(&live), redis, task_id, "c1");
        (outlet, answer, live, first)
    }

    /// The `metadata.kind` of a published frame.
    fn kind_of(frame: &str) -> String {
        let frame: serde_json::Value = serde_json::from_str(frame).unwrap();
        let update = frame.pointer("/result").unwrap_or(&frame);
        update
            .pointer("/metadata/kind")
            .or_else(|| update.pointer("/statusUpdate/metadata/kind"))
            .and_then(|k| k.as_str())
            .unwrap_or("")
            .to_owned()
    }

    #[tokio::test]
    async fn a_turn_refused_before_it_waits_is_the_requests_answer_and_publishes_nothing() {
        let (outlet, answer, _live, mut first) = outlet("outlet-refused");
        assert!(outlet.refused(CodingTurnError::Busy).is_none());
        assert!(matches!(
            answer.await,
            Ok(Early::Refused(CodingTurnError::Busy))
        ));
        assert!(
            first.try_recv().is_err(),
            "nothing goes on a stream nobody opened"
        );
    }

    #[tokio::test]
    async fn once_the_turn_waits_the_request_is_answered_and_a_refusal_ends_the_stream() {
        let (outlet, answer, _live, mut first) = outlet("outlet-waking");
        outlet.waking().await;
        outlet.waking().await;
        assert!(matches!(answer.await, Ok(Early::Waking)));

        let error = outlet
            .refused(CodingTurnError::SessionLimit)
            .expect("the stream is open, so the refusal is told there");
        outlet.not_started(&error).await;
        let frames: Vec<String> = std::iter::from_fn(|| first.try_recv().ok()).collect();
        assert_eq!(frames.len(), 3, "{frames:?}");
        assert_eq!(kind_of(&frames[0]), "sandbox");
        assert_eq!(kind_of(&frames[1]), "error");
        assert!(frames[1].contains("session_limit"), "{}", frames[1]);
        assert!(super::super::live::is_terminal_frame(&frames[2]));
    }

    #[tokio::test]
    async fn a_turn_that_started_is_not_announced_as_waiting_later() {
        let (outlet, answer, _live, mut first) = outlet("outlet-started");
        outlet.started();
        outlet.waking().await;
        assert!(matches!(answer.await, Ok(Early::Started)));
        assert!(first.try_recv().is_err());
    }

    #[test]
    fn a_turn_that_did_not_start_says_why_without_naming_internals() {
        let reason = |e: CodingTurnError| not_started_reason(&e, "s");
        assert_eq!(reason(CodingTurnError::Busy).0, "session_busy");
        assert_eq!(reason(CodingTurnError::Superseded).0, "session_busy");
        let (code, message, retryable) = reason(CodingTurnError::SessionLimit);
        assert_eq!(code, "session_limit");
        assert_eq!(message, CodingTurnError::SessionLimit.to_string());
        assert!(retryable);
        let (code, message, retryable) =
            reason(CodingTurnError::NotConfigured("no model key".into()));
        assert_eq!(
            (code, message.as_str(), retryable),
            ("not_configured", "no model key", false)
        );
        let (code, message, _) = reason(CodingTurnError::Runtime(RuntimeError::Internal(
            "pod nasiko-abc: secret xyz".into(),
        )));
        assert_eq!(code, "start_failed");
        assert!(!message.contains("xyz"), "{message}");
    }
}
