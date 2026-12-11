//! A background phase given up without an end, and what becomes of it.
//!
//! A phase stops listening without ending in two ways: its replica stops and gives the session up
//! for another to take the phase up again (`release`: no holder, the session still named
//! `bg:<task id>`), or its replica dies and its lease lapses (a holder, lapsed, still so named).
//! Either way its launching reply records no end (`background_ended`), and its subagents may still
//! work in the harness process the reply names (`coding_agent.process`).
//!
//! The reaper takes each such session in turn, fenced as a turn takes a session, so two replicas
//! never act on one (`sessions::reattach`), and decides from the records
//! ([`decided_from_records`]) and, when they leave it open, from what the session's sandbox runs
//! now ([`found_in_sandbox`], [`found_by_shim`]):
//! - its reply ended already, or was never saved: nothing to record; the session's name is let go;
//! - nothing recorded at work, neither its own subagents nor those it carried on from earlier
//!   replies in its harness process: it ended `done`;
//! - `HARNESS_BACKGROUND_MAX_SECS` from its start have passed: it ended `timed_out`, its subagents
//!   left at work as a cap leaves them (lost, when their process is gone too);
//! - its harness process is gone: the session records another, or none (a suspend cleared it);
//!   the sandbox is suspended, gone or not running; the shim runs another child, or is another run
//!   of itself; its harness is not running. It ended `stopped`, and the subagents it recorded at
//!   work are written lost (idle, stop reason `lost`): no re-attach;
//! - no connection can ever be made for it (no agent session recorded, no harness agent, no shim
//!   bearer, the shim refuses the bearer or offers no WebSocket), or none was within
//!   [`TAKE_UP_WITHIN`] of when it was given up: it ended `stopped`, its subagents left as recorded
//!   ([`CANNOT_TAKE_UP`]);
//! - else it is taken up again, listening only, under its own task id, its caps counted from its
//!   start (`sessions::reattach`), its events numbered on past any a follower saw
//!   ([`numbered_from`]).
//!
//! A sandbox that is not running is never woken for it: only `status` and `attach` are asked of the
//! provider, and nothing is prepared, configured, restarted, loaded or prompted.
//!
//! While it waits (at most one reaper interval, once a replica is up) it is still the session's
//! phase: `tasks/get` reads it `working`, `tasks/resubscribe` follows its replay stream, and the
//! session's view names it ([`awaits_take_up`]). A new message meanwhile takes the session as any
//! free one, and its turn records every phase so left ended, `handed_over` ([`close_interrupted`]),
//! carrying their subagents on as it carries any earlier turn's.
//!
//! A harness process that stops while subagents are recorded at work in it (a suspend, a forced
//! restart of the harness) takes them with it: they are written lost at once ([`lose_in_process`]),
//! so nothing shows them working.

use std::collections::HashMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use nasiko_runtime::SandboxState;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::carried::{AT_WORK, is_at_work, mark_lost};
use super::{LEASE_PREFIX, lease_turn_id};
use crate::coding::lifecycle::TurnLease;
use crate::coding::tasks;
use crate::coding::turn::BackgroundEnd;
use crate::sessions::model::SessionRow;
use crate::sessions::process::{HarnessProcess, Reached};

/// How many of a phase's recent frames are read for the last `seq` it sent: enough to pass the
/// frames that carry none (a cycle's saved mark), never more than the stream keeps.
const SEQ_LOOK_BACK: usize = 64;

/// The launching reply of a phase given up without an end, as the reaper reads it.
#[derive(Debug, Clone)]
pub(crate) struct Interrupted {
    pub message_id: Uuid,
    pub task_id: String,
    /// When it was saved: when its phase began.
    pub launched_at: DateTime<Utc>,
    /// The harness process its subagents live in.
    pub process: Option<HarnessProcess>,
    /// Its `coding_agent.subagents`, as last written.
    pub subagents: Vec<Value>,
    /// Its `coding_agent.tasks`, as last written.
    pub tasks: Vec<Value>,
    /// The ids of its saved tool calls still `running` or `pending`: the calls its turn left open
    /// (a Codex command left running), which a phase taken up again still follows.
    pub open_calls: Vec<String>,
    /// Whether it records an end (`background_ended`).
    pub ended: bool,
    /// Whether its phase was stopping its subagents when it let its session go
    /// (`background_released.stop_asked`): the phase taken up again goes on stopping them.
    pub stop_asked: bool,
}

