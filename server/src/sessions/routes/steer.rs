//! `POST /sessions/{id}/steer {"text"}`: add a person's message to their session's running turn
//! (`coding::steering`). It reaches the turn as a subagent stop does, on whichever replica runs it.
//! `202 {"data": {"message_id", "turn_task_id"}}` once the agent took it; `409 turn_not_running`
//! when nothing did (send it as a new message); `409 steering_unsupported`; `400 bad_text`.
//! Owner-only, and rate-limited per caller together with the subagent stops.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::{ApiError, ApiResult, owned_session};
use crate::auth::Claims;
use crate::rate_limit::{RateLimiter, limit_by_user};
use crate::sessions::background::{
    self, Delivery, PhaseRequest, STEER_ANSWER_WAIT, Steer, SteerAnswer, SteerWait,
};
use crate::sessions::start::running_turn_id;
use crate::state::AppState;

/// The longest message taken, in characters: the chat composer's own limit.
const MAX_TEXT_CHARS: usize = 100_000;
/// How often it looks for the answer of a turn on another replica: the message it saved, or the
/// refusal it recorded. Also how long one look for the refusal may take.
const ANSWER_POLL: Duration = Duration::from_millis(250);

pub(super) fn router(limiter: RateLimiter) -> Router<AppState> {
    Router::new()
        .route("/sessions/{id}/steer", post(steer))
        .layer(axum::middleware::from_fn_with_state(limiter, limit_by_user))
}

#[derive(Deserialize)]
struct SteerBody {
    text: String,
}

async fn steer(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Json(body): Json<SteerBody>,
) -> ApiResult<Response> {
    if body.text.trim().is_empty() || body.text.chars().count() > MAX_TEXT_CHARS {
        return Err(BAD_TEXT);
    }
    let session = owned_session(&state, &claims, &id).await?;
    let turn_task_id = running_turn_id(&session.row).ok_or(NOT_RUNNING)?.to_owned();
    let steer = Steer::new(body.text);
    let message_id = steer.message_id;
    match ask_turn(&state, &id, steer).await {
        SteerAnswer::Injected => Ok((
            StatusCode::ACCEPTED,
            Json(json!({ "data": { "message_id": message_id, "turn_task_id": turn_task_id } })),
        )
            .into_response()),
        SteerAnswer::NotRunning => Err(NOT_RUNNING),
        SteerAnswer::Unsupported => Err(UNSUPPORTED),
    }
}

/// Hand `steer` to the turn of `session_id`, wherever it runs, and wait for its answer: a turn of
/// this process answers at once; one on another replica by saving the message or recording its
/// refusal.
async fn ask_turn(state: &AppState, session_id: &str, steer: Steer) -> SteerAnswer {
    let message_id = steer.message_id;
    let mut wait = SteerWait::new(message_id);
    let asked = PhaseRequest::Steer(steer);
    if background::ask(&state.redis, session_id, asked).await == Delivery::Unheard {
        return SteerAnswer::NotRunning;
    }
    let deadline = tokio::time::Instant::now() + STEER_ANSWER_WAIT;
    while tokio::time::Instant::now() < deadline {
        tokio::select! {
            answer = wait.answer() => return answer,
            () = tokio::time::sleep(ANSWER_POLL) => {}
        }
        if saved(&state.db, message_id).await {
            return SteerAnswer::Injected;
        }
        let refusal = background::steer_refusal(&state.redis, session_id, message_id);
        if let Ok(Some(refused)) = tokio::time::timeout(ANSWER_POLL, refusal).await {
            return refused;
        }
    }
    SteerAnswer::NotRunning
}

async fn saved(db: &sqlx::PgPool, message_id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM chat_messages WHERE id = $1)")
        .bind(message_id)
        .fetch_one(db)
        .await
        .unwrap_or(false)
}

const BAD_TEXT: ApiError = ApiError(
    StatusCode::BAD_REQUEST,
    "bad_text",
    "the message must have text, and at most 100000 characters",
);

const NOT_RUNNING: ApiError = ApiError(
    StatusCode::CONFLICT,
    "turn_not_running",
    "no turn is running to take the message; send it as a new message",
);

const UNSUPPORTED: ApiError = ApiError(
    StatusCode::CONFLICT,
    "steering_unsupported",
    "this session's agent cannot take a message while it works",
);
