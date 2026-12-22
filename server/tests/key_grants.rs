//! The gateway's key-grant seam, end to end through the mounted LLM router.
//!
//! A `KeyGrants` host may answer a call with a key, provider and model of its own
//! (`Granted`), refuse it (`Refused`), or leave it to the caller's own configuration
//! (`NotGranted`, what `NoKeyGrants` always says). What the router's unit tests cannot reach is
//! the wiring: that `AppState.key_grants` is the one the mounted router asks, with what, for
//! which calls, and that the answer decides the key the upstream sees, the status and body the
//! caller gets, and the usage row written. That is what this file covers, with a recording fake
//! host and a stub upstream.
//!
//! Every test is `#[serial]`: `GatewayConfig::from_env()` is read once when the app boots, so the
//! upstream stub's address has to be in the environment before the server starts.
//!
//!   cargo test -p nasiko-server --test key_grants -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::TestServer;
use mockito::Matcher;
use nasiko_llm_router::error::GatewayError;
use nasiko_llm_router::grants::{
    CallKind, GrantAnswer, GrantChoices, GrantOutlook, GrantRefusal, GrantRequest, GrantSummary,
    KeyFailure, KeyGrant, KeyGrantRef, KeyGrants,
};
use serde_json::json;
use serial_test::serial;
use uuid::Uuid;

const JWT_SECRET: &str = "key-grants-test-secret";
const PLATFORM_KEY: &str = "sk-platform-test";
const GRANT_KEY: &str = "sk-granted-test";
const GRANT_MODEL: &str = "gpt-4.1-mini";
const CALL_MODEL: &str = "gpt-4o-mini";
const COUNT_MODEL: &str = "claude-3-5-haiku-latest";

// ─── The fake host ───────────────────────────────────────────────────────────

/// One `grant_for` call, owned so it outlives the borrow the gateway lent.
#[derive(Debug, Clone, PartialEq)]
struct Asked {
    agent_id: Uuid,
    billed_user: Option<Uuid>,
    flow_id: Option<String>,
    kind: CallKind,
    provider_hint: Option<String>,
    model_hint: Option<String>,
}

impl From<&GrantRequest<'_>> for Asked {
    fn from(request: &GrantRequest<'_>) -> Self {
        Self {
            agent_id: request.agent_id,
            billed_user: request.billed_user,
            flow_id: request.flow_id.map(str::to_string),
            kind: request.kind,
            provider_hint: request.provider_hint.map(str::to_string),
            model_hint: request.model_hint.map(str::to_string),
        }
    }
}

/// Records every question and answers each with `answer()`. A closure rather than a value
/// because `GrantAnswer` is not `Clone` (a `KeyGrant` must not be copied around freely).
struct FakeGrants {
    answer: Box<dyn Fn() -> GrantAnswer + Send + Sync>,
    /// What `outlook_for` says; what the config routes and the harness profile ask.
    outlook: Box<dyn Fn() -> GrantOutlook + Send + Sync>,
    asked: Mutex<Vec<Asked>>,
    outlooks_asked: Mutex<Vec<(Uuid, Uuid)>>,
}

