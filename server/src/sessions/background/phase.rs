//! One background phase, from the turn's answer to its end (see the module docs of
//! `sessions::background`).

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use agent_client_protocol::v1::schema::{SessionUpdate, ToolCallStatus};
use futures::FutureExt;
use nasiko_acp_client::{
    AcpConnection, ListenEvent, ListenStream, SessionEvent, SessionId, TurnEvent,
};
use nasiko_types::CodingAgentToolCallStatus;
use sqlx::PgPool;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::carried::CarriedSubagents;
use super::control::{self, Asked, EndRequest, Registration, Requests};
use super::cycle::Cycles;
use super::end::{OpenCalls, RootNews, RootWatch};
use super::mode::{Followed, LiveMode};
use super::snapshot::{LaunchedReply, Snapshot};
use super::terminals::{self, KeptTerminal};
use super::{BackgroundEntry, lease_turn_id};
use crate::coding::approval_guard::ApprovalGuard;
use crate::coding::lifecycle::{self, Beat, TurnLease};
use crate::coding::questions::TurnQuestions;
use crate::coding::subagents::SubagentRecorder;
use crate::coding::turn::{BackgroundEnd, CodingTurnEvent, CycleOrigin, OpenTerminals};
use crate::sessions::live::LiveRegistration;
use crate::sessions::model::SessionStore;
use crate::sessions::process::{self, HarnessProcess};
use crate::shutdown::ShutdownSignal;

/// A background phase's hold on its session, taken by the turn that launches it before the turn
/// tells its client it is over: registered where requests reach it, and its lease renamed. A
/// message the client sends at once then finds the phase and takes the session over, rather than
/// being refused as one that came while a turn ran.
pub(crate) struct PhaseClaim {
    registration: Registration,
    requests: Requests,
    /// A `tasks/cancel` the rename took off the row (asked of the turn as it handed over): the
    /// phase stops its subagents as it begins.
    cancel_asked: bool,
}

/// Take the session's lease over for the background phase `task_id`, for the turn holding `lease`:
/// register it (hearing other replicas through `redis`), then rename the lease on the same fence,
/// keeping a cancel the row held. A rename the database misses is made by the phase's first beat.
pub(crate) async fn claim(
    db: &PgPool,
    lease: &TurnLease,
    lease_secs: i64,
    task_id: &str,
    redis: Option<&redis::Client>,
) -> PhaseClaim {
    let (registration, requests) = control::register(&lease.session_id, redis);
    let renamed = lifecycle::heartbeat_as(db, lease, lease_secs, &lease_turn_id(task_id)).await;
    let cancel_asked = match renamed {
        Ok(read) => read.is_some_and(|read| read.cancel_requested),
        Err(e) => {
            tracing::warn!(session_id = %lease.session_id, error = %e, "background: the lease was not renamed for the phase yet");
            false
        }
    };
    PhaseClaim {
        registration,
        requests,
        cancel_asked,
    }
}

impl PhaseClaim {
    /// Have the phase stop its subagents as it begins: a stop its last holder was asked for, and
    /// had not seen through when it let its session go, or a cancel read off the row.
    pub(crate) fn ask_to_stop(&mut self) {
        self.cancel_asked = true;
    }

    /// Whether a message, a suspend or a delete asked for the session already: a phase being taken
    /// up again gives it up to them rather than connect.
    pub(crate) fn asked_to_make_way(&self) -> bool {
        matches!(
            self.requests.end_asked(),
            Some(EndRequest::Yield | EndRequest::Preempt)
        )
    }
}

/// What a harness turn hands the background phase that follows its subagents.
pub(crate) struct BackgroundPhase {
    /// The phase's A2A task id; the lease names it `bg:<task_id>`.
    pub task_id: String,
    pub entry: BackgroundEntry,
    /// The hold the turn took for it.
    pub claim: PhaseClaim,
    /// The turn's own connection, still open.
    pub conn: AcpConnection,
    /// The session the turn was prompted on.
    pub root: SessionId,
    /// Where everything on the connection reports, the turn's driver included; what is sent after
    /// the turn's end goes to the phase's outlet (`outlet::split_at_terminal`).
    pub out_tx: mpsc::UnboundedSender<CodingTurnEvent>,
    pub db: PgPool,
    /// The turn's lease, which the phase takes over on the same fence.
    pub lease: TurnLease,
    pub lease_secs: i64,
    pub heartbeat_secs: u64,
    /// The turn's subagents, kept current from here on.
    pub subagents: SubagentRecorder,
    /// The turn's reply, which keeps them.
    pub launch: LaunchedReply,
    /// The questions the subagents still at work asked and nobody answered yet, with the turn's.
    pub questions: TurnQuestions,
    /// The terminals they hold, with the turn's.
    pub terminals: Option<OpenTerminals>,
    /// The turn's own tool calls it left open: the root is busy until each ends, and its saved
    /// call is given its final status then.
    pub open_calls: OpenCalls,
    /// The turn's place among the live tasks, given up once the lease names the phase.
    pub turn_registration: Option<Arc<LiveRegistration>>,
}

