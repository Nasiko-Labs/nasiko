//! Files written and commands run on the agent's behalf, for the control plane (TECH-2026-019 §4,
//! §7): `POST /control/write-file`, and `POST /control/terminal/{create,output,wait,kill,release}`.
//! The Files panel's edits are written here too, each against the file's version (`if_version`).
//!
//! An agent that is offered ACP's file and terminal client methods asks the client to write a file
//! or run a command instead of doing it itself. The server answers those requests, holding them to
//! the session's mode first, and does the work here, inside the session's sandbox: so a write the
//! mode refuses never happens, and a command's output and exit status reach the server.
//!
//! A command runs with the harness's environment (`child::with_harness_env`) in its own process
//! group, so a kill stops what it started too. Its output is one stream, in the order it arrived,
//! with the lines that came from stderr marked (`stderr_lines`), and is cut from the front once it
//! passes the request's byte limit.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::inspect::confine_any;
use crate::reaper::OwnChild;
use crate::server::{Relay, authorized};
use crate::version::{Edit, EditOutcome};

/// Largest file `/control/write-file` takes, in bytes.
const WRITE_CAP: usize = 8 * 1024 * 1024;
/// Largest `/control/write-file` request: the content JSON-escaped (quotes and newlines take two
/// bytes) and the rest of the body. Without it axum's default, 2 MiB, would refuse a file well
/// under [`WRITE_CAP`].
const WRITE_BODY_CAP: usize = 2 * WRITE_CAP + 64 * 1024;
/// Output kept per command when the request names no limit, in bytes; also the most a request
/// may ask for, since the agent picks the limit and every byte of it is held in memory.
const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Most commands one shim keeps at once; a terminal is released by the agent when it is done. A
/// command that exited at least [`READ_AFTER_EXIT`] ago but was not released gives up its place to a
/// new one (the oldest first), so a turn that never releases its terminals cannot fill it for good.
const MAX_TERMINALS: usize = 32;
/// Longest one `/control/terminal/wait` holds the request; the server asks again until the
/// command exits.
const WAIT_WINDOW: Duration = Duration::from_secs(20);
/// How long an exited command's terminal is kept for the agent to read its output, even when its
/// place is wanted: ACP's agent waits for the exit, then reads the output, then releases.
const READ_AFTER_EXIT: Duration = Duration::from_secs(60);
/// How long a command's output may keep arriving after it exits before the exit is reported.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);

pub(crate) fn routes() -> Router<Arc<Relay>> {
    Router::new()
        .route(
            "/control/write-file",
            post(write_file).layer(DefaultBodyLimit::max(WRITE_BODY_CAP)),
        )
        .route("/control/terminal/create", post(create))
        .route("/control/terminal/started", post(started))
        .route("/control/terminal/output", post(output))
        .route("/control/terminal/wait", post(wait))
        .route("/control/terminal/kill", post(kill))
        .route("/control/terminal/release", post(release))
}

#[derive(Deserialize)]
struct WriteRequest {
    path: String,
    content: String,
    /// The [version](crate::version) the content was edited against (the Files panel's edits;
    /// `""`: there must be no file yet). Absent: the file is written whatever is there, as an
    /// agent's `fs/write_text_file` is.
    if_version: Option<String>,
}

/// `POST /control/write-file {path, content, if_version?}`: write the file, creating its
/// directories. Without `if_version`, `204`. With it, `200 {"version"}` (the new version), or
/// `409 {"error": "version_mismatch", "current_version"}` when the file is no longer at it.
async fn write_file(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<WriteRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if req.content.len() > WRITE_CAP {
        return (StatusCode::PAYLOAD_TOO_LARGE, "file is too large").into_response();
    }
    let Some(path) = confine_any(&relay.handshake().roots(), &req.path) else {
        return (StatusCode::BAD_REQUEST, "path is outside the workspace").into_response();
    };
    let Some(if_version) = req.if_version else {
        return match write(&path, &req.content).await {
            Ok(()) => StatusCode::NO_CONTENT.into_response(),
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        };
    };
    write_edit(Edit {
        path,
        content: req.content,
        if_version,
    })
    .await
}

