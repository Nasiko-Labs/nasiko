//! A harness turn's background phase: its subagents working on after the prompt was answered.
//!
//! Claude Code runs its subagents in the background by default, and Codex's `spawn_agent` children
//! run on past their turn too: the agent answers the prompt while a subagent still works, and goes
//! on sending that subagent's updates, its permission requests, and (Claude Code) cycles of its own
//! on the root session when a subagent ends, on the same connection, with no prompt in flight. The
//! fixtures `tests/fixtures/adapter_captures/{claude-code,codex}/subagents/` record it.
//!
//! When a harness turn's prompt is answered while any of its subagents is `running` or
//! `requires_action`, the turn ends for its client as any turn does (its reply saved, its terminal
//! `completed` frame naming the phase in `metadata.background_task_id`), and its driver keeps the
//! same connection and listens on it ([`BackgroundPhase`]):
//!
//! - **The lease.** The session's lease is renamed `bg:<task id>` ([`lease_turn_id`]) on the same
//!   fence, before the turn's client hears the turn is over ([`claim`]), so the writes fenced on it
//!   (the pending-approval pointer, the heartbeat) stay valid,
//!   and renewed every heartbeat, which also reads the session's picked mode and takes a pending
//!   cancel. A live lease keeps the session from the idle reaper and the room-making eviction.
//! - **Handover** ([`handover`]): a new message takes the session over (the phase yields: it
//!   detaches without answering what waits, and its subagents go on under the new turn, which
//!   adopts them and their terminals); a manual suspend or delete preempts it (the phase stops its
//!   subagents and makes way). Asked in process or through Redis ([`ask_to_end`]), waited for a
//!   bounded time.
//! - **Restarts** ([`restarts`]): while background work runs in the sandbox, nothing that would stop
//!   it or restart its harness does (a token renewal, a posture change, a new configuration).
//! - **The end** ([`end`]): every known subagent idle and the root idle, by the harness's own
//!   word where it has one, else after its quiet window; never while a root tool call is open or
//!   the root waits for a person.
//! - **The mode** ([`mode`]): the session's current mode, applied as it changes.
//! - **The agent's own cycles** ([`cycle`]): what the root does with no prompt is shown and held to
//!   the session's mode as a turn's own is (the connection keeps the turn's permission gate), and
//!   saved as an assistant message of its own.
//! - **The launching reply** ([`snapshot`]): its `subagents` are rewritten as they change, at most
//!   every few seconds, and when the phase ends, which it also records there.
//! - **What it left open**: the questions and terminals of subagents still at work were carried
//!   over from the turn; the phase closes the questions when it ends (but, when it leaves subagents
//!   at work, theirs: the next connection takes their cards up, `coding::carried_cards`), and
//!   releases the terminals of every session but a subagent still at work, recording those it
//!   left. Every write it makes is fenced on the lease.
//! - **Caps**: `HARNESS_BACKGROUND_MAX_SECS` (`0`: no phase at all) and
//!   `HARNESS_BACKGROUND_IDLE_SECS` (not counted while a person is asked). At one the phase stops
//!   listening, detaches and releases the lease; the subagents go on.
//! - **A replica that stops** ([`release`]): on SIGTERM each phase it runs stops listening,
//!   detaches as for a handover, records nothing as ended (the work goes on) and gives the session
//!   up still named for the phase, so another replica's reaper takes it up again within one reaper
//!   interval ([`recovery`], `sessions::reattach`): listening only, on the same task id, its
//!   stream numbered on. A phase whose replica died is taken up the same way once its lease lapses.
//!
//! What arrived while no client was attached reaches the next turn's connection first; [`backlog`]
//! reads it before that turn's prompt, so none of it lands in the new reply. Subagents an earlier
//! turn left at work are adopted by that connection, when it reaches the harness process they live
//! in, and belong to the reply that launched them; those of a process that is gone are written
//! ended, `lost` ([`carried`]).
//!
//! **Live delivery**: the phase is an A2A task of its own, its id the turn's `background_task_id`.
//! Its events go out through one [`BackgroundOutlet`], as the same coding frames a turn streams,
//! numbered from 1, published like a turn's (`sessions::live`), so `tasks/resubscribe` on that id
//! follows it from any replica. The first frame of each cycle of the agent's own carries
//! `metadata.background_cycle = {cycle_id, origin, started_at}` (`origin` is `null` there: the
//! harness names it only as the cycle closes), and once the cycle is saved a frame carries
//! `metadata.background_cycle_ended = {cycle_id, message_id, origin}`; the stream ends with a
//! `completed` frame whose `metadata.background_ended = {reason}`, or, for a phase let go for
//! another replica to take up again, with no terminal frame, the phase taken up again numbering on
//! under the same id. `tasks/get` and `tasks/cancel`
//! know the phase too (`sessions::tasks`), and the session's view names it while it runs
//! ([`status`]). A background phase can be ended on request ([`request_end`], or [`ask_to_end`]
//! from any replica), and one subagent stopped ([`PhaseRequest::StopSubagent`]), which reaches a
//! turn's subagent the same way ([`TurnRequests`]), as a steer of the turn does
//! ([`PhaseRequest::Steer`]).
//!
//! Everything here works on the session's sandbox handle and its shim's connection alone, so any
//! sandbox provider can run it. No migration: the lease and the launching reply's metadata carry
//! what a phase is.