/// Why a background phase ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PhaseEnd {
    /// Every subagent and the root went idle.
    Finished,
    /// Every subagent and the root went idle after it was asked to stop its subagents.
    Stopped,
    /// It listened for `HARNESS_BACKGROUND_MAX_SECS`.
    MaxDuration,
    /// Nothing came from the root or any subagent, and nobody was asked anything, for
    /// `HARNESS_BACKGROUND_IDLE_SECS`.
    Idle,
    /// It was asked to give the session up ([`EndRequest::Yield`]).
    Yielded,
    /// It made way: asked to for a suspend or a delete ([`EndRequest::Preempt`]), or asked to give
    /// the session up while it stopped its subagents. Its subagents were stopped, and it left once
    /// they were idle or its grace ran out.
    Preempted,
    /// The connection closed, or another reader took it over.
    Closed,
    /// The session's lease is gone: it was deleted, suspended or reset, or another replica took
    /// the phase up again (`recovery`).
    LeaseLost,
    /// This replica stops: the phase gave its session up for another replica to take it up again
    /// (`release`). Not an end: the work goes on, and so does the phase, elsewhere.
    Released,
}

impl PhaseEnd {
    /// Why it ended, as its launching reply and its stream say it. One that lost its connection or
    /// its session (a suspend, a delete) was stopped too. `None` for a phase released for another
    /// replica, which has not ended.
    fn reason(self) -> Option<BackgroundEnd> {
        match self {
            Self::Finished => Some(BackgroundEnd::Done),
            Self::MaxDuration => Some(BackgroundEnd::TimedOut),
            Self::Idle => Some(BackgroundEnd::Idle),
            Self::Yielded => Some(BackgroundEnd::HandedOver),
            Self::Stopped | Self::Preempted | Self::Closed | Self::LeaseLost => {
                Some(BackgroundEnd::Stopped)
            }
            Self::Released => None,
        }
    }

    /// Why, for the log.
    fn cause(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::MaxDuration => "max_duration",
            Self::Idle => "idle",
            Self::Yielded => "yielded",
            Self::Preempted => "preempted",
            Self::Closed => "connection_closed",
            Self::LeaseLost => "lease_lost",
            Self::Released => "released",
        }
    }

    /// Whether the phase leaves its subagents at work for the session's next connection, which is
    /// handed their waiting requests and takes up their cards.
    fn leaves_work_on(self) -> bool {
        matches!(
            self,
            Self::Yielded | Self::MaxDuration | Self::Idle | Self::Released
        )
    }
}

/// A phase as it runs.
struct Phase {
    task_id: String,
    /// The turn's connection, until the phase detaches from it.
    conn: Option<AcpConnection>,
    root: SessionId,
    out_tx: mpsc::UnboundedSender<CodingTurnEvent>,
    db: PgPool,
    lease: TurnLease,
    lease_secs: i64,
    heartbeat: Duration,
    max: Duration,
    idle: Duration,
    subagents: SubagentRecorder,
    carried: Option<CarriedSubagents>,
    mode: Option<LiveMode>,
    snapshot: Snapshot,
    questions: TurnQuestions,
    terminals: Option<OpenTerminals>,
    watch: RootWatch,
    /// The tool calls the turn left open: their updates are the turn's calls going on, never a
    /// cycle of the agent's own, and the saved call is given its final status.
    turn_calls: HashSet<String>,
    /// Whether each of `turn_calls` stands for a background task its end ends
    /// (`BackgroundEntry::tasks_from_calls`).
    tasks_from_calls: bool,
    cycles: Cycles,
    /// The harness process the phase runs in, recorded with how it ended.
    process: Option<HarnessProcess>,
    /// What the turn's approval cards were shown with, kept on the cards it leaves open.
    approvals: Option<Arc<ApprovalGuard>>,
    /// The turn's `tasks/cancel`, which stops the phase's subagents if it lands as the turn hands
    /// over.
    turn_cancel: Option<CancellationToken>,
    /// The replica's stop, on which the phase gives its session up for another replica.
    shutdown: Option<ShutdownSignal>,
    /// The strongest wish to end it has acted on.
    asked: Option<EndRequest>,
    /// Whether the phase was asked to stop its subagents.
    stopping: bool,
    /// When a phase asked to give the session up leaves, the root's own cycle closed or not.
    yield_by: Option<Instant>,
    /// When a phase making way (preempted by a suspend or a delete, or asked to give the session up
    /// while it stops its subagents) leaves, its subagents idle or not.
    make_way_by: Option<Instant>,
    /// When a phase asked to stop while no subagent was at work leaves, stopped: once the root's
    /// own work under way (a cycle of its own reporting earlier work, a call of its own) has closed,
    /// or [`YIELD_GRACE`] after the stop. Nothing else it would wait for (a subagent winding down,
    /// the cycle that reports it) will come; its tasks and its turn's open calls hold it no more.
    stop_by: Option<Instant>,
}

/// How long a phase asked to give the session up lets a cycle of the agent's own under way close
/// first, so it is saved whole as the phase's and none of it lands in the new turn's reply; the
/// new message waits that long at most (well within `handover::HANDOVER_MARGIN`).
const YIELD_GRACE: Duration = Duration::from_secs(5);

