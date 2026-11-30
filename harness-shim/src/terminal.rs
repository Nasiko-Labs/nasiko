//! Files written and commands run on the agent's behalf, for the control plane (TECH-2026-019 §4,
//! §7): `POST /control/write-file`, and `POST /control/terminal/{create,output,wait,kill,release}`.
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
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::sync::watch;

use crate::inspect::confine_any;
use crate::reaper::OwnChild;
use crate::server::{Relay, authorized};

/// Largest file `/control/write-file` takes, in bytes.
const WRITE_CAP: usize = 8 * 1024 * 1024;
/// Output kept per command when the request names no limit, in bytes.
const DEFAULT_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Most commands one shim keeps at once; a terminal is released by the agent when it is done.
const MAX_TERMINALS: usize = 32;
/// Longest one `/control/terminal/wait` holds the request; the server asks again until the
/// command exits.
const WAIT_WINDOW: Duration = Duration::from_secs(20);
/// How long a command's output may keep arriving after it exits before the exit is reported.
const DRAIN_AFTER_EXIT: Duration = Duration::from_secs(2);

pub(crate) fn routes() -> Router<Arc<Relay>> {
    Router::new()
        .route("/control/write-file", post(write_file))
        .route("/control/terminal/create", post(create))
        .route("/control/terminal/output", post(output))
        .route("/control/terminal/wait", post(wait))
        .route("/control/terminal/kill", post(kill))
        .route("/control/terminal/release", post(release))
}

#[derive(Deserialize)]
struct WriteRequest {
    path: String,
    content: String,
}

/// `POST /control/write-file {path, content}`: write the file, creating its directories.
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
    match write(&path, &req.content).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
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
    if registry().len() >= MAX_TERMINALS {
        return (StatusCode::TOO_MANY_REQUESTS, "too many terminals").into_response();
    }
    let env = relay
        .handshake()
        .launch()
        .map(|launch| launch.env)
        .unwrap_or_default();
    let limit = req
        .output_byte_limit
        .and_then(|l| usize::try_from(l).ok())
        .unwrap_or(DEFAULT_OUTPUT_LIMIT);
    match start(&req, &cwd, &env, limit) {
        Ok(terminal_id) => Json(Created { terminal_id }).into_response(),
        Err(e) => (StatusCode::UNPROCESSABLE_ENTITY, e.to_string()).into_response(),
    }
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
    /// The process group to signal; `None` once the command has exited.
    group: Mutex<Option<i32>>,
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

    fn len(&self) -> usize {
        self.lock().len()
    }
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

/// Start `req` in `cwd` and register it; its id.
fn start(
    req: &CreateRequest,
    cwd: &Path,
    env: &HashMap<String, String>,
    limit: usize,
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
        group: Mutex::new(group),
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
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024).unwrap();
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
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024).unwrap();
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
        };
        let id = start(&req, dir.path(), &HashMap::new(), 1024).unwrap();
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
