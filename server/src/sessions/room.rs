//! Making room in a user's harness agent. A provider that runs a user's sessions of a harness in
//! one workload runs at most so many at once (`RuntimeError::SandboxHostFull`); a session that is
//! only idle, its sandbox not yet suspended by the reaper, must not keep a new one from starting.
//! So the user's least recently used session there that no turn is using is suspended, its files
//! kept, and the start is tried once more. A session doing work is never stopped for another.

use super::model::{SessionRow, SessionStore};
use super::suspend::{Suspend, claim_suspend};
use crate::state::AppState;

/// The JSON-RPC error code of a turn refused because every running session of the user's harness
/// agent is in use (`CodingTurnError::SessionLimit`).
pub const SESSION_LIMIT_RPC_CODE: i64 = -32611;

/// Suspend one session of `session`'s harness agent other than `session` itself: the least
/// recently used one that no turn or suspend holds. False when there is none to suspend.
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
    for candidate in candidates {
        if suspend_for_room(state, &store, &candidate).await {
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

/// Claim and suspend `candidate`; false when a turn took it first or the provider failed.
async fn suspend_for_room(state: &AppState, store: &SessionStore, candidate: &SessionRow) -> bool {
    let session_id = &candidate.session_id;
    let Ok(handle) = candidate.handle(state.sandbox.kind()) else {
        return false;
    };
    let claim = match claim_suspend(store, candidate).await {
        Ok(Some(claim)) => claim,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "could not claim a session to make room");
            return false;
        }
    };
    match Suspend::new(state, store, candidate, &handle)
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