/// How long a phase preempted by a suspend or a delete gives the agent to wind the subagents it
/// cancelled down, so the reply that launched them records them stopped, before it leaves anyway:
/// the suspend or the delete is waiting, and stops them for good.
const PREEMPT_GRACE: Duration = Duration::from_secs(5);

/// How often a phase that waits to leave looks whether it may.
const LEAVE_CHECK: Duration = Duration::from_millis(250);

impl BackgroundPhase {
    /// Take the session's lease over, listen until the phase ends, then settle what it carried.
    pub(crate) async fn run(self) {
        let BackgroundPhase {
            task_id,
            entry,
            claim,
            conn,
            root,
            out_tx,
            db,
            lease,
            lease_secs,
            heartbeat_secs,
            subagents,
            launch,
            questions,
            terminals,
            open_calls,
            turn_registration,
        } = self;
        // Work this replica does with no request open for it: counted as one in the server's load
        // until the phase has settled (`telemetry::server_load`), and waited for when it stops.
        let _counted = crate::telemetry::server_load::BackgroundWork::start();
        let _running = super::release::Running::start();
        // A wait from now on is bounded by its own cap, not by the turn's end.
        if let Some(deadline) = &entry.deadline {
            deadline.turn_over();
        }
        let PhaseClaim {
            registration: _registration,
            requests,
            cancel_asked,
        } = claim;
        let turn_calls = open_calls.ids().map(str::to_owned).collect();
        let mut watch = RootWatch::new(entry.rule, Instant::now());
        watch.adopt_open_calls(open_calls);
        let mut phase = Phase {
            cycles: Cycles::new(Some(task_id.clone())),
            task_id,
            conn: Some(conn),
            root,
            out_tx,
            db,
            lease,
            lease_secs,
            heartbeat: Duration::from_secs(heartbeat_secs.max(1)),
            max: entry.limits.max,
            idle: entry.limits.idle,
            subagents,
            carried: entry.carried,
            mode: entry.mode,
            snapshot: Snapshot::of(launch),
            questions,
            terminals,
            watch,
            turn_calls,
            tasks_from_calls: entry.tasks_from_calls,
            process: entry.process,
            approvals: entry.approvals,
            turn_cancel: entry.turn_cancel,
            shutdown: entry.shutdown,
            asked: None,
            stopping: false,
            yield_by: None,
            make_way_by: None,
            stop_by: None,
        };
        tracing::info!(session_id = %phase.lease.session_id, task_id = %phase.task_id, "background: the turn's subagents work on; listening");
        if cancel_asked {
            phase.answer_end(EndRequest::Stop);
        }
        let (ended, modes) = match phase.beat().await {
            Beat::Lost => (PhaseEnd::LeaseLost, None),
            Beat::Renewed | Beat::Unreachable => {
                // The lease names the phase now, so the turn is over for `tasks/*` as well.
                drop(turn_registration);
                phase.listen(requests).await
            }
        };
        phase.end(ended, modes).await;
    }
}

impl Phase {
    /// Renew the lease under the phase's name, and act on what the row says: a mode picked since,
    /// a cancel asked for. An unreachable database is not a lost lease: the next beat tries again,
    /// and renames the lease then if this one could not.
    async fn beat(&mut self) -> Beat {
        let (beat, read) = lifecycle::heartbeat_as_retrying(
            &self.db,
            &self.lease,
            self.lease_secs,
            &lease_turn_id(&self.task_id),
            self.heartbeat,
        )
        .await;
        if let Some(read) = read {
            if read.cancel_requested {
                self.answer_end(EndRequest::Stop);
            }
            self.follow_mode(read.desired_mode.as_deref()).await;
        }
        beat
    }

    /// Why the connection closed under the phase, told by its lease, renewed once, fenced: its
    /// harness or shim went (the lease is still the phase's), or another holder took the phase up
    /// again and the shim gave that holder the connection (the lease is not). A phase that cannot
    /// tell is taken to have lost it: it then writes nothing unfenced and says nothing of an end.
    async fn closed_or_displaced(&self) -> PhaseEnd {
        let (beat, _) = lifecycle::heartbeat_as_retrying(
            &self.db,
            &self.lease,
            self.lease_secs,
            &lease_turn_id(&self.task_id),
            self.heartbeat,
        )
        .await;
        match beat {
            Beat::Renewed => PhaseEnd::Closed,
            Beat::Lost | Beat::Unreachable => PhaseEnd::LeaseLost,
        }
    }

    /// Read the connection until the phase ends; then take what is already at it, detach before
    /// anything is awaited (a frame the shim hands the connection after that waits for the next
    /// one instead of being lost), and fold what was taken. Why the phase ended, and the session's
    /// modes as the connection knew them last.
    async fn listen(&mut self, mut requests: Requests) -> (PhaseEnd, Option<serde_json::Value>) {
        let Some(conn) = self.conn.as_ref() else {
            return (PhaseEnd::Closed, None);
        };
        // On the turn's own connection, what waited unread between the turn's answer and now is
        // this phase's as much as what comes later: read alike.
        let mut stream = match conn.listen(self.root.clone()) {
            Ok(stream) => stream,
            Err(e) => {
                tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: could not listen on the turn's connection");
                return (PhaseEnd::Closed, None);
            }
        };
        let ended = self.follow(&mut stream, &mut requests).await;
        let left = what_is_here(&mut stream);
        let modes = self
            .conn
            .as_ref()
            .and_then(|conn| process::modes_now(conn, &self.root));
        drop(stream);
        self.conn = None;
        for event in left {
            self.observe(event).await;
        }
        (ended, modes)
    }

