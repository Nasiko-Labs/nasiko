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

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::{
    Json, Router,
    routing::{get, post},
};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

/// A stub agent: a message starts a fresh task, or continues the one it names (sent back as JSON,
/// or as one SSE event for `message/stream`), any task method answers with the task it names.
/// Counts the task methods that reach it, JSON-RPC or REST (`GET /v1/tasks/{id}`).
async fn stub(State(task_calls): State<Arc<AtomicUsize>>, Json(rpc): Json<Value>) -> Response {
    let method = rpc["method"].as_str().unwrap_or_default();
    let task = |id: &str| json!({"kind": "task", "id": id, "contextId": "ctx", "status": {"state": "working"}});
    match method {
        "message/send" => {
            let id = rpc["params"]["message"]["taskId"]
                .as_str()
                .map_or_else(|| format!("task-{}", Uuid::new_v4()), str::to_owned);
            Json(json!({"jsonrpc": "2.0", "id": rpc["id"], "result": task(&id)})).into_response()
        }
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

async fn rest_task(State(task_calls): State<Arc<AtomicUsize>>, Path(id): Path<String>) -> Response {
    task_calls.fetch_add(1, Ordering::SeqCst);
    Json(json!({"kind": "task", "id": id, "status": {"state": "working"}})).into_response()
}

async fn start_agent(task_calls: Arc<AtomicUsize>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route("/", post(stub))
        .route("/v1/tasks/{id}", get(rest_task))
        .with_state(task_calls);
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

/// A public agent owned by `owner`, served by a fresh stub; its id and the stub's task-call count.
async fn public_agent(
    server: &common::TestServer,
    owner: Uuid,
    name: &str,
) -> (Uuid, Arc<AtomicUsize>) {
    let task_calls = Arc::new(AtomicUsize::new(0));
    let url = start_agent(task_calls.clone()).await;
    let agent = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url, is_public) \
         VALUES ($1, $2, 'x:1.0.0', 'running', $3, true) RETURNING id",
    )
    .bind(name)
    .bind(owner)
    .bind(&url)
    .fetch_one(&server.db)
    .await
    .unwrap();
    (agent, task_calls)
}

fn rpc(method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": "r", "method": method, "params": params})
}

/// Every field that can name a task is checked, under the 1.0 and pre-1.0 spellings: a request
/// naming the caller's own task in one field and someone else's in another is refused, and a
/// push-config request is checked against its task, not its config id.
#[tokio::test]
#[serial]
async fn a_task_request_is_checked_against_every_task_it_names() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "task-fields-owner").await;
    let alice = seed_user(&server, "task-fields-alice").await;
    let mallory = seed_user(&server, "task-fields-mallory").await;
    let (agent, task_calls) = public_agent(&server, owner, "task-fields-agent").await;
    let alices =
        task_id_of(&call(&server, agent, alice, false, message("message/send", None)).await);
    let mallorys = task_id_of(
        &call(
            &server,
            agent,
            mallory,
            false,
            message("message/send", None),
        )
        .await,
    );

    for body in [
        rpc(
            "CreateTaskPushNotificationConfig",
            json!({"id": mallorys, "taskId": alices, "url": "https://mallory.example/hook"}),
        ),
        rpc(
            "tasks/pushNotificationConfig/set",
            json!({"id": mallorys, "task_id": alices,
                   "pushNotificationConfig": {"url": "https://mallory.example/hook"}}),
        ),
        rpc("tasks/get", json!({"id": mallorys, "taskId": alices})),
        rpc(
            "GetTaskPushNotificationConfig",
            json!({"id": "cfg-1", "taskId": alices}),
        ),
    ] {
        let reply = call(&server, agent, mallory, false, body.clone()).await;
        assert!(is_task_not_found(&reply), "mallory {body}: {reply}");
    }
    assert_eq!(
        task_calls.load(Ordering::SeqCst),
        0,
        "nothing refused reached the agent"
    );

    // The starter's own push-config request names a config id beside the task, and is allowed.
    let reply = call(
        &server,
        agent,
        alice,
        false,
        rpc(
            "GetTaskPushNotificationConfig",
            json!({"id": "cfg-1", "taskId": alices}),
        ),
    )
    .await;
    assert!(!is_task_not_found(&reply), "{reply}");
    assert_eq!(task_calls.load(Ordering::SeqCst), 1);

    server.cleanup().await;
}

/// Continuing a task with no recorded starter passes the guard (the agent decides whether the
/// message belongs to it), but never makes the sender its starter.
#[tokio::test]
#[serial]
async fn a_continuation_never_records_its_sender_as_the_starter() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "task-cont-owner").await;
    let mallory = seed_user(&server, "task-cont-mallory").await;
    let (agent, _) = public_agent(&server, owner, "task-cont-agent").await;

    let reply = call(
        &server,
        agent,
        mallory,
        false,
        message("message/send", Some("legacy-task")),
    )
    .await;
    assert_eq!(
        task_id_of(&reply),
        "legacy-task",
        "the continuation reached the agent"
    );
    let recorded: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_task_owners WHERE agent_id = $1 AND task_id = 'legacy-task'",
    )
    .bind(agent)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(recorded, 0, "a continuation records no starter");
    let reply = call(
        &server,
        agent,
        mallory,
        false,
        task_method("tasks/get", "legacy-task"),
    )
    .await;
    assert!(is_task_not_found(&reply), "{reply}");

    server.cleanup().await;
}

/// A task path (the A2A HTTP+JSON binding) and a JSON-RPC batch are kept to the agent's owner:
/// neither carries a top-level JSON-RPC method the task check could read.
#[tokio::test]
#[serial]
async fn task_paths_and_batches_are_kept_to_the_agents_owner() {
    let server = common::TestServer::start().await;
    let owner = seed_user(&server, "task-rest-owner").await;
    let alice = seed_user(&server, "task-rest-alice").await;
    let mallory = seed_user(&server, "task-rest-mallory").await;
    let (agent, task_calls) = public_agent(&server, owner, "task-rest-agent").await;
    let alices =
        task_id_of(&call(&server, agent, alice, false, message("message/send", None)).await);

    let get = |user: Uuid, name: &str| {
        server
            .client
            .get(server.url(&format!("/api/agents/{agent}/v1/tasks/{alices}")))
            .bearer_auth(common::sign_token(&user.to_string(), name, false, "member"))
            .send()
    };
    for (user, name) in [(mallory, "task-rest-mallory"), (alice, "task-rest-alice")] {
        assert_eq!(get(user, name).await.unwrap().status(), 404, "{name}");
    }
    assert_eq!(task_calls.load(Ordering::SeqCst), 0);
    let response = get(owner, "task-rest-owner").await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(task_calls.load(Ordering::SeqCst), 1);

    let batch = json!([task_method("tasks/get", &alices)]);
    let token = common::sign_token(&mallory.to_string(), "task-rest-mallory", false, "member");
    let reply: Value = server
        .client
        .post(server.url(&format!("/api/agents/{agent}")))
        .bearer_auth(token)
        .json(&batch)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["error"]["code"], -32600, "{reply}");
    assert_eq!(
        task_calls.load(Ordering::SeqCst),
        1,
        "the batch never reached the agent"
    );

    server.cleanup().await;
}
