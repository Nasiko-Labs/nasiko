//! The reaper's step that takes up again a background phase whose replica stopped or died
//! (`background::recovery` says when, and what becomes of one that cannot be): listening only, on a
//! new connection to the shim of the session's sandbox, under the phase's own task id.
//!
//! For each session still named for a phase nobody holds ([`SessionStore::list_given_up_phases`])
//! the step takes the session's lease under that name, as a turn takes a session: fenced, so two
//! replicas never act on one, and a stale holder (a replica cut off from the database) loses it;
//! and only while the session is still so named, so a turn that took it in between keeps it
//! (`lifecycle::acquire_named`). A session whose phase, or turn, runs in this process is never
//! taken: its lease lapsed while the database was out of reach, and it renews it at its next beat.
//! The lease is renewed from then on, as a turn's is while its sandbox is set up. A message that
//! comes meanwhile asks the phase to hand over, as it asks any phase; one that asked before the
//! connection is made is given the session instead, and its turn carries the work on. The records
//! are read again under the lease, and the session is either given up again with the phase
//! recorded ended, or the phase taken up again.
//!
//! Taking it up again is a turn's connection without the turn: the provider is asked the sandbox's
//! `status` and `attach`, never `acquire` (a sandbox that is not running is never woken for it);
//! the shim its `status`, never `configure` or `restart`; the agent nothing (no `session/load`, no
//! prompt). The shim must report the very harness process the phase's launching reply names, or the
//! phase ends `stopped` with its subagents lost; one that refuses the session's bearer or offers no
//! WebSocket, or a session that names no agent session or harness agent, can never be connected
//! to, and the phase ends `stopped` with its subagents as recorded. Just before the connection is
//! made the lease is renewed, fenced, and the session's mode recorded for the MCP gateway, so it
//! holds the agent's MCP calls to what the gate holds its tools to; the connection gets
//! [`CONNECT_WITHIN`] to open. It adopts the subagents the reply recorded at work (and those of
//! earlier replies still at work there), the terminals left to them and to the root, the session's
//! recorded modes, and listens. The phase then runs as any phase runs: its caps counted from its
//! start, its subagents' news written to the reply that launched them, the cards they wait on taken
//! up again (the shim hands their requests to the new connection first), a stop its last holder
//! was seeing through seen through, its stream registered under its task id again, numbered on past
//! any `seq` a follower saw (`recovery::numbered_from`), so a client's follow of it reads on with
//! increasing numbers.
//!
//! A pass looks at [`PER_PASS`] sessions at most, starts none after [`PASS_WITHIN`], and none once
//! this replica stops.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use nasiko_acp_client::{AcpConnection, SessionId};
use nasiko_runtime::RuntimeError;
use tokio::time::Instant;

use super::background::recovery::{
    self, CANNOT_TAKE_UP, Interrupted, Next, PROCESS_GONE, ProcessFound, Records, TAKE_UP_WITHIN,
};
use super::background::{
    self, BackgroundEntry, BackgroundOutlet, BackgroundPhase, CarriedSubagents, LaunchedReply,
    PhaseClaim,
};
use super::handshake::HandshakeError;
use super::identity::shim_token;
use super::keys::session_key;
use super::live::LiveTurn;
use super::model::{SessionRow, SessionStore};
use super::process::{self, HarnessProcess, Reached};
use super::turn::{
    Asking, ShimLink, StartHeartbeat, TurnMode, client_side, harness_turn_timeout, load_harness,
    phase_stream, require_fence, session_cwd, turn_mode, turn_policy,
};
use crate::coding::approval_guard::ApprovalGuard;
use crate::coding::lifecycle::{self, TurnLease};
use crate::coding::permission::TurnDeadline;
use crate::coding::proxy::{AgentTarget, HarnessTarget, load_agent_target};
use crate::coding::questions::TurnQuestions;
use crate::coding::subagents::{SubagentRecorder, TurnSubagents};
use crate::coding::turn::{CodingTurnError, CodingTurnEvent, OpenTerminals, replica_id};
use crate::state::AppState;

/// The most sessions one reaper pass looks at: the rest wait for the next pass.
const PER_PASS: i64 = 32;

