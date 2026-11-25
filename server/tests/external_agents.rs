//! External agents: an A2A agent that runs somewhere else, registered by the URL of its card or
//! of the agent (`POST /api/agents/external`), is routed to by the orchestrator and reached at
//! the endpoint its card names. Registering it again finds the same agent; a new card name at the
//! same endpoint is a new agent. Answers use the standard envelopes: `{ "data": … }`, and
//! `{ "error", "code" }` for a refusal.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test external_agents -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    response::IntoResponse,
    routing::{get, post},
};
use nasiko_types::a2a::{completed, status_event, to_sse_data};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const REPLY: &str = "sunny in Pune, from the external agent";

/// A stand-in for an agent running outside Nasiko: serves its card under `/.well-known/` with
/// its endpoint at `/a2a`, and answers every message there with [`REPLY`].
#[derive(Clone)]
struct ExternalAgent {
    base: String,
    card_name: Arc<Mutex<String>>,
    seen: Arc<Mutex<Vec<Value>>>,
}

impl ExternalAgent {
    async fn start(card_name: &str) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            card_name: Arc::new(Mutex::new(card_name.to_owned())),
            seen: Arc::default(),
        };
        let app = Router::new()
            .route("/.well-known/agent-card.json", get(card))
            .route("/a2a", post(answer))
            .with_state(agent.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        agent
    }

    fn rename(&self, card_name: &str) {
        *self.card_name.lock().unwrap() = card_name.to_owned();
    }

    /// The texts of every message the agent received.
    fn texts_seen(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .flat_map(|req| {
                req["params"]["message"]["parts"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
            })
            .filter_map(|part| part["text"].as_str().map(str::to_owned))
            .collect()
    }
}

async fn card(State(agent): State<ExternalAgent>) -> Json<Value> {
    let name = agent.card_name.lock().unwrap().clone();
    Json(json!({
        "name": name,
        "description": "Answers questions about the weather",
        "version": "1.0.0",
        "url": format!("{}/a2a", agent.base),
        "protocolVersion": "0.3.0",
        "capabilities": {"streaming": true},
        "skills": [{
            "id": "weather",
            "name": "Weather",
            "description": "Current weather for a city",
            "tags": ["weather"],
        }],
    }))
}

async fn answer(
    State(agent): State<ExternalAgent>,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
    agent.seen.lock().unwrap().push(request.clone());
    if request["method"] == "message/send" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"kind": "message", "role": "agent", "messageId": "m1",
                       "parts": [{"kind": "text", "text": REPLY}]},
        }))
        .into_response();
    }
    let (task, ctx) = ("external-task", "external-ctx");
    let answer = json!({"artifactUpdate": {"taskId": task, "contextId": ctx,
        "artifact": {"artifactId": "answer", "parts": [{"text": REPLY}]}}});
    let done = to_sse_data(&status_event(completed(task, ctx)));
    axum::response::Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(format!(
            "data: {answer}\n\ndata: {done}\n\n"
        )))
        .unwrap()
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

async fn register(
    server: &common::TestServer,
    user: &str,
    name: &str,
    body: Value,
) -> (reqwest::StatusCode, Value) {
    let res = common::as_member(
        server.client.post(server.url("/api/agents/external")),
        user,
        name,
    )
    .json(&body)
    .send()
    .await
    .unwrap();
    let status = res.status();
    let body: Value = res.json().await.expect("every answer is JSON");
    // A success is `{ "data": … }`; a refusal is `{ "error", "code" }`, returned whole.
    match body.get("data") {
        Some(data) => (status, data.clone()),
        None => (status, body),
    }
}

/// A routed turn: no `agent_id`, so the orchestrator picks the agent.
fn routed_message(text: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": Uuid::new_v4().to_string(),
        "method": "message/stream",
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "contextId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{ "text": text }],
            },
        },
    })
}

/// One model reply: an assistant message and why it stopped. Sent as a streamed chunk or a
/// whole completion, whichever the request asks for.
#[derive(Clone)]
struct ModelReply {
    message: Value,
    finish_reason: &'static str,
}