mod backlog;
mod carried;
mod control;
mod cycle;
pub(crate) mod end;
mod handover;
mod mode;
mod outlet;
mod phase;
pub(crate) mod recovery;
mod release;
mod restarts;
mod snapshot;
pub(crate) mod status;
mod terminals;

#[cfg(test)]
mod phase_tests;

use std::collections::HashSet;
use std::time::Duration;

use agent_client_protocol::v1::schema::SessionUpdate;
use tokio_util::sync::CancellationToken;

pub(crate) use backlog::{
    Backlog, adopt_carried_subagents, confirm_carried, drain_backlog, find_carried_subagents,
};
pub(crate) use carried::CarriedSubagents;
pub(crate) use control::{Asked, SteerWait, TurnRequests, answer_steer};
pub use control::{
    Delivery, EndRequest, PhaseRequest, STEER_ANSWER_WAIT, Steer, SteerAnswer, ask, ask_to_end,
    held_here, publish, record_steer_refusal, request, request_end, requests_channel,
    steer_refusal,
};
pub(crate) use handover::{ask_to_preempt_all, preempt, take_over};
pub(crate) use mode::LiveMode;
pub(crate) use outlet::{BackgroundOutlet, PhaseStream, split_at_terminal};
pub(crate) use phase::{BackgroundPhase, PhaseClaim, claim};
pub use release::{RELEASE_WAIT, release_wait, wait_for_release};
pub(crate) use restarts::{SandboxRestarts, refuses_approvals_on, refuses_tightening};
pub use restarts::{TIGHTENING_REFUSED, is_running};
pub(crate) use snapshot::LaunchedReply;
pub(crate) use terminals::{adopt_kept_terminals, adopt_terminals_left_in};

use crate::coding::permission::TurnDeadline;
use crate::coding::subagents::SubagentRecorder;
use crate::sessions::model::SessionRow;
use cycle::Cycles;
pub(crate) use end::OpenCalls;
use end::RootRule;

/// What an `active_turn_id` held by a background phase begins with. No A2A task id does, and a
/// sandbox start's is `start:` (`sessions::start`). A phase given up for another replica to take
/// up again keeps its session so named, with no holder (`recovery`).
pub(crate) const LEASE_PREFIX: &str = "bg:";

/// The `active_turn_id` a background phase holds the session's lease under.
pub(crate) fn lease_turn_id(task_id: &str) -> String {
    format!("{LEASE_PREFIX}{task_id}")
}

/// Whether `active_turn_id` names a background phase.
pub(crate) fn is_background_turn_id(active_turn_id: &str) -> bool {
    active_turn_id.starts_with(LEASE_PREFIX)
}