/// How long one pass goes on starting to look at sessions: the rest wait for the next pass, so
/// shims slow to answer never hold the reaper's other passes up for long.
const PASS_WITHIN: Duration = Duration::from_secs(60);

/// The longest a phase being taken up again waits for its connection to the shim to open and the
/// harness to answer `initialize`, well inside the lease it holds (`CODING_AGENT_TURN_LEASE_SECS`,
/// 60 s by default): a harness that has not answered by then is tried again at the next pass.
const CONNECT_WITHIN: Duration = Duration::from_secs(15);

/// Take up again, or record ended, every background phase given up without an end that this pass
/// can take (see the module docs). Never while this replica stops: it is the one letting its own
/// phases go. How many sessions it acted on.
pub async fn recover_phases(state: &AppState) -> usize {
    if stopping(state) {
        return 0;
    }
    let store = SessionStore::new(state.db.clone());
    let given_up = match store.list_given_up_phases(PER_PASS).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(error = %e, "background: could not list the phases given up without an end");
            return 0;
        }
    };
    let pass_ends = Instant::now() + PASS_WITHIN;
    let mut acted = 0;
    for row in given_up {
        // Asked of each session: a replica that starts stopping mid-pass takes no more up.
        if stopping(state) || Instant::now() >= pass_ends {
            break;
        }
        if recover_one(state, &row).await {
            acted += 1;
        }
    }
    acted
}

/// Whether this replica stops, and lets its own phases go.
fn stopping(state: &AppState) -> bool {
    state.shutdown.is_draining() || state.shutdown.is_cancelled()
}

/// Take `row`'s session under the name of the phase it is named for, and see the phase through.
/// Whether this replica got the session.
async fn recover_one(state: &AppState, row: &SessionRow) -> bool {
    let Some(task_id) = row
        .active_turn_id
        .as_deref()
        .and_then(background::task_of_turn_id)
    else {
        return false;
    };
    // Its phase or a turn still runs here; a new connection would cut the phase's own.
    if background::held_here(&row.session_id) || LiveTurn::get(task_id).is_some() {
        tracing::debug!(session_id = %row.session_id, %task_id, "background: the phase runs in this process still; its next beat renews its lease");
        return false;
    }
    let lease_secs = state.config.coding_agent_turn_lease_secs;
    let taken = lifecycle::acquire_named(
        &state.db,
        &row.session_id,
        replica_id(),
        &background::lease_turn_id(task_id),
        lease_secs,
    )
    .await;
    let lease = match taken {
        Ok(Some(lease)) => lease,
        // Another replica, or a new message's turn, took it first.
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(session_id = %row.session_id, error = %e, "background: could not take a given-up phase's session");
            return false;
        }
    };
    // Looking at the sandbox and connecting can outlast a lease; the phase renews it once it runs.
    let (_renewing, lease_lost) = StartHeartbeat::spawn(state, &lease);
    // Where a message that comes meanwhile asks the phase to hand the session over.
    let claim = background::claim(
        &state.db,
        &lease,
        lease_secs,
        task_id,
        Some(state.redis.client()),
    )
    .await;
    let held = Held {
        state,
        lease,
        task_id: task_id.to_owned(),
        lease_lost,
        given_up_at: recovery::given_up_at(row),
    };
    held.see_through(claim).await;
    true
}

/// A given-up phase's session, held under the phase's name by this pass.
struct Held<'a> {
    state: &'a AppState,
    lease: TurnLease,
    task_id: String,
    /// Raised by the pass's renewal of the lease when it is lost.
    lease_lost: Arc<AtomicBool>,
    /// When the phase was given up, as the session was listed.
    given_up_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// What the sandbox runs now, for a phase that may be taken up again.
enum Probe {
    /// The harness process the phase ran in, reached through `link`.
    Same(Reachable),
    Gone,
    /// Its shim can never be connected to: it refuses the session's bearer, or the sandbox offers
    /// no WebSocket or TLS material that can be used.
    Refused,
    Unknown,
}

/// Why a phase was not taken up again.
enum NotTakenUp {
    /// A message, a suspend or a delete asked for the session before the connection was made: the
    /// session is given up to them.
    MadeWay,
    /// Not now (its harness did not answer in time, the database or the lease failed): tried again
    /// at the next pass.
    NotNow(CodingTurnError),
    /// Never: what stands in the way does not change from one pass to the next.
    Never(CodingTurnError),
}

