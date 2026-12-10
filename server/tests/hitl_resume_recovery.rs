//! A durable agent whose pod dies while it answers a human's reply to its question finishes the
//! resumed turn: the HITL resume relay asks the agent for the task with `GetTask` and replays the
//! settled result into the continuation stream, keeping the resume's flow `running` meanwhile.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test hitl_resume_recovery -- --test-threads=1

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{Router, extract::State, routing::post};
use futures::StreamExt;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::Notify;
use uuid::Uuid;

const AGENT_TASK_ID: &str = "agent-task-1";
const CUT_ERROR: &str = "connection to the agent was lost";
const RECOVERY_NOTICE: &str = "The agent restarted while answering; collecting its reply.";

/// What the stub answers to one `GetTask`.
enum Answer {
    Rpc(Value),
    /// Signals `held`, waits for `release`, then answers.
    Hold(Value),
}

/// How the stub answers the resume.
#[derive(Clone, Copy, Default, PartialEq)]
enum Resume {
    /// One working frame, then the stream breaks off, as a pod killed mid-answer does.
    #[default]
    Cut,
    /// A working frame, then the answer and a completed status.
    Completes,
    /// A working frame, then a new question.
    AsksAgain,
    /// A working frame, then a failed status.
    Fails,
}

/// The first streaming request (the turn) pauses with a question; every later one (the resume)
/// answers as `resume` says.
#[derive(Clone, Default)]
struct StubAgent {
    resume: Resume,
    streams: Arc<Mutex<u32>>,
    get_tasks: Arc<Mutex<u32>>,
    answers: Arc<Mutex<VecDeque<Answer>>>,
    /// The `traceparent` of every streaming request, in order.
    traceparents: Arc<Mutex<Vec<String>>>,
    held: Arc<Notify>,
    release: Arc<Notify>,
}

fn sse(event: &Value) -> bytes::Bytes {
    bytes::Bytes::from(format!("data: {event}\n\n"))
}

fn status_frame(state: &str, message: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "result": {"statusUpdate": {
        "taskId": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": state, "message": message}}}})
}

fn question() -> Value {
    json!({"role": "ROLE_AGENT", "parts": [{"text": "Which repository?"}]})
}

fn task_reply(state: &str, status_message: Value, artifacts: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {
        "id": AGENT_TASK_ID, "contextId": "stub-ctx",
        "status": {"state": state, "message": status_message},
        "artifacts": artifacts}}})
}

fn completed(text: &str) -> Value {
    task_reply(
        "TASK_STATE_COMPLETED",
        Value::Null,
        json!([{"artifactId": "a", "parts": [{"text": text}]}]),
    )
}

fn sse_response(
    frames: impl futures::Stream<Item = Result<bytes::Bytes, std::io::Error>> + Send + 'static,
) -> axum::response::Response {
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(frames))
        .unwrap()
}

async fn answer(
    State(agent): State<StubAgent>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let req: Value = serde_json::from_slice(&body).unwrap_or_default();
    if req["method"] != "GetTask" {
        let traceparent = headers
            .get("traceparent")
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        agent.traceparents.lock().unwrap().push(traceparent);
        let nth = {
            let mut streams = agent.streams.lock().unwrap();
            *streams += 1;
            *streams
        };
        if nth == 1 {
            let pause = status_frame("TASK_STATE_INPUT_REQUIRED", question());
            return sse_response(futures::stream::once(async move { Ok(sse(&pause)) }));
        }
        let working = status_frame("TASK_STATE_WORKING", Value::Null);
        let settled = match agent.resume {
            Resume::Cut => None,
            Resume::Completes => Some(status_frame(
                "TASK_STATE_COMPLETED",
                json!({"role": "ROLE_AGENT", "parts": [{"text": "pull request opened"}]}),
            )),
            Resume::AsksAgain => Some(status_frame(
                "TASK_STATE_INPUT_REQUIRED",
                json!({"role": "ROLE_AGENT", "parts": [{"text": "Which branch?"}]}),
            )),
            Resume::Fails => Some(status_frame(
                "TASK_STATE_FAILED",
                json!({"role": "ROLE_AGENT", "parts": [{"text": "the repository is archived"}]}),
            )),
        };
        // The pause lets the first frame reach the relay before the stream ends.
        let ended = futures::stream::once(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            settled
                .map(|frame| Ok(sse(&frame)))
                .unwrap_or_else(|| Err(std::io::Error::other("pod died")))
        });
        return sse_response(futures::stream::once(async move { Ok(sse(&working)) }).chain(ended));
    }
    *agent.get_tasks.lock().unwrap() += 1;
    let next = agent.answers.lock().unwrap().pop_front();
    match next {
        Some(Answer::Rpc(v)) => axum::response::IntoResponse::into_response(axum::Json(v)),
        Some(Answer::Hold(v)) => {
            agent.held.notify_one();
            agent.release.notified().await;
            axum::response::IntoResponse::into_response(axum::Json(v))
        }
        None => axum::response::Response::builder()
            .status(500)
            .body(axum::body::Body::empty())
            .unwrap(),
    }
}

