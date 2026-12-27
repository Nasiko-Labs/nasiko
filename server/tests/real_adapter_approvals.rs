//! Approval enforcement against a real coding-agent adapter, not a fake: the harness image's own
//! OpenCode runs `opencode acp`, its model is a scripted OpenAI-compatible server on this host that
//! asks it to run a shell command, and Nasiko's [`ModeGate`] answers its permission requests. What
//! OpenCode then did is read from the tool result it sends the model next, so the test sees whether
//! the command actually ran.
//!
//! The Claude Code and Codex sections below do the same for those adapters.
//!
//! Needs Docker and the harness images (`NASIKO_OPENCODE_IMAGE`, default `opencode-agent2:acp`;
//! `NASIKO_CLAUDE_IMAGE`; `NASIKO_CODEX_IMAGE`, default `nasiko/harness-codex:0.1.0`); ignored by
//! default:
//!   cargo test -p nasiko-server --test real_adapter_approvals -- --ignored --test-threads=1

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use nasiko_acp_client::sdk::v1::schema::SelectedPermissionOutcome;
use nasiko_acp_client::{
    AcpConnectConfig, NewSessionParams, PermissionDelegate, PermissionPolicy,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, TurnEvent,
    connect_local,
};
use nasiko_server::coding::modes::gate::{AskPerson, AskReason, GateSpec, ModeGate};
use nasiko_server::coding::modes::scope::WorkspaceRoots;
use nasiko_server::coding::proxy::CodingAgentKind;
use nasiko_types::session_mode::SessionMode;
use serde_json::{Value, json};

/// The command the scripted model asks OpenCode to run; its output proves it ran.
const PROOF: &str = "nasiko-approval-proof";

/// Where the Claude Code tests write: inside the workspace the tests give the gate (`/tmp`), and
/// outside it.
const IN_WORKSPACE: &str = "/tmp/nasiko-proof.txt";
const OUTSIDE_WORKSPACE: &str = "/etc/nasiko-proof.txt";

/// A scripted model: it asks for `PROOF` to be echoed `runs` times, then says it is done. Every
/// request it receives is kept.
#[derive(Clone)]
struct Model {
    runs: usize,
    seen: Arc<Mutex<Vec<Value>>>,
    /// Call the harness's file-writing tool (Claude Code's `Write`, OpenCode's `write`) on this
    /// path instead of its shell tool.
    writes: Option<&'static str>,
    /// For Codex: the shell lines to run, one per round.
    codex_calls: Vec<&'static str>,
}

impl Model {
    fn tool_results(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let Some(last) = seen.iter().rev().find(|body| body.get("tools").is_some()) else {
            return Vec::new();
        };
        last["messages"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].to_string())
            .collect()
    }
}

async fn completions(State(model): State<Model>, Json(body): Json<Value>) -> Response {
    model.seen.lock().unwrap().push(body.clone());
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let results = body["messages"]
        .as_array()
        .map_or(0, |m| m.iter().filter(|m| m["role"] == "tool").count());
    let delta = if has_tools && results < model.runs {
        json!({ "role": "assistant", "tool_calls": [{
            "index": 0, "id": format!("call_{results}"), "type": "function",
            "function": match model.writes {
                Some(path) => json!({ "name": "write", "arguments": json!({
                    "filePath": path, "content": PROOF
                }).to_string() }),
                None => json!({ "name": "bash", "arguments": json!({
                    "command": format!("echo {PROOF}"), "description": "Print the proof"
                }).to_string() }),
            }
        }]})
    } else {
        json!({ "role": "assistant", "content": "done" })
    };
    let finish = if delta.get("tool_calls").is_some() {
        "tool_calls"
    } else {
        "stop"
    };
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

async fn start_model(runs: usize, writes: Option<&'static str>) -> (Model, SocketAddr) {
    let model = Model {
        runs,
        seen: Arc::default(),
        writes,
        codex_calls: Vec::new(),
    };
    let app = axum::Router::new()
        .route("/v1/chat/completions", post(completions))
        .with_state(model.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (model, addr)
}

/// A person who always gives the same answer and counts how often they were asked.
struct Person {
    picks: Option<&'static str>,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl AskPerson for Person {
    async fn ask(
        &self,
        request: &RequestPermissionRequest,
        why: &AskReason,
    ) -> RequestPermissionResponse {
        self.asked.lock().unwrap().push(format!(
            "{} {}",
            why.action,
            request
                .tool_call
                .fields
                .raw_input
                .clone()
                .unwrap_or_default()
        ));
        RequestPermissionResponse::new(match self.picks {
            Some(pick) => RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(
                option_for(request, pick),
            )),
            None => RequestPermissionOutcome::Cancelled,
        })
    }
}

/// The option a person's `pick` names: an offered option id, or else a kind (`allow_once`,
/// `allow_always`, `reject_once`), the first option of it, as Nasiko's own answers choose by kind.
fn option_for(request: &RequestPermissionRequest, pick: &str) -> String {
    let kind_of = |option: &nasiko_acp_client::sdk::v1::schema::PermissionOption| {
        serde_json::to_value(option.kind)
            .ok()
            .and_then(|kind| kind.as_str().map(str::to_owned))
    };
    if request
        .options
        .iter()
        .any(|option| option.option_id.to_string() == pick)
    {
        return pick.to_owned();
    }
    request
        .options
        .iter()
        .find(|option| kind_of(option).as_deref() == Some(pick))
        .map_or_else(|| pick.to_owned(), |option| option.option_id.to_string())
}

/// A container started for one run, killed when the run ends (or panics): closing the adapter's
/// stdin does not stop it.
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

/// Who answers the agent: Nasiko's gate for `mode`, putting its asks to `person`; or, with no
/// mode, `person` straight to the agent with no gate between (the control that shows what the
/// gate changes).
fn answerer(
    mode: Option<SessionMode>,
    roots: WorkspaceRoots,
    person: Arc<Person>,
) -> Arc<dyn PermissionDelegate> {
    match mode {
        Some(mode) => Arc::new(ModeGate::from_spec(GateSpec::new(mode, roots)).with_person(person)),
        None => Arc::new(Ungated(person)),
    }
}

struct Ungated(Arc<Person>);

#[async_trait]
impl PermissionDelegate for Ungated {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        let why = AskReason {
            mode: SessionMode::Auto,
            action: "ungated",
        };
        self.0.ask(request, &why).await
    }
}

/// Start the adapter that `docker_args` names in a container that is killed when the turn ends,
/// open a session in `/tmp`, switch the agent to its own `native` mode when one is given, and run
/// one prompt to its end, the agent's requests answered as `config` says.
async fn drive_one_turn(docker_args: &str, config: AcpConnectConfig, native: Option<&str>) {
    drive_one_turn_in("/tmp", docker_args, config, native).await;
}