impl From<CodingTurnError> for NotTakenUp {
    fn from(e: CodingTurnError) -> Self {
        Self::NotNow(e)
    }
}

/// The shim that still runs a phase's harness process.
struct Reachable {
    link: ShimLink,
    /// The workspace the shim reports serving.
    workspace: Option<String>,
}

impl Held<'_> {
    /// Read the records again under the lease and act on them: take the phase up again, record it
    /// ended, or give the session up for a later pass when nothing can be told now.
    async fn see_through(self, claim: PhaseClaim) {
        let found = match self.read().await {
            Ok(Some(found)) => found,
            Ok(None) => return,
            Err(e) => {
                tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: could not read a given-up phase");
                return self.give_up_named().await;
            }
        };
        // Any older phase given up so is over: a later turn took the session after it.
        recovery::close_interrupted(&self.state.db, &self.lease, Some(&self.task_id)).await;
        let recorded = process::recorded_process(&found.session);
        let records = Records {
            launch: found.launch.as_ref(),
            carries_work: found.carried.is_some(),
            recorded: recorded.as_ref(),
        };
        let next = recovery::decided_from_records(
            records,
            self.elapsed(found.launch.as_ref()),
            self.cap(),
        );
        let Found {
            session,
            launch,
            carried,
        } = found;
        match (next, launch) {
            (Next::TakeUp, Some(launch)) => {
                let given = Given {
                    session,
                    launch,
                    carried,
                };
                self.take_up_or_end(claim, given).await;
            }
            (next, Some(launch)) => self.end(&launch, next).await,
            (_, None) => self.give_up().await,
        }
    }

    /// The session, its phase's launching reply, and the subagents other replies left at work in
    /// that reply's harness process, which the phase carries on as the turn that launched it did;
    /// `None` when the session is gone.
    async fn read(&self) -> sqlx::Result<Option<Found>> {
        let db = &self.state.db;
        let session_id = &self.lease.session_id;
        let store = SessionStore::new(db.clone());
        let (session, launch) = tokio::try_join!(
            store.get(session_id),
            recovery::launching_reply(db, session_id, &self.task_id),
        )?;
        let Some(session) = session else {
            return Ok(None);
        };
        let carried = match &launch {
            Some(launch) => carried_beside(db, session_id, launch).await?,
            None => None,
        };
        Ok(Some(Found {
            session,
            launch,
            carried,
        }))
    }

    /// Take the phase up again when the sandbox still runs its harness process; record it ended
    /// when it does not, or when it can never be connected to; give the session up for a later
    /// pass when that cannot be told now.
    async fn take_up_or_end(self, claim: PhaseClaim, given: Given) {
        let Given {
            session,
            launch,
            carried,
        } = given;
        let Some(launched_in) = launch.process.clone() else {
            return self.end(&launch, PROCESS_GONE).await;
        };
        let bearer = match shim_token(&self.state.config.agent_jwt_secret, &session_key(&session)) {
            Ok(bearer) => bearer,
            Err(e) => {
                tracing::warn!(session_id = %session.session_id, error = %e, "background: no shim bearer can be made for the session; the phase is recorded stopped");
                return self.end(&launch, CANNOT_TAKE_UP).await;
            }
        };
        match probe(self.state, &session, &launched_in, &bearer).await {
            Probe::Same(reachable) => {
                let taking = TakingUp {
                    session,
                    launch,
                    process: launched_in,
                    reachable,
                    bearer,
                    carried,
                };
                self.take_up(claim, taking).await;
            }
            Probe::Gone => self.end(&launch, PROCESS_GONE).await,
            Probe::Refused => self.end(&launch, CANNOT_TAKE_UP).await,
            Probe::Unknown => self.try_later(&launch).await,
        }
    }

    /// Record `launch`'s phase ended as `next` says, and give the session up.
    async fn end(self, launch: &Interrupted, next: Next) {
        if let Next::End(ending) = next {
            self.record(launch, ending).await;
        }
        self.give_up().await;
    }

    /// Record `launch`'s phase ended as `ending` says. When its harness process is gone, so is
    /// every subagent recorded at work there, an earlier turn's included.
    async fn record(&self, launch: &Interrupted, ending: recovery::Ending) {
        let db = &self.state.db;
        recovery::record_end(db, &self.lease, launch, ending).await;
        if ending.lose
            && let Some(process) = &launch.process
        {
            recovery::lose_in_process(db, &self.lease.session_id, process).await;
        }
    }

    /// Run the phase again on a new connection; give the session up to whoever asked for it first;
    /// record the phase ended when it can never be connected to; give the session up still named
    /// for it, for a later pass, when that cannot be done now.
    async fn take_up(self, claim: PhaseClaim, mut taking: TakingUp) {
        let session_id = taking.session.session_id.clone();
        let task_id = self.task_id.clone();
        match self.reattach(claim, &mut taking).await {
            Ok(phase) => {
                tracing::info!(%session_id, %task_id, "background: taking a phase up again, listening only");
                tokio::spawn(phase.run());
            }
            Err(NotTakenUp::MadeWay) => {
                tracing::info!(%session_id, %task_id, "background: the session was asked for before the phase was taken up again; given up to it");
                self.give_up_named().await;
            }
            Err(NotTakenUp::Never(e)) => {
                tracing::warn!(%session_id, %task_id, error = %e, "background: the phase can never be taken up again; recorded stopped");
                self.end(&taking.launch, CANNOT_TAKE_UP).await;
            }
            Err(NotTakenUp::NotNow(e)) => {
                tracing::warn!(%session_id, %task_id, error = %e, "background: could not take a phase up again; trying at the next pass");
                self.try_later(&taking.launch).await;
            }
        }
    }

    /// The phase, on a new connection to the shim that runs its harness process (see the module
    /// docs).
    async fn reattach(
        &self,
        mut claim: PhaseClaim,
        taking: &mut TakingUp,
    ) -> Result<BackgroundPhase, NotTakenUp> {
        let state = self.state;
        let last_seq = recovery::numbered_from(state.redis.client(), &taking.launch).await;
        let target = harness_target(state, &taking.session).await?;
        let mode = turn_mode(
            &target,
            &taking.session,
            &load_harness(state, &target).await?,
        );
        let root = taking.root()?;
        let mut parts = PhaseParts::of(state, taking, &root);
        let files: Arc<dyn crate::coding::files::SessionFiles> =
            Arc::new(taking.reachable.link.files(&taking.bearer));
        parts.approvals.bind(files.clone());
        let at_work = parts.at_work(taking);
        let mut entry = self.entry(&target, taking, &mut parts);
        let mut seed = entry.stream_seed(&parts.subagents, &parts.questions);
        seed.last_seq = last_seq;
        // The gate judges the paths of the agent's first request, which the shim may hand the
        // connection as soon as it opens.
        mode.hold_to(
            &session_cwd(taking.reachable.workspace.as_deref()),
            &taking.session,
        );
        self.ready_to_connect(&mut claim, &mode).await?;
        if taking.launch.stop_asked {
            claim.ask_to_stop();
        }
        let stream = phase_stream(
            state,
            &target,
            &self.lease.session_id,
            &files,
            &mode,
            &parts.approvals,
        );
        let out_tx = BackgroundOutlet::live(stream).open(&self.task_id, seed);
        let connecting = Connecting {
            taking,
            target: &target,
            mode: &mode,
            parts: &parts,
            out_tx: &out_tx,
            root: &root,
            at_work: &at_work,
        };
        let (conn, terminals) = match self.connect(connecting).await {
            Ok(connected) => connected,
            Err(e) => {
                // Its stream ends with no terminal frame: the phase is not over.
                let _ = out_tx.send(CodingTurnEvent::BackgroundReleased);
                return Err(e.into());
            }
        };
        entry.mode = Some(mode.into_live(
            taking.session.desired_mode.clone(),
            taking.session.ask_posture,
        ));
        Ok(self.phase(PhaseOn {
            claim,
            conn,
            root,
            out_tx,
            entry,
            parts,
            launch: LaunchedReply {
                places: taking.launch.places(),
                message_id: Some(taking.launch.message_id),
            },
            open_calls: taking.launch.open_calls.clone(),
            terminals,
        }))
    }

    /// Just before the connection is made, which takes the shim's connection from whatever held
    /// it: nothing asked for the session first, the session is still this pass's (its lease
    /// renewed, fenced; a cancel of the phase asked meanwhile taken), and the MCP gateway holds the
    /// agent's calls to the session's mode, as the gate holds its tools.
    async fn ready_to_connect(
        &self,
        claim: &mut PhaseClaim,
        mode: &TurnMode,
    ) -> Result<(), NotTakenUp> {
        if claim.asked_to_make_way() {
            return Err(NotTakenUp::MadeWay);
        }
        if self.lease_lost.load(Ordering::SeqCst) {
            return Err(CodingTurnError::Superseded.into());
        }
        let renewed = lifecycle::heartbeat_as(
            &self.state.db,
            &self.lease,
            self.state.config.coding_agent_turn_lease_secs,
            &background::lease_turn_id(&self.task_id),
        )
        .await
        .map_err(CodingTurnError::from)?;
        let Some(read) = renewed else {
            return Err(CodingTurnError::Superseded.into());
        };
        if read.cancel_requested {
            claim.ask_to_stop();
        }
        let recorded = SessionStore::new(self.state.db.clone())
            .set_turn_mode_fenced(&self.lease, mode.effective())
            .await;
        Ok(require_fence(recorded)?)
    }

    /// Open the ACP connection to the shim that runs the phase's harness process, its agent's
    /// requests held to the session's mode, within [`CONNECT_WITHIN`], and have it read the
    /// subagents at work as the root's before anything reads it, with the session's recorded modes;
    /// take up the terminals left to those subagents and to the root. The connection, and the
    /// terminals it holds when its agent is offered any.
    async fn connect(
        &self,
        on: Connecting<'_>,
    ) -> Result<(AcpConnection, Option<OpenTerminals>), CodingTurnError> {
        let Connecting {
            taking,
            target,
            mode,
            parts,
            out_tx,
            root,
            at_work,
        } = on;
        let asking = Asking {
            state: self.state,
            target,
            user_id: taking.session.user_id,
            session_id: &self.lease.session_id,
            // No turn opened a flow for it: the gateway keys an approval by the session, which is
            // what a flow of it would name too.
            flow_id: &self.lease.session_id,
            lease: &self.lease,
            cancel: None,
            questions: &parts.questions,
            subagents: &parts.directory,
            deadline: &parts.deadline,
        };
        let policy = turn_policy(&asking, mode, out_tx.clone(), parts.approvals.clone());
        let client = client_side(&target.harness_id, mode, out_tx);
        let link = &taking.reachable.link;
        let connecting = link.connect(self.state, &taking.bearer, &client, policy);
        let conn = tokio::time::timeout(CONNECT_WITHIN, connecting)
            .await
            .map_err(|_| {
                CodingTurnError::Setup(format!(
                    "the shim's harness did not answer within {} s",
                    CONNECT_WITHIN.as_secs()
                ))
            })??;
        conn.adopt_subagents(root, at_work.iter().map(|id| SessionId::new(id.as_str())));
        if let Some((modes, fallback)) = process::recorded_modes(&taking.session) {
            conn.seed_modes(root, modes, fallback);
        }
        // A phase let go for another replica left the root's own terminals open too: its cycle
        // under way goes on here.
        let holders: Vec<String> = at_work
            .iter()
            .cloned()
            .chain(std::iter::once(root.0.to_string()))
            .collect();
        background::adopt_terminals_left_in(
            &self.state.db,
            &self.lease.session_id,
            &taking.process,
            &holders,
            &client.terminals,
        )
        .await;
        let terminals = client.offer.terminal.then(|| OpenTerminals {
            terminals: client.terminals.clone(),
            commands: Arc::new(link.files(&taking.bearer)),
        });
        Ok((conn, terminals))
    }

    /// What the phase starts from: its harness's rules, what is left of its cap, the subagents of
    /// other replies it carries on (taken from `parts`), the harness process, the deadline its
    /// cards show and what they were shown with, the replica's stop.
    fn entry(
        &self,
        target: &HarnessTarget,
        taking: &TakingUp,
        parts: &mut PhaseParts,
    ) -> BackgroundEntry {
        let state = self.state;
        let mut entry =
            BackgroundEntry::for_harness(&state.config.harness_runs, &target.harness_id);
        entry.limits.max = self
            .cap()
            .saturating_sub(self.elapsed(Some(&taking.launch)));
        entry.carried = parts.carried.take();
        entry.deadline = Some(parts.deadline.clone());
        entry.redis = Some(state.redis.client().clone());
        entry.process = Some(taking.process.clone());
        entry.approvals = Some(parts.approvals.clone());
        entry.shutdown = Some(state.shutdown.clone());
        entry
    }

    /// The phase itself, holding the lease this pass took.
    fn phase(&self, on: PhaseOn) -> BackgroundPhase {
        let config = &self.state.config;
        let PhaseOn {
            claim,
            conn,
            root,
            out_tx,
            entry,
            parts,
            launch,
            open_calls,
            terminals,
        } = on;
        let open_calls =
            entry.followed_calls(crate::sessions::background::OpenCalls::of(open_calls));
        BackgroundPhase {
            task_id: self.task_id.clone(),
            entry,
            claim,
            conn,
            root,
            out_tx,
            db: self.state.db.clone(),
            lease: self.lease.clone(),
            lease_secs: config.coding_agent_turn_lease_secs,
            heartbeat_secs: config.coding_agent_lease_heartbeat_secs.max(1),
            subagents: parts.subagents,
            launch,
            questions: parts.questions,
            terminals,
            open_calls,
            turn_registration: None,
        }
    }

    /// How long ago the phase began: when its launching reply was saved.
    fn elapsed(&self, launch: Option<&Interrupted>) -> Duration {
        launch
            .and_then(|launch| (chrono::Utc::now() - launch.launched_at).to_std().ok())
            .unwrap_or_default()
    }

    /// `HARNESS_BACKGROUND_MAX_SECS`, counted from the phase's start.
    fn cap(&self) -> Duration {
        Duration::from_secs(self.state.config.harness_runs.background_max_secs)
    }

    /// Give the session back, its name for the phase with it: nothing more is to be done for it.
    async fn give_up(&self) {
        self.give_back(None).await;
    }

    /// Give the session back still named for the phase, for a later pass to try again; or, once
    /// the phase has waited [`TAKE_UP_WITHIN`] since it was given up, record it ended rather than
    /// try for ever.
    async fn try_later(self, launch: &Interrupted) {
        if self.waited_too_long() {
            tracing::warn!(session_id = %self.lease.session_id, task_id = %self.task_id, "background: the phase could not be taken up again in time; recorded stopped");
            return self.end(launch, CANNOT_TAKE_UP).await;
        }
        self.give_up_named().await;
    }

    /// Whether the phase was given up [`TAKE_UP_WITHIN`] ago or longer.
    fn waited_too_long(&self) -> bool {
        self.given_up_at.is_some_and(|at| {
            (chrono::Utc::now() - at)
                .to_std()
                .is_ok_and(|waited| waited >= TAKE_UP_WITHIN)
        })
    }

    /// Give the session back still named for the phase, for a later pass to try again. Its idle
    /// clock moves no further than when the phase was given up: a sandbox whose shim never answers
    /// is still suspended when idle.
    async fn give_up_named(&self) {
        let named = background::lease_turn_id(&self.task_id);
        self.give_back(Some(&named)).await;
    }

    async fn give_back(&self, named: Option<&str>) {
        let given_back =
            lifecycle::give_back(&self.state.db, &self.lease, named, self.given_up_at).await;
        if let Err(e) = given_back {
            tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: a given-up phase's session was not given back; its lease will lapse");
        }
    }
}