/// A launching reply's row.
type LaunchRow = (
    Uuid,
    DateTime<Utc>,
    Option<sqlx::types::Json<HarnessProcess>>,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
    bool,
    bool,
);

impl Interrupted {
    /// Whether it last recorded work: a subagent at work, or a background task running.
    pub(crate) fn has_work(&self) -> bool {
        self.subagents.iter().any(is_at_work) || self.tasks.iter().any(tasks::stored_running)
    }

    /// The subagents it last recorded at work, which a connection taking it up adopts.
    pub(crate) fn at_work(&self) -> Vec<String> {
        self.subagents
            .iter()
            .filter(|subagent| is_at_work(subagent))
            .filter_map(|subagent| subagent["id"].as_str().map(str::to_owned))
            .collect()
    }

    /// Where in its text each subagent its turn announced started (`reply_offset`), as its phase
    /// rewrites it.
    pub(crate) fn places(&self) -> HashMap<String, usize> {
        self.subagents
            .iter()
            .filter_map(|subagent| {
                let id = subagent["id"].as_str()?.to_owned();
                let place = usize::try_from(subagent["reply_offset"].as_u64()?).ok()?;
                Some((id, place))
            })
            .collect()
    }
}

/// The reply of `session_id` that launched the phase `task_id`, the newest if several did.
pub(crate) async fn launching_reply(
    db: &PgPool,
    session_id: &str,
    task_id: &str,
) -> sqlx::Result<Option<Interrupted>> {
    let row: Option<LaunchRow> = sqlx::query_as(
        "SELECT id, timestamp, metadata #> '{coding_agent,process}', \
                metadata #> '{coding_agent,subagents}', metadata #> '{coding_agent,tasks}', \
                metadata #> '{coding_agent,tool_calls}', \
                metadata #> '{coding_agent,background_ended}' IS NOT NULL, \
                COALESCE(metadata #> '{coding_agent,background_released,stop_asked}' = 'true', false) \
         FROM chat_messages \
         WHERE session_id = $1 AND role = 'assistant' \
           AND metadata #>> '{coding_agent,background_task_id}' = $2 \
         ORDER BY timestamp DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(task_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(message_id, launched_at, process, subagents, tasks, calls, ended, stop_asked)| {
            Interrupted {
                message_id,
                task_id: task_id.to_owned(),
                launched_at,
                process: process.map(|process| process.0),
                subagents: subagents.map(|kept| kept.0).unwrap_or_default(),
                tasks: tasks.map(|kept| kept.0).unwrap_or_default(),
                open_calls: still_open(calls.map(|kept| kept.0).unwrap_or_default()),
                ended,
                stop_asked,
            }
        },
    ))
}

/// The ids of the saved tool calls in `calls` still `running` or `pending`.
fn still_open(calls: Vec<Value>) -> Vec<String> {
    calls
        .into_iter()
        .filter(|call| matches!(call["status"].as_str(), Some("running" | "pending")))
        .filter_map(|call| call["id"].as_str().map(str::to_owned))
        .collect()
}

/// What becomes of a phase given up without an end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Nothing to record (its reply records an end already, or was never saved): only the
    /// session's name for it is let go.
    Forget,
    /// Record it ended, as [`Ending`] says.
    End(Ending),
    /// Take it up again, listening only, provided the sandbox still runs the harness process it
    /// names ([`found_in_sandbox`], [`found_by_shim`]).
    TakeUp,
}