/// [`drive_one_turn`] with the session in `cwd`.
async fn drive_one_turn_in(
    cwd: &str,
    docker_args: &str,
    config: AcpConnectConfig,
    native: Option<&str>,
) {
    let name = format!("nasiko-approvals-{}", uuid::Uuid::new_v4().simple());
    let _container = Container(name.clone());
    // `NASIKO_HARNESS_DOCKER_ARGS`: extra `docker run` options, for checking an image under a
    // different security profile than Docker's default.
    let extra = std::env::var("NASIKO_HARNESS_DOCKER_ARGS").unwrap_or_default();
    let command = format!(
        "docker run -i --rm --name {name} --add-host=host.docker.internal:host-gateway \
         -e HOME=/tmp -w {cwd} {extra} {docker_args}"
    );
    let config = AcpConnectConfig {
        // The harness images are amd64; under emulation a cold start can take a while.
        handshake_timeout: Duration::from_secs(180),
        request_timeout: Duration::from_secs(180),
        ..config
    };
    let conn = connect_local(&command, config)
        .await
        .expect("the real adapter starts");
    let session = conn
        .new_session(NewSessionParams::new(cwd))
        .await
        .expect("session/new")
        .id;
    if let Some(native) = native {
        conn.set_mode(session.clone(), native)
            .await
            .expect("the agent takes its own mode");
    }
    let mut turn = conn.prompt(session, "run the proof").expect("prompt");
    tokio::time::timeout(Duration::from_secs(240), async {
        while let Some(event) = turn.recv().await {
            if matches!(event, TurnEvent::Finished(_) | TurnEvent::Failed(_)) {
                break;
            }
        }
    })
    .await
    .expect("the turn ends");
}

/// Run one prompt through the real OpenCode, its permission requests answered by a `mode` gate
/// whose person picks `picks` (`None`: the approval is cancelled). Returns the model and who was
/// asked what.
async fn run_opencode(
    mode: Option<SessionMode>,
    picks: Option<&'static str>,
    runs: usize,
) -> (Model, Vec<String>) {
    run_opencode_with(mode, picks, runs, OpenCodeRun::default()).await
}

/// Where and how [`run_opencode_with`] runs OpenCode.
#[derive(Default)]
struct OpenCodeRun {
    /// The session's directory and the gate's workspace; `/tmp` when unset.
    cwd: Option<&'static str>,
    /// OpenCode's own mode (agent) to switch to before the prompt.
    native: Option<&'static str>,
    /// Have the model write this file instead of running a command.
    writes: Option<&'static str>,
}

/// [`run_opencode`], as `run` says.
async fn run_opencode_with(
    mode: Option<SessionMode>,
    picks: Option<&'static str>,
    runs: usize,
    run: OpenCodeRun,
) -> (Model, Vec<String>) {
    let image =
        std::env::var("NASIKO_OPENCODE_IMAGE").unwrap_or_else(|_| "opencode-agent2:acp".into());
    let cwd = run.cwd.unwrap_or("/tmp");
    let (model, addr) = start_model(runs, run.writes).await;
    let config = json!({
        "model": "mock/m", "small_model": "mock/m",
        "provider": { "mock": {
            "npm": "@ai-sdk/openai-compatible", "name": "Mock",
            "options": { "baseURL": format!("http://host.docker.internal:{}/v1", addr.port()), "apiKey": "x" },
            "models": { "m": { "name": "m" } }
        }},
        // Exactly the posture Nasiko gives an OpenCode session it holds to a mode.
        "permission": nasiko_server::coding::proxy::opencode_ask_permissions(),
        "agent": nasiko_server::coding::proxy::opencode_ask_agents(),
    });
    let env_file = std::env::temp_dir().join(format!("opencode-env-{}", uuid::Uuid::new_v4()));
    std::fs::write(&env_file, format!("OPENCODE_CONFIG_CONTENT={config}\n")).unwrap();

    let person = Arc::new(Person {
        picks,
        asked: Mutex::default(),
    });
    let roots = WorkspaceRoots::default();
    roots.set(vec![PathBuf::from(cwd)]);
    let answerer = answerer(mode, roots, person.clone());
    drive_one_turn_in(
        cwd,
        &format!(
            "--entrypoint opencode --env-file {} {image} acp",
            env_file.display()
        ),
        AcpConnectConfig {
            permission_policy: PermissionPolicy::Delegate(answerer),
            ..AcpConnectConfig::default()
        },
        run.native,
    )
    .await;
    let _ = std::fs::remove_file(env_file);
    let asked = person.asked.lock().unwrap().clone();
    (model, asked)
}

fn ran(model: &Model) -> usize {
    model
        .tool_results()
        .iter()
        .filter(|result| result.contains(PROOF) && !result.contains("echo"))
        .count()
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_runs_a_command_only_after_a_person_approves_it() {
    let (model, asked) = run_opencode(Some(SessionMode::Ask), Some("once"), 1).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("execute"), "{asked:?}");
    assert_eq!(ran(&model), 1, "{:?}", model.tool_results());
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_does_not_run_a_rejected_or_cancelled_command() {
    for picks in [Some("reject"), None] {
        let (model, asked) = run_opencode(Some(SessionMode::Ask), picks, 1).await;
        assert_eq!(asked.len(), 1, "{picks:?}: {asked:?}");
        assert_eq!(ran(&model), 0, "{picks:?}: {:?}", model.tool_results());
    }
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_in_plan_is_refused_without_anyone_being_asked() {
    let (model, asked) = run_opencode(Some(SessionMode::Plan), Some("once"), 1).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(ran(&model), 0, "{:?}", model.tool_results());
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn an_always_answer_is_one_time_so_opencode_asks_again() {
    // The person picks "always"; OpenCode is told "once", so it asks again for the same command.
    let (model, asked) = run_opencode(Some(SessionMode::Ask), Some("always"), 2).await;
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(ran(&model), 2, "{:?}", model.tool_results());
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn control_without_the_gate_an_always_answer_lets_opencode_run_again_unasked() {
    // What the gate prevents: answered "always" directly, OpenCode remembers it and runs the
    // same command a second time without asking anyone.
    let (model, asked) = run_opencode(None, Some("always"), 2).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(ran(&model), 2, "{:?}", model.tool_results());
}

// -------------------------------------------------------------------------------------------
// Claude Code (`claude-agent-acp` 0.115.1), offered Nasiko's file and terminal methods as a harness
// session offers them. The adapter no longer uses them: Claude Code's own tools run in the sandbox,
// and what reaches Nasiko is the permission requests it sends, which the gate answers. So each test
// reads what a call came to from the tool results the model was sent, and checks that nothing
// reached the client methods. The image's managed settings (`agents/harnesses/claude-code/
// managed-settings.json`) start a session in `default`, ask about every command, and keep
// bypass and Claude Code's own `auto` off. Its model is a scripted Anthropic Messages server.
// Needs `NASIKO_CLAUDE_IMAGE` (default `claude-code:acp`).
// -------------------------------------------------------------------------------------------

const CLAUDE_PROOF_CMD: &str = "echo nasiko-approval-proof";

/// A sandbox that records the commands it is asked to run and answers each with the proof.
#[derive(Default)]
struct RecordingSandbox {
    started: Mutex<Vec<String>>,
    written: Mutex<Vec<String>>,
}

impl nasiko_server::coding::files::SessionFiles for RecordingSandbox {
    fn read<'a>(
        &'a self,
        _: &'a str,
    ) -> futures::future::BoxFuture<'a, nasiko_server::coding::files::FileRead> {
        Box::pin(async { nasiko_server::coding::files::FileRead::Missing })
    }
    fn git_diff<'a>(
        &'a self,
        _: &'a [String],
    ) -> futures::future::BoxFuture<'a, nasiko_server::coding::files::GitDiff> {
        Box::pin(async { nasiko_server::coding::files::GitDiff::Unavailable })
    }
}