/// What the records say of a given-up phase, read again under the lease: its session, its
/// launching reply (`None` when none was saved), and the subagents other replies left at work in
/// that reply's harness process.
struct Found {
    session: SessionRow,
    launch: Option<Interrupted>,
    carried: Option<CarriedSubagents>,
}

/// A given-up phase the records say may be taken up again.
struct Given {
    session: SessionRow,
    launch: Interrupted,
    /// The subagents of other replies it carries on.
    carried: Option<CarriedSubagents>,
}

/// What taking a phase up again starts from: the session as read under the lease, the phase's
/// launching reply, the harness process it ran in, the shim that still runs it, the shim's
/// bearer, and the subagents of other replies it carries on (until its parts take them).
struct TakingUp {
    session: SessionRow,
    launch: Interrupted,
    process: HarnessProcess,
    reachable: Reachable,
    bearer: String,
    carried: Option<CarriedSubagents>,
}

impl TakingUp {
    /// The ACP session the phase listens to: the one the session's harness process holds. A
    /// session that names none can never be listened to.
    fn root(&self) -> Result<SessionId, NotTakenUp> {
        self.session
            .acp_session_id
            .as_deref()
            .map(SessionId::new)
            .ok_or_else(|| {
                NotTakenUp::Never(CodingTurnError::Setup(
                    "the session names no agent session".into(),
                ))
            })
    }
}