    /// The listen itself: events, beats, caps, requests, until one ends the phase.
    async fn follow(&mut self, stream: &mut ListenStream, requests: &mut Requests) -> PhaseEnd {
        let started = Instant::now();
        let mut last_frame = started;
        let mut beat = tokio::time::interval(self.heartbeat);
        beat.tick().await; // the first tick fires immediately; the lease was just renewed
        self.note_work(started);
        loop {
            // A person being asked is no idleness, nor is a background task still running: the
            // idle cap counts from when neither is.
            let asked = self.someone_asked() || self.tasks_hold();
            if asked {
                last_frame = Instant::now();
            }
            let quiet_at = self.watch.quiet_deadline();
            let write_at = self.snapshot.due_at();
            let turn_cancel = self.turn_cancel.clone();
            let shutdown = self.shutdown.clone();
            let leaving =
                self.yield_by.is_some() || self.make_way_by.is_some() || self.stop_by.is_some();
            tokio::select! {
                // A replica that stops lets its phases go, whatever they were asked, so another
                // replica takes them up again.
                () = stopping(shutdown.as_ref()) => return PhaseEnd::Released,
                event = stream.recv() => match event {
                    Some(ListenEvent::Session(event)) => {
                        last_frame = Instant::now();
                        self.observe(event).await;
                    }
                    Some(ListenEvent::Yielded | ListenEvent::Closed) | None => {
                        return self.closed_or_displaced().await;
                    }
                },
                _ = beat.tick() => {
                    if self.beat().await == Beat::Lost {
                        return PhaseEnd::LeaseLost;
                    }
                }
                () = tokio::time::sleep_until(started + self.max) => return PhaseEnd::MaxDuration,
                () = tokio::time::sleep_until(last_frame + self.idle), if !asked => {
                    return PhaseEnd::Idle;
                }
                () = sleep_until_some(quiet_at), if quiet_at.is_some() => {}
                () = sleep_until_some(write_at), if write_at.is_some() => self.write_replies().await,
                asked = requests.next() => self.answer(asked),
                () = cancelled(turn_cancel.as_ref()), if !self.stopping => {
                    self.answer_end(EndRequest::Stop);
                }
                () = tokio::time::sleep(LEAVE_CHECK), if leaving => {}
            }
            let now = Instant::now();
            self.note_work(now);
            if let Some(left) = self.leaves(now) {
                return left;
            }
            if self.watch.finished(now) {
                return if self.stopping {
                    PhaseEnd::Stopped
                } else {
                    PhaseEnd::Finished
                };
            }
        }
    }

    /// Act on what the phase was asked: stop each subagent named, and end as the strongest wish
    /// to end says, unless one at least as strong was acted on already.
    fn answer(&mut self, asked: Asked) {
        for subagent in asked.stops {
            self.stop_subagent(&subagent);
        }
        // A steer is a running turn's to take; the asker sends its message as a new one instead.
        for steer in asked.steers {
            control::answer_steer(steer.message_id, control::SteerAnswer::NotRunning);
        }
        if let Some(end) = asked.end {
            self.answer_end(end);
        }
    }

    /// End as `end` asks, when it is stronger than what was asked before (`Preempt` ⊃ `Stop` ⊃
    /// `Yield`): a stronger wish takes the place of a weaker one. A message that wants the session
    /// while the phase stops its subagents (a yield and a stop, either first) is not left waiting
    /// for them to wind down: the phase makes way as for a preempt.
    fn answer_end(&mut self, end: EndRequest) {
        let stronger = self.asked.is_none_or(|acted| end > acted);
        if stronger {
            self.asked = Some(end);
        }
        match (end, stronger) {
            (EndRequest::Yield, true) => {
                self.yield_by = Some(Instant::now() + YIELD_GRACE);
            }
            (EndRequest::Yield, false) => self.make_way(),
            (EndRequest::Stop, true) => {
                let handing_over = self.yield_by.take().is_some();
                self.stop();
                if handing_over {
                    self.make_way();
                } else if self.at_work().is_empty() {
                    self.stop_by = Some(Instant::now() + YIELD_GRACE);
                }
            }
            (EndRequest::Preempt, true) => {
                self.yield_by = None;
                self.stop();
                self.make_way();
            }
            (EndRequest::Stop | EndRequest::Preempt, false) => {}
        }
    }

    /// Leave once no subagent is at work, or [`PREEMPT_GRACE`] from the first time asked.
    fn make_way(&mut self) {
        self.make_way_by
            .get_or_insert_with(|| Instant::now() + PREEMPT_GRACE);
    }

