//! Making room in a user's harness agent. A provider that runs a user's sessions of a harness in
//! one workload runs at most so many at once (`RuntimeError::SandboxHostFull`); a session that is
//! only idle, its sandbox not yet suspended by the reaper, must not keep a new one from starting.
//! So the user's least recently used session there that does no work is suspended, its files kept,
//! and the start is tried again. A session doing work is never stopped for another: one with a
//! turn or a background phase, busy CPU or a model call since its last turn is passed over, and so
//! is one whose sandbox is not running, since suspending it frees no room, and one whose files or
//! app preview were used within [`RECENT_USE_SECS`]. An older such use counts only in the order: a
//! session used later is suspended later.
//!
//! CPU is a rate the sandbox measures over a window, so the first reading may be of a turn that
//! has just ended, or missing altogether. When that is all that kept every session from being
//! suspended, they are looked at once more a window later ([`CPU_RESAMPLE_WAIT`]).

use std::time::Duration;

use nasiko_runtime::{RuntimeError, SandboxHandle};

use super::model::{SessionRow, SessionStore};
use super::reaper::{ReaperPolicy, llm_call_since_idle};
use super::suspend::{Suspend, claim_suspend};
use super::turn::SandboxStart;
use crate::coding::turn::CodingTurnError;
use crate::state::AppState;

/// The JSON-RPC error code of a turn refused because every running session of the user's harness
/// agent is in use (`CodingTurnError::SessionLimit`).
pub const SESSION_LIMIT_RPC_CODE: i64 = -32611;

/// A session whose files or app preview were used this recently is not suspended to make room.
/// The use is stamped at most once a minute, so it counts for up to a minute less than this.
const RECENT_USE_SECS: i64 = 5 * 60;

/// How long to wait before reading the sessions' CPU again: just over the harness shim's sampling
/// window (`MIN_RATE_WINDOW`, 2 s, in its `procstats`), so the second reading covers only time
/// since the first. Raise it with that window.
const CPU_RESAMPLE_WAIT: Duration = Duration::from_millis(2500);

/// What one look at the agent's other sessions came to.
enum Look {
    Suspended,
    /// None was suspended, and CPU alone kept at least one from it: a later look may differ.
    CpuUnsettled,
    NoneIdle,
}

/// What keeps a candidate from being suspended, if anything.
enum Activity {
    Idle,
    /// Its CPU is busy, or its sandbox had no reading of it to give.
    CpuUnsettled,
    /// It works, or its sandbox does not run.
    InUse,
}

/// Suspend one session of the starting session's harness agent other than itself: the least
/// recently used one that is idle and whose sandbox runs. False when there is none to suspend,
/// after a second look when CPU alone stood in the way; an error when the start lost its lease
/// while it waited for that.
pub(super) async fn make_room(start: &SandboxStart<'_>) -> Result<bool, CodingTurnError> {
    let look = suspend_one(start.state, start.session).await;
    if !matches!(look, Look::CpuUnsettled) {
        return Ok(matches!(look, Look::Suspended));
    }
    tokio::time::sleep(CPU_RESAMPLE_WAIT).await;
    start.gate()?;
    let look = suspend_one(start.state, start.session).await;
    Ok(matches!(look, Look::Suspended))
}

/// Go through the other sessions of `session`'s harness agent once, suspending the first that is
/// idle.
async fn suspend_one(state: &AppState, session: &SessionRow) -> Look {
    let Some(agent_id) = session.agent_id else {
        return Look::NoneIdle;
    };
    let store = SessionStore::new(state.db.clone());
    let candidates = match store
        .list_suspendable_in_agent(agent_id, &session.session_id, RECENT_USE_SECS)
        .await
    {
        Ok(candidates) => candidates,
        Err(e) => {
            tracing::warn!(%agent_id, error = %e, "could not list sessions to make room for another");
            return Look::NoneIdle;
        }
    };
    let policy = ReaperPolicy::from_config(&state.config);
    let mut outcome = Look::NoneIdle;
    for candidate in candidates {
        let Ok(handle) = candidate.handle(state.sandbox.kind()) else {
            continue;
        };
        match activity(state, policy, &candidate, &handle).await {
            Activity::Idle => {}
            Activity::CpuUnsettled => {
                outcome = Look::CpuUnsettled;
                continue;
            }
            Activity::InUse => continue,
        }
        if suspend_for_room(state, &store, &candidate, &handle).await {
            tracing::info!(
                %agent_id,
                suspended = %candidate.session_id,
                for_session = %session.session_id,
                "suspended the least recently used idle session to make room"
            );
            return Look::Suspended;
        }
    }
    outcome
}

/// Whether `candidate`'s sandbox is running and doing nothing: no model call since its last turn,
/// and a CPU rate at or below the reaper's quiet threshold. One that does not run (stopped or
/// gone) is not idle: suspending it frees no room, and the reaper settles it.
async fn activity(
    state: &AppState,
    policy: ReaperPolicy,
    candidate: &SessionRow,
    handle: &SandboxHandle,
) -> Activity {
    let session_id = &candidate.session_id;
    match llm_call_since_idle(state, candidate).await {
        Ok(false) => {}
        Ok(true) => return Activity::InUse,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "could not read model calls; not suspended to make room");
            return Activity::InUse;
        }
    }
    match state.sandbox.stats(handle).await {
        Ok(stats) if policy.is_quiet(&stats) => Activity::Idle,
        Ok(_) => Activity::CpuUnsettled,
        Err(RuntimeError::SandboxNotRunning(_) | RuntimeError::SandboxNotFound(_)) => {
            Activity::InUse
        }
        Err(e) => {
            tracing::debug!(%session_id, error = %e, "no stats sample; not suspended to make room");
            Activity::CpuUnsettled
        }
    }
}

/// Claim and suspend `candidate`; false when a turn took it first or the provider failed.
async fn suspend_for_room(
    state: &AppState,
    store: &SessionStore,
    candidate: &SessionRow,
    handle: &SandboxHandle,
) -> bool {
    let session_id = &candidate.session_id;
    let claim = match claim_suspend(store, candidate).await {
        Ok(Some(claim)) => claim,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "could not claim a session to make room");
            return false;
        }
    };
    match Suspend::new(state, store, candidate, handle)
        .finish(claim)
        .await
    {
        Ok(settled) => settled,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "could not suspend a session to make room");
            false
        }
    }
}
