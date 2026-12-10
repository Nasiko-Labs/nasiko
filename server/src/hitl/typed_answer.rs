//! A direct-chat question answered by typing rather than through its card.
//!
//! When an agent pauses `input-required` in direct chat, `persist_direct_chat_pause`
//! (`router/a2a_dispatch.rs`) records a pending `direct_chat` row and marks the turn's flow
//! `paused`. The person may answer with the card (`POST /api/hitl/{id}/resolve`, delivered by the
//! resume dispatcher) or by sending the answer as their next message on the same context, which
//! reaches the agent as an ordinary turn. In the second case nothing else is left to deliver, so
//! the row is closed as answered (resume skipped) and its paused flow completed; otherwise the row
//! stays pending forever and `GET /api/hitl/pending` keeps returning a stale card.

use uuid::Uuid;

use crate::state::AppState;

/// Closes the pending direct-chat questions this person's new message to `agent_id` on
/// `context_id` answers, and completes the flows they paused. Called once the agent has accepted
/// the turn (a success status), before any of its reply is relayed: an agent that refused or never
/// got the message leaves the question open, and a pause this turn raises is persisted only at the
/// stream's end, so it is never closed here. Best effort, like the rest of the pause bookkeeping:
/// a failure is logged and never stops the turn, whose message to the agent this does not touch.
pub(crate) async fn close_questions_answered_in_chat(
    state: &AppState,
    user_id: Uuid,
    agent_id: Uuid,
    context_id: &str,
    answer: &str,
) {
    let closed = match nasiko_hitl::repo::resolve_direct_chat_answered_in_chat(
        &state.db, user_id, agent_id, context_id, answer,
    )
    .await
    {
        Ok(closed) => closed,
        Err(e) => {
            tracing::warn!(error = %e, %agent_id, context_id, "failed to close a direct-chat question answered in chat");
            return;
        }
    };
    for row in closed {
        tracing::info!(hitl_id = %row.id, %agent_id, context_id, "direct-chat question answered in chat");
        let Some(flow_id) = row.resume_state.get("flow_id").and_then(|v| v.as_str()) else {
            continue;
        };
        complete_paused_flow(state, flow_id).await;
    }
}

/// Completes a flow the closed question had paused. Guarded on `paused`, so a flow something else
/// already finished keeps its outcome.
async fn complete_paused_flow(state: &AppState, flow_id: &str) {
    if let Err(e) = sqlx::query(
        r#"UPDATE flows SET status = 'completed',
           duration_ms = EXTRACT(EPOCH FROM (now() - created_at))::bigint * 1000,
           completed_at = now()
           WHERE flow_id = $1 AND status = 'paused'"#,
    )
    .bind(flow_id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(error = %e, flow_id, "failed to complete the flow of a question answered in chat");
    }
}