/// How a phase given up without an end is recorded ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Ending {
    pub reason: BackgroundEnd,
    /// Whether the subagents it recorded at work are written ended (`lost`): the harness process
    /// they lived in is gone.
    pub lose: bool,
}

/// What a phase whose harness process is gone comes to.
pub(crate) const PROCESS_GONE: Next = Next::End(Ending {
    reason: BackgroundEnd::Stopped,
    lose: true,
});

/// What a phase no connection can ever be made for comes to (the session names no agent session,
/// its agent is no harness agent any more, the session's shim bearer cannot be made, its shim
/// refuses that bearer or offers no WebSocket, or it could not be taken up within
/// [`TAKE_UP_WITHIN`]): it ended `stopped`, its subagents left as recorded, for a later turn that
/// reaches their harness process to carry on.
pub(crate) const CANNOT_TAKE_UP: Next = Next::End(Ending {
    reason: BackgroundEnd::Stopped,
    lose: false,
});

/// How long a phase given up without an end is tried again, counted from when it was given up (its
/// replica let it go, or its lease lapsed): one whose shim has not let a connection in by then is
/// recorded ended ([`CANNOT_TAKE_UP`]) rather than tried for ever, holding its session's name.
pub(crate) const TAKE_UP_WITHIN: Duration = Duration::from_secs(10 * 60);

/// When the phase `row` is named for was given up, as the reaper lists it: when its lease lapsed,
/// while a holder is still recorded; else when its replica let it go (the session's idle clock,
/// which a look that took nothing up moves only to when its lease lapsed). `None` when the row
/// says neither.
pub(crate) fn given_up_at(row: &SessionRow) -> Option<DateTime<Utc>> {
    match row.turn_owner {
        Some(_) => row.lease_expires_at,
        None => row.last_turn_at,
    }
}

/// What the records say of a phase given up without an end, read under the reaper's lease.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Records<'a> {
    /// Its launching reply; `None` when none was saved.
    pub launch: Option<&'a Interrupted>,
    /// Whether it carries on subagents earlier replies launched, recorded at work in its harness
    /// process (`CarriedSubagents`): its work as much as its own.
    pub carries_work: bool,
    /// The harness process the session last recorded as holding it.
    pub recorded: Option<&'a HarnessProcess>,
}

/// What `records` alone say of a phase, `elapsed` after it began, under the cap `max`
/// (`HARNESS_BACKGROUND_MAX_SECS`).
pub(crate) fn decided_from_records(records: Records<'_>, elapsed: Duration, max: Duration) -> Next {
    let Records {
        launch,
        carries_work,
        recorded,
    } = records;
    let Some(launch) = launch.filter(|launch| !launch.ended) else {
        return Next::Forget;
    };
    if !launch.has_work() && !carries_work {
        return Next::End(Ending {
            reason: BackgroundEnd::Done,
            lose: false,
        });
    }
    let process_kept = launch.process.is_some() && launch.process.as_ref() == recorded;
    if elapsed >= max {
        return Next::End(Ending {
            reason: BackgroundEnd::TimedOut,
            lose: !process_kept,
        });
    }
    if process_kept {
        Next::TakeUp
    } else {
        PROCESS_GONE
    }
}

/// What the sandbox's own state says of the harness process a phase was given up in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProcessFound {
    /// The sandbox runs it still.
    Same,
    /// It is gone.
    Gone,
    /// It cannot be told now (the sandbox is starting, the shim does not answer, the provider
    /// failed): asked again at the next reaper interval.
    Unknown,
}

/// What the sandbox's state says: `None` when it runs, and only its shim can say which harness
/// process (`found_by_shim`). One that is not running holds no harness process, and is never woken
/// to find out.
pub(crate) fn found_in_sandbox(state: SandboxState) -> Option<ProcessFound> {
    match state {
        SandboxState::Running => None,
        SandboxState::Starting => Some(ProcessFound::Unknown),
        SandboxState::Suspended | SandboxState::Absent => Some(ProcessFound::Gone),
    }
}