/// Apply `edit`: `200` with the file's new version, or `409` with the version it is at now.
async fn write_edit(edit: Edit) -> Response {
    match edit.apply().await {
        Ok(EditOutcome::Written { version }) => Json(json!({ "version": version })).into_response(),
        Ok(EditOutcome::Conflict { current_version }) => (
            StatusCode::CONFLICT,
            Json(json!({ "error": "version_mismatch", "current_version": current_version })),
        )
            .into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn write(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        tokio::fs::create_dir_all(dir).await?;
    }
    tokio::fs::write(path, content).await
}

#[derive(Deserialize)]
struct EnvVar {
    name: String,
    value: String,
}

#[derive(Deserialize)]
struct CreateRequest {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<EnvVar>,
    cwd: Option<String>,
    output_byte_limit: Option<u64>,
    /// Names the agent's request (its JSON-RPC id): the shim hands a request it never saw answered
    /// to the next client too, and a request asked twice starts one command.
    #[serde(default)]
    once_key: Option<String>,
}

#[derive(Serialize)]
struct Created {
    terminal_id: String,
}

/// `POST /control/terminal/create`: start the command and answer with its terminal id.
async fn create(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<CreateRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mount = relay.handshake().mount().to_path_buf();
    let cwd = match req.cwd.as_deref() {
        Some(cwd) => match confine_any(&relay.handshake().roots(), cwd) {
            Some(cwd) => cwd,
            None => {
                return (StatusCode::BAD_REQUEST, "cwd is outside the workspace").into_response();
            }
        },
        None => mount,
    };
    // A request id is the harness child's own: another child may use it again.
    let once_key = req
        .once_key
        .as_ref()
        .map(|key| format!("{}:{key}", relay.handshake().generation()));
    if let Some(terminal_id) = once_key.as_deref().and_then(|key| registry().by_key(key)) {
        return Json(Created { terminal_id }).into_response();
    }
    if !registry().make_room(MAX_TERMINALS, READ_AFTER_EXIT) {
        return (StatusCode::TOO_MANY_REQUESTS, "too many terminals").into_response();
    }
    let env = relay
        .handshake()
        .launch()
        .map(|launch| launch.env)
        .unwrap_or_default();
    match start(
        &req,
        &cwd,
        &env,
        output_limit(req.output_byte_limit),
        once_key,
    ) {
        Ok(terminal_id) => Json(Created { terminal_id }).into_response(),
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
}

#[derive(Deserialize)]
struct StartedRequest {
    once_key: String,
}

/// `POST /control/terminal/started`: the terminal the agent's request `once_key` (as `create` took
/// it) started, `404` when none did, so a request handed over again is not judged or run twice.
async fn started(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<StartedRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let key = format!("{}:{}", relay.handshake().generation(), req.once_key);
    match registry().by_key(&key) {
        Some(terminal_id) => Json(Created { terminal_id }).into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// The output a command keeps: what the agent asked for, at most [`DEFAULT_OUTPUT_LIMIT`].
fn output_limit(asked: Option<u64>) -> usize {
    asked
        .and_then(|l| usize::try_from(l).ok())
        .map_or(DEFAULT_OUTPUT_LIMIT, |l| l.min(DEFAULT_OUTPUT_LIMIT))
}

#[derive(Deserialize)]
struct TerminalRequest {
    terminal_id: String,
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct Exit {
    exit_code: Option<i32>,
    signal: Option<String>,
}

#[derive(Serialize)]
struct OutputReply {
    output: String,
    truncated: bool,
    /// The 1-based lines of `output` that came from stderr.
    stderr_lines: Vec<usize>,
    exit_status: Option<Exit>,
}

/// `POST /control/terminal/output`: what the command has written so far, and how it ended.
async fn output(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<TerminalRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(terminal) = registry().get(&req.terminal_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let out = terminal.lock_output();
    Json(OutputReply {
        output: out.text(),
        truncated: out.truncated,
        stderr_lines: out.stderr_lines(),
        exit_status: terminal.exit.borrow().clone(),
    })
    .into_response()
}

#[derive(Serialize)]
struct WaitReply {
    exited: bool,
    #[serde(flatten)]
    exit: Option<Exit>,
}

/// `POST /control/terminal/wait`: how the command ended, waiting up to [`WAIT_WINDOW`] for it;
/// `exited: false` when it is still running.
async fn wait(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<TerminalRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(terminal) = registry().get(&req.terminal_id) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let mut exit = terminal.exit.subscribe();
    let ended = tokio::time::timeout(WAIT_WINDOW, exit.wait_for(Option::is_some)).await;
    let exit = match ended {
        Ok(Ok(exit)) => exit.clone(),
        _ => None,
    };
    Json(WaitReply {
        exited: exit.is_some(),
        exit,
    })
    .into_response()
}

/// `POST /control/terminal/kill`: stop the command and what it started; the terminal stays, so
/// its output can still be read.
async fn kill(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<TerminalRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match registry().get(&req.terminal_id) {
        Some(terminal) => {
            terminal.kill();
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// `POST /control/terminal/release`: stop the command if it still runs and forget the terminal.
async fn release(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<TerminalRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    match registry().remove(&req.terminal_id) {
        Some(terminal) => {
            terminal.kill();
            StatusCode::NO_CONTENT.into_response()
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// One command run on the agent's behalf.
struct Terminal {
    output: Mutex<Output>,
    exit: watch::Sender<Option<Exit>>,
    /// When the command's exit was reported; unset while it runs.
    exited_at: OnceLock<std::time::Instant>,
    /// The process group to signal; `None` once the command has exited.
    group: Mutex<Option<i32>>,
    /// The request that started it, as [`CreateRequest::once_key`] names it with the child's
    /// generation.
    once_key: Option<String>,
}

impl Terminal {
    fn lock_output(&self) -> MutexGuard<'_, Output> {
        self.output.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// SIGKILL the command's process group, if it still runs.
    fn kill(&self) {
        let group = *self.group.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(group) = group.filter(|g| *g > 1) {
            // SAFETY: `kill` takes no pointers; a negative pid names the process group, which is
            // the command's own (it was started as the leader of a new group).
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
}

/// The shim's terminals, by id.
struct Registry(Mutex<HashMap<String, Arc<Terminal>>>);

impl Registry {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<Terminal>>> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn get(&self, id: &str) -> Option<Arc<Terminal>> {
        self.lock().get(id).cloned()
    }

    fn remove(&self, id: &str) -> Option<Arc<Terminal>> {
        self.lock().remove(id)
    }

    /// The terminal the request `key` started, if it is still here.
    fn by_key(&self, key: &str) -> Option<String> {
        self.lock()
            .iter()
            .find(|(_, terminal)| terminal.once_key.as_deref() == Some(key))
            .map(|(id, _)| id.clone())
    }

    /// Whether there is room for one more terminal under `max`, forgetting ones whose command
    /// exited at least `read_after_exit` ago (the oldest first) to make it. `false` when `max`
    /// commands are still running or were only just left to be read.
    fn make_room(&self, max: usize, read_after_exit: Duration) -> bool {
        let mut terminals = self.lock();
        if terminals.len() < max {
            return true;
        }
        let mut exited: Vec<(u64, String)> = terminals
            .iter()
            .filter(|(_, terminal)| {
                terminal
                    .exited_at
                    .get()
                    .is_some_and(|at| at.elapsed() >= read_after_exit)
            })
            .map(|(id, _)| (id_number(id), id.clone()))
            .collect();
        exited.sort_unstable();
        let excess = terminals.len() + 1 - max;
        for (_, id) in exited.into_iter().take(excess) {
            terminals.remove(&id);
        }
        terminals.len() < max
    }
}

/// The number in a terminal id (`term_<n>`), which grows with every terminal started.
fn id_number(id: &str) -> u64 {
    id.strip_prefix("term_")
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

/// The process for `req`. A command with arguments runs as that program; one without is a shell
/// line, as ACP clients run it (Claude Code's adapter sends its `Bash` tool's whole command line
/// this way), so it runs under `sh -c`.
fn program(req: &CreateRequest) -> Command {
    if req.args.is_empty() {
        let mut shell = Command::new("sh");
        shell.arg("-c").arg(&req.command);
        shell
    } else {
        let mut direct = Command::new(&req.command);
        direct.args(&req.args);
        direct
    }
}

fn registry() -> &'static Registry {
    static TERMINALS: OnceLock<Registry> = OnceLock::new();
    TERMINALS.get_or_init(|| Registry(Mutex::new(HashMap::new())))
}

/// Start `req` in `cwd` and register it, started by the request `once_key`; its id.
fn start(
    req: &CreateRequest,
    cwd: &Path,
    env: &HashMap<String, String>,
    limit: usize,
    once_key: Option<String>,
) -> std::io::Result<String> {
    let mut command = program(req);
    command.current_dir(cwd);
    crate::child::with_harness_env(&mut command, env);
    command
        .envs(req.env.iter().map(|v| (&v.name, &v.value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Its own process group, so a kill reaches whatever it starts.
        .process_group(0);
    let mut child = OwnChild::spawn(&mut command)?;
    let stdout = child.take_stdout();
    let stderr = child.take_stderr();
    let group = child.id().and_then(|pid| i32::try_from(pid).ok());
    let terminal = Arc::new(Terminal {
        output: Mutex::new(Output::new(limit)),
        exit: watch::Sender::new(None),
        exited_at: OnceLock::new(),
        group: Mutex::new(group),
        once_key,
    });
    let readers = [
        stdout.map(|s| tokio::spawn(read_into(s, terminal.clone(), false))),
        stderr.map(|s| tokio::spawn(read_into(s, terminal.clone(), true))),
    ];
    let waiter = terminal.clone();
    tokio::spawn(async move {
        let status = child.wait().await;
        // What the pipes still carry belongs to this command. A process it left running in the
        // background can hold them open forever, so the exit is not held back for long.
        for reader in readers.into_iter().flatten() {
            let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, reader).await;
        }
        *waiter.group.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let _ = waiter.exited_at.set(std::time::Instant::now());
        waiter.exit.send_replace(Some(exit_of(status)));
    });
    let id = format!("term_{}", next_id());
    registry().lock().insert(id.clone(), terminal);
    Ok(id)
}

fn next_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

async fn read_into(mut pipe: impl AsyncRead + Unpin, terminal: Arc<Terminal>, stderr: bool) {
    let mut buf = vec![0u8; 8192];
    loop {
        match pipe.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => terminal
                .lock_output()
                .push(&String::from_utf8_lossy(&buf[..n]), stderr),
        }
    }
}

fn exit_of(status: std::io::Result<std::process::ExitStatus>) -> Exit {
    use std::os::unix::process::ExitStatusExt;
    match status {
        Ok(status) => Exit {
            exit_code: status.code(),
            signal: status.signal().map(signal_name),
        },
        Err(_) => Exit {
            exit_code: None,
            signal: None,
        },
    }
}

/// The conventional name of a signal number, as ACP reports a killed process.
fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGQUIT => "SIGQUIT".to_owned(),
        libc::SIGABRT => "SIGABRT".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGSEGV => "SIGSEGV".to_owned(),
        libc::SIGPIPE => "SIGPIPE".to_owned(),
        libc::SIGTERM => "SIGTERM".to_owned(),
        other => format!("SIG{other}"),
    }
}

/// A command's output as one stream of lines, each marked when stderr wrote to it, kept within a
/// byte limit by dropping from the front.
struct Output {
    /// The lines so far; the last is the one still being written (empty after a newline).
    lines: VecDeque<Line>,
    bytes: usize,
    limit: usize,
    truncated: bool,
}

struct Line {
    text: String,
    stderr: bool,
}

impl Output {
    fn new(limit: usize) -> Self {
        let mut lines = VecDeque::new();
        lines.push_back(Line {
            text: String::new(),
            stderr: false,
        });
        Self {
            lines,
            bytes: 0,
            limit,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &str, stderr: bool) {
        let mut parts = chunk.split('\n');
        if let Some(first) = parts.next() {
            self.extend_last(first, stderr);
        }
        for part in parts {
            self.bytes += 1; // the newline
            self.lines.push_back(Line {
                text: String::new(),
                stderr: false,
            });
            self.extend_last(part, stderr);
        }
        self.trim();
    }

    fn extend_last(&mut self, text: &str, stderr: bool) {
        if text.is_empty() {
            return;
        }
        let last = self.lines.back_mut().expect("there is always a last line");
        last.text.push_str(text);
        last.stderr |= stderr;
        self.bytes += text.len();
    }

    /// Drop whole lines from the front until the output fits; a single line longer than the limit
    /// keeps its end.
    fn trim(&mut self) {
        while self.bytes > self.limit && self.lines.len() > 1 {
            let first = self.lines.pop_front().expect("more than one line");
            self.bytes -= first.text.len() + 1;
            self.truncated = true;
        }
        if self.bytes > self.limit {
            let last = self.lines.back_mut().expect("there is always a last line");
            let mut cut = last.text.len() - self.limit;
            while !last.text.is_char_boundary(cut) {
                cut += 1;
            }
            last.text.drain(..cut);
            self.bytes = last.text.len();
            self.truncated = true;
        }
    }

    fn text(&self) -> String {
        self.lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn stderr_lines(&self) -> Vec<usize> {
        self.lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.stderr)
            .map(|(i, _)| i + 1)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_keeps_the_order_and_marks_stderr_lines() {
        let mut out = Output::new(1024);
        out.push("compiling\n", false);
        out.push("error: x", true);
        out.push(" failed\ndone\n", false);
        assert_eq!(out.text(), "compiling\nerror: x failed\ndone\n");
        assert_eq!(out.stderr_lines(), [2]);
        assert!(!out.truncated);
    }

    #[test]
    fn output_past_the_limit_drops_the_oldest_lines() {
        let mut out = Output::new(10);
        out.push("first\nsecond\nthird\n", false);
        assert!(out.truncated);
        assert!(out.text().len() <= 10, "{:?}", out.text());
        assert!(out.text().contains("third"));
    }

    #[test]
    fn an_agents_output_limit_is_held_to_the_default() {
        assert_eq!(output_limit(None), DEFAULT_OUTPUT_LIMIT);
        assert_eq!(output_limit(Some(10)), 10);
        assert_eq!(output_limit(Some(u64::MAX)), DEFAULT_OUTPUT_LIMIT);
    }

    /// Terminals whose command exited a while ago and that the agent never released give their
    /// places to new ones, oldest first. Running ones, and ones that only just exited (whose output
    /// the agent may be about to read), keep theirs.
    #[test]
    fn long_exited_terminals_make_room_and_running_or_just_exited_ones_do_not() {
        const READ: Duration = Duration::from_secs(60);
        // `None`: still running; `Some(d)`: exited `d` ago.
        let terminal = |exited_ago: Option<Duration>| {
            let exited_at = OnceLock::new();
            if let Some(ago) = exited_ago {
                let _ = exited_at.set(std::time::Instant::now().checked_sub(ago).unwrap());
            }
            Arc::new(Terminal {
                output: Mutex::new(Output::new(16)),
                exit: watch::Sender::new(exited_ago.map(|_| Exit {
                    exit_code: Some(0),
                    signal: None,
                })),
                exited_at,
                group: Mutex::new(None),
                once_key: None,
            })
        };
        let long_ago = Some(READ * 2);
        let registry = Registry(Mutex::new(HashMap::new()));
        registry.lock().insert("term_1".into(), terminal(long_ago));
        registry.lock().insert("term_2".into(), terminal(None));
        registry.lock().insert("term_10".into(), terminal(long_ago));
        assert!(registry.make_room(3, READ));
        assert!(
            registry.get("term_1").is_none(),
            "the oldest long-exited one goes"
        );
        assert!(registry.get("term_10").is_some());
        assert!(registry.get("term_2").is_some(), "a running one stays");

        // A command that has only just exited keeps its place for the agent to read it.
        registry
            .lock()
            .insert("term_11".into(), terminal(Some(Duration::ZERO)));
        registry.lock().remove("term_10");
        registry.lock().insert("term_12".into(), terminal(None));
        assert!(
            !registry.make_room(3, READ),
            "running and just-exited fill it"
        );
        assert!(registry.get("term_11").is_some());
        assert_eq!(registry.lock().len(), 3);
    }

    /// A terminal is found by the request that started it, so the same request asked again gets
    /// the same terminal rather than a second command.
    #[test]
    fn a_terminal_is_found_by_the_request_that_started_it() {
        let registry = Registry(Mutex::new(HashMap::new()));
        let keyed = |key: Option<&str>| {
            Arc::new(Terminal {
                output: Mutex::new(Output::new(16)),
                exit: watch::Sender::new(None),
                exited_at: OnceLock::new(),
                group: Mutex::new(None),
                once_key: key.map(str::to_owned),
            })
        };
        registry
            .lock()
            .insert("term_1".into(), keyed(Some("1:\"w-term\"")));
        registry.lock().insert("term_2".into(), keyed(None));
        assert_eq!(registry.by_key("1:\"w-term\"").as_deref(), Some("term_1"));
        assert_eq!(
            registry.by_key("2:\"w-term\""),
            None,
            "another child's request"
        );
    }

    #[test]
    fn one_long_line_keeps_its_end() {
        let mut out = Output::new(4);
        out.push("abcdefgh", false);
        assert_eq!(out.text(), "efgh");
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn a_command_runs_and_reports_its_output_and_exit() {
        let dir = tempfile::tempdir().unwrap();
        let req = CreateRequest {
            command: "sh".into(),
            args: vec!["-c".into(), "echo out; echo err >&2; exit 3".into()],
            env: vec![],
            cwd: None,
            output_byte_limit: None,
            once_key: None,
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024, None).unwrap();
        let terminal = registry().get(&id).unwrap();
        let exit = terminal
            .exit
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(exit.exit_code, Some(3));
        let out = terminal.lock_output();
        assert!(out.text().contains("out") && out.text().contains("err"));
        assert_eq!(out.stderr_lines().len(), 1);
        drop(out);
        registry().remove(&id);
    }

    #[tokio::test]
    async fn a_command_line_with_no_arguments_runs_in_a_shell() {
        // Claude Code's adapter: `{command: "<shell line>"}`, no args.
        let dir = tempfile::tempdir().unwrap();
        let req = CreateRequest {
            command: "echo one && echo two | tr a-z A-Z; exit 4".into(),
            args: vec![],
            env: vec![],
            cwd: None,
            output_byte_limit: None,
            once_key: None,
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024, None).unwrap();
        let terminal = registry().get(&id).unwrap();
        let exit = terminal
            .exit
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(exit.exit_code, Some(4));
        let out = terminal.lock_output();
        assert!(
            out.text().contains("one") && out.text().contains("TWO"),
            "{:?}",
            out.text()
        );
        drop(out);
        registry().remove(&id);
    }

    #[tokio::test]
    async fn a_killed_command_reports_its_signal() {
        let dir = tempfile::tempdir().unwrap();
        let req = CreateRequest {
            command: "sleep".into(),
            args: vec!["30".into()],
            env: vec![],
            cwd: None,
            output_byte_limit: None,
            once_key: None,
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024, None).unwrap();
        let terminal = registry().get(&id).unwrap();
        terminal.kill();
        let exit = terminal
            .exit
            .subscribe()
            .wait_for(Option::is_some)
            .await
            .unwrap()
            .clone()
            .unwrap();
        assert_eq!(exit.exit_code, None);
        assert_eq!(exit.signal.as_deref(), Some("SIGKILL"));
        registry().remove(&id);
    }

    #[tokio::test]
    async fn a_write_creates_its_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a/b/c.txt");
        write(&path, "hi").await.unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "hi");
    }
}
