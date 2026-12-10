//! The Files panel's routes on a session's workspace: `GET /sessions/{id}/files?path=` (a
//! directory's entries), `GET /sessions/{id}/files/content?path=` (a file, with its version),
//! `PUT /sessions/{id}/files/content` (save an edit against that version) and
//! `GET /sessions/{id}/files/download?path=` (a file's bytes, as an attachment).
//!
//! Owner-only, like the session. They go through the sandbox's shim (`sessions::files`) and never
//! wake a suspended sandbox: that is `409 sandbox_not_running` with the session's `runtime_state`,
//! and `POST /sessions/{id}/wake` starts it again.
//!
//! What a user may name is decided here, before the shim is asked ([`workspace_path`]): a path
//! relative to the workspace or under `/workspace/`, never with `..`, and never into the harness's
//! own `home` (its settings and credentials), which a listing of the workspace leaves out too. The
//! check is on the path as named: a symlink the agent made into `home` is followed by the shim like
//! any other link that stays in the workspace.
//!
//! Using the workspace is activity, though not a turn: each route (and a wake) records it on the
//! session ([`record_file_activity`]), and the idle reaper suspends no session used within its idle
//! TTL (`SessionStore::list_idle`).

use axum::{
    Json, Router,
    body::Body,
    extract::{DefaultBodyLimit, Path, Query, State, rejection::JsonRejection},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use serde::Deserialize;
use serde_json::json;

use super::{ApiError, owned_session, workspace_error};
use crate::auth::Claims;
use crate::sessions::files::{self, BrowseError, FileEdit, ShimFiles, Unreachable};
use crate::sessions::{SessionRow, SessionStore};
use crate::state::AppState;

/// Largest file a save writes, in bytes: the shim's own cap on `/control/write-file`.
const MAX_SAVE_BYTES: usize = 8 * 1024 * 1024;
/// Largest save request: the content JSON-escaped (quotes and newlines take two bytes) and the
/// rest of the body.
const MAX_SAVE_BODY_BYTES: usize = 2 * MAX_SAVE_BYTES + 64 * 1024;
/// Longest path a request may name, in bytes (Linux's `PATH_MAX`).
const MAX_PATH_BYTES: usize = 4096;
/// Where the workspace is in the sandbox, which a path may start with.
const WORKSPACE_ROOT: &str = "/workspace";
/// The harness's `HOME` in the workspace: its settings and credentials, never browsed.
const HARNESS_HOME: &str = "home";
/// How often at most a session's file activity is written, when the idle TTL allows it: the
/// reaper needs a stamp younger than its TTL, not a write per request.
const MAX_ACTIVITY_THROTTLE_SECS: i64 = 60;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/sessions/{id}/files", get(list_files))
        .route(
            "/sessions/{id}/files/content",
            get(read_file)
                .put(save_file)
                .layer(DefaultBodyLimit::max(MAX_SAVE_BODY_BYTES)),
        )
        .route("/sessions/{id}/files/download", get(download_file))
}

#[derive(Deserialize)]
struct PathParam {
    /// Absent or empty: the workspace itself.
    #[serde(default)]
    path: String,
}

/// `GET /sessions/{id}/files?path=`: the directory's entries, directories first, at most the
/// shim's 2000 (`truncated` past that). `{"data": {"path", "entries", "truncated"}}`, `path` as
/// normalized (`""` is the workspace).
async fn list_files(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(param): Query<PathParam>,
) -> Result<Response, FilesError> {
    let path = workspace_path(&param.path)?;
    let shim = running_workspace(&state, &claims, &id).await?;
    let mut listing = shim.list(&path).await.map_err(|e| browse_error(e, &id))?;
    if path.is_empty() {
        listing.entries.retain(|entry| entry.name != HARNESS_HOME);
    }
    Ok(Json(json!({ "data": {
        "path": path,
        "entries": listing.entries,
        "truncated": listing.truncated,
    }}))
    .into_response())
}

/// `GET /sessions/{id}/files/content?path=`: `{"data": {"kind": "text", "content", "version"}}`,
/// or `{"kind": "binary" | "too_large", "size"}` for a file whose text is not shown (over the
/// shim's 1 MiB, or not UTF-8). `404 not_found` when there is no file.
async fn read_file(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(param): Query<PathParam>,
) -> Result<Response, FilesError> {
    let path = file_path(&param.path)?;
    let shim = running_workspace(&state, &claims, &id).await?;
    let content = shim
        .content(&path)
        .await
        .map_err(|e| browse_error(e, &id))?;
    Ok(Json(json!({ "data": content })).into_response())
}