impl ModelReply {
    fn tool_call(tool_name: &str, message: &str) -> Self {
        let arguments = json!({ "message": message }).to_string();
        Self {
            message: json!({ "role": "assistant", "content": null, "tool_calls": [{
                "index": 0, "id": "call_1", "type": "function",
                "function": { "name": tool_name, "arguments": arguments }
            }]}),
            finish_reason: "tool_calls",
        }
    }

    fn text(text: &str) -> Self {
        Self {
            message: json!({ "role": "assistant", "content": text }),
            finish_reason: "stop",
        }
    }

    fn into_response(self, streamed: bool) -> axum::response::Response {
        let usage = json!({ "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 });
        if streamed {
            let chunk = json!({ "id": "c1", "object": "chat.completion.chunk", "created": 0,
                "model": "gpt-4o", "choices": [{ "index": 0, "delta": self.message,
                "finish_reason": self.finish_reason }], "usage": usage });
            return axum::response::Response::builder()
                .header("content-type", "text/event-stream")
                .body(axum::body::Body::from(format!(
                    "data: {chunk}\n\ndata: [DONE]\n\n"
                )))
                .unwrap();
        }
        Json(
            json!({ "id": "c1", "object": "chat.completion", "created": 0, "model": "gpt-4o",
            "choices": [{ "index": 0, "message": self.message,
            "finish_reason": self.finish_reason }], "usage": usage }),
        )
        .into_response()
    }
}

/// The orchestrator's model, stubbed: its first answer calls `tool_name` with the user's
/// question, every later one is a final answer. Records each request body.
#[derive(Clone)]
struct OrchestratorModel {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

impl OrchestratorModel {
    async fn start(tool_name: &str, question: &str) -> Self {
        let requests: Arc<Mutex<Vec<String>>> = Arc::default();
        let (seen, call, answer) = (
            requests.clone(),
            ModelReply::tool_call(tool_name, question),
            ModelReply::text(FINAL_ANSWER),
        );
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |body: String| {
                let (seen, call, answer) = (seen.clone(), call.clone(), answer.clone());
                async move {
                    let streamed =
                        serde_json::from_str::<Value>(&body).is_ok_and(|req| req["stream"] == true);
                    let first = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(body);
                        seen.len() == 1
                    };
                    if first { call } else { answer }.into_response(streamed)
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, requests }
    }

    fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }
}

const FINAL_ANSWER: &str = "The external agent says it is sunny.";

#[tokio::test]
#[serial]
async fn the_orchestrator_routes_a_turn_to_an_external_agent() {
    let question = "what is the weather in Pune?";
    let model = OrchestratorModel::start(
        &nasiko_react_agent::A2aTool::tool_name("weather-agent"),
        question,
    )
    .await;
    // SAFETY: tests here run serially (`#[serial]`), so no other thread reads the environment.
    unsafe {
        std::env::set_var("OPENAI_BASE_URL", &model.url);
        std::env::set_var("OPENAI_API_KEY", "test-key-external-route");
    }
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "external-router").await;
    let agent = ExternalAgent::start("Weather Agent").await;

    let (status, body) = register(
        &server,
        &user,
        "external-router",
        json!({ "url": agent.base }),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    assert_eq!(body["endpoint"], format!("{}/a2a", agent.base));
    let agent_id: Uuid = body["agent_id"].as_str().unwrap().parse().unwrap();
    let (kind, row_status, transport_path): (String, String, Option<String>) =
        sqlx::query_as("SELECT workload_kind, status, transport_path FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(
        (
            kind.as_str(),
            row_status.as_str(),
            transport_path.as_deref()
        ),
        ("external", "running", Some("/a2a"))
    );

    let res = common::as_member(
        server.client.post(server.url("/api/orchestrator/a2a")),
        &user,
        "external-router",
    )
    .json(&routed_message(question))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let stream = res.text().await.unwrap();
    // SAFETY: as above; later tests must not inherit the mocked model.
    unsafe {
        std::env::remove_var("OPENAI_BASE_URL");
        std::env::remove_var("OPENAI_API_KEY");
    }

    assert!(
        agent
            .texts_seen()
            .iter()
            .any(|text| text.contains(question)),
        "the external agent never got the turn: {:?}\nstream: {stream}",
        agent.texts_seen()
    );
    let requests = model.requests();
    assert_eq!(
        requests.len(),
        2,
        "the model should be asked twice: {requests:?}"
    );
    assert!(
        requests[1].contains(REPLY),
        "the agent's reply should go back to the model: {}",
        requests[1]
    );
    assert!(stream.contains(FINAL_ANSWER), "{stream}");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_agent_proxy_reaches_an_external_agent_at_its_card_endpoint() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "external-proxy").await;
    let agent = ExternalAgent::start("Proxy Weather").await;
    let (_, body) = register(
        &server,
        &user,
        "external-proxy",
        json!({ "url": agent.base }),
    )
    .await;
    let agent_id = body["agent_id"].as_str().unwrap();

    let res = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent_id}"))),
        &user,
        "external-proxy",
    )
    .json(&json!({
        "jsonrpc": "2.0",
        "id": "1",
        "method": "message/stream",
        "params": { "message": {
            "messageId": Uuid::new_v4().to_string(),
            "role": "ROLE_USER",
            "parts": [{ "text": "hello through the proxy" }],
        }},
    }))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let stream = res.text().await.unwrap();

    assert!(stream.contains(REPLY), "{stream}");
    assert!(
        agent
            .texts_seen()
            .iter()
            .any(|t| t.contains("hello through the proxy"))
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn registering_again_finds_the_same_agent_and_a_new_card_name_is_a_new_agent() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "external-identity").await;
    let agent = ExternalAgent::start("Identity Agent").await;

    let (first_status, first) = register(
        &server,
        &user,
        "external-identity",
        json!({ "url": agent.base }),
    )
    .await;
    assert_eq!(first_status, 201, "{first}");
    assert_eq!(first["name"], "identity-agent");

    // The card's own URL, spelled differently, is the same agent.
    let (again_status, again) = register(
        &server,
        &user,
        "external-identity",
        json!({ "url": format!("{}/.well-known/agent-card.json?refresh=1", agent.base) }),
    )
    .await;
    assert_eq!(again_status, 200, "{again}");
    assert_eq!(again["agent_id"], first["agent_id"]);
    assert_eq!(again["created"], false);

    // A dry run with a new name says it would be new and writes nothing.
    agent.rename("Identity Agent v2");
    let (dry_status, dry) = register(
        &server,
        &user,
        "external-identity",
        json!({ "url": agent.base, "dry_run": true }),
    )
    .await;
    assert_eq!(dry_status, 200, "{dry}");
    assert_eq!(dry["agent_id"], Value::Null);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agents WHERE workload_kind = 'external' AND deleted_at IS NULL",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(count, 1);

    // Registering the renamed card adds a second agent.
    let (renamed_status, renamed) = register(
        &server,
        &user,
        "external-identity",
        json!({ "url": agent.base }),
    )
    .await;
    assert_eq!(renamed_status, 201, "{renamed}");
    assert_ne!(renamed["agent_id"], first["agent_id"]);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_private_address_is_refused_unless_the_server_allows_it() {
    let server =
        common::TestServer::start_with(|config| config.agent_allow_private_urls = false).await;
    let user = seed_user(&server, "external-private").await;
    let agent = ExternalAgent::start("Private Agent").await;

    let (status, body) = register(
        &server,
        &user,
        "external-private",
        json!({ "url": agent.base }),
    )
    .await;

    assert_eq!(status, 400, "{body}");
    assert_eq!(body["code"], "private_address", "{body}");
    assert!(
        body["error"]
            .as_str()
            .is_some_and(|e| e.contains("private"))
    );
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM agents WHERE workload_kind = 'external'")
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(count, 0);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn refusals_carry_a_stable_code() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "external-refusals").await;
    let name = "external-refusals";

    let (status, body) = register(&server, &user, name, json!({ "url": "not a url" })).await;
    assert_eq!(
        (status.as_u16(), body["code"].as_str()),
        (400, Some("invalid_url"))
    );

    let (status, body) = register(&server, &user, name, json!({ "uri": "typo" })).await;
    assert_eq!(
        (status.as_u16(), body["code"].as_str()),
        (422, Some("invalid_body"))
    );

    // Nothing serves a card there.
    let (status, body) =
        register(&server, &user, name, json!({ "url": "http://127.0.0.1:9" })).await;
    assert_eq!(
        (status.as_u16(), body["code"].as_str()),
        (502, Some("card_unreachable"))
    );
    assert!(body["error"].is_string());
    server.cleanup().await;
}