/// The task id of the background phase `active_turn_id` names, if it names one.
pub(crate) fn task_of_turn_id(active_turn_id: &str) -> Option<&str> {
    active_turn_id.strip_prefix(LEASE_PREFIX)
}

/// Whether a background phase, not a turn or a start, holds the session's lease.
pub fn is_background(row: &SessionRow) -> bool {
    row.turn_owner.is_some()
        && row
            .active_turn_id
            .as_deref()
            .is_some_and(is_background_turn_id)
}

/// How long a background phase may listen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BackgroundLimits {
    /// `HARNESS_BACKGROUND_MAX_SECS`; zero turns background phases off.
    pub max: Duration,
    /// `HARNESS_BACKGROUND_IDLE_SECS`: no frame from the root or any subagent for this long, and
    /// nobody asked anything.
    pub idle: Duration,
}

impl BackgroundLimits {
    pub(crate) fn from_config(limits: &nasiko_config::HarnessRunLimits) -> Self {
        Self {
            max: Duration::from_secs(limits.background_max_secs),
            idle: Duration::from_secs(limits.background_idle_secs),
        }
    }
}

/// What a harness turn's driver needs to carry its connection into a background phase, and to keep
/// out of the turn's reply what is not the turn's: what the agent did on its own before the turn,
/// and the news of subagents earlier turns launched.
pub(crate) struct BackgroundEntry {
    pub limits: BackgroundLimits,
    /// How the harness says its root session is idle.
    pub rule: RootRule,
    /// The root's own work the turn's stream held from before the turn (`Arrival::Held`).
    backlog: Cycles,
    /// Subagents earlier turns launched that may still be at work.
    pub carried: Option<CarriedSubagents>,
    /// How the phase follows the session's mode; `None` keeps the turn's.
    pub mode: Option<LiveMode>,
    /// The turn's end as its approval cards show it, marked over when a phase takes over.
    pub deadline: Option<TurnDeadline>,
    /// Fired by `tasks/cancel` on the turn: a cancel that lands as the turn hands over stops the
    /// phase's subagents.
    pub turn_cancel: Option<CancellationToken>,
    /// Where requests from other replicas to end the phase arrive (`control`); `None` hears only
    /// this process's.
    pub redis: Option<redis::Client>,
    /// The harness process the turn runs in: where its subagents live, recorded on the launching
    /// reply (`carried`).
    pub process: Option<crate::sessions::process::HarnessProcess>,
    /// What the turn's approval cards were shown with, kept on the cards a phase leaves open for
    /// the next connection (`coding::carried_cards`).
    pub approvals: Option<std::sync::Arc<crate::coding::approval_guard::ApprovalGuard>>,
    /// The replica's stop (`ShutdownSignal`): once it fires, the phase gives its session up for
    /// another replica to take it up again ([`release`]). `None` never stops it so.
    pub shutdown: Option<crate::shutdown::ShutdownSignal>,
    /// Whether a root tool call the turn leaves open is work the phase follows: Codex reports a
    /// command it leaves running as a background task only after the prompt is answered, its call
    /// open until the command exits (`codex/async_tasks/background_terminals.json`).
    follows_open_calls: bool,
    /// Whether each call it follows stands for a background task: its harness was not asked for
    /// its tasks (`client_methods::reports_async_tasks`), so a command left running shows only as
    /// its open call (`coding::tasks::of_open_call`).
    tasks_from_calls: bool,
}

impl BackgroundEntry {
    /// The entry of a turn of `harness_id` under `limits`, with nothing carried and the turn's mode
    /// kept.
    pub(crate) fn for_harness(limits: &nasiko_config::HarnessRunLimits, harness_id: &str) -> Self {
        Self {
            limits: BackgroundLimits::from_config(limits),
            rule: RootRule::for_harness(harness_id),
            backlog: Cycles::new(None),
            carried: None,
            mode: None,
            deadline: None,
            turn_cancel: None,
            redis: None,
            process: None,
            approvals: None,
            shutdown: None,
            follows_open_calls: matches!(
                crate::coding::proxy::CodingAgentKind::from_harness_id(harness_id),
                Ok(crate::coding::proxy::CodingAgentKind::Codex)
            ),
            tasks_from_calls: false,
        }
        .asked_for_tasks(crate::coding::client_methods::reports_async_tasks(
            harness_id,
        ))
    }