#[derive(Deserialize)]
struct SaveFile {
    path: String,
    content: String,
    /// The version the content was edited against, as the read answered it; `""` for a new file,
    /// which the save only creates.
    version: String,
}

/// `PUT /sessions/{id}/files/content {path, content, version}`: write the file if it is still at
/// `version`, `{"data": {"version"}}` with its new one. `409 file_changed` with `current_version`
/// when it is not (an agent's write since the read), the file left as it was; `413
/// file_too_large` over 8 MiB.
async fn save_file(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    body: Result<Json<SaveFile>, JsonRejection>,
) -> Result<Response, FilesError> {
    let Json(body) = body.map_err(save_rejection)?;
    let path = file_path(&body.path)?;
    if body.content.len() > MAX_SAVE_BYTES {
        return Err(too_large());
    }
    let shim = running_workspace(&state, &claims, &id).await?;
    let edit = FileEdit {
        path: &path,
        content: &body.content,
        version: &body.version,
    };
    let version = shim.save(&edit).await.map_err(|e| browse_error(e, &id))?;
    tracing::info!(session_id = %id, %path, bytes = body.content.len(), "saved a file from the Files panel");
    Ok(Json(json!({ "data": { "version": version } })).into_response())
}

/// `GET /sessions/{id}/files/download?path=`: the file's bytes, streamed, as a download the
/// browser saves and never renders. `413 file_too_large` over the shim's 100 MiB.
async fn download_file(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Query(param): Query<PathParam>,
) -> Result<Response, FilesError> {
    let path = file_path(&param.path)?;
    let shim = running_workspace(&state, &claims, &id).await?;
    let bytes = shim
        .download(&path)
        .await
        .map_err(|e| browse_error(e, &id))?;
    Ok(attachment(&path, bytes))
}

/// The caller's own session's workspace, when its sandbox is running.
async fn running_workspace(
    state: &AppState,
    claims: &Claims,
    id: &str,
) -> Result<ShimFiles, FilesError> {
    let row = owned_session(state, claims, id).await?.row;
    attach_workspace(state, &row).await
}

/// The workspace of `row`'s sandbox, when it is running, for a request of the session's owner,
/// which is activity on the session ([`record_file_activity`]).
pub(super) async fn attach_workspace(
    state: &AppState,
    row: &SessionRow,
) -> Result<ShimFiles, FilesError> {
    let id = row.session_id.as_str();
    record_file_activity(state, id).await;
    files::attach_running(state, row)
        .await
        .map_err(|e| match e {
            Unreachable::NotRunning => FilesError::NotRunning {
                runtime_state: row.runtime_state.clone(),
            },
            failed => FilesError::Api(workspace_error(failed, id)),
        })
}

/// Restart the session's idle clock for the reaper: its owner is using the workspace. Written at
/// most once per [`activity_throttle_secs`], not at all while idle suspension is off; a failure is
/// logged and the request goes on, since this is the reaper's bookkeeping, not part of serving it.
pub(crate) async fn record_file_activity(state: &AppState, session_id: &str) {
    let Some(throttle_secs) = activity_throttle_secs(state.config.coding_agent_idle_ttl_secs)
    else {
        return;
    };
    let stamped = SessionStore::new(state.db.clone())
        .stamp_file_activity(session_id, throttle_secs)
        .await;
    if let Err(e) = stamped {
        tracing::warn!(%session_id, error = %e, "could not record the session's file activity; its idle clock is unchanged");
    }
}

/// How long one file activity stamp stands for: [`MAX_ACTIVITY_THROTTLE_SECS`], or half the idle
/// TTL when that is shorter, so someone using the workspace without a pause always has a stamp
/// younger than the TTL. `None` while idle suspension is off (a TTL of `0`).
fn activity_throttle_secs(idle_ttl_secs: i64) -> Option<i64> {
    (idle_ttl_secs > 0).then(|| (idle_ttl_secs / 2).min(MAX_ACTIVITY_THROTTLE_SECS))
}

/// The shim's answer as an attachment: an opaque type, never sniffed, never cached.
fn attachment(path: &str, shim_answer: reqwest::Response) -> Response {
    let length = shim_answer.headers().get(header::CONTENT_LENGTH).cloned();
    let mut response = Body::from_stream(shim_answer.bytes_stream()).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition(path));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(length) = length {
        headers.insert(header::CONTENT_LENGTH, length);
    }
    response
}