impl FakeGrants {
    fn answering(answer: impl Fn() -> GrantAnswer + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            answer: Box::new(answer),
            outlook: Box::new(|| GrantOutlook::NotGranted),
            asked: Mutex::new(Vec::new()),
            outlooks_asked: Mutex::new(Vec::new()),
        })
    }

    /// A host that only has an outlook to give: what the llm-config routes and the harness
    /// profile ask, never the gateway's per-call question.
    fn with_outlook(outlook: impl Fn() -> GrantOutlook + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            answer: Box::new(|| GrantAnswer::NotGranted),
            outlook: Box::new(outlook),
            asked: Mutex::new(Vec::new()),
            outlooks_asked: Mutex::new(Vec::new()),
        })
    }

    fn outlooks_asked(&self) -> Vec<(Uuid, Uuid)> {
        self.outlooks_asked.lock().unwrap().clone()
    }

    fn not_granting() -> Arc<Self> {
        Self::answering(|| GrantAnswer::NotGranted)
    }

    fn granting(record: serde_json::Value) -> Arc<Self> {
        Self::answering(move || {
            GrantAnswer::Granted(KeyGrant {
                reference: KeyGrantRef {
                    grant_id: Uuid::new_v4(),
                    key_id: Uuid::new_v4(),
                },
                provider: "openai".into(),
                model: GRANT_MODEL.into(),
                api_key: GRANT_KEY.into(),
                end_user: "person-1".into(),
                record: record.clone(),
            })
        })
    }

    fn refusing(code: &'static str, on: &'static str) -> Arc<Self> {
        Self::answering(move || {
            GrantAnswer::Refused(GrantRefusal {
                code,
                on,
                message: "the key is paused".into(),
            })
        })
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyGrants for FakeGrants {
    async fn grant_for(&self, request: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError> {
        self.asked.lock().unwrap().push(Asked::from(request));
        Ok((self.answer)())
    }

    async fn outlook_for(
        &self,
        agent: Uuid,
        user: Uuid,
        _: Option<&str>,
    ) -> Result<GrantOutlook, GatewayError> {
        self.outlooks_asked.lock().unwrap().push((agent, user));
        Ok((self.outlook)())
    }

    async fn choices_for(&self, _: Option<Uuid>, _: Uuid) -> Result<GrantChoices, GatewayError> {
        Ok(GrantChoices::None)
    }

    async fn key_failed(&self, _: KeyGrantRef, _: KeyFailure) {}
}

// ─── Seeding, tokens, the upstream ───────────────────────────────────────────

async fn seed_user(server: &TestServer, name: &str) -> Uuid {
    sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
        .bind(name)
        .bind(format!("{name}@test.local"))
        .fetch_one(&server.db)
        .await
        .expect("seed user")
}

async fn seed_agent(server: &TestServer, owner_id: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) \
         VALUES ($1, $2, 'nasiko/echo:1.0.0', 'running') RETURNING id",
    )
    .bind(name)
    .bind(owner_id)
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

/// A coding agent runs outside flows: its calls need no traceparent and bill its owner.
async fn seed_coding_agent(
    server: &TestServer,
    owner_id: Uuid,
    name: &str,
    integration: &str,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, coding_agent_integration_id) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(name)
    .bind(owner_id)
    .bind(integration)
    .fetch_one(&server.db)
    .await
    .expect("seed coding agent")
}

fn agent_jwt(agent_id: Uuid, owner: &str) -> String {
    nasiko_llm_router::auth::mint_agent_token(
        &agent_id.to_string(),
        owner,
        JWT_SECRET,
        3600,
        jsonwebtoken::Algorithm::HS256,
    )
    .expect("mint agent token")
}

fn eval_jwt(agent_id: Uuid, owner_id: Uuid) -> String {
    nasiko_llm_router::auth::mint_eval_token(
        &agent_id.to_string(),
        &owner_id.to_string(),
        JWT_SECRET,
        3600,
        jsonwebtoken::Algorithm::HS256,
        &nasiko_llm_router::auth::EvalScope {
            attempt: "run-1:task-1:1".into(),
            llm_config_id: None,
        },
    )
    .expect("mint eval token")
}

fn session_jwt(agent_id: Uuid, user_id: Uuid) -> String {
    nasiko_session_token::mint_session_token(
        &nasiko_session_token::SessionTokenInput {
            agent_id: agent_id.to_string(),
            user_id: user_id.to_string(),
            session_id: "ctx-1".into(),
            flow_id: Uuid::new_v4().simple().to_string(),
        },
        JWT_SECRET,
        3600,
        jsonwebtoken::Algorithm::HS256,
    )
    .expect("mint session token")
    .token
}

