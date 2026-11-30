//! External agents after registration: Sync when an agent moves or its card changes, the
//! reachability probe, a renamed card, and the credential a card asks callers for, sent on every
//! forward path (the agent proxy, direct dispatch, MAF).
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test external_agent_lifecycle -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::HeaderMap,
    routing::{get, post},
};
use nasiko_types::a2a::{completed, status_event, to_sse_data};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const REPLY: &str = "answer from outside";
const SECRET: &str = "s3cret-token-for-the-agent";

/// A stand-in for an agent running outside Nasiko. Its card is whatever the test sets, with
/// `{base}` replaced by the agent's own address; it records each message and the
/// `Authorization` header it came with.
#[derive(Clone)]
struct Agent {
    base: String,
    card: Arc<Mutex<Value>>,
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// One message the agent received: its text and the `Authorization` header it came with.
type Seen = (String, Option<String>);

impl Agent {
    async fn start(card: Value) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            card: Arc::new(Mutex::new(card)),
            seen: Arc::default(),
        };
        let app = Router::new()
            .route("/.well-known/agent-card.json", get(serve_card))
            .route("/a2a", post(answer))
            .with_state(agent.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        agent
    }

    fn set_card(&self, card: Value) {
        *self.card.lock().unwrap() = card;
    }

    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().unwrap().clone()
    }

    /// The `Authorization` header of the message whose text contains `text`.
    fn auth_for(&self, text: &str) -> Option<Option<String>> {
        self.seen()
            .into_iter()
            .find(|(seen, _)| seen.contains(text))
            .map(|(_, auth)| auth)
    }
}

fn weather_card(name: &str) -> Value {
    json!({
        "name": name,
        "description": "Weather",
        "version": "1.0.0",
        "url": "{base}/a2a",
        "protocolVersion": "0.3.0",
        "capabilities": {"streaming": true},
        "skills": [{"id": "w", "name": "Weather", "description": "Weather", "tags": []}],
    })
}

async fn serve_card(State(agent): State<Agent>) -> Json<Value> {
    let card = agent.card.lock().unwrap().to_string();
    Json(serde_json::from_str(&card.replace("{base}", &agent.base)).unwrap())
}

async fn answer(
    State(agent): State<Agent>,
    headers: HeaderMap,
    body: Bytes,
) -> axum::response::Response {
    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
    let text = request["params"]["message"]["parts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|p| p["text"].as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    agent.seen.lock().unwrap().push((text, auth));
    if request["method"] == "message/send" {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"kind": "message", "role": "agent", "messageId": "m1",
                       "parts": [{"kind": "text", "text": REPLY}]},
        }))
        .into_response();
    }
    let answer = json!({"artifactUpdate": {"taskId": "t", "contextId": "c",
        "artifact": {"artifactId": "a", "parts": [{"text": REPLY}]}}});
    let done = to_sse_data(&status_event(completed("t", "c")));
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(format!(
            "data: {answer}\n\ndata: {done}\n\n"
        )))
        .unwrap()
}

use axum::response::IntoResponse;

/// A user and requests signed as them.
struct User {
    id: String,
    name: String,
}

impl User {
    async fn seed(server: &common::TestServer, name: &str) -> Self {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO users (username, email, password_hash, role) \
             VALUES ($1, $1 || '@test.local', '', 'member'::user_role) RETURNING id",
        )
        .bind(name)
        .fetch_one(&server.db)
        .await
        .unwrap();
        Self {
            id: id.to_string(),
            name: name.to_owned(),
        }
    }

    fn sign(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        common::as_member(rb, &self.id, &self.name)
    }
}

/// Sends `rb` and returns the status and the body: `data` for a success, the whole refusal
/// (`{ "error", "code" }`) otherwise.
async fn call(rb: reqwest::RequestBuilder) -> (u16, Value) {
    let res = rb.send().await.unwrap();
    let status = res.status().as_u16();
    let body: Value = res.json().await.expect("every answer is JSON");
    match body.get("data") {
        Some(data) => (status, data.clone()),
        None => {
            assert!(body["error"].is_string(), "{body}");
            (status, body)
        }
    }
}