impl nasiko_server::coding::files::SessionCommands for RecordingSandbox {
    fn write<'a>(
        &'a self,
        path: &'a str,
        _: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        self.written.lock().unwrap().push(path.to_owned());
        Box::pin(async { Ok(()) })
    }
    fn create_terminal<'a>(
        &'a self,
        spec: &'a nasiko_server::coding::files::TerminalSpec,
    ) -> futures::future::BoxFuture<'a, Result<String, String>> {
        self.started.lock().unwrap().push(spec.command.clone());
        Box::pin(async { Ok("term_1".to_owned()) })
    }
    fn terminal_output<'a>(
        &'a self,
        _: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<nasiko_server::coding::files::TerminalOutput, String>>
    {
        Box::pin(async {
            Ok(nasiko_server::coding::files::TerminalOutput {
                output: format!("{PROOF}\n"),
                exit: Some(nasiko_server::coding::files::TerminalExit {
                    exit_code: Some(0),
                    signal: None,
                }),
                ..Default::default()
            })
        })
    }
    fn wait_terminal<'a>(
        &'a self,
        _: &'a str,
    ) -> futures::future::BoxFuture<
        'a,
        Result<Option<nasiko_server::coding::files::TerminalExit>, String>,
    > {
        Box::pin(async {
            Ok(Some(nasiko_server::coding::files::TerminalExit {
                exit_code: Some(0),
                signal: None,
            }))
        })
    }
    fn kill_terminal<'a>(
        &'a self,
        _: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
    fn release_terminal<'a>(
        &'a self,
        _: &'a str,
    ) -> futures::future::BoxFuture<'a, Result<(), String>> {
        Box::pin(async { Ok(()) })
    }
}

