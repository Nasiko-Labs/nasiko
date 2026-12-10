//! A durable agent the chat orchestrator called as a tool (a routed turn, no `agent_id`) whose
//! pod dies mid-reply: the orchestrator's A2A client asks the agent for the task with `GetTask`
//! and hands the settled result to the model as the tool's result, with the turn's flow kept
//! `running` while it waits. Any other agent's cut reply still reaches the model as a failed call.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test routed_recovery -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};

use axum::{Router, extract::State, routing::post};
use futures::StreamExt;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::Notify;
use uuid::Uuid;

const AGENT_NAME: &str = "routed-brief-agent";
const AGENT_TASK_ID: &str = "agent-task-1";
const RECOVERED_TEXT: &str = "the recovered brief";
/// The longest any one step of a test may take: a hang fails fast instead of holding the infra.
const STEP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `step`, failing the test if it takes longer than [`STEP_TIMEOUT`].
async fn bounded<T>(what: &str, step: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(STEP_TIMEOUT, step)
        .await
        .unwrap_or_else(|_| panic!("timed out: {what}"))
}

/// An agent whose reply breaks off after one working frame, and whose `GetTask` signals `held`,
/// waits for `release`, then answers with the finished task.
#[derive(Clone, Default)]
struct StubAgent {
    streams: Arc<Mutex<u32>>,
    get_tasks: Arc<Mutex<u32>>,
    held: Arc<Notify>,
    release: Arc<Notify>,
}

fn working_frame() -> String {
    let event = json!({"jsonrpc": "2.0", "id": "1", "result": {"statusUpdate": {
        "taskId": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": "TASK_STATE_WORKING"}}}});
    format!("data: {event}\n\n")
}

fn completed_task() -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {
        "id": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": "TASK_STATE_COMPLETED"},
        "artifacts": [{"artifactId": "a", "parts": [{"text": RECOVERED_TEXT}]}]}}})
}

async fn answer(
    State(agent): State<StubAgent>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    if req["method"] == "GetTask" {
        *agent.get_tasks.lock().unwrap() += 1;
        agent.held.notify_one();
        // Bounded so a test that never releases cannot hang the stub.
        let _ = tokio::time::timeout(STEP_TIMEOUT, agent.release.notified()).await;
        return axum::response::IntoResponse::into_response(axum::Json(completed_task()));
    }
    *agent.streams.lock().unwrap() += 1;
    // The pause lets the first frame reach the client before the stream breaks.
    let cut = futures::stream::once(async {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        Err(std::io::Error::other("pod died"))
    });
    let frames =
        futures::stream::once(async { Ok(bytes::Bytes::from(working_frame())) }).chain(cut);
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(frames))
        .unwrap()
}

async fn start_stub_agent() -> (String, StubAgent) {
    let agent = StubAgent::default();
    let app = Router::new()
        .route("/", post(answer))
        .with_state(agent.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, agent)
}