async fn register(server: &common::TestServer, user: &User, url: &str) -> (u16, Value) {
    call(
        user.sign(server.client.post(server.url("/api/agents/external")))
            .json(&json!({"url": url})),
    )
    .await
}

async fn sync(
    server: &common::TestServer,
    user: &User,
    agent_id: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let rb = user.sign(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent_id}/sync"))),
    );
    call(match body {
        Some(body) => rb.json(&body),
        None => rb,
    })
    .await
}

/// A message through the agent proxy; returns the HTTP status.
async fn message_via_proxy(
    server: &common::TestServer,
    user: &User,
    agent_id: &str,
    text: &str,
) -> u16 {
    let res = user
        .sign(
            server
                .client
                .post(server.url(&format!("/api/agents/{agent_id}"))),
        )
        .json(&json!({
            "jsonrpc": "2.0", "id": "1", "method": "message/stream",
            "params": {"message": {
                "messageId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{"text": text}],
            }},
        }))
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let _ = res.text().await;
    status
}

async fn status_of(server: &common::TestServer, agent_id: &str) -> (String, Value) {
    sqlx::query_as("SELECT status, metadata FROM agents WHERE id = $1::uuid")
        .bind(agent_id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// An address nothing listens on.
async fn dead_address() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    address
}

// ─── Sync ────────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn a_moved_agent_is_synced_onto_its_new_address_and_keeps_its_id() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "sync-owner").await;
    let old_home = Agent::start(weather_card("Mover")).await;
    let new_home = Agent::start(weather_card("Mover")).await;

    let (status, registered) = register(&server, &user, &old_home.base).await;
    assert_eq!(status, 201, "{registered}");
    let agent_id = registered["agent_id"].as_str().unwrap().to_owned();

    // The agent moved: Sync with its new address keeps the row.
    let (status, synced) = sync(
        &server,
        &user,
        &agent_id,
        Some(json!({"url": new_home.base})),
    )
    .await;
    assert_eq!(status, 200, "{synced}");
    assert_eq!(synced["agent_id"], agent_id);
    assert_eq!(synced["status"], "running");
    assert_eq!(synced["endpoint"], format!("{}/a2a", new_home.base));
    // The card names its endpoint, which moved with it.
    assert_eq!(synced["card_changed"], true);

    // Calls now reach the new address, not the old one.
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "after the move").await,
        200
    );
    assert!(new_home.auth_for("after the move").is_some());
    assert!(old_home.auth_for("after the move").is_none());

    // Sync with no body reads the stored card URL again, and reports a changed card.
    let mut card = weather_card("Mover");
    card["description"] = json!("Weather, now with forecasts");
    new_home.set_card(card);
    let (status, resynced) = sync(&server, &user, &agent_id, None).await;
    assert_eq!(status, 200, "{resynced}");
    assert_eq!(resynced["card_changed"], true);
    let description: String =
        sqlx::query_scalar("SELECT description FROM agents WHERE id = $1::uuid")
            .bind(&agent_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(description, "Weather, now with forecasts");

    // A renamed card is a new agent: Sync refuses it.
    new_home.set_card(weather_card("Mover Two"));
    let (status, renamed) = sync(&server, &user, &agent_id, None).await;
    assert_eq!(
        (status, renamed["code"].as_str()),
        (409, Some("card_name_changed"))
    );
    new_home.set_card(weather_card("Mover"));

    // Registering the old address again is a second agent; syncing it onto the address the
    // first one holds would make two rows one, so it is refused.
    let (status, second) = register(&server, &user, &old_home.base).await;
    assert_eq!(status, 201, "{second}");
    let (status, taken) = sync(
        &server,
        &user,
        second["agent_id"].as_str().unwrap(),
        Some(json!({"url": new_home.base})),
    )
    .await;
    assert_eq!(
        (status, taken["code"].as_str()),
        (409, Some("identity_taken"))
    );

    // Only the owner syncs; to anyone else the agent does not exist.
    let stranger = User::seed(&server, "sync-stranger").await;
    let (status, hidden) = sync(&server, &stranger, &agent_id, None).await;
    assert_eq!(
        (status, hidden["code"].as_str()),
        (404, Some("agent_not_found"))
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_endpoint_that_does_not_answer_is_unreachable_until_a_sync_finds_it() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "probe-owner").await;
    let mut card = weather_card("Sleeper");
    card["url"] = json!(format!("{}/a2a", dead_address().await));
    let agent = Agent::start(card).await;

    // The preview of a new agent already says it does not answer.
    let (status, preview) = call(
        user.sign(server.client.post(server.url("/api/agents/external")))
            .json(&json!({"url": agent.base, "dry_run": true})),
    )
    .await;
    assert_eq!(status, 200, "{preview}");
    assert!(preview["agent_id"].is_null());
    assert_eq!(preview["status"], "unreachable");

    let (status, registered) = register(&server, &user, &agent.base).await;
    assert_eq!(status, 201, "{registered}");
    assert_eq!(registered["status"], "unreachable");
    let agent_id = registered["agent_id"].as_str().unwrap().to_owned();
    assert_eq!(status_of(&server, &agent_id).await.0, "unreachable");
    // Not routable: the proxy refuses rather than forwarding.
    assert_ne!(
        message_via_proxy(&server, &user, &agent_id, "while asleep").await,
        200
    );

    // The card now points at a live endpoint; Sync finds it answering.
    agent.set_card(weather_card("Sleeper"));
    let (status, synced) = sync(&server, &user, &agent_id, None).await;
    assert_eq!(status, 200, "{synced}");
    assert_eq!(synced["agent_id"], agent_id);
    assert_eq!(synced["status"], "running");
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "awake now").await,
        200
    );
    assert!(agent.auth_for("awake now").is_some());
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_relative_card_url_is_called_where_it_was_probed() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "relative-owner").await;
    // Relative to the card at `/.well-known/agent-card.json`: the agent's `/a2a`.
    let mut card = weather_card("Relative");
    card["url"] = json!("../a2a");
    let agent = Agent::start(card).await;

    let (status, registered) = register(&server, &user, &agent.base).await;
    assert_eq!(status, 201, "{registered}");
    assert_eq!(registered["status"], "running");
    let agent_id = registered["agent_id"].as_str().unwrap().to_owned();
    let path: Option<String> =
        sqlx::query_scalar("SELECT transport_path FROM agents WHERE id = $1::uuid")
            .bind(&agent_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(path.as_deref(), Some("/a2a"));
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "relative hello").await,
        200
    );
    assert!(agent.auth_for("relative hello").is_some());
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_renamed_card_is_a_new_agent_and_the_old_one_is_marked() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "rename-owner").await;
    let agent = Agent::start(weather_card("Old Name")).await;
    let (_, old) = register(&server, &user, &agent.base).await;
    let old_id = old["agent_id"].as_str().unwrap().to_owned();

    agent.set_card(weather_card("New Name"));
    let (status, new) = register(&server, &user, &agent.base).await;
    assert_eq!(status, 201, "{new}");
    assert_ne!(new["agent_id"], old["agent_id"]);
    assert_eq!(new["status"], "running");

    let (old_status, old_metadata) = status_of(&server, &old_id).await;
    assert_eq!(old_status, "unreachable");
    assert!(
        old_metadata["status_reason"]
            .as_str()
            .is_some_and(|r| r.contains("register")),
        "{old_metadata}"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn cards_nasiko_cannot_speak_to_are_refused_or_flagged() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "protocol-owner").await;

    let mut old = weather_card("Old Protocol");
    old["protocolVersion"] = json!("0.2.5");
    let agent = Agent::start(old).await;
    let (status, refused) = register(&server, &user, &agent.base).await;
    assert_eq!(
        (status, refused["code"].as_str()),
        (400, Some("unsupported_protocol"))
    );

    // A scheme Nasiko cannot send is registered but named, so the owner knows.
    let mut oauth = weather_card("OAuth Only");
    oauth["securitySchemes"] = json!({"oauth": {"type": "oauth2", "flows": {}}});
    agent.set_card(oauth);
    let (status, flagged) = register(&server, &user, &agent.base).await;
    assert_eq!(status, 201, "{flagged}");
    assert_eq!(flagged["auth"], Value::Null);
    assert_eq!(flagged["auth_unsupported"], json!(["oauth"]));
    server.cleanup().await;
}

