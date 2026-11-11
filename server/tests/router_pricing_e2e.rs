//! End-to-end pricing correctness through the mounted LLM router.
//!
//! The pricing engine's unit tests prove it picks the right rate when handed a
//! `(provider, model)`. They cannot prove that the rate reaches a real row: that the router
//! resolved the provider the agent is configured for, dialed *that* endpoint with *that*
//! model, and wrote a `trace_usage` row priced from that provider's synced `model_pricing`
//! row rather than the platform's default fallback. These tests drive the whole chain over
//! HTTP against a real database:
//!
//! ```text
//! POST /api/custom-providers  → model-catalog sync + Portkey price sync   (registration)
//! POST /v1/chat/completions   → resolve → route → upstream                (dispatch)
//! trace_usage row             → provider, model, tokens, cost, provenance (billing)
//! ```
//!
//! Both upstreams are stubs: no provider key and no billable call is involved.
//!
//! Every test is `#[serial]`: the agent-token secret is read once when the app boots and the
//! price-book base on every sync, so both live in process-wide environment.
//!
//!   cargo test -p nasiko-server --test router_pricing_e2e -- --test-threads=1

mod common;

use common::TestServer;
use mockito::Matcher;
use nasiko_pricing::{DEFAULT_INPUT_PER_1M, DEFAULT_OUTPUT_PER_1M};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const JWT_SECRET: &str = "pricing-e2e-secret";

/// A model id no list-price table knows, so only a synced `model_pricing` row can price it
/// and a missing row can only surface as the default fallback.
const MODEL: &str = "acme/zeta-9b-instruct";

/// USD per 1M tokens.
#[derive(Clone, Copy)]
struct Rates {
    input: f64,
    output: f64,
    cache_read: f64,
}

const CHEAP: Rates = Rates {
    input: 0.05,
    output: 0.25,
    cache_read: 0.006,
};
const PRICEY: Rates = Rates {
    input: 1.00,
    output: 2.00,
    cache_read: 0.10,
};
const FALLBACK: Rates = Rates {
    input: DEFAULT_INPUT_PER_1M,
    output: DEFAULT_OUTPUT_PER_1M,
    // Never used: the fallback calls below carry no cached tokens.
    cache_read: 0.0,
};

/// A Portkey price book for `MODEL`. Portkey prices are cents per token, so USD per 1M
/// divided by 10,000. Both cache prices are present: a book with only one leaves the other
/// to be inferred, which marks the whole quote as an estimate.
fn price_book(rates: Rates) -> String {
    price_book_for(MODEL, rates)
}

/// [`price_book`] with the model keyed by `key`, as the book names it.
fn price_book_for(key: &str, rates: Rates) -> String {
    json!({ key: {"pricing_config": {"pay_as_you_go": {
        "request_token": {"price": rates.input / 10_000.0},
        "response_token": {"price": rates.output / 10_000.0},
        "cache_read_input_token": {"price": rates.cache_read / 10_000.0},
        "cache_write_input_token": {"price": 0}
    }}}})
    .to_string()
}

/// What this call should cost: `fresh_input` excludes cached tokens, as stored.
///
/// The engine rounds each token class to a whole micro-dollar per call, so the token counts in
/// these tests are chosen to land every class on one: the assertions then check the rates, not
/// a re-implementation of the rounding.
fn usd(rates: Rates, fresh_input: i32, cache_read: i32, output: i32) -> f64 {
    (f64::from(fresh_input) * rates.input
        + f64::from(cache_read) * rates.cache_read
        + f64::from(output) * rates.output)
        / 1_000_000.0
}

fn assert_cost(charged: f64, expected: f64, what: &str) {
    assert!(
        (charged - expected).abs() < 1e-9,
        "{what}: charged ${charged}, expected ${expected}"
    );
}

/// Process-wide settings the app reads: the agent-token secret at boot and the price-book
/// base at each sync. Restored on drop, also if an assertion fails.
struct RouterEnv;

impl RouterEnv {
    fn point_pricing_at(portkey_url: &str) -> Self {
        // SAFETY: serialized by #[serial] within this test binary.
        unsafe {
            std::env::set_var("AGENT_JWT_SECRET", JWT_SECRET);
            std::env::set_var("PORTKEY_PRICING_BASE_URL", portkey_url);
        }
        Self
    }
}