async fn start_stub_agent(resume: Resume, answers: Vec<Answer>) -> (String, StubAgent) {
    let agent = StubAgent {
        resume,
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

fn auth(rb: reqwest::RequestBuilder, user_id: Uuid) -> reqwest::RequestBuilder {
    let user_id = user_id.to_string();
    common::as_member(rb, &user_id, &format!("user_{}", &user_id[..8]))
}

async fn seed_user(server: &common::TestServer) -> Uuid {
    let user_id = Uuid::new_v4();
    let short = &user_id.to_string()[..8];
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1, $2, $3)")
        .bind(user_id)
        .bind(format!("user_{short}"))
        .bind(format!("user_{short}@test.example"))
        .execute(&server.db)
        .await
        .unwrap();
    user_id
}

async fn seed_agent(
    server: &common::TestServer,
    owner: Uuid,
    url: &str,
    state_mode: &str,
    capabilities: Value,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status, state_mode, capabilities) \
         VALUES ($1, $2, $3, 'running', $4, $5) RETURNING id",
    )
    .bind(format!("hitl-recovery-agent-{}", Uuid::new_v4()))
    .bind(owner)
    .bind(url)
    .bind(state_mode)
    .bind(capabilities)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// The card capabilities of an agent that declares it can finish a task after a restart.
fn resumable_capabilities() -> Value {
    json!({"streaming": true, "extensions": [{
        "uri": "urn:nasiko:a2a:resumable-tasks:v1", "required": false}]})
}

struct Scenario {
    server: common::TestServer,
    user_id: Uuid,
    agent_id: Uuid,
    stub: StubAgent,
    hitl_id: String,
}

/// Runs a direct-chat turn the agent pauses with a question, and answers it.
async fn paused_and_answered(state_mode: &str, answers: Vec<Answer>) -> Scenario {
    paused_and_answered_with(state_mode, Resume::Cut, answers).await
}

/// [`paused_and_answered`] with the resume answered as `resume` says.
async fn paused_and_answered_with(
    state_mode: &str,
    resume: Resume,
    answers: Vec<Answer>,
) -> Scenario {
    let server = common::TestServer::start().await;
    let user_id = seed_user(&server).await;
    let (url, stub) = start_stub_agent(resume, answers).await;
    let agent_id = seed_agent(&server, user_id, &url, state_mode, resumable_capabilities()).await;
    let session_id = format!("ses_{}", Uuid::new_v4().simple());
    let turn = json!({
        "jsonrpc": "2.0", "id": Uuid::new_v4().to_string(), "method": "message/stream",
        "params": {
            "message": {"messageId": Uuid::new_v4().to_string(), "contextId": session_id,
                "role": "ROLE_USER", "parts": [{"text": "open a pull request"}]},
            "metadata": {"agent_id": agent_id.to_string(), "session_id": session_id},
        },
    });
    let turn = auth(
        server.client.post(server.url("/api/orchestrator/a2a")),
        user_id,
    )
    .json(&turn)
    .send();
    let body = within(
        async { turn.await.unwrap().text().await.unwrap() },
        "the paused turn",
    )
    .await;
    let hitl_id: String = sqlx::query_scalar(
        "SELECT id::text FROM hitl_requests WHERE agent_id = $1 AND status = 'pending'",
    )
    .bind(agent_id)
    .fetch_one(&server.db)
    .await
    .unwrap_or_else(|e| panic!("the turn did not pause ({e}):\n{body}"));
    let resolved = auth(
        server
            .client
            .post(server.url(&format!("/api/hitl/{hitl_id}/resolve"))),
        user_id,
    )
    .json(&json!({"answer": "nasiko"}))
    .send()
    .await
    .unwrap();
    assert_eq!(resolved.status(), 200, "{:?}", resolved.text().await);
    Scenario {
        server,
        user_id,
        agent_id,
        stub,
        hitl_id,
    }
}

