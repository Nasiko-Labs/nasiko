//! Records the frames a real coding-agent adapter sends for file-changing tool calls, so a
//! hermetic test can later feed them to the card renderer (`coding::args::render_args`).
//!
//! The adapter runs in Docker, its model is a scripted server on this host that makes the tool
//! calls named in a script, and every permission request is approved once through Nasiko's
//! `ask` gate, as a person would. What is recorded is the adapter's own stdout, read from the wire
//! through a `tee`, not a re-serialization of Nasiko's parsed types: the `session/update`
//! notifications and the `session/request_permission` requests of each scenario's tool call,
//! as the adapter wrote them.
//!
//! Ignored by default: it needs Docker and the harness image, and it writes fixtures only when
//! `NASIKO_RECORD_FIXTURES` names a directory (otherwise it runs, checks what it captured, and
//! writes nothing). See `tests/fixtures/adapter_captures/README.md` for provenance and how to
//! re-record:
//!
//!   NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
//!   NASIKO_OPENCODE_IMAGE=nasiko/harness-opencode:0.1.0 \
//!   cargo test -p nasiko-server --test real_adapter_captures -- --ignored --test-threads=1

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use futures::future::BoxFuture;
use nasiko_acp_client::sdk::v1::schema::SelectedPermissionOutcome;
use nasiko_acp_client::{
    AcpConnectConfig, AcpConnection, NewSessionParams, PermissionOptionKind, PermissionPolicy,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, SessionId,
    TurnEvent, connect_local,
};
use nasiko_server::coding::files::{
    FileRead, GitDiff, SessionCommands, SessionFiles, TerminalExit, TerminalOutput, TerminalSpec,
};
use nasiko_server::coding::modes::gate::{AskPerson, AskReason, GateSpec, ModeGate};
use nasiko_server::coding::modes::scope::WorkspaceRoots;
use nasiko_types::session_mode::SessionMode;
use serde_json::{Value, json};

/// Where the adapter's session runs, inside its container.
const WORKSPACE: &str = "/tmp";
/// The directory a run on this machine works in.
const HOST_WORKSPACE: &str = "/tmp/capture-ws";
const RECORDED_ON: &str = "2026-12-09";
const RECORDER: &str = "oss/server/tests/real_adapter_captures.rs";
const RECORD_ENV: &str = "NASIKO_RECORD_FIXTURES";

/// Text that must not be in a fixture: anything that names the machine, its user, a credential or
/// a container. The recorder replaces what it knows and refuses to write what still holds one.
const FORBIDDEN: &[&str] = &[
    "/Users/",
    "/home/",
    "hitika",
    "nasiko.com",
    "sk-",
    "Bearer",
    "host.docker",
    "apiKey",
    "api_key",
    "nasiko-capture-",
];

/// One tool call the scripted model makes.
#[derive(Clone)]
struct Call {
    id: String,
    tool: &'static str,
    args: Value,
}

/// How a scenario's files are prepared before its call, by a call of the model's own that is not
/// recorded (so it never looks like the scenario).
enum Setup {
    None,
    /// A shell command the adapter runs (OpenCode, Codex).
    Shell(&'static str),
    /// A file the client holds, which the model reads first (Claude Code refuses to write over, or
    /// edit, a file it has not read).
    File {
        path: &'static str,
        content: &'static str,
    },
}

/// A call to record, and how its files are prepared.
struct Scenario {
    name: &'static str,
    setup: Setup,
    tool: &'static str,
    args: Value,
}

impl Scenario {
    fn id(&self) -> String {
        format!("call_{}", self.name)
    }

    fn calls(&self) -> Vec<Call> {
        let mut calls = Vec::new();
        let setup_id = format!("setup_{}", self.name);
        match &self.setup {
            Setup::None => {}
            Setup::Shell(command) => calls.push(Call {
                id: setup_id,
                tool: "bash",
                args: json!({ "command": command, "description": "Prepare the file" }),
            }),
            Setup::File { path, .. } => calls.push(Call {
                id: setup_id,
                tool: "Read",
                args: json!({ "file_path": path }),
            }),
        }
        calls.push(Call {
            id: self.id(),
            tool: self.tool,
            args: self.args.clone(),
        });
        calls
    }
}

fn script_of(scenarios: &[Scenario]) -> Vec<Call> {
    scenarios.iter().flat_map(Scenario::calls).collect()
}

// -------------------------------------------------------------------------------------------
// A scripted OpenAI-compatible model (what OpenCode talks to).
// -------------------------------------------------------------------------------------------

#[derive(Clone)]
struct ScriptedModel {
    script: Arc<Vec<Call>>,
}

async fn completions(State(model): State<ScriptedModel>, Json(body): Json<Value>) -> Response {
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let answered = body["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|m| m["role"] == "tool").count());
    let next = model.script.get(answered).filter(|_| has_tools);
    let delta = match next {
        Some(call) => json!({ "role": "assistant", "tool_calls": [{
            "index": 0, "id": call.id, "type": "function",
            "function": { "name": call.tool, "arguments": call.args.to_string() }
        }]}),
        None => json!({ "role": "assistant", "content": "done" }),
    };
    let finish = if next.is_some() { "tool_calls" } else { "stop" };
    let chunk = |choice: Value| {
        format!(
            "data: {}\n\n",
            json!({ "id": "c1", "object": "chat.completion.chunk", "created": 0,
                    "model": "m", "choices": [choice] })
        )
    };
    let sse = chunk(json!({ "index": 0, "delta": delta, "finish_reason": null }))
        + &chunk(json!({ "index": 0, "delta": {}, "finish_reason": finish }))
        + "data: [DONE]\n\n";
    ([("content-type", "text/event-stream")], sse).into_response()
}

/// Serve `app` on an ephemeral port of every interface; the container reaches it as
/// `host.docker.internal`.
async fn serve(app: axum::Router) -> u16 {
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

async fn start_openai_model(script: Vec<Call>) -> u16 {
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(ScriptedModel {
            script: Arc::new(script),
        });
    serve(app).await
}

// -------------------------------------------------------------------------------------------
// Approving, and reading the wire.
// -------------------------------------------------------------------------------------------

/// A person who approves every request once, whatever it asks.
struct ApproveOnce;

#[async_trait]
impl AskPerson for ApproveOnce {
    async fn ask(
        &self,
        request: &RequestPermissionRequest,
        _why: &AskReason,
    ) -> RequestPermissionResponse {
        RequestPermissionResponse::new(
            match request
                .options
                .iter()
                .find(|option| option.kind == PermissionOptionKind::AllowOnce)
            {
                Some(once) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                    once.option_id.clone(),
                )),
                None => RequestPermissionOutcome::Cancelled,
            },
        )
    }
}

/// A container started for one run, killed when the run ends (or panics).
struct Container(String);

impl Drop for Container {
    fn drop(&mut self) {
        let _ = std::process::Command::new("docker")
            .args(["kill", &self.0])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
}

/// The adapter's stdout as it wrote it, one JSON-RPC message per line.
struct Wire(Vec<Value>);

impl Wire {
    /// The `session/update` payloads about tool call `id`, in the order sent.
    fn updates(&self, id: &str) -> Vec<Value> {
        self.0
            .iter()
            .filter(|m| m["method"] == "session/update")
            .map(|m| &m["params"]["update"])
            .filter(|update| update["toolCallId"] == id)
            .cloned()
            .collect()
    }

    /// The `session/request_permission` params about tool call `id`.
    fn permission_requests(&self, id: &str) -> Vec<Value> {
        self.0
            .iter()
            .filter(|m| m["method"] == "session/request_permission")
            .map(|m| &m["params"])
            .filter(|params| params["toolCall"]["toolCallId"] == id)
            .cloned()
            .collect()
    }

    /// The order the frames about tool call `id` were written in: `update` or `permission_request`.
    fn order(&self, id: &str) -> Vec<&'static str> {
        self.0
            .iter()
            .filter_map(|m| match m["method"].as_str()? {
                "session/update" if m["params"]["update"]["toolCallId"] == id => Some("update"),
                "session/request_permission" if m["params"]["toolCall"]["toolCallId"] == id => {
                    Some("permission_request")
                }
                _ => None,
            })
            .collect()
    }

    /// What the adapter calls itself in its `initialize` answer.
    fn agent_info(&self) -> Value {
        self.0
            .iter()
            .find_map(|m| m["result"].get("agentInfo").cloned())
            .unwrap_or(Value::Null)
    }
}

/// A wrapper that runs its arguments with their stdout also written to a log: the adapter's own
/// bytes, before any parsing. (`connect_local` splits the command like a shell word list; it has no
/// shell to pipe through.)
struct Tee {
    dir: PathBuf,
    script: PathBuf,
    log: PathBuf,
    /// A FIFO whose lines reach the adapter's stdin beside the client's, when the run sends the
    /// adapter something the client has no method for.
    inbox: Option<PathBuf>,
}

impl Tee {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nasiko-capture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("wire.log");
        let script = dir.join("tee-wire.sh");
        let tee = Self {
            dir,
            script,
            log,
            inbox: None,
        };
        tee.write_script(&format!("\"$@\" | tee -a '{}'", tee.log.display()));
        tee
    }

    /// A `tee` that also passes each line written to its inbox ([`Tee::send`]) to the adapter.
    /// The loop that reads the inbox is in the adapter's process group, so it ends with the run.
    fn with_inbox() -> Self {
        let mut tee = Self::new();
        let inbox = tee.dir.join("inbox");
        let made = std::process::Command::new("mkfifo")
            .arg(&inbox)
            .status()
            .expect("mkfifo runs");
        assert!(made.success(), "mkfifo {}", inbox.display());
        tee.write_script(&format!(
            "{{ while cat '{inbox}'; do :; done & cat; }} | \"$@\" | tee -a '{log}'",
            inbox = inbox.display(),
            log = tee.log.display()
        ));
        tee.inbox = Some(inbox);
        tee
    }

    fn write_script(&self, pipeline: &str) {
        std::fs::write(&self.script, format!("#!/bin/sh\n{pipeline}\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn wire(&self) -> Wire {
        wire_in(&self.log)
    }

    /// Write `line` to the adapter's stdin through the inbox. On a thread of its own: opening the
    /// FIFO waits for its reader, and a run whose reader is gone must not hang on it.
    async fn send(&self, line: &str) {
        let inbox = self.inbox.clone().expect("a tee with an inbox");
        let line = format!("{line}\n");
        let (done, written) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            use std::io::Write;
            let result = std::fs::OpenOptions::new()
                .write(true)
                .open(&inbox)
                .and_then(|mut fifo| fifo.write_all(line.as_bytes()));
            let _ = done.send(result);
        });
        tokio::time::timeout(Duration::from_secs(10), written)
            .await
            .expect("the inbox is read")
            .expect("the writer reports")
            .expect("the line is written");
    }
}

/// The adapter's stdout as logged at `log` so far; a line it is still writing is left out.
fn wire_in(log: &Path) -> Wire {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    Wire(
        text.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect(),
    )
}

impl Drop for Tee {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A run of the adapter on this machine, stopped when the run ends: the adapter's command line
/// carries `marker`, which names it.
struct HostProcess {
    marker: String,
}

impl Drop for HostProcess {
    fn drop(&mut self) {
        let _ = std::process::Command::new("pkill")
            .args(["-f", &self.marker])
            .status();
    }
}

/// How the adapter is started and where its session runs.
struct Launch {
    /// The adapter's command line, run through the `tee`.
    command: String,
    /// The session's working directory, as the adapter sees it.
    cwd: &'static str,
    /// Ends the adapter once the turn is over.
    stop: Box<dyn Send>,
    /// What answers the agent's permission requests.
    config: AcpConnectConfig,
}

/// An `AcpConnectConfig` whose permission requests go to an `ask` gate over `roots` and are all
/// approved once.
fn approving_config(roots: &Path) -> (AcpConnectConfig, GateSpec) {
    let workspace = WorkspaceRoots::default();
    workspace.set(vec![roots.to_path_buf()]);
    let spec = GateSpec::new(SessionMode::Ask, workspace);
    let gate = ModeGate::from_spec(spec.clone()).with_person(Arc::new(ApproveOnce));
    let config = AcpConnectConfig {
        permission_policy: PermissionPolicy::Delegate(Arc::new(gate)),
        // The harness images are amd64; under emulation a cold start can take a while.
        handshake_timeout: Duration::from_secs(300),
        request_timeout: Duration::from_secs(300),
        ..AcpConnectConfig::default()
    };
    (config, spec)
}

/// `docker run` of `docker_args` in [`WORKSPACE`], its stop a `docker kill`.
fn docker_launch(docker_args: &str) -> Launch {
    let name = format!("nasiko-capture-{}", uuid::Uuid::new_v4().simple());
    let (config, _) = approving_config(Path::new(WORKSPACE));
    Launch {
        command: format!(
            "docker run -i --rm --name {name} --add-host=host.docker.internal:host-gateway \
             -e HOME=/tmp -w {WORKSPACE} {docker_args}"
        ),
        cwd: WORKSPACE,
        stop: Box::new(Container(name)),
        config,
    }
}

/// Start the adapter `launch` names, open a session, run one prompt to its end, and return the
/// wire. The adapter's stdout goes through a `tee`, so what is returned is what it wrote.
async fn run_adapter(launch: Launch) -> Wire {
    let tee = Tee::new();
    let (conn, session) = open_session(&tee, &launch.command, launch.cwd, launch.config).await;
    prompt_to_end(&conn, session).await;
    stop_adapter(conn, launch.stop).await;
    tee.wire()
}

/// Start the adapter `command` through `tee` and open a session in `cwd`.
async fn open_session(
    tee: &Tee,
    command: &str,
    cwd: &str,
    config: AcpConnectConfig,
) -> (AcpConnection, SessionId) {
    let command = format!("{} {command}", tee.script.display());
    let conn = connect_local(&command, config)
        .await
        .expect("the real adapter starts");
    let session = conn
        .new_session(NewSessionParams::new(cwd))
        .await
        .expect("session/new")
        .id;
    (conn, session)
}

/// Prompt `session` and read the turn until the prompt is answered.
async fn prompt_to_end(conn: &AcpConnection, session: SessionId) {
    let mut turn = conn.prompt(session, "make the changes").expect("prompt");
    tokio::time::timeout(Duration::from_secs(900), async {
        while let Some(event) = turn.recv().await {
            if matches!(event, TurnEvent::Finished(_) | TurnEvent::Failed(_)) {
                break;
            }
        }
    })
    .await
    .expect("the turn ends");
}

/// Close the connection and stop the adapter.
async fn stop_adapter(conn: AcpConnection, stop: Box<dyn Send>) {
    drop(conn);
    // Stopping the adapter ends the `tee` with it; give the last lines time to land.
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(stop);
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

// -------------------------------------------------------------------------------------------
// Fixtures.
// -------------------------------------------------------------------------------------------

/// Where one adapter's fixtures come from.
struct Provenance {
    adapter: &'static str,
    adapter_package: &'static str,
    /// The Docker image it ran in; `None` for a run on this machine.
    image: Option<String>,
    /// For a run on this machine: how the adapter was installed and what it runs.
    host_install: Option<String>,
    rerecord: String,
}

fn image_id(image: &str) -> String {
    let out = std::process::Command::new("docker")
        .args(["image", "inspect", "--format", "{{.Id}}", image])
        .output()
        .expect("docker runs");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// `text` with what is known to name this machine replaced.
fn scrubbed(text: &str) -> String {
    text.replace("host.docker.internal", "model.invalid")
}

fn assert_clean(text: &str, what: &str) {
    for forbidden in FORBIDDEN {
        assert!(
            !holds(text, forbidden),
            "{what} holds {forbidden:?}; not writing it"
        );
    }
}

/// Whether `text` holds `forbidden`. A key's prefix (`sk-`) counts only where a word starts, so the
/// `task-` of Claude Code's `<task-notification>` is not taken for one.
fn holds(text: &str, forbidden: &str) -> bool {
    if forbidden != "sk-" {
        return text.contains(forbidden);
    }
    text.match_indices(forbidden)
        .any(|(at, _)| !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric()))
}

/// A fixture's `provenance`: where `provenance`'s adapter ran, and what it called itself on `wire`.
fn provenance_json(provenance: &Provenance, wire: &Wire) -> Value {
    json!({
        "adapter": provenance.adapter,
        "adapter_package": provenance.adapter_package,
        "agent_info": wire.agent_info(),
        "image": provenance.image,
        "image_id": provenance.image.as_deref().map(image_id),
        "host_install": provenance.host_install,
        "recorded": RECORDED_ON,
        "recorder": RECORDER,
        "rerecord": provenance.rerecord,
        "model": "scripted",
    })
}

/// One scenario's fixture: the adapter's frames for its tool call, none of the others'.
fn fixture(provenance: &Provenance, wire: &Wire, scenario: &Scenario) -> Value {
    let id = scenario.id();
    json!({
        "provenance": provenance_json(provenance, wire),
        "scenario": scenario.name,
        "tool_call_id": id,
        "wire_order": wire.order(&id),
        "session_updates": wire.updates(&id),
        "permission_requests": wire.permission_requests(&id),
    })
}

/// Check each scenario was captured; with `NASIKO_RECORD_FIXTURES` set, write its fixture.
fn record(provenance: &Provenance, wire: &Wire, scenarios: &[Scenario]) {
    let out = std::env::var(RECORD_ENV).ok().map(PathBuf::from);
    for scenario in scenarios {
        let fixture = fixture(provenance, wire, scenario);
        let (updates, requests) = (
            fixture["session_updates"].as_array().map_or(0, Vec::len),
            fixture["permission_requests"]
                .as_array()
                .map_or(0, Vec::len),
        );
        assert!(
            updates > 0,
            "{}: the adapter sent no tool call frames",
            scenario.name
        );
        eprintln!(
            "captured {}/{}: {updates} updates, {requests} permission requests",
            provenance.adapter, scenario.name
        );
        let Some(out) = &out else { continue };
        let text = scrubbed(&serde_json::to_string_pretty(&fixture).unwrap());
        assert_clean(&text, scenario.name);
        write_fixture(out, provenance.adapter, scenario.name, &text);
    }
}

fn write_fixture(out: &Path, adapter: &str, name: &str, text: &str) {
    let dir = out.join(adapter);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(format!("{name}.json")), format!("{text}\n")).unwrap();
}

// -------------------------------------------------------------------------------------------
// Claude Code (`@agentclientprotocol/claude-agent-acp` 0.115.1), run on this machine.
// -------------------------------------------------------------------------------------------

const CLAUDE_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp@0.115.1";
/// The directory the Claude Code session runs in. It must exist: the adapter starts the CLI there.
/// The edits themselves are Nasiko's, carried out on the client's files (below), not on disk.
const CLAUDE_WORKSPACE: &str = HOST_WORKSPACE;
const CLAUDE_DIR_ENV: &str = "NASIKO_CLAUDE_ACP_DIR";

/// The files Nasiko's client methods serve the adapter, held in memory: what `fs/read_text_file`
/// reads and `fs/write_text_file` replaces. No command runs.
#[derive(Default)]
struct MemorySandbox {
    files: Mutex<HashMap<String, String>>,
}

impl SessionFiles for MemorySandbox {
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FileRead> {
        let found = self.files.lock().unwrap().get(path).cloned();
        Box::pin(async move { found.map_or(FileRead::Missing, FileRead::Text) })
    }