    /// How the phase leaves `now`, when it was asked to: a yield, or a stop with no subagent at
    /// work, once the root is not in the middle of work of its own (a cycle of its own open, a tool
    /// call, a person asked), or its grace ran out; making way once no subagent is at work, or its
    /// grace ran out.
    fn leaves(&self, now: Instant) -> Option<PhaseEnd> {
        if let Some(by) = self.stop_by
            && (now >= by || !self.watch.root_at_work(now))
        {
            return Some(PhaseEnd::Stopped);
        }
        if let Some(by) = self.yield_by
            && (now >= by || !self.watch.root_at_work(now))
        {
            return Some(PhaseEnd::Yielded);
        }
        if let Some(by) = self.make_way_by
            && (now >= by || self.at_work().is_empty())
        {
            return Some(PhaseEnd::Preempted);
        }
        None
    }

    /// The subagents at work: the turn's own and the carried ones.
    fn at_work(&self) -> HashSet<String> {
        let mut at_work = self.subagents.at_work();
        if let Some(carried) = &self.carried {
            at_work.extend(carried.at_work());
        }
        at_work
    }

    /// Whether a person is being asked something: a question waits, or a subagent says it waits on
    /// one.
    fn someone_asked(&self) -> bool {
        self.questions.any_waiting()
            || self.subagents.any_asking()
            || self
                .carried
                .as_ref()
                .is_some_and(CarriedSubagents::any_asking)
    }

    /// Whether a background task (the turn's own or a carried one) runs and holds the phase open:
    /// never once the phase was asked to stop, which stops its subagents, not the agent's tasks.
    fn tasks_hold(&self) -> bool {
        let running = self.subagents.tasks_running()
            || self
                .carried
                .as_ref()
                .is_some_and(CarriedSubagents::tasks_running);
        running && !self.stopping
    }

    /// Tell the root's watch who works (a running background task counts as a subagent at work)
    /// and whether the root waits for a person.
    fn note_work(&mut self, now: Instant) {
        let at_work = !self.at_work().is_empty() || self.tasks_hold();
        self.watch.note_subagents(at_work, now);
        self.watch
            .note_root_asking(self.questions.is_waiting_on(&self.root.0));
    }