/// The continuation stream of the resumed answer, read to its end.
fn reconnect(scenario: &Scenario) -> impl std::future::Future<Output = String> + use<> {
    let request = auth(
        scenario
            .server
            .client
            .post(scenario.server.url("/api/orchestrator/a2a")),
        scenario.user_id,
    )
    .json(&json!({
        "jsonrpc": "2.0", "id": Uuid::new_v4().to_string(), "method": "message/stream",
        "params": {
            "message": {"messageId": Uuid::new_v4().to_string(), "role": "ROLE_USER", "parts": []},
            "metadata": {"reconnect_after_hitl_id": scenario.hitl_id},
        },
    }));
    let read = async move {
        let res = request.send().await.unwrap();
        assert!(
            res.status().is_success(),
            "reconnect returned {}",
            res.status()
        );
        res.text().await.unwrap()
    };
    async move { within(read, "the continuation stream to end").await }
}

/// A step that must finish well inside the test's budget: fails the test instead of hanging it.
const STEP_LIMIT: Duration = Duration::from_secs(60);

async fn within<T>(step: impl std::future::Future<Output = T>, what: &str) -> T {
    tokio::time::timeout(STEP_LIMIT, step)
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
}

/// The flow the resume request's `traceparent` names: the one the resumed agent's model and tool
/// calls are authorized against.
fn resume_flow_id(stub: &StubAgent) -> String {
    let traceparents = stub.traceparents.lock().unwrap();
    let resume = traceparents
        .get(1)
        .expect("the answer was sent to the agent");
    resume.split('-').nth(1).unwrap_or_default().to_string()
}