/// What the phase's connection and the phase share: its subagents as its launching reply kept
/// them, those of other replies still at work in the same process (until the phase's entry takes
/// them), who asks what, the deadline its cards show, and what they were shown with.
struct PhaseParts {
    directory: TurnSubagents,
    subagents: SubagentRecorder,
    carried: Option<CarriedSubagents>,
    questions: TurnQuestions,
    deadline: TurnDeadline,
    approvals: Arc<ApprovalGuard>,
}

impl PhaseParts {
    /// The parts of the phase `taking` takes up again, listening to `root`: its launching reply's
    /// subagents, and the carried ones `taking` holds.
    fn of(state: &AppState, taking: &mut TakingUp, root: &SessionId) -> Self {
        let directory = TurnSubagents::default();
        directory.set_root(root);
        let subagents = SubagentRecorder::resumed(directory.clone(), &taking.launch.subagents)
            .with_tasks(crate::coding::tasks::read_stored(&taking.launch.tasks));
        let carried = taking.carried.take();
        if let Some(carried) = &carried {
            carried.introduce(&directory);
        }
        Self {
            directory,
            subagents,
            carried,
            questions: TurnQuestions::default(),
            deadline: TurnDeadline::after(harness_turn_timeout(state)),
            approvals: ApprovalGuard::new(),
        }
    }

