//! LLM router: tool-capable tier picks and immediate config changes, over a real database.
//!
//! Two failures seen against Novita: a tier pick (a greeting's small-talk model) landed on the
//! provider's cheapest model, which cannot call tools, so a tool-using agent's turn came back
//! "model features function calling not support"; and switching an agent's config did not
//! apply until the resolver cache expired, so the old provider kept answering.
//!
//!   cargo test -p nasiko-server --test router_tool_capability -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::TestServer;
use nasiko_llm_router::routing::price_gate::{GateMode, PgModelAdmission, PriceGate};
use nasiko_llm_router::routing::{PgTierRegistry, Tier, TierRegistry};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const JWT_SECRET: &str = "tool-capability-secret";
/// The provider's display name; its label (and Portkey book slug) is `acme-tools`.
const PROVIDER: &str = "Acme Tools";
const STRONG: &str = "acme/strong-70b";
const MID: &str = "acme/mid-32b";
/// The cheapest model, and the only one the listing says cannot call tools.
const TOOLLESS: &str = "acme/plain-8b";
/// Cheaper still, and not a chat model at all (an embedding model, typed the way Novita
/// types one), so no tier may ever pick it.
const VECTORS: &str = "acme/vec-1";

/// An OpenAI-compatible provider that lists capabilities the way Novita does and records
/// the model of every chat call it receives.
struct Upstream {
    server: mockito::ServerGuard,
    models: Arc<Mutex<Vec<String>>>,
}

impl Upstream {
    async fn start() -> Self {
        let mut server = mockito::Server::new_async().await;
        let models: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen = models.clone();
        server
            .mock("POST", "/v1/chat/completions")
            .match_request(move |req| {
                let body: Value = serde_json::from_slice(req.body().unwrap()).unwrap();
                seen.lock()
                    .unwrap()
                    .push(body["model"].as_str().unwrap().to_string());
                true
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": "m",
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "hola"}}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 2, "total_tokens": 12},
                })
                .to_string(),
            )
            .create_async()
            .await;
        server
            .mock("GET", "/v1/models")
            .with_status(200)
            .with_body(
                json!({"data": [
                    {"id": STRONG, "model_type": "chat", "features": ["function-calling"]},
                    {"id": MID, "model_type": "chat", "features": ["function-calling", "reasoning"]},
                    {"id": TOOLLESS, "model_type": "chat", "features": ["serverless"]},
                    {"id": VECTORS, "model_type": "embedding", "features": ["function-calling"]},
                ]})
                .to_string(),
            )
            .create_async()
            .await;
        Self { server, models }
    }

    fn base_url(&self) -> String {
        format!("{}/v1", self.server.url())
    }

    fn take(&self) -> Vec<String> {
        std::mem::take(&mut *self.models.lock().unwrap())
    }
}

/// Portkey book pricing the three models apart (cents per token), so they rank
/// STRONG > MID > TOOLLESS and the cheapest tier is the tool-less one.
fn price_book() -> String {
    let price = |input: f64| {
        json!({"pricing_config": {"pay_as_you_go": {
            "request_token": {"price": input},
            "response_token": {"price": input * 2.0},
            "cache_read_input_token": {"price": 0},
            "cache_write_input_token": {"price": 0}
        }}})
    };
    json!({
        STRONG: price(0.0001),
        MID: price(0.00003),
        TOOLLESS: price(0.000002),
        VECTORS: price(0.0000001),
    })
    .to_string()
}

