//! A session's app previews (`sessions::preview`): `POST /sessions/{id}/preview/{port}` answers
//! the URL that opens one, and `GET /sessions/{id}/ports` the ports listening in the sandbox.
//!
//! Owner-only, like the session. Neither wakes a suspended sandbox: that is `409
//! sandbox_not_running` with the session's `runtime_state`, and `POST /sessions/{id}/wake`
//! starts it again.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{ApiError, owned_session, unauthorized};
use crate::auth::Claims;
use crate::sessions::SessionRow;
use crate::sessions::files::{self, ShimAddress, Unreachable};
use crate::sessions::handshake::control_http;
use crate::sessions::preview::{self, Opening};
use crate::state::AppState;

/// The lowest port a preview may open: below it are system services, never a dev server. The
/// shim refuses them too.
const MIN_PREVIEW_PORT: u16 = 1024;
/// How long the sandbox may take to list its ports.
const PORTS_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/sessions/{id}/preview/{port}", post(open_preview))
        .route("/sessions/{id}/ports", get(list_ports))
}

/// `POST /sessions/{id}/preview/{port}`: `{"data": {"url"}}`, the URL that opens the app on
/// `port` in the session's sandbox, on an origin of its own. It must be opened within 60 s, and
/// works once. `404 preview_off` while previews are not set up on this server, `400 bad_port`
/// for a port that is not 1024-65535, `409 sandbox_not_running` while the sandbox is suspended.
async fn open_preview(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, port)): Path<(String, String)>,
) -> Result<Response, PreviewError> {
    if preview::enabled_domain(&state.config).is_none() {
        return Err(ApiError(
            StatusCode::NOT_FOUND,
            "preview_off",
            "app previews are not set up on this server (PREVIEW_BASE_DOMAIN)",
        )
        .into());
    }
    let port = preview_port(&port)?;
    let user = claims.user_uuid().map_err(unauthorized)?;
    let (row, _) = running_session(&state, &claims, &id).await?;
    super::record_file_activity(&state, &row.session_id).await;
    let opening = Opening {
        user,
        row: &row,
        port,
    };
    let url = preview::entry_url(&state.config, &opening)
        .ok_or_else(|| ApiError::internal("open a preview", "the ticket could not be signed"))?;
    Ok(Json(json!({ "data": { "url": url } })).into_response())
}

/// `GET /sessions/{id}/ports`: `{"data": {"ports": [{"port", "address"}], "preview_enabled"}}`,
/// the ports listening in the session's sandbox that a preview can open (1024 and up, none of the
/// platform's own), in order, and whether this server serves previews. Empty where the sandbox
/// cannot tell (a shim from before this route, or one not on Linux). Reading it is not activity:
/// a page may poll it without keeping the session awake.
async fn list_ports(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> Result<Response, PreviewError> {
    let (row, shim) = running_session(&state, &claims, &id).await?;
    let ports = listening_ports(&state, &shim, &row.session_id).await?;
    Ok(Json(json!({ "data": {
        "ports": ports,
        "preview_enabled": preview::enabled_domain(&state.config).is_some(),
    }}))
    .into_response())
}

/// The caller's own session and its sandbox's shim, when the sandbox is running.
async fn running_session(
    state: &AppState,
    claims: &Claims,
    id: &str,
) -> Result<(SessionRow, ShimAddress), PreviewError> {
    let row = owned_session(state, claims, id).await?.row;
    match files::running_shim(state, &row).await {
        Ok(shim) => Ok((row, shim)),
        Err(Unreachable::NotRunning) => Err(PreviewError::NotRunning {
            runtime_state: row.runtime_state,
        }),
        Err(Unreachable::Failed(cause)) => Err(sandbox_error(&row.session_id, &cause).into()),
    }
}

fn preview_port(raw: &str) -> Result<u16, ApiError> {
    raw.parse()
        .ok()
        .filter(|port| *port >= MIN_PREVIEW_PORT)
        .ok_or(ApiError(
            StatusCode::BAD_REQUEST,
            "bad_port",
            "the port must be a number from 1024 to 65535",
        ))
}

/// One listening port, as the shim lists it.
#[derive(Deserialize, Serialize)]
struct ListeningPort {
    port: u16,
    address: String,
}

/// The shim's `GET /control/ports` answer.
#[derive(Deserialize)]
struct ShimPorts {
    ports: Vec<ListeningPort>,
}

/// The ports the shim lists, those a preview can open.
async fn listening_ports(
    state: &AppState,
    shim: &ShimAddress,
    session_id: &str,
) -> Result<Vec<ListeningPort>, ApiError> {
    let failed = |cause: &dyn std::fmt::Display| sandbox_error(session_id, cause);
    let http = control_http(&state.http_client, shim.tls.as_ref()).map_err(|e| failed(&e))?;
    let url = shim
        .url("control/ports")
        .ok_or_else(|| failed(&"the sandbox has no control address"))?;
    let resp = shim
        .request(&http, reqwest::Method::GET, url, Default::default())
        .timeout(PORTS_TIMEOUT)
        .send()
        .await
        .map_err(|e| failed(&e))?;
    // A shim from before the route: it cannot tell, so nothing is listed.
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        return Err(failed(&resp.status()));
    }
    let listed: ShimPorts = resp.json().await.map_err(|e| failed(&e))?;
    Ok(listed
        .ports
        .into_iter()
        .filter(|listening| listening.port >= MIN_PREVIEW_PORT)
        .collect())
}

/// The sandbox could not be reached or answered badly: logged, never echoed.
fn sandbox_error(session_id: &str, cause: &dyn std::fmt::Display) -> ApiError {
    tracing::warn!(%session_id, %cause, "could not reach the session's sandbox for a preview");
    ApiError(
        StatusCode::BAD_GATEWAY,
        "sandbox_error",
        "could not reach the session's sandbox",
    )
}

/// A failed preview request.
enum PreviewError {
    Api(ApiError),
    /// The sandbox is not running: answered with the session's `runtime_state`, so the page can
    /// offer to wake it (`parked`) or wait for it (`starting`).
    NotRunning {
        runtime_state: String,
    },
}

impl From<ApiError> for PreviewError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl IntoResponse for PreviewError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::NotRunning { runtime_state } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "the session's sandbox is not running; wake it to preview its apps",
                    "code": "sandbox_not_running",
                    "runtime_state": runtime_state,
                })),
            )
                .into_response(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_preview_port_is_a_number_from_1024_up() {
        assert_eq!(preview_port("5173").ok(), Some(5173));
        assert_eq!(preview_port("1024").ok(), Some(1024));
        assert_eq!(preview_port("65535").ok(), Some(65535));
        for refused in ["80", "1023", "0", "65536", "-1", "abc", ""] {
            let error = preview_port(refused).unwrap_err();
            assert_eq!(
                (error.0, error.1),
                (StatusCode::BAD_REQUEST, "bad_port"),
                "{refused}"
            );
        }
    }
}