    /// The subagents a new connection adopts: those the launching reply, and the other replies
    /// carried, last recorded at work.
    fn at_work(&self, taking: &TakingUp) -> Vec<String> {
        let mut ids = taking.launch.at_work();
        if let Some(carried) = &self.carried {
            ids.extend(
                carried
                    .may_still_run()
                    .into_iter()
                    .map(|id| id.0.to_string()),
            );
        }
        ids.sort();
        ids.dedup();
        ids
    }
}

/// What connecting a phase taken up again to its harness needs.
struct Connecting<'a> {
    taking: &'a TakingUp,
    target: &'a HarnessTarget,
    mode: &'a super::turn::TurnMode,
    parts: &'a PhaseParts,
    /// Where the connection's notices go: the phase's stream.
    out_tx: &'a tokio::sync::mpsc::UnboundedSender<CodingTurnEvent>,
    root: &'a SessionId,
    /// The subagents it adopts.
    at_work: &'a [String],
}

/// Everything a phase taken up again runs on.
struct PhaseOn {
    claim: PhaseClaim,
    conn: AcpConnection,
    root: SessionId,
    out_tx: tokio::sync::mpsc::UnboundedSender<CodingTurnEvent>,
    entry: BackgroundEntry,
    parts: PhaseParts,
    launch: LaunchedReply,
    /// The calls its turn left open that its launching reply still records running.
    open_calls: Vec<String>,
    terminals: Option<OpenTerminals>,
}

