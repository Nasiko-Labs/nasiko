//! A streamed direct turn (`message/stream` to `/api/orchestrator/a2a` with an explicit
//! `agent_id`) to a parked agent is answered at once: a `working` frame, then the `agent_waking`
//! flow event the routed path relays, then the wake, the forward and the agent's own reply. A
//! failure after the stream opened ends it with a `failed` frame carrying the caller-safe message,
//! never internal detail. A non-streaming send waits for the wake as before, and an agent that is
//! not parked gets no waking frame. The wake is the state's (`common::RowWake` here).
//!
//! Requires infra (Postgres, Redis, S3):
//!   cargo test -p nasiko-server --test direct_dispatch_wakes_parked_agent -- --test-threads=1

mod common;

use axum::http::header::CONTENT_TYPE;
use axum::response::IntoResponse;
use axum::routing::post;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const AGENT_WORDS: &str = "awake and answering";
/// What `common::RowWake` refuses a parked agent with when it has nowhere to serve.
const WAKE_REFUSAL: &str = "the agent could not be started, try again shortly";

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

async fn seed_parked(server: &common::TestServer, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url, parking_policy, state_mode) \
         VALUES ('sleepy-agent', $1, 'x:1.0.0', 'parked', '', 'auto', 'durable') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn status_of(server: &common::TestServer, agent: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM agents WHERE id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// An agent that answers `message/stream` with one SSE frame: its task completed, saying
/// [`AGENT_WORDS`].
async fn start_agent() -> String {
    let reply = json!({
        "jsonrpc": "2.0",
        "id": "1",
        "result": {
            "statusUpdate": {
                "taskId": "stub-task",
                "contextId": "stub-context",
                "status": {
                    "state": "TASK_STATE_COMPLETED",
                    "message": { "role": "ROLE_AGENT", "parts": [{ "text": AGENT_WORDS }] }
                },
                "final": true
            }
        }
    });
    let app = axum::Router::new().route(
        "/",
        post(move || {
            let frame = format!("data: {reply}\n\n");
            async move { ([(CONTENT_TYPE, "text/event-stream")], frame).into_response() }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// An address nothing listens on: a forward to it fails with the address in the error.
async fn dead_address() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    url
}

/// Sends one direct turn to `agent` as `method`.
async fn dispatch(
    server: &common::TestServer,
    owner: Uuid,
    agent: Uuid,
    method: &str,
) -> reqwest::Response {
    common::as_superuser(
        server.client.post(server.url("/api/orchestrator/a2a")),
        &owner.to_string(),
        "admin",
    )
    .json(&json!({
        "jsonrpc": "2.0", "method": method, "id": "1",
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "contextId": format!("ctx-{}", Uuid::new_v4().simple()),
                "role": "ROLE_USER",
                "parts": [{ "text": "are you there?" }]
            },
            "metadata": { "agent_id": agent.to_string() }
        }
    }))
    .send()
    .await
    .unwrap()
}

/// Every `data:` frame of an SSE body, in order. Keep-alive comments are not frames.
fn sse_frames(body: &str) -> Vec<Value> {
    body.lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|data| serde_json::from_str(data.trim()).expect("a JSON frame"))
        .collect()
}

/// Whether `value` or anything nested in it satisfies `matches`.
fn contains(value: &Value, matches: &dyn Fn(&Value) -> bool) -> bool {
    matches(value)
        || match value {
            Value::Array(items) => items.iter().any(|item| contains(item, matches)),
            Value::Object(fields) => fields.values().any(|field| contains(field, matches)),
            _ => false,
        }
}

fn announces_waking(frame: &Value, agent: Uuid) -> bool {
    contains(frame, &|v| {
        v.get("type") == Some(&json!("agent_waking"))
            && v.get("agent_id") == Some(&json!(agent.to_string()))
            && v.get("wake_ms") == Some(&Value::Null)
    })
}

fn has_state(frame: &Value, state: &str) -> bool {
    contains(frame, &|v| v.get("state") == Some(&json!(state)))
}

fn says(frame: &Value, text: &str) -> bool {
    contains(frame, &|v| v.as_str() == Some(text))
}

fn position(frames: &[Value], what: impl Fn(&Value) -> bool) -> Option<usize> {
    frames.iter().position(what)
}

#[tokio::test]
#[serial]
async fn a_streamed_turn_to_a_parked_agent_announces_the_wake_before_the_reply() {
    let server = common::TestServer::start().await;
    let wake = common::RowWake::install(&server);
    let owner = init_admin(&server).await;
    let agent = seed_parked(&server, owner).await;
    wake.serve_at(agent, &start_agent().await);

    let response = dispatch(&server, owner, agent, "message/stream").await;

    assert!(response.status().is_success(), "{}", response.status());
    let body = response.text().await.unwrap();
    let frames = sse_frames(&body);
    assert!(has_state(&frames[0], "TASK_STATE_WORKING"), "{body}");
    let waking = position(&frames, |f| announces_waking(f, agent)).expect("a waking frame");
    let reply = position(&frames, |f| says(f, AGENT_WORDS)).expect("the agent's reply");
    assert!(waking < reply, "{body}");
    assert_eq!(
        frames.iter().filter(|f| announces_waking(f, agent)).count(),
        1,
        "{body}"
    );
    assert!(
        has_state(frames.last().unwrap(), "TASK_STATE_COMPLETED"),
        "{body}"
    );
    assert_eq!(wake.woken_count(agent), 1);
    assert_eq!(status_of(&server, agent).await, "running");

    // Positive control: the agent is up now, so the next turn gets today's frames, no waking one.
    let again = dispatch(&server, owner, agent, "message/stream").await;
    let body = again.text().await.unwrap();
    let frames = sse_frames(&body);
    assert!(
        position(&frames, |f| says(f, AGENT_WORDS)).is_some(),
        "{body}"
    );
    assert!(!frames.iter().any(|f| announces_waking(f, agent)), "{body}");
    assert_eq!(wake.woken_count(agent), 1);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_streamed_turn_whose_wake_fails_ends_with_a_failed_frame() {
    let server = common::TestServer::start().await;
    // No address for the agent: the wake cannot start it.
    let wake = common::RowWake::install(&server);
    let owner = init_admin(&server).await;
    let agent = seed_parked(&server, owner).await;

    let response = dispatch(&server, owner, agent, "message/stream").await;

    assert!(response.status().is_success(), "{}", response.status());
    let body = response.text().await.unwrap();
    let frames = sse_frames(&body);
    assert!(announces_waking(&frames[1], agent), "{body}");
    let last = frames.last().unwrap();
    assert!(has_state(last, "TASK_STATE_FAILED"), "{body}");
    assert!(says(last, WAKE_REFUSAL), "{body}");
    assert_eq!(wake.woken_count(agent), 0);
    assert_eq!(status_of(&server, agent).await, "parked");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_streamed_turn_whose_forward_fails_after_the_wake_ends_without_internal_detail() {
    let server = common::TestServer::start().await;
    let wake = common::RowWake::install(&server);
    let owner = init_admin(&server).await;
    let agent = seed_parked(&server, owner).await;
    let address = dead_address().await;
    wake.serve_at(agent, &address);

    let response = dispatch(&server, owner, agent, "message/stream").await;

    assert!(response.status().is_success(), "{}", response.status());
    let body = response.text().await.unwrap();
    let last = sse_frames(&body).pop().unwrap();
    assert!(has_state(&last, "TASK_STATE_FAILED"), "{body}");
    assert!(says(&last, "internal error"), "{body}");
    let host = address.trim_start_matches("http://");
    assert!(!body.contains(host), "the agent's address leaked: {body}");
    assert_eq!(wake.woken_count(agent), 1);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_non_streaming_send_to_a_parked_agent_waits_for_the_wake_as_before() {
    let server = common::TestServer::start().await;
    let wake = common::RowWake::install(&server);
    let owner = init_admin(&server).await;
    let agent = seed_parked(&server, owner).await;

    // A wake that fails is still the HTTP error it was.
    let refused = dispatch(&server, owner, agent, "message/send").await;
    assert_eq!(refused.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["error"]["message"], WAKE_REFUSAL);

    wake.serve_at(agent, &start_agent().await);
    let response = dispatch(&server, owner, agent, "message/send").await;
    assert!(response.status().is_success(), "{}", response.status());
    let body = response.text().await.unwrap();
    let frames = sse_frames(&body);
    assert!(
        position(&frames, |f| says(f, AGENT_WORDS)).is_some(),
        "{body}"
    );
    assert!(!frames.iter().any(|f| announces_waking(f, agent)), "{body}");
    assert_eq!(wake.woken_count(agent), 1);
    server.cleanup().await;
}
