//! Deleting a harness session: the one path behind `DELETE /api/sessions/{id}`, `DELETE
//! /api/chat/sessions/{id}` on a harness session, and the delete of the harness agent its sessions
//! belong to. Whichever route asks, a session goes with its attachments and its archived
//! messages, and never while a turn is using it.

use uuid::Uuid;

use super::model::{SessionRow, SessionStore};
use super::start;
use super::teardown::{release_row_sandbox, revoke_deleted};
use crate::state::AppState;

/// What deleting a session came to.
#[derive(Debug, PartialEq, Eq)]
pub enum Deleted {
    Done,
    /// A turn or a suspend holds the session; it is left as it was.
    Busy,
    /// The session is gone, or was never a harness session.
    NotFound,
}

/// Delete `row`, a harness session the caller is allowed to delete. A session whose sandbox is
/// still starting is deleted once the start ends. A background phase that holds it (its last
/// turn's subagents at work) is preempted: it stops the subagents and makes way, waited for a
/// bounded time (`background::preempt`). A session a turn or a suspend holds, or a phase that did
/// not make way in time, is left alone (`Busy`): a running turn is never killed. Otherwise the row, its attachments' rows and a
/// request to erase its archived messages commit together; then its sandbox is released, its
/// sandbox token revoked and its attachments' stored files deleted, each best effort and logged.
pub async fn delete_session(state: &AppState, row: SessionRow) -> anyhow::Result<Deleted> {
    let Some(row) = start::wait_out(state, row).await? else {
        return Ok(Deleted::NotFound);
    };
    let Some(row) = super::background::preempt(state, row).await? else {
        return Ok(Deleted::NotFound);
    };
    let mut tx = state.db.begin().await?;
    let Some((jti, erase_archived)) =
        SessionStore::delete_idle(&mut tx, &row.session_id, row.turn_fence).await?
    else {
        drop(tx);
        let store = SessionStore::new(state.db.clone());
        return Ok(match store.get(&row.session_id).await? {
            Some(_) => Deleted::Busy,
            None => Deleted::NotFound,
        });
    };
    let files: Vec<String> = sqlx::query_scalar(
        "DELETE FROM chat_message_files WHERE session_id = $1 RETURNING storage_uri",
    )
    .bind(&row.session_id)
    .fetch_all(&mut *tx)
    .await?;
    if erase_archived {
        nasiko_event_store::EventStore::record_session_erasure(&mut tx, &row.session_id).await?;
    }
    tx.commit().await?;

    let session_id = &row.session_id;
    for uri in &files {
        if let Err(e) = state.oci_storage.delete_blob(uri).await {
            tracing::warn!(%session_id, uri, %e, "could not delete a deleted session's attachment");
        }
    }
    release_row_sandbox(state, &row).await;
    if let Some(jti) = jti {
        revoke_deleted(state, session_id, &jti).await;
    }
    if erase_archived {
        crate::chat::spawn_cold_session_erasure(
            crate::state::event_store(&state.config, &state.db),
            session_id.clone(),
        );
    }
    Ok(Deleted::Done)
}

/// Whether an agent about to be deleted is a harness agent, and whether its caller may delete it
/// now.
#[derive(Debug, PartialEq, Eq)]
pub enum AgentSessions {
    /// The agent is not a live harness agent; it has no sessions to delete.
    NotHarness,
    /// The caller does not own it. A harness agent is its owner's alone, superusers included: its
    /// sessions are their conversations.
    NotOwner,
    /// A turn is using one of its sessions.
    Busy,
    /// The caller's harness agent, no turn using any of its sessions: claim its delete, then
    /// [`delete_sessions_of_harness_agent`].
    Idle,
}

/// Check, before its delete is claimed, whether `agent_id` is `caller`'s harness agent and none of
/// its sessions is in use, so a busy agent is refused without touching it.
pub async fn check_harness_agent(
    state: &AppState,
    caller: Uuid,
    agent_id: Uuid,
) -> anyhow::Result<AgentSessions> {
    let owner: Option<Uuid> = sqlx::query_scalar(
        "SELECT owner_id FROM agents \
         WHERE id = $1 AND workload_kind = 'harness' AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await?
    .flatten();
    let Some(owner) = owner else {
        return Ok(AgentSessions::NotHarness);
    };
    if owner != caller {
        return Ok(AgentSessions::NotOwner);
    }
    let sessions = SessionStore::new(state.db.clone())
        .list_for_agent(agent_id)
        .await?;
    Ok(if sessions.iter().any(holds_a_turn) {
        AgentSessions::Busy
    } else {
        AgentSessions::Idle
    })
}

/// Delete every session of a harness agent whose delete is already claimed (`deleted_at` set): a
/// deleted harness agent leaves no session behind, and the user's next session of that harness
/// creates a new one. The claim comes first because it is what stops new sessions: a session is
/// only created on a live agent, under a share lock on its row (`SessionStore::create`,
/// `find_or_create_for_harness`), so one being created as the claim lands is committed before
/// it and listed here, and none can follow. False when a turn that started since
/// [`check_harness_agent`] holds a session: it is left, the sessions before it stay deleted,
/// and the caller must undo the claim.
pub async fn delete_sessions_of_harness_agent(
    state: &AppState,
    agent_id: Uuid,
) -> anyhow::Result<bool> {
    let sessions = SessionStore::new(state.db.clone())
        .list_for_agent(agent_id)
        .await?;
    // Every background phase is asked to make way first, so they wind down together rather than
    // one delete's wait after another.
    super::background::ask_to_preempt_all(state, &sessions).await;
    for row in sessions {
        if delete_session(state, row).await? == Deleted::Busy {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Whether a turn (or a suspend claim) holds the session now: the same test `delete_idle` applies,
/// but for a background phase, which the delete preempts.
fn holds_a_turn(row: &SessionRow) -> bool {
    let lease_live = row.lease_expires_at.is_none() || row.lease_is_live();
    let turn = row.turn_owner.is_some() && !super::background::is_background(row);
    (turn || row.runtime_state == "stopping") && lease_live
}