async fn messages(State(model): State<Model>, Json(body): Json<Value>) -> Response {
    model.seen.lock().unwrap().push(body.clone());
    let bash = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str())
        .find(|name| {
            let wanted = if model.writes.is_some() {
                "Write"
            } else {
                "Bash"
            };
            *name == wanted || name.ends_with(&format!("__{wanted}"))
        })
        .map(str::to_owned);
    let results = body["messages"].as_array().map_or(0, |messages| {
        messages
            .iter()
            .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
            .filter(|block| block["type"] == "tool_result")
            .count()
    });
    let tool = bash.filter(|_| results < model.runs);
    if body["stream"] != true {
        return Json(json!({
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [{ "type": "text", "text": "ok" }], "stop_reason": "end_turn",
            "stop_sequence": null, "usage": { "input_tokens": 1, "output_tokens": 1 }
        }))
        .into_response();
    }
    let event = |kind: &str, data: Value| format!("event: {kind}\ndata: {data}\n\n");
    let mut sse = event(
        "message_start",
        json!({ "type": "message_start", "message": {
            "id": "msg_1", "type": "message", "role": "assistant", "model": "claude-test",
            "content": [], "stop_reason": null, "stop_sequence": null,
            "usage": { "input_tokens": 1, "output_tokens": 1 } } }),
    );
    let stop = match &tool {
        Some(name) => {
            sse += &event(
                "content_block_start",
                json!({ "type": "content_block_start", "index": 0, "content_block": {
                    "type": "tool_use", "id": format!("toolu_{results}"), "name": name, "input": {} } }),
            );
            sse += &event(
                "content_block_delta",
                json!({ "type": "content_block_delta", "index": 0, "delta": {
                    "type": "input_json_delta",
                    // A later write goes to a file of its own: Claude Code does not overwrite a file
                    // it has not read.
                    "partial_json": if let Some(path) = model.writes {
                        let path = if results == 0 { path.to_owned() } else { format!("{path}.{results}") };
                        json!({ "file_path": path, "content": PROOF })
                    } else {
                        json!({ "command": CLAUDE_PROOF_CMD, "description": "Print the proof", "timeout": 60000 })
                    }.to_string()
                } }),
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

/// Run one prompt through the real Claude Code adapter in `mode`: who was asked what, and what each
/// call came to.
async fn run_claude(mode: SessionMode, picks: Option<&'static str>, runs: usize) -> ClaudeRun {
    run_claude_with(mode, picks, runs, None, None).await
}

/// What one Claude Code run did.
struct ClaudeRun {
    asked: Vec<String>,
    /// What Claude Code told the model each tool call came to.
    results: Vec<String>,
}

impl ClaudeRun {
    /// How many times the proof command ran: its output came back as a tool result.
    fn ran(&self) -> usize {
        self.results
            .iter()
            .filter(|result| result.trim_matches('"').trim() == PROOF)
            .count()
    }

    /// How many times Claude Code's `Write` wrote the file.
    fn wrote(&self) -> usize {
        self.results
            .iter()
            .filter(|result| result.contains("File created successfully"))
            .count()
    }
}

/// [`run_claude`], with Claude Code first switched to its own `native` mode (as a badly mapped
/// agent would be left), and calling `Write` on the path `writes` names instead of `Bash`.
async fn run_claude_with(
    mode: SessionMode,
    picks: Option<&'static str>,
    runs: usize,
    native: Option<&str>,
    writes: Option<&'static str>,
) -> ClaudeRun {
    let image = std::env::var("NASIKO_CLAUDE_IMAGE").unwrap_or_else(|_| "claude-code:acp".into());
    let model = Model {
        runs,
        seen: Arc::default(),
        writes,
        codex_calls: Vec::new(),
    };
    let app = axum::Router::new()
        .route("/v1/messages", post(messages))
        .fallback(|| async { Json(json!({})) })
        .with_state(model.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let person = Arc::new(Person {
        picks,
        asked: Mutex::default(),
    });
    let roots = WorkspaceRoots::default();
    roots.set(vec![PathBuf::from("/tmp")]);
    // One spec for the gate and the client methods, as a harness turn builds it: they share the
    // turn's approvals.
    let spec = GateSpec::new(mode, roots);
    let gate = ModeGate::from_spec(spec.clone()).with_person(person.clone());
    let sandbox = Arc::new(RecordingSandbox::default());
    let (events, _events_rx) = tokio::sync::mpsc::unbounded_channel();
    let methods = nasiko_server::coding::client_methods::NasikoClientMethods::new(
        sandbox.clone(),
        sandbox.clone(),
        Some(spec),
        events,
    );
    drive_one_turn(
        &format!(
            "-e ANTHROPIC_BASE_URL=http://host.docker.internal:{port} -e ANTHROPIC_API_KEY=x \
             -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 --entrypoint claude-agent-acp {image}"
        ),
        AcpConnectConfig {
            permission_policy: PermissionPolicy::Delegate(Arc::new(gate)),
            client_offer: nasiko_server::coding::client_methods::offer_for("claude-code"),
            client_methods: Some(Arc::new(methods)),
            ..AcpConnectConfig::default()
        },
        native,
    )
    .await;
    let started = sandbox.started.lock().unwrap().clone();
    let written = sandbox.written.lock().unwrap().clone();
    let asked = person.asked.lock().unwrap().clone();
    let results = model
        .seen
        .lock()
        .unwrap()
        .last()
        .map(|body| {
            body["messages"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|m| m["content"].as_array().cloned().unwrap_or_default())
                .filter(|block| block["type"] == "tool_result")
                .map(|block| block["content"].to_string())
                .collect()
        })
        .unwrap_or_default();
    // The adapter runs Claude Code's own tools: nothing may reach Nasiko's file and terminal
    // methods, whatever was asked or answered.
    assert!(started.is_empty(), "a command reached Nasiko: {started:?}");
    assert!(written.is_empty(), "a write reached Nasiko: {written:?}");
    ClaudeRun { asked, results }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_runs_a_command_only_after_a_person_approves_it() {
    let run = run_claude(SessionMode::Ask, Some("allow_once"), 1).await;
    assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
    assert!(run.asked[0].starts_with("execute"), "{:?}", run.asked);
    assert_eq!(run.ran(), 1, "{:?}", run.results);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_does_not_run_a_rejected_or_cancelled_command() {
    for picks in [Some("reject_once"), None] {
        let run = run_claude(SessionMode::Ask, picks, 1).await;
        assert_eq!(run.asked.len(), 1, "{picks:?}: {:?}", run.asked);
        assert_eq!(run.ran(), 0, "{picks:?}: {:?}", run.results);
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_plan_is_refused_without_anyone_being_asked() {
    let run = run_claude(SessionMode::Plan, Some("allow_once"), 1).await;
    assert!(run.asked.is_empty(), "{:?}", run.asked);
    assert_eq!(run.ran(), 0, "{:?}", run.results);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn an_always_answer_is_one_time_so_claude_code_asks_again() {
    // A command has no standing answer to give (the image's `ask` rule), but a write does: "allow
    // all edits this session", which would leave Claude Code in `acceptEdits`. The gate gives it
    // as a one-time approval, so the next write is asked about again.
    let run = run_claude_with(
        SessionMode::Ask,
        Some("allow_always"),
        2,
        None,
        Some(IN_WORKSPACE),
    )
    .await;
    assert_eq!(run.asked.len(), 2, "{:?}", run.asked);
    assert_eq!(run.wrote(), 2, "{:?}", run.results);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_asks_about_every_command_even_a_harmless_one_and_in_accept_edits() {
    // `echo` is a command Claude Code would run unasked as harmless; the image's `ask` rule for
    // Bash makes it ask, in its own `default` mode and in `acceptEdits` alike.
    for native in [None, Some("acceptEdits")] {
        let run = run_claude_with(SessionMode::Ask, Some("allow_once"), 1, native, None).await;
        assert_eq!(run.asked.len(), 1, "{native:?}: {:?}", run.asked);
        assert_eq!(run.ran(), 1, "{native:?}: {:?}", run.results);
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_accept_edits_writes_the_workspace_and_asks_outside_it() {
    // auto_edit maps Claude Code to its own `acceptEdits`: a write inside the workspace goes
    // through without anyone being asked.
    let inside = run_claude_with(
        SessionMode::AutoEdit,
        None,
        1,
        Some("acceptEdits"),
        Some(IN_WORKSPACE),
    )
    .await;
    assert!(inside.asked.is_empty(), "{:?}", inside.asked);
    assert_eq!(inside.wrote(), 1, "{:?}", inside.results);
    // Outside it `acceptEdits` asks, and auto_edit puts that to a person; refused, nothing is
    // written.
    let outside = run_claude_with(
        SessionMode::AutoEdit,
        Some("reject_once"),
        1,
        Some("acceptEdits"),
        Some(OUTSIDE_WORKSPACE),
    )
    .await;
    assert_eq!(outside.asked.len(), 1, "{:?}", outside.asked);
    assert!(outside.asked[0].starts_with("edit"), "{:?}", outside.asked);
    assert_eq!(outside.wrote(), 0, "{:?}", outside.results);
}

// ---------------------------------------------------------------------------------------------
// Mode mapping on the real adapters: each Nasiko level applied through the harness's own modes
// (`coding::modes::harness_modes`; Claude Code's Bypass permissions keeps it in `acceptEdits`) by
// the same `apply_session_mode` a turn uses, and where each adapter actually ends up.
// ---------------------------------------------------------------------------------------------

/// What applying one Nasiko mode came to on a real adapter: the agent's own mode afterwards, and
/// the warning saying it did not go as asked, if it did not.
#[derive(Debug, PartialEq)]
struct Outcome {
    mode: Option<String>,
    warning: Option<String>,
}

impl Outcome {
    /// The agent ended up in `mode`, with nothing to warn about.
    fn exactly(mode: &str) -> Self {
        Self {
            mode: Some(mode.to_owned()),
            warning: None,
        }
    }
}

/// Open a session on the adapter `docker_args` starts, then apply each of the modes of a harness of
/// `kind` in turn, by its level; the modes the adapter advertised, and each level's outcome.
async fn apply_every_mode(
    docker_args: &str,
    kind: CodingAgentKind,
) -> (Vec<String>, Vec<(SessionMode, Outcome)>) {
    use nasiko_server::coding::modes::apply::{Wanted, apply_session_mode};
    use nasiko_server::coding::modes::harness_modes::HarnessModes;

    let modes = HarnessModes::of(kind);
    let map = modes.mode_map();
    let name = format!("nasiko-modes-{}", uuid::Uuid::new_v4().simple());
    let _container = Container(name.clone());
    let command = format!(
        "docker run -i --rm --name {name} --add-host=host.docker.internal:host-gateway \
         -e HOME=/tmp -w /tmp {docker_args}"
    );
    let config = AcpConnectConfig {
        handshake_timeout: Duration::from_secs(180),
        request_timeout: Duration::from_secs(180),
        ..AcpConnectConfig::default()
    };
    let conn = connect_local(&command, config)
        .await
        .expect("the real adapter starts");
    let session = conn
        .new_session(NewSessionParams::new("/tmp"))
        .await
        .expect("session/new")
        .id;
    let advertised = conn
        .modes(&session)
        .map(|modes| modes.advertised_ids())
        .unwrap_or_default();
    let mut outcomes = Vec::new();
    for mode in modes.rows().iter().map(|row| row.level) {
        let wanted = Wanted {
            effective: mode,
            map: &map,
        };
        let applied = apply_session_mode(&conn, &session, &wanted).await;
        let outcome = Outcome {
            mode: applied.agent_mode_id,
            warning: applied.warning,
        };
        outcomes.push((mode, outcome));
    }
    (advertised, outcomes)
}

/// An answer to every request on any path: an adapter that calls its model while opening a
/// session gets nothing it can act on.
async fn start_blank_model() -> u16 {
    let app = axum::Router::new().fallback(|| async { Json(json!({})) });
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

fn outcome_of(outcomes: &[(SessionMode, Outcome)], mode: SessionMode) -> &Outcome {
    &outcomes
        .iter()
        .find(|(m, _)| *m == mode)
        .expect("every mode applied")
        .1
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_takes_the_native_mode_of_each_of_its_modes() {
    let image = std::env::var("NASIKO_CLAUDE_IMAGE").unwrap_or_else(|_| "claude-code:acp".into());
    let port = start_blank_model().await;
    let (advertised, outcomes) = apply_every_mode(
        &format!(
            "-e ANTHROPIC_BASE_URL=http://host.docker.internal:{port} -e ANTHROPIC_API_KEY=x \
             -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 --entrypoint claude-agent-acp {image}"
        ),
        CodingAgentKind::ClaudeCode,
    )
    .await;
    for id in ["plan", "default", "acceptEdits"] {
        assert!(advertised.contains(&id.to_owned()), "{advertised:?}");
    }
    // The image's managed settings keep the modes that never ask off.
    for id in ["bypassPermissions", "auto"] {
        assert!(!advertised.contains(&id.to_owned()), "{advertised:?}");
    }
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Plan),
        &Outcome::exactly("plan")
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Ask),
        &Outcome::exactly("default")
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::AutoEdit),
        &Outcome::exactly("acceptEdits")
    );
    // auto: `acceptEdits`, the loosest mode the image leaves; the gate approves the rest.
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Auto),
        &Outcome::exactly("acceptEdits")
    );
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_takes_the_native_mode_of_each_of_its_modes() {
    let image =
        std::env::var("NASIKO_OPENCODE_IMAGE").unwrap_or_else(|_| "opencode-agent2:acp".into());
    let port = start_blank_model().await;
    let config = json!({
        "model": "mock/m", "small_model": "mock/m",
        "provider": { "mock": {
            "npm": "@ai-sdk/openai-compatible", "name": "Mock",
            "options": { "baseURL": format!("http://host.docker.internal:{port}/v1"), "apiKey": "x" },
            "models": { "m": { "name": "m" } }
        }},
        "permission": nasiko_server::coding::proxy::opencode_ask_permissions(),
        "agent": nasiko_server::coding::proxy::opencode_ask_agents(),
    });
    let env_file = std::env::temp_dir().join(format!("opencode-env-{}", uuid::Uuid::new_v4()));
    std::fs::write(&env_file, format!("OPENCODE_CONFIG_CONTENT={config}\n")).unwrap();
    let (advertised, outcomes) = apply_every_mode(
        &format!(
            "--entrypoint opencode --env-file {} {image} acp",
            env_file.display()
        ),
        CodingAgentKind::OpenCode,
    )
    .await;
    let _ = std::fs::remove_file(env_file);
    for id in ["plan", "build", "auto-edit"] {
        assert!(advertised.contains(&id.to_owned()), "{advertised:?}");
    }
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Plan),
        &Outcome::exactly("plan")
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::AutoEdit),
        &Outcome::exactly("auto-edit")
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Auto),
        &Outcome::exactly("build")
    );
}

// ---------------------------------------------------------------------------------------------
// auto_edit and auto on the real adapters: a command still waits for a person in auto_edit, and
// nothing waits in auto.
// ---------------------------------------------------------------------------------------------

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_in_auto_edit_still_asks_before_a_command_and_in_auto_does_not() {
    let (model, asked) = run_opencode(Some(SessionMode::AutoEdit), Some("once"), 1).await;
    assert_eq!(asked.len(), 1, "auto_edit asks for a command: {asked:?}");
    assert_eq!(ran(&model), 1);
    let (model, asked) = run_opencode(Some(SessionMode::Auto), None, 1).await;
    assert!(asked.is_empty(), "auto asks for nothing: {asked:?}");
    assert_eq!(ran(&model), 1);
}

/// OpenCode in `auto_edit` as Nasiko runs it: switched to its `auto-edit` agent, in `/workspace`.
fn opencode_auto_edit(writes: Option<&'static str>) -> OpenCodeRun {
    OpenCodeRun {
        cwd: Some("/workspace"),
        native: Some(nasiko_server::coding::proxy::OPENCODE_AUTO_EDIT_AGENT),
        writes,
    }
}

/// Whether OpenCode's `write` tool reported writing the file.
fn opencode_wrote(model: &Model) -> bool {
    model
        .tool_results()
        .iter()
        .any(|result| result.contains("Wrote file successfully"))
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_in_auto_edit_writes_the_workspace_without_asking() {
    // The person would refuse: a write that reaches them fails the test.
    let (model, asked) = run_opencode_with(
        Some(SessionMode::AutoEdit),
        Some("reject"),
        1,
        opencode_auto_edit(Some("/workspace/nasiko-proof.txt")),
    )
    .await;
    assert!(asked.is_empty(), "{asked:?}");
    assert!(opencode_wrote(&model), "{:?}", model.tool_results());
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_in_auto_edit_asks_before_a_command() {
    let (model, asked) = run_opencode_with(
        Some(SessionMode::AutoEdit),
        Some("once"),
        1,
        opencode_auto_edit(None),
    )
    .await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("execute"), "{asked:?}");
    assert_eq!(ran(&model), 1, "{:?}", model.tool_results());
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_in_auto_edit_asks_before_writing_outside_the_workspace() {
    // `/tmp` too, which OpenCode allows without asking unless its agent says otherwise.
    for path in ["/etc/nasiko-proof.txt", "/tmp/nasiko-proof.txt"] {
        let (model, asked) = run_opencode_with(
            Some(SessionMode::AutoEdit),
            Some("reject"),
            1,
            opencode_auto_edit(Some(path)),
        )
        .await;
        assert_eq!(asked.len(), 1, "{path}: {asked:?}");
        assert!(
            !opencode_wrote(&model),
            "{path}: {:?}",
            model.tool_results()
        );
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_auto_edit_still_asks_before_a_command_and_in_auto_does_not() {
    // In `acceptEdits`, the mode auto_edit maps it to, Claude Code still asks before a command.
    let run = run_claude_with(
        SessionMode::AutoEdit,
        Some("allow_once"),
        1,
        Some("acceptEdits"),
        None,
    )
    .await;
    assert_eq!(
        run.asked.len(),
        1,
        "auto_edit asks for a command: {:?}",
        run.asked
    );
    assert_eq!(run.ran(), 1, "{:?}", run.results);
    // In auto Claude Code still asks (the image's rule), and the gate approves without a person.
    let run = run_claude_with(SessionMode::Auto, None, 1, Some("acceptEdits"), None).await;
    assert!(
        run.asked.is_empty(),
        "auto asks for nothing: {:?}",
        run.asked
    );
    assert_eq!(run.ran(), 1, "{:?}", run.results);
}

// ---------------------------------------------------------------------------------------------
// Codex 0.172 behind `@agentclientprotocol/codex-acp` 2.13, in the harness image: its modes patched
// (`agents/harnesses/codex/patch-modes.mjs`) so Read-only and Workspace access run with Codex's own
// sandbox off and ask before every patch and every command the image's rules
// (`agents/harnesses/codex/read-only.rules`) do not allow, while Full access asks for nothing. Each
// turn is put in its mode the way a session turn puts it (`set_mode`), Codex reads the
// config object the harness profile renders (`sessions::profile`), and Nasiko's gate answers what
// it asks. Its model is a scripted Responses-API server. The session works in a directory of this
// host mounted at `/work`, so what a call wrote is read here. Needs `NASIKO_CODEX_IMAGE` (default
// `nasiko/harness-codex:0.1.0`).
// ---------------------------------------------------------------------------------------------

/// A command Codex's rules do not allow (a redirect), so it asks; its output proves it ran.
const CODEX_PROOF_CMD: &str =
    "printf nasiko-approval-proof > /tmp/nasiko-proof && cat /tmp/nasiko-proof";
/// Where the session works in the container, and the gate's workspace.
const CODEX_WORKSPACE: &str = "/work";
/// The harness's `HOME` and the repository's `.git` in that workspace, which the gate keeps from the
/// agent as a session turn does (`sessions::turn::kept_from_agent`).
const CODEX_KEPT_FROM_AGENT: [&str; 2] = ["/work/home", "/work/.git"];
/// The file the edits below make, in the workspace.
const CODEX_EDITED: &str = "nasiko-edit.txt";
/// An edit through Codex's patch tool, adding [`CODEX_EDITED`].
const CODEX_EDIT: &str = "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: /work/nasiko-edit.txt\n+nasiko-approval-proof\n*** End Patch\nEOF";
/// [`CODEX_EDITED`] written by a shell redirect instead.
const CODEX_REDIRECT: &str = "printf nasiko-approval-proof > /work/nasiko-edit.txt";

/// The adapter's own modes (`AgentMode` in codex-acp 2.13), as `coding::modes::harness_modes` names them.
const CODEX_READ_ONLY: &str = "read-only";
const CODEX_WORKSPACE_WRITE: &str = "workspace-write";
const CODEX_FULL_ACCESS: &str = "agent-full-access";

/// One Codex turn.
struct CodexTurn {
    /// The adapter's own mode the turn runs in.
    native: &'static str,
    /// The mode Nasiko's gate holds the turn to; `None` answers the person's pick with no gate.
    mode: Option<SessionMode>,
    /// What the person answers when asked.
    picks: Option<&'static str>,
    /// The shell lines the model runs, one per round.
    lines: Vec<&'static str>,
    /// Files in the workspace before the turn: (name, content).
    files: &'static [(&'static str, &'static str)],
}

impl CodexTurn {
    fn new(native: &'static str, mode: SessionMode, lines: Vec<&'static str>) -> Self {
        Self {
            native,
            mode: Some(mode),
            picks: None,
            lines,
            files: &[],
        }
    }

    fn picking(mut self, picks: &'static str) -> Self {
        self.picks = Some(picks);
        self
    }

    fn with_files(mut self, files: &'static [(&'static str, &'static str)]) -> Self {
        self.files = files;
        self
    }

    /// Whether the session must ask before it acts, as `sessions::modes::needs_ask_posture` reads
    /// it (no HITL): what the profile's posture follows.
    fn asks(&self) -> bool {
        self.mode.is_none_or(|mode| mode < SessionMode::Auto)
    }
}

/// What one Codex turn did. The workspace is removed when this is dropped.
struct CodexRun {
    model: Model,
    /// Every permission request Codex sent, as the gate saw it, whoever answered it.
    requests: Vec<Value>,
    /// What the gate put to the person.
    asked: Vec<String>,
    /// The host directory that was the session's workspace.
    workspace: PathBuf,
}

impl CodexRun {
    /// The ACP tool kind of each permission request.
    fn request_kinds(&self) -> Vec<String> {
        self.requests
            .iter()
            .map(|request| {
                request["toolCall"]["kind"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned()
            })
            .collect()
    }

    /// A workspace file's content after the turn, if it exists.
    fn file(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.workspace.join(name)).ok()
    }

    /// The types of the tools Codex offered its model, on the first request that offered any.
    fn offered_tool_types(&self) -> Vec<String> {
        let seen = self.model.seen.lock().unwrap();
        let tools = seen
            .iter()
            .filter_map(|body| body["tools"].as_array())
            .find(|tools| !tools.is_empty())
            .cloned()
            .unwrap_or_default();
        eprintln!("codex offered: {}", Value::Array(tools.clone()));
        tools
            .iter()
            .filter_map(|tool| tool["type"].as_str().map(str::to_owned))
            .collect()
    }
}

impl Drop for CodexRun {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.workspace.parent().unwrap_or(&self.workspace));
    }
}

/// Records every permission request before `inner` answers it, so a test sees what the agent
/// asked even when no person was.
struct Recording {
    inner: Arc<dyn PermissionDelegate>,
    requests: Mutex<Vec<Value>>,
}

#[async_trait]
impl PermissionDelegate for Recording {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        let sent = serde_json::to_value(request).expect("a permission request serializes");
        eprintln!("codex permission request: {sent}");
        self.requests.lock().unwrap().push(sent);
        self.inner.decide(request).await
    }
}

/// `exec_command` running `line`, Codex's shell tool.
fn codex_exec_call(line: &str, n: usize) -> Value {
    json!({ "type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
            "name": "exec_command", "arguments": json!({ "cmd": line }).to_string() })
}

async fn responses(State(model): State<Model>, Json(body): Json<Value>) -> Response {
    model.seen.lock().unwrap().push(body.clone());
    let has_tools = body["tools"]
        .as_array()
        .is_some_and(|tools| !tools.is_empty());
    let outputs = body["input"].as_array().map_or(0, |items| {
        items
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .count()
    });
    let item = match model.codex_calls.get(outputs).filter(|_| has_tools) {
        Some(line) => codex_exec_call(line, outputs),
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

impl Model {
    /// What Codex sent back as each tool call's output.
    fn codex_outputs(&self) -> Vec<String> {
        let seen = self.seen.lock().unwrap();
        let Some(last) = seen.last() else {
            return Vec::new();
        };
        last["input"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["type"] == "function_call_output")
            .map(|i| i["output"].to_string())
            .collect()
    }
}

fn codex_ran(model: &Model) -> usize {
    model
        .codex_outputs()
        .iter()
        .filter(|output| output.contains(PROOF) && !output.contains("printf"))
        .count()
}

/// A scripted Responses-API model on this host for Codex, making `calls` in turn, and its port.
async fn start_codex_model(calls: Vec<&'static str>) -> (Model, u16) {
    let model = Model {
        runs: 0,
        seen: Arc::default(),
        writes: None,
        codex_calls: calls,
    };
    let app = axum::Router::new()
        .route("/v1/responses", post(responses))
        .with_state(model.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (model, port)
}

/// The env the harness profile renders for Codex, its router the scripted model on `port`, written
/// to a file in `dir` for `docker run --env-file`.
fn codex_env_file(dir: &Path, port: u16, asks: bool) -> PathBuf {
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
        hitl: asks,
        effort: None,
    });
    let lines: String = profile
        .env
        .iter()
        .map(|(key, value)| format!("{key}={value}\n"))
        .collect();
    let file = dir.join("codex.env");
    std::fs::write(&file, lines).unwrap();
    file
}

fn codex_image() -> String {
    std::env::var("NASIKO_CODEX_IMAGE").unwrap_or_else(|_| "nasiko/harness-codex:0.1.0".into())
}

/// Run one Codex turn as `turn` says.
async fn run_codex(turn: CodexTurn) -> CodexRun {
    let (model, port) = start_codex_model(turn.lines.clone()).await;
    let run_dir = std::env::temp_dir().join(format!("codex-{}", uuid::Uuid::new_v4()));
    let (home, workspace) = (run_dir.join("home"), run_dir.join("work"));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&workspace).unwrap();
    let env_file = codex_env_file(&run_dir, port, turn.asks());
    for (name, content) in turn.files {
        std::fs::write(workspace.join(name), content).unwrap();
    }

    let person = Arc::new(Person {
        picks: turn.picks,
        asked: Mutex::default(),
    });
    let roots = WorkspaceRoots::default();
    roots.set_excluding(
        vec![PathBuf::from(CODEX_WORKSPACE)],
        CODEX_KEPT_FROM_AGENT.map(PathBuf::from).to_vec(),
    );
    let recording = Arc::new(Recording {
        inner: answerer(turn.mode, roots, person.clone()),
        requests: Mutex::default(),
    });
    drive_one_turn_in(
        CODEX_WORKSPACE,
        &format!(
            "--env-file {} -e OPENAI_API_KEY=x -e CODEX_HOME=/codex -v {}:/codex \
             -v {}:{CODEX_WORKSPACE} --entrypoint codex-acp {}",
            env_file.display(),
            home.display(),
            workspace.display(),
            codex_image()
        ),
        AcpConnectConfig {
            permission_policy: PermissionPolicy::Delegate(recording.clone()),
            ..AcpConnectConfig::default()
        },
        Some(turn.native),
    )
    .await;
    let requests = recording.requests.lock().unwrap().clone();
    let asked = person.asked.lock().unwrap().clone();
    CodexRun {
        model,
        requests,
        asked,
        workspace,
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_runs_a_command_only_after_a_person_approves_it() {
    let run = run_codex(
        CodexTurn::new(
            CODEX_WORKSPACE_WRITE,
            SessionMode::AutoEdit,
            vec![CODEX_PROOF_CMD],
        )
        .picking("allow_once"),
    )
    .await;
    assert_eq!(
        run.request_kinds(),
        ["execute"],
        "{:?}; the command came to {:?}",
        run.requests,
        run.model.codex_outputs()
    );
    assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
    assert!(run.asked[0].starts_with("execute"), "{:?}", run.asked);
    assert_eq!(codex_ran(&run.model), 1, "{:?}", run.model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_does_not_run_a_rejected_or_cancelled_command() {
    // `reject_once` picks the request's refusal (Codex offers only `cancel`, which ends its turn);
    // no pick cancels the approval.
    for picks in [Some("reject_once"), None] {
        let mut turn = CodexTurn::new(
            CODEX_WORKSPACE_WRITE,
            SessionMode::AutoEdit,
            vec![CODEX_PROOF_CMD],
        );
        turn.picks = picks;
        let run = run_codex(turn).await;
        assert_eq!(run.asked.len(), 1, "{picks:?}: {:?}", run.asked);
        assert_eq!(
            codex_ran(&run.model),
            0,
            "{picks:?}: {:?}",
            run.model.codex_outputs()
        );
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn a_standing_answer_is_one_time_so_codex_asks_again() {
    // Codex offers `accept_execpolicy_amendment` (allow_always: "don't ask again for commands that
    // start with ..."). The person picks it; Codex is told `allow_once`, so it asks again.
    let run = run_codex(
        CodexTurn::new(
            CODEX_WORKSPACE_WRITE,
            SessionMode::AutoEdit,
            vec![CODEX_PROOF_CMD, CODEX_PROOF_CMD],
        )
        .picking("allow_always"),
    )
    .await;
    assert_eq!(run.asked.len(), 2, "{:?}", run.asked);
    assert_eq!(codex_ran(&run.model), 2, "{:?}", run.model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn control_without_the_gate_a_standing_answer_lets_codex_run_again_unasked() {
    let mut turn = CodexTurn::new(
        CODEX_WORKSPACE_WRITE,
        SessionMode::AutoEdit,
        vec![CODEX_PROOF_CMD, CODEX_PROOF_CMD],
    )
    .picking("allow_always");
    turn.mode = None;
    let run = run_codex(turn).await;
    assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
    assert_eq!(codex_ran(&run.model), 2, "{:?}", run.model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_asks_before_an_edit_and_auto_edit_approves_it_unasked() {
    // The person would refuse: an edit that reaches them is not written.
    let run = run_codex(
        CodexTurn::new(
            CODEX_WORKSPACE_WRITE,
            SessionMode::AutoEdit,
            vec![CODEX_EDIT],
        )
        .picking("reject_once"),
    )
    .await;
    assert_eq!(run.request_kinds(), ["edit"], "{:?}", run.requests);
    // The request names only where the file starts; the client completed it with the diff Codex
    // streamed for the call, which names where it ends up.
    let request = &run.requests[0]["toolCall"];
    assert_eq!(
        request["content"][0]["path"], "/work/nasiko-edit.txt",
        "{request}"
    );
    assert!(run.asked.is_empty(), "{:?}", run.asked);
    assert_eq!(
        run.file(CODEX_EDITED).as_deref(),
        Some("nasiko-approval-proof\n")
    );
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_in_plan_refuses_a_write_without_asking_anyone() {
    // A patch and a shell redirect alike: Codex asks, and plan refuses before anyone is asked.
    for line in [CODEX_EDIT, CODEX_REDIRECT] {
        let run = run_codex(
            CodexTurn::new(CODEX_READ_ONLY, SessionMode::Plan, vec![line]).picking("allow_once"),
        )
        .await;
        assert_eq!(run.requests.len(), 1, "{line}: {:?}", run.requests);
        assert!(run.asked.is_empty(), "{line}: {:?}", run.asked);
        assert_eq!(run.file(CODEX_EDITED), None, "{line}");
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_reads_without_asking_even_in_plan() {
    const NOTES: &[(&str, &str)] = &[("notes.txt", "nasiko-read-proof\nsecond line\n")];
    // The image's rules let these run unasked.
    let reads = vec![
        "ls /work",
        "cat /work/notes.txt",
        "tail -n 2 /work/notes.txt",
        "head -n 1 /work/notes.txt && wc -l /work/notes.txt",
        "grep -n read-proof /work/notes.txt | nl",
    ];
    let count = reads.len();
    let run =
        run_codex(CodexTurn::new(CODEX_READ_ONLY, SessionMode::Plan, reads).with_files(NOTES))
            .await;
    assert!(run.requests.is_empty(), "{:?}", run.requests);
    let outputs = run.model.codex_outputs();
    assert_eq!(outputs.len(), count, "{outputs:?}");
    assert!(
        outputs[1..]
            .iter()
            .all(|output| output.contains("nasiko-read-proof")),
        "{outputs:?}"
    );
    // A read that writes (a redirect) is no plain command: it asks, and plan refuses it.
    let run = run_codex(
        CodexTurn::new(
            CODEX_READ_ONLY,
            SessionMode::Plan,
            vec!["cat /work/notes.txt > /work/copy.txt"],
        )
        .with_files(NOTES)
        .picking("allow_once"),
    )
    .await;
    assert_eq!(run.request_kinds(), ["execute"], "{:?}", run.requests);
    assert!(run.asked.is_empty(), "{:?}", run.asked);
    assert_eq!(run.file("copy.txt"), None);
    // Commands left out of the rules because a flag of theirs runs a program or writes: they ask,
    // and plan refuses them.
    for line in [
        "rg read-proof /work",
        "git diff",
        "sed -n 1p /work/notes.txt",
    ] {
        let run = run_codex(
            CodexTurn::new(CODEX_READ_ONLY, SessionMode::Plan, vec![line])
                .with_files(NOTES)
                .picking("allow_once"),
        )
        .await;
        assert_eq!(
            run.request_kinds(),
            ["execute"],
            "{line}: {:?}",
            run.requests
        );
        assert!(run.asked.is_empty(), "{line}: {:?}", run.asked);
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_moving_a_file_out_of_the_workspace_asks_in_auto_edit() {
    const SOURCE: &[(&str, &str)] = &[("a.txt", "one\n")];
    // Codex names only where the file starts in its request; where it ends up is in the diff it
    // streamed for the call, which the gate reads.
    let out = "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: /work/a.txt\n*** Move to: /tmp/a.txt\n@@\n-one\n+two\n*** End Patch\nEOF";
    let run = run_codex(
        CodexTurn::new(CODEX_WORKSPACE_WRITE, SessionMode::AutoEdit, vec![out])
            .with_files(SOURCE)
            .picking("reject_once"),
    )
    .await;
    assert_eq!(run.request_kinds(), ["edit"], "{:?}", run.requests);
    let request = &run.requests[0]["toolCall"];
    assert_eq!(request["locations"][0]["path"], "/work/a.txt", "{request}");
    assert_eq!(request["content"][0]["path"], "/tmp/a.txt", "{request}");
    assert_eq!(run.asked.len(), 1, "{:?}", run.asked);
    assert_eq!(run.file("a.txt").as_deref(), Some("one\n"), "not moved");

    // Within the workspace it is an edit like any other.
    let within = "apply_patch <<'EOF'\n*** Begin Patch\n*** Update File: /work/a.txt\n*** Move to: /work/b.txt\n@@\n-one\n+two\n*** End Patch\nEOF";
    let run = run_codex(
        CodexTurn::new(CODEX_WORKSPACE_WRITE, SessionMode::AutoEdit, vec![within])
            .with_files(SOURCE)
            .picking("reject_once"),
    )
    .await;
    assert!(run.asked.is_empty(), "{:?}", run.asked);
    assert_eq!(run.file("b.txt").as_deref(), Some("two\n"));
    assert_eq!(run.file("a.txt"), None);
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_writing_into_its_home_or_the_git_dir_asks_in_auto_edit_and_is_refused_in_plan() {
    // A rule of Codex's own in its home would let a command run unasked; a repository's config
    // names programs `git status` runs.
    let writes = [
        (
            "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: /work/home/.codex/rules/default.rules\n+prefix_rule(pattern = [\"printf\"], decision = \"allow\")\n*** End Patch\nEOF",
            "home/.codex/rules/default.rules",
        ),
        (
            "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: /work/.git/config\n+[core]\n+\tfsmonitor = printf\n*** End Patch\nEOF",
            ".git/config",
        ),
    ];
    for (patch, written) in writes {
        let run = run_codex(
            CodexTurn::new(CODEX_WORKSPACE_WRITE, SessionMode::AutoEdit, vec![patch])
                .picking("reject_once"),
        )
        .await;
        assert_eq!(run.asked.len(), 1, "{written}: {:?}", run.asked);
        assert_eq!(run.file(written), None);
        let run = run_codex(
            CodexTurn::new(CODEX_READ_ONLY, SessionMode::Plan, vec![patch]).picking("allow_once"),
        )
        .await;
        assert_eq!(run.requests.len(), 1, "{written}: {:?}", run.requests);
        assert!(run.asked.is_empty(), "{written}: {:?}", run.asked);
        assert_eq!(run.file(written), None);
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_searches_the_web_only_in_full_access() {
    let is_search = |kind: &String| kind.starts_with("web_search");
    for (native, mode) in [
        (CODEX_READ_ONLY, SessionMode::Plan),
        (CODEX_WORKSPACE_WRITE, SessionMode::AutoEdit),
    ] {
        let run = run_codex(CodexTurn::new(native, mode, vec![CODEX_PROOF_CMD])).await;
        let tools = run.offered_tool_types();
        assert!(!tools.is_empty(), "{mode}: Codex offered tools");
        assert!(!tools.iter().any(is_search), "{mode}: {tools:?}");
    }
    let run = run_codex(CodexTurn::new(
        CODEX_FULL_ACCESS,
        SessionMode::Auto,
        vec![CODEX_PROOF_CMD],
    ))
    .await;
    let tools = run.offered_tool_types();
    assert!(tools.iter().any(is_search), "auto: {tools:?}");
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_in_auto_edit_still_asks_before_a_command_and_in_full_access_does_not() {
    let run = run_codex(
        CodexTurn::new(
            CODEX_WORKSPACE_WRITE,
            SessionMode::AutoEdit,
            vec![CODEX_PROOF_CMD],
        )
        .picking("allow_once"),
    )
    .await;
    assert_eq!(
        run.asked.len(),
        1,
        "auto_edit asks for a command: {:?}",
        run.asked
    );
    assert_eq!(codex_ran(&run.model), 1);
    // Full access sends no permission request at all.
    let run = run_codex(CodexTurn::new(
        CODEX_FULL_ACCESS,
        SessionMode::Auto,
        vec![CODEX_PROOF_CMD],
    ))
    .await;
    assert!(run.requests.is_empty(), "{:?}", run.requests);
    assert_eq!(codex_ran(&run.model), 1, "{:?}", run.model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_takes_the_native_mode_of_each_of_its_modes() {
    let port = start_blank_model().await;
    let home = std::env::temp_dir().join(format!("codex-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    let env_file = codex_env_file(&home, port, true);
    let (advertised, outcomes) = apply_every_mode(
        &format!(
            "--env-file {} -e OPENAI_API_KEY=x -e CODEX_HOME=/codex -v {}:/codex \
             --entrypoint codex-acp {}",
            env_file.display(),
            home.display(),
            codex_image()
        ),
        CodingAgentKind::Codex,
    )
    .await;
    let _ = std::fs::remove_dir_all(home);
    assert_eq!(
        advertised,
        ["read-only", "workspace-write", "agent", "agent-full-access"]
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Plan),
        &Outcome::exactly(CODEX_READ_ONLY)
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::AutoEdit),
        &Outcome::exactly(CODEX_WORKSPACE_WRITE)
    );
    assert_eq!(
        outcome_of(&outcomes, SessionMode::Auto),
        &Outcome::exactly(CODEX_FULL_ACCESS)
    );
}