    /// This entry for a connection that did (`asked`) or did not ask its agent for its tasks: one
    /// that did is told of them, and no call it follows stands for one.
    pub(crate) fn asked_for_tasks(mut self, asked: bool) -> Self {
        self.tasks_from_calls = self.follows_open_calls && !asked;
        self
    }

    /// At the answer of a turn handed to a phase: record, in `subagents`, the task each of its own
    /// calls still `open` stands for, when they stand for tasks (oldest first); the tasks as
    /// recorded.
    pub(crate) fn tasks_of_open_calls(
        &self,
        subagents: &mut SubagentRecorder,
        open: &OpenCalls,
    ) -> Vec<crate::coding::tasks::KeptTask> {
        if !self.tasks_from_calls {
            return Vec::new();
        }
        let mut calls: Vec<_> = open.calls().collect();
        calls.sort_by(|(a_id, a), (b_id, b)| (a.started_at, a_id).cmp(&(b.started_at, b_id)));
        calls
            .into_iter()
            .filter_map(|(id, call)| {
                subagents.task_of_open_call(id, call.title.as_deref(), call.started_at)
            })
            .collect()
    }

    /// When `update` ends a call a carried task stands for, that task's end, folded into its
    /// reply.
    pub(crate) fn carried_call_end(
        &mut self,
        update: &SessionUpdate,
    ) -> Option<nasiko_acp_client::AsyncTaskUpdate> {
        self.carried.as_mut()?.call_ended(update)
    }

    /// Keep a root update the turn's stream held from before the turn: the agent's own work, never
    /// the turn's.
    pub(crate) fn hold(&mut self, update: &SessionUpdate) {
        self.backlog.observe(update);
    }

    /// What the agent did on its own before the turn, as a message of its own; `None` when it did
    /// nothing.
    pub(crate) fn take_backlog(&mut self) -> Option<crate::coding::turn::TurnReply> {
        self.backlog
            .close(crate::coding::turn::CycleOrigin::Backlog)
    }

    /// Fold `update` (from `transcript`, `None` for the root) into the carried subagents when it is
    /// their news, which then is not the turn's. Whether it was.
    pub(crate) fn carried_news(
        &mut self,
        transcript: Option<&str>,
        update: &SessionUpdate,
    ) -> bool {
        let Some(carried) = self
            .carried
            .as_mut()
            .filter(|carried| carried.is_news(transcript, update))
        else {
            return false;
        };
        carried.observe(transcript, update);
        true
    }

    /// Fold a background task update into the carried replies when it is news of one of their
    /// tasks, which then is not the turn's. Whether it was.
    pub(crate) fn carried_task_news(
        &mut self,
        update: &nasiko_acp_client::AsyncTaskUpdate,
    ) -> bool {
        let Some(carried) = self
            .carried
            .as_mut()
            .filter(|carried| carried.is_task_news(update))
        else {
            return false;
        };
        carried.observe_task(update);
        true
    }

    /// Of the root calls a turn left `open`, those the phase that follows it waits for: all of them
    /// for a harness whose work goes on in them (Codex), none for another, whose open call is no
    /// work the phase could see end.
    pub(crate) fn followed_calls(&self, open: OpenCalls) -> OpenCalls {
        if self.follows_open_calls {
            open
        } else {
            OpenCalls::default()
        }
    }

    /// Whether a background task runs: one the turn started, or a carried one.
    pub(crate) fn tasks_running(&self, subagents: &SubagentRecorder) -> bool {
        subagents.tasks_running()
            || self
                .carried
                .as_ref()
                .is_some_and(CarriedSubagents::tasks_running)
    }

