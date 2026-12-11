//! Collecting a durable agent's reply to a direct-chat turn that failed.
//!
//! A turn fails when its reply stream is cut and the live recovery
//! (`router::durable_recovery`) does not settle it: the relay was dropped (the tab closed, the
//! server restarted) or gave up before the agent finished. A durable agent finishes the task on
//! its replacement pod anyway, so the person's "Refresh status" asks the agent for it with
//! `GetTask` and, once it has settled, writes its reply over the failed turn's row.

use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;
use uuid::Uuid;

use crate::auth::Claims;
use crate::router::durable_recovery::{await_task, can_resume, current_hop, stored_open_task};
use crate::state::AppState;

/// How long a collect waits for the task to settle. Above a resumable agent's own wait inside
/// `GetTask` (60 s for the Diagrid agents), so one long poll is enough; a task still running past
/// it is reported as not collected, and a later refresh asks again.
const COLLECT_WAIT: std::time::Duration = std::time::Duration::from_secs(75);

/// Why nothing was collected, for the client to switch on.
enum NotCollected {
    /// The last turn did not fail, so there is nothing to replace.
    NoFailedTurn,
    /// The chat's agent cannot resume a task (not durable, or no resumable-tasks extension).
    NotResumable,
    /// The agent has no unfinished task on this conversation.
    NoOpenTask,
    /// The task did not settle within [`COLLECT_WAIT`], or the agent could not be asked.
    NotSettled,
    /// The task settled with no reply text (failed, canceled, or empty).
    NoReply,
}

impl NotCollected {
    fn code(&self) -> &'static str {
        match self {
            Self::NoFailedTurn => "no_failed_turn",
            Self::NotResumable => "not_resumable",
            Self::NoOpenTask => "no_open_task",
            Self::NotSettled => "not_settled",
            Self::NoReply => "no_reply",
        }
    }
}

/// `POST /api/chat/sessions/{session_id}/collect`: the owner's direct chat only (`404`
/// otherwise). Answers `{"collected": true, "state": …}` once the failed turn's row holds the
/// agent's reply, else `{"collected": false, "reason": …}`.
pub(super) async fn collect_reply(
    State(state): State<AppState>,
    claims: Claims,
    Path(session_id): Path<String>,
) -> Response {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let agent_id = match sqlx::query_scalar::<_, Option<Uuid>>(
        "SELECT agent_id FROM chat_sessions \
         WHERE session_id = $1 AND user_id = $2 AND session_type = 'direct_chat'",
    )
    .bind(&session_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(Some(agent_id))) => agent_id,
        Ok(_) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(error = %e, "chat collect: loading the session failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    match collect(&state, agent_id, &session_id).await {
        Ok(task_state) => Json(json!({ "collected": true, "state": task_state })).into_response(),
        Err(reason) => Json(json!({ "collected": false, "reason": reason.code() })).into_response(),
    }
}

async fn collect(
    state: &AppState,
    agent_id: Uuid,
    session_id: &str,
) -> Result<String, NotCollected> {
    let failed_row = failed_turn_row(state, session_id)
        .await
        .ok_or(NotCollected::NoFailedTurn)?;
    if !can_resume(&state.db, agent_id).await {
        return Err(NotCollected::NotResumable);
    }
    // A direct chat's contextId is its session id.
    let task_id = stored_open_task(&state.db, agent_id, session_id, None)
        .await
        .ok()
        .flatten()
        .ok_or(NotCollected::NoOpenTask)?;

    let flow_ctx = nasiko_flow::FlowContext::new_root();
    let traceparent = crate::telemetry::traceparent_for(&flow_ctx);
    let next_hop = || current_hop(state, agent_id, &flow_ctx.flow_id, &traceparent);
    let deadline = tokio::time::Instant::now() + COLLECT_WAIT;
    let task = await_task(&state.agent_client, next_hop, &task_id, deadline)
        .await
        .ok_or(NotCollected::NotSettled)?;

    let task_state = nasiko_types::a2a::task_status_of(&task)
        .map(|(_, state)| state)
        .unwrap_or_default();
    if !matches!(task_state.as_str(), "completed" | "input-required") {
        return Err(NotCollected::NoReply);
    }
    let text = crate::agent_proxy::task_reply_text(&task).ok_or(NotCollected::NoReply)?;
    crate::agents::open_tasks::note_response(&state.db, agent_id, &json!({ "result": task })).await;
    let written = sqlx::query(
        "UPDATE chat_messages SET content = $2, metadata = metadata - $3 \
         WHERE id = $1 AND metadata ? $3",
    )
    .bind(failed_row)
    .bind(&text)
    .bind(nasiko_orchestrator::session_history::TURN_ERROR_METADATA_KEY)
    .execute(&state.db)
    .await;
    match written {
        Ok(done) if done.rows_affected() == 1 => {
            tracing::info!(%agent_id, %session_id, agent_task_id = %task_id, state = %task_state, "chat collect: a failed turn's reply was collected from the agent");
            Ok(task_state)
        }
        // Another refresh wrote it first.
        Ok(_) => Err(NotCollected::NoFailedTurn),
        Err(e) => {
            tracing::error!(error = %e, "chat collect: saving the collected reply failed");
            Err(NotCollected::NoReply)
        }
    }
}

/// The failed-turn row of the session's last turn: an assistant row carrying a turn error, after
/// the last user message.
async fn failed_turn_row(state: &AppState, session_id: &str) -> Option<Uuid> {
    sqlx::query_scalar::<_, Uuid>(
        "SELECT m.id FROM chat_messages m \
         WHERE m.session_id = $1 AND m.role = 'assistant' AND m.metadata ? $2 \
           AND m.timestamp >= COALESCE( \
               (SELECT max(u.timestamp) FROM chat_messages u \
                 WHERE u.session_id = $1 AND u.role = 'user'), '-infinity') \
           AND NOT EXISTS (SELECT 1 FROM chat_messages later \
                 WHERE later.session_id = $1 AND later.timestamp > m.timestamp) \
         ORDER BY m.timestamp DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(nasiko_orchestrator::session_history::TURN_ERROR_METADATA_KEY)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten()
}
