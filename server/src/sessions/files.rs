//! [`SessionFiles`] over a session sandbox's shim: `POST /control/file` and
//! `POST /control/git-diff` (`oss/harness-shim/src/inspect.rs`), reached the way every control
//! call is, with the provider's routing headers and the shim's bearer.
//!
//! A shim from before these endpoints answers 404; after the first one this stops asking, and
//! the turn's diffs stay as the agent sent them.
//!
//! A turn builds one from the connection it already has; [`attach_running`] builds one outside a
//! turn, for the full-diff route and the Files panel ([`browse`]), and only for a sandbox that is
//! running: it never wakes one. [`running_shim`] is the same reach for callers with requests of
//! their own (the app preview).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};

use nasiko_runtime::{SandboxState, SandboxTransport, TransportTls};

use super::handshake::{control_http, control_url, sanitize_routing, shim_url, upgrade_headers};
use super::identity::shim_token;
use super::model::SessionRow;
use crate::coding::files::{
    FileRead, GIT_DIFF_PATH_LIMIT, GitDiff, SessionCommands, SessionFiles, TerminalExit,
    TerminalOutput, TerminalSpec,
};
use crate::state::AppState;

mod browse;

pub(crate) use browse::{BrowseError, FileEdit, Listing};

/// How long a file read may take.
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a git diff may take; the shim gives each git command 10 s.
const DIFF_TIMEOUT: Duration = Duration::from_secs(25);
/// Paths one `/control/git-diff` request carries: the shim takes no more (its `MAX_PATHS`) and
/// ignores the rest without saying so.
const SHIM_PATHS_PER_REQUEST: usize = 20;
/// Patch text after which no further request is made. The shim cuts each answer at 1 MB; asking
/// for many chunks of it would put megabytes of patch in memory for one edit.
const PATCH_BUDGET: usize = 1024 * 1024;
/// How long a write or a terminal call may take.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(15);
/// How long one terminal wait may take; the shim holds each for 20 s.
const WAIT_TIMEOUT: Duration = Duration::from_secs(30);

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

    /// `POST /control/<path>` to this sandbox's shim: the one place its control address, the
    /// provider's routing headers and the shim's bearer go on a request. `None` when the sandbox
    /// has no control address.
    fn request(&self, path: &str, timeout: Duration) -> Option<reqwest::RequestBuilder> {
        let url = control_url(&self.ws_url, path)?;
        let mut request = self.http.post(url).timeout(timeout);
        for (name, value) in upgrade_headers(&self.routing, &self.bearer) {
            request = request.header(name, value);
        }
        Some(request)
    }

    /// The JSON the shim answered `POST /control/<path>` with, or `None`.
    async fn post(&self, path: &str, body: Value, timeout: Duration) -> Option<Value> {
        if !self.supported.load(Ordering::Relaxed) {
            return None;
        }
        let request = self.request(path, timeout)?.json(&body);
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

impl ShimFiles {
    /// `POST /control/<path>` for a write or a terminal call: the JSON answered (`None` for an
    /// empty success), or why it failed, in words the agent can read.
    async fn command(
        &self,
        path: &str,
        body: Value,
        timeout: Duration,
    ) -> Result<Option<Value>, String> {
        let resp = self
            .request(path, timeout)
            .ok_or("the sandbox has no control address")?
            .json(&body)
            .send()
            .await
            .map_err(|e| format!("the sandbox could not be reached: {e}"))?;
        let status = resp.status();
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        if status.is_success() {
            return resp
                .json()
                .await
                .map(Some)
                .map_err(|e| format!("the sandbox answered badly: {e}"));
        }
        let detail = resp.text().await.unwrap_or_default();
        Err(match status {
            reqwest::StatusCode::NOT_FOUND if detail.is_empty() => "no such terminal".to_owned(),
            _ if detail.is_empty() => format!("the sandbox refused it ({status})"),
            _ => detail,
        })
    }
}

impl SessionCommands for ShimFiles {
    fn write<'a>(&'a self, path: &'a str, content: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let body = json!({ "path": path, "content": content });
            self.command("write-file", body, COMMAND_TIMEOUT)
                .await
                .map(drop)
        })
    }

    fn create_terminal<'a>(
        &'a self,
        spec: &'a TerminalSpec,
    ) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            let env: Vec<Value> = spec
                .env
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect();
            let body = json!({
                "command": spec.command,
                "args": spec.args,
                "env": env,
                "cwd": spec.cwd,
                "output_byte_limit": spec.output_byte_limit,
                "once_key": spec.once_key,
            });
            let answer = self
                .command("terminal/create", body, COMMAND_TIMEOUT)
                .await?
                .unwrap_or_default();
            answer
                .get("terminal_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| "the sandbox gave no terminal id".to_owned())
        })
    }

    fn terminal_output<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<TerminalOutput, String>> {
        Box::pin(async move {
            let answer = self
                .command(
                    "terminal/output",
                    json!({ "terminal_id": id }),
                    COMMAND_TIMEOUT,
                )
                .await?
                .unwrap_or_default();
            Ok(terminal_output(&answer))
        })
    }

    fn wait_terminal<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<TerminalExit>, String>> {
        Box::pin(async move {
            let answer = self
                .command("terminal/wait", json!({ "terminal_id": id }), WAIT_TIMEOUT)
                .await?
                .unwrap_or_default();
            let exited = answer.get("exited").and_then(Value::as_bool) == Some(true);
            Ok(exited.then(|| terminal_exit(&answer)))
        })
    }

    fn kill_terminal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.command(
                "terminal/kill",
                json!({ "terminal_id": id }),
                COMMAND_TIMEOUT,
            )
            .await
            .map(drop)
        })
    }

    fn release_terminal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.command(
                "terminal/release",
                json!({ "terminal_id": id }),
                COMMAND_TIMEOUT,
            )
            .await
            .map(drop)
        })
    }

    fn started_terminal<'a>(&'a self, once_key: &'a str) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let body = json!({ "once_key": once_key });
            let answer = self
                .command("terminal/started", body, COMMAND_TIMEOUT)
                .await
                .ok()??;
            answer
                .get("terminal_id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
    }
}