impl Drop for RouterEnv {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("AGENT_JWT_SECRET");
            std::env::remove_var("PORTKEY_PRICING_BASE_URL");
        }
    }
}

/// An OpenAI-compatible provider endpoint. Its chat mock only matches a request that names
/// `MODEL`, so a router that dialed it with any other model gets a 501 rather than a canned
/// answer — the model the provider received is part of what is asserted.
struct Upstream {
    server: mockito::ServerGuard,
    chat: mockito::Mock,
}

impl Upstream {
    async fn start(usage: Value) -> Self {
        Self::start_serving(MODEL, usage).await
    }

    /// A provider whose only model is `model`, under exactly that name.
    async fn start_serving(model: &str, usage: Value) -> Self {
        let mut server = mockito::Server::new_async().await;
        let chat = server
            .mock("POST", "/v1/chat/completions")
            .match_body(Matcher::PartialJson(json!({ "model": model })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "created": 1,
                    "model": model,
                    "choices": [{"index": 0, "finish_reason": "stop",
                                 "message": {"role": "assistant", "content": "hi"}}],
                    "usage": usage,
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        server
            .mock("GET", "/v1/models")
            .with_status(200)
            .with_body(json!({"data": [{"id": model}]}).to_string())
            .create_async()
            .await;
        Self { server, chat }
    }

    fn base_url(&self) -> String {
        format!("{}/v1", self.server.url())
    }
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
    .expect("seed user")
}

/// Register a custom provider through the real API, which syncs its model catalog and its
/// Portkey price book. Returns the label the API derived from the display name.
async fn register_provider(
    server: &TestServer,
    admin: Uuid,
    display_name: &str,
    base_url: &str,
) -> String {
    let res = common::as_superuser(
        server.client.post(server.url("/api/custom-providers")),
        &admin.to_string(),
        "pricing-admin",
    )
    .json(&json!({"display_name": display_name, "base_url": base_url, "api_key": "test-key"}))
    .send()
    .await
    .expect("register provider");
    assert_eq!(res.status(), 201, "{display_name} must register");
    let body: Value = res.json().await.expect("register response");
    body["data"]["label"].as_str().expect("label").to_string()
}

/// An agent that calls the router: configured for `label`/`MODEL`, inside a live flow that
/// belongs to a different user (the one who is billed).
struct Caller {
    agent: Uuid,
    jwt: String,
    traceparent: String,
}

async fn caller_configured_for(server: &TestServer, label: &str, name: &str) -> Caller {
    caller_configured_for_model(server, label, name, MODEL).await
}

async fn caller_configured_for_model(
    server: &TestServer,
    label: &str,
    name: &str,
    model: &str,
) -> Caller {
    let owner = seed_user(server, &format!("{name}-owner"), false).await;
    let chatting_user = seed_user(server, &format!("{name}-user"), false).await;
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) \
         VALUES ($1, $2, 'nasiko/echo:1.0.0', 'running') RETURNING id",
    )
    .bind(name)
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .expect("seed agent");
    // Pinned, so the model router returns this model as configured instead of choosing a
    // tier: the selection under test is then the config's, not a classifier's. The user who
    // chats is not the agent's owner, so the call runs on *their* default config: the agent's
    // owner and the chatting user each get the same one.
    for user in [owner, chatting_user] {
        sqlx::query(
            "INSERT INTO llm_configs (created_by, name, provider, model, pinned, is_default) \
             VALUES ($1, 'default', $2, $3, true, true)",
        )
        .bind(user)
        .bind(label)
        .bind(model)
        .execute(&server.db)
        .await
        .expect("seed llm config");
    }
    let (_flow_id, traceparent) = common::open_flow(&server.db, chatting_user, agent).await;
    let jwt = nasiko_llm_router::auth::mint_agent_token(
        &agent.to_string(),
        &owner.to_string(),
        JWT_SECRET,
        3600,
        jsonwebtoken::Algorithm::HS256,
    )
    .expect("mint agent token");
    Caller {
        agent,
        jwt,
        traceparent,
    }
}

