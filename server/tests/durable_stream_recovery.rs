//! A durable agent whose pod dies mid-reply finishes the turn in the same SSE response: the relay
//! asks the agent for the task with `GetTask` and replays the settled result.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test durable_stream_recovery -- --test-threads=1

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::{Router, extract::State, routing::post};
use futures::StreamExt;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::Notify;
use uuid::Uuid;

const AGENT_TASK_ID: &str = "agent-task-1";
const CUT_ERROR: &str = "connection to the agent was lost";
const RECOVERY_NOTICE: &str = "collecting its reply";
const CLEAN_CLOSE_ERROR: &str = "ended its reply before it finished";

/// What the stub answers to one `GetTask`.
enum Answer {
    Rpc(Value),
    Status(u16),
    /// Signals `held`, waits for `release`, then answers.
    Hold(Value),
}

#[derive(Clone, Default)]
struct StubAgent {
    streams: Arc<Mutex<u32>>,
    get_tasks: Arc<Mutex<u32>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    held: Arc<Notify>,
    release: Arc<Notify>,
    /// The reply stream ends cleanly after its first frame instead of breaking.
    clean_close: Arc<Mutex<bool>>,
    /// The reply stream signals `streamed` after its first frame and ends only once `cut` is
    /// signalled.
    hold_cut: Arc<Mutex<bool>>,
    streamed: Arc<Notify>,
    cut: Arc<Notify>,
    /// The reply opens with the 1.0 `result.task` frame a2a-sdk sends first, as agents in
    /// production do, before the working status update.
    task_frame_first: Arc<Mutex<bool>>,
    /// The reply breaks before its first frame, as a pod killed the moment it took the message.
    no_frames: Arc<Mutex<bool>>,
}

fn working_frame() -> String {
    let event = json!({"jsonrpc": "2.0", "id": "1", "result": {"statusUpdate": {
        "taskId": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": "TASK_STATE_WORKING"}}}});
    format!("data: {event}\n\n")
}

/// The 1.0 `result.task` frame an a2a-sdk agent opens its reply with.
fn task_frame() -> String {
    format!("data: {}\n\n", working())
}

fn task_reply(state: &str, status_message: Value, artifacts: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {
        "id": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": state, "message": status_message},
        "artifacts": artifacts}}})
}

fn working() -> Value {
    task_reply("TASK_STATE_WORKING", Value::Null, json!([]))
}

fn completed(text: &str) -> Value {
    task_reply(
        "TASK_STATE_COMPLETED",
        Value::Null,
        json!([{"artifactId": "a", "parts": [{"text": text}]}]),
    )
}

async fn answer(
    State(agent): State<StubAgent>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    if req["method"] != "GetTask" {
        *agent.streams.lock().unwrap() += 1;
        let clean_close = *agent.clean_close.lock().unwrap();
        let hold_cut = *agent.hold_cut.lock().unwrap();
        let first = if *agent.task_frame_first.lock().unwrap() {
            format!("{}{}", task_frame(), working_frame())
        } else {
            working_frame()
        };
        // The pause lets the first frame reach the relay before the stream ends.
        let ended = futures::stream::once(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            if hold_cut {
                agent.streamed.notify_one();
                agent.cut.notified().await;
            }
            (!clean_close).then(|| Err(std::io::Error::other("pod died")))
        })
        .filter_map(std::future::ready);
        let first = (!*agent.no_frames.lock().unwrap()).then_some(first);
        let frames = futures::stream::iter(first.map(|f| Ok(bytes::Bytes::from(f)))).chain(ended);
        return axum::response::Response::builder()
            .status(200)
            .header("content-type", "text/event-stream")
            .body(axum::body::Body::from_stream(frames))
            .unwrap();
    }
    *agent.get_tasks.lock().unwrap() += 1;
    let next = agent.answers.lock().unwrap().pop_front();
    match next {
        Some(Answer::Rpc(v)) => axum::Json(v).into_response_(),
        Some(Answer::Status(code)) => axum::response::Response::builder()
            .status(code)
            .body(axum::body::Body::empty())
            .unwrap(),
        Some(Answer::Hold(v)) => {
            agent.held.notify_one();
            agent.release.notified().await;
            axum::Json(v).into_response_()
        }
        None => axum::response::Response::builder()
            .status(500)
            .body(axum::body::Body::empty())
            .unwrap(),
    }
}