    /// The subagents at work: the turn's own and the carried ones.
    pub(crate) fn at_work(&self, subagents: &SubagentRecorder) -> HashSet<String> {
        let mut at_work = subagents.at_work();
        if let Some(carried) = &self.carried {
            at_work.extend(carried.at_work());
        }
        at_work
    }

    /// What the stream of the phase that follows the turn starts from: the turn's subagents and
    /// the carried ones as known, and whose call each question carried into the phase was asked
    /// for, so what the phase says of them goes on from what the turn said.
    pub(crate) fn stream_seed(
        &self,
        subagents: &SubagentRecorder,
        questions: &crate::coding::questions::TurnQuestions,
    ) -> crate::coding::events::StreamSeed {
        let mut known = subagents.known();
        let mut tasks = subagents.kept_tasks();
        if let Some(carried) = &self.carried {
            known.extend(carried.known());
            tasks.extend(carried.known_tasks());
        }
        crate::coding::events::StreamSeed {
            subagents: known,
            tool_owners: questions.calls_asked_on(&self.at_work(subagents)),
            last_seq: 0,
            tasks,
        }
    }

    /// The id of a background phase to follow a turn whose prompt was just answered, when phases
    /// are on and work goes on: a subagent (its own, or a carried one) at work, a background task
    /// running, or, for a harness whose work goes on in them, a root tool call left `open`; `None`
    /// when the turn simply ends.
    pub(crate) fn task_for(
        &self,
        subagents: &SubagentRecorder,
        open: &OpenCalls,
    ) -> Option<String> {
        let enabled = !self.limits.max.is_zero();
        let works = !self.at_work(subagents).is_empty()
            || self.tasks_running(subagents)
            || (self.follows_open_calls && !open.is_empty());
        (enabled && works).then(|| uuid::Uuid::new_v4().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leased(active_turn_id: &str) -> SessionRow {
        let mut row = crate::sessions::start::tests::row(Some("replica"), Some(active_turn_id));
        row.lease_expires_at = Some(chrono::Utc::now() + chrono::Duration::seconds(30));
        row.lease_live = true;
        row
    }

    #[test]
    fn only_a_lease_named_for_a_background_phase_is_one() {
        let id = lease_turn_id("t-1");
        assert_eq!(id, "bg:t-1");
        assert!(is_background(&leased(&id)));
        assert!(!is_background(&leased("t-1")));
        assert!(!is_background(&leased("start:abc")));
        let mut released = leased(&id);
        released.turn_owner = None;
        assert!(!is_background(&released));
    }

    #[test]
    fn no_phase_follows_a_turn_when_phases_are_off_or_nothing_is_at_work() {
        use crate::coding::subagents::TurnSubagents;
        let mut subagents = SubagentRecorder::new(TurnSubagents::default());
        let on = nasiko_config::HarnessRunLimits::default();
        let off = nasiko_config::HarnessRunLimits {
            background_max_secs: 0,
            ..on
        };
        assert_eq!(
            BackgroundEntry::for_harness(&on, "codex").task_for(&subagents, &OpenCalls::default()),
            None
        );
        let announce: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "subagent_update", "sessionId": "child", "state": { "state": "running" }
        }))
        .unwrap();
        subagents.observe(None, &announce);
        assert!(
            BackgroundEntry::for_harness(&on, "codex")
                .task_for(&subagents, &OpenCalls::default())
                .is_some()
        );
        assert_eq!(
            BackgroundEntry::for_harness(&off, "codex").task_for(&subagents, &OpenCalls::default()),
            None
        );
    }

    #[test]
    fn a_background_phase_is_never_the_sessions_running_turn() {
        assert_eq!(
            crate::sessions::start::running_turn_id(&leased(&lease_turn_id("t-1"))),
            None
        );
        assert_eq!(
            crate::sessions::start::running_turn_id(&leased("t-1")),
            Some("t-1")
        );
    }
}