/// The request names a model the config does not use: a configured agent is routed where its
/// config says, so the provider must still receive `MODEL`.
async fn chat(server: &TestServer, caller: &Caller) -> reqwest::Response {
    server
        .client
        .post(server.url("/v1/chat/completions"))
        .bearer_auth(&caller.jwt)
        .header("traceparent", &caller.traceparent)
        .json(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hello"}]}))
        .send()
        .await
        .expect("chat request")
}

/// The billed row for one call, as stored.
struct UsageRow {
    provider: String,
    model: String,
    input_tokens: i32,
    output_tokens: i32,
    cache_read_tokens: i32,
    cost_usd: f64,
    pricing: Value,
}

/// The `trace_usage` columns behind a [`UsageRow`], in `SELECT` order.
type StoredUsage = (
    String,
    String,
    i32,
    i32,
    Option<i32>,
    Option<f64>,
    Option<Value>,
);

/// The row is written fire-and-forget, so the response can land before the insert commits.
async fn wait_for_usage(server: &TestServer, agent: Uuid) -> UsageRow {
    for _ in 0..50 {
        let row: Option<StoredUsage> = sqlx::query_as(
            "SELECT provider, model, input_tokens::int4, output_tokens::int4, cache_read_tokens::int4, \
                        cost_usd::float8, metadata->'pricing' \
                 FROM trace_usage WHERE agent_id = $1 ORDER BY started_at DESC LIMIT 1",
        )
        .bind(agent)
        .fetch_optional(&server.db)
        .await
        .expect("query trace_usage");
        if let Some((provider, model, input, output, cache_read, cost, pricing)) = row {
            return UsageRow {
                provider,
                model,
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: cache_read.unwrap_or(0),
                cost_usd: cost.expect("every usage row carries a cost"),
                pricing: pricing.expect("every usage row records its pricing provenance"),
            };
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("no trace_usage row was written for agent {agent}");
}

#[tokio::test]
#[serial]
async fn a_routed_call_is_charged_at_the_selected_providers_synced_price() {
    // 1,500 prompt tokens of which 500 were served from cache: the provider reports them
    // inside the prompt count, and billing must split them out, not charge them twice.
    let upstream = Upstream::start(json!({
        "prompt_tokens": 1500, "completion_tokens": 500, "total_tokens": 2000,
        "prompt_tokens_details": {"cached_tokens": 500}
    }))
    .await;
    let mut portkey = mockito::Server::new_async().await;
    portkey
        .mock("GET", "/pricing/acme-inference.json")
        .with_status(200)
        .with_body(price_book(CHEAP))
        .create_async()
        .await;
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;

    let label = register_provider(&server, admin, "Acme Inference", &upstream.base_url()).await;
    assert_eq!(
        label, "acme-inference",
        "the price book above is served at this slug"
    );
    let stored: (f64, f64, Option<f64>) = sqlx::query_as(
        "SELECT input_price_per_1m::float8, output_price_per_1m::float8, \
                cache_read_price_per_1m::float8 \
         FROM model_pricing WHERE provider = $1 AND model = $2 AND effective_until IS NULL",
    )
    .bind(&label)
    .bind(MODEL)
    .fetch_one(&server.db)
    .await
    .expect("registration must have synced a price row for the model");
    assert_eq!(stored, (CHEAP.input, CHEAP.output, Some(CHEAP.cache_read)));

    let caller = caller_configured_for(&server, &label, "priced-agent").await;
    let res = chat(&server, &caller).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    // Selection: the provider was dialed with the configured model, not the requested one.
    upstream.chat.assert_async().await;

    let usage = wait_for_usage(&server, caller.agent).await;
    assert_eq!(usage.provider, label);
    assert_eq!(usage.model, MODEL);
    assert_eq!(
        usage.input_tokens, 1000,
        "fresh input excludes the cached 500"
    );
    assert_eq!(usage.cache_read_tokens, 500);
    assert_eq!(usage.output_tokens, 500);

    assert_cost(
        usage.cost_usd,
        usd(CHEAP, 1000, 500, 500),
        "a call to a synced provider is charged at that provider's price",
    );
    let fallback_cost = usd(FALLBACK, 1000, 0, 500);
    assert!(
        usage.cost_usd < fallback_cost / 10.0,
        "charged ${}, which is not clearly below the default-fallback ${fallback_cost}",
        usage.cost_usd
    );
    // Provenance says the same thing the figure does: looked up, not guessed.
    assert_eq!(usage.pricing["source"], "Exact");
    assert_eq!(usage.pricing["estimated"], false);
    assert_eq!(usage.pricing["resolved_as"], MODEL);
    assert_eq!(usage.pricing["rates_per_1m"]["input"], CHEAP.input);
    assert_eq!(usage.pricing["rates_per_1m"]["output"], CHEAP.output);
    assert_eq!(
        usage.pricing["rates_per_1m"]["cache_read"],
        CHEAP.cache_read
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_provider_whose_price_sync_failed_is_charged_the_fallback_and_says_so() {
    // The counterpart: with no price book the call is still served and still billed, but at
    // the default fallback — and neither the row nor the provider claims otherwise.
    let upstream = Upstream::start(json!({
        "prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500
    }))
    .await;
    let mut portkey = mockito::Server::new_async().await;
    portkey
        .mock("GET", "/pricing/acme-inference.json")
        .with_status(403)
        .create_async()
        .await;
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;

    let label = register_provider(&server, admin, "Acme Inference", &upstream.base_url()).await;
    let sync_status: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT last_pricing_sync_status, last_pricing_sync_error \
         FROM custom_providers WHERE label = $1",
    )
    .bind(&label)
    .fetch_one(&server.db)
    .await
    .expect("provider row");
    assert_eq!(sync_status.0.as_deref(), Some("failed"));
    assert_eq!(
        sync_status.1.as_deref(),
        Some("price book 'acme-inference' could not be fetched: HTTP 403")
    );

    let caller = caller_configured_for(&server, &label, "unpriced-agent").await;
    let res = chat(&server, &caller).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    upstream.chat.assert_async().await;

    let usage = wait_for_usage(&server, caller.agent).await;
    assert_eq!(usage.provider, label);
    assert_eq!(usage.model, MODEL);
    assert_cost(
        usage.cost_usd,
        usd(FALLBACK, 1000, 0, 500),
        "with no price book the call is charged the default fallback",
    );
    assert_eq!(usage.pricing["source"], "Default");
    assert_eq!(
        usage.pricing["estimated"], true,
        "a fallback must never be recorded as a looked-up price"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn two_providers_serving_the_same_model_are_each_charged_their_own_price() {
    // The same model id on two providers at different prices: each call must dial its own
    // provider and be billed from that provider's book, not whichever row matches the name.
    let usage_body = json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500});
    let cheap_upstream = Upstream::start(usage_body.clone()).await;
    let pricey_upstream = Upstream::start(usage_body).await;
    let mut portkey = mockito::Server::new_async().await;
    for (slug, rates) in [("acme-inference", CHEAP), ("acme-budget", PRICEY)] {
        portkey
            .mock("GET", format!("/pricing/{slug}.json").as_str())
            .with_status(200)
            .with_body(price_book(rates))
            .create_async()
            .await;
    }
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;
    let cheap_label =
        register_provider(&server, admin, "Acme Inference", &cheap_upstream.base_url()).await;
    let pricey_label =
        register_provider(&server, admin, "Acme Budget", &pricey_upstream.base_url()).await;

    let cheap_caller = caller_configured_for(&server, &cheap_label, "cheap-agent").await;
    let pricey_caller = caller_configured_for(&server, &pricey_label, "pricey-agent").await;
    for caller in [&cheap_caller, &pricey_caller] {
        let res = chat(&server, caller).await;
        assert_eq!(res.status(), 200, "{:?}", res.text().await);
    }
    // Each call reached its own provider and no other.
    cheap_upstream.chat.assert_async().await;
    pricey_upstream.chat.assert_async().await;

    let cheap = wait_for_usage(&server, cheap_caller.agent).await;
    assert_eq!(cheap.provider, cheap_label);
    assert_cost(cheap.cost_usd, usd(CHEAP, 1000, 0, 500), "cheap provider");
    assert_eq!(cheap.pricing["source"], "Exact");
    let pricey = wait_for_usage(&server, pricey_caller.agent).await;
    assert_eq!(pricey.provider, pricey_label);
    assert_cost(
        pricey.cost_usd,
        usd(PRICEY, 1000, 0, 500),
        "pricey provider",
    );
    assert_eq!(pricey.pricing["source"], "Exact");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_price_borrowed_from_another_provider_is_labelled_as_such() {
    // Two providers serve the same model id, but only one has a price book. The other's call
    // is still billed, and the price it is billed at is the engine's call (today it matches
    // the model by name alone, so it lands on the synced provider's row). What must hold is
    // that the row says so: not `Exact`, which would read as that provider's own price.
    let usage_body = json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500});
    let synced_upstream = Upstream::start(usage_body.clone()).await;
    let unsynced_upstream = Upstream::start(usage_body).await;
    let mut portkey = mockito::Server::new_async().await;
    portkey
        .mock("GET", "/pricing/acme-inference.json")
        .with_status(200)
        .with_body(price_book(CHEAP))
        .create_async()
        .await;
    portkey
        .mock("GET", "/pricing/acme-budget.json")
        .with_status(403)
        .create_async()
        .await;
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;
    register_provider(
        &server,
        admin,
        "Acme Inference",
        &synced_upstream.base_url(),
    )
    .await;
    let unsynced =
        register_provider(&server, admin, "Acme Budget", &unsynced_upstream.base_url()).await;

    let caller = caller_configured_for(&server, &unsynced, "borrowing-agent").await;
    let res = chat(&server, &caller).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    unsynced_upstream.chat.assert_async().await;

    let usage = wait_for_usage(&server, caller.agent).await;
    assert_eq!(usage.provider, unsynced);
    assert_eq!(usage.model, MODEL);
    assert_eq!(
        usage.pricing["source"], "ModelOnly",
        "a rate matched by model name alone is not a lookup of this provider's price"
    );
    assert_eq!(
        usage.pricing["estimated"], true,
        "a call to a provider with no price book of its own must be recorded as an estimate"
    );
    server.cleanup().await;
}

/// A Portkey book for `MODEL` at [`CHEAP`]'s input and output prices, with cache reads priced
/// only when `cache_read` is given and cache writes never — the two shapes the real books for
/// Novita, Together and Fireworks take. (Across all three, no model carries both cache prices.)
fn book_with_cache_read(cache_read: Option<f64>) -> String {
    let mut payg = json!({
        "request_token": {"price": CHEAP.input / 10_000.0},
        "response_token": {"price": CHEAP.output / 10_000.0},
    });
    if let Some(rate) = cache_read {
        payg["cache_read_input_token"] = json!({"price": rate / 10_000.0});
    }
    json!({ MODEL: {"pricing_config": {"pay_as_you_go": payg}} }).to_string()
}

/// One call to a freshly registered provider whose price book is `book`, and the row it billed.
async fn billed_call(book: String, usage: Value) -> UsageRow {
    let upstream = Upstream::start(usage).await;
    let mut portkey = mockito::Server::new_async().await;
    portkey
        .mock("GET", "/pricing/acme-inference.json")
        .with_status(200)
        .with_body(book)
        .create_async()
        .await;
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;
    let label = register_provider(&server, admin, "Acme Inference", &upstream.base_url()).await;
    let caller = caller_configured_for(&server, &label, "billed-agent").await;
    let res = chat(&server, &caller).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    let row = wait_for_usage(&server, caller.agent).await;
    server.cleanup().await;
    row
}

#[tokio::test]
#[serial]
async fn an_inferred_cache_rate_only_marks_a_call_that_was_charged_at_it() {
    // The real books for these providers publish few or no cache prices, so the cache rates
    // are inferred. That must not turn every call into an estimate: input and output are
    // looked up, and a rate nothing was charged at cannot make the figure uncertain.
    let plain = json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500});
    let cached = json!({
        "prompt_tokens": 1500, "completion_tokens": 500, "total_tokens": 2000,
        "prompt_tokens_details": {"cached_tokens": 500}
    });

    // No cache prices at all (Novita, Together). A call that never touched the cache is exact.
    let row = billed_call(book_with_cache_read(None), plain).await;
    assert_cost(
        row.cost_usd,
        usd(CHEAP, 1000, 0, 500),
        "input and output are looked up",
    );
    assert_eq!(row.pricing["source"], "Exact");
    assert_eq!(
        row.pricing["estimated"], false,
        "an inferred cache rate must not mark a call that never used the cache"
    );

    // The same book, but the call read the cache: it was charged at an inferred rate.
    let row = billed_call(book_with_cache_read(None), cached.clone()).await;
    assert_eq!(row.pricing["cache_source"], "Ratio");
    assert_eq!(
        row.pricing["estimated"], true,
        "a call charged at an inferred cache rate is an estimate"
    );

    // Cache reads priced but not writes (Fireworks). The hit is charged at a looked-up read
    // rate, but the cache's other rate is inferred, and a call that used the cache while
    // either of its rates is inferred is marked an estimate.
    let row = billed_call(book_with_cache_read(Some(CHEAP.cache_read)), cached).await;
    assert_cost(
        row.cost_usd,
        usd(CHEAP, 1000, 500, 500),
        "the cache hit is charged at the book's read rate",
    );
    assert_eq!(
        row.pricing["cache_source"], "Ratio",
        "the aggregate still names the weaker of the two cache rates"
    );
    assert_eq!(
        row.pricing["estimated"], true,
        "a call that used the cache is an estimate while either cache rate is inferred"
    );
}

/// Fireworks lists its models as `accounts/fireworks/models/<name>`, and its price book keys
/// the plain `<name>`.
const FIREWORKS_SERVED: &str = "accounts/fireworks/models/gpt-oss-120b";
const FIREWORKS_BOOK_KEY: &str = "gpt-oss-120b";
const FIREWORKS: Rates = Rates {
    input: 0.15,
    output: 0.60,
    cache_read: 0.015,
};

#[tokio::test]
#[serial]
async fn a_fireworks_resource_name_is_priced_and_charged_at_its_plain_names_book_entry() {
    let upstream = Upstream::start_serving(
        FIREWORKS_SERVED,
        json!({"prompt_tokens": 1000, "completion_tokens": 500, "total_tokens": 1500}),
    )
    .await;
    let mut portkey = mockito::Server::new_async().await;
    portkey
        .mock("GET", "/pricing/acme-fireworks.json")
        .with_status(200)
        .with_body(price_book_for(FIREWORKS_BOOK_KEY, FIREWORKS))
        .create_async()
        .await;
    let _env = RouterEnv::point_pricing_at(&portkey.url());
    let server = TestServer::start().await;
    let admin = seed_user(&server, "pricing-admin", true).await;
    let label = register_provider(&server, admin, "Acme Fireworks", &upstream.base_url()).await;
    assert_eq!(
        label, "acme-fireworks",
        "the price book above is served at this slug"
    );

    // What the Router page shows: the served name carries the price, and the price book's
    // own spelling is not listed as a second model.
    let catalog: Value = common::as_superuser(
        server.client.get(server.url("/api/llm-router/providers")),
        &admin.to_string(),
        "pricing-admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let group = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["provider"] == label.as_str())
        .expect("the provider is in the catalog");
    let models = group["models"].as_array().unwrap();
    assert_eq!(models.len(), 1, "{models:?}");
    assert_eq!(models[0]["model"], FIREWORKS_SERVED);
    assert_eq!(models[0]["pricing_available"], true);
    assert_eq!(models[0]["input_price_per_1m"], FIREWORKS.input);
    assert_eq!(models[0]["output_price_per_1m"], FIREWORKS.output);

    // What a call is billed at: the same price, found as the provider's own row.
    let caller =
        caller_configured_for_model(&server, &label, "fireworks-agent", FIREWORKS_SERVED).await;
    let res = chat(&server, &caller).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    upstream.chat.assert_async().await;
    let usage = wait_for_usage(&server, caller.agent).await;
    assert_eq!(usage.provider, label);
    assert_eq!(usage.model, FIREWORKS_SERVED);
    assert_cost(
        usage.cost_usd,
        usd(FIREWORKS, 1000, 0, 500),
        "charged at the price book's entry for the plain name",
    );
    assert!(
        usage.cost_usd < usd(FALLBACK, 1000, 0, 500) / 10.0,
        "not the default fallback"
    );
    assert_eq!(usage.pricing["source"], "Exact");
    assert_eq!(usage.pricing["resolved_as"], FIREWORKS_BOOK_KEY);
    server.cleanup().await;
}