trait IntoResponseExt {
    fn into_response_(self) -> axum::response::Response;
}

impl<T: axum::response::IntoResponse> IntoResponseExt for T {
    fn into_response_(self) -> axum::response::Response {
        axum::response::IntoResponse::into_response(self)
    }
}

async fn start_stub_agent(answers: Vec<Answer>) -> (String, StubAgent) {
    let agent = StubAgent {
        answers: Arc::new(Mutex::new(answers.into())),
        ..StubAgent::default()
    };
    let app = Router::new()
        .route("/", post(answer))
        .with_state(agent.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, agent)
}

async fn seed_user(server: &common::TestServer, name: &str) -> String {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (username, email, password_hash, role) \
         VALUES ($1, $1 || '@test.local', '', 'member'::user_role) RETURNING id",
    )
    .bind(name)
    .fetch_one(&server.db)
    .await
    .unwrap()
    .to_string()
}

async fn seed_agent(
    server: &common::TestServer,
    owner: &str,
    url: &str,
    state_mode: &str,
    capabilities: Value,
) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status) VALUES ($1, $2::uuid, $3, 'running') \
         RETURNING id",
    )
    .bind(format!("durable-agent-{}", Uuid::new_v4()))
    .bind(owner)
    .bind(url)
    .fetch_one(&server.db)
    .await
    .unwrap();
    sqlx::query("UPDATE agents SET state_mode = $2, capabilities = $3 WHERE id = $1")
        .bind(id)
        .bind(state_mode)
        .bind(capabilities)
        .execute(&server.db)
        .await
        .unwrap();
    id
}

fn message(context_id: &str, agent_id: Uuid) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": Uuid::new_v4().to_string(),
        "method": "message/stream",
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "contextId": context_id,
                "role": "ROLE_USER",
                "parts": [{ "text": "write the brief" }],
            },
            "metadata": { "agent_id": agent_id.to_string() },
        },
    })
}

fn send(
    server: &common::TestServer,
    user: &str,
    name: &str,
    context_id: &str,
    agent_id: Uuid,
) -> impl std::future::Future<Output = String> + use<> {
    let request = common::as_member(
        server.client.post(server.url("/api/orchestrator/a2a")),
        user,
        name,
    )
    .json(&message(context_id, agent_id));
    async move {
        let res = request.send().await.unwrap();
        let status = res.status();
        let text = res.text().await.unwrap();
        assert_eq!(status, 200, "{text}");
        text
    }
}