/// What the shim's status (`reached`: the harness process it runs, `None` when its harness is not
/// running or the shim names none) says of the process `launched_in`.
pub(crate) fn found_by_shim(
    reached: Option<&Reached>,
    launched_in: &HarnessProcess,
) -> ProcessFound {
    match reached {
        Some(reached) if reached.process == *launched_in => ProcessFound::Same,
        _ => ProcessFound::Gone,
    }
}

/// Record on `launch` that its phase ended as `ending` says, for the reaper holding `lease`, with
/// what the phase left as it gave its session up (`background_released`: its process and
/// terminals). Best effort: logged.
pub(crate) async fn record_end(
    db: &PgPool,
    lease: &TurnLease,
    launch: &Interrupted,
    ending: Ending,
) {
    let Ending { reason, lose } = ending;
    let at = Utc::now();
    let lost = lose.then(|| Value::Array(mark_lost(&launch.subagents, at)));
    let lost_tasks = lose.then(|| Value::Array(tasks::mark_lost(&launch.tasks, at)));
    let ended = serde_json::json!({ "reason": reason.as_str(), "at": at });
    let recorded = sqlx::query(
        "UPDATE chat_messages \
         SET metadata = jsonb_set( \
               CASE WHEN $3::jsonb IS NULL THEN metadata \
                    ELSE jsonb_set(jsonb_set(metadata, '{coding_agent,subagents}', $3::jsonb), \
                                   '{coding_agent,tasks}', $6::jsonb) END, \
               '{coding_agent,background_ended}', \
               COALESCE(metadata #> '{coding_agent,background_released}', '{}'::jsonb) || $2) \
         WHERE id = $1 AND metadata ? 'coding_agent' \
           AND metadata #> '{coding_agent,background_ended}' IS NULL \
           AND EXISTS (SELECT 1 FROM chat_sessions s WHERE s.session_id = chat_messages.session_id \
                       AND s.turn_owner = $4 AND s.turn_fence = $5)",
    )
    .bind(launch.message_id)
    .bind(sqlx::types::Json(&ended))
    .bind(lost.map(sqlx::types::Json))
    .bind(&lease.owner)
    .bind(lease.fence)
    .bind(lost_tasks.map(sqlx::types::Json))
    .execute(db)
    .await;
    match recorded {
        Ok(_) => {
            tracing::info!(session_id = %lease.session_id, task_id = %launch.task_id, reason = reason.as_str(), lost = lose, "background: a phase given up without an end is recorded ended");
        }
        Err(e) => {
            tracing::warn!(session_id = %lease.session_id, task_id = %launch.task_id, error = %e, "background: a phase given up without an end was not recorded ended");
        }
    }
}

/// Record every phase of the session given up without an end, but `except` (the one being taken
/// up again), ended `handed_over`, for the turn or reaper holding `lease`: a turn took the session,
/// and carries their subagents on as an earlier turn's, from the replies that launched them. What
/// a phase left as it let go (`background_released`) is kept in its end, for the next connection
/// to take its terminals up. Best effort: logged.
pub(crate) async fn close_interrupted(db: &PgPool, lease: &TurnLease, except: Option<&str>) {
    let closed = sqlx::query(
        "UPDATE chat_messages m \
         SET metadata = jsonb_set(m.metadata, '{coding_agent,background_ended}', \
               COALESCE(m.metadata #> '{coding_agent,background_released}', '{}'::jsonb) \
               || jsonb_build_object('reason', $4::text, 'at', now())) \
         WHERE m.session_id = $1 AND m.role = 'assistant' \
           AND m.metadata #> '{coding_agent,background_task_id}' IS NOT NULL \
           AND m.metadata #> '{coding_agent,background_ended}' IS NULL \
           AND m.metadata #>> '{coding_agent,background_task_id}' IS DISTINCT FROM $5 \
           AND EXISTS (SELECT 1 FROM chat_sessions s WHERE s.session_id = $1 \
                       AND s.turn_owner = $2 AND s.turn_fence = $3)",
    )
    .bind(&lease.session_id)
    .bind(&lease.owner)
    .bind(lease.fence)
    .bind(BackgroundEnd::HandedOver.as_str())
    .bind(except)
    .execute(db)
    .await;
    match closed {
        Ok(done) if done.rows_affected() > 0 => {
            tracing::info!(session_id = %lease.session_id, closed = done.rows_affected(), "background: phases given up without an end were handed over");
        }
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(session_id = %lease.session_id, error = %e, "background: could not record the phases given up as handed over");
        }
    }
}