/// The subagents other launching replies of `session_id` recorded at work in the harness process
/// `launch` names: the phase carries them on, as the turn that launched it did, and they count as
/// its work. `None` when there are none, or `launch` names no process.
async fn carried_beside(
    db: &sqlx::PgPool,
    session_id: &str,
    launch: &Interrupted,
) -> sqlx::Result<Option<CarriedSubagents>> {
    let Some(process) = &launch.process else {
        return Ok(None);
    };
    let carried = CarriedSubagents::load(db, session_id, process).await?;
    Ok(carried.and_then(|carried| carried.excluding(launch.message_id)))
}

/// The session's own harness agent, as a turn targets it. A session with no agent, or whose agent
/// is no harness agent, can never be taken up again.
async fn harness_target(
    state: &AppState,
    session: &SessionRow,
) -> Result<HarnessTarget, NotTakenUp> {
    let never = |why: &str| NotTakenUp::Never(CodingTurnError::Setup(why.to_owned()));
    let agent_id = session
        .agent_id
        .ok_or_else(|| never("the session has no agent"))?;
    match load_agent_target(&state.db, agent_id).await {
        Ok(Some(AgentTarget::Harness(target))) => Ok(target),
        Ok(_) => Err(never("the session's agent is no harness agent")),
        Err(e) => Err(CodingTurnError::Setup(e.to_string()).into()),
    }
}

