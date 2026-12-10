//! `POST /sessions/{id}/subagents/{subagent_id}/stop`: stop one of the session's subagents, by
//! having the agent sent `session/cancel` naming it on the connection that follows it: the
//! session's background phase's, or the running turn's (`background::TurnRequests`), on whichever
//! replica holds it (`background::ask`).
//!
//! Told from what follows the session and the subagents its replies keep
//! (`background::status::recorded`):
//! - `202 {"data": {"subagent_id", "state": "stopping"}}`: the request was handed to this
//!   replica's phase or turn, or published where another replica listens. That says it may have
//!   been heard, not that it was: the holder sends `session/cancel` only for a subagent it follows
//!   at work, and the subagent's own news then says it stopped. A subagent no reply keeps yet is
//!   asked about too while a phase or a turn follows the session: a turn's own subagents are kept
//!   only once it ends, a phase's at most every few seconds.
//! - `404 subagent_not_found`: no reply keeps it and nothing follows the session.
//! - `409 subagent_not_running`: it was recorded ended.
//! - `409 subagent_unreachable`: it was recorded at work and nothing follows it now (a phase that
//!   ended at a cap left it); the agent can be reached again once the session's next turn connects.
//! - `503 stop_not_delivered`: nobody can have heard the request (Redis down, or no replica
//!   listening, while the holder is elsewhere).
//! - `400 bad_subagent_id`: an empty id, or one longer than any harness gives.
//!
//! Owner-only, like every session route, and rate-limited per caller.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::json;

use super::{ApiError, ApiResult, owned_session};
use crate::auth::Claims;
use crate::rate_limit::{RateLimiter, limit_by_user};
use crate::sessions::background::status::{self, Recorded};
use crate::sessions::background::{self, Delivery, PhaseRequest};
use crate::sessions::model::SessionRow;
use crate::state::AppState;

/// The longest subagent id taken: well past any harness's (a Claude Code agent id, a Codex
/// `<session>:subagent:<thread>`).
const MAX_SUBAGENT_ID_LEN: usize = 256;

/// How many stops one caller may ask a minute (`limiter`): a person stopping agents one by one
/// needs a few.
pub(crate) const STOPS_PER_MINUTE: u32 = 30;

pub(super) fn router(limiter: RateLimiter) -> Router<AppState> {
    Router::new()
        .route(
            "/sessions/{id}/subagents/{subagent_id}/stop",
            post(stop_subagent),
        )
        .layer(axum::middleware::from_fn_with_state(limiter, limit_by_user))
}

async fn stop_subagent(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, subagent_id)): Path<(String, String)>,
) -> ApiResult<Response> {
    if subagent_id.is_empty() || subagent_id.len() > MAX_SUBAGENT_ID_LEN {
        return Err(BAD_ID);
    }
    let session = owned_session(&state, &claims, &id).await?;
    let recorded = status::recorded(&state.db, &id, &subagent_id)
        .await
        .map_err(|e| ApiError::internal("read the session's subagents", e))?;
    may_ask(recorded, followed(&session.row))?;
    ask_holder(&state, &id, subagent_id).await
}

/// Whether a connection follows the session's subagents now: its background phase's, or its
/// running turn's.
fn followed(row: &SessionRow) -> bool {
    status::running_task(row).is_some() || crate::sessions::start::running_turn_id(row).is_some()
}

/// Whether a subagent recorded as `recorded` may be asked to stop, `followed` saying whether a
/// connection follows the session now; the refusal when not.
fn may_ask(recorded: Recorded, followed: bool) -> ApiResult<()> {
    match (recorded, followed) {
        (Recorded::Ended, _) => Err(NOT_RUNNING),
        (Recorded::AtWork, false) => Err(UNREACHABLE),
        (Recorded::Unknown, false) => Err(NOT_FOUND),
        (Recorded::AtWork | Recorded::Unknown, true) => Ok(()),
    }
}

const BAD_ID: ApiError = ApiError(
    StatusCode::BAD_REQUEST,
    "bad_subagent_id",
    "that is not a subagent id",
);

const NOT_FOUND: ApiError = ApiError(
    StatusCode::NOT_FOUND,
    "subagent_not_found",
    "no subagent of this session has that id",
);

const NOT_RUNNING: ApiError = ApiError(
    StatusCode::CONFLICT,
    "subagent_not_running",
    "that subagent is not at work",
);

const UNREACHABLE: ApiError = ApiError(
    StatusCode::CONFLICT,
    "subagent_unreachable",
    "that subagent was left at work and cannot be reached until the session's next turn",
);

/// Ask whichever replica follows the session to stop `subagent_id`.
async fn ask_holder(
    state: &AppState,
    session_id: &str,
    subagent_id: String,
) -> ApiResult<Response> {
    let asked = PhaseRequest::StopSubagent(subagent_id.clone());
    match background::ask(&state.redis, session_id, asked).await {
        Delivery::Heard => Ok((
            StatusCode::ACCEPTED,
            Json(json!({ "data": { "subagent_id": subagent_id, "state": "stopping" } })),
        )
            .into_response()),
        Delivery::Unheard => Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "stop_not_delivered",
            "the stop could not reach the server following that subagent; try again",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(asked: ApiResult<()>) -> &'static str {
        asked.expect_err("refused").1
    }

    #[test]
    fn a_subagent_is_stopped_only_through_a_connection_that_follows_it() {
        assert!(may_ask(Recorded::AtWork, true).is_ok());
        assert!(
            may_ask(Recorded::Unknown, true).is_ok(),
            "one the holder learned of since the replies were written"
        );
        assert_eq!(
            refused(may_ask(Recorded::Ended, true)),
            "subagent_not_running"
        );
        assert_eq!(
            refused(may_ask(Recorded::Ended, false)),
            "subagent_not_running"
        );
        assert_eq!(
            refused(may_ask(Recorded::AtWork, false)),
            "subagent_unreachable"
        );
        assert_eq!(
            refused(may_ask(Recorded::Unknown, false)),
            "subagent_not_found"
        );
    }
}
