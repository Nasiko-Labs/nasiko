//! A connector whose server says its tools changed is re-synced: a tool it added is in the
//! catalog, with its annotations.
//!
//! The listener starts after a user's own successful call to the connector, and hears the
//! server's `notifications/tools/list_changed` on its server-to-client event stream.
//!
//!   cargo test -p nasiko-server --test mcp_tools_list_changed -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::header;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use nasiko_mcp_gateway::types::connector_prefix;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::broadcast;
use uuid::Uuid;

const FIRST_TOOL: &str = "lookup";
const NEW_TOOL: &str = "created";

const LIST_CHANGED: &str = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;

/// The tools the stub lists now, the event stream it serves, and how many listeners opened it.
#[derive(Clone)]
struct Stub {
    tools: Arc<Mutex<Vec<Value>>>,
    events: broadcast::Sender<String>,
    streams_opened: Arc<Mutex<usize>>,
}

impl Stub {
    fn set_tools(&self, tools: Vec<Value>) {
        *self.tools.lock().unwrap() = tools;
    }

    fn announce_change(&self) {
        let _ = self.events.send(LIST_CHANGED.to_string());
    }

    fn streams_opened(&self) -> usize {
        *self.streams_opened.lock().unwrap()
    }
}

fn tool(name: &str, annotations: Value) -> Value {
    json!({"name": name, "description": name, "inputSchema": {"type": "object"}, "annotations": annotations})
}

async fn rpc(State(stub): State<Stub>, Json(body): Json<Value>) -> Json<Value> {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    match body.get("method").and_then(Value::as_str).unwrap_or("") {
        "tools/list" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"tools": stub.tools.lock().unwrap().clone()},
        })),
        "tools/call" => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "result": {"content": [{"type": "text", "text": "ok"}]},
        })),
        other => Json(json!({
            "jsonrpc": "2.0", "id": id,
            "error": {"code": -32601, "message": format!("stub: method not found: {other}")},
        })),
    }
}

/// The server-to-client stream: every announced event, as one SSE frame.
async fn event_stream(State(stub): State<Stub>) -> Response {
    *stub.streams_opened.lock().unwrap() += 1;
    let mut rx = stub.events.subscribe();
    let frames = async_stream::stream! {
        while let Ok(data) = rx.recv().await {
            yield Ok::<_, std::convert::Infallible>(format!("data: {data}\n\n"));
        }
    };
    (
        [(header::CONTENT_TYPE, "text/event-stream")],
        Body::from_stream(frames),
    )
        .into_response()
}

