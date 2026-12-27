//! `GET /sessions/{id}/subagents/{subagent_id}/transcript`: the whole conversation of one of the
//! session's subagents, as its harness keeps it in the session's sandbox (`sessions::transcript`).
//! `subagent_id` is the subagent's id as the turn's `subagent` events carry it.
//!
//! `{"data": {"harness", "subagent_id", "entries": [{"role", "text"?, "tool_calls"?: [{"name",
//! "input_summary", "output_summary"?, "status"}]}], "truncated"}}`, masked and cut to a budget.
//!
//! Owner-only and never waking a sandbox, like the Files panel: a suspended one is
//! `409 sandbox_not_running` with the session's `runtime_state`. It is the one read of the
//! harness's `home`, which the Files panel refuses, and only of the named subagent's transcript, at
//! a path built from the id. `400 bad_subagent_id` for an id that is not one of the session's
//! harness's; `404 transcript_not_found` when the sandbox holds none under it;
//! `404 transcript_unavailable` for a harness whose transcripts are not read (OpenCode);
//! `413 transcript_too_large` past what the sandbox sends.

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use serde_json::json;

use super::workspace::{Asker, FilesError, attach_workspace, browse_error, own_folder};
use super::{ApiError, owned_session};
use crate::auth::Claims;
use crate::coding::proxy::CodingAgentKind;
use crate::sessions::transcript::{self, SessionNames, SubagentRef, TranscriptError};
use crate::state::AppState;

pub(super) fn router() -> Router<AppState> {
    Router::new().route(
        "/sessions/{id}/subagents/{subagent_id}/transcript",
        get(subagent_transcript),
    )
}

async fn subagent_transcript(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, subagent_id)): Path<(String, String)>,
) -> Result<Response, FilesError> {
    let session = owned_session(&state, &claims, &id).await?;
    let harness = session.harness_id.as_deref().unwrap_or_default();
    let subagent = CodingAgentKind::from_harness_id(harness)
        .map_err(|_| TranscriptError::Unavailable)
        .and_then(|kind| SubagentRef::parse(kind, &subagent_id))
        .map_err(|e| transcript_error(e, &id))?;
    let shim = attach_workspace(&state, &session.row, Asker::Person).await?;
    let names = SessionNames {
        root: session.row.acp_session_id.as_deref(),
        own_folder: &own_folder(&id),
    };
    let read = transcript::read(&shim, names, &subagent)
        .await
        .map_err(|e| transcript_error(e, &id))?;
    Ok(Json(json!({ "data": {
        "harness": harness,
        "subagent_id": subagent_id,
        "entries": read.entries,
        "truncated": read.truncated,
    }}))
    .into_response())
}

/// How a transcript that cannot be shown is answered; the sandbox's own failures as the Files
/// panel answers them.
fn transcript_error(error: TranscriptError, session_id: &str) -> FilesError {
    let api = |status, code, message| FilesError::Api(ApiError(status, code, message));
    match error {
        TranscriptError::BadId => api(
            StatusCode::BAD_REQUEST,
            "bad_subagent_id",
            "that is not a subagent id of this session's harness",
        ),
        TranscriptError::NotFound => api(
            StatusCode::NOT_FOUND,
            "transcript_not_found",
            "the session's sandbox holds no transcript of that subagent",
        ),
        TranscriptError::Unavailable => api(
            StatusCode::NOT_FOUND,
            "transcript_unavailable",
            "this session's harness keeps no subagent transcript that can be read",
        ),
        TranscriptError::TooLarge => api(
            StatusCode::PAYLOAD_TOO_LARGE,
            "transcript_too_large",
            "the subagent's transcript is too large to read",
        ),
        TranscriptError::Sandbox(e) => browse_error(e, session_id),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::files::BrowseError;

    fn answered(error: TranscriptError) -> (StatusCode, &'static str) {
        match transcript_error(error, "s") {
            FilesError::Api(ApiError(status, code, _)) => (status, code),
            _ => panic!("an API error"),
        }
    }

    #[test]
    fn each_missing_transcript_says_why() {
        for (error, status, code) in [
            (
                TranscriptError::BadId,
                StatusCode::BAD_REQUEST,
                "bad_subagent_id",
            ),
            (
                TranscriptError::NotFound,
                StatusCode::NOT_FOUND,
                "transcript_not_found",
            ),
            (
                TranscriptError::Unavailable,
                StatusCode::NOT_FOUND,
                "transcript_unavailable",
            ),
            (
                TranscriptError::TooLarge,
                StatusCode::PAYLOAD_TOO_LARGE,
                "transcript_too_large",
            ),
            (
                TranscriptError::Sandbox(BrowseError::Failed("cause".into())),
                StatusCode::BAD_GATEWAY,
                "sandbox_error",
            ),
        ] {
            assert_eq!(answered(error), (status, code));
        }
    }
}