/// A launching reply whose subagents and tasks lived in a process that stopped.
type InProcessRow = (
    Uuid,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
);

/// The harness process `process` of `session_id` stopped (a suspend, a forced restart of its
/// harness): write every subagent the session's launching replies recorded at work in it lost, and
/// every phase that ran in it and records no end ended `stopped`, so nothing shows them working.
/// A reply rewritten since it was read is left to whoever wrote it. Best effort: logged.
pub(crate) async fn lose_in_process(db: &PgPool, session_id: &str, process: &HarnessProcess) {
    let rows: sqlx::Result<Vec<InProcessRow>> = sqlx::query_as(&format!(
        "SELECT m.id, m.metadata #> '{{coding_agent,subagents}}', \
                m.metadata #> '{{coding_agent,tasks}}' FROM chat_messages m \
         WHERE m.session_id = $1 AND m.role = 'assistant' \
           AND m.metadata #> '{{coding_agent,background_task_id}}' IS NOT NULL \
           AND m.metadata #> '{{coding_agent,process}}' = $2 \
           AND ({AT_WORK} OR m.metadata #> '{{coding_agent,background_ended}}' IS NULL)"
    ))
    .bind(session_id)
    .bind(sqlx::types::Json(process))
    .fetch_all(db)
    .await;
    let rows = match rows {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "background: could not read the subagents of a harness process that stopped");
            return;
        }
    };
    let at = Utc::now();
    let stopped = serde_json::json!({ "reason": BackgroundEnd::Stopped.as_str(), "at": at });
    for (message_id, subagents, tasks) in rows {
        let stored = subagents
            .as_ref()
            .map(|kept| kept.0.clone())
            .unwrap_or_default();
        let stored_tasks = tasks
            .as_ref()
            .map(|kept| kept.0.clone())
            .unwrap_or_default();
        let lost = Value::Array(mark_lost(&stored, at));
        let lost_tasks = Value::Array(tasks::mark_lost(&stored_tasks, at));
        let written = sqlx::query(
            "UPDATE chat_messages \
             SET metadata = jsonb_set(jsonb_set(jsonb_set(metadata, '{coding_agent,subagents}', $2), \
                   '{coding_agent,tasks}', $5), \
                   '{coding_agent,background_ended}', \
                   COALESCE(metadata #> '{coding_agent,background_ended}', $3)) \
             WHERE id = $1 AND metadata #> '{coding_agent,subagents}' IS NOT DISTINCT FROM $4 \
               AND metadata #> '{coding_agent,tasks}' IS NOT DISTINCT FROM $6",
        )
        .bind(message_id)
        .bind(sqlx::types::Json(&lost))
        .bind(sqlx::types::Json(&stopped))
        .bind(&subagents)
        .bind(sqlx::types::Json(&lost_tasks))
        .bind(&tasks)
        .execute(db)
        .await;
        if let Err(e) = written {
            tracing::warn!(%session_id, %message_id, error = %e, "background: subagents of a harness process that stopped were not written lost");
        }
    }
}

/// Whether `session_id` is still named for the phase `task_id`: another holder took the phase up
/// again, or gave it back for a later reaper pass to. What a phase that lost its lease asks before
/// it says it ended: one still so named has not, and says nothing.
pub(crate) async fn still_named_for(
    db: &PgPool,
    session_id: &str,
    task_id: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chat_sessions WHERE session_id = $1 \
                          AND active_turn_id = $2 AND deleted_at IS NULL)",
    )
    .bind(session_id)
    .bind(lease_turn_id(task_id))
    .fetch_one(db)
    .await
}

