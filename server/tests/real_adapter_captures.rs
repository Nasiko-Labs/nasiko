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
use nasiko_acp_client::sdk::schema::v1::SelectedPermissionOutcome;
use nasiko_acp_client::{
    AcpConnectConfig, NewSessionParams, PermissionOptionKind, PermissionPolicy,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, TurnEvent,
    connect_local,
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
const RECORDED_ON: &str = "2026-11-30";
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
}

impl Tee {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("nasiko-capture-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("wire.log");
        let script = dir.join("tee-wire.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\n\"$@\" | tee -a '{}'\n", log.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir, script, log }
    }

    fn wire(&self) -> Wire {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        Wire(
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect(),
        )
    }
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
    let command = format!("{} {}", tee.script.display(), launch.command);
    let conn = connect_local(&command, launch.config)
        .await
        .expect("the real adapter starts");
    let session = conn
        .new_session(NewSessionParams::new(launch.cwd))
        .await
        .expect("session/new")
        .id;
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
    drop(turn);
    drop(conn);
    // Stopping the adapter ends the `tee` with it; give the last lines time to land.
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(launch.stop);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    tee.wire()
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
            !text.contains(forbidden),
            "{what} holds {forbidden:?}; not writing it"
        );
    }
}

/// One scenario's fixture: the adapter's frames for its tool call, none of the others'.
fn fixture(provenance: &Provenance, wire: &Wire, scenario: &Scenario) -> Value {
    let id = scenario.id();
    json!({
        "provenance": {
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
        },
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
// Claude Code (`@zed-industries/claude-code-acp` 0.16.2), run on this machine.
// -------------------------------------------------------------------------------------------

const CLAUDE_PACKAGE: &str = "@zed-industries/claude-code-acp@0.16.2";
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

/// A scripted Anthropic Messages server (what Claude Code talks to). The adapter's own tools
/// arrive qualified (`mcp__acp__Write`), so a call names the tool by its last word.
async fn messages(State(model): State<ScriptedModel>, Json(body): Json<Value>) -> Response {
    if body["stream"] != true {
        return Json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn",
            "stop_sequence": null, "usage": { "input_tokens": 1, "output_tokens": 1 }
        }))
        .into_response();
    }
    let tools: Vec<&str> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let answered = body["messages"].as_array().map_or(0, |messages| {
        messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_result")
            .count()
    });
    if answered == 0 && !tools.is_empty() {
        eprintln!("claude code offers these tools: {tools:?}");
    }
    let next = model.script.get(answered).and_then(|call| {
        let suffix = format!("__{}", call.tool);
        let name = tools
            .iter()
            .find(|name| **name == call.tool || name.ends_with(&suffix))?;
        Some((call, (*name).to_owned()))
    });
    let event = |kind: &str, data: Value| format!("event: {kind}\ndata: {data}\n\n");
    let mut sse = event(
        "message_start",
        json!({ "type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": { "input_tokens": 1, "output_tokens": 1 } } }),
    );
    let stop = match &next {
        Some((call, name)) => {
            sse += &event(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0, "content_block": {
                    "type": "tool_use", "id": call.id, "name": name, "input": {} } }),
            );
            sse += &event(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0, "delta": {
                    "type": "input_json_delta", "partial_json": call.args.to_string() } }),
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
                        "delta": { "type": "text_delta", "text": "done" } }),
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
    } else {
        // Nothing is offered, so the adapter's own file tools run, on the disk.
        for (path, content) in &starting_files {
            std::fs::write(path, content).unwrap();
        }
    }
    // An empty environment but for what the adapter needs, and a home of its own: nothing of the
    // recording user's Claude Code settings or credentials is read, and the CLI does not take
    // the recording session for the one it refuses to run inside.
    let home = std::env::temp_dir().join(format!("nasiko-capture-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let marker = format!("NASIKO_CAPTURE_RUN={}", uuid::Uuid::new_v4().simple());
    let wire = run_adapter(Launch {
        command: format!(
            "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin {marker} \
             HOME={home} ANTHROPIC_BASE_URL=http://127.0.0.1:{port} ANTHROPIC_API_KEY=x \
             CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 DISABLE_AUTOUPDATER=1 \
             {node} {dir}/node_modules/@zed-industries/claude-code-acp/dist/index.js",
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
            "run on the recording machine, not in an image: `npm install --omit=optional {CLAUDE_PACKAGE}` \
             in a clean directory, node {}. The adapter spawns the Claude Code CLI bundled with its \
             dependency @anthropic-ai/claude-agent-sdk (0.2.44, CLI 2.1.44), not the separately \
             installed @anthropic-ai/claude-code of the harness image.",
            node_version()
        )),
        rerecord: format!(
            "(cd <dir> && npm install --omit=optional {CLAUDE_PACKAGE}) && \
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

/// A small notebook: the one cell `c1`.
const NOTEBOOK: &str = r#"{"cells":[{"cell_type":"code","id":"c1","metadata":{},"execution_count":null,"outputs":[],"source":["print(1)"]}],"metadata":{},"nbformat":4,"nbformat_minor":5}"#;

/// What Claude Code sends when the client offers no files: its own `Write`, `Edit` and
/// `NotebookEdit`, run on the disk of the machine it is on.
fn claude_builtin_scenarios() -> Vec<Scenario> {
    let ws = |name: &str| -> &'static str {
        Box::leak(format!("{CLAUDE_WORKSPACE}/{name}").into_boxed_str())
    };
    let (new, edit, all, notebook) = (
        ws("builtin_write_new.txt"),
        ws("builtin_edit.txt"),
        ws("builtin_edit_all.txt"),
        ws("builtin_notebook.ipynb"),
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
        Scenario {
            name: "builtin_notebook_edit",
            setup: Setup::File {
                path: notebook,
                content: NOTEBOOK,
            },
            tool: "NotebookEdit",
            args: json!({
                "notebook_path": notebook, "cell_id": "c1",
                "new_source": "print(2)", "edit_mode": "replace"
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
// Codex (`@zed-industries/codex-acp` 0.16.0), run on this machine.
// -------------------------------------------------------------------------------------------

const CODEX_PACKAGE: &str = "@zed-industries/codex-acp@0.16.0";
const CODEX_DIR_ENV: &str = "NASIKO_CODEX_ACP_DIR";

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

/// The adapter binary `npm install @zed-industries/codex-acp` put in `dir` for this platform.
fn codex_binary(dir: &str) -> PathBuf {
    let scope = Path::new(dir).join("node_modules/@zed-industries");
    std::fs::read_dir(&scope)
        .unwrap_or_else(|e| panic!("{scope:?}: {e}"))
        .filter_map(Result::ok)
        .map(|entry| entry.path().join("bin/codex-acp"))
        .find(|binary| binary.is_file())
        .unwrap_or_else(|| panic!("no codex-acp binary under {scope:?}"))
}

/// Run the real Codex adapter on this machine, installed in `$NASIKO_CODEX_ACP_DIR`, under the
/// ask posture Nasiko gives it (`untrusted` approvals), its model making the scripted calls.
async fn run_codex(scenarios: &[Scenario]) -> Wire {
    let dir = std::env::var(CODEX_DIR_ENV).unwrap_or_else(|_| {
        panic!("{CODEX_DIR_ENV}: a directory where `npm install {CODEX_PACKAGE}` was run")
    });
    let port = serve(
        axum::Router::new()
            .route("/v1/responses", post(responses))
            .with_state(ScriptedModel {
                script: Arc::new(script_of(scenarios)),
            }),
    )
    .await;
    std::fs::create_dir_all(HOST_WORKSPACE).unwrap();
    // The adapter's own Codex home and an empty environment, as for Claude Code. The sandbox is
    // off: a sandbox cannot nest inside the one this recording may itself run under. No recorded
    // frame carries a sandbox field.
    let home = std::env::temp_dir().join(format!("nasiko-capture-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"mock\"\nmodel = \"m\"\napproval_policy = \"untrusted\"\n\
             sandbox_mode = \"danger-full-access\"\nweb_search = \"disabled\"\n\n\
             [model_providers.mock]\nname = \"Mock\"\n\
             base_url = \"http://127.0.0.1:{port}/v1\"\n\
             env_key = \"OPENAI_API_KEY\"\nwire_api = \"responses\"\n"
        ),
    )
    .unwrap();
    let (mut config, _) = approving_config(Path::new(HOST_WORKSPACE));
    config.client_offer = nasiko_server::coding::client_methods::offer_for("codex");
    let marker = format!("NASIKO_CAPTURE_RUN={}", uuid::Uuid::new_v4().simple());
    let wire = run_adapter(Launch {
        command: format!(
            "/usr/bin/env -i PATH=/usr/bin:/bin:/usr/local/bin:/opt/homebrew/bin {marker} \
             HOME={home} CODEX_HOME={home} OPENAI_API_KEY=x {binary}",
            home = home.display(),
            binary = codex_binary(&dir).display()
        ),
        cwd: HOST_WORKSPACE,
        stop: Box::new(HostProcess { marker }),
        config,
    })
    .await;
    let _ = std::fs::remove_dir_all(home);
    wire
}

fn codex_provenance() -> Provenance {
    Provenance {
        adapter: "codex",
        adapter_package: CODEX_PACKAGE,
        image: None,
        host_install: Some(
            "run on the recording machine (macOS arm64), not in an image: `npm install \
             @zed-industries/codex-acp@0.16.0` in a clean directory runs its \
             codex-acp-darwin-arm64 binary, which embeds Codex's core (codex rust-v0.137.0) and \
             needs no separate @openai/codex. approval_policy = untrusted, as Nasiko's ask \
             posture; sandbox_mode = danger-full-access, where Nasiko's is workspace-write."
                .to_owned(),
        ),
        rerecord: format!(
            "(cd <dir> && npm install {CODEX_PACKAGE}) && \
             NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
             {CODEX_DIR_ENV}=<dir> cargo test -p nasiko-server --test real_adapter_captures \
             -- --ignored --test-threads=1 codex_patch_frames"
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
                "printf 'line one\\nline two\\nline three\\n' > /tmp/capture-ws/codex_patch_update.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: codex_patch_update.txt\n@@\n line one\n-line two\n+line 2 (patched)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_update_move",
            setup: Setup::Shell(
                "printf 'line one\\nline two\\nline three\\n' > /tmp/capture-ws/codex_patch_from.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Update File: codex_patch_from.txt\n*** Move to: codex_patch_to.txt\n@@\n line one\n-line two\n+line 2 (moved)\n line three",
            ),
        },
        Scenario {
            name: "apply_patch_delete",
            setup: Setup::Shell(
                "printf 'going\\naway\\n' > /tmp/capture-ws/codex_patch_delete.txt",
            ),
            tool: "apply_patch",
            args: patch("*** Delete File: codex_patch_delete.txt"),
        },
        Scenario {
            name: "apply_patch_multi_file",
            setup: Setup::Shell(
                "printf 'keep\\nold\\n' > /tmp/capture-ws/codex_multi_old.txt && printf 'x\\n' > /tmp/capture-ws/codex_multi_gone.txt",
            ),
            tool: "apply_patch",
            args: patch(
                "*** Add File: codex_multi_new.txt\n+new\n*** Update File: codex_multi_old.txt\n@@\n keep\n-old\n+new\n*** Delete File: codex_multi_gone.txt",
            ),
        },
    ]
}

#[tokio::test]
#[ignore = "needs the Codex adapter installed (see NASIKO_CODEX_ACP_DIR)"]
async fn codex_patch_frames() {
    let scenarios = codex_patch_scenarios();
    let wire = run_codex(&scenarios).await;
    record(&codex_provenance(), &wire, &scenarios);
    // The recording's own directory: the patches were applied there.
    let _ = std::fs::remove_dir_all(HOST_WORKSPACE);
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
    let wire = run_adapter(docker_launch(&format!(
        "--entrypoint opencode --env-file {} {} acp",
        env_file.display(),
        opencode_image()
    )))
    .await;
    let _ = std::fs::remove_file(env_file);
    wire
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