/// Point both built-in providers at a stub and give the platform a key for each, before the app
/// reads its config. Returns the stub so the caller keeps it alive and adds its mocks.
async fn stub_upstream() -> mockito::ServerGuard {
    let upstream = mockito::Server::new_async().await;
    // SAFETY: serialized by #[serial] within this test binary.
    unsafe {
        std::env::set_var("OPENAI_BASE_URL", upstream.url());
        std::env::set_var("ANTHROPIC_BASE_URL", upstream.url());
        std::env::set_var("AGENT_JWT_SECRET", JWT_SECRET);
        std::env::set_var("PLATFORM_OPENAI_API_KEY", PLATFORM_KEY);
        std::env::set_var("PLATFORM_ANTHROPIC_API_KEY", "sk-ant-platform-test");
    }
    upstream
}

/// A chat-completions mock that only matches a call made with `key` for `model`, so the test
/// fails on the mock's own hit count if the upstream saw anything else.
async fn chat_mock(
    upstream: &mut mockito::ServerGuard,
    key: &str,
    model: &str,
    hits: usize,
) -> mockito::Mock {
    upstream
        .mock("POST", "/v1/chat/completions")
        .match_header("authorization", format!("Bearer {key}").as_str())
        .match_body(Matcher::PartialJson(json!({ "model": model })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,
                "model":"gpt-4o-mini",
                "choices":[{"index":0,"message":{"role":"assistant","content":"hi"},
                            "finish_reason":"stop"}],
                "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#,
        )
        .expect(hits)
        .create_async()
        .await
}

fn chat_body() -> serde_json::Value {
    json!({ "model": CALL_MODEL, "messages": [{"role": "user", "content": "hello"}] })
}

fn responses_body() -> serde_json::Value {
    json!({ "model": CALL_MODEL, "input": "hello" })
}

fn count_body() -> serde_json::Value {
    json!({ "model": COUNT_MODEL, "messages": [{"role": "user", "content": "hello"}] })
}

async fn post_llm(
    server: &TestServer,
    path: &str,
    bearer: &str,
    traceparent: Option<&str>,
    body: &serde_json::Value,
) -> reqwest::Response {
    let mut req = server
        .client
        .post(server.url(path))
        .bearer_auth(bearer)
        .json(body);
    if let Some(tp) = traceparent {
        req = req.header("traceparent", tp);
    }
    req.send().await.expect("llm request")
}

/// The usage row is written fire-and-forget (`usage::spawn_log`), so poll for it.
async fn wait_for_usage_metadata(server: &TestServer, agent_id: Uuid) -> serde_json::Value {
    for _ in 0..50 {
        let row: Option<serde_json::Value> = sqlx::query_scalar(
            "SELECT metadata FROM trace_usage \
              WHERE agent_id = $1 AND priced_by = 'router' \
              ORDER BY materialized_at DESC LIMIT 1",
        )
        .bind(agent_id)
        .fetch_optional(&server.db)
        .await
        .expect("query trace_usage");
        if let Some(metadata) = row {
            return metadata;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("no usage row was written for agent {agent_id}");
}

async fn usage_row_count(server: &TestServer, agent_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM trace_usage WHERE agent_id = $1 AND priced_by = 'router'",
    )
    .bind(agent_id)
    .fetch_one(&server.db)
    .await
    .expect("count trace_usage")
}

// ─── Granted ─────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn granted_key_and_model_reach_the_upstream() {
    let mut upstream = stub_upstream().await;
    // Only a call made with the grant's key for the grant's model matches this mock.
    let granted_call = chat_mock(&mut upstream, GRANT_KEY, GRANT_MODEL, 1).await;
    let grants = FakeGrants::granting(json!({"vk": "vk-1"}));
    let server = TestServer::start_with_key_grants(grants.clone()).await;

    let owner = seed_user(&server, "kg-granted-owner").await;
    let chatting_user = seed_user(&server, "kg-granted-user").await;
    let agent = seed_agent(&server, owner, "kg-granted-agent").await;
    let (flow_id, traceparent) = common::open_flow(&server.db, chatting_user, agent).await;

    let res = post_llm(
        &server,
        "/v1/chat/completions",
        &agent_jwt(agent, &owner.to_string()),
        Some(&traceparent),
        &chat_body(),
    )
    .await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    granted_call.assert_async().await;

    // The seam is asked who the run is for and which model the call names, not what the caller's
    // own configuration would pick.
    assert_eq!(
        grants.asked(),
        vec![Asked {
            agent_id: agent,
            billed_user: Some(chatting_user),
            flow_id: Some(flow_id),
            kind: CallKind::Model,
            provider_hint: Some("openai".into()),
            model_hint: Some(CALL_MODEL.into()),
        }]
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn not_granted_resolves_as_today() {
    let mut upstream = stub_upstream().await;
    // Today's key and model: the platform's key, and the model the call names.
    let own_call = chat_mock(&mut upstream, PLATFORM_KEY, CALL_MODEL, 1).await;
    let grants = FakeGrants::not_granting();
    let server = TestServer::start_with_key_grants(grants.clone()).await;

    // The owner chats with their own agent: a different caller would run on their own default
    // config (`NoSharedUserConfig`), which is today's rule and not what this test is about.
    let owner = seed_user(&server, "kg-plain-owner").await;
    let agent = seed_agent(&server, owner, "kg-plain-agent").await;
    let (_, traceparent) = common::open_flow(&server.db, owner, agent).await;

    let res = post_llm(
        &server,
        "/v1/chat/completions",
        &agent_jwt(agent, &owner.to_string()),
        Some(&traceparent),
        &chat_body(),
    )
    .await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    own_call.assert_async().await;
    assert_eq!(grants.asked().len(), 1, "the seam is asked once per call");

    let metadata = wait_for_usage_metadata(&server, agent).await;
    assert_eq!(
        metadata["key_source"], "platform",
        "a call on the platform's key keeps its label"
    );
    assert!(
        metadata.get("grant").is_none(),
        "a call that was not granted carries no grant record: {metadata}"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn usage_row_carries_granted_source_and_record() {
    let mut upstream = stub_upstream().await;
    let _granted_call = chat_mock(&mut upstream, GRANT_KEY, GRANT_MODEL, 1).await;
    let record = json!({"vk": "vk-1", "chain": ["org", "unit"], "n": 3});
    let server = TestServer::start_with_key_grants(FakeGrants::granting(record.clone())).await;

    let owner = seed_user(&server, "kg-row-owner").await;
    let chatting_user = seed_user(&server, "kg-row-user").await;
    let agent = seed_agent(&server, owner, "kg-row-agent").await;
    let (_, traceparent) = common::open_flow(&server.db, chatting_user, agent).await;

    let res = post_llm(
        &server,
        "/v1/chat/completions",
        &agent_jwt(agent, &owner.to_string()),
        Some(&traceparent),
        &chat_body(),
    )
    .await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);

    let metadata = wait_for_usage_metadata(&server, agent).await;
    assert_eq!(metadata["key_source"], "granted");
    assert_eq!(
        metadata["grant"], record,
        "the record is written as the host gave it, untouched"
    );

    server.cleanup().await;
}

// ─── Refused ─────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn refused_is_403_with_code_and_on() {
    // No mock at all: a refused call must never reach the upstream.
    let _upstream = stub_upstream().await;
    let server =
        TestServer::start_with_key_grants(FakeGrants::refusing("key_paused", "agent")).await;

    let owner = seed_user(&server, "kg-refused-owner").await;
    let chatting_user = seed_user(&server, "kg-refused-user").await;
    let agent = seed_agent(&server, owner, "kg-refused-agent").await;
    let (_, traceparent) = common::open_flow(&server.db, chatting_user, agent).await;
    let bearer = agent_jwt(agent, &owner.to_string());

    // The chat-completions shape.
    let res = post_llm(
        &server,
        "/v1/chat/completions",
        &bearer,
        Some(&traceparent),
        &chat_body(),
    )
    .await;
    assert_eq!(res.status(), 403);
    let body: serde_json::Value = res.json().await.expect("chat refusal body");
    assert_eq!(body["error"]["code"], "key_paused", "{body}");
    assert_eq!(body["error"]["on"], "agent", "{body}");
    assert_eq!(body["error"]["message"], "the key is paused", "{body}");

    // The Responses shape. Its own error builder, so it is checked on its own.
    let res = post_llm(
        &server,
        "/v1/responses",
        &bearer,
        Some(&traceparent),
        &responses_body(),
    )
    .await;
    assert_eq!(res.status(), 403);
    let body: serde_json::Value = res.json().await.expect("responses refusal body");
    assert_eq!(body["error"]["code"], "key_paused", "{body}");
    assert_eq!(body["error"]["on"], "agent", "{body}");

    assert_eq!(
        usage_row_count(&server, agent).await,
        0,
        "a refused call spends nothing and is billed to no one"
    );

    // `GrantRefusedMark` is a response extension, which does not survive HTTP: it is tested on
    // the responses themselves in `oss/llm-router` (`error.rs`, `handlers/responses.rs`).
    server.cleanup().await;
}

// ─── Calls the seam is not asked about ───────────────────────────────────────

#[tokio::test]
#[serial]
async fn eval_attempt_does_not_ask() {
    let mut upstream = stub_upstream().await;
    let _own_chat = chat_mock(&mut upstream, PLATFORM_KEY, CALL_MODEL, 1).await;
    // A host that refuses everything it is asked: were it asked, both calls below would be 403.
    let grants = FakeGrants::refusing("key_paused", "caller");
    let server = TestServer::start_with_key_grants(grants.clone()).await;

    let owner = seed_user(&server, "kg-eval-owner").await;
    let agent = seed_coding_agent(&server, owner, "kg-eval-agent", "eval").await;
    let bearer = eval_jwt(agent, owner);

    let chat = post_llm(&server, "/v1/chat/completions", &bearer, None, &chat_body()).await;
    assert_eq!(chat.status(), 200, "{:?}", chat.text().await);
    let count = post_llm(
        &server,
        "/v1/messages/count_tokens",
        &bearer,
        None,
        &count_body(),
    )
    .await;
    // What a count does on the caller's own config is not this test's business (here the
    // platform's default provider is not Anthropic, so it is a 501); it is not the 403 a host that
    // was asked would have answered.
    assert_ne!(count.status(), 403, "{:?}", count.text().await);

    assert!(
        grants.asked().is_empty(),
        "a replay-eval attempt runs on the config its token names and is never asked: {:?}",
        grants.asked()
    );

    server.cleanup().await;
}

// ─── Who is asked about ──────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn token_without_owner_asks_with_no_billed_user() {
    let _upstream = stub_upstream().await;
    let grants = FakeGrants::refusing("person_unknown", "caller");
    let server = TestServer::start_with_key_grants(grants.clone()).await;

    let owner = seed_user(&server, "kg-noowner-owner").await;
    let agent = seed_coding_agent(&server, owner, "kg-noowner-agent", "claude").await;
    // A token with an empty owner claim is the one a token "with no owner" can be: a non-empty
    // claim that is not the agent's owner is refused at authentication, before the seam.
    let bearer = agent_jwt(agent, "");

    let res = post_llm(&server, "/v1/chat/completions", &bearer, None, &chat_body()).await;
    assert_eq!(res.status(), 403, "the fake refuses what it is asked");

    assert_eq!(
        grants.asked(),
        vec![Asked {
            agent_id: agent,
            billed_user: None,
            flow_id: None,
            kind: CallKind::Model,
            provider_hint: Some("openai".into()),
            model_hint: Some(CALL_MODEL.into()),
        }]
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn token_count_asks_with_token_count_kind() {
    let _upstream = stub_upstream().await;
    let grants = FakeGrants::refusing("key_paused", "caller");
    let server = TestServer::start_with_key_grants(grants.clone()).await;

    let owner = seed_user(&server, "kg-count-owner").await;
    let session_user = seed_user(&server, "kg-count-session-user").await;
    let agent = seed_agent(&server, owner, "kg-count-agent").await;

    // An agent token: the person a count is for is the token's owner, and with no flow to read
    // there is no flow id to give.
    let res = post_llm(
        &server,
        "/v1/messages/count_tokens",
        &agent_jwt(agent, &owner.to_string()),
        None,
        &count_body(),
    )
    .await;
    assert_eq!(res.status(), 403, "the fake refuses what it is asked");

    // A session token: the person is the session's user, not the agent's owner.
    let res = post_llm(
        &server,
        "/v1/messages/count_tokens",
        &session_jwt(agent, session_user),
        None,
        &count_body(),
    )
    .await;
    assert_eq!(res.status(), 403, "the fake refuses what it is asked");

    let counts = |billed_user| Asked {
        agent_id: agent,
        billed_user: Some(billed_user),
        flow_id: None,
        kind: CallKind::TokenCount,
        provider_hint: Some("anthropic".into()),
        model_hint: Some(COUNT_MODEL.into()),
    };
    assert_eq!(grants.asked(), vec![counts(owner), counts(session_user)]);

    server.cleanup().await;
}

// ─── A harness with no config of its own ────────────────────────────────────────

fn summary() -> GrantOutlook {
    GrantOutlook::Granted(GrantSummary {
        provider: "openai".into(),
        model: GRANT_MODEL.into(),
    })
}

fn refusal() -> GrantOutlook {
    GrantOutlook::Refused(GrantRefusal {
        code: "key_paused",
        on: "caller",
        message: "the key is paused".into(),
    })
}

async fn seed_config(server: &TestServer, owner: Uuid, model: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO llm_configs (created_by, name, provider, model, is_default) \
         VALUES ($1, $2, 'anthropic', $3, true) RETURNING id",
    )
    .bind(owner)
    .bind(format!("cfg-{}", Uuid::new_v4()))
    .bind(model)
    .fetch_one(&server.db)
    .await
    .expect("seed llm config")
}

async fn get_llm_config(server: &TestServer, owner: Uuid, agent: Uuid) -> (u16, serde_json::Value) {
    let res = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/agents/{agent}/llm-config"))),
        &owner.to_string(),
        "u",
    )
    .send()
    .await
    .expect("get llm-config");
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or_default())
}

#[tokio::test]
#[serial]
async fn a_grant_is_reported_before_a_config() {
    let grants = FakeGrants::with_outlook(summary);
    let server = TestServer::start_with_key_grants(grants.clone()).await;
    let owner = seed_user(&server, "kg-harness-granted").await;
    let agent = seed_coding_agent(&server, owner, "kg-harness-granted-agent", "claude").await;
    // The person has a default config too: the grant still wins and the config is not in use.
    seed_config(&server, owner, "claude-sonnet-4-5").await;

    let (status, body) = get_llm_config(&server, owner, agent).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(
        body["data"]["granted"],
        json!({"provider": "openai", "model": GRANT_MODEL})
    );
    assert!(body["data"]["llm_config"].is_null(), "{body}");
    assert_eq!(body["data"]["source"], "none");
    // The billed person of a coding agent is its owner.
    assert_eq!(grants.outlooks_asked(), vec![(agent, owner)]);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_grant_alone_is_enough_with_no_config() {
    let server = TestServer::start_with_key_grants(FakeGrants::with_outlook(summary)).await;
    let owner = seed_user(&server, "kg-harness-no-config").await;
    let agent = seed_coding_agent(&server, owner, "kg-harness-no-config-agent", "codex").await;

    let (status, body) = get_llm_config(&server, owner, agent).await;

    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["granted"]["model"], GRANT_MODEL);
    assert!(body["data"]["llm_config"].is_null());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_refusing_grant_is_reported_in_the_error_shape() {
    let server = TestServer::start_with_key_grants(FakeGrants::with_outlook(refusal)).await;
    let owner = seed_user(&server, "kg-harness-refused").await;
    let agent = seed_coding_agent(&server, owner, "kg-harness-refused-agent", "claude").await;
    // A config the gateway will not read must not be shown in its place.
    seed_config(&server, owner, "claude-sonnet-4-5").await;

    let (status, body) = get_llm_config(&server, owner, agent).await;

    assert_eq!(status, 403, "{body}");
    assert_eq!(body["code"], "key_paused");
    assert_eq!(body["on"], "caller");
    assert_eq!(body["error"], "the key is paused");
    assert!(body.get("data").is_none(), "no config is shown: {body}");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn no_grant_gives_todays_answer() {
    let grants = FakeGrants::with_outlook(|| GrantOutlook::NotGranted);
    let server = TestServer::start_with_key_grants(grants.clone()).await;
    let owner = seed_user(&server, "kg-harness-none").await;
    let agent = seed_coding_agent(&server, owner, "kg-harness-none-agent", "claude").await;

    // No config either: today's answer is a null config and no `granted` field at all.
    let (status, body) = get_llm_config(&server, owner, agent).await;
    assert_eq!(status, 200, "{body}");
    assert!(body["data"]["llm_config"].is_null());
    assert_eq!(body["data"]["source"], "none");
    assert!(body["data"].get("granted").is_none(), "{body}");

    // With a default config it is reported as the owner's default, as before.
    seed_config(&server, owner, "claude-sonnet-4-5").await;
    let (status, body) = get_llm_config(&server, owner, agent).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["llm_config"]["model"], "claude-sonnet-4-5");
    assert!(body["data"].get("granted").is_none(), "{body}");
    assert_eq!(grants.outlooks_asked().len(), 2);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_refusing_grant_leaves_a_config_change_unwritten() {
    let server = TestServer::start_with_key_grants(FakeGrants::with_outlook(refusal)).await;
    let owner = seed_user(&server, "kg-harness-patch").await;
    let agent = seed_coding_agent(&server, owner, "kg-harness-patch-agent", "claude").await;
    let config = seed_config(&server, owner, "claude-sonnet-4-5").await;

    let res = common::as_member(
        server
            .client
            .patch(server.url(&format!("/api/agents/{agent}/llm-config"))),
        &owner.to_string(),
        "u",
    )
    .json(&json!({ "llm_config_id": config }))
    .send()
    .await
    .expect("patch llm-config");
    assert_eq!(res.status(), 403);

    let attached: Option<Uuid> =
        sqlx::query_scalar("SELECT llm_config_id FROM agents WHERE id = $1")
            .bind(agent)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(attached, None, "a refused change writes nothing");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_session_profile_uses_the_grants_model() {
    use nasiko_server::sessions::profile::{ModelSource, model_choice_for_agent};

    let server = TestServer::start_with_key_grants(FakeGrants::not_granting()).await;
    let owner = seed_user(&server, "kg-profile").await;
    let agent = seed_coding_agent(&server, owner, "kg-profile-agent", "claude").await;
    seed_config(&server, owner, "claude-sonnet-4-5").await;
    let gateway = nasiko_llm_router::GatewayConfig::from_env();

    let choose = |grants: Arc<FakeGrants>| {
        let db = server.db.clone();
        let gateway = gateway.clone();
        async move {
            model_choice_for_agent(&db, grants.as_ref(), agent, owner, None, &gateway).await
        }
    };

    let granted = choose(FakeGrants::with_outlook(summary)).await;
    assert_eq!(granted.source, ModelSource::Granted);
    assert_eq!(
        (granted.provider.as_str(), granted.model.as_str()),
        ("openai", GRANT_MODEL)
    );

    // A refusing grant falls through to the config: the router is what refuses the turn.
    let refused = choose(FakeGrants::with_outlook(refusal)).await;
    assert_eq!(refused.source, ModelSource::Configured);
    assert_eq!(refused.model, "claude-sonnet-4-5");

    // No grant: today's answer.
    let none = choose(FakeGrants::not_granting()).await;
    assert_eq!(none.source, ModelSource::Configured);
    assert_eq!(none.model, "claude-sonnet-4-5");

    server.cleanup().await;
}
