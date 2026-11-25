//! [`SessionFiles`] over a session sandbox's shim: `POST /control/file` and
//! `POST /control/git-diff` (`oss/harness-shim/src/inspect.rs`), reached the way every control
//! call is, with the provider's routing headers and the shim's bearer.
//!
//! A shim from before these endpoints answers 404; after the first one this stops asking, and
//! the turn's diffs stay as the agent sent them.
//!
//! A turn builds one from the connection it already has; [`attach_running`] builds one outside a
//! turn, for the full-diff route, and only for a sandbox that is running: it never wakes one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};

use nasiko_runtime::{SandboxState, SandboxTransport};

use super::handshake::{control_http, control_url, sanitize_routing, upgrade_headers};
use super::identity::shim_token;
use super::model::SessionRow;
use crate::coding::files::{FileRead, GitDiff, SessionFiles};
use crate::state::AppState;

/// How long a file read may take.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a git diff may take; the shim gives each git command 10 s.
const DIFF_TIMEOUT: Duration = Duration::from_secs(25);

pub(crate) struct ShimFiles {
    http: reqwest::Client,
    ws_url: String,
    routing: Vec<(String, String)>,
    bearer: String,
    /// Cleared when the shim turns out to have no such endpoints.
    supported: AtomicBool,
}

impl ShimFiles {
    pub(crate) fn new(
        http: reqwest::Client,
        ws_url: String,
        routing: Vec<(String, String)>,
        bearer: String,
    ) -> Self {
        Self {
            http,
            ws_url,
            routing,
            bearer,
            supported: AtomicBool::new(true),
        }
    }

    /// The JSON the shim answered `POST /control/<path>` with, or `None`.
    async fn post(&self, path: &str, body: Value, timeout: Duration) -> Option<Value> {
        if !self.supported.load(Ordering::Relaxed) {
            return None;
        }
        let url = control_url(&self.ws_url, path)?;
        let mut request = self.http.post(url).timeout(timeout).json(&body);
        for (name, value) in upgrade_headers(&self.routing, &self.bearer) {
            request = request.header(name, value);
        }
        match request.send().await {
            Ok(resp) if resp.status() == reqwest::StatusCode::NOT_FOUND => {
                tracing::debug!(path, "shim has no workspace reads; diffs stay as sent");
                self.supported.store(false, Ordering::Relaxed);
                None
            }
            Ok(resp) if resp.status().is_success() => resp.json().await.ok(),
            Ok(resp) => {
                tracing::debug!(path, status = %resp.status(), "shim refused a workspace read");
                None
            }
            Err(e) => {
                tracing::debug!(path, error = %e, "shim workspace read failed");
                None
            }
        }
    }
}

impl SessionFiles for ShimFiles {
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FileRead> {
        Box::pin(async move {
            self.post("file", json!({ "path": path }), READ_TIMEOUT)
                .await
                .map_or(FileRead::Unreadable, |answer| file_read(&answer))
        })
    }

    fn git_diff<'a>(&'a self, paths: &'a [String]) -> BoxFuture<'a, GitDiff> {
        Box::pin(async move {
            self.post("git-diff", json!({ "paths": paths }), DIFF_TIMEOUT)
                .await
                .map_or(GitDiff::Unavailable, |answer| git_diff(&answer))
        })
    }
}

/// Why a session's workspace can't be read now.
#[derive(Debug)]
pub(crate) enum Unreachable {
    /// No sandbox, or one that isn't running: a suspended session's files are not read.
    NotRunning,
    /// The provider or the attach failed.
    Failed(String),
}

/// The workspace of `row`'s sandbox, when it is running, through its shim.
pub(crate) async fn attach_running(
    state: &AppState,
    row: &SessionRow,
) -> Result<ShimFiles, Unreachable> {
    if row.sandbox_ref.is_none() {
        return Err(Unreachable::NotRunning);
    }
    let failed = |e: &dyn std::fmt::Display| Unreachable::Failed(e.to_string());
    let handle = row.handle(state.sandbox.kind()).map_err(|e| failed(&e))?;
    match state
        .sandbox
        .status(&handle)
        .await
        .map_err(|e| failed(&e))?
    {
        SandboxState::Running => {}
        _ => return Err(Unreachable::NotRunning),
    }
    let (url, headers, tls) = match state.sandbox.attach(&handle).await {
        Ok(SandboxTransport::WebSocket { url, headers, tls }) => (url, headers, tls),
        Ok(other) => return Err(Unreachable::Failed(format!("sandbox offered {other:?}"))),
        Err(e) => return Err(failed(&e)),
    };
    let http = control_http(&state.http_client, tls.as_ref()).map_err(|e| failed(&e))?;
    let bearer = shim_token(&state.config.agent_jwt_secret, &handle.key).map_err(|e| failed(&e))?;
    Ok(ShimFiles::new(
        http,
        url,
        sanitize_routing(headers, &row.session_id),
        bearer,
    ))
}

/// `/control/file`'s answer.
fn file_read(answer: &Value) -> FileRead {
    match answer.get("state").and_then(Value::as_str) {
        Some("text") => answer
            .get("text")
            .and_then(Value::as_str)
            .map_or(FileRead::Unreadable, |t| FileRead::Text(t.to_owned())),
        Some("missing") => FileRead::Missing,
        _ => FileRead::Unreadable,
    }
}

/// `/control/git-diff`'s answer.
fn git_diff(answer: &Value) -> GitDiff {
    match answer.get("state").and_then(Value::as_str) {
        Some("patch") => GitDiff::Patch {
            patch: answer
                .get("patch")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            truncated: answer
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        },
        Some("no_repo") => GitDiff::NoRepo,
        _ => GitDiff::Unavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shims_answers_are_read() {
        assert_eq!(
            file_read(&json!({"state": "text", "text": "x"})),
            FileRead::Text("x".into())
        );
        assert_eq!(file_read(&json!({"state": "missing"})), FileRead::Missing);
        assert_eq!(
            file_read(&json!({"state": "too_large", "size": 9})),
            FileRead::Unreadable
        );
        assert_eq!(
            git_diff(&json!({"state": "patch", "patch": "p", "truncated": true})),
            GitDiff::Patch {
                patch: "p".into(),
                truncated: true
            }
        );
        assert_eq!(git_diff(&json!({"state": "no_repo"})), GitDiff::NoRepo);
        assert_eq!(git_diff(&json!({})), GitDiff::Unavailable);
    }

    #[tokio::test]
    async fn a_shim_without_the_endpoints_is_asked_once() {
        use axum::Router;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = calls.clone();
        let app = Router::new().fallback(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            async { axum::http::StatusCode::NOT_FOUND }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let files = ShimFiles::new(
            reqwest::Client::new(),
            format!("ws://{addr}/acp"),
            Vec::new(),
            "tok".into(),
        );
        assert_eq!(files.read("a.rs").await, FileRead::Unreadable);
        assert_eq!(files.git_diff(&["a.rs".into()]).await, GitDiff::Unavailable);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}
