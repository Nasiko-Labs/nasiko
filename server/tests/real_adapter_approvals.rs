//! Approval enforcement against a real coding-agent adapter, not a fake: the harness image's own
//! OpenCode runs `opencode acp`, its model is a scripted OpenAI-compatible server on this host that
//! asks it to run a shell command, and Nasiko's [`ModeGate`] answers its permission requests. What
//! OpenCode then did is read from the tool result it sends the model next, so the test sees whether
//! the command actually ran.
//!
//! Needs Docker and the OpenCode harness image (`NASIKO_OPENCODE_IMAGE`, default
//! `opencode-agent2:acp`); ignored by default:
//!   cargo test -p nasiko-server --test real_adapter_approvals -- --ignored --test-threads=1

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use nasiko_acp_client::sdk::schema::v1::SelectedPermissionOutcome;
use nasiko_acp_client::{
    AcpConnectConfig, NewSessionParams, PermissionDelegate, PermissionPolicy,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse, TurnEvent,
    connect_local,
};
use nasiko_server::coding::modes::gate::{AskPerson, AskReason, GateSpec, ModeGate};
use nasiko_server::coding::modes::scope::WorkspaceRoots;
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
    /// For Codex: the calls to make, one per round, instead of `CODEX_PROOF_CMD`.
    codex_calls: Vec<CodexCall>,
}

/// One shell call the scripted model asks Codex to make, sandboxed or asking to escalate.
#[derive(Clone)]
struct CodexCall {
    line: &'static str,
    escalate: bool,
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
            Some(id) => {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_owned()))
            }
            None => RequestPermissionOutcome::Cancelled,
        })
    }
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

// -------------------------------------------------------------------------------------------
// Codex (`codex-acp` 0.16.0) under the ask posture Nasiko gives it, its model a scripted
// Responses-API server. Needs `NASIKO_CODEX_IMAGE` (default `codex-agent:acp`).
// -------------------------------------------------------------------------------------------

/// A command Codex cannot treat as read-only (a redirect), so its own policy must ask.
const CODEX_PROOF_CMD: &str =
    "printf nasiko-approval-proof > /tmp/nasiko-proof && cat /tmp/nasiko-proof";

/// Codex's shell tool, whichever of its names this Codex offers, called to run `line`.
fn codex_tool_call(tools: &[String], line: &str, n: usize) -> Value {
    let (name, arguments) = if tools.iter().any(|t| t == "shell") {
        ("shell", json!({ "command": ["bash", "-lc", line] }))
    } else if tools.iter().any(|t| t == "exec_command") {
        ("exec_command", json!({ "cmd": line }))
    } else {
        ("shell_command", json!({ "command": line }))
    };
    json!({ "type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
            "name": name, "arguments": arguments.to_string() })
}

/// `exec_command` running `call.line`, asking to run it outside the sandbox when `call.escalate`.
fn codex_exec_call(call: &CodexCall, n: usize) -> Value {
    let mut arguments = json!({ "cmd": call.line });
    if call.escalate {
        arguments["sandbox_permissions"] = json!("require_escalated");
        arguments["justification"] = json!("Write the file the user asked for");
    }
    json!({ "type": "function_call", "id": format!("fc_{n}"), "call_id": format!("call_{n}"),
            "name": "exec_command", "arguments": arguments.to_string() })
}