/// `/control/terminal/output`'s answer.
fn terminal_output(answer: &Value) -> TerminalOutput {
    TerminalOutput {
        output: answer
            .get("output")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        truncated: answer
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        stderr_lines: answer
            .get("stderr_lines")
            .and_then(Value::as_array)
            .map(|lines| {
                lines
                    .iter()
                    .filter_map(Value::as_u64)
                    .filter_map(|n| usize::try_from(n).ok())
                    .collect()
            })
            .unwrap_or_default(),
        exit: answer
            .get("exit_status")
            .filter(|e| e.is_object())
            .map(terminal_exit),
    }
}

/// An exit status as the shim writes it: `{exit_code, signal}`.
fn terminal_exit(answer: &Value) -> TerminalExit {
    TerminalExit {
        exit_code: answer
            .get("exit_code")
            .and_then(Value::as_i64)
            .and_then(|c| i32::try_from(c).ok()),
        signal: answer
            .get("signal")
            .and_then(Value::as_str)
            .map(str::to_owned),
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
        Box::pin(self.git_diff_in_chunks(paths))
    }
}

impl ShimFiles {
    /// Git's diff of `paths` (at most [`GIT_DIFF_PATH_LIMIT`]), asked of the shim a request's worth
    /// at a time and put together in order. No paths is the whole workspace, one request. The answer
    /// is `truncated` when the patch filled [`PATCH_BUDGET`] before every chunk was asked for;
    /// there is no repository if a chunk says so; and a chunk that cannot be answered makes the
    /// whole answer unavailable, so a partial patch is never taken for the whole.
    async fn git_diff_in_chunks(&self, paths: &[String]) -> GitDiff {
        if paths.is_empty() {
            return self.git_diff_request(paths).await;
        }
        let asked = &paths[..paths.len().min(GIT_DIFF_PATH_LIMIT)];
        let mut chunks = asked.chunks(SHIM_PATHS_PER_REQUEST).peekable();
        let (mut patch, mut truncated) = (String::new(), false);
        while let Some(chunk) = chunks.next() {
            match self.git_diff_request(chunk).await {
                GitDiff::Patch {
                    patch: more,
                    truncated: cut,
                } => {
                    if !patch.is_empty() && !patch.ends_with('\n') {
                        patch.push('\n');
                    }
                    patch.push_str(&more);
                    truncated |= cut;
                }
                other => return other,
            }
            if patch.len() >= PATCH_BUDGET && chunks.peek().is_some() {
                truncated = true;
                break;
            }
        }
        GitDiff::Patch { patch, truncated }
    }