// ─── Credential ──────────────────────────────────────────────────────────────

fn bearer_card(name: &str) -> Value {
    let mut card = weather_card(name);
    card["securitySchemes"] = json!({"token": {"type": "http", "scheme": "bearer"}});
    card["security"] = json!([{"token": []}]);
    card
}

async fn set_credential(
    server: &common::TestServer,
    user: &User,
    agent_id: &str,
    value: Value,
) -> (u16, Value) {
    call(
        user.sign(
            server
                .client
                .put(server.url(&format!("/api/agents/{agent_id}/credential"))),
        )
        .json(&value),
    )
    .await
}

/// The model a MAF run plans with: every call gets a one-step plan whose prompt is the step's
/// own task, which is all a run needs to reach its agent.
async fn stub_planner() -> mockito::ServerGuard {
    let plan = json!({"output_generation": "Say what the agent said.",
        "steps": [{"prompt": "as a workflow step", "to_extract": "the answer"}]});
    let completion = json!({"id": "c1", "object": "chat.completion", "created": 1,
        "model": "gpt-4o-mini",
        "choices": [{"index": 0, "finish_reason": "stop",
                     "message": {"role": "assistant", "content": plan.to_string()}}],
        "usage": {"prompt_tokens": 5, "completion_tokens": 5, "total_tokens": 10}});
    let mut provider = mockito::Server::new_async().await;
    provider
        .mock("POST", mockito::Matcher::Regex("/chat/completions$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(completion.to_string())
        .expect_at_least(0)
        .create_async()
        .await;
    // SAFETY: serialized by #[serial] within this test binary.
    unsafe {
        std::env::set_var("OPENAI_API_BASE", provider.url());
        std::env::set_var("PLATFORM_OPENAI_API_KEY", "sk-platform-test");
    }
    provider
}

#[tokio::test]
#[serial]
async fn the_cards_credential_is_sent_on_every_forward_and_never_shown() {
    let _provider = stub_planner().await;
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "credential-owner").await;
    let agent = Agent::start(bearer_card("Guarded")).await;

    let (status, registered) = register(&server, &user, &agent.base).await;
    assert_eq!(status, 201, "{registered}");
    assert_eq!(
        registered["auth"],
        json!({"scheme": "token", "kind": "bearer", "header": "Authorization"})
    );
    assert_eq!(registered["credential_set"], false);
    let agent_id = registered["agent_id"].as_str().unwrap().to_owned();
    let expected = format!("Bearer {SECRET}");

    // Before the owner sets it, calls go without it.
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "no credential yet").await,
        200
    );
    assert_ne!(
        agent.auth_for("no credential yet").unwrap().as_deref(),
        Some(expected.as_str())
    );

    let (status, stored) =
        set_credential(&server, &user, &agent_id, json!({"value": SECRET})).await;
    assert_eq!(status, 200, "{stored}");
    assert_eq!(stored["credential_set"], true);
    assert!(!stored.to_string().contains(SECRET));

    // The agent proxy sends it.
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "through the proxy").await,
        200
    );
    assert_eq!(
        agent.auth_for("through the proxy").unwrap().as_deref(),
        Some(expected.as_str())
    );

    // Direct dispatch sends it.
    let dispatched = user
        .sign(server.client.post(server.url("/api/orchestrator/a2a")))
        .json(&json!({
            "jsonrpc": "2.0", "id": "1", "method": "message/stream",
            "params": {
                "message": {
                    "messageId": Uuid::new_v4().to_string(),
                    "contextId": Uuid::new_v4().to_string(),
                    "role": "ROLE_USER",
                    "parts": [{"text": "by direct dispatch"}],
                },
                "metadata": {"agent_id": agent_id},
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(dispatched.status(), 200);
    let _ = dispatched.text().await;
    assert_eq!(
        agent.auth_for("by direct dispatch").unwrap().as_deref(),
        Some(expected.as_str())
    );

    // A MAF step sends it.
    let workflow: Value = user
        .sign(server.client.post(server.url("/api/maf/workflows")))
        .json(&json!({
            "name": "External step",
            "description": "One step on an external agent",
            "steps": [{"agent_id": agent_id, "task_description": "as a workflow step"}],
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let workflow_id = workflow["data"]["id"].as_str().expect("workflow created");
    let run = user
        .sign(
            server
                .client
                .post(server.url(&format!("/api/maf/workflow/{workflow_id}/run"))),
        )
        .json(&json!({"content": "as a workflow step"}))
        .send()
        .await
        .unwrap();
    assert_eq!(run.status(), 202);
    let execution: Value = run.json().await.unwrap();
    let execution_id = execution["data"]["execution_id"].as_str().unwrap();
    let mut step_auth = None;
    for _ in 0..100 {
        step_auth = agent.auth_for("as a workflow step");
        if step_auth.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let Some(step_auth) = step_auth else {
        let result = user
            .sign(
                server
                    .client
                    .get(server.url(&format!("/api/maf/workflow/result/{execution_id}"))),
            )
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        panic!("the MAF step never reached the agent; the execution: {result}");
    };
    assert_eq!(step_auth.as_deref(), Some(expected.as_str()));
    // SAFETY: as in `stub_planner`.
    unsafe {
        std::env::remove_var("OPENAI_API_BASE");
        std::env::remove_var("PLATFORM_OPENAI_API_KEY");
    }

    // The value is never returned: not by the catalog, not by registering again.
    let catalog = user
        .sign(
            server
                .client
                .get(server.url(&format!("/api/agents/{agent_id}"))),
        )
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(!catalog.contains(SECRET), "{catalog}");
    let (_, again) = register(&server, &user, &agent.base).await;
    assert_eq!(again["credential_set"], true);
    assert!(!again.to_string().contains(SECRET));
    let stored: String =
        sqlx::query_scalar("SELECT external_credential FROM agents WHERE id = $1::uuid")
            .bind(&agent_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert!(!stored.contains(SECRET), "stored encrypted");

    // Removed: calls go without it again.
    let (status, cleared) = call(
        user.sign(
            server
                .client
                .delete(server.url(&format!("/api/agents/{agent_id}/credential"))),
        ),
    )
    .await;
    assert_eq!(status, 200, "{cleared}");
    assert_eq!(cleared["credential_set"], false);
    assert_eq!(
        message_via_proxy(&server, &user, &agent_id, "after removal").await,
        200
    );
    assert_ne!(
        agent.auth_for("after removal").unwrap().as_deref(),
        Some(expected.as_str())
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn credential_refusals_use_the_standard_error_body() {
    let server = common::TestServer::start().await;
    let user = User::seed(&server, "credential-refusals").await;
    let guarded = Agent::start(bearer_card("Guarded Two")).await;
    let open = Agent::start(weather_card("Open")).await;
    let (_, guarded) = register(&server, &user, &guarded.base).await;
    let (_, open) = register(&server, &user, &open.base).await;
    let guarded = guarded["agent_id"].as_str().unwrap();
    let open = open["agent_id"].as_str().unwrap();

    let (status, body) = set_credential(&server, &user, open, json!({"value": "x"})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("no_auth_scheme"))
    );
    let (status, body) = set_credential(&server, &user, guarded, json!({"value": " "})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_credential"))
    );
    let (status, body) =
        set_credential(&server, &user, guarded, json!({"value": "line\nbreak"})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (400, Some("invalid_credential"))
    );
    let (status, body) = set_credential(&server, &user, guarded, json!({"secret": "x"})).await;
    assert_eq!((status, body["code"].as_str()), (422, Some("invalid_body")));
    let stranger = User::seed(&server, "credential-stranger").await;
    let (status, body) = set_credential(&server, &stranger, guarded, json!({"value": "x"})).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("agent_not_found"))
    );

    // A superuser who is not the owner can neither set the credential nor Sync the agent
    // (which could send the owner's messages and credential to another host).
    let admin = User::seed(&server, "credential-admin").await;
    let as_admin = |rb| common::as_superuser(rb, &admin.id, &admin.name);
    let path = |route: &str| server.url(&format!("/api/agents/{guarded}/{route}"));
    for (status, body) in [
        call(as_admin(server.client.put(path("credential"))).json(&json!({"value": "x"}))).await,
        call(as_admin(server.client.delete(path("credential")))).await,
        call(as_admin(server.client.post(path("sync")))).await,
    ] {
        assert_eq!(
            (status, body["code"].as_str()),
            (404, Some("agent_not_found"))
        );
    }
    server.cleanup().await;
}