/// Boots a server with the provider registered (catalog + prices synced) and returns it
/// with the provider's label. Env lives for the whole binary (`#[serial]`).
async fn boot(upstream: &Upstream, portkey: &mut mockito::ServerGuard) -> (TestServer, String) {
    portkey
        .mock("GET", "/pricing/acme-tools.json")
        .with_body(price_book())
        .create_async()
        .await;
    // SAFETY: serialized by #[serial] within this test binary.
    unsafe {
        std::env::set_var("AGENT_JWT_SECRET", JWT_SECRET);
        std::env::set_var("PORTKEY_PRICING_BASE_URL", portkey.url());
    }
    let server = TestServer::start().await;
    let admin = seed_user(&server, "tools-admin", true).await;
    let res = common::as_superuser(
        server.client.post(server.url("/api/custom-providers")),
        &admin.to_string(),
        "tools-admin",
    )
    .json(&json!({"display_name": PROVIDER, "base_url": upstream.base_url(), "api_key": "k"}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 201, "register provider");
    let body: Value = res.json().await.unwrap();
    let label = body["data"]["label"].as_str().unwrap().to_string();
    (server, label)
}

async fn seed_user(server: &TestServer, name: &str, is_superuser: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(name)
    .bind(format!("{name}@test.local"))
    .bind(is_superuser)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

#[tokio::test]
#[serial]
async fn the_catalog_records_tool_support_and_tier_picks_for_tools_skip_toolless_models() {
    let upstream = Upstream::start().await;
    let mut portkey = mockito::Server::new_async().await;
    let (server, label) = boot(&upstream, &mut portkey).await;

    let stored: Vec<(String, Option<bool>, Option<bool>)> = sqlx::query_as(
        "SELECT model, supports_tools, supports_chat FROM provider_models \
         WHERE provider = $1 ORDER BY model",
    )
    .bind(&label)
    .fetch_all(&server.db)
    .await
    .unwrap();
    assert_eq!(
        stored,
        vec![
            (MID.to_string(), Some(true), Some(true)),
            (TOOLLESS.to_string(), Some(false), Some(true)),
            (STRONG.to_string(), Some(true), Some(true)),
            (VECTORS.to_string(), Some(true), Some(false)),
        ],
        "the sync stores what the listing's `features` and `model_type` say"
    );

    let gate = Arc::new(PriceGate::new(
        Arc::new(PgModelAdmission::new(
            server.db.clone(),
            Duration::from_secs(30),
        )),
        GateMode::Enforce,
    ));
    let registry = PgTierRegistry::new(server.db.clone(), gate);
    assert_eq!(
        registry
            .model_for(&label, Tier::Tier3, false)
            .await
            .as_deref(),
        Some(TOOLLESS),
        "without tools the cheapest chat model is the cheapest tier, never the embedding model"
    );
    assert_eq!(
        registry
            .model_for(&label, Tier::Tier3, true)
            .await
            .as_deref(),
        Some(MID),
        "a request with tools never gets the model the provider says cannot call them"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn switching_an_agents_config_applies_to_its_next_call() {
    let upstream = Upstream::start().await;
    let mut portkey = mockito::Server::new_async().await;
    let (server, label) = boot(&upstream, &mut portkey).await;
    let owner = seed_user(&server, "tools-owner", false).await;
    let as_owner = |rb: reqwest::RequestBuilder| common::as_member(rb, &owner.to_string(), "o");

    let mut config_ids = Vec::new();
    for (name, model) in [("strong", STRONG), ("mid", MID)] {
        let res = as_owner(server.client.post(server.url("/api/llm-configs")))
            .json(&json!({"name": name, "provider": label, "model": model}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 201, "create {name}");
        let body: Value = res.json().await.unwrap();
        config_ids.push(body["data"]["id"].as_str().unwrap().to_string());
    }
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) \
         VALUES ('switcher', $1, 'nasiko/echo:1.0.0', 'running') RETURNING id",
    )
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let jwt = nasiko_llm_router::auth::mint_agent_token(
        &agent.to_string(),
        &owner.to_string(),
        JWT_SECRET,
        3600,
        jsonwebtoken::Algorithm::HS256,
    )
    .unwrap();

    for (config_id, expected) in config_ids.iter().zip([STRONG, MID]) {
        let res = as_owner(
            server
                .client
                .patch(server.url(&format!("/api/agents/{agent}/llm-config"))),
        )
        .json(&json!({"llm_config_id": config_id}))
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), 200, "attach {expected}");
        let (_, traceparent) = common::open_flow(&server.db, owner, agent).await;
        let res = server
            .client
            .post(server.url("/v1/chat/completions"))
            .bearer_auth(&jwt)
            .header("traceparent", traceparent)
            .json(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hi"}]}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "{:?}", res.text().await);
        assert_eq!(
            upstream.take(),
            vec![expected.to_string()],
            "the call right after attaching runs on the new config, not a cached one"
        );
    }
    server.cleanup().await;
}

/// A model the provider's own list says serves no chat can still be typed by hand into a config,
/// an operator tier override or the provider's default model, none of which the tier query's
/// `supports_chat` filter reaches. Each write is refused with a 400 naming the model; a chat
/// model on the same provider is saved as before.
#[tokio::test]
#[serial]
async fn a_model_the_provider_lists_as_not_chat_is_refused_where_it_is_named_by_hand() {
    let upstream = Upstream::start().await;
    let mut portkey = mockito::Server::new_async().await;
    let (server, label) = boot(&upstream, &mut portkey).await;
    let admin = seed_user(&server, "chat-admin", true).await;
    let as_admin =
        |rb: reqwest::RequestBuilder| common::as_superuser(rb, &admin.to_string(), "chat-admin");
    let provider_id: Uuid = sqlx::query_scalar("SELECT id FROM custom_providers WHERE label = $1")
        .bind(&label)
        .fetch_one(&server.db)
        .await
        .unwrap();

    for (field, model, expected) in [("tier1_model", VECTORS, 400), ("tier1_model", STRONG, 201)] {
        let res = as_admin(server.client.post(server.url("/api/llm-configs")))
            .json(&json!({"name": format!("cfg-{expected}"), "provider": label, field: model}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), expected, "config naming {model}");
        if expected == 400 {
            let body = res.text().await.unwrap();
            assert!(body.contains(model), "the refusal names the model: {body}");
        }
    }

    for (model, expected) in [(VECTORS, 400), (STRONG, 200)] {
        let res = as_admin(server.client.put(server.url("/api/model-registry")))
            .json(&json!({"provider": label, "tier": 1, "model": model}))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), expected, "tier override naming {model}");
    }

    for (model, expected) in [(VECTORS, 400), (MID, 200)] {
        let res = as_admin(
            server
                .client
                .patch(server.url(&format!("/api/custom-providers/{provider_id}"))),
        )
        .json(&json!({"default_model": model}))
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), expected, "default model {model}");
    }
    let stored: Option<String> =
        sqlx::query_scalar("SELECT default_model FROM custom_providers WHERE id = $1")
            .bind(provider_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(
        stored.as_deref(),
        Some(MID),
        "the refused default never reached the row"
    );
    server.cleanup().await;
}