    /// Fold one event into the phase and send it on.
    async fn observe(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::Subagent { session_id, update } => {
                self.fold_news(Some(&session_id.0), &update);
                let _ = self.out_tx.send(CodingTurnEvent::Subagent {
                    session_id: session_id.0.to_string(),
                    update,
                });
            }
            SessionEvent::AsyncTask(task) => {
                let parent = (task.session_id != self.root).then(|| task.session_id.0.to_string());
                let changed = match self
                    .carried
                    .as_mut()
                    .filter(|carried| carried.is_task_news(&task.update))
                {
                    Some(carried) => carried.observe_task(&task.update),
                    None => self.subagents.observe_task(parent.as_deref(), &task.update),
                };
                if changed {
                    self.snapshot.changed();
                }
                let _ = self.out_tx.send(CodingTurnEvent::Task {
                    parent,
                    update: task.update,
                });
            }
            SessionEvent::Root(event) => self.observe_root(event).await,
        }
    }

    /// A tool call the turn left open ended, as `update` says: its saved call gets the status.
    /// A call an earlier turn left open, which a carried task stands for, ended too: that task's
    /// end goes to its reply. Either task's end is streamed.
    fn note_call_end(&mut self, update: &SessionUpdate) {
        let SessionUpdate::ToolCallUpdate(change) = update else {
            return;
        };
        if !self.turn_calls.contains(change.tool_call_id.0.as_ref()) {
            if let Some(ended) = self.carried.as_mut().and_then(|c| c.call_ended(update)) {
                self.snapshot.changed();
                self.send_task_end(ended);
            }
            return;
        }
        let status = match change.fields.status {
            Some(ToolCallStatus::Completed) => CodingAgentToolCallStatus::Succeeded,
            Some(ToolCallStatus::Failed) => CodingAgentToolCallStatus::Failed,
            _ => return,
        };
        self.snapshot.call_ended(&change.tool_call_id.0, status);
        if let Some(ended) =
            crate::coding::tasks::call_end(change).filter(|_| self.tasks_from_calls)
        {
            if self.subagents.observe_task(None, &ended) {
                self.snapshot.changed();
            }
            self.send_task_end(ended);
        }
    }

    /// Stream the end of a task a call stood for.
    fn send_task_end(&self, ended: nasiko_acp_client::AsyncTaskUpdate) {
        let _ = self.out_tx.send(CodingTurnEvent::Task {
            parent: None,
            update: ended,
        });
    }

    /// Whether `update` is of a tool call the turn left open.
    fn of_a_turn_call(&self, update: &SessionUpdate) -> bool {
        match update {
            SessionUpdate::ToolCallUpdate(change) => {
                self.turn_calls.contains(change.tool_call_id.0.as_ref())
            }
            _ => false,
        }
    }

    /// What `update` says of a subagent, kept by the reply it belongs to: the carried ones' by the
    /// replies that launched them, the rest by this phase's.
    fn fold_news(&mut self, transcript: Option<&str>, update: &SessionUpdate) {
        let changed = match self
            .carried
            .as_mut()
            .filter(|carried| carried.is_news(transcript, update))
        {
            Some(carried) => carried.observe(transcript, update),
            None => self.subagents.observe(transcript, update),
        };
        if changed {
            self.snapshot.changed();
        }
    }

    /// The root's activity: news of its subagents, and the agent's own cycles, shown as a turn's
    /// activity is (the update that opens a cycle marked so) and saved as messages of their own.
    async fn observe_root(&mut self, event: TurnEvent) {
        let mut opened = None;
        let mut turn_call = false;
        if let TurnEvent::Update(update) = &event {
            self.fold_news(None, update);
            self.note_call_end(update);
            turn_call = self.of_a_turn_call(update);
            if !turn_call {
                opened = self.cycles.observe(update);
            }
            match self.watch.root(update, Instant::now()) {
                RootNews::CycleClosed(origin) => {
                    self.save_cycle(CycleOrigin::Harness(origin)).await;
                }
                RootNews::Idle => self.save_cycle(CycleOrigin::Unnamed).await,
                RootNews::Busy | RootNews::Other => {}
            }
        }
        if let TurnEvent::CommandsAvailable { commands } = &event {
            let listed = crate::coding::commands::from_agent(commands.clone());
            crate::coding::commands::record(&self.db, &self.lease, &listed).await;
        }
        let out = match (opened, event) {
            (_, TurnEvent::Update(update)) if turn_call => match *update {
                SessionUpdate::ToolCallUpdate(change) => {
                    CodingTurnEvent::TurnCall(Box::new(change))
                }
                other => CodingTurnEvent::Turn(TurnEvent::Update(Box::new(other))),
            },
            (Some(cycle), TurnEvent::Update(update)) => {
                CodingTurnEvent::CycleOpened { cycle, update }
            }
            (_, event) => CodingTurnEvent::Turn(event),
        };
        let _ = self.out_tx.send(out);
    }

    /// Save the root's open cycle, if any, as a message of its own, while the phase holds the
    /// session, and say what it was saved as.
    async fn save_cycle(&mut self, origin: CycleOrigin) {
        let Some(cycle_id) = self.cycles.open_id().map(str::to_owned) else {
            return;
        };
        let Some(cycle) = self.cycles.close(origin.clone()) else {
            return;
        };
        let message_id = cycle.persist_holding(&self.db, &self.lease).await;
        let _ = self.out_tx.send(CodingTurnEvent::CycleSaved {
            cycle_id,
            origin,
            message_id,
        });
    }

    /// Rewrite the replies that keep the phase's subagents: its launching reply, and those of the
    /// carried ones.
    async fn write_replies(&mut self) {
        self.snapshot
            .write(&self.db, &self.lease, &self.subagents)
            .await;
        if let Some(carried) = self.carried.as_mut() {
            carried.write(&self.db, &self.lease).await;
        }
    }

    /// Put the mode the session's user picked in force, when it changed (`mode`).
    async fn follow_mode(&mut self, pick: Option<&str>) {
        let (Some(mode), Some(conn)) = (self.mode.as_mut(), self.conn.as_ref()) else {
            return;
        };
        let Some(Followed { resolved, applied }) = mode.follow(pick, conn, &self.root).await else {
            return;
        };
        tracing::info!(session_id = %self.lease.session_id, mode = %resolved.effective, "background: the session's mode changed; applied to the work in progress");
        let store = SessionStore::new(self.db.clone());
        // The MCP gateway holds the agent's calls to the mode the session runs in now.
        if let Err(e) = store
            .set_turn_mode_fenced(&self.lease, resolved.effective)
            .await
        {
            tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: the gateway's mode was not updated");
        }
        if let Some(modes) = applied.modes.as_ref() {
            let current = applied
                .agent_mode_id
                .as_deref()
                .or(modes.current.as_deref());
            let stored = crate::sessions::modes::stored_modes_json(modes);
            if let Err(e) = store
                .record_agent_modes_fenced(&self.lease, current, &stored)
                .await
            {
                tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: the agent's modes were not recorded");
            }
        }
        let event = crate::sessions::turn::applied_event(&resolved, &applied);
        let _ = self.out_tx.send(CodingTurnEvent::Mode(event));
    }

    /// [`EndRequest::Stop`], or a cancel of the turn or the phase: ask the agent to stop every
    /// subagent still at work. The phase then ends as any phase does, once they and the root are
    /// idle, and records that it was stopped.
    fn stop(&mut self) {
        self.stopping = true;
        // What the turn left open (a Codex command) holds a stopped phase no more than its tasks do.
        self.watch.forget_calls(&self.turn_calls);
        for subagent in self.at_work() {
            self.cancel(&subagent);
        }
    }

    /// Stop the subagent `subagent` alone, when it is at work.
    fn stop_subagent(&mut self, subagent: &str) {
        if self.at_work().contains(subagent) {
            self.cancel(subagent);
        }
    }

    /// Send `session/cancel` naming `subagent`.
    fn cancel(&self, subagent: &str) {
        let Some(conn) = self.conn.as_ref() else {
            return;
        };
        if let Err(e) = conn.cancel_session(SessionId::new(subagent)) {
            tracing::warn!(session_id = %self.lease.session_id, %subagent, error = %e, "background: could not cancel a subagent");
        }
    }

    /// Settle the phase, detached already: save what the root left open, close the questions
    /// (but those of subagents it leaves at work, which the next connection takes up) and release
    /// the terminals no subagent still at work holds, rewrite the replies with how the subagents
    /// stand and how the phase ended (the terminals it left to them and the harness process
    /// included, for whoever takes the session over), record the session's modes, give the
    /// session up, and end the phase's stream saying why. Every write is fenced on the lease: a
    /// phase that lost the session writes nothing, closes no question and releases no terminal,
    /// which are whoever holds the session now's. A phase released for another replica, or one
    /// another holder took up again, has not ended: nothing says so, and its stream ends with no
    /// terminal frame, for its followers to read on where it goes on.
    async fn end(mut self, ended: PhaseEnd, modes: Option<serde_json::Value>) {
        self.save_cycle(CycleOrigin::Unnamed).await;
        let still_at_work = self.at_work();
        // A phase that lost the session leaves its questions to whoever has it now.
        if ended != PhaseEnd::LeaseLost {
            self.settle_questions(ended, &still_at_work).await;
        }
        let Phase {
            db,
            lease,
            terminals,
            task_id,
            subagents,
            mut carried,
            mut snapshot,
            process,
            out_tx,
            stopping,
            ..
        } = self;
        let kept = settle_terminals(terminals.as_ref(), ended, &still_at_work).await;
        let settling = Settling {
            db: &db,
            lease: &lease,
            task_id: &task_id,
            process: process.as_ref(),
            stopping,
        };
        let reason = settling
            .record(&mut snapshot, &subagents, ended, &kept)
            .await;
        if let Some(carried) = carried.as_mut() {
            carried.write(&db, &lease).await;
        }
        if let Some(modes) = modes {
            process::record_modes(&db, &lease, &modes).await;
        }
        settling.give_session_up(ended).await;
        // Last, once the session is given up: a client that reads the phase's end and asks after
        // the task at once finds it over.
        let _ = out_tx.send(match reason {
            Some(reason) => CodingTurnEvent::BackgroundEnded { reason },
            None => CodingTurnEvent::BackgroundReleased,
        });
        tracing::info!(
            session_id = %lease.session_id, %task_id,
            reason = reason.map_or("released", BackgroundEnd::as_str), cause = ended.cause(),
            still_at_work = still_at_work.len(), kept_terminals = kept.len(), "background: phase ended"
        );
    }

    /// Close the questions the phase carried: their answers can no longer reach the agent on this
    /// connection. A phase that leaves subagents at work leaves their cards open instead, with what
    /// their calls' files held, for the next connection, which the shim hands their requests.
    async fn settle_questions(&self, ended: PhaseEnd, still_at_work: &HashSet<String>) {
        let closed = if ended.leaves_work_on() {
            // A phase let go for another replica leaves the root's cards too: its cycle under way
            // goes on there, and the shim hands the root's waiting requests to that connection.
            let mut keeping = still_at_work.clone();
            if ended == PhaseEnd::Released {
                keeping.insert(self.root.0.to_string());
            }
            let left_open = self.questions.asked_on(&keeping);
            crate::coding::carried_cards::keep_for_the_next_connection(
                &self.db,
                self.approvals.as_deref(),
                &left_open,
            )
            .await;
            self.questions.close_open_except(&self.db, &keeping).await
        } else {
            self.questions.close_open(&self.db).await
        };
        if let Err(e) = closed {
            tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: could not close the questions left open");
        }
    }
}