/// Whether the session's sandbox still runs the harness process `launched_in`, asked of the
/// provider (`status`, then `attach`) and the shim (`status`) only: nothing is started, woken or
/// changed. The shim that runs it, when it does.
async fn probe(
    state: &AppState,
    session: &SessionRow,
    launched_in: &HarnessProcess,
    bearer: &str,
) -> Probe {
    // A session with no sandbox recorded has no harness process left.
    let Ok(handle) = session.handle(state.sandbox.kind()) else {
        return Probe::Gone;
    };
    let session_id = &session.session_id;
    match state.sandbox.status(&handle).await {
        Ok(now) => match recovery::found_in_sandbox(now) {
            None => {}
            Some(ProcessFound::Gone) => return Probe::Gone,
            Some(ProcessFound::Same | ProcessFound::Unknown) => return Probe::Unknown,
        },
        Err(e) => {
            tracing::debug!(%session_id, error = %e, "background: the sandbox's state cannot be read now");
            return Probe::Unknown;
        }
    }
    let transport = match state.sandbox.attach(&handle).await {
        Ok(transport) => transport,
        Err(RuntimeError::SandboxNotRunning(_) | RuntimeError::SandboxNotFound(_)) => {
            return Probe::Gone;
        }
        Err(e) => {
            tracing::debug!(%session_id, error = %e, "background: the sandbox cannot be attached now");
            return Probe::Unknown;
        }
    };
    // No WebSocket offered, or TLS material that cannot be used: no later attach of this sandbox
    // offers other.
    let link = match ShimLink::of(state, transport, session_id) {
        Ok(link) => link,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "background: the sandbox offers no connection a phase can be taken up on");
            return Probe::Refused;
        }
    };
    let status = match link.control(bearer).status().await {
        Ok(status) => status,
        Err(e) if refused_for_good(&e) => {
            tracing::warn!(%session_id, error = %e, "background: the shim refuses the session's connection");
            return Probe::Refused;
        }
        Err(e) => {
            tracing::debug!(%session_id, error = %e, "background: the shim cannot be asked now");
            return Probe::Unknown;
        }
    };
    match recovery::found_by_shim(Reached::of(&status).as_ref(), launched_in) {
        ProcessFound::Same => Probe::Same(Reachable {
            link,
            workspace: status.workspace,
        }),
        ProcessFound::Gone => Probe::Gone,
        ProcessFound::Unknown => Probe::Unknown,
    }
}

/// Whether the shim's answer to `status` says no connection of the session's will ever be let in:
/// it refuses the bearer, or its TLS or address cannot be used. A shim not listening yet, or one
/// that failed otherwise, may answer at the next pass.
fn refused_for_good(error: &HandshakeError) -> bool {
    matches!(
        error,
        HandshakeError::Rejected {
            status: 401 | 403,
            ..
        } | HandshakeError::Tls(_)
            | HandshakeError::BadUrl(_)
            | HandshakeError::BadTls(_)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_refused_bearer_or_unusable_tls_or_address_is_refused_for_good() {
        let rejected = |status| HandshakeError::Rejected {
            method: reqwest::Method::GET,
            path: "/control/status".into(),
            status,
            body_excerpt: String::new(),
        };
        assert!(refused_for_good(&rejected(401)));
        assert!(refused_for_good(&rejected(403)));
        assert!(refused_for_good(&HandshakeError::Tls("untrusted".into())));
        assert!(refused_for_good(&HandshakeError::BadUrl("http://".into())));
        assert!(
            !refused_for_good(&rejected(503)),
            "a shim that is busy answers later"
        );
        assert!(!refused_for_good(&HandshakeError::Unreachable(
            "connection refused".into()
        )));
        assert!(!refused_for_good(&HandshakeError::Malformed("{".into())));
    }
}