    fn git_diff<'a>(&'a self, _: &'a [String]) -> BoxFuture<'a, GitDiff> {
        Box::pin(async { GitDiff::Unavailable })
    }
}

impl SessionCommands for MemorySandbox {
    fn write<'a>(&'a self, path: &'a str, content: &'a str) -> BoxFuture<'a, Result<(), String>> {
        self.files
            .lock()
            .unwrap()
            .insert(path.to_owned(), content.to_owned());
        Box::pin(async { Ok(()) })
    }

    fn create_terminal<'a>(&'a self, _: &'a TerminalSpec) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Err("no commands run in a capture".to_owned()) })
    }

    fn terminal_output<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<TerminalOutput, String>> {
        Box::pin(async { Err("no commands run in a capture".to_owned()) })
    }

    fn wait_terminal<'a>(
        &'a self,
        _: &'a str,
    ) -> BoxFuture<'a, Result<Option<TerminalExit>, String>> {
        Box::pin(async { Err("no commands run in a capture".to_owned()) })
    }

    fn kill_terminal<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }

    fn release_terminal<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

/// A scripted Anthropic Messages server (what Claude Code talks to). A tool offered through an
/// MCP server arrives qualified (`mcp__<server>__Write`), so a call names the tool by its last
/// word.
async fn messages(State(model): State<ScriptedModel>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let tools = offered_tools(&body);
    let answered = tool_results(&body);
    if answered == 0 && !tools.is_empty() {
        eprintln!("claude code offers these tools: {tools:?}");
    }
    let next = model.script.get(answered).and_then(|call| {
        let name = find_tool(&tools, &[call.tool])?;
        Some(ToolUse {
            id: call.id.clone(),
            name,
            input: call.args.clone(),
        })
    });
    anthropic_stream(next.as_ref(), "done")
}

/// The tools a Messages request offers, by name.
fn offered_tools(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
        .collect()
}

/// How many tool results a Messages request's conversation holds: how far its script has got.
fn tool_results(body: &Value) -> usize {
    body["messages"].as_array().map_or(0, |messages| {
        messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_result")
            .count()
    })
}

/// The first of `wanted` that `tools` offers, under its offered name: a tool offered through an
/// MCP server arrives qualified (`mcp__<server>__Write`).
fn find_tool(tools: &[String], wanted: &[&str]) -> Option<String> {
    wanted.iter().find_map(|want| {
        let suffix = format!("__{want}");
        tools
            .iter()
            .find(|name| name.as_str() == *want || name.ends_with(&suffix))
            .cloned()
    })
}

/// One tool use the scripted model answers with.
struct ToolUse {
    id: String,
    name: String,
    input: Value,
}

/// A whole, non-streamed answer, for the requests Claude Code makes beside the conversation.
fn anthropic_message() -> Response {
    Json(json!({
        "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
        "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn",
        "stop_sequence": null, "usage": { "input_tokens": 1, "output_tokens": 1 }
    }))
    .into_response()
}

/// A streamed answer: `tool_use` when there is one, else `text` and the end of the turn.
fn anthropic_stream(tool_use: Option<&ToolUse>, text: &str) -> Response {
    let event = |kind: &str, data: Value| format!("event: {kind}\ndata: {data}\n\n");
    let mut sse = event(
        "message_start",
        json!({ "type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": { "input_tokens": 1, "output_tokens": 1 } } }),
    );
    let stop = match tool_use {
        Some(call) => {
            sse += &event(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0, "content_block": {
                    "type": "tool_use", "id": call.id, "name": call.name, "input": {} } }),
            );
            sse += &event(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0, "delta": {
                    "type": "input_json_delta", "partial_json": call.input.to_string() } }),
            );
            "tool_use"
        }
        None => {
            sse += &event(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0,
                        "content_block": { "type": "text", "text": "" } }),
            );
            sse += &event(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0,
                        "delta": { "type": "text_delta", "text": text } }),
            );
            "end_turn"
        }
    };
    sse += &event(
        "content_block_stop",
        json!({ "type": "content_block_stop", "index": 0 }),
    );
    sse += &event(
        "message_delta",
        json!({ "type": "message_delta", "delta": { "stop_reason": stop, "stop_sequence": null },
                "usage": { "output_tokens": 1 } }),
    );
    sse += &event("message_stop", json!({ "type": "message_stop" }));
    ([("content-type", "text/event-stream")], sse).into_response()
}

fn node_path() -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", "command -v node"])
        .output()
        .expect("sh runs");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn node_version() -> String {
    let out = std::process::Command::new("node")
        .arg("--version")
        .output()
        .expect("node runs");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Run the real Claude Code adapter on this machine, installed in `$NASIKO_CLAUDE_ACP_DIR`, as
/// Nasiko runs it: files and terminals offered, its edits carried out by Nasiko's client methods
/// over an in-memory store holding each scenario's starting file.
async fn run_claude(scenarios: &[Scenario], offer_fs: bool) -> Wire {
    let dir = std::env::var(CLAUDE_DIR_ENV).unwrap_or_else(|_| {
        panic!("{CLAUDE_DIR_ENV}: a directory where `npm install {CLAUDE_PACKAGE}` was run")
    });
    let port = serve(
        axum::Router::new()
            .route("/v1/messages", post(messages))
            .fallback(|| async { Json(json!({})) })
            .with_state(ScriptedModel {
                script: Arc::new(script_of(scenarios)),
            }),
    )
    .await;
    std::fs::create_dir_all(CLAUDE_WORKSPACE).unwrap();
    let starting_files: Vec<(&str, &str)> = scenarios
        .iter()
        .filter_map(|scenario| match &scenario.setup {
            Setup::File { path, content } => Some((*path, *content)),
            _ => None,
        })
        .collect();
    let (mut config, spec) = approving_config(Path::new(CLAUDE_WORKSPACE));
    // The adapter edits the disk with Claude Code's own tools whether or not files are offered
    // (`claude-agent-acp` has no tools that call the client's), so each scenario's file is there.
    for (path, content) in &starting_files {
        std::fs::write(path, content).unwrap();
    }
    if offer_fs {
        let sandbox = Arc::new(MemorySandbox::default());
        for (path, content) in &starting_files {
            sandbox
                .files
                .lock()
                .unwrap()
                .insert((*path).to_owned(), (*content).to_owned());
        }
        let (events, _events) = tokio::sync::mpsc::unbounded_channel();
        config.client_offer = nasiko_server::coding::client_methods::offer_for("claude-code");
        config.client_methods = Some(Arc::new(
            nasiko_server::coding::client_methods::NasikoClientMethods::new(
                sandbox.clone(),
                sandbox,
                Some(spec),
                events,
            ),
        ));
    }
    // An empty environment but for what the adapter needs, and a home of its own: nothing of the
    // recording user's Claude Code settings or credentials is read, and the CLI does not take
    // the recording session for the one it refuses to run inside.
    let home = std::env::temp_dir().join(format!("nasiko-capture-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    // The harness image's managed settings, as this run's user settings: the session starts in
    // `default` and asks, as in the image (without them it starts in Claude Code's own `auto`).
    std::fs::write(
        home.join(".claude/settings.json"),
        include_str!("../../agents/harnesses/claude-code/managed-settings.json"),
    )
    .unwrap();
    let marker = format!("NASIKO_CAPTURE_RUN={}", uuid::Uuid::new_v4().simple());
    let wire = run_adapter(Launch {
        command: format!(
            "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin {marker} \
             HOME={home} ANTHROPIC_BASE_URL=http://127.0.0.1:{port} ANTHROPIC_API_KEY=x \
             CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 \
             {node} {dir}/node_modules/@agentclientprotocol/claude-agent-acp/dist/index.js",
            home = home.display(),
            node = node_path()
        ),
        cwd: CLAUDE_WORKSPACE,
        stop: Box::new(HostProcess { marker }),
        config,
    })
    .await;
    let _ = std::fs::remove_dir_all(home);
    // The recording's own directory: nothing else lives there.
    let _ = std::fs::remove_dir_all(CLAUDE_WORKSPACE);
    wire
}

fn claude_provenance() -> Provenance {
    Provenance {
        adapter: "claude-code",
        adapter_package: CLAUDE_PACKAGE,
        image: None,
        host_install: Some(format!(
            "run on the recording machine, not in an image: `npm install {CLAUDE_PACKAGE}` in a clean \
             directory (optional dependencies included: the CLI is the SDK's per-platform package), \
             node {}. The adapter spawns the Claude Code CLI its dependency \
             @anthropic-ai/claude-agent-sdk ships (0.3.337, CLI 2.1.337), the same release the \
             harness image installs as @anthropic-ai/claude-code.",
            node_version()
        )),
        rerecord: format!(
            "(cd <dir> && npm install {CLAUDE_PACKAGE}) && \
             NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
             {CLAUDE_DIR_ENV}=<dir> cargo test -p nasiko-server --test real_adapter_captures \
             -- --ignored --test-threads=1 claude_code_edit_and_write_frames"
        ),
    }
}

fn claude_scenarios() -> Vec<Scenario> {
    let ws = |name: &str| format!("{CLAUDE_WORKSPACE}/{name}");
    // Paths are leaked to `'static`: a handful of strings in one test process.
    let leak = |text: String| -> &'static str { Box::leak(text.into_boxed_str()) };
    let (new, over, edit, all) = (
        leak(ws("write_new.txt")),
        leak(ws("write_over.txt")),
        leak(ws("edit.txt")),
        leak(ws("edit_all.txt")),
    );
    vec![
        Scenario {
            name: "write_new",
            setup: Setup::None,
            tool: "Write",
            args: json!({ "file_path": new, "content": "alpha\nbeta\n" }),
        },
        Scenario {
            name: "write_over_existing",
            setup: Setup::File {
                path: over,
                content: "old one\nold two\n",
            },
            tool: "Write",
            args: json!({ "file_path": over, "content": "new one\nnew two\nnew three\n" }),
        },
        Scenario {
            name: "edit",
            setup: Setup::File {
                path: edit,
                content: "line one\nline two\nline three\n",
            },
            tool: "Edit",
            args: json!({
                "file_path": edit, "old_string": "line two", "new_string": "line 2 (edited)"
            }),
        },
        Scenario {
            name: "edit_replace_all",
            setup: Setup::File {
                path: all,
                content: "foo a\nkeep\nfoo b\nkeep\nfoo c\n",
            },
            tool: "Edit",
            args: json!({
                "file_path": all, "old_string": "foo", "new_string": "bar", "replace_all": true
            }),
        },
    ]
}

/// What Claude Code sends when the client offers no files: its own `Write` and `Edit`, run on the
/// disk of the machine it is on. (Its `NotebookEdit` is not offered to the model up front in Claude
/// Code 2.1.337: it is a deferred tool, loaded through `ToolSearch`, so the script cannot call it.)
fn claude_builtin_scenarios() -> Vec<Scenario> {
    let ws = |name: &str| -> &'static str {
        Box::leak(format!("{CLAUDE_WORKSPACE}/{name}").into_boxed_str())
    };
    let (new, edit, all) = (
        ws("builtin_write_new.txt"),
        ws("builtin_edit.txt"),
        ws("builtin_edit_all.txt"),
    );
    vec![
        Scenario {
            name: "builtin_write_new",
            setup: Setup::None,
            tool: "Write",
            args: json!({ "file_path": new, "content": "alpha\nbeta\n" }),
        },
        Scenario {
            name: "builtin_edit",
            setup: Setup::File {
                path: edit,
                content: "line one\nline two\nline three\n",
            },
            tool: "Edit",
            args: json!({
                "file_path": edit, "old_string": "line two", "new_string": "line 2 (edited)"
            }),
        },
        Scenario {
            name: "builtin_edit_replace_all",
            setup: Setup::File {
                path: all,
                content: "foo a\nkeep\nfoo b\nkeep\nfoo c\n",
            },
            tool: "Edit",
            args: json!({
                "file_path": all, "old_string": "foo", "new_string": "bar", "replace_all": true
            }),
        },
    ]
}

#[tokio::test]
#[ignore = "needs the Claude Code adapter installed (see NASIKO_CLAUDE_ACP_DIR) and node"]
async fn claude_code_edit_and_write_frames() {
    let scenarios = claude_scenarios();
    let wire = run_claude(&scenarios, true).await;
    record(&claude_provenance(), &wire, &scenarios);
}

#[tokio::test]
#[ignore = "needs the Claude Code adapter installed (see NASIKO_CLAUDE_ACP_DIR) and node"]
async fn claude_code_builtin_tool_frames() {
    let scenarios = claude_builtin_scenarios();
    let wire = run_claude(&scenarios, false).await;
    record(&claude_provenance(), &wire, &scenarios);
}

// -------------------------------------------------------------------------------------------
// Codex 0.172 (`@agentclientprotocol/codex-acp` 2.13), in its harness image.
// -------------------------------------------------------------------------------------------

const CODEX_PACKAGE: &str = "@agentclientprotocol/codex-acp@2.13.0";

fn codex_image() -> String {
    std::env::var("NASIKO_CODEX_IMAGE").unwrap_or_else(|_| "nasiko/harness-codex:0.1.0".into())
}

/// The shell call that makes Codex do `line`: Codex offers its shell tool under one of three
/// names, with three argument shapes. A patch is applied the way any model's shell call applies
/// one: Codex recognizes `apply_patch` in the command and handles it as a patch.
fn codex_function_call(call: &Call, tools: &[&str]) -> Value {
    let line = match call.tool {
        "apply_patch" => {
            let patch = call.args["patchText"].as_str().unwrap_or_default();
            format!("apply_patch <<'EOF'\n{patch}\nEOF")
        }
        _ => call.args["command"].as_str().unwrap_or_default().to_owned(),
    };
    let (name, arguments) = if tools.contains(&"shell") {
        ("shell", json!({ "command": ["bash", "-lc", line] }))
    } else if tools.contains(&"exec_command") {
        ("exec_command", json!({ "cmd": line }))
    } else {
        ("shell_command", json!({ "command": line }))
    };
    json!({ "type": "function_call", "id": format!("fc_{}", call.id), "call_id": call.id,
            "name": name, "arguments": arguments.to_string() })
}

/// A scripted Responses-API server (what Codex talks to).
async fn responses(State(model): State<ScriptedModel>, Json(body): Json<Value>) -> Response {
    let tools: Vec<&str> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let answered = body["input"].as_array().map_or(0, |items| {
        items
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count()
    });
    if answered == 0 && !tools.is_empty() {
        eprintln!("codex offers these tools: {tools:?}");
    }
    let item = match model.script.get(answered).filter(|_| !tools.is_empty()) {
        Some(call) => codex_function_call(call, &tools),
        None => json!({ "type": "message", "role": "assistant", "id": "msg_1",
                        "content": [{ "type": "output_text", "text": "done" }] }),
    };
    responses_stream(item)
}

/// A streamed Responses answer whose one output is `item`.
fn responses_stream(item: Value) -> Response {
    let event = |kind: &str, data: Value| format!("event: {kind}\ndata: {data}\n\n");
    let sse = event(
        "response.created",
        json!({ "type": "response.created", "response": { "id": "resp_1" } }),
    ) + &event(
        "response.output_item.done",
        json!({ "type": "response.output_item.done", "output_index": 0, "item": item }),
    ) + &event(
        "response.completed",
        json!({ "type": "response.completed", "response": { "id": "resp_1", "usage": {
            "input_tokens": 1, "input_tokens_details": null, "output_tokens": 1,
            "output_tokens_details": null, "total_tokens": 2 } } }),
    );
    ([("content-type", "text/event-stream")], sse).into_response()
}

/// Run the Codex harness image in the mode a session starts in (its Workspace access, which asks
/// before every patch and every command its rules do not allow), its model making the scripted
/// calls, its config the one the harness profile renders.
async fn run_codex(scenarios: &[Scenario]) -> Wire {
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(responses))
            .with_state(ScriptedModel {
                script: Arc::new(script_of(scenarios)),
            }),
    )
    .await;
    let (launch, home) = codex_launch(port);
    let wire = run_adapter(launch).await;
    let _ = std::fs::remove_dir_all(home);
    wire
}