/// `attachment`, named after the file (RFC 6266's UTF-8 form, so any name survives).
fn disposition(path: &str) -> HeaderValue {
    let name = path.rsplit('/').next().unwrap_or(path);
    let encoded = percent_encoding::utf8_percent_encode(name, percent_encoding::NON_ALPHANUMERIC);
    HeaderValue::from_str(&format!("attachment; filename*=UTF-8''{encoded}"))
        .unwrap_or_else(|_| HeaderValue::from_static("attachment"))
}

/// `raw` as a path relative to the workspace (`""`: the workspace itself), with no empty or `.`
/// parts: relative, or under `/workspace/`. `400 bad_path` for one with `..`, one elsewhere, or
/// one too long; `403 path_forbidden` for the harness's `home` or anything in it.
fn workspace_path(raw: &str) -> Result<String, ApiError> {
    if raw.len() > MAX_PATH_BYTES || raw.contains('\0') {
        return Err(bad_path("that is not a path"));
    }
    let relative = match raw.strip_prefix(WORKSPACE_ROOT) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => rest,
        _ if raw.starts_with('/') => {
            return Err(bad_path("only paths in the workspace can be named"));
        }
        _ => raw,
    };
    let mut parts = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(bad_path("a path may not climb out with ..")),
            name => parts.push(name),
        }
    }
    if parts.first() == Some(&HARNESS_HOME) {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "path_forbidden",
            "the harness's home folder holds its settings and credentials and is not shown",
        ));
    }
    Ok(parts.join("/"))
}

/// A [`workspace_path`] that names a file, not the workspace itself.
fn file_path(raw: &str) -> Result<String, ApiError> {
    let path = workspace_path(raw)?;
    if path.is_empty() {
        return Err(bad_path("name a file in the workspace"));
    }
    Ok(path)
}

fn bad_path(message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "bad_path", message)
}

fn too_large() -> FilesError {
    FilesError::Api(ApiError(
        StatusCode::PAYLOAD_TOO_LARGE,
        "file_too_large",
        "the file is too large",
    ))
}

/// A save body that could not be read: too large, or not `{path, content, version}`.
fn save_rejection(rejection: JsonRejection) -> FilesError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        return too_large();
    }
    FilesError::Api(ApiError(
        StatusCode::BAD_REQUEST,
        "invalid_body",
        "the body must be {path, content, version}",
    ))
}

/// A failed Files panel request.
pub(super) enum FilesError {
    Api(ApiError),
    /// The sandbox is not running: answered with the session's `runtime_state`, so the panel can
    /// offer to wake it (`parked`) or wait for it (`starting`).
    NotRunning {
        runtime_state: String,
    },
    /// The file is no longer at the version the edit was made against; `current_version` is the
    /// one to save against to write over it.
    Changed {
        current_version: Option<String>,
    },
}

impl From<ApiError> for FilesError {
    fn from(error: ApiError) -> Self {
        Self::Api(error)
    }
}

impl IntoResponse for FilesError {
    fn into_response(self) -> Response {
        match self {
            Self::Api(error) => error.into_response(),
            Self::NotRunning { runtime_state } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "the session's sandbox is not running; wake it to browse its files",
                    "code": "sandbox_not_running",
                    "runtime_state": runtime_state,
                })),
            )
                .into_response(),
            Self::Changed { current_version } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "the file changed since it was read",
                    "code": "file_changed",
                    "current_version": current_version,
                })),
            )
                .into_response(),
        }
    }
}

