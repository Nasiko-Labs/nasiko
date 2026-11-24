//! The A2A task methods name a task by id alone. On a public agent, the agent proxy answers them
//! only for the user who started the task, the agent's owner and a superuser; anyone else gets
//! the `TaskNotFound` an unknown task gets, and the agent never sees the request
//! (`oss/server/src/agents/task_owners.rs`).
//!
//! Requires infra (Postgres, Redis, S3):
//!   cargo test -p nasiko-server --test agent_task_ownership -- --test-threads=1
mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

/// A stub agent: a message starts a fresh task (sent back as JSON, or as one SSE event for
/// `message/stream`), any task method answers with the task it names. Counts the task methods
/// that reach it.
async fn stub(State(task_calls): State<Arc<AtomicUsize>>, Json(rpc): Json<Value>) -> Response {
    let method = rpc["method"].as_str().unwrap_or_default();
    let task = |id: &str| json!({"kind": "task", "id": id, "contextId": "ctx", "status": {"state": "working"}});
    match method {
        "message/send" => Json(json!({"jsonrpc": "2.0", "id": rpc["id"],
                                      "result": task(&format!("task-{}", Uuid::new_v4()))}))
        .into_response(),
        "message/stream" => {
            let event = json!({"jsonrpc": "2.0", "id": rpc["id"],
                               "result": task(&format!("task-{}", Uuid::new_v4()))});
            (
                [("content-type", "text/event-stream")],
                format!("data: {event}\n\n"),
            )
                .into_response()
        }
        _ => {
            task_calls.fetch_add(1, Ordering::SeqCst);
            let id = rpc["params"]["id"].as_str().unwrap_or("none");
            Json(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": task(id)})).into_response()
        }
    }
}

async fn start_agent(task_calls: Arc<AtomicUsize>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new().route("/", post(stub)).with_state(task_calls);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://127.0.0.1:{port}")
}

async fn seed_user(server: &common::TestServer, username: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) VALUES ($1, $2, false) RETURNING id",
    )
    .bind(username)
    .bind(format!("{username}@local.test"))
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// One JSON-RPC call to the agent through the proxy, as `user`.
async fn call(
    server: &common::TestServer,
    agent: Uuid,
    user: Uuid,
    superuser: bool,
    body: Value,
) -> String {
    let token = common::sign_token(&user.to_string(), "u", superuser, "member");
    let response = server
        .client
        .post(server.url(&format!("/api/agents/{agent}")))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    response.text().await.unwrap()
}

fn task_method(method: &str, task: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": "t", "method": method, "params": {"id": task}})
}

fn message(method: &str, task: Option<&str>) -> Value {
    let mut message = json!({"messageId": Uuid::new_v4().to_string(), "role": "user",
                             "parts": [{"kind": "text", "text": "hello"}]});
    if let Some(task) = task {
        message["taskId"] = json!(task);
    }
    json!({"jsonrpc": "2.0", "id": "m", "method": method, "params": {"message": message}})
}

/// The task id a message reply (JSON or one SSE event) carries.
fn task_id_of(reply: &str) -> String {
    let json = reply.trim().strip_prefix("data:").unwrap_or(reply).trim();
    let rpc: Value = serde_json::from_str(json).unwrap_or_else(|_| panic!("{reply}"));
    rpc["result"]["id"].as_str().unwrap().to_owned()
}

fn is_task_not_found(reply: &str) -> bool {
    serde_json::from_str::<Value>(reply).is_ok_and(|rpc| rpc["error"]["code"] == -32001)
}

#[tokio::test]
#[serial]
async fn only_the_starter_owner_or_a_superuser_may_ask_after_a_task() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "task-owner").await;
    let alice = seed_user(&server, "task-alice").await;
    let mallory = seed_user(&server, "task-mallory").await;
    let admin = seed_user(&server, "task-admin").await;
    let task_calls = Arc::new(AtomicUsize::new(0));
    let url = start_agent(task_calls.clone()).await;
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url, is_public) \
         VALUES ('public-task-agent', $1, 'x:1.0.0', 'running', $2, true) RETURNING id",
    )
    .bind(owner)
    .bind(&url)
    .fetch_one(&server.db)
    .await
    .unwrap();

    // Alice starts one task with a plain send and one over a stream.
    let sent = task_id_of(&call(&server, agent, alice, false, message("message/send", None)).await);
    let streamed = task_id_of(
        &call(
            &server,
            agent,
            alice,
            false,
            message("message/stream", None),
        )
        .await,
    );

    for task in [&sent, &streamed] {
        for method in ["tasks/get", "tasks/cancel", "tasks/resubscribe", "GetTask"] {
            let reply = call(&server, agent, mallory, false, task_method(method, task)).await;
            assert!(is_task_not_found(&reply), "mallory {method}: {reply}");
        }
        let reply = call(
            &server,
            agent,
            mallory,
            false,
            message("message/send", Some(task)),
        )
        .await;
        assert!(is_task_not_found(&reply), "mallory continuing: {reply}");
    }
    let reply = call(&server, agent, mallory, false, task_method("ListTasks", "")).await;
    assert!(is_task_not_found(&reply), "mallory listing: {reply}");
    assert_eq!(
        task_calls.load(Ordering::SeqCst),
        0,
        "a refused task request never reaches the agent"
    );

    // An unrecorded task is refused to anyone but the agent's owner and a superuser.
    let reply = call(
        &server,
        agent,
        alice,
        false,
        task_method("tasks/get", "unknown"),
    )
    .await;
    assert!(is_task_not_found(&reply), "{reply}");

    for (user, superuser) in [(alice, false), (owner, false), (admin, true)] {
        for task in [&sent, &streamed] {
            let reply = call(
                &server,
                agent,
                user,
                superuser,
                task_method("tasks/get", task),
            )
            .await;
            assert!(reply.contains(task.as_str()), "{reply}");
        }
    }
    let reply = call(
        &server,
        agent,
        owner,
        false,
        task_method("tasks/get", "unknown"),
    )
    .await;
    assert!(!is_task_not_found(&reply), "{reply}");
    assert_eq!(task_calls.load(Ordering::SeqCst), 7);

    server.cleanup().await;
}