/// The Codex harness image as [`run_codex`] runs it, its model the server on `port`; and the
/// directory it mounts as its home, to remove once the run is over.
fn codex_launch(port: u16) -> (Launch, PathBuf) {
    use nasiko_server::coding::proxy::CodingAgentKind;
    use nasiko_server::sessions::profile::{ModelChoice, ModelSource, ProfileInputs, render};
    let choice = ModelChoice {
        provider: "openai".into(),
        model: "m".into(),
        source: ModelSource::Configured,
    };
    let profile = render(ProfileInputs {
        kind: CodingAgentKind::Codex,
        choice: &choice,
        platform: &choice,
        llm_base_url: &format!("http://host.docker.internal:{port}"),
        hitl: true,
        effort: None,
    });
    let home = std::env::temp_dir().join(format!("nasiko-capture-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let env: String = profile
        .env
        .iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    let env_file = home.join("codex.env");
    std::fs::write(&env_file, env).unwrap();
    let launch = docker_launch(&format!(
        "--env-file {} -e OPENAI_API_KEY=x -e CODEX_HOME=/codex -v {}:/codex \
         --entrypoint codex-acp {}",
        env_file.display(),
        home.display(),
        codex_image()
    ));
    (launch, home)
}

fn codex_provenance() -> Provenance {
    Provenance {
        adapter: "codex",
        adapter_package: CODEX_PACKAGE,
        image: Some(codex_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
             NASIKO_CODEX_IMAGE={} cargo test -p nasiko-server --test real_adapter_captures \
             -- --ignored --test-threads=1 codex_patch_frames",
            codex_image()
        ),
    }
}

fn codex_patch_scenarios() -> Vec<Scenario> {
    let patch =
        |body: &str| json!({ "patchText": format!("*** Begin Patch\n{body}\n*** End Patch") });
    vec![
        Scenario {
            name: "apply_patch_add",
            setup: Setup::None,
            tool: "apply_patch",
            args: patch("*** Add File: codex_patch_add.txt\n+hello\n+patch"),
        },
        Scenario {
            name: "apply_patch_update",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/codex_patch_update.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: codex_patch_update.txt\n@@\n line one\n-line two\n+line 2 (patched)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_update_move",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/codex_patch_from.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: codex_patch_from.txt\n*** Move to: codex_patch_to.txt\n@@\n line one\n-line two\n+line 2 (moved)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_delete",
            setup: Setup::Shell("printf 'going\\naway\\n' > /tmp/codex_patch_delete.txt"),
            tool: "apply_patch",
            args: patch("*** Delete File: codex_patch_delete.txt"),
        },
        Scenario {
            name: "apply_patch_multi_file",
            setup: Setup::Shell(
                "printf 'keep\\nold\\n' > /tmp/codex_multi_old.txt && printf 'x\\n' > /tmp/codex_multi_gone.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Add File: codex_multi_new.txt\n+new\n*** Update File: codex_multi_old.txt\n@@\n keep\n-old\n+new\n*** Delete File: codex_multi_gone.txt",
            ),
        },
    ]
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_patch_frames() {
    let scenarios = codex_patch_scenarios();
    let wire = run_codex(&scenarios).await;
    record(&codex_provenance(), &wire, &scenarios);
}

// -------------------------------------------------------------------------------------------
// OpenCode (`opencode-ai` 1.19.5).
// -------------------------------------------------------------------------------------------

const OPENCODE_PACKAGE: &str = "opencode-ai@1.19.5";

fn opencode_image() -> String {
    std::env::var("NASIKO_OPENCODE_IMAGE")
        .unwrap_or_else(|_| "nasiko/harness-opencode:0.1.0".into())
}

/// Run the real OpenCode with `model` as its model id (`gpt-…` makes it register `apply_patch`
/// instead of `edit` and `write`: `packages/opencode/src/tool/registry.ts`), its model making the
/// scripted calls, and return the wire.
async fn run_opencode(model: &str, script: Vec<Call>) -> Wire {
    let port = start_openai_model(script).await;
    let (launch, env_file) = opencode_launch(model, port);
    let wire = run_adapter(launch).await;
    let _ = std::fs::remove_file(env_file);
    wire
}

/// The OpenCode harness image as [`run_opencode`] runs it, `model` its model id at the server on
/// `port`; and the env file it reads its config from, to remove once the run is over.
fn opencode_launch(model: &str, port: u16) -> (Launch, PathBuf) {
    let config = json!({
        "model": format!("mock/{model}"), "small_model": format!("mock/{model}"),
        "provider": { "mock": {
            "npm": "@ai-sdk/openai-compatible", "name": "Mock",
            "options": { "baseURL": format!("http://host.docker.internal:{port}/v1"), "apiKey": "x" },
            "models": { model: { "name": model } }
        }},
        // Exactly the posture Nasiko gives an OpenCode session it holds to a mode.
        "permission": nasiko_server::coding::proxy::opencode_ask_permissions(),
        "agent": nasiko_server::coding::proxy::opencode_ask_agents(),
    });
    let env_file = std::env::temp_dir().join(format!("opencode-env-{}", uuid::Uuid::new_v4()));
    std::fs::write(&env_file, format!("OPENCODE_CONFIG_CONTENT={config}\n")).unwrap();
    let launch = docker_launch(&format!(
        "--entrypoint opencode --env-file {} {} acp",
        env_file.display(),
        opencode_image()
    ));
    (launch, env_file)
}

fn opencode_provenance(test: &str) -> Provenance {
    Provenance {
        adapter: "opencode",
        adapter_package: OPENCODE_PACKAGE,
        image: Some(opencode_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
             NASIKO_OPENCODE_IMAGE={} cargo test -p nasiko-server --test real_adapter_captures \
             -- --ignored --test-threads=1 {test}",
            opencode_image()
        ),
    }
}

fn opencode_edit_scenarios() -> Vec<Scenario> {
    vec![
        Scenario {
            name: "write_new",
            setup: Setup::None,
            tool: "write",
            args: json!({ "filePath": "/tmp/capture_write_new.txt", "content": "alpha\nbeta\n" }),
        },
        Scenario {
            name: "write_over_existing",
            setup: Setup::Shell("printf 'old one\\nold two\\n' > /tmp/capture_write_over.txt"),
            tool: "write",
            args: json!({ "filePath": "/tmp/capture_write_over.txt", "content": "new one\nnew two\nnew three\n" }),
        },
        Scenario {
            name: "edit",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/capture_edit.txt",
            ),
            tool: "edit",
            args: json!({
                "filePath": "/tmp/capture_edit.txt",
                "oldString": "line two", "newString": "line 2 (edited)"
            }),
        },
        Scenario {
            name: "edit_replace_all",
            setup: Setup::Shell(
                "printf 'foo a\\nkeep\\nfoo b\\nkeep\\nfoo c\\n' > /tmp/capture_edit_all.txt",
            ),
            tool: "edit",
            args: json!({
                "filePath": "/tmp/capture_edit_all.txt",
                "oldString": "foo", "newString": "bar", "replaceAll": true
            }),
        },
    ]
}

fn opencode_patch_scenarios() -> Vec<Scenario> {
    let patch =
        |body: &str| json!({ "patchText": format!("*** Begin Patch\n{body}\n*** End Patch") });
    vec![
        Scenario {
            name: "apply_patch_add",
            setup: Setup::None,
            tool: "apply_patch",
            args: patch("*** Add File: capture_patch_add.txt\n+hello\n+patch"),
        },
        Scenario {
            name: "apply_patch_update",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/capture_patch_update.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: capture_patch_update.txt\n@@\n line one\n-line two\n+line 2 (patched)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_update_move",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/capture_patch_from.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: capture_patch_from.txt\n*** Move to: capture_patch_to.txt\n@@\n line one\n-line two\n+line 2 (moved)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_delete",
            setup: Setup::Shell("printf 'going\\naway\\n' > /tmp/capture_patch_delete.txt"),
            tool: "apply_patch",
            args: patch("*** Delete File: capture_patch_delete.txt"),
        },
        Scenario {
            name: "apply_patch_multi_file",
            setup: Setup::Shell(
                "printf 'keep\\nold\\n' > /tmp/capture_multi_old.txt && printf 'x\\n' > /tmp/capture_multi_gone.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Add File: capture_multi_new.txt\n+new\n*** Update File: capture_multi_old.txt\n@@\n keep\n-old\n+new\n*** Delete File: capture_multi_gone.txt",
            ),
        },
    ]
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_edit_and_write_frames() {
    let scenarios = opencode_edit_scenarios();
    let wire = run_opencode("m", script_of(&scenarios)).await;
    record(
        &opencode_provenance("opencode_edit_and_write_frames"),
        &wire,
        &scenarios,
    );
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_apply_patch_frames() {
    let scenarios = opencode_patch_scenarios();
    let wire = run_opencode("gpt-5-mock", script_of(&scenarios)).await;
    record(
        &opencode_provenance("opencode_apply_patch_frames"),
        &wire,
        &scenarios,
    );
}

// -------------------------------------------------------------------------------------------
// Claude Code's subagents (the `subagents` client capability offered), run in the harness image.
// -------------------------------------------------------------------------------------------

/// What the turn's conversation asks its subagent to do; the scripted model tells the subagent's
/// requests from the turn's by it.
const SUBAGENT_TASK: &str = "SCOUT-TASK: read /etc/hostname and report what it says.";
/// What the subagent reports back.
const SUBAGENT_REPORT: &str = "SCOUT-REPORT: the hostname file was read.";

fn claude_image() -> String {
    std::env::var("NASIKO_CLAUDE_IMAGE")
        .unwrap_or_else(|_| "nasiko/harness-claude-code:0.1.0".into())
}

/// The text a Messages request's conversation opened with: its first user message.
fn opening_text(body: &Value) -> String {
    match &body["messages"][0]["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// A scripted Anthropic Messages server for the subagent scenario: the turn's conversation hands
/// [`SUBAGENT_TASK`] to a `general-purpose` subagent with the Agent tool, the subagent reads a file
/// and reports, and the turn ends. The subagent runs in the foreground (`run_in_background:
/// false`): Claude Code 2.1.337 runs agents in the background by default, when the Agent call
/// returns at once and the turn can end before the subagent does.
async fn subagent_messages(Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let tools = offered_tools(&body);
    let in_subagent = opening_text(&body).contains("SCOUT-TASK");
    eprintln!(
        "claude code asks ({}, {} results), offering {tools:?}",
        if in_subagent { "subagent" } else { "turn" },
        tool_results(&body)
    );
    let next = match (in_subagent, tool_results(&body)) {
        (false, 0) => find_tool(&tools, &["Agent", "Task"]).map(|name| ToolUse {
            id: "toolu_launch".into(),
            name,
            input: json!({
                "description": "Scout the host",
                "prompt": SUBAGENT_TASK,
                "subagent_type": "general-purpose",
                "run_in_background": false
            }),
        }),
        (true, 0) => find_tool(&tools, &["Read"]).map(|name| ToolUse {
            id: "toolu_scout_read".into(),
            name,
            input: json!({ "file_path": "/etc/hostname" }),
        }),
        _ => None,
    };
    let text = if in_subagent { SUBAGENT_REPORT } else { "done" };
    anthropic_stream(next.as_ref(), text)
}

impl Wire {
    /// The session the adapter opened for the turn (its `session/new` answer).
    fn root_session(&self) -> Option<String> {
        self.0
            .iter()
            .find_map(|m| m["result"]["sessionId"].as_str().map(str::to_owned))
    }

    /// Every `session/update` and `session/request_permission` the adapter wrote, in order, with
    /// the session each names, and the prompt's answer (`turn_end`, its stop reason) where it came;
    /// the agent's command list, long and beside the point, left out.
    fn session_frames(&self) -> Vec<Value> {
        self.0
            .iter()
            .filter_map(|m| match m["method"].as_str() {
                None => m["result"]["stopReason"]
                    .as_str()
                    .map(|stop| json!({ "turn_end": stop })),
                Some(method) => session_frame(method, m),
            })
            .collect()
    }
}

/// One `session/update` or `session/request_permission` as the subagent fixture keeps it.
fn session_frame(method: &str, m: &Value) -> Option<Value> {
    match method {
        "session/update"
            if m["params"]["update"]["sessionUpdate"] != "available_commands_update" =>
        {
            Some(json!({
                "session_id": m["params"]["sessionId"],
                "update": m["params"]["update"],
            }))
        }
        "session/request_permission" => Some(json!({
            "session_id": m["params"]["sessionId"],
            "permission_request": m["params"],
        })),
        _ => None,
    }
}

/// Run Claude Code's adapter in its harness image, `subagents` offered, its model the
/// [`subagent_messages`] script, and return the wire.
async fn run_claude_subagents() -> Wire {
    let port = serve(
        axum::Router::new()
            .route("/v1/messages", post(subagent_messages))
            .fallback(|| async { Json(json!({})) }),
    )
    .await;
    let mut launch = docker_launch(&format!(
        "--entrypoint claude-agent-acp -e ANTHROPIC_BASE_URL=http://host.docker.internal:{port} \
         -e ANTHROPIC_API_KEY=x -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 {}",
        claude_image()
    ));
    launch.config.subagents = true;
    run_adapter(launch).await
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn subagent_frames_from_claude_code_image() {
    let wire = run_claude_subagents().await;
    let root = wire.root_session().expect("the adapter opened a session");
    let frames = wire.session_frames();
    let kinds: Vec<String> = frames
        .iter()
        .map(|f| {
            let kind = match f["update"]["sessionUpdate"].as_str() {
                Some(kind) => kind,
                None if f.get("turn_end").is_some() => "turn_end",
                None => "permission_request",
            };
            // The prompt's answer names no session: it is the turn's own.
            let on = if f["session_id"] == root.as_str() || f.get("turn_end").is_some() {
                "root"
            } else {
                "child"
            };
            format!("{on}:{kind}")
        })
        .collect();
    eprintln!("captured subagent frames: {kinds:?}");
    assert!(
        kinds.iter().any(|k| k == "root:subagent_update"),
        "the adapter announced no subagent: {kinds:?}"
    );
    assert!(
        kinds.iter().any(|k| k.starts_with("child:")),
        "no update came on the subagent's session: {kinds:?}"
    );
    let provenance = Provenance {
        adapter: "claude-code",
        adapter_package: CLAUDE_PACKAGE,
        image: Some(claude_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CLAUDE_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 subagent_frames_from_claude_code_image",
            claude_image()
        ),
    };
    let fixture = json!({
        "provenance": provenance_json(&provenance, &wire),
        "scenario": "subagent",
        "root_session_id": root,
        "frames": frames,
    });
    let Some(out) = std::env::var(RECORD_ENV).ok().map(PathBuf::from) else {
        return;
    };
    let text = scrubbed(&serde_json::to_string_pretty(&fixture).unwrap());
    assert_clean(&text, "subagent");
    // Apart from the one-call captures in `claude-code/`, whose shape this is not.
    write_fixture(&out, "claude-code/subagents", "foreground", &text);
}

// -------------------------------------------------------------------------------------------
// Subagents launched in the background: what the adapter sends once the prompt is answered.
// -------------------------------------------------------------------------------------------

/// How long the scripted model takes over each of a background subagent's requests: long enough
/// that the turn's own reply is over before the subagent's first tool call.
const SUBAGENT_THINKS: Duration = Duration::from_secs(6);
/// The longest the recorder reads on once the prompt is answered.
const AFTER_TURN_LIMIT: Duration = Duration::from_secs(120);
/// How long the wire must stay quiet, once the subagent has ended, before the recorder stops.
const QUIET: Duration = Duration::from_secs(15);
/// The command the subagent runs, which the harness image's managed settings make it ask about.
const SCOUT_COMMAND: &str = "cat /etc/hostname";
/// What the scripted model answers the turn's conversation once Claude Code tells it that a
/// background task ended.
const FOLLOWUP_REPLY: &str = "FOLLOWUP: the scout has reported.";

/// What the client does once the prompt is answered.
#[derive(Clone, Copy, PartialEq, Eq)]
enum AfterTurn {
    /// Reads on, until the subagent has ended and the wire is quiet.
    Read,
    /// Sends `session/cancel` naming the subagent's session while its model request is in flight,
    /// then reads on as `Read` does.
    CancelChild,
}

impl AfterTurn {
    /// What the client did, as a fixture's `setup` says it.
    fn describe(self) -> String {
        let read = format!(
            "read on until the subagent ended and the wire was quiet for {} s, at most {} s",
            QUIET.as_secs(),
            AFTER_TURN_LIMIT.as_secs()
        );
        match self {
            Self::Read => read,
            Self::CancelChild => format!(
                "sent session/cancel naming the subagent's session while its model request was \
                 in flight, then {read}"
            ),
        }
    }
}

/// A run whose subagent the Agent tool launches with `run_in_background: true`.
struct BackgroundScenario {
    /// The fixture's name, under `claude-code/subagents/`.
    name: &'static str,
    /// The test that records it.
    test: &'static str,
    /// What the adapter's container gets in its environment besides the model's address.
    env: &'static [&'static str],
    after: AfterTurn,
}

/// One request the scripted model was asked, and how many lines the adapter had written when it
/// came, so it can be placed among the frames.
struct ModelRequest {
    wire_lines_before: usize,
    request: Value,
    answered: bool,
}

/// What the scripted model was asked, in order.
#[derive(Clone)]
struct ModelLog {
    wire: PathBuf,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    /// The tools [`ModelLog::offered`] keeps, by name, as the first request that offered each
    /// described it.
    schemas: Arc<Mutex<serde_json::Map<String, Value>>>,
}

impl ModelLog {
    fn new(tee: &Tee) -> Self {
        Self {
            wire: tee.log.clone(),
            requests: Arc::default(),
            schemas: Arc::default(),
        }
    }

    /// Record a request the model is about to answer; its index, for [`ModelLog::answered`].
    fn asked(&self, request: Value) -> usize {
        let wire_lines_before = wire_in(&self.wire).0.len();
        let mut requests = self.requests.lock().unwrap();
        requests.push(ModelRequest {
            wire_lines_before,
            request,
            answered: false,
        });
        requests.len() - 1
    }

    fn answered(&self, index: usize) {
        self.requests.lock().unwrap()[index].answered = true;
    }

    /// Whether one of the subagent's requests has come and is not answered yet.
    fn subagent_waiting(&self) -> bool {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .any(|r| r.request["conversation"] == "subagent" && !r.answered)
    }

    /// Keep each tool of `names` that `body` offers and is not kept yet: its parameters, and its
    /// `run_in_background` in full.
    fn offered(&self, body: &Value, names: &[&str]) {
        let mut kept = self.schemas.lock().unwrap();
        for tool in body["tools"].as_array().into_iter().flatten() {
            let Some(name) = tool["name"].as_str() else {
                continue;
            };
            if !names.contains(&name) || kept.contains_key(name) {
                continue;
            }
            let properties = &tool["input_schema"]["properties"];
            kept.insert(
                name.to_owned(),
                json!({
                    "parameters": properties
                        .as_object()
                        .map(|p| p.keys().cloned().collect::<Vec<_>>()),
                    "run_in_background": properties["run_in_background"],
                }),
            );
        }
    }
}

/// A scripted Anthropic Messages server for the background scenarios: the turn's conversation
/// hands [`SUBAGENT_TASK`] to a `general-purpose` subagent with `run_in_background: true` and ends
/// its reply; the subagent, [`SUBAGENT_THINKS`] over each request, reads a file, runs
/// [`SCOUT_COMMAND`] and reports; told that a background task ended, the turn's conversation
/// answers [`FOLLOWUP_REPLY`].
async fn background_messages(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let tools = offered_tools(&body);
    let in_subagent = opening_text(&body).contains("SCOUT-TASK");
    let results = tool_results(&body);
    let notification = task_notification(&body);
    let (next, text) = if in_subagent {
        (scout_call(&tools, results), SUBAGENT_REPORT)
    } else {
        model.offered(&body, &["Agent", "Bash"]);
        let launch = if results == 0 {
            background_launch(&tools)
        } else {
            None
        };
        let reply = if notification.is_some() {
            FOLLOWUP_REPLY
        } else {
            "done"
        };
        (launch, reply)
    };
    let index = model.asked(json!({
        "conversation": conversation(&tools, in_subagent),
        "tools_offered": tools,
        "tool_results": results,
        "last_tool_result": last_tool_result(&body),
        "task_notification": notification,
        "answer": next
            .as_ref()
            .map_or_else(|| format!("text: {text}"), |call| format!("tool_use: {}", call.name)),
    }));
    if in_subagent {
        tokio::time::sleep(SUBAGENT_THINKS).await;
    }
    model.answered(index);
    anthropic_stream(next.as_ref(), text)
}

/// The Agent call that hands [`SUBAGENT_TASK`] to a `general-purpose` subagent in the background.
fn background_launch(tools: &[String]) -> Option<ToolUse> {
    find_tool(tools, &["Agent", "Task"]).map(|name| ToolUse {
        id: "toolu_launch".into(),
        name,
        input: json!({
            "description": "Scout the host",
            "prompt": SUBAGENT_TASK,
            "subagent_type": "general-purpose",
            "run_in_background": true
        }),
    })
}

/// The subagent's call once it holds `results` tool results: read a file, then run a command.
fn scout_call(tools: &[String], results: usize) -> Option<ToolUse> {
    let (id, tool, input) = match results {
        0 => (
            "toolu_scout_read",
            "Read",
            json!({ "file_path": "/etc/hostname" }),
        ),
        1 => (
            "toolu_scout_bash",
            "Bash",
            json!({ "command": SCOUT_COMMAND, "description": "Print the hostname" }),
        ),
        _ => return None,
    };
    find_tool(tools, &[tool]).map(|name| ToolUse {
        id: id.into(),
        name,
        input,
    })
}

/// The texts of a Messages request's user messages, tool results left out.
fn user_texts(body: &Value) -> Vec<String> {
    body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["role"] == "user")
        .flat_map(|m| match &m["content"] {
            Value::String(text) => vec![text.clone()],
            Value::Array(blocks) => blocks
                .iter()
                .filter_map(|block| block["text"].as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// The last `<task-notification>` a Messages request's conversation holds: how Claude Code tells
/// the model that a background task ended.
fn task_notification(body: &Value) -> Option<String> {
    user_texts(body)
        .into_iter()
        .rev()
        .find(|text| text.contains("<task-notification>"))
}

/// The text of a Messages request's last tool result.
fn last_tool_result(body: &Value) -> Option<String> {
    let last = body["messages"]
        .as_array()?
        .iter()
        .rev()
        .flat_map(|m| {
            m["content"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .rev()
        })
        .find(|block| block["type"] == "tool_result")?;
    Some(match &last["content"] {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| part["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    })
}

/// Which conversation a model request belongs to: the subagent's, the turn's own (`root`), or an
/// `aside` that offers no tools (a title, a summary), which the adapter makes beside both.
fn conversation(tools: &[String], in_subagent: bool) -> &'static str {
    match (tools.is_empty(), in_subagent) {
        (true, _) => "aside",
        (false, true) => "subagent",
        (false, false) => "root",
    }
}

impl Wire {
    /// The frames [`Wire::session_frames`] keeps, and the adapter's other requests and
    /// notifications that name a session or are the protocol's own (`$/...`, such as a withdrawn
    /// request), each with the index of its line on the wire. Notifications about the connection
    /// (its sign-in status, which names the credential kind) are left out.
    fn frames_by_line(&self) -> Vec<(usize, Value)> {
        self.0
            .iter()
            .enumerate()
            .filter_map(|(line, m)| {
                let frame = match m["method"].as_str() {
                    // The answer to the stop the async-task recorder sends through the inbox.
                    None if m["id"] == ASYNC_STOP_ID => Some(json!({ "answer": m })),
                    None => m["result"]["stopReason"]
                        .as_str()
                        .map(|stop| json!({ "turn_end": stop })),
                    Some(method @ ("session/update" | "session/request_permission")) => {
                        session_frame(method, m)
                    }
                    Some(method)
                        if m["params"]["sessionId"].is_string() || method.starts_with("$/") =>
                    {
                        Some(json!({
                            "session_id": m["params"]["sessionId"],
                            "message": { "method": method, "params": m["params"] },
                        }))
                    }
                    Some(_) => None,
                };
                frame.map(|frame| (line, frame))
            })
            .collect()
    }

    /// The `subagent_update`s about the session `child`, in order.
    fn subagent_updates<'a>(&'a self, child: &'a str) -> impl Iterator<Item = &'a Value> + 'a {
        self.0
            .iter()
            .filter(|m| m["method"] == "session/update")
            .map(|m| &m["params"]["update"])
            .filter(move |update| {
                update["sessionUpdate"] == "subagent_update" && update["sessionId"] == child
            })
    }

    /// The first subagent the adapter announced on the session `root`.
    fn subagent_of(&self, root: &str) -> Option<String> {
        self.0.iter().find_map(|m| {
            let update = &m["params"]["update"];
            (m["method"] == "session/update"
                && m["params"]["sessionId"] == root
                && update["sessionUpdate"] == "subagent_update")
                .then(|| update["sessionId"].as_str().map(str::to_owned))
                .flatten()
        })
    }

    /// Whether the last state the adapter reported for the subagent `child` is an end.
    fn subagent_ended(&self, child: &str) -> bool {
        self.subagent_updates(child)
            .filter_map(|update| update["state"]["state"].as_str())
            .last()
            .is_some_and(|state| !matches!(state, "running" | "requires_action"))
    }
}

/// Run the adapter `launch` names through `tee`: open a session, prompt it, and once the prompt is
/// answered keep the connection open and do what `after` says while the wire is read on
/// ([`read_past_turn`]). Returns the turn's session and what the client sent after the turn, each
/// with how many lines the adapter had written by then.
async fn run_past_turn(
    tee: &Tee,
    launch: Launch,
    after: AfterTurn,
    model: &ModelLog,
) -> (String, Vec<(usize, Value)>) {
    let (conn, root) = open_session(tee, &launch.command, launch.cwd, launch.config).await;
    prompt_to_end(&conn, root.clone()).await;
    let root = root.0.to_string();
    let sent = read_past_turn(tee, &root, after, model).await;
    stop_adapter(conn, launch.stop).await;
    (root, sent)
}

/// Read the adapter's wire once the prompt is answered, doing what `after` says when it is due,
/// until the subagent has ended and the wire has been quiet for [`QUIET`], or for at most
/// [`AFTER_TURN_LIMIT`]. The connection stays open meanwhile, so the agent's permission requests are
/// answered as they come.
async fn read_past_turn(
    tee: &Tee,
    root: &str,
    after: AfterTurn,
    model: &ModelLog,
) -> Vec<(usize, Value)> {
    let start = tokio::time::Instant::now();
    let (mut lines, mut changed) = (0, start);
    let mut sent = Vec::new();
    while start.elapsed() < AFTER_TURN_LIMIT {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let wire = tee.wire();
        if wire.0.len() != lines {
            lines = wire.0.len();
            changed = tokio::time::Instant::now();
        }
        let child = wire.subagent_of(root);
        if let Some(child) = &child
            && after == AfterTurn::CancelChild
            && sent.is_empty()
            && model.subagent_waiting()
            && !wire.subagent_ended(child)
        {
            let cancel = json!({
                "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": child }
            });
            tee.send(&cancel.to_string()).await;
            sent.push((lines, cancel));
        }
        let ended = child
            .as_deref()
            .is_none_or(|child| wire.subagent_ended(child));
        if ended && changed.elapsed() >= QUIET {
            break;
        }
    }
    sent
}

/// `what`, with how many of `frames` the adapter had written before it (`wire_lines_before` is how
/// many lines it had written). A request the model gets and the frames the adapter writes race, so
/// the place is approximate.
fn placed(frames: &[(usize, Value)], wire_lines_before: usize, mut what: Value) -> Value {
    let before = frames
        .iter()
        .filter(|(line, _)| *line < wire_lines_before)
        .count();
    what["frames_before"] = json!(before);
    what
}

/// One line per frame: its place, the session it names (the turn's, or the subagent's), and what
/// it is.
fn print_frames(frames: &[(usize, Value)], root: &str) {
    for (index, (_, frame)) in frames.iter().enumerate() {
        let on = if frame["session_id"] == root {
            "root"
        } else if frame["session_id"].is_string() {
            "child"
        } else {
            "-"
        };
        let update = &frame["update"];
        let what = match update["sessionUpdate"].as_str() {
            Some("subagent_update") => format!("subagent_update {}", update["state"]),
            Some(kind @ ("agent_message_chunk" | "session_message_chunk")) => {
                format!("{kind} {}", update["content"]["text"])
            }
            Some(kind) if kind.starts_with("async_task_") => format!(
                "{kind} {} {} {} {}",
                update["asyncTaskId"], update["taskType"], update["state"], update["toolCallId"]
            ),
            Some(kind) => format!("{kind} {}", update["toolCallId"]),
            None if frame.get("answer").is_some() => format!("answer {}", frame["answer"]),
            None if frame.get("turn_end").is_some() => format!("turn_end {}", frame["turn_end"]),
            None if frame.get("permission_request").is_some() => format!(
                "permission_request {}",
                frame["permission_request"]["toolCall"]["toolCallId"]
            ),
            None => format!("{}", frame["message"]["method"]),
        };
        eprintln!("frame {index:>3} {on:<5} {what}");
    }
}

/// Serve [`background_messages`], logging to `model`; its port.
async fn start_background_model(model: &ModelLog) -> u16 {
    serve(
        axum::Router::new()
            .route("/v1/messages", post(background_messages))
            .fallback(|| async { Json(json!({})) })
            .with_state(model.clone()),
    )
    .await
}

/// The Claude Code harness image, its model the server on `port`, offered `subagents`; `extra` is
/// more `docker run` arguments (env, mounts) before the image.
fn claude_background_launch(port: u16, extra: &str) -> Launch {
    let mut launch = docker_launch(&format!(
        "--entrypoint claude-agent-acp -e ANTHROPIC_BASE_URL=http://host.docker.internal:{port} \
         -e ANTHROPIC_API_KEY=x -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 {extra}{}",
        claude_image()
    ));
    launch.config.subagents = true;
    launch
}

/// Record one background scenario from the Claude Code harness image.
async fn record_background(scenario: BackgroundScenario) {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = start_background_model(&model).await;
    let env: String = scenario.env.iter().map(|e| format!("-e {e} ")).collect();
    let launch = claude_background_launch(port, &env);
    let (root, sent) = run_past_turn(&tee, launch, scenario.after, &model).await;
    let provenance = Provenance {
        adapter: "claude-code",
        adapter_package: CLAUDE_PACKAGE,
        image: Some(claude_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CLAUDE_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 --exact {}",
            claude_image(),
            scenario.test
        ),
    };
    record_past_turn(PastTurnRecord {
        provenance,
        folder: "subagents",
        name: scenario.name,
        setup: json!({
            "subagents_offered": true,
            "adapter_env": scenario.env,
            "launch": "Agent, subagent_type general-purpose, run_in_background: true",
            "subagent": format!(
                "Read /etc/hostname, then Bash `{SCOUT_COMMAND}`, then report; the scripted model \
                 answers each of its requests after {} s",
                SUBAGENT_THINKS.as_secs()
            ),
            "permissions": "every request approved once through Nasiko's ask gate",
            "after_turn": scenario.after.describe(),
        }),
        root,
        wire: tee.wire(),
        model: &model,
        sent,
        seen_ms: Vec::new(),
    });
}

/// What a run past the turn recorded.
struct PastTurnRecord<'a> {
    provenance: Provenance,
    /// The folder of the fixture, under `<adapter>/` (`subagents`, `async_tasks`).
    folder: &'a str,
    /// The fixture's name, under `<adapter>/<folder>/`.
    name: &'a str,
    /// How the run was set up, as the fixture says it.
    setup: Value,
    root: String,
    wire: Wire,
    model: &'a ModelLog,
    sent: Vec<(usize, Value)>,
    /// When the recorder first saw each line of the wire, in ms after the prompt was answered, by
    /// the line's index (`None` for a line already there); empty for a run that did not time them.
    seen_ms: Vec<Option<u64>>,
}

/// Print what a run past the turn recorded, check that its prompt was answered, and with
/// `NASIKO_RECORD_FIXTURES` set write its fixture: every frame in order, each model request and
/// each message the client sent after the turn placed among them (`frames_before`).
fn record_past_turn(record: PastTurnRecord<'_>) {
    let frames = record.wire.frames_by_line();
    print_frames(&frames, &record.root);
    let requests: Vec<Value> = record
        .model
        .requests
        .lock()
        .unwrap()
        .iter()
        .map(|r| placed(&frames, r.wire_lines_before, r.request.clone()))
        .collect();
    for request in &requests {
        eprintln!("model request {request}");
    }
    let schemas = Value::Object(record.model.schemas.lock().unwrap().clone());
    eprintln!("tool schemas {schemas}");
    assert!(
        frames.iter().any(|(_, f)| f.get("turn_end").is_some()),
        "the prompt was never answered"
    );
    let fixture = json!({
        "provenance": provenance_json(&record.provenance, &record.wire),
        "scenario": format!("{}/{}", record.folder, record.name),
        "setup": record.setup,
        "root_session_id": record.root,
        "tool_schemas": schemas,
        "frames": frames
            .iter()
            .map(|(line, frame)| match record.seen_ms.get(*line) {
                Some(Some(ms)) => {
                    let mut frame = frame.clone();
                    frame["ms_after_reply"] = json!(ms);
                    frame
                }
                _ => frame.clone(),
            })
            .collect::<Vec<_>>(),
        "model_requests": requests,
        "client_sent": record.sent
            .into_iter()
            .map(|(lines, message)| placed(&frames, lines, json!({ "message": message })))
            .collect::<Vec<_>>(),
    });
    let Some(out) = std::env::var(RECORD_ENV).ok().map(PathBuf::from) else {
        return;
    };
    let text = scrubbed(&serde_json::to_string_pretty(&fixture).unwrap());
    assert_clean(&text, record.name);
    let dir = format!("{}/{}", record.provenance.adapter, record.folder);
    write_fixture(&out, &dir, record.name, &text);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_background_subagent() {
    record_background(BackgroundScenario {
        name: "background",
        test: "claude_image_background_subagent",
        env: &[],
        after: AfterTurn::Read,
    })
    .await;
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_background_disabled() {
    record_background(BackgroundScenario {
        name: "background_disabled",
        test: "claude_image_background_disabled",
        env: &["CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1"],
        after: AfterTurn::Read,
    })
    .await;
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_background_cancel() {
    record_background(BackgroundScenario {
        name: "background_cancel",
        test: "claude_image_background_cancel",
        env: &[],
        after: AfterTurn::CancelChild,
    })
    .await;
}

// -------------------------------------------------------------------------------------------
// Codex: which tools it offers its model, and whether one starts a subagent.
// -------------------------------------------------------------------------------------------

/// A scripted Responses server that keeps the tools of the first request that offers any, and
/// answers every request `done`.
async fn codex_tool_probe(
    State(seen): State<Arc<Mutex<Option<Value>>>>,
    Json(body): Json<Value>,
) -> Response {
    let mut seen = seen.lock().unwrap();
    if seen.is_none() && body["tools"].as_array().is_some_and(|t| !t.is_empty()) {
        *seen = Some(body["tools"].clone());
    }
    responses_stream(
        json!({ "type": "message", "role": "assistant", "id": "msg_1",
                              "content": [{ "type": "output_text", "text": "done" }] }),
    )
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_offered_tools() {
    let seen = Arc::new(Mutex::new(None));
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(codex_tool_probe))
            .with_state(seen.clone()),
    )
    .await;
    let (mut launch, home) = codex_launch(port);
    // As Nasiko's turn driver offers it.
    launch.config.subagents = true;
    let _ = run_adapter(launch).await;
    let _ = std::fs::remove_dir_all(home);
    let tools = seen.lock().unwrap().clone().expect("codex asked its model");
    for tool in tools.as_array().into_iter().flatten() {
        let nested: Vec<&str> = tool["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t["name"].as_str())
            .collect();
        eprintln!(
            "codex offers: type={} name={} namespace={} nested={nested:?}",
            tool["type"], tool["name"], tool["namespace"]
        );
    }
    eprintln!("codex tools in full: {tools}");
}

/// The texts of a Responses request's input messages of `role`, in order.
fn responses_texts(body: &Value, role: &str) -> Vec<String> {
    body["input"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "message" && item["role"] == role)
        .flat_map(|item| match &item["content"] {
            Value::String(text) => vec![text.clone()],
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part["text"].as_str().map(str::to_owned))
                .collect(),
            _ => Vec::new(),
        })
        .collect()
}

/// The names a Responses request offers its model: each function's, and each one inside a
/// namespace as `<namespace>.<name>`.
fn responses_tools(body: &Value) -> Vec<String> {
    body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|tool| match tool["tools"].as_array() {
            Some(inner) => inner
                .iter()
                .filter_map(|t| t["name"].as_str())
                .map(|name| format!("{}.{name}", tool["name"].as_str().unwrap_or_default()))
                .collect::<Vec<_>>(),
            None => tool["name"]
                .as_str()
                .map(str::to_owned)
                .into_iter()
                .collect(),
        })
        .collect()
}

/// The command Codex's subagent runs: one the image's rules do not allow outright (`cat` is), so
/// Codex asks before it runs.
const CODEX_SCOUT_COMMAND: &str = "touch /tmp/scout.txt";

/// A scripted Responses server for Codex's subagent: the turn's conversation spawns an agent with
/// `multi_agent_v1.spawn_agent` and ends its reply; the agent, [`SUBAGENT_THINKS`] over each
/// request, runs [`CODEX_SCOUT_COMMAND`] and reports; any later request of the turn's conversation
/// is answered [`FOLLOWUP_REPLY`].
async fn codex_spawn_responses(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    let tools = responses_tools(&body);
    let users = responses_texts(&body, "user");
    let in_subagent = !users.iter().any(|t| t.contains("make the changes"))
        && users.iter().any(|t| t.contains("SCOUT-TASK"));
    let input = body["input"].as_array().cloned().unwrap_or_default();
    let outputs = input
        .iter()
        .filter(|item| item["type"] == "function_call_output")
        .count();
    let last_input = input.last().cloned().unwrap_or_default();
    let shell: Vec<&str> = tools.iter().map(String::as_str).collect();
    let item = if tools.is_empty() {
        None
    } else if in_subagent {
        let scout = Call {
            id: "call_scout".into(),
            tool: "bash",
            args: json!({ "command": CODEX_SCOUT_COMMAND }),
        };
        (outputs == 0).then(|| codex_function_call(&scout, &shell))
    } else {
        (outputs == 0).then(|| {
            json!({ "type": "function_call", "id": "fc_spawn", "call_id": "call_spawn",
                    "namespace": "multi_agent_v1", "name": "spawn_agent",
                    "arguments": json!({ "message": SUBAGENT_TASK }).to_string() })
        })
    };
    let text = if in_subagent {
        SUBAGENT_REPORT
    } else if tools.is_empty() || (outputs == 1 && last_input["type"] == "function_call_output") {
        "done"
    } else {
        FOLLOWUP_REPLY
    };
    let index = model.asked(json!({
        "conversation": conversation(&tools, in_subagent),
        "tools_offered": tools,
        "function_call_outputs": outputs,
        "last_input": last_input,
        "answer": item
            .as_ref()
            .map_or_else(|| format!("text: {text}"), |call| format!("function_call: {}", call["name"])),
    }));
    if in_subagent {
        tokio::time::sleep(SUBAGENT_THINKS).await;
    }
    model.answered(index);
    responses_stream(item.unwrap_or_else(|| {
        json!({ "type": "message", "role": "assistant", "id": "msg_1",
                "content": [{ "type": "output_text", "text": text }] })
    }))
}

/// Run the Codex harness image through `tee` with [`codex_spawn_responses`] as its model, logging
/// to `model`, past the turn: the turn's session, what the client sent after it, and Codex's home
/// (its `CODEX_HOME`, mounted from this machine), for the caller to read and then remove.
async fn run_codex_spawn(tee: &Tee, model: &ModelLog) -> (String, Vec<(usize, Value)>, PathBuf) {
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(codex_spawn_responses))
            .with_state(model.clone()),
    )
    .await;
    let (mut launch, home) = codex_launch(port);
    // As Nasiko's turn driver offers it.
    launch.config.subagents = true;
    let (root, sent) = run_past_turn(tee, launch, AfterTurn::Read, model).await;
    (root, sent, home)
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_spawn_agent_past_turn() {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let (root, sent, home) = run_codex_spawn(&tee, &model).await;
    let _ = std::fs::remove_dir_all(home);
    let provenance = Provenance {
        adapter: "codex",
        adapter_package: CODEX_PACKAGE,
        image: Some(codex_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CODEX_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 --exact codex_spawn_agent_past_turn",
            codex_image()
        ),
    };
    record_past_turn(PastTurnRecord {
        provenance,
        folder: "subagents",
        name: "spawn_agent",
        setup: json!({
            "subagents_offered": true,
            "launch": "multi_agent_v1.spawn_agent with a message, fork_context omitted",
            "subagent": format!(
                "runs `{CODEX_SCOUT_COMMAND}` with its shell tool, then reports; the scripted model \
                 answers each of its requests after {} s",
                SUBAGENT_THINKS.as_secs()
            ),
            "permissions": "every request approved once through Nasiko's ask gate",
            "after_turn": AfterTurn::Read.describe(),
        }),
        root,
        wire: tee.wire(),
        model: &model,
        sent,
        seen_ms: Vec::new(),
    });
}

// -------------------------------------------------------------------------------------------
// Subagent transcripts: the file a harness keeps of a subagent's whole conversation, which
// `GET /api/sessions/{id}/subagents/{subagent_id}/transcript` reads from the session's sandbox.
// -------------------------------------------------------------------------------------------

/// A subagent's transcript, as its harness wrote it, and where it found it.
struct TranscriptRecord<'a> {
    provenance: Provenance,
    /// The fixture's name, under `<adapter>/subagents/`.
    name: &'a str,
    /// How the run was set up, as the fixture says it.
    setup: Value,
    root: String,
    /// The subagent's session id, as the adapter's `subagent_update` named it.
    subagent: String,
    /// The harness's state folder, mounted from this machine for the run.
    state_dir: &'a Path,
    /// Where `state_dir` is under the harness's `HOME` in a session (`.claude`, `.codex`).
    in_home: &'a str,
    /// The transcript, under `state_dir`.
    file: PathBuf,
    /// What the adapter wrote, for the provenance's `agent_info`.
    wire: Wire,
}

/// Longest transcript line a fixture keeps: the harnesses also write their request bookkeeping
/// (Claude Code's `attachment` and `api-request-*` records) as lines of tens of KiB, which a
/// fixture of the conversation does without. The lines kept are verbatim.
const MAX_FIXTURE_LINE_BYTES: usize = 4096;

/// Every file under `dir`, as a path relative to it, sorted.
fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(current) = dirs.pop() {
        for entry in std::fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if let Ok(relative) = path.strip_prefix(dir) {
                found.push(relative.to_string_lossy().into_owned());
            }
        }
    }
    found.sort();
    found
}

/// Print where the harness kept the subagent's transcript and, with `NASIKO_RECORD_FIXTURES` set,
/// write it as a fixture: the file's lines (those up to [`MAX_FIXTURE_LINE_BYTES`]), its path under
/// the harness's `HOME`, and the files of the harness's transcript store (names only).
fn record_transcript(record: TranscriptRecord<'_>) {
    let home_path = |relative: &str| format!("{}/{relative}", record.in_home);
    let relative = record
        .file
        .strip_prefix(record.state_dir)
        .expect("the transcript is in the state folder")
        .to_string_lossy()
        .into_owned();
    // The files of the harness's transcript store (`projects/`, `sessions/`): the session's own
    // transcript beside its subagent's. The rest of the state folder is the harness's settings.
    let store = relative.split('/').next().unwrap_or_default();
    let files: Vec<String> = files_under(record.state_dir)
        .iter()
        .filter(|f| f.starts_with(&format!("{store}/")))
        .map(|f| home_path(f))
        .collect();
    eprintln!("state files {files:#?}");
    eprintln!(
        "subagent {} transcript at ~/{}",
        record.subagent,
        home_path(&relative)
    );
    let transcript = std::fs::read_to_string(&record.file).expect("a readable transcript");
    let (kept, left_out): (Vec<&str>, Vec<&str>) = transcript
        .lines()
        .partition(|line| line.len() <= MAX_FIXTURE_LINE_BYTES);
    let fixture = json!({
        "provenance": provenance_json(&record.provenance, &record.wire),
        "scenario": format!("subagents/{}", record.name),
        "setup": record.setup,
        "root_session_id": record.root,
        "subagent_id": record.subagent,
        "path_in_home": home_path(&relative),
        "store_files": files,
        "lines_left_out": format!(
            "{} of {} lines, each over {MAX_FIXTURE_LINE_BYTES} bytes",
            left_out.len(),
            kept.len() + left_out.len()
        ),
        "transcript": kept.iter().map(|line| format!("{line}\n")).collect::<String>(),
    });
    let Some(out) = std::env::var(RECORD_ENV).ok().map(PathBuf::from) else {
        return;
    };
    let text = scrubbed(&serde_json::to_string_pretty(&fixture).unwrap());
    assert_clean(&text, record.name);
    let dir = format!("{}/subagents", record.provenance.adapter);
    write_fixture(&out, &dir, record.name, &text);
}

/// Claude Code's background subagent, with the CLI's state folder (`~/.claude`) mounted from this
/// machine, so the transcript it keeps of the subagent outlives the container.
#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_subagent_transcript() {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = start_background_model(&model).await;
    let state_dir =
        std::env::temp_dir().join(format!("nasiko-capture-claude-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&state_dir).unwrap();
    // HOME is /tmp in the recorder's containers, so this is the CLI's `~/.claude`.
    let launch =
        claude_background_launch(port, &format!("-v {}:/tmp/.claude ", state_dir.display()));
    let (root, _) = run_past_turn(&tee, launch, AfterTurn::Read, &model).await;
    let subagent = tee
        .wire()
        .subagent_of(&root)
        .expect("a subagent was announced");
    let wanted = format!("/{root}/subagents/agent-{subagent}.jsonl");
    let file = files_under(&state_dir)
        .into_iter()
        .find(|f| f.starts_with("projects/") && format!("/{f}").ends_with(&wanted))
        .map(|f| state_dir.join(f));
    let Some(file) = file else {
        eprintln!("state files {:#?}", files_under(&state_dir));
        let _ = std::fs::remove_dir_all(&state_dir);
        panic!("no transcript named after subagent {subagent} of session {root}");
    };
    record_transcript(TranscriptRecord {
        provenance: Provenance {
            adapter: "claude-code",
            adapter_package: CLAUDE_PACKAGE,
            image: Some(claude_image()),
            host_install: None,
            rerecord: format!(
                "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CLAUDE_IMAGE={} \
                 cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
                 --test-threads=1 --exact claude_image_subagent_transcript",
                claude_image()
            ),
        },
        name: "background_transcript",
        setup: json!({
            "run": "as subagents/background: Agent, subagent_type general-purpose, \
                    run_in_background: true; read on until the subagent ended",
            "state_dir": "the CLI's ~/.claude mounted from the recording machine",
            "cwd": WORKSPACE,
        }),
        root,
        subagent,
        state_dir: &state_dir,
        in_home: ".claude",
        file,
        wire: tee.wire(),
    });
    let _ = std::fs::remove_dir_all(&state_dir);
}

/// Codex's spawned subagent: the rollout Codex keeps of the subagent's thread, in its
/// `CODEX_HOME` (mounted from this machine by [`codex_launch`]).
#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_spawn_agent_transcript() {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let (root, _, home) = run_codex_spawn(&tee, &model).await;
    let subagent = tee
        .wire()
        .subagent_of(&root)
        .expect("a subagent was announced");
    let thread = subagent
        .rsplit_once(":subagent:")
        .map(|(_, thread)| thread.to_owned())
        .expect("Codex names a subagent <root>:subagent:<thread>");
    let file = files_under(&home)
        .into_iter()
        .find(|f| f.starts_with("sessions/") && f.ends_with(&format!("-{thread}.jsonl")))
        .map(|f| home.join(f));
    let Some(file) = file else {
        eprintln!("state files {:#?}", files_under(&home));
        let _ = std::fs::remove_dir_all(&home);
        panic!("no rollout named after thread {thread}");
    };
    record_transcript(TranscriptRecord {
        provenance: Provenance {
            adapter: "codex",
            adapter_package: CODEX_PACKAGE,
            image: Some(codex_image()),
            host_install: None,
            rerecord: format!(
                "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CODEX_IMAGE={} \
                 cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
                 --test-threads=1 --exact codex_spawn_agent_transcript",
                codex_image()
            ),
        },
        name: "spawn_agent_transcript",
        setup: json!({
            "run": "as subagents/spawn_agent: multi_agent_v1.spawn_agent with a message; \
                    read on until the subagent ended",
            "state_dir": "CODEX_HOME mounted from the recording machine; a session's is ~/.codex",
            "cwd": WORKSPACE,
        }),
        root,
        subagent,
        state_dir: &home,
        in_home: ".codex",
        file,
        wire: tee.wire(),
    });
    let _ = std::fs::remove_dir_all(&home);
}

// -------------------------------------------------------------------------------------------
// Steering: what an adapter does with a message sent while a prompt's turn still runs.
// -------------------------------------------------------------------------------------------

/// The date the steer fixtures were recorded (the others keep [`RECORDED_ON`]).
const STEER_RECORDED_ON: &str = "2026-12-10";
/// What marks a steer run's own texts in a model request.
const STEER_MARK: &str = "STEER-";
/// The first prompt, which the client sends as a turn (`AcpConnection::prompt`).
const STEER_FIRST: &str = "STEER-ONE: read the three notes, one at a time, then summarize them.";
/// What the client sends while the first prompt's turn runs.
const STEER_SECOND: &str = "STEER-TWO: also add a README line saying STEERED.";
/// The part of [`STEER_SECOND`] the scripted model looks for.
const STEER_SECOND_MARK: &str = "STEER-TWO";
/// How many notes the turn's conversation reads, one tool call per model request, before it
/// answers.
const STEER_STEPS: usize = 3;
/// How long the scripted model takes over each request of the turn's conversation.
const STEER_THINKS: Duration = Duration::from_secs(4);
/// Where the notes are inside the container: in the session's directory, so reading one asks
/// nothing.
const STEER_NOTES: &str = "/tmp/steer";
/// The id of the request the client sends beside its own, through the `tee`'s inbox.
const STEER_REQUEST_ID: &str = "steer-2";
/// The longest a steer run reads the wire.
const STEER_LIMIT: Duration = Duration::from_secs(300);
/// How long the wire must stay quiet, once both requests are answered, before the run stops.
const STEER_QUIET: Duration = Duration::from_secs(10);

/// What the client sends while the first prompt's turn runs.
#[derive(Clone, Copy)]
enum Steer {
    /// A second `session/prompt` on the same session (`AcpConnection::prompt` refuses to send one).
    SecondPrompt,
    /// The `_session/steering` request both adapters advertise in their `initialize` answer.
    SteeringRequest,
    /// `session/cancel` for the turn's session, then at once a second `session/prompt`.
    CancelThenPrompt,
}

impl Steer {
    /// The fixture's name, under `<adapter>/steer/`.
    fn fixture(self) -> &'static str {
        match self {
            Self::SecondPrompt => "second_prompt_mid_turn",
            Self::SteeringRequest => "steering_request_mid_turn",
            Self::CancelThenPrompt => "cancel_then_prompt",
        }
    }

    /// What the client sent, as a fixture's `setup` says it.
    fn describe(self) -> &'static str {
        match self {
            Self::SecondPrompt => "a second session/prompt (id steer-2) on the turn's session",
            Self::SteeringRequest => {
                "a _session/steering request (id steer-2) on the turn's session, without _meta"
            }
            Self::CancelThenPrompt => {
                "session/cancel naming the turn's session, then in the same write a second \
                 session/prompt (id steer-2)"
            }
        }
    }

    /// The messages the client writes to the adapter's stdin, in order.
    fn messages(self, session: &str) -> Vec<Value> {
        let request = |method: &str| {
            json!({ "jsonrpc": "2.0", "id": STEER_REQUEST_ID, "method": method, "params": {
                "sessionId": session, "prompt": [{ "type": "text", "text": STEER_SECOND }] } })
        };
        match self {
            Self::SecondPrompt => vec![request("session/prompt")],
            Self::SteeringRequest => vec![request("_session/steering")],
            Self::CancelThenPrompt => vec![
                json!({ "jsonrpc": "2.0", "method": "session/cancel",
                        "params": { "sessionId": session } }),
                request("session/prompt"),
            ],
        }
    }
}

/// Write the notes the turn's conversation reads into a new directory on this machine, which the
/// container mounts at [`STEER_NOTES`]; the directory, to remove once the run is over.
fn steer_notes() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("nasiko-capture-notes-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    for (index, word) in ["alpha", "beta", "gamma"].iter().enumerate() {
        let n = index + 1;
        std::fs::write(
            dir.join(format!("note{n}.txt")),
            format!("note {n}: {word}\n"),
        )
        .unwrap();
    }
    dir
}

/// `launch` with `notes` mounted read-only at [`STEER_NOTES`].
fn with_notes(mut launch: Launch, notes: &Path) -> Launch {
    launch.command = launch.command.replacen(
        "docker run -i ",
        &format!("docker run -i -v {}:{STEER_NOTES}:ro ", notes.display()),
        1,
    );
    launch
}

fn note_path(n: usize) -> String {
    format!("{STEER_NOTES}/note{n}.txt")
}

/// One model request of a steer run, as the scripted model reads it.
struct SteerRequest {
    tools: Vec<String>,
    /// How many tool results its conversation holds.
    results: usize,
    /// Its user texts that hold [`STEER_MARK`], each with where it is.
    steer_texts: Vec<Value>,
    /// Its conversation in order, one entry per message: the role and the kinds of its parts.
    layout: Vec<String>,
}

/// What the scripted model answers one request of a steer run.
enum SteerAnswer {
    /// Read note `n` (from 1) with one tool call.
    Read(usize),
    /// End the reply with this text.
    Say(&'static str),
}

impl SteerAnswer {
    /// For the turn's conversation, the next note while it holds fewer than [`STEER_STEPS`] tool
    /// results, else a summary that says whether the request carried [`STEER_SECOND`]. A request
    /// that offers no tools (an aside, such as a title) gets a short text.
    fn for_request(request: &SteerRequest) -> Self {
        if request.tools.is_empty() {
            return Self::Say("ok");
        }
        if request.results < STEER_STEPS {
            return Self::Read(request.results + 1);
        }
        let steered = request.steer_texts.iter().any(|m| {
            m["text"]
                .as_str()
                .is_some_and(|t| t.contains(STEER_SECOND_MARK))
        });
        Self::Say(if steered {
            "SUMMARY: the three notes are read; STEER-TWO seen."
        } else {
            "SUMMARY: the three notes are read."
        })
    }

    fn text(&self) -> &'static str {
        match self {
            Self::Read(_) => "",
            Self::Say(text) => text,
        }
    }

    fn describe(&self) -> String {
        match self {
            Self::Read(n) => format!("tool call: read note {n}"),
            Self::Say(text) => format!("text: {text}"),
        }
    }
}

/// Milliseconds since the Unix epoch: when a steer run's model request came or was answered,
/// made relative to the run's first request when the fixture is written.
fn now_ms() -> u64 {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
}

/// Log one request of a steer run to `model`, take [`STEER_THINKS`] over it when it is the turn's
/// conversation's (an aside is answered at once), and mark it answered. A request the adapter
/// abandons while the model thinks (one a steer pre-empts: the connection closes and the handler is
/// dropped) stays unanswered in the log.
async fn steer_think(model: &ModelLog, request: SteerRequest, answer: &SteerAnswer) {
    let conversation = conversation(&request.tools, false);
    let index = model.asked(json!({
        "conversation": conversation,
        "tools_offered": request.tools.len(),
        "tool_results": request.results,
        "steer_texts": request.steer_texts,
        "layout": request.layout,
        "answer": answer.describe(),
        "asked_ms": now_ms(),
    }));
    if conversation == "root" {
        tokio::time::sleep(STEER_THINKS).await;
    }
    model.requests.lock().unwrap()[index].request["answered_ms"] = json!(now_ms());
    model.answered(index);
}

/// The first words of `text`, on one line and quoted, for a request's layout.
fn excerpt(text: &str) -> String {
    let words: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = words.chars().take(48).collect();
    if cut.len() < words.len() {
        format!("{cut:?}…")
    } else {
        format!("{cut:?}")
    }
}

/// A Messages request as a steer run reads it. A user text that holds [`STEER_MARK`] is kept with
/// where it is: its message, the kinds of that message's blocks, and how many tool results the
/// conversation holds before it.
fn anthropic_steer_request(body: &Value) -> SteerRequest {
    let mut request = SteerRequest {
        tools: offered_tools(body),
        results: 0,
        steer_texts: Vec::new(),
        layout: Vec::new(),
    };
    for (index, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let blocks = match &message["content"] {
            Value::String(text) => vec![json!({ "type": "text", "text": text })],
            Value::Array(blocks) => blocks.clone(),
            _ => Vec::new(),
        };
        let kinds: Vec<&str> = blocks.iter().filter_map(|b| b["type"].as_str()).collect();
        let role = message["role"].as_str().unwrap_or_default();
        let parts: Vec<String> = blocks
            .iter()
            .map(|block| match block["text"].as_str() {
                Some(text) => format!("text {}", excerpt(text)),
                None => block["type"].as_str().unwrap_or_default().to_owned(),
            })
            .collect();
        request.layout.push(format!("{role}: {}", parts.join(", ")));
        for block in &blocks {
            if block["type"] == "tool_result" {
                request.results += 1;
                continue;
            }
            let Some(text) = block["text"].as_str().filter(|t| t.contains(STEER_MARK)) else {
                continue;
            };
            if role == "user" {
                request.steer_texts.push(json!({
                    "message_index": index, "message_blocks": kinds,
                    "tool_results_before": request.results, "text": text,
                }));
            }
        }
    }
    request
}

/// A scripted Anthropic Messages server for Claude Code's steer runs (see [`SteerAnswer`]).
async fn steer_messages(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let request = anthropic_steer_request(&body);
    let answer = SteerAnswer::for_request(&request);
    let call = match answer {
        SteerAnswer::Read(n) => find_tool(&request.tools, &["Read"]).map(|name| ToolUse {
            id: format!("toolu_note_{n}"),
            name,
            input: json!({ "file_path": note_path(n) }),
        }),
        SteerAnswer::Say(_) => None,
    };
    steer_think(&model, request, &answer).await;
    anthropic_stream(call.as_ref(), answer.text())
}

/// A Responses request as a steer run reads it. A user text that holds [`STEER_MARK`] is kept with
/// its place in the input and how many tool results the input holds before it.
fn responses_steer_request(body: &Value) -> SteerRequest {
    let mut request = SteerRequest {
        tools: responses_tools(body),
        results: 0,
        steer_texts: Vec::new(),
        layout: Vec::new(),
    };
    for (index, item) in body["input"].as_array().into_iter().flatten().enumerate() {
        let kind = item["type"].as_str().unwrap_or_default();
        let texts = match &item["content"] {
            Value::String(text) => vec![text.as_str()],
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
            _ => Vec::new(),
        };
        let excerpts: Vec<String> = texts.iter().map(|text| excerpt(text)).collect();
        request.layout.push(match item["role"].as_str() {
            Some(role) => format!("{kind} {role}: {}", excerpts.join(", ")),
            None => kind.to_owned(),
        });
        if kind == "function_call_output" {
            request.results += 1;
            continue;
        }
        if kind != "message" || item["role"] != "user" {
            continue;
        }
        for text in texts.into_iter().filter(|t| t.contains(STEER_MARK)) {
            request.steer_texts.push(json!({
                "input_index": index, "tool_results_before": request.results, "text": text,
            }));
        }
    }
    request
}

/// A scripted Responses server for Codex's steer runs (see [`SteerAnswer`]): a note is read with
/// `cat`, which the image's rules allow without asking.
async fn steer_responses(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    let request = responses_steer_request(&body);
    let answer = SteerAnswer::for_request(&request);
    let item = match answer {
        SteerAnswer::Read(n) => {
            let names: Vec<&str> = request.tools.iter().map(String::as_str).collect();
            let read = Call {
                id: format!("call_note_{n}"),
                tool: "bash",
                args: json!({ "command": format!("cat {}", note_path(n)) }),
            };
            codex_function_call(&read, &names)
        }
        SteerAnswer::Say(text) => json!({ "type": "message", "role": "assistant", "id": "msg_1",
                                          "content": [{ "type": "output_text", "text": text }] }),
    };
    steer_think(&model, request, &answer).await;
    responses_stream(item)
}

/// A Chat Completions request as a steer run reads it. A user text that holds [`STEER_MARK`] is
/// kept with its message and how many tool results the conversation holds before it.
fn completions_steer_request(body: &Value) -> SteerRequest {
    let mut request = SteerRequest {
        tools: body["tools"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
            .collect(),
        results: 0,
        steer_texts: Vec::new(),
        layout: Vec::new(),
    };
    for (index, message) in body["messages"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
    {
        let role = message["role"].as_str().unwrap_or_default();
        let texts = match &message["content"] {
            Value::String(text) => vec![text.as_str()],
            Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
            _ => Vec::new(),
        };
        let mut parts: Vec<String> = texts.iter().map(|text| excerpt(text)).collect();
        if message["tool_calls"].is_array() {
            parts.push("tool_calls".to_owned());
        }
        request.layout.push(format!("{role}: {}", parts.join(", ")));
        if role == "tool" {
            request.results += 1;
            continue;
        }
        if role != "user" {
            continue;
        }
        for text in texts.into_iter().filter(|t| t.contains(STEER_MARK)) {
            request.steer_texts.push(json!({
                "message_index": index, "tool_results_before": request.results, "text": text,
            }));
        }
    }
    request
}

/// A scripted Chat Completions server for OpenCode's steer runs (see [`SteerAnswer`]): a note is
/// read with OpenCode's `read` tool, which its default permissions allow.
async fn steer_completions(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    let request = completions_steer_request(&body);
    let answer = SteerAnswer::for_request(&request);
    let (delta, finish) = match answer {
        SteerAnswer::Read(n) => (
            json!({ "role": "assistant", "tool_calls": [{
                "index": 0, "id": format!("call_note_{n}"), "type": "function",
                "function": { "name": "read",
                              "arguments": json!({ "filePath": note_path(n) }).to_string() }
            }]}),
            "tool_calls",
        ),
        SteerAnswer::Say(text) => (json!({ "role": "assistant", "content": text }), "stop"),
    };
    steer_think(&model, request, &answer).await;
    let chunk = |choice: Value| {
        format!(
            "data: {}\n\n",
            json!({ "id": "c1", "object": "chat.completion.chunk", "created": 0,
                    "model": "m", "choices": [choice] })
        )
    };
    let sse = chunk(json!({ "index": 0, "delta": delta, "finish_reason": null }))
        + &chunk(json!({ "index": 0, "delta": {}, "finish_reason": finish }))
        + "data: [DONE]\n\n";
    ([("content-type", "text/event-stream")], sse).into_response()
}

impl ModelLog {
    /// Whether a request of the turn's conversation holding `results` tool results has come and
    /// is not answered yet.
    fn waiting_at(&self, results: usize) -> bool {
        self.requests.lock().unwrap().iter().any(|r| {
            r.request["conversation"] == "root"
                && r.request["tool_results"] == results
                && !r.answered
        })
    }
}

impl Wire {
    /// What the adapter's `initialize` answer says it can do (`agentCapabilities`), and its
    /// top-level `_meta`, where extensions such as `steering` are advertised.
    fn initialize_capabilities(&self) -> Value {
        self.0
            .iter()
            .find_map(|m| {
                let caps = m["result"].get("agentCapabilities")?;
                Some(json!({ "agentCapabilities": caps, "_meta": m["result"]["_meta"] }))
            })
            .unwrap_or(Value::Null)
    }

    /// Whether the adapter has answered the request `id`, with a result or an error.
    fn answered(&self, id: &str) -> bool {
        self.0.iter().any(|m| {
            m.get("method").is_none()
                && m["id"] == id
                && (m.get("result").is_some() || m.get("error").is_some())
        })
    }

    /// The frames [`Wire::frames_by_line`] keeps, each answer the adapter wrote kept whole
    /// (`response`) in place of `turn_end`: a prompt's answer, an answer to the request sent beside
    /// the client's ([`STEER_REQUEST_ID`]), and any error.
    fn steer_frames(&self) -> Vec<(usize, Value)> {
        let mut frames: Vec<(usize, Value)> = self
            .frames_by_line()
            .into_iter()
            .filter(|(_, frame)| frame.get("turn_end").is_none())
            .collect();
        frames.extend(
            self.0
                .iter()
                .enumerate()
                .filter(|(_, m)| {
                    m.get("method").is_none()
                        && (m["result"]["stopReason"].is_string()
                            || m["id"] == STEER_REQUEST_ID
                            || m.get("error").is_some())
                })
                .map(|(line, m)| (line, json!({ "response": m }))),
        );
        frames.sort_by_key(|(line, _)| *line);
        frames
    }
}

/// Open a session on the adapter `launch` names, through `tee`, and prompt it with
/// [`STEER_FIRST`]; once the turn's second model request (one tool result in its conversation) is
/// in flight, write what `steer` says to the adapter's stdin; read on until the first prompt and
/// the request sent beside it are answered and the wire has been quiet for [`STEER_QUIET`], at
/// most [`STEER_LIMIT`]. Returns the turn's session and what the client sent beside its own
/// messages, each with how many lines the adapter had written by then.
async fn run_steer(
    tee: &Tee,
    launch: Launch,
    steer: Steer,
    model: &ModelLog,
) -> (String, Vec<(usize, Value)>) {
    let (conn, session) = open_session(tee, &launch.command, launch.cwd, launch.config).await;
    let root = session.0.to_string();
    let mut turn = conn.prompt(session, STEER_FIRST).expect("prompt");
    let start = tokio::time::Instant::now();
    let (mut lines, mut changed) = (0, start);
    let (mut sent, mut turn_over) = (Vec::new(), false);
    while start.elapsed() < STEER_LIMIT {
        if turn_over {
            tokio::time::sleep(Duration::from_millis(250)).await;
        } else if let Ok(event) =
            tokio::time::timeout(Duration::from_millis(250), turn.recv()).await
        {
            turn_over = matches!(
                event,
                None | Some(TurnEvent::Finished(_) | TurnEvent::Failed(_))
            );
        }
        let wire = tee.wire();
        if wire.0.len() != lines {
            lines = wire.0.len();
            changed = tokio::time::Instant::now();
        }
        if sent.is_empty() && model.waiting_at(1) {
            let messages = steer.messages(&root);
            let text: Vec<String> = messages.iter().map(Value::to_string).collect();
            // One write, so the adapter reads them in this order.
            tee.send(&text.join("\n")).await;
            sent.extend(messages.into_iter().map(|message| (lines, message)));
        }
        if turn_over && wire.answered(STEER_REQUEST_ID) && changed.elapsed() >= STEER_QUIET {
            break;
        }
    }
    drop(turn);
    stop_adapter(conn, launch.stop).await;
    (root, sent)
}

/// One line per frame: its place, the session it names, and the frame, cut short.
fn print_steer_frames(frames: &[(usize, Value)], root: &str) {
    for (index, (_, frame)) in frames.iter().enumerate() {
        let on = if frame["session_id"] == root {
            "root"
        } else if frame["session_id"].is_string() {
            "child"
        } else {
            "-"
        };
        let text: String = frame.to_string().chars().take(400).collect();
        eprintln!("frame {index:>3} {on:<5} {text}");
    }
}

/// What a steer run recorded.
struct SteerRecord<'a> {
    provenance: Provenance,
    steer: Steer,
    /// How the run was set up, as the fixture says it.
    setup: Value,
    root: String,
    wire: Wire,
    model: &'a ModelLog,
    sent: Vec<(usize, Value)>,
}

/// Print what a steer run recorded, check that the client sent its message mid-turn and that a
/// prompt was answered, and with `NASIKO_RECORD_FIXTURES` set write its fixture: what the adapter
/// said it can do at `initialize`, every frame in order with every answer whole, each model request
/// (with whether it was answered) and what the client sent beside its own messages, placed among
/// the frames (`frames_before`).
fn record_steer(record: SteerRecord<'_>) {
    let frames = record.wire.steer_frames();
    print_steer_frames(&frames, &record.root);
    let logged = record.model.requests.lock().unwrap();
    // Times are kept relative to the run's first model request.
    let first = logged
        .iter()
        .filter_map(|r| r.request["asked_ms"].as_u64())
        .min()
        .unwrap_or_default();
    let requests: Vec<Value> = logged
        .iter()
        .map(|r| {
            let mut request = r.request.clone();
            request["answered"] = json!(r.answered);
            for key in ["asked_ms", "answered_ms"] {
                if let Some(at) = request[key].as_u64() {
                    request[key] = json!(at - first);
                }
            }
            placed(&frames, r.wire_lines_before, request)
        })
        .collect();
    drop(logged);
    for request in &requests {
        eprintln!("model request {request}");
    }
    let initialize = record.wire.initialize_capabilities();
    eprintln!("initialize {initialize}");
    assert!(
        !record.sent.is_empty(),
        "the turn's second model request never came, so nothing was sent mid-turn"
    );
    assert!(
        frames
            .iter()
            .any(|(_, f)| f["response"]["result"]["stopReason"].is_string()),
        "no prompt was answered"
    );
    let mut provenance = provenance_json(&record.provenance, &record.wire);
    provenance["recorded"] = json!(STEER_RECORDED_ON);
    let fixture = json!({
        "provenance": provenance,
        "scenario": format!("steer/{}", record.steer.fixture()),
        "setup": record.setup,
        "initialize": initialize,
        "root_session_id": record.root,
        "frames": frames.iter().map(|(_, frame)| frame.clone()).collect::<Vec<_>>(),
        "model_requests": requests,
        "client_sent": record.sent
            .into_iter()
            .map(|(lines, message)| placed(&frames, lines, json!({ "message": message })))
            .collect::<Vec<_>>(),
    });
    let Some(out) = std::env::var(RECORD_ENV).ok().map(PathBuf::from) else {
        return;
    };
    let text = scrubbed(&serde_json::to_string_pretty(&fixture).unwrap());
    assert_clean(&text, record.steer.fixture());
    let dir = format!("{}/steer", record.provenance.adapter);
    write_fixture(&out, &dir, record.steer.fixture(), &text);
}

/// A steer fixture's `setup`; `read` is how the turn's conversation reads a note.
fn steer_setup(steer: Steer, read: &str) -> Value {
    json!({
        "subagents_offered": true,
        "first_prompt": STEER_FIRST,
        "first_prompt_sent": "by the client as a turn (AcpConnection::prompt)",
        "model": format!(
            "the turn's conversation reads {STEER_STEPS} notes in {STEER_NOTES} ({read}), one tool \
             call per request, then answers a summary that says whether the request carried \
             {STEER_SECOND_MARK}; the scripted model answers each request of the turn's \
             conversation after {} s",
            STEER_THINKS.as_secs()
        ),
        "sent_mid_turn": steer.describe(),
        "second_text": STEER_SECOND,
        "sent_when": "once the turn's second model request (one tool result in its conversation) \
                      had come and was not answered, written to the adapter's stdin beside the \
                      client's own messages",
        "permissions": "every request approved once through Nasiko's ask gate",
        "read_until": format!(
            "the first prompt and the request sent beside it were answered and the wire was quiet \
             for {} s, at most {} s",
            STEER_QUIET.as_secs(),
            STEER_LIMIT.as_secs()
        ),
    })
}

fn steer_rerecord(env: &str, image: &str, test: &str) -> String {
    format!(
        "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures {env}={image} cargo test -p \
         nasiko-server --test real_adapter_captures -- --ignored --test-threads=1 --exact {test}"
    )
}

/// Record one steer run from the Claude Code harness image, `subagents` offered as Nasiko offers
/// it.
async fn record_claude_steer(steer: Steer, test: &str) {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/messages", post(steer_messages))
            .fallback(|| async { Json(json!({})) })
            .with_state(model.clone()),
    )
    .await;
    let notes = steer_notes();
    let launch = with_notes(claude_background_launch(port, ""), &notes);
    let (root, sent) = run_steer(&tee, launch, steer, &model).await;
    let _ = std::fs::remove_dir_all(&notes);
    record_steer(SteerRecord {
        provenance: Provenance {
            adapter: "claude-code",
            adapter_package: CLAUDE_PACKAGE,
            image: Some(claude_image()),
            host_install: None,
            rerecord: steer_rerecord("NASIKO_CLAUDE_IMAGE", &claude_image(), test),
        },
        steer,
        setup: steer_setup(steer, "the Read tool"),
        root,
        wire: tee.wire(),
        model: &model,
        sent,
    });
}

/// Record one steer run from the Codex harness image, in the mode a session starts in, `subagents`
/// offered as Nasiko offers it.
async fn record_codex_steer(steer: Steer, test: &str) {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(steer_responses))
            .with_state(model.clone()),
    )
    .await;
    let notes = steer_notes();
    let (mut launch, home) = codex_launch(port);
    launch.config.subagents = true;
    let launch = with_notes(launch, &notes);
    let (root, sent) = run_steer(&tee, launch, steer, &model).await;
    let _ = std::fs::remove_dir_all(&notes);
    let _ = std::fs::remove_dir_all(home);
    record_steer(SteerRecord {
        provenance: Provenance {
            adapter: "codex",
            adapter_package: CODEX_PACKAGE,
            image: Some(codex_image()),
            host_install: None,
            rerecord: steer_rerecord("NASIKO_CODEX_IMAGE", &codex_image(), test),
        },
        steer,
        setup: steer_setup(
            steer,
            "`cat` through its shell tool, which the image's rules allow",
        ),
        root,
        wire: tee.wire(),
        model: &model,
        sent,
    });
}

/// Record one steer run from the OpenCode harness image, in the posture Nasiko gives a session it
/// holds to a mode.
async fn record_opencode_steer(steer: Steer, test: &str) {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/chat/completions", post(steer_completions))
            .with_state(model.clone()),
    )
    .await;
    let notes = steer_notes();
    let (mut launch, env_file) = opencode_launch("m", port);
    launch.config.subagents = true;
    let launch = with_notes(launch, &notes);
    let (root, sent) = run_steer(&tee, launch, steer, &model).await;
    let _ = std::fs::remove_dir_all(&notes);
    let _ = std::fs::remove_file(env_file);
    record_steer(SteerRecord {
        provenance: Provenance {
            adapter: "opencode",
            adapter_package: OPENCODE_PACKAGE,
            image: Some(opencode_image()),
            host_install: None,
            rerecord: steer_rerecord("NASIKO_OPENCODE_IMAGE", &opencode_image(), test),
        },
        steer,
        setup: steer_setup(steer, "its read tool, which its default permissions allow"),
        root,
        wire: tee.wire(),
        model: &model,
        sent,
    });
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_steer_second_prompt() {
    record_claude_steer(Steer::SecondPrompt, "claude_image_steer_second_prompt").await;
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_steer_steering_request() {
    record_claude_steer(
        Steer::SteeringRequest,
        "claude_image_steer_steering_request",
    )
    .await;
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_steer_cancel_then_prompt() {
    record_claude_steer(
        Steer::CancelThenPrompt,
        "claude_image_steer_cancel_then_prompt",
    )
    .await;
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_steer_second_prompt() {
    record_codex_steer(Steer::SecondPrompt, "codex_steer_second_prompt").await;
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_steer_steering_request() {
    record_codex_steer(Steer::SteeringRequest, "codex_steer_steering_request").await;
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_steer_cancel_then_prompt() {
    record_codex_steer(Steer::CancelThenPrompt, "codex_steer_cancel_then_prompt").await;
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_steer_second_prompt() {
    record_opencode_steer(Steer::SecondPrompt, "opencode_steer_second_prompt").await;
}

// -------------------------------------------------------------------------------------------
// Background tasks (`asyncTasks` declared): the shells, monitors and terminals an agent leaves
// running past its reply, as Claude Code's and Codex's adapters report them.
// -------------------------------------------------------------------------------------------

/// The id of the `_session/async_task/stop` request the recorder sends through the `tee`'s inbox.
const ASYNC_STOP_ID: &str = "async-stop-1";
/// The command Claude Code leaves running that ends on its own.
const ASYNC_BUILD: &str = "sleep 8; echo BUILD-OK";
/// Codex's: long enough to outlive the short yield its call asks for.
const CODEX_ASYNC_BUILD: &str = "sleep 10; echo BUILD-OK";
/// The quiet command left running, which the recorder stops.
const ASYNC_QUIET: &str = "sleep 600";
/// The command of Claude Code's Monitor: one line, then it exits.
const ASYNC_MONITOR: &str = "sleep 2; echo MONITOR-READY";
/// What the turn's conversation answers when Claude Code tells its model that a task ended.
const ASYNC_FOLLOWUP: &str = "FOLLOWUP: the build finished.";

/// What the recorder watches for once the prompt is answered: the tool calls whose tasks it
/// follows (each with the order the adapter announced it in, should its `toolCallId` differ), and
/// when it stops the quiet one.
struct AsyncWatch {
    build: (&'static str, usize),
    quiet: (&'static str, usize),
    /// Stop the quiet task this long after the prompt was answered at the latest.
    stop_after: Duration,
    /// Stop it as soon as the build's task has ended and the wire has been quiet for 5 s.
    early: bool,
    /// Whether to stop it at all; without, the recorder reads on for `stop_after` and then until
    /// the wire is quiet.
    stop: bool,
}

impl Wire {
    /// The `async_task_*` updates, in order.
    fn async_updates(&self) -> impl Iterator<Item = &Value> {
        self.0
            .iter()
            .filter(|m| m["method"] == "session/update")
            .map(|m| &m["params"]["update"])
            .filter(|u| {
                u["sessionUpdate"]
                    .as_str()
                    .is_some_and(|kind| kind.starts_with("async_task_"))
            })
    }

    /// The task the adapter announced for tool call `call`, else the `nth` it announced.
    fn async_task_of(&self, (call, nth): (&str, usize)) -> Option<String> {
        let spawned: Vec<&Value> = self
            .async_updates()
            .filter(|u| u["sessionUpdate"] == "async_task_spawned" && u["taskType"] != "turn")
            .collect();
        spawned
            .iter()
            .find(|u| u["toolCallId"] == call)
            .or_else(|| spawned.get(nth))
            .and_then(|u| u["asyncTaskId"].as_str().map(str::to_owned))
    }

    /// Whether the task of `call` has a state that is an end.
    fn async_task_ended(&self, call: (&str, usize)) -> bool {
        let Some(task) = self.async_task_of(call) else {
            return false;
        };
        self.async_updates().any(|u| {
            u["sessionUpdate"] == "async_task_state_update"
                && u["asyncTaskId"] == task.as_str()
                && !matches!(u["state"].as_str(), Some("running" | "paused"))
        })
    }
}

/// Read the wire once the prompt is answered; when `watch` says it is due, send
/// `_session/async_task/stop` for the quiet task, then read on until its answer has come and the
/// wire has been quiet for [`QUIET`], or for at most [`AFTER_TURN_LIMIT`]. Returns what it sent,
/// and when it first saw each line of the wire (see [`PastTurnRecord::seen_ms`]; to the 250 ms it
/// reads at).
async fn read_async_tasks(
    tee: &Tee,
    root: &str,
    watch: &AsyncWatch,
) -> (Vec<(usize, Value)>, Vec<Option<u64>>) {
    let start = tokio::time::Instant::now();
    let mut seen: Vec<Option<u64>> = vec![None; tee.wire().0.len()];
    let (mut lines, mut changed) = (0, start);
    let mut sent = Vec::new();
    while start.elapsed() < AFTER_TURN_LIMIT {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let wire = tee.wire();
        if wire.0.len() != lines {
            lines = wire.0.len();
            changed = tokio::time::Instant::now();
        }
        let now_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        seen.resize(seen.len().max(lines), Some(now_ms));
        let due = start.elapsed() >= watch.stop_after
            || (watch.early
                && wire.async_task_ended(watch.build)
                && changed.elapsed() >= Duration::from_secs(5));
        if watch.stop
            && sent.is_empty()
            && due
            && let Some(task) = wire.async_task_of(watch.quiet)
        {
            let stop = json!({ "jsonrpc": "2.0", "id": ASYNC_STOP_ID,
                "method": "_session/async_task/stop",
                "params": { "sessionId": root, "asyncTaskId": task } });
            tee.send(&stop.to_string()).await;
            sent.push((lines, stop));
        }
        let answered = wire
            .0
            .iter()
            .any(|m| m["id"] == ASYNC_STOP_ID && m.get("method").is_none());
        let nothing_to_stop = start.elapsed() >= watch.stop_after && sent.is_empty();
        if (answered || nothing_to_stop) && changed.elapsed() >= QUIET {
            break;
        }
    }
    (sent, seen)
}

/// Open a session on `launch`, run the prompt to its end, follow the tasks it leaves as `watch`
/// says, and write the fixture `async_tasks/<name>`.
async fn record_async_tasks(
    tee: Tee,
    model: ModelLog,
    launch: Launch,
    watch: AsyncWatch,
    provenance: Provenance,
    name: &str,
    setup: Value,
) {
    let (conn, root) = open_session(&tee, &launch.command, launch.cwd, launch.config).await;
    prompt_to_end(&conn, root.clone()).await;
    let root = root.0.to_string();
    let (sent, seen_ms) = read_async_tasks(&tee, &root, &watch).await;
    stop_adapter(conn, launch.stop).await;
    record_past_turn(PastTurnRecord {
        provenance,
        folder: "async_tasks",
        name,
        setup,
        root,
        wire: tee.wire(),
        model: &model,
        sent,
        seen_ms,
    });
}

/// The input of a Monitor call, built from the schema the CLI offers: [`ASYNC_MONITOR`] and a
/// description, and a plain value for any other field it requires.
fn monitor_input(body: &Value) -> Option<Value> {
    let tool = body["tools"]
        .as_array()?
        .iter()
        .find(|tool| tool["name"] == "Monitor")?;
    let schema = &tool["input_schema"];
    let required = |name: &str| {
        schema["required"]
            .as_array()
            .is_some_and(|names| names.iter().any(|n| n == name))
    };
    let mut input = serde_json::Map::new();
    for (name, property) in schema["properties"].as_object()? {
        let value = match (name.as_str(), property["type"].as_str()) {
            ("command", _) => json!(ASYNC_MONITOR),
            ("description", _) => json!("Wait for the ready line"),
            (other, _) if !required(other) => continue,
            (_, Some("number" | "integer")) => json!(30000),
            (_, Some("boolean")) => json!(false),
            _ => json!("x"),
        };
        input.insert(name.clone(), value);
    }
    Some(Value::Object(input))
}

/// The turn's call once its conversation holds `results` tool results: [`ASYNC_BUILD`], then
/// [`ASYNC_QUIET`], each with Bash in the background, then a Monitor when the CLI offers one.
fn async_task_call(body: &Value, tools: &[String], results: usize) -> Option<ToolUse> {
    let bash = |id: &str, command: &str, description: &str| {
        find_tool(tools, &["Bash"]).map(|name| ToolUse {
            id: id.into(),
            name,
            input: json!({ "command": command, "description": description,
                           "run_in_background": true }),
        })
    };
    match results {
        0 => bash("toolu_build", ASYNC_BUILD, "Build"),
        1 => bash("toolu_quiet", ASYNC_QUIET, "Quiet wait"),
        2 => Some(ToolUse {
            id: "toolu_monitor".into(),
            name: find_tool(tools, &["Monitor"])?,
            input: monitor_input(body)?,
        }),
        _ => None,
    }
}

/// A scripted Anthropic Messages server for the async-task scenario: the turn makes the calls of
/// [`async_task_call`] and ends its reply `done`; a later request of the turn's conversation that
/// holds a `<task-notification>` is answered [`ASYNC_FOLLOWUP`].
async fn async_task_messages(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let tools = offered_tools(&body);
    let results = tool_results(&body);
    let notification = task_notification(&body);
    model.offered(&body, &["Bash", "Monitor"]);
    let next = (!tools.is_empty())
        .then(|| async_task_call(&body, &tools, results))
        .flatten();
    let text = match (tools.is_empty(), notification.is_some()) {
        (true, _) => "ok",
        (false, true) => ASYNC_FOLLOWUP,
        (false, false) => "done",
    };
    let index = model.asked(json!({
        "conversation": conversation(&tools, false),
        "tool_results": results,
        "last_tool_result": last_tool_result(&body),
        "task_notification": notification,
        "answer": next.as_ref().map_or_else(
            || json!(format!("text: {text}")),
            |call| json!({ "tool_use": call.name, "input": call.input })),
    }));
    model.answered(index);
    anthropic_stream(next.as_ref(), text)
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_async_tasks() {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/messages", post(async_task_messages))
            .fallback(|| async { Json(json!({})) })
            .with_state(model.clone()),
    )
    .await;
    let mut launch = claude_background_launch(port, "");
    launch.config.async_tasks = true;
    let provenance = Provenance {
        adapter: "claude-code",
        adapter_package: CLAUDE_PACKAGE,
        image: Some(claude_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CLAUDE_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 --exact claude_image_async_tasks",
            claude_image()
        ),
    };
    let watch = AsyncWatch {
        build: ("toolu_build", 0),
        quiet: ("toolu_quiet", 1),
        stop_after: Duration::from_secs(45),
        early: true,
        stop: true,
    };
    let setup = json!({
        "subagents_offered": true,
        "async_tasks_declared": { "jetbrains": { "air": {
            "version": 1, "capabilities": ["asyncTasks"] } } },
        "turn": format!(
            "Bash `{ASYNC_BUILD}` and Bash `{ASYNC_QUIET}`, both run_in_background: true, then a \
             Monitor of `{ASYNC_MONITOR}` when the CLI offers one, then the reply `done`; a \
             request holding a <task-notification> is answered `{ASYNC_FOLLOWUP}`"
        ),
        "permissions": "every request approved once through Nasiko's ask gate",
        "after_turn": format!(
            "read on; once the build's task ended and the wire was quiet for 5 s (or after {} s), \
             sent _session/async_task/stop (id {ASYNC_STOP_ID}) for the quiet task; then read on \
             until the wire was quiet for {} s, at most {} s",
            watch.stop_after.as_secs(),
            QUIET.as_secs(),
            AFTER_TURN_LIMIT.as_secs()
        ),
    });
    record_async_tasks(
        tee,
        model,
        launch,
        watch,
        provenance,
        "background_shells",
        setup,
    )
    .await;
}

/// A scripted Responses server for Codex's async-task scenario: the turn runs
/// [`CODEX_ASYNC_BUILD`], then [`ASYNC_QUIET`], each with `exec_command` and a short yield so it is
/// left running, and ends its reply `done`.
async fn codex_async_responses(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    let tools = responses_tools(&body);
    let outputs = body["input"].as_array().map_or(0, |items| {
        items
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .count()
    });
    let exec = |id: &str, cmd: &str| {
        json!({ "type": "function_call", "id": format!("fc_{id}"), "call_id": id,
                "name": "exec_command",
                "arguments": json!({ "cmd": cmd, "yield_time_ms": 1000 }).to_string() })
    };
    let item = if tools.iter().any(|t| t == "exec_command") {
        match outputs {
            0 => Some(exec("call_build", CODEX_ASYNC_BUILD)),
            1 => Some(exec("call_quiet", ASYNC_QUIET)),
            _ => None,
        }
    } else {
        None
    };
    let text = if tools.is_empty() { "ok" } else { "done" };
    let exec_parameters = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|tool| tool["name"] == "exec_command")
        .and_then(|tool| tool["parameters"]["properties"].as_object())
        .map(|p| p.keys().cloned().collect::<Vec<_>>());
    let index = model.asked(json!({
        "conversation": conversation(&tools, false),
        "function_call_outputs": outputs,
        "last_input": body["input"].as_array().and_then(|items| items.last()).cloned(),
        "exec_command_parameters": exec_parameters,
        "answer": item.as_ref().map_or_else(
            || json!(format!("text: {text}")),
            |call| json!({ "function_call": call["name"], "arguments": call["arguments"] })),
    }));
    model.answered(index);
    responses_stream(item.unwrap_or_else(|| {
        json!({ "type": "message", "role": "assistant", "id": "msg_1",
                "content": [{ "type": "output_text", "text": text }] })
    }))
}

/// Record Codex's async-task scenario into `codex/async_tasks/<name>`: with `asyncTasks` declared,
/// the quiet command stopped through `_session/async_task/stop` after 60 s; without, nothing to
/// stop it with, so the recorder only reads on.
async fn record_codex_async_tasks(declared: bool, name: &str, test: &str) {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(codex_async_responses))
            .with_state(model.clone()),
    )
    .await;
    let (mut launch, home) = codex_launch(port);
    // As Nasiko's turn driver offers them to Codex, and the capability under test.
    launch.config.subagents = true;
    launch.config.client_offer.terminal_output_meta = true;
    launch.config.async_tasks = declared;
    let provenance = Provenance {
        adapter: "codex",
        adapter_package: CODEX_PACKAGE,
        image: Some(codex_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CODEX_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 --exact {test}",
            codex_image()
        ),
    };
    let watch = AsyncWatch {
        build: ("call_build", 0),
        quiet: ("call_quiet", 1),
        stop_after: Duration::from_secs(60),
        early: false,
        stop: declared,
    };
    let after_turn = if declared {
        format!(
            "read on for {} s with no turn running, then sent _session/async_task/stop (id \
             {ASYNC_STOP_ID}) for the quiet task; then read on until the wire was quiet for {} s, \
             at most {} s",
            watch.stop_after.as_secs(),
            QUIET.as_secs(),
            AFTER_TURN_LIMIT.as_secs()
        )
    } else {
        format!(
            "read on for {} s with no turn running, then until the wire was quiet for {} s, at \
             most {} s; nothing sent",
            watch.stop_after.as_secs(),
            QUIET.as_secs(),
            AFTER_TURN_LIMIT.as_secs()
        )
    };
    let setup = json!({
        "subagents_offered": true,
        "terminal_output_meta": true,
        "async_tasks_declared": declared.then(|| json!({ "jetbrains": { "air": {
            "version": 1, "capabilities": ["asyncTasks"] } } })),
        "turn": format!(
            "exec_command `{CODEX_ASYNC_BUILD}`, then exec_command `{ASYNC_QUIET}`, each with \
             yield_time_ms 1000, then the reply `done`"
        ),
        "permissions": "every request approved once through Nasiko's ask gate",
        "after_turn": after_turn,
    });
    record_async_tasks(tee, model, launch, watch, provenance, name, setup).await;
    let _ = std::fs::remove_dir_all(home);
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_async_tasks() {
    record_codex_async_tasks(true, "background_terminals", "codex_async_tasks").await;
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image (NASIKO_CODEX_IMAGE)"]
async fn codex_async_tasks_undeclared() {
    record_codex_async_tasks(
        false,
        "background_terminals_undeclared",
        "codex_async_tasks_undeclared",
    )
    .await;
}

// Claude Code loading one of its bundled skills, with an AIR capability declared (`asyncTasks`, as
// the server declares it), so the Skill call's `_meta` names the skill.

/// The bundled skills the scripted model may load: the first the CLI lists to its model.
const SKILL_CANDIDATES: &[&str] = &["simplify", "verify", "debug", "dataviz", "code-review"];

/// The first of [`SKILL_CANDIDATES`] the request lists (`- <name>:` or `- <name> (`), as Claude
/// Code tells its model which skills the Skill tool can load.
fn listed_skill(body: &Value) -> Option<&'static str> {
    let text = body.to_string();
    SKILL_CANDIDATES.iter().copied().find(|skill| {
        text.contains(&format!("- {skill}:")) || text.contains(&format!("- {skill} ("))
    })
}

/// A scripted Anthropic Messages server for the skill scenario: the turn's first request with
/// tools loads [`listed_skill`] with the Skill tool, once; every other request answers `done`.
async fn skill_messages(State(model): State<ModelLog>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return anthropic_message();
    }
    let tools = offered_tools(&body);
    model.offered(&body, &["Skill"]);
    let loaded = model
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.request["answer"]["tool_use"].is_string());
    let skill = listed_skill(&body);
    let next = match (find_tool(&tools, &["Skill"]), skill, loaded) {
        (Some(name), Some(skill), false) => Some(ToolUse {
            id: "toolu_skill".into(),
            name,
            input: json!({ "skill": skill }),
        }),
        _ => None,
    };
    let text = if tools.is_empty() { "ok" } else { "done" };
    let index = model.asked(json!({
        "conversation": conversation(&tools, false),
        "tool_results": tool_results(&body),
        "skill_listed": skill,
        "answer": next.as_ref().map_or_else(
            || json!(format!("text: {text}")),
            |call| json!({ "tool_use": call.name, "input": call.input })),
    }));
    model.answered(index);
    anthropic_stream(next.as_ref(), text)
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_image_skill_call() {
    let tee = Tee::with_inbox();
    let model = ModelLog::new(&tee);
    let port = serve(
        axum::Router::new()
            .route("/v1/messages", post(skill_messages))
            .fallback(|| async { Json(json!({})) })
            .with_state(model.clone()),
    )
    .await;
    let mut launch = claude_background_launch(port, "");
    launch.config.async_tasks = true;
    let provenance = Provenance {
        adapter: "claude-code",
        adapter_package: CLAUDE_PACKAGE,
        image: Some(claude_image()),
        host_install: None,
        rerecord: format!(
            "NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures NASIKO_CLAUDE_IMAGE={} \
             cargo test -p nasiko-server --test real_adapter_captures -- --ignored \
             --test-threads=1 --exact claude_image_skill_call",
            claude_image()
        ),
    };
    let (conn, root) = open_session(&tee, &launch.command, launch.cwd, launch.config).await;
    prompt_to_end(&conn, root.clone()).await;
    // Whatever the adapter sends just after the answer (a title, usage) belongs to the record.
    tokio::time::sleep(Duration::from_secs(5)).await;
    stop_adapter(conn, launch.stop).await;
    let loaded = model
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|r| r.request["answer"]["tool_use"].is_string());
    assert!(
        loaded,
        "the CLI offered no Skill tool or listed none of {SKILL_CANDIDATES:?}"
    );
    record_past_turn(PastTurnRecord {
        provenance,
        folder: "skills",
        name: "skill_call",
        setup: json!({
            "subagents_offered": true,
            "async_tasks_declared": { "jetbrains": { "air": {
                "version": 1, "capabilities": ["asyncTasks"] } } },
            "turn": format!(
                "the first of {SKILL_CANDIDATES:?} the CLI lists, loaded with the Skill tool, \
                 then the reply `done`"
            ),
            "permissions": "every request approved once through Nasiko's ask gate",
        }),
        root: root.0.to_string(),
        wire: tee.wire(),
        model: &model,
        sent: Vec::new(),
        seen_ms: Vec::new(),
    });
}
