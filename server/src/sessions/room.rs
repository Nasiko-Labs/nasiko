//! Making room in a user's harness agent. A provider that runs a user's sessions of a harness in
//! one workload runs at most so many at once (`RuntimeError::SandboxHostFull`); a session that is
//! only idle, its sandbox not yet suspended by the reaper, must not keep a new one from starting.
//! So the user's least recently used session there that is idle by the reaper's own signals is
//! suspended, its files kept, and the start is tried once more. A session doing work is never
//! stopped for another: one with a turn, busy CPU or a model call since its last turn is passed
//! over, and so is one whose sandbox is not running, since suspending it frees no room.

use nasiko_runtime::SandboxHandle;

use super::model::{SessionRow, SessionStore};
use super::reaper::{ReaperPolicy, llm_call_since_idle};
use super::suspend::{Suspend, claim_suspend};
use crate::state::AppState;

/// The JSON-RPC error code of a turn refused because every running session of the user's harness
/// agent is in use (`CodingTurnError::SessionLimit`).
pub const SESSION_LIMIT_RPC_CODE: i64 = -32611;

/// Suspend one session of `session`'s harness agent other than `session` itself: the least
/// recently used one that is idle and whose sandbox runs. False when there is none to suspend.
pub(super) async fn make_room(state: &AppState, session: &SessionRow) -> bool {
    let Some(agent_id) = session.agent_id else {
        return false;
    };
    let store = SessionStore::new(state.db.clone());
    let candidates = match store
        .list_suspendable_in_agent(agent_id, &session.session_id)
        .await
    {
        Ok(candidates) => candidates,
        Err(e) => {
            tracing::warn!(%agent_id, error = %e, "could not list sessions to make room for another");
            return false;
        }
    };
    let policy = ReaperPolicy::from_config(&state.config);
    for candidate in candidates {
        let Ok(handle) = candidate.handle(state.sandbox.kind()) else {
            continue;
        };
        if !idle_and_running(state, policy, &candidate, &handle).await {
            continue;
        }
        if suspend_for_room(state, &store, &candidate, &handle).await {
            tracing::info!(
                %agent_id,
                suspended = %candidate.session_id,
                for_session = %session.session_id,
                "suspended the least recently used idle session to make room"
            );
            return true;
        }
    }
    false
}

/// Whether `candidate`'s sandbox is running and doing nothing: one stats sample at or below the
/// reaper's quiet threshold, and no model call since its last turn. A sandbox that cannot be
/// sampled (stopped, gone, or the provider unreachable) is not counted: suspending it frees no
/// room, and the reaper settles it.
async fn idle_and_running(
    state: &AppState,
    policy: ReaperPolicy,
    candidate: &SessionRow,
    handle: &SandboxHandle,
) -> bool {
    let session_id = &candidate.session_id;
    match state.sandbox.stats(handle).await {
        Ok(stats) if policy.is_quiet(&stats) => {}
        Ok(_) => return false,
        Err(e) => {
            tracing::debug!(%session_id, error = %e, "no stats sample; not suspended to make room");
            return false;
        }
    }
    match llm_call_since_idle(state, candidate).await {
        Ok(had_call) => !had_call,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "could not read model calls; not suspended to make room");
            false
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