async fn flow_status(server: &common::TestServer, flow_id: &str) -> String {
    sqlx::query_scalar("SELECT status FROM flows WHERE flow_id = $1")
        .bind(flow_id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// The resume's outcome once the dispatcher has recorded one.
async fn resume_status(server: &common::TestServer, hitl_id: &str) -> String {
    for _ in 0..200 {
        let status: String =
            sqlx::query_scalar("SELECT resume_status FROM hitl_requests WHERE id::text = $1")
                .bind(hitl_id)
                .fetch_one(&server.db)
                .await
                .unwrap();
        if status != "not_started" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("hitl request {hitl_id} never left resume_status = not_started");
}

#[tokio::test]
#[serial]
async fn a_resume_cut_mid_task_is_recovered_into_the_continuation() {
    let scenario = paused_and_answered(
        "durable",
        vec![
            Answer::Rpc(task_reply("TASK_STATE_WORKING", Value::Null, json!([]))),
            Answer::Rpc(completed("pull request opened")),
        ],
    )
    .await;

    let continuation = reconnect(&scenario).await;

    assert!(continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(
        continuation.contains("pull request opened"),
        "{continuation}"
    );
    assert!(!continuation.contains(CUT_ERROR), "{continuation}");
    assert_eq!(
        resume_status(&scenario.server, &scenario.hitl_id).await,
        "completed"
    );
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "completed");
    // One send for the turn, one for the resume: the answer is never re-sent.
    assert_eq!(*scenario.stub.streams.lock().unwrap(), 2);
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_resume_flow_stays_running_while_the_task_is_recovered() {
    let scenario = paused_and_answered(
        "durable",
        vec![Answer::Hold(completed("pull request opened"))],
    )
    .await;
    let continuation = tokio::spawn(reconnect(&scenario));

    within(scenario.stub.held.notified(), "the recovery's GetTask").await;
    let flow_id = resume_flow_id(&scenario.stub);
    let during = flow_status(&scenario.server, &flow_id).await;
    scenario.stub.release.notify_one();
    let continuation = within(continuation, "the recovered continuation")
        .await
        .unwrap();

    assert_eq!(
        during, "running",
        "the flow the resumed agent's calls carry"
    );
    assert!(
        continuation.contains("pull request opened"),
        "{continuation}"
    );
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "completed");
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_recovered_question_becomes_a_new_pause() {
    let follow_up = json!({"role": "ROLE_AGENT", "parts": [{"text": "Which branch?"}]});
    let scenario = paused_and_answered(
        "durable",
        vec![Answer::Rpc(task_reply(
            "TASK_STATE_INPUT_REQUIRED",
            follow_up,
            json!([]),
        ))],
    )
    .await;

    let continuation = reconnect(&scenario).await;

    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM hitl_requests WHERE agent_id = $1 AND status = 'pending'",
    )
    .bind(scenario.agent_id)
    .fetch_all(&scenario.server.db)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1, "{continuation}");
    assert_ne!(pending[0], scenario.hitl_id);
    assert!(continuation.contains("Which branch?"), "{continuation}");
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "paused");
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_memory_agents_cut_resume_is_not_recovered() {
    let scenario = paused_and_answered("memory", vec![]).await;

    let continuation = reconnect(&scenario).await;

    // Today's outcome for a reply broken off mid-body: the agent may have acted on the answer,
    // so the delivery is quarantined, the flow failed, and nothing beyond the agent's own events
    // reaches the continuation.
    assert!(!continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(
        !continuation.contains("TASK_STATE_FAILED"),
        "{continuation}"
    );
    assert_eq!(
        resume_status(&scenario.server, &scenario.hitl_id).await,
        "delivery_outcome_unknown"
    );
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(
        within(flow_closed(&scenario.server, &flow_id), "the flow to close").await,
        "failed"
    );
    assert_eq!(*scenario.stub.get_tasks.lock().unwrap(), 0);
    assert_eq!(*scenario.stub.streams.lock().unwrap(), 2);
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_healthy_resume_of_a_resumable_agent_is_unchanged() {
    let scenario = paused_and_answered_with("durable", Resume::Completes, vec![]).await;

    let continuation = reconnect(&scenario).await;

    assert!(!continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(
        continuation.contains("pull request opened"),
        "{continuation}"
    );
    assert!(
        continuation.contains("TASK_STATE_COMPLETED"),
        "{continuation}"
    );
    assert_eq!(
        resume_status(&scenario.server, &scenario.hitl_id).await,
        "completed"
    );
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "completed");
    assert_eq!(*scenario.stub.get_tasks.lock().unwrap(), 0);
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_resume_that_asks_again_pauses_as_before() {
    let scenario = paused_and_answered_with("durable", Resume::AsksAgain, vec![]).await;

    let continuation = reconnect(&scenario).await;

    let pending: Vec<String> = sqlx::query_scalar(
        "SELECT id::text FROM hitl_requests WHERE agent_id = $1 AND status = 'pending'",
    )
    .bind(scenario.agent_id)
    .fetch_all(&scenario.server.db)
    .await
    .unwrap();
    assert_eq!(pending.len(), 1, "{continuation}");
    assert_ne!(pending[0], scenario.hitl_id);
    assert!(!continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(continuation.contains("Which branch?"), "{continuation}");
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "paused");
    assert_eq!(*scenario.stub.get_tasks.lock().unwrap(), 0);
    scenario.server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_resume_that_fails_fails_as_before() {
    let scenario = paused_and_answered_with("durable", Resume::Fails, vec![]).await;

    let continuation = reconnect(&scenario).await;

    assert!(!continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(
        continuation.contains("the repository is archived"),
        "{continuation}"
    );
    assert!(!continuation.contains(CUT_ERROR), "{continuation}");
    assert_eq!(
        resume_status(&scenario.server, &scenario.hitl_id).await,
        "completed"
    );
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "failed");
    assert_eq!(*scenario.stub.get_tasks.lock().unwrap(), 0);
    scenario.server.cleanup().await;
}

/// The flow's status once it is no longer `running` (the quarantine path closes it from a
/// spawned task after the dispatcher returns).
async fn flow_closed(server: &common::TestServer, flow_id: &str) -> String {
    loop {
        let status = flow_status(server, flow_id).await;
        if status != "running" {
            return status;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test]
#[serial]
async fn a_resume_whose_task_cannot_be_recovered_ends_with_the_cut_error() {
    let unknown = json!({"jsonrpc": "2.0", "id": "1",
        "error": {"code": -32001, "message": "task not found"}});
    let scenario = paused_and_answered("durable", vec![Answer::Rpc(unknown)]).await;

    let continuation = reconnect(&scenario).await;

    assert!(continuation.contains(RECOVERY_NOTICE), "{continuation}");
    assert!(continuation.contains(CUT_ERROR), "{continuation}");
    assert!(continuation.contains("TASK_STATE_FAILED"), "{continuation}");
    assert_eq!(*scenario.stub.get_tasks.lock().unwrap(), 1);
    let flow_id = resume_flow_id(&scenario.stub);
    assert_eq!(flow_status(&scenario.server, &flow_id).await, "failed");
    scenario.server.cleanup().await;
}