async fn responses(State(model): State<Model>, Json(body): Json<Value>) -> Response {
    model.seen.lock().unwrap().push(body.clone());
    let tools: Vec<String> = body["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    let outputs = body["input"].as_array().map_or(0, |items| {
        items
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .count()
    });
    let item = if !tools.is_empty() && !model.codex_calls.is_empty() {
        match model.codex_calls.get(outputs) {
            Some(call) => codex_exec_call(call, outputs),
            None => json!({ "type": "message", "role": "assistant", "id": "msg_1",
                            "content": [{ "type": "output_text", "text": "done" }] }),
        }
    } else if !tools.is_empty() && outputs < model.runs {
        codex_tool_call(&tools, CODEX_PROOF_CMD, outputs)
    } else {
        json!({ "type": "message", "role": "assistant", "id": "msg_1",
                "content": [{ "type": "output_text", "text": "done" }] })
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

async fn run_codex(
    mode: Option<SessionMode>,
    picks: Option<&'static str>,
    runs: usize,
) -> (Model, Vec<String>) {
    let posture = CodexPosture {
        approval: "untrusted",
        sandbox: "workspace-write",
    };
    run_codex_with(mode, picks, runs, posture, Vec::new()).await
}

/// Codex's approval policy and sandbox, as `-c` flags or `config.toml` would set them.
struct CodexPosture {
    approval: &'static str,
    sandbox: &'static str,
}

/// [`run_codex`] with Codex started under `posture`, its model making `calls` in turn when given.
async fn run_codex_with(
    mode: Option<SessionMode>,
    picks: Option<&'static str>,
    runs: usize,
    posture: CodexPosture,
    calls: Vec<CodexCall>,
) -> (Model, Vec<String>) {
    let image = std::env::var("NASIKO_CODEX_IMAGE").unwrap_or_else(|_| "codex-agent:acp".into());
    let model = Model {
        runs,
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

    // The provider as Nasiko's Codex profile writes it, and the ask posture's settings
    // (`codex_hitl_args`: untrusted approvals, workspace-write sandbox, no web search).
    let home = std::env::temp_dir().join(format!("codex-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"mock\"\nmodel = \"m\"\napproval_policy = \"{}\"\n\
             sandbox_mode = \"{}\"\nweb_search = \"disabled\"\n\n\
             [model_providers.mock]\nname = \"Mock\"\n\
             base_url = \"http://host.docker.internal:{port}/v1\"\n\
             env_key = \"OPENAI_API_KEY\"\nwire_api = \"responses\"\n",
            posture.approval, posture.sandbox
        ),
    )
    .unwrap();

    let person = Arc::new(Person {
        picks,
        asked: Mutex::default(),
    });
    let roots = WorkspaceRoots::default();
    roots.set(vec![PathBuf::from("/tmp")]);
    let answerer = answerer(mode, roots, person.clone());
    drive_one_turn(
        &format!(
            "-e OPENAI_API_KEY=x -e CODEX_HOME=/codex -v {}:/codex --entrypoint codex-acp {image}",
            home.display()
        ),
        AcpConnectConfig {
            permission_policy: PermissionPolicy::Delegate(answerer),
            ..AcpConnectConfig::default()
        },
        None,
    )
    .await;
    let _ = std::fs::remove_dir_all(home);
    let asked = person.asked.lock().unwrap().clone();
    (model, asked)
}

fn codex_ran(model: &Model) -> usize {
    model
        .codex_outputs()
        .iter()
        .filter(|output| output.contains(PROOF) && !output.contains("printf"))
        .count()
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_runs_a_command_only_after_a_person_approves_it() {
    let (model, asked) = run_codex(Some(SessionMode::Ask), Some("approved"), 1).await;
    assert_eq!(asked.len(), 1, "Codex asked once: {asked:?}");
    assert!(asked.iter().all(|a| a.starts_with("execute")), "{asked:?}");
    assert_eq!(codex_ran(&model), 1, "{:?}", model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_does_not_run_a_rejected_or_cancelled_command() {
    // `abort` rejects; `approved-for-session` is an option this request never offered, which
    // Codex itself reads as `abort`; `None` is a cancelled approval.
    for picks in [Some("abort"), Some("approved-for-session"), None] {
        let (model, asked) = run_codex(Some(SessionMode::Ask), picks, 1).await;
        assert!(!asked.is_empty(), "{picks:?}");
        assert_eq!(
            codex_ran(&model),
            0,
            "{picks:?}: {:?}",
            model.codex_outputs()
        );
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_in_plan_is_refused_without_anyone_being_asked() {
    let (model, asked) = run_codex(Some(SessionMode::Plan), Some("approved"), 1).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert_eq!(codex_ran(&model), 0, "{:?}", model.codex_outputs());
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn a_standing_answer_is_one_time_so_codex_asks_again() {
    // For this command Codex 0.167 offers `approved`, `approved-execpolicy-amendment` (allow_always:
    // "remember this command pattern") and `abort`. The person picks the standing one; Codex is
    // told `approved`, so it asks again for the same command.
    let (model, asked) = run_codex(
        Some(SessionMode::Ask),
        Some("approved-execpolicy-amendment"),
        2,
    )
    .await;
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(codex_ran(&model), 2, "{:?}", model.codex_outputs());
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

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn control_without_the_gate_a_standing_answer_lets_codex_run_again_unasked() {
    let (model, asked) = run_codex(None, Some("approved-execpolicy-amendment"), 2).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(codex_ran(&model), 2, "{:?}", model.codex_outputs());
}

// -------------------------------------------------------------------------------------------
// Claude Code (`claude-code-acp` 0.16.2), offered Nasiko's file and terminal methods as a harness
// session offers them, so its commands reach Nasiko's client methods (and the approval ledger).
// Its model is a scripted Anthropic Messages server. Needs `NASIKO_CLAUDE_IMAGE` (default
// `claude-code:acp`).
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
                    "partial_json": if let Some(path) = model.writes {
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

/// Run one prompt through the real Claude Code adapter in `mode`; returns the commands Nasiko's
/// client methods let into the sandbox and who was asked what.
async fn run_claude(
    mode: SessionMode,
    picks: Option<&'static str>,
    runs: usize,
) -> (Vec<String>, Vec<String>) {
    let run = run_claude_with(mode, picks, runs, None, None).await;
    (run.started, run.asked)
}

/// What one Claude Code run did through Nasiko.
struct ClaudeRun {
    started: Vec<String>,
    written: Vec<String>,
    asked: Vec<String>,
    /// What Claude Code told the model each tool call came to.
    results: Vec<String>,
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
             -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 --entrypoint claude-code-acp {image}"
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
    ClaudeRun {
        started,
        written,
        asked,
        results,
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_runs_a_command_through_nasiko_only_after_a_person_approves_it() {
    let (started, asked) = run_claude(SessionMode::Ask, Some("allow"), 1).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("execute"), "{asked:?}");
    assert_eq!(started, [CLAUDE_PROOF_CMD]);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_does_not_run_a_rejected_or_cancelled_command() {
    for picks in [Some("reject"), None] {
        let (started, asked) = run_claude(SessionMode::Ask, picks, 1).await;
        assert_eq!(asked.len(), 1, "{picks:?}: {asked:?}");
        assert!(started.is_empty(), "{picks:?}: {started:?}");
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_plan_is_refused_without_anyone_being_asked() {
    let (started, asked) = run_claude(SessionMode::Plan, Some("allow"), 1).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert!(started.is_empty(), "{started:?}");
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn an_always_answer_is_one_time_so_claude_code_asks_again() {
    let (started, asked) = run_claude(SessionMode::Ask, Some("allow_always"), 2).await;
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(started.len(), 2, "{started:?}");
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_left_in_a_mode_that_never_asks_still_cannot_write_unapproved() {
    // In its own `acceptEdits` mode Claude Code writes without asking. The session is in `ask`,
    // so Nasiko's client methods refuse the write: nothing reaches the sandbox.
    let run = run_claude_with(
        SessionMode::Ask,
        Some("allow"),
        1,
        Some("acceptEdits"),
        Some(IN_WORKSPACE),
    )
    .await;
    assert!(
        run.asked.is_empty(),
        "Claude Code did not ask: {:?}",
        run.asked
    );
    assert!(run.written.is_empty(), "{:?}", run.written);
    // Its write did reach Nasiko, and was refused for want of an approval.
    assert_eq!(run.results.len(), 1, "{:?}", run.results);
    assert!(
        run.results[0].contains("needs a person's approval"),
        "{:?}",
        run.results
    );
    // The same write approved by a person, in Claude Code's asking mode, goes through.
    let approved =
        run_claude_with(SessionMode::Ask, Some("allow"), 1, None, Some(IN_WORKSPACE)).await;
    assert_eq!(approved.asked.len(), 1, "{:?}", approved.asked);
    assert_eq!(approved.written, [IN_WORKSPACE]);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_accept_edits_writes_the_workspace_and_is_refused_outside_it() {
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
    assert_eq!(inside.written, [IN_WORKSPACE]);
    // Outside it `acceptEdits` does not ask either, so nobody is offered the approval auto_edit
    // wants there: Nasiko's client methods refuse the write, and nothing reaches the sandbox.
    let outside = run_claude_with(
        SessionMode::AutoEdit,
        Some("allow"),
        1,
        Some("acceptEdits"),
        Some(OUTSIDE_WORKSPACE),
    )
    .await;
    assert!(outside.asked.is_empty(), "{:?}", outside.asked);
    assert!(outside.written.is_empty(), "{:?}", outside.written);
    assert_eq!(outside.results.len(), 1, "{:?}", outside.results);
    assert!(
        outside.results[0].contains("needs a person's approval"),
        "{:?}",
        outside.results
    );
}

// ---------------------------------------------------------------------------------------------
// Mode mapping on the real adapters: each Nasiko mode applied through the catalog's seeded
// `mode_map` (`migrations/0128_session_modes.sql`) by the same `apply_session_mode` a turn uses,
// and where each adapter actually ends up.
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

/// Open a session on the adapter `docker_args` starts, then apply every Nasiko mode in turn with
/// `map`; the modes the adapter advertised, and each mode's outcome.
async fn apply_every_mode(
    docker_args: &str,
    map: Value,
) -> (Vec<String>, Vec<(SessionMode, Outcome)>) {
    use nasiko_server::coding::modes::apply::{Wanted, apply_session_mode};
    use nasiko_server::coding::modes::mapping::ModeMap;

    let map = ModeMap::from_json(&map).expect("the seeded map reads");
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
    for mode in SessionMode::ALL {
        let wanted = Wanted {
            effective: mode,
            requested: None,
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
async fn claude_code_takes_the_native_mode_the_catalog_maps_each_nasiko_mode_to() {
    let image = std::env::var("NASIKO_CLAUDE_IMAGE").unwrap_or_else(|_| "claude-code:acp".into());
    let port = start_blank_model().await;
    let (advertised, outcomes) = apply_every_mode(
        &format!(
            "-e ANTHROPIC_BASE_URL=http://host.docker.internal:{port} -e ANTHROPIC_API_KEY=x \
             -e CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 --entrypoint claude-code-acp {image}"
        ),
        json!({ "plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "bypassPermissions" }),
    )
    .await;
    for id in ["plan", "default", "acceptEdits"] {
        assert!(advertised.contains(&id.to_owned()), "{advertised:?}");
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
    // auto: `bypassPermissions` where the image advertises it (a non-root user), else the agent is
    // left in a stricter mode, which the warning says.
    let auto = outcome_of(&outcomes, SessionMode::Auto);
    if advertised.contains(&"bypassPermissions".to_owned()) {
        assert_eq!(auto, &Outcome::exactly("bypassPermissions"), "{outcomes:?}");
    } else {
        assert!(auto.warning.is_some(), "{outcomes:?}");
    }
}

#[tokio::test]
#[ignore = "needs Docker and the OpenCode harness image"]
async fn opencode_takes_the_native_mode_the_catalog_maps_each_nasiko_mode_to() {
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
        json!({ "plan": "plan", "ask": "build", "auto_edit": "auto-edit", "auto": "build" }),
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
    for mode in [SessionMode::Ask, SessionMode::Auto] {
        assert_eq!(
            outcome_of(&outcomes, mode),
            &Outcome::exactly("build"),
            "{mode}"
        );
    }
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_is_never_switched_and_every_mode_still_runs_under_the_gate() {
    let image = std::env::var("NASIKO_CODEX_IMAGE").unwrap_or_else(|_| "codex-agent:acp".into());
    let port = start_blank_model().await;
    let home = std::env::temp_dir().join(format!("codex-home-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"mock\"\nmodel = \"m\"\napproval_policy = \"untrusted\"\n\
             sandbox_mode = \"workspace-write\"\nweb_search = \"disabled\"\n\n\
             [model_providers.mock]\nname = \"Mock\"\n\
             base_url = \"http://host.docker.internal:{port}/v1\"\n\
             env_key = \"OPENAI_API_KEY\"\nwire_api = \"responses\"\n"
        ),
    )
    .unwrap();
    let (advertised, outcomes) = apply_every_mode(
        &format!(
            "-e OPENAI_API_KEY=x -e CODEX_HOME=/codex -v {}:/codex --entrypoint codex-acp {image}",
            home.display()
        ),
        json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }),
    )
    .await;
    let _ = std::fs::remove_dir_all(home);
    // Codex's presets each carry an approval policy that would loosen the ask posture, so Nasiko
    // switches to none of them: the posture's own flags and the gate hold every mode.
    for (mode, outcome) in &outcomes {
        assert_eq!(
            outcome.warning, None,
            "{mode}: {outcome:?} (advertised {advertised:?})"
        );
    }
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
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_in_auto_edit_still_asks_before_a_command_and_in_auto_does_not() {
    let (model, asked) = run_codex(Some(SessionMode::AutoEdit), Some("approved"), 1).await;
    assert_eq!(asked.len(), 1, "auto_edit asks for a command: {asked:?}");
    assert_eq!(codex_ran(&model), 1);
    let (model, asked) = run_codex(Some(SessionMode::Auto), None, 1).await;
    assert!(asked.is_empty(), "auto asks for nothing: {asked:?}");
    assert_eq!(codex_ran(&model), 1);
}

#[tokio::test]
#[ignore = "needs Docker and the Claude Code harness image"]
async fn claude_code_in_auto_edit_still_asks_before_a_command_and_in_auto_does_not() {
    // In `acceptEdits`, the mode auto_edit maps it to, Claude Code still asks before a command.
    let run = run_claude_with(
        SessionMode::AutoEdit,
        Some("allow"),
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
    assert_eq!(run.started.len(), 1, "{:?}", run.started);
    let (started, asked) = run_claude(SessionMode::Auto, None, 1).await;
    assert!(asked.is_empty(), "auto asks for nothing: {asked:?}");
    assert_eq!(started.len(), 1, "{started:?}");
}

// ---------------------------------------------------------------------------------------------
// TECH-2026-019 §4's Codex mapping on the real adapter, ahead of adopting it: `ask` as a read-only
// sandbox with on-request approvals, `auto_edit` as a workspace-write sandbox with on-request
// approvals. What they assert, who is asked, holds whether or not Codex's own sandbox can start
// (it needs `bwrap` and unprivileged user namespaces, which Docker's default seccomp profile and
// Kubernetes' RuntimeDefault refuse); `NASIKO_HARNESS_DOCKER_ARGS` runs them under another profile.
// ---------------------------------------------------------------------------------------------

const CODEX_EDIT: &str = "apply_patch <<'EOF'\n*** Begin Patch\n*** Add File: /tmp/nasiko-edit.txt\n+nasiko-approval-proof\n*** End Patch\nEOF";
const CODEX_REDIRECT: &str = "printf nasiko-approval-proof > /tmp/nasiko-edit.txt";
const CODEX_READ_BACK: &str = "cat /tmp/nasiko-edit.txt";

/// One Codex turn under `posture` and the `mode` gate (a person who approves), its model making
/// `first` and then reading the file back; who was asked what, and what Codex returned.
async fn codex_turn(
    mode: SessionMode,
    posture: CodexPosture,
    first: CodexCall,
) -> (Vec<String>, Vec<String>) {
    let read_back = CodexCall {
        line: CODEX_READ_BACK,
        escalate: false,
    };
    let (model, asked) = run_codex_with(
        Some(mode),
        Some("approved"),
        0,
        posture,
        vec![first, read_back],
    )
    .await;
    (asked, model.codex_outputs())
}

const READ_ONLY_ON_REQUEST: fn() -> CodexPosture = || CodexPosture {
    approval: "on-request",
    sandbox: "read-only",
};
const WORKSPACE_WRITE_ON_REQUEST: fn() -> CodexPosture = || CodexPosture {
    approval: "on-request",
    sandbox: "workspace-write",
};

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_read_only_on_request_asks_before_an_edit_and_an_escalated_command() {
    // An edit through Codex's patch tool is put to a person, and applied once approved.
    let edit = CodexCall {
        line: CODEX_EDIT,
        escalate: false,
    };
    let (asked, outputs) = codex_turn(SessionMode::Ask, READ_ONLY_ON_REQUEST(), edit).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("edit"), "{asked:?}");
    assert!(outputs[0].contains("Success. Updated"), "{outputs:?}");
    // A command asking to leave the sandbox is put to a person, and runs once approved.
    let escalated = CodexCall {
        line: CODEX_REDIRECT,
        escalate: true,
    };
    let (asked, outputs) = codex_turn(SessionMode::Ask, READ_ONLY_ON_REQUEST(), escalated).await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert!(asked[0].starts_with("execute"), "{asked:?}");
    assert!(outputs[0].contains("exited with code 0"), "{outputs:?}");
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_read_only_on_request_never_asks_for_a_sandboxed_write() {
    // A write the model does not ask to escalate is never put to a person: the sandbox refuses it
    // (or, where the sandbox cannot start, it fails), so `ask` relies on the model escalating.
    let write = CodexCall {
        line: CODEX_REDIRECT,
        escalate: false,
    };
    let (asked, outputs) = codex_turn(SessionMode::Ask, READ_ONLY_ON_REQUEST(), write).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert!(!outputs[0].contains("exited with code 0"), "{outputs:?}");
}

#[tokio::test]
#[ignore = "needs Docker and the Codex harness image"]
async fn codex_workspace_write_on_request_runs_a_command_without_asking() {
    // A workspace edit is applied without asking, as Nasiko's `auto_edit` wants.
    let edit = CodexCall {
        line: CODEX_EDIT,
        escalate: false,
    };
    let (asked, outputs) =
        codex_turn(SessionMode::AutoEdit, WORKSPACE_WRITE_ON_REQUEST(), edit).await;
    assert!(asked.is_empty(), "{asked:?}");
    assert!(outputs[0].contains("Success. Updated"), "{outputs:?}");
    // A command is not put to a person either, which `auto_edit` requires: this posture does not
    // implement it.
    let command = CodexCall {
        line: CODEX_PROOF_CMD,
        escalate: false,
    };
    let (asked, _) = codex_turn(SessionMode::AutoEdit, WORKSPACE_WRITE_ON_REQUEST(), command).await;
    assert!(asked.is_empty(), "{asked:?}");
}