/// What recording a phase's end, and giving its session up, needs.
struct Settling<'a> {
    db: &'a PgPool,
    lease: &'a TurnLease,
    task_id: &'a str,
    /// The harness process the phase ran in.
    process: Option<&'a HarnessProcess>,
    /// Whether it was stopping its subagents: a phase released for another replica leaves that for
    /// the one that takes it up again to see through.
    stopping: bool,
}

impl Settling<'_> {
    /// Record on the launching reply how the phase ended (`ended`, with the terminals `kept` for
    /// its subagents still at work) and its subagents as they stand: why it ended, as its stream
    /// says it. `None` for a phase that has not ended: released for another replica (which records
    /// what it left, but no end), or lost while its session is still named for it, another holder
    /// having taken it up again or about to (which writes nothing: the phase is theirs now), or
    /// when that cannot be told.
    async fn record(
        &self,
        snapshot: &mut Snapshot,
        subagents: &SubagentRecorder,
        ended: PhaseEnd,
        kept: &[KeptTerminal],
    ) -> Option<BackgroundEnd> {
        let Some(reason) = ended.reason() else {
            let mut left = super::release::released_record(kept, self.process);
            if self.stopping {
                left[super::release::STOP_ASKED] = true.into();
            }
            snapshot
                .write_released(self.db, self.lease, subagents, &left)
                .await;
            return None;
        };
        let record = ended_record(reason, kept, self.process);
        if ended != PhaseEnd::LeaseLost {
            snapshot
                .write_end(self.db, self.lease, subagents, &record)
                .await;
            return Some(reason);
        }
        let (session_id, task_id) = (&self.lease.session_id, self.task_id);
        match super::recovery::still_named_for(self.db, session_id, task_id).await {
            Ok(false) => {}
            Ok(true) => {
                tracing::info!(%session_id, %task_id, "background: another holder has the phase now; letting go without a word");
                return None;
            }
            Err(e) => {
                tracing::warn!(%session_id, %task_id, error = %e, "background: could not tell whether another holder has the phase; letting go without a word");
                return None;
            }
        }
        // Its stream says it ended; its launching reply says so too, for `tasks/get`.
        snapshot.record_lost_end(self.db, &record).await;
        Some(reason)
    }

    /// Give the session up as `ended` calls for: released still named for the phase, for another
    /// replica to take it up again; not at all once the lease is lost; else released.
    async fn give_session_up(&self, ended: PhaseEnd) {
        let given_up = match ended {
            PhaseEnd::LeaseLost => return,
            PhaseEnd::Released => lifecycle::release_named(self.db, self.lease).await,
            _ => lifecycle::release_turn(self.db, self.lease).await,
        };
        if let Err(e) = given_up {
            tracing::warn!(session_id = %self.lease.session_id, error = %e, "background: the session was not given up; its lease will lapse");
        }
    }
}