/// How the shim's refusal is answered. A failure's cause is logged, not echoed.
pub(super) fn browse_error(error: BrowseError, session_id: &str) -> FilesError {
    let api = |status, code, message| FilesError::Api(ApiError(status, code, message));
    match error {
        BrowseError::BadPath => api(
            StatusCode::BAD_REQUEST,
            "bad_path",
            "the path leaves the workspace",
        ),
        BrowseError::NotFound => api(StatusCode::NOT_FOUND, "not_found", "nothing is there"),
        BrowseError::NotADirectory => api(
            StatusCode::CONFLICT,
            "not_a_directory",
            "that is not a directory",
        ),
        BrowseError::NotAFile => api(StatusCode::CONFLICT, "not_a_file", "that is not a file"),
        BrowseError::Changed { current_version } => FilesError::Changed { current_version },
        BrowseError::TooLarge => too_large(),
        BrowseError::ShimOutdated => api(
            StatusCode::CONFLICT,
            "shim_outdated",
            "the session's sandbox was started from an image without the Files panel",
        ),
        BrowseError::Failed(cause) => {
            tracing::warn!(%session_id, %cause, "the session's sandbox failed a Files panel request");
            api(
                StatusCode::BAD_GATEWAY,
                "sandbox_error",
                "the session's sandbox could not do that",
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(raw: &str) -> Option<(StatusCode, &'static str)> {
        workspace_path(raw).err().map(|e| (e.0, e.1))
    }

    #[test]
    fn a_path_is_the_workspaces_relative_or_under_slash_workspace() {
        for (raw, normalized) in [
            ("", ""),
            ("/workspace", ""),
            ("/workspace/", ""),
            ("src/main.rs", "src/main.rs"),
            ("/workspace/src/main.rs", "src/main.rs"),
            ("./src//lib/./a.rs", "src/lib/a.rs"),
            ("workspace/a", "workspace/a"),
            ("src/home", "src/home"),
            (".home", ".home"),
            ("homework/a", "homework/a"),
        ] {
            assert_eq!(
                workspace_path(raw).ok().as_deref(),
                Some(normalized),
                "{raw}"
            );
        }
    }

    #[test]
    fn the_harness_home_and_anything_in_it_is_forbidden() {
        for raw in [
            "home",
            "home/",
            "./home/.config/opencode/auth.json",
            "/workspace/home",
            "/workspace//home/.codex/auth.json",
        ] {
            assert_eq!(
                refused(raw),
                Some((StatusCode::FORBIDDEN, "path_forbidden")),
                "{raw}"
            );
        }
    }

    #[test]
    fn a_path_that_climbs_lies_elsewhere_or_is_not_a_path_is_bad() {
        for raw in [
            "..",
            "src/../home",
            "src/../../etc",
            "/workspace/../etc/passwd",
            "/etc/passwd",
            "/workspacefoo/a",
            "//home/x",
            "a\0b",
        ] {
            assert_eq!(
                refused(raw),
                Some((StatusCode::BAD_REQUEST, "bad_path")),
                "{raw}"
            );
        }
        let long = "a/".repeat(MAX_PATH_BYTES);
        assert_eq!(refused(&long), Some((StatusCode::BAD_REQUEST, "bad_path")));
    }

    #[test]
    fn file_activity_is_stamped_at_most_once_a_minute_and_always_well_inside_the_ttl() {
        assert_eq!(activity_throttle_secs(900), Some(60));
        assert_eq!(activity_throttle_secs(120), Some(60));
        assert_eq!(activity_throttle_secs(60), Some(30), "half a short TTL");
        assert_eq!(
            activity_throttle_secs(0),
            None,
            "suspension off: nothing to stamp"
        );
    }

    #[test]
    fn a_file_route_needs_a_file_not_the_workspace() {
        assert!(file_path("").is_err());
        assert!(file_path("/workspace/").is_err());
        assert_eq!(file_path("/workspace/a.rs").ok().as_deref(), Some("a.rs"));
    }

    #[test]
    fn a_download_is_named_after_its_file_whatever_the_name() {
        assert_eq!(
            disposition("src/main.rs"),
            "attachment; filename*=UTF-8''main%2Ers"
        );
        let odd = disposition("dir/a \"b\"\r\né.txt");
        let odd = odd.to_str().unwrap();
        assert!(odd.starts_with("attachment; filename*=UTF-8''a%20%22b%22%0D%0A%C3%A9"));
    }

    #[test]
    fn the_shims_refusals_become_the_panels_errors() {
        let answered = |error| match browse_error(error, "s") {
            FilesError::Api(ApiError(status, code, message)) => (status, code, message),
            _ => panic!("an API error"),
        };
        for (error, status, code) in [
            (BrowseError::BadPath, StatusCode::BAD_REQUEST, "bad_path"),
            (BrowseError::NotFound, StatusCode::NOT_FOUND, "not_found"),
            (
                BrowseError::NotADirectory,
                StatusCode::CONFLICT,
                "not_a_directory",
            ),
            (BrowseError::NotAFile, StatusCode::CONFLICT, "not_a_file"),
            (
                BrowseError::TooLarge,
                StatusCode::PAYLOAD_TOO_LARGE,
                "file_too_large",
            ),
            (
                BrowseError::ShimOutdated,
                StatusCode::CONFLICT,
                "shim_outdated",
            ),
        ] {
            let (got_status, got_code, _) = answered(error);
            assert_eq!((got_status, got_code), (status, code));
        }
        let (status, code, message) = answered(BrowseError::Failed("secret detail".into()));
        assert_eq!((status, code), (StatusCode::BAD_GATEWAY, "sandbox_error"));
        assert!(
            !message.contains("secret"),
            "the cause is logged, not echoed"
        );
        assert!(matches!(
            browse_error(
                BrowseError::Changed {
                    current_version: Some("v2".into())
                },
                "s"
            ),
            FilesError::Changed { current_version: Some(v) } if v == "v2"
        ));
    }
}