/// Whether the phase `task_id`, which `session_id` is still named for with no live lease, waits to
/// be taken up again: its launching reply records no end. What `tasks/*` and the session's view
/// read as the phase still at work.
pub(crate) async fn awaits_take_up(
    db: &PgPool,
    session_id: &str,
    task_id: &str,
) -> sqlx::Result<bool> {
    Ok(launching_reply(db, session_id, task_id)
        .await?
        .is_some_and(|launch| !launch.ended))
}

/// The `seq` the phase `launch` launched, taken up again, numbers its events on from: past every
/// `seq` a follower may have folded, which the UI drops repeats by. The highest its replay stream
/// holds can fall short of that (the stream expired after an hour's quiet, Redis lost it, the
/// publisher dropped frames under backpressure, or its last ones never left a replica that died),
/// so it is never less than the milliseconds since the phase began: more than any phase numbers
/// in that time, and greater at each later take-up, with nothing stored. The UI takes the gap.
pub(crate) async fn numbered_from(redis: &redis::Client, launch: &Interrupted) -> u64 {
    let task_id = &launch.task_id;
    let kept = crate::sessions::live::recent_replay_frames(redis, task_id, SEQ_LOOK_BACK).await;
    let highest = kept.map_or_else(
        |why| {
            tracing::warn!(%task_id, %why, "background: the phase's replay stream cannot be read; numbering on from its age");
            0
        },
        |frames| highest_seq(&frames),
    );
    seq_floor(highest, launch.launched_at, Utc::now())
}

/// `highest`, but never less than the milliseconds from `launched_at` to `now`.
fn seq_floor(highest: u64, launched_at: DateTime<Utc>, now: DateTime<Utc>) -> u64 {
    let age = u64::try_from((now - launched_at).num_milliseconds()).unwrap_or(0);
    highest.max(age)
}

/// The highest `seq` any coding event among `frames` carries (`statusUpdate.status.message.parts
/// [].data.seq`); `0` when none does.
fn highest_seq(frames: &[String]) -> u64 {
    frames
        .iter()
        .filter_map(|frame| serde_json::from_str::<Value>(frame).ok())
        .filter_map(|frame| {
            frame
                .pointer("/statusUpdate/status/message/parts")
                .and_then(Value::as_array)
                .cloned()
        })
        .flatten()
        .filter_map(|part| part.pointer("/data/seq").and_then(Value::as_u64))
        .max()
        .unwrap_or(0)
}