async fn flow_status(server: &common::TestServer, agent_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM flows WHERE root_agent_id = $1")
        .bind(agent_id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

fn last_data_frame(body: &str) -> &str {
    body.lines()
        .rfind(|l| l.starts_with("data:"))
        .unwrap_or_default()
}

/// The card capabilities of an agent that declares it can finish a task after a restart.
fn resumable_capabilities() -> Value {
    json!({"streaming": true, "extensions": [{
        "uri": "urn:nasiko:a2a:resumable-tasks:v1", "required": false}]})
}

/// Seeds a user and an agent of the given mode behind a stub that answers `GetTask` as scripted.
async fn setup_with(
    name: &str,
    state_mode: &str,
    capabilities: Value,
    answers: Vec<Answer>,
) -> (common::TestServer, String, Uuid, StubAgent) {
    setup_on(
        common::TestServer::start().await,
        name,
        state_mode,
        capabilities,
        answers,
    )
    .await
}

/// [`setup_with`] on a server already started (for one with its own config).
async fn setup_on(
    server: common::TestServer,
    name: &str,
    state_mode: &str,
    capabilities: Value,
    answers: Vec<Answer>,
) -> (common::TestServer, String, Uuid, StubAgent) {
    let user = seed_user(&server, name).await;
    let (url, stub) = start_stub_agent(answers).await;
    let agent_id = seed_agent(&server, &user, &url, state_mode, capabilities).await;
    (server, user, agent_id, stub)
}

/// [`setup_with`] for an agent that declares the resume extension.
async fn setup(
    name: &str,
    state_mode: &str,
    answers: Vec<Answer>,
) -> (common::TestServer, String, Uuid, StubAgent) {
    setup_with(name, state_mode, resumable_capabilities(), answers).await
}

#[tokio::test]
#[serial]
async fn a_durable_agents_cut_reply_is_recovered_in_the_same_turn() {
    let (server, user, agent_id, stub) = setup(
        "recover-ok",
        "durable",
        vec![Answer::Rpc(working()), Answer::Rpc(completed("the brief"))],
    )
    .await;

    let body = send(
        &server,
        &user,
        "recover-ok",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(RECOVERY_NOTICE), "{body}");
    assert!(body.contains("the brief"), "{body}");
    assert!(
        last_data_frame(&body).contains("TASK_STATE_COMPLETED"),
        "{body}"
    );
    assert!(!body.contains(CUT_ERROR), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    assert_eq!(*stub.streams.lock().unwrap(), 1);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_recovered_question_pauses_the_turn() {
    let question = json!({"parts": [{"text": "Which repository?"}],
        "metadata": {"question_metadata": {"kind": "text"}}});
    let (server, user, agent_id, _stub) = setup(
        "recover-pause",
        "durable",
        vec![Answer::Rpc(task_reply(
            "TASK_STATE_INPUT_REQUIRED",
            question,
            json!([]),
        ))],
    )
    .await;
    let context_id = Uuid::new_v4().to_string();

    let body = send(&server, &user, "recover-pause", &context_id, agent_id).await;

    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM hitl_requests WHERE context_id = $1")
        .bind(&context_id)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(rows, 1, "{body}");
    assert!(!body.contains("TASK_STATE_COMPLETED"), "{body}");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_memory_agent_cut_off_is_not_recovered() {
    let (server, user, agent_id, stub) = setup("recover-memory", "memory", vec![]).await;

    let body = send(
        &server,
        &user,
        "recover-memory",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CUT_ERROR), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_durable_agent_without_the_resume_extension_is_not_recovered() {
    let (server, user, agent_id, stub) = setup_with(
        "recover-no-ext",
        "durable",
        json!({"streaming": true}),
        vec![],
    )
    .await;

    let body = send(
        &server,
        &user,
        "recover-no-ext",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CUT_ERROR), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_settled_task_with_no_readable_state_ends_with_the_cut_error() {
    let no_state = json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {"id": AGENT_TASK_ID}}});
    let (server, user, agent_id, _stub) =
        setup("recover-nostate", "durable", vec![Answer::Rpc(no_state)]).await;

    let body = send(
        &server,
        &user,
        "recover-nostate",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CUT_ERROR), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "failed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_task_the_agent_does_not_know_ends_with_the_cut_error() {
    let unknown = json!({"jsonrpc": "2.0", "id": "1", "error": {"code": -32001, "message": "task not found"}});
    let (server, user, agent_id, _stub) =
        setup("recover-unknown", "durable", vec![Answer::Rpc(unknown)]).await;

    let body = send(
        &server,
        &user,
        "recover-unknown",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CUT_ERROR), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "failed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn polling_survives_an_agent_that_is_still_restarting() {
    let (server, user, agent_id, _stub) = setup(
        "recover-502",
        "durable",
        vec![
            Answer::Status(502),
            Answer::Status(502),
            Answer::Rpc(completed("the brief")),
        ],
    )
    .await;

    let body = send(
        &server,
        &user,
        "recover-502",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains("the brief"), "{body}");
    assert!(!body.contains(CUT_ERROR), "{body}");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_flow_stays_running_while_the_reply_is_recovered() {
    let (server, user, agent_id, stub) = setup(
        "recover-running",
        "durable",
        vec![Answer::Hold(completed("the brief"))],
    )
    .await;
    let turn = tokio::spawn(send(
        &server,
        &user,
        "recover-running",
        &Uuid::new_v4().to_string(),
        agent_id,
    ));

    stub.held.notified().await;
    let during = flow_status(&server, agent_id).await;
    stub.release.notify_one();
    let body = turn.await.unwrap();

    assert_eq!(during, "running");
    assert!(body.contains("the brief"), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn recovery_asks_the_agents_current_address_not_the_cut_one() {
    let (server, user, agent_id, old) = setup(
        "recover-moved",
        "durable",
        vec![Answer::Rpc(completed("from the dead address"))],
    )
    .await;
    *old.hold_cut.lock().unwrap() = true;
    let (new_url, new) = start_stub_agent(vec![Answer::Rpc(completed("the brief"))]).await;
    let turn = tokio::spawn(send(
        &server,
        &user,
        "recover-moved",
        &Uuid::new_v4().to_string(),
        agent_id,
    ));

    // The replacement pod comes up at a new address while the old reply is still open.
    old.streamed.notified().await;
    sqlx::query("UPDATE agents SET url = $2 WHERE id = $1")
        .bind(agent_id)
        .bind(&new_url)
        .execute(&server.db)
        .await
        .unwrap();
    old.cut.notify_one();
    let body = turn.await.unwrap();

    assert!(body.contains("the brief"), "{body}");
    assert!(!body.contains("from the dead address"), "{body}");
    assert_eq!(*old.get_tasks.lock().unwrap(), 0);
    assert!(*new.get_tasks.lock().unwrap() >= 1);
    assert_eq!(*new.streams.lock().unwrap(), 0);
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_durable_agents_reply_closed_mid_task_is_recovered() {
    let (server, user, agent_id, stub) = setup(
        "recover-clean",
        "durable",
        vec![Answer::Rpc(completed("the brief"))],
    )
    .await;
    *stub.clean_close.lock().unwrap() = true;

    let body = send(
        &server,
        &user,
        "recover-clean",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(RECOVERY_NOTICE), "{body}");
    assert!(body.contains("the brief"), "{body}");
    assert!(
        last_data_frame(&body).contains("TASK_STATE_COMPLETED"),
        "{body}"
    );
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_durable_agents_closed_reply_that_cannot_be_recovered_fails_the_turn() {
    let unknown = json!({"jsonrpc": "2.0", "id": "1", "error": {"code": -32001, "message": "task not found"}});
    let (server, user, agent_id, stub) =
        setup("recover-clean-lost", "durable", vec![Answer::Rpc(unknown)]).await;
    *stub.clean_close.lock().unwrap() = true;

    let body = send(
        &server,
        &user,
        "recover-clean-lost",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CLEAN_CLOSE_ERROR), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "failed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_memory_agents_closed_reply_completes_as_before() {
    let (server, user, agent_id, stub) = setup("recover-clean-memory", "memory", vec![]).await;
    *stub.clean_close.lock().unwrap() = true;

    let body = send(
        &server,
        &user,
        "recover-clean-memory",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(!body.contains(RECOVERY_NOTICE), "{body}");
    assert!(!body.contains(CUT_ERROR), "{body}");
    assert!(!body.contains(CLEAN_CLOSE_ERROR), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    server.cleanup().await;
}

/// Production's shape: the reply opens with a 1.0 `result.task` frame, then a working status
/// update, then the pod dies. The turn is recovered from `GetTask` as for any other cut.
#[tokio::test]
#[serial]
async fn a_reply_opened_with_a_task_frame_and_cut_is_recovered() {
    let (server, user, agent_id, stub) = setup(
        "recover-task-frame",
        "durable",
        vec![Answer::Rpc(completed("the brief"))],
    )
    .await;
    *stub.task_frame_first.lock().unwrap() = true;

    let body = send(
        &server,
        &user,
        "recover-task-frame",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(RECOVERY_NOTICE), "{body}");
    assert!(body.contains("the brief"), "{body}");
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    server.cleanup().await;
}

/// A reply that is still open when the turn's own time runs out is not recovered: there is no
/// time left to recover within, and the user is told the turn hit its limit.
#[tokio::test]
#[serial]
async fn a_reply_that_outlasts_the_turns_time_limit_is_not_recovered() {
    let server = common::TestServer::start_with(|c| c.agent_call_timeout_secs = 2).await;
    let (server, user, agent_id, stub) = setup_on(
        server,
        "recover-deadline",
        "durable",
        resumable_capabilities(),
        vec![Answer::Rpc(completed("too late"))],
    )
    .await;
    *stub.task_frame_first.lock().unwrap() = true;
    // The reply stays open and silent until the call's own time limit ends it.
    *stub.hold_cut.lock().unwrap() = true;

    let body = send(
        &server,
        &user,
        "recover-deadline",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains("2-second limit"), "{body}");
    assert!(!body.contains(RECOVERY_NOTICE), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    assert_eq!(flow_status(&server, agent_id).await, "failed");
    server.cleanup().await;
}

/// Stores a task of the agent on `context_id` in the platform's task store, as a durable agent
/// does the moment it takes a message.
async fn store_task(server: &common::TestServer, agent_id: Uuid, context_id: &str, state: &str) {
    sqlx::query(
        "INSERT INTO agent_tasks (agent_id, task_id, context_id, state, body, version, expires_at) \
         VALUES ($1, $2, $3, $4, '{}', 1, now() + interval '1 day')",
    )
    .bind(agent_id)
    .bind(AGENT_TASK_ID)
    .bind(context_id)
    .bind(state)
    .execute(&server.db)
    .await
    .unwrap();
}

/// A pod killed the moment it took the message breaks its reply before naming the task; the task
/// it stored on the conversation is recovered instead.
#[tokio::test]
#[serial]
async fn a_reply_cut_before_it_named_a_task_recovers_the_stored_one() {
    let (server, user, agent_id, stub) = setup(
        "recover-stored",
        "durable",
        vec![Answer::Rpc(completed("the brief"))],
    )
    .await;
    *stub.no_frames.lock().unwrap() = true;
    let context_id = Uuid::new_v4().to_string();
    store_task(&server, agent_id, &context_id, "working").await;

    let body = send(&server, &user, "recover-stored", &context_id, agent_id).await;

    assert!(body.contains(RECOVERY_NOTICE), "{body}");
    assert!(body.contains("the brief"), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    assert_eq!(flow_status(&server, agent_id).await, "completed");
    server.cleanup().await;
}

/// With no task named and none stored on the conversation (another conversation's does not
/// count), there is nothing to recover.
#[tokio::test]
#[serial]
async fn a_reply_cut_before_it_named_a_task_with_none_stored_fails() {
    let (server, user, agent_id, stub) = setup(
        "recover-unstored",
        "durable",
        vec![Answer::Rpc(completed("not this one"))],
    )
    .await;
    *stub.no_frames.lock().unwrap() = true;
    store_task(&server, agent_id, "another-conversation", "working").await;

    let body = send(
        &server,
        &user,
        "recover-unstored",
        &Uuid::new_v4().to_string(),
        agent_id,
    )
    .await;

    assert!(body.contains(CUT_ERROR), "{body}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    server.cleanup().await;
}

/// Seeds a direct chat whose last turn failed: the user's message, then the failed-turn row.
async fn seed_failed_chat(server: &common::TestServer, user: &str, agent_id: Uuid) -> String {
    let session_id = Uuid::new_v4().to_string();
    sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, agent_id, title, session_type) \
         VALUES ($1, $2::uuid, $3, 'brief', 'direct_chat')",
    )
    .bind(&session_id)
    .bind(user)
    .bind(agent_id)
    .execute(&server.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_messages (session_id, role, content, timestamp) \
         VALUES ($1, 'user', 'write the brief', now() - interval '1 minute')",
    )
    .bind(&session_id)
    .execute(&server.db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO chat_messages (session_id, role, content, metadata) \
         VALUES ($1, 'assistant', '', $2)",
    )
    .bind(&session_id)
    .bind(json!({"turn_error": {"message": "The connection to the agent was lost.", "source": "agent"}}))
    .execute(&server.db)
    .await
    .unwrap();
    session_id
}

fn collect(
    server: &common::TestServer,
    user: &str,
    name: &str,
    session_id: &str,
) -> impl std::future::Future<Output = Value> + use<> {
    let request = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/chat/sessions/{session_id}/collect"))),
        user,
        name,
    );
    async move {
        let res = request.send().await.unwrap();
        assert_eq!(res.status(), 200);
        res.json().await.unwrap()
    }
}

async fn last_reply(server: &common::TestServer, session_id: &str) -> (String, Option<Value>) {
    sqlx::query_as::<_, (String, Option<sqlx::types::Json<Value>>)>(
        "SELECT content, metadata FROM chat_messages \
         WHERE session_id = $1 AND role = 'assistant' ORDER BY timestamp DESC LIMIT 1",
    )
    .bind(session_id)
    .fetch_one(&server.db)
    .await
    .map(|(content, metadata)| (content, metadata.map(|m| m.0)))
    .unwrap()
}

/// Refresh status on a failed direct-chat turn: the durable agent finished the task after its
/// restart, and its reply replaces the failure.
#[tokio::test]
#[serial]
async fn collect_writes_a_finished_tasks_reply_over_the_failed_turn() {
    let (server, user, agent_id, stub) = setup(
        "collect-ok",
        "durable",
        vec![Answer::Rpc(completed("the brief"))],
    )
    .await;
    let session_id = seed_failed_chat(&server, &user, agent_id).await;
    store_task(&server, agent_id, &session_id, "working").await;

    let answer = collect(&server, &user, "collect-ok", &session_id).await;

    assert_eq!(answer["collected"], true, "{answer}");
    let (content, metadata) = last_reply(&server, &session_id).await;
    assert_eq!(content, "the brief");
    assert!(metadata.is_none_or(|m| m.get("turn_error").is_none()));
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    // A second refresh finds no failed turn and asks the agent nothing.
    let again = collect(&server, &user, "collect-ok", &session_id).await;
    assert_eq!(again["reason"], "no_failed_turn", "{again}");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 1);
    server.cleanup().await;
}

/// An agent that cannot resume is not asked, and the failure stays.
#[tokio::test]
#[serial]
async fn collect_leaves_a_memory_agents_failed_turn_alone() {
    let (server, user, agent_id, stub) = setup(
        "collect-memory",
        "memory",
        vec![Answer::Rpc(completed("the brief"))],
    )
    .await;
    let session_id = seed_failed_chat(&server, &user, agent_id).await;
    store_task(&server, agent_id, &session_id, "working").await;

    let answer = collect(&server, &user, "collect-memory", &session_id).await;

    assert_eq!(answer["reason"], "not_resumable", "{answer}");
    assert_eq!(last_reply(&server, &session_id).await.0, "");
    assert_eq!(*stub.get_tasks.lock().unwrap(), 0);
    server.cleanup().await;
}

/// Someone else's chat is not found.
#[tokio::test]
#[serial]
async fn collect_on_someone_elses_chat_is_not_found() {
    let (server, user, agent_id, _stub) = setup("collect-owner", "durable", vec![]).await;
    let session_id = seed_failed_chat(&server, &user, agent_id).await;
    let other = seed_user(&server, "collect-other").await;

    let res = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/chat/sessions/{session_id}/collect"))),
        &other,
        "collect-other",
    )
    .send()
    .await
    .unwrap();

    assert_eq!(res.status(), 404);
    server.cleanup().await;
}