/// What is already at the connection when the phase is over (the agent's last notices, such as
/// Claude Code's title after its cycle), taken without waiting, to be kept rather than handed to
/// nobody.
fn what_is_here(stream: &mut ListenStream) -> Vec<SessionEvent> {
    let mut here = Vec::new();
    while let Some(Some(ListenEvent::Session(event))) = stream.recv().now_or_never() {
        here.push(event);
    }
    here
}

/// What the launching reply records of how its phase ended (`background_ended`): why, when, the
/// harness process it ran in, and the terminals left to the subagents still at work, each with the
/// subagent that opened it.
fn ended_record(
    reason: BackgroundEnd,
    kept_terminals: &[KeptTerminal],
    process: Option<&HarnessProcess>,
) -> serde_json::Value {
    let mut ended = serde_json::json!({ "reason": reason.as_str(), "at": chrono::Utc::now() });
    if !kept_terminals.is_empty() {
        ended["terminals"] = terminals::record(kept_terminals);
    }
    if let Some(process) = process {
        ended["process"] = serde_json::json!(process);
    }
    ended
}

/// Settle the terminals the phase holds as `ended` calls for, and return those left open, each
/// with the session that opened it. A phase that ended releases those of the root and of finished
/// subagents, keeping a subagent's still at work, whose command is its own and goes on. One
/// released for another replica keeps every one, the root's included: its work, the root's own
/// cycle under way among it, goes on there. One that lost the session touches none: they are
/// whoever holds the session now's.
async fn settle_terminals(
    terminals: Option<&OpenTerminals>,
    ended: PhaseEnd,
    still_at_work: &HashSet<String>,
) -> Vec<KeptTerminal> {
    let Some(open) = terminals else {
        return Vec::new();
    };
    if !matches!(ended, PhaseEnd::Released | PhaseEnd::LeaseLost) {
        open.terminals
            .release_all_except(open.commands.as_ref(), still_at_work)
            .await;
    }
    open.terminals
        .open()
        .into_iter()
        .map(|(id, session)| KeptTerminal { id, session })
        .collect()
}

/// Sleep until `at`; never wakes for `None` (the caller's `select!` guard keeps it from running).
async fn sleep_until_some(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Wait for `token` to fire; never wakes without one.
async fn cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(token) => token.cancelled().await,
        None => std::future::pending().await,
    }
}

/// Wait for the replica to stop; never wakes without a signal to hear it on.
async fn stopping(shutdown: Option<&ShutdownSignal>) {
    match shutdown {
        Some(shutdown) => shutdown.cancelled().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_end_is_recorded_in_the_words_clients_read() {
        let said = |end: PhaseEnd| end.reason().map(BackgroundEnd::as_str);
        assert_eq!(said(PhaseEnd::Finished), Some("done"));
        assert_eq!(said(PhaseEnd::Stopped), Some("stopped"));
        assert_eq!(said(PhaseEnd::MaxDuration), Some("timed_out"));
        assert_eq!(said(PhaseEnd::Idle), Some("idle"));
        assert_eq!(said(PhaseEnd::Yielded), Some("handed_over"));
        assert_eq!(said(PhaseEnd::Preempted), Some("stopped"));
        assert_eq!(said(PhaseEnd::Closed), Some("stopped"));
        assert_eq!(said(PhaseEnd::LeaseLost), Some("stopped"));
        assert_eq!(
            said(PhaseEnd::Released),
            None,
            "a phase released for another replica has not ended"
        );
        assert!(
            PhaseEnd::Released.leaves_work_on(),
            "its cards wait for the next connection"
        );
    }

    #[test]
    fn the_terminals_left_to_working_subagents_are_recorded() {
        let kept = KeptTerminal {
            id: "term_2".to_owned(),
            session: "child".to_owned(),
        };
        let process = HarnessProcess {
            boot_id: "boot".to_owned(),
            child_generation: 2,
        };
        let ended = ended_record(BackgroundEnd::TimedOut, &[kept], Some(&process));
        assert_eq!(ended["process"]["child_generation"], 2);
        assert_eq!(ended["reason"], "timed_out");
        assert_eq!(
            ended["terminals"],
            serde_json::json!([{ "id": "term_2", "session": "child" }])
        );
        assert!(
            ended_record(BackgroundEnd::Done, &[], None)
                .get("terminals")
                .is_none()
        );
    }
}