async fn start_stub(tools: Vec<Value>) -> (String, Stub) {
    let stub = Stub {
        tools: Arc::new(Mutex::new(tools)),
        events: broadcast::channel(16).0,
        streams_opened: Arc::new(Mutex::new(0)),
    };
    let app = Router::new()
        .route("/", post(rpc).get(event_stream))
        .with_state(stub.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://127.0.0.1:{port}/"), stub)
}

async fn init_admin(server: &common::TestServer) -> (String, Uuid) {
    let v: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = v["user_id"].as_str().unwrap().to_string();
    (id.clone(), Uuid::parse_str(&id).unwrap())
}

/// `(tool_name, annotations)` of a connector's catalog, by name.
async fn catalog(db: &sqlx::PgPool, connector: Uuid) -> Vec<(String, Option<Value>)> {
    sqlx::query_as(
        "SELECT tool_name, annotations FROM mcp_connector_tools \
         WHERE connector_id = $1 ORDER BY tool_name",
    )
    .bind(connector)
    .fetch_all(db)
    .await
    .unwrap()
}

/// Poll until `done` holds of the catalog, or fail with what it last was.
async fn wait_for_catalog(
    db: &sqlx::PgPool,
    connector: Uuid,
    what: &str,
    done: impl Fn(&[(String, Option<Value>)]) -> bool,
) -> Vec<(String, Option<Value>)> {
    let mut last = Vec::new();
    for _ in 0..150 {
        last = catalog(db, connector).await;
        if done(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("catalog never {what}; it was {last:?}");
}

#[tokio::test]
#[serial]
async fn a_tool_the_server_adds_is_picked_up_on_its_notification() {
    let server = common::TestServer::start_with(|c| c.mcp_list_changed_max_streams = 8).await;
    let (owner_id, owner) = init_admin(&server).await;
    let agent_id: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) VALUES ('tool-agent', $1, 'x:1', 'stopped') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .unwrap();

    // SAFETY: serialized by `#[serial]`, as in mcp_e2e_agent_flow.rs.
    unsafe { std::env::set_var("MCP_ALLOW_PRIVATE_URLS", "true") };
    let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
    let (backend_url, stub) = start_stub(vec![tool(FIRST_TOOL, read_only.clone())]).await;
    let res = common::as_superuser(
        server.client.post(server.url("/api/mcp/connectors")),
        &owner_id,
        "admin",
    )
    .json(&json!({"name": "changing-stub", "url": backend_url}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 201);
    let body: Value = res.json().await.unwrap();
    let connector = Uuid::parse_str(body["data"]["connector_id"].as_str().unwrap()).unwrap();

    // Connectors are off per agent until toggled on; doing so also fills an empty catalog.
    let res = common::as_superuser(
        server.client.put(server.url(&format!(
            "/api/mcp/agents/{agent_id}/connectors/{connector}"
        ))),
        &owner_id,
        "admin",
    )
    .json(&json!({"enabled": true}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let res = common::as_superuser(
        server
            .client
            .put(server.url(&format!("/api/mcp/agents/{agent_id}/tools"))),
        &owner_id,
        "admin",
    )
    .json(&json!({"rules": [
        {"connector_id": connector, "tool_pattern": FIRST_TOOL, "stance": "allow"},
    ]}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);

    // The catalog is filled with the connector's one tool, its annotations kept as sent.
    // A row and its annotations are written by two statements, so wait for both.
    let first = wait_for_catalog(&server.db, connector, "filled with annotations", |c| {
        c.len() == 1 && c[0].1.is_some()
    })
    .await;
    assert_eq!(first[0].0, FIRST_TOOL);
    assert_eq!(first[0].1, Some(read_only.clone()), "kept as sent");

    // A user's own call to the connector starts the listener.
    let token = common::mint_gateway_token(&server.db, agent_id).await;
    let (_flow, traceparent) = common::open_flow(&server.db, owner, agent_id).await;
    let res = server
        .client
        .post(server.url("/api/mcp"))
        .bearer_auth(&token)
        .header("traceparent", &traceparent)
        .json(&json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": format!("{}__{FIRST_TOOL}", connector_prefix(connector)), "arguments": {}},
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let reply: Value = res.json().await.unwrap();
    assert!(
        reply.get("error").is_none(),
        "the call must succeed: {reply}"
    );
    for _ in 0..100 {
        if stub.streams_opened() > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        stub.streams_opened(),
        1,
        "the call must have opened the event stream"
    );
    // The listener is subscribed only once the stub's handler has run; give it a beat to
    // register before announcing.
    tokio::time::sleep(Duration::from_millis(300)).await;

    // The server adds a tool and says so.
    stub.set_tools(vec![
        tool(FIRST_TOOL, read_only),
        tool(
            NEW_TOOL,
            json!({"readOnlyHint": false, "destructiveHint": false}),
        ),
    ]);
    stub.announce_change();
    let grown = wait_for_catalog(&server.db, connector, "gained the new tool", |c| {
        c.len() == 2 && c.iter().all(|t| t.1.is_some())
    })
    .await;
    let created = grown.iter().find(|t| t.0 == NEW_TOOL).unwrap();
    assert!(created.1.is_some(), "its annotations are stored");

    // SAFETY: serialized by `#[serial]`.
    unsafe { std::env::remove_var("MCP_ALLOW_PRIVATE_URLS") };
    server.cleanup().await;
}