/// The SQL pattern of an `active_turn_id` naming a background phase.
pub(crate) fn named_phase_pattern() -> String {
    format!("{LEASE_PREFIX}%")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn process(boot: &str, generation: u64) -> HarnessProcess {
        HarnessProcess {
            boot_id: boot.into(),
            child_generation: generation,
        }
    }

    fn launch(state: &str) -> Interrupted {
        Interrupted {
            message_id: Uuid::nil(),
            task_id: "bg-1".into(),
            launched_at: Utc::now(),
            process: Some(process("boot", 1)),
            subagents: vec![json!({ "id": "worker", "state": state, "reply_offset": 4 })],
            tasks: Vec::new(),
            open_calls: Vec::new(),
            ended: false,
            stop_asked: false,
        }
    }

    #[test]
    fn a_saved_call_still_running_or_pending_is_one_its_turn_left_open() {
        let calls = vec![
            json!({ "id": "a", "status": "running" }),
            json!({ "id": "b", "status": "pending" }),
            json!({ "id": "c", "status": "succeeded" }),
            json!({ "status": "running" }),
        ];
        assert_eq!(still_open(calls), ["a", "b"]);
    }

    const HOUR: Duration = Duration::from_secs(3600);
    const MAX: Duration = Duration::from_secs(8 * 3600);

    fn records<'a>(
        launch: Option<&'a Interrupted>,
        recorded: Option<&'a HarnessProcess>,
    ) -> Records<'a> {
        Records {
            launch,
            carries_work: false,
            recorded,
        }
    }

    fn decided(launch: &Interrupted, recorded: Option<&HarnessProcess>, elapsed: Duration) -> Next {
        decided_from_records(records(Some(launch), recorded), elapsed, MAX)
    }

    #[test]
    fn a_phase_at_work_in_the_process_its_session_still_records_is_taken_up_within_its_cap() {
        let at_work = launch("running");
        let same = process("boot", 1);
        assert_eq!(decided(&at_work, Some(&same), HOUR), Next::TakeUp);
        assert_eq!(
            decided(&launch("requires_action"), Some(&same), HOUR),
            Next::TakeUp,
            "one waiting on a person is at work"
        );
        assert_eq!(at_work.at_work(), ["worker"]);
        assert_eq!(at_work.places().get("worker"), Some(&4));
    }

    #[test]
    fn a_phase_past_its_cap_ends_timed_out_and_its_subagents_are_lost_only_with_their_process() {
        let at_work = launch("running");
        let timed_out = |lose| {
            Next::End(Ending {
                reason: BackgroundEnd::TimedOut,
                lose,
            })
        };
        assert_eq!(
            decided(&at_work, Some(&process("boot", 1)), MAX),
            timed_out(false),
            "counted from its start, not from now"
        );
        assert_eq!(
            decided(&at_work, Some(&process("boot", 2)), MAX + HOUR),
            timed_out(true)
        );
        assert_eq!(
            decided_from_records(records(Some(&at_work), None), HOUR, Duration::ZERO),
            timed_out(true),
            "with background phases off, nothing is taken up"
        );
    }

    #[test]
    fn a_phase_whose_process_the_session_no_longer_records_ends_stopped_and_loses_its_subagents() {
        let at_work = launch("running");
        assert_eq!(
            decided(&at_work, Some(&process("boot", 2)), HOUR),
            PROCESS_GONE,
            "its harness restarted"
        );
        assert_eq!(
            decided(&at_work, Some(&process("other-boot", 1)), HOUR),
            PROCESS_GONE,
            "its shim ran again"
        );
        assert_eq!(
            decided(&at_work, None, HOUR),
            PROCESS_GONE,
            "a suspend cleared the record"
        );
        let mut nameless = launch("running");
        nameless.process = None;
        assert_eq!(decided(&nameless, None, HOUR), PROCESS_GONE);
    }

    #[test]
    fn a_phase_with_nothing_at_work_ends_done_and_one_that_ended_is_only_forgotten() {
        let same = process("boot", 1);
        assert_eq!(
            decided(&launch("idle"), Some(&same), HOUR),
            Next::End(Ending {
                reason: BackgroundEnd::Done,
                lose: false
            })
        );
        let mut ended = launch("running");
        ended.ended = true;
        assert_eq!(decided(&ended, Some(&same), HOUR), Next::Forget);
        assert_eq!(
            decided_from_records(records(None, Some(&same)), HOUR, MAX),
            Next::Forget,
            "no reply was saved for it"
        );
    }

    /// A phase runs for the subagents earlier turns left at work as much as for its own: a phase
    /// whose turn launched none, carrying another's, is taken up again, not recorded done.
    #[test]
    fn a_phase_with_only_carried_subagents_at_work_is_taken_up_again() {
        let same = process("boot", 1);
        let launched_none = launch("idle");
        let carrying = Records {
            carries_work: true,
            ..records(Some(&launched_none), Some(&same))
        };
        assert_eq!(decided_from_records(carrying, HOUR, MAX), Next::TakeUp);
        assert_eq!(
            decided_from_records(
                Records {
                    recorded: Some(&process("boot", 2)),
                    ..carrying
                },
                HOUR,
                MAX
            ),
            PROCESS_GONE,
            "carried ones live in its process too"
        );
    }

    #[test]
    fn a_sandbox_that_is_not_running_holds_no_process_and_is_never_woken_to_ask() {
        assert_eq!(
            found_in_sandbox(SandboxState::Running),
            None,
            "its shim is asked"
        );
        assert_eq!(
            found_in_sandbox(SandboxState::Suspended),
            Some(ProcessFound::Gone)
        );
        assert_eq!(
            found_in_sandbox(SandboxState::Absent),
            Some(ProcessFound::Gone)
        );
        assert_eq!(
            found_in_sandbox(SandboxState::Starting),
            Some(ProcessFound::Unknown),
            "asked again later"
        );
    }

    #[test]
    fn only_the_same_running_harness_process_is_the_one_a_phase_ran_in() {
        let launched_in = process("boot", 3);
        let reached = |boot: &str, generation| Reached {
            process: process(boot, generation),
            evicted: Some(0),
        };
        assert_eq!(
            found_by_shim(Some(&reached("boot", 3)), &launched_in),
            ProcessFound::Same
        );
        assert_eq!(
            found_by_shim(Some(&reached("boot", 4)), &launched_in),
            ProcessFound::Gone,
            "its harness restarted"
        );
        assert_eq!(
            found_by_shim(Some(&reached("boot-2", 3)), &launched_in),
            ProcessFound::Gone,
            "another run of the shim"
        );
        assert_eq!(
            found_by_shim(None, &launched_in),
            ProcessFound::Gone,
            "its harness is not running"
        );
    }

    #[test]
    fn a_phase_taken_up_again_numbers_on_from_the_highest_seq_its_frames_carry() {
        let event = |seq: u64| {
            json!({ "statusUpdate": { "status": { "message": { "parts": [
                { "kind": "data", "data": { "event": "message", "seq": seq } }
            ]}}}})
            .to_string()
        };
        let marker =
            json!({ "statusUpdate": { "metadata": { "background_cycle_ended": {} } } }).to_string();
        // Newest first, as the replay stream is read back.
        let frames = [
            marker,
            event(41),
            event(42),
            "not json".to_owned(),
            event(7),
        ];
        assert_eq!(highest_seq(&frames), 42);
        assert_eq!(highest_seq(&[]), 0, "a stream that is gone holds none");
    }

    /// A stream that expired or lost its last frames still numbers past what followers folded:
    /// never below the phase's age in milliseconds, and higher at each later take-up.
    #[test]
    fn a_phase_taken_up_again_numbers_on_from_its_age_when_its_stream_kept_less() {
        let launched_at = Utc::now() - chrono::Duration::minutes(90);
        let now = launched_at + chrono::Duration::minutes(90);
        let age = 90 * 60 * 1000;
        assert_eq!(seq_floor(0, launched_at, now), age, "the stream is gone");
        assert_eq!(seq_floor(17, launched_at, now), age, "it kept less");
        assert_eq!(
            seq_floor(age + 5, launched_at, now),
            age + 5,
            "what it kept, when that is more"
        );
        let later = now + chrono::Duration::seconds(1);
        assert!(seq_floor(0, launched_at, later) > seq_floor(0, launched_at, now));
        assert_eq!(
            seq_floor(3, now, launched_at),
            3,
            "a clock behind the launch is no floor"
        );
    }

    #[test]
    fn a_phase_was_given_up_when_its_lease_lapsed_or_when_its_replica_let_it_go() {
        let lapsed = Utc::now() - chrono::Duration::minutes(3);
        let released = Utc::now() - chrono::Duration::minutes(7);
        let mut row = crate::sessions::start::tests::row(Some("dead-replica"), Some("bg:p"));
        row.lease_expires_at = Some(lapsed);
        row.last_turn_at = Some(released);
        assert_eq!(given_up_at(&row), Some(lapsed), "a holder is recorded");
        row.turn_owner = None;
        row.lease_expires_at = None;
        assert_eq!(given_up_at(&row), Some(released), "let go by its replica");
    }

    #[test]
    fn a_phase_is_named_by_its_lease_prefix() {
        assert_eq!(named_phase_pattern(), "bg:%");
    }
}