    /// One `/control/git-diff` request.
    async fn git_diff_request(&self, paths: &[String]) -> GitDiff {
        self.post("git-diff", json!({ "paths": paths }), DIFF_TIMEOUT)
            .await
            .map_or(GitDiff::Unavailable, |answer| git_diff(&answer))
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
    let shim = running_shim(state, row).await?;
    let http = control_http(&state.http_client, shim.tls.as_ref())
        .map_err(|e| Unreachable::Failed(e.to_string()))?;
    Ok(ShimFiles::new(http, shim.ws_url, shim.routing, shim.bearer))
}

/// Where a running sandbox's shim is reached, and what a request to it carries: the provider's
/// routing headers, its TLS material and the shim's bearer.
pub(crate) struct ShimAddress {
    ws_url: String,
    routing: Vec<(String, String)>,
    pub(crate) tls: Option<TransportTls>,
    bearer: String,
}

impl ShimAddress {
    /// The shim's URL for `path` (`control/ports`, `preview/5173/`) as a client sends it: dot
    /// segments resolved. `None` when the sandbox has no control address.
    pub(crate) fn url(&self, path: &str) -> Option<reqwest::Url> {
        reqwest::Url::parse(&shim_url(&self.ws_url, path)?).ok()
    }

    /// `method` to `url`, sent by `http`, carrying `headers` and then the routing headers and the
    /// bearer, which replace any header of the same name.
    pub(crate) fn request(
        &self,
        http: &reqwest::Client,
        method: reqwest::Method,
        url: reqwest::Url,
        mut headers: reqwest::header::HeaderMap,
    ) -> reqwest::RequestBuilder {
        let routed = upgrade_headers(&self.routing, &self.bearer);
        for (name, _) in &routed {
            headers.remove(name.as_str());
        }
        let request = http.request(method, url).headers(headers);
        routed.into_iter().fold(request, |request, (name, value)| {
            request.header(name, value)
        })
    }
}

/// The shim of `row`'s sandbox, when the sandbox is running. It never wakes one.
pub(crate) async fn running_shim(
    state: &AppState,
    row: &SessionRow,
) -> Result<ShimAddress, Unreachable> {
    if row.sandbox_ref.is_none() || suspended_by_row(row) {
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
    let (ws_url, headers, tls) = match state.sandbox.attach(&handle).await {
        Ok(SandboxTransport::WebSocket { url, headers, tls }) => (url, headers, tls),
        Ok(other) => return Err(Unreachable::Failed(format!("sandbox offered {other:?}"))),
        Err(e) => return Err(failed(&e)),
    };
    let bearer = shim_token(&state.config.agent_jwt_secret, &handle.key).map_err(|e| failed(&e))?;
    Ok(ShimAddress {
        ws_url,
        routing: sanitize_routing(headers, &row.session_id),
        tls,
        bearer,
    })
}

/// Whether the session's own row says its sandbox is suspended or being suspended. The row is
/// asked before the provider: one just told to stop a sandbox may not answer for it at all (a pod
/// on its way out), and that is "not running", never a failure.
fn suspended_by_row(row: &SessionRow) -> bool {
    matches!(row.runtime_state.as_str(), "parked" | "stopping")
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

    #[test]
    fn the_shims_terminal_answers_are_read() {
        let out = terminal_output(&json!({
            "output": "a\nerr", "truncated": false, "stderr_lines": [2],
            "exit_status": {"exit_code": 1, "signal": null}
        }));
        assert_eq!(out.output, "a\nerr");
        assert_eq!(out.stderr_lines, [2]);
        assert_eq!(
            out.exit,
            Some(TerminalExit {
                exit_code: Some(1),
                signal: None
            })
        );
        let running = terminal_output(
            &json!({"output": "", "truncated": false, "stderr_lines": [], "exit_status": null}),
        );
        assert_eq!(running.exit, None);
        let killed =
            terminal_exit(&json!({"exited": true, "exit_code": null, "signal": "SIGKILL"}));
        assert_eq!(killed.signal.as_deref(), Some("SIGKILL"));
    }

    /// Every request a fake shim got at `/control/git-diff`, as the paths it named.
    type Requests = std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>;

    /// A shim that answers each `/control/git-diff` with `answer(index, paths)` and records the
    /// paths of every request.
    async fn git_shim(
        answer: impl Fn(usize, &[String]) -> Value + Send + Sync + 'static,
    ) -> (ShimFiles, Requests) {
        use axum::{Json, Router, routing::post};
        let requests: Requests = Default::default();
        let (recorded, answer) = (requests.clone(), std::sync::Arc::new(answer));
        let app = Router::new().route(
            "/control/git-diff",
            post(move |Json(body): Json<Value>| {
                let (recorded, answer) = (recorded.clone(), answer.clone());
                async move {
                    let paths: Vec<String> = body["paths"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|p| p.as_str().map(str::to_owned))
                                .collect()
                        })
                        .unwrap_or_default();
                    let index = {
                        let mut seen = recorded.lock().unwrap();
                        seen.push(paths.clone());
                        seen.len() - 1
                    };
                    Json(answer(index, &paths))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let files = ShimFiles::new(
            reqwest::Client::new(),
            format!("ws://{addr}/acp"),
            Vec::new(),
            "tok".into(),
        );
        (files, requests)
    }

    fn names(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("p{i:03}.rs")).collect()
    }

    /// A one-line change to each of `paths`, as git writes it.
    fn patch_of(paths: &[String]) -> String {
        paths
            .iter()
            .map(|p| {
                format!("diff --git a/{p} b/{p}\n--- a/{p}\n+++ b/{p}\n@@ -1,1 +1,1 @@\n-x\n+y\n")
            })
            .collect()
    }

    fn patch_answer(patch: String) -> Value {
        json!({"state": "patch", "patch": patch, "truncated": false})
    }

    fn sizes(requests: &Requests) -> Vec<usize> {
        requests.lock().unwrap().iter().map(Vec::len).collect()
    }

    #[tokio::test]
    async fn more_paths_than_the_shim_takes_go_in_requests_of_at_most_twenty_and_come_back_as_one_patch()
     {
        let (files, requests) = git_shim(|_, paths| patch_answer(patch_of(paths))).await;
        let asked = names(45);
        let GitDiff::Patch { patch, truncated } = files.git_diff(&asked).await else {
            panic!("a patch");
        };
        assert_eq!(sizes(&requests), [20, 20, 5]);
        assert!(!truncated);
        let got: Vec<String> = crate::coding::args::parse_patch(&patch)
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(got, asked, "every path, in the order asked");
    }

    #[tokio::test]
    async fn a_few_paths_or_none_are_one_request_as_before() {
        let (files, requests) = git_shim(|_, paths| patch_answer(patch_of(paths))).await;
        files.git_diff(&names(3)).await;
        files.git_diff(&[]).await;
        assert_eq!(
            sizes(&requests),
            [3, 0],
            "no paths is the whole workspace, still one request"
        );
    }

    #[tokio::test]
    async fn no_more_than_the_limit_is_asked() {
        let (files, requests) = git_shim(|_, paths| patch_answer(patch_of(paths))).await;
        files.git_diff(&names(250)).await;
        let asked: usize = sizes(&requests).iter().sum();
        assert_eq!(asked, crate::coding::files::GIT_DIFF_PATH_LIMIT);
    }

    #[tokio::test]
    async fn no_repository_in_a_chunk_is_no_repository() {
        let (files, requests) = git_shim(|_, _| json!({"state": "no_repo"})).await;
        assert_eq!(files.git_diff(&names(45)).await, GitDiff::NoRepo);
        assert_eq!(
            sizes(&requests),
            [20],
            "nothing more is asked once there is no repository"
        );
    }

    #[tokio::test]
    async fn a_chunk_that_fails_makes_the_whole_answer_unavailable() {
        let (files, _) = git_shim(|i, paths| {
            if i == 1 {
                json!({})
            } else {
                patch_answer(patch_of(paths))
            }
        })
        .await;
        assert_eq!(
            files.git_diff(&names(45)).await,
            GitDiff::Unavailable,
            "a partial patch is never passed on as the answer"
        );
    }

    #[tokio::test]
    async fn a_patch_past_the_budget_stops_the_asking_and_says_it_was_cut() {
        let big = format!("{}\n", "z".repeat(600 * 1024));
        let (files, requests) = git_shim(move |_, _| patch_answer(big.clone())).await;
        let GitDiff::Patch { truncated, .. } = files.git_diff(&names(60)).await else {
            panic!("a patch");
        };
        assert!(truncated);
        assert_eq!(
            sizes(&requests).len(),
            2,
            "two answers filled the budget; the third was not asked for"
        );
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