/// One streamed OpenAI chunk carrying a complete tool call.
fn tool_call_chunk(tool_name: &str) -> String {
    let arguments = json!({ "message": "write the brief" }).to_string();
    let chunk = json!({ "id": "c1", "object": "chat.completion.chunk", "created": 0, "model": "gpt-4o", "choices": [{ "index": 0, "delta": { "role": "assistant", "tool_calls": [{
        "index": 0, "id": "call_1", "type": "function",
        "function": { "name": tool_name, "arguments": arguments }
    }]}, "finish_reason": "tool_calls" }]});
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

fn text_reply(text: &str) -> String {
    json!({ "id": "c2", "object": "chat.completion", "created": 0, "model": "gpt-4o",
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": text },
            "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 } })
    .to_string()
}

fn text_chunk(text: &str) -> String {
    let chunk = json!({ "id": "c2", "object": "chat.completion.chunk", "created": 0, "model": "gpt-4o", "choices": [{ "index": 0, "delta": { "role": "assistant", "content": text }, "finish_reason": "stop" }] });
    format!("data: {chunk}\n\ndata: [DONE]\n\n")
}

/// A model that calls the agent once, then answers `final_text` only when the tool result it
/// was handed matches `tool_result`.
async fn start_model(
    tool_result: &str,
    final_text: &str,
) -> (mockito::ServerGuard, [mockito::Mock; 2]) {
    let mut llm = mockito::Server::new_async().await;
    llm.mock("POST", "/v1/chat/completions")
        .with_status(200)
        .with_header("content-type", "text/event-stream")
        .with_body(tool_call_chunk(&nasiko_react_agent::A2aTool::tool_name(
            AGENT_NAME,
        )))
        .expect(1)
        .create_async()
        .await;
    // The answer may be asked for streamed or not; either way it must carry the tool result.
    let carrying_result = |stream: bool| {
        mockito::Matcher::AllOf(vec![
            mockito::Matcher::Regex(tool_result.to_string()),
            mockito::Matcher::PartialJson(json!({ "stream": stream })),
        ])
    };
    let streamed = llm
        .mock("POST", "/v1/chat/completions")
        .match_body(carrying_result(true))
        .with_status(200)
        .with_header("content-type", "text/event-stream")
        .with_body(text_chunk(final_text))
        .create_async()
        .await;
    let whole = llm
        .mock("POST", "/v1/chat/completions")
        .match_body(carrying_result(false))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(text_reply(final_text))
        .create_async()
        .await;
    // SAFETY: tests here run serially (`#[serial]`), so no other thread reads the environment.
    unsafe {
        // The router treats a bare origin as the API root and appends `/v1` itself.
        std::env::set_var("OPENAI_BASE_URL", format!("{}/v1", llm.url()));
        std::env::set_var("OPENAI_API_KEY", "test-key-routed-recovery");
    }
    (llm, [streamed, whole])
}

/// Whether the model was asked for its answer with the expected tool result, either way.
async fn answered(mocks: &[mockito::Mock; 2]) -> bool {
    mocks[0].matched_async().await || mocks[1].matched_async().await
}

async fn init_admin(server: &common::TestServer) -> Uuid {
    let v = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    Uuid::parse_str(v["user_id"].as_str().unwrap()).unwrap()
}

async fn seed_agent(server: &common::TestServer, owner: Uuid, url: &str, state_mode: &str) {
    let capabilities = json!({"streaming": true, "extensions": [{
        "uri": "urn:nasiko:a2a:resumable-tasks:v1", "required": false}]});
    sqlx::query(
        "INSERT INTO agents (name, owner_id, image, status, url, state_mode, capabilities) \
         VALUES ($1, $2, 'x:1.0.0', 'running', $3, $4, $5)",
    )
    .bind(AGENT_NAME)
    .bind(owner)
    .bind(url)
    .bind(state_mode)
    .bind(capabilities)
    .execute(&server.db)
    .await
    .unwrap();
}

/// Sends a routed turn (no `agent_id`) and returns the whole SSE body.
fn routed_turn(
    server: &common::TestServer,
    owner: Uuid,
    context_id: &str,
) -> impl std::future::Future<Output = String> + use<> {
    let request = common::as_superuser(
        server.client.post(server.url("/api/orchestrator/a2a")),
        &owner.to_string(),
        "admin",
    )
    .json(&json!({
        "jsonrpc": "2.0", "method": "message/stream", "id": "1",
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "contextId": context_id,
                "role": "ROLE_USER",
                "parts": [{ "text": "write me a brief" }]
            },
            "metadata": { "agent_id": "orchestrator" }
        }
    }));
    async move {
        let response = request.timeout(STEP_TIMEOUT).send().await.unwrap();
        response.text().await.unwrap()
    }
}

async fn flow_status(server: &common::TestServer, context_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM flows WHERE metadata->>'context_id' = $1")
        .bind(context_id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

#[tokio::test]
#[serial]
async fn a_durable_agents_cut_reply_reaches_the_model_as_its_settled_task() {
    let (_llm, model) = start_model(RECOVERED_TEXT, "here is your brief").await;
    let server = common::TestServer::start().await;
    let owner = init_admin(&server).await;
    let (url, stub) = start_stub_agent().await;
    seed_agent(&server, owner, &url, "durable").await;
    let context_id = Uuid::new_v4().to_string();

    let turn = tokio::spawn(routed_turn(&server, owner, &context_id));
    bounded("the recovery's GetTask", stub.held.notified()).await;
    let while_recovering = bounded("flow status", flow_status(&server, &context_id)).await;
    stub.release.notify_one();
    let body = bounded("the routed turn", turn).await.unwrap();

    assert_eq!(while_recovering, "running", "{body}");
    assert!(answered(&model).await, "{body}");
    assert!(body.contains("here is your brief"), "{body}");
    assert!(body.contains(nasiko_react_agent::RECOVERY_NOTICE), "{body}");
    assert_eq!(flow_status(&server, &context_id).await, "completed");
    assert_eq!(
        *stub.streams.lock().unwrap(),
        1,
        "the call is never re-sent"
    );
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_non_durable_agents_cut_reply_still_reaches_the_model_as_a_failed_call() {
    let (_llm, model) = start_model("network error", "the agent failed").await;
    let server = common::TestServer::start().await;
    let owner = init_admin(&server).await;
    let (url, stub) = start_stub_agent().await;
    seed_agent(&server, owner, &url, "memory").await;
    let context_id = Uuid::new_v4().to_string();

    let body = bounded("the routed turn", routed_turn(&server, owner, &context_id)).await;

    assert!(body.contains("the agent failed"), "{body}");
    assert!(answered(&model).await, "{body}");
    assert!(
        !body.contains(nasiko_react_agent::RECOVERY_NOTICE),
        "{body}"
    );
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0, "no GetTask: {body}");
    server.cleanup().await;
}
