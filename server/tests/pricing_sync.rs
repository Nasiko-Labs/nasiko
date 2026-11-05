//! Price book ingestion and DB-first duration pricing against an isolated database.
mod common;

use nasiko_llm_router::routing::pricing_sync::{sync_once, sync_provider_prices};
use nasiko_pricing::{PriceSource, PricingContext, PricingEngine, PromptConvention, RawUsage};
use nasiko_secrets::SecretsCrypto;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

#[tokio::test]
#[serial]
async fn sync_is_provider_scoped_duration_aware_and_idempotent() {
    let server = common::TestServer::start().await;
    assert!(
        server
            .client
            .get(server.url("/health"))
            .send()
            .await
            .unwrap()
            .status()
            .is_success()
    );
    let mut upstream = mockito::Server::new_async().await;
    let book = json!({"claude-opus-5": {"pricing_config": {"pay_as_you_go": {
        "request_token": {"price": 0.0005}, "response_token": {"price": 0.0025},
        "cache_write_input_token": {"price": 0.000625}, "cache_read_input_token": {"price": 0.00005},
        "additional_units": {"cache_write_1h": {"price": 0.001}}
    }}}});
    let mock = upstream
        .mock("GET", "/pricing/anthropic.json")
        .with_status(200)
        .with_body(book.to_string())
        .expect(3)
        .create_async()
        .await;
    // The wrong provider already has precisely the incoming prices. It must not
    // suppress this provider's insert, nor have its row closed by this sync.
    sqlx::query("INSERT INTO model_pricing (provider,model,input_price_per_1m,output_price_per_1m,cache_creation_price_per_1m,cache_read_price_per_1m,cache_creation_1h_price_per_1m) VALUES ('other-host','claude-opus-5',5,25,6.25,0.5,10)")
        .execute(&server.db).await.unwrap();
    // Avoid borrowing the temporary URL across await.
    let url = upstream.url();
    let (a, b) = tokio::join!(
        sync_provider_prices(
            &server.db,
            &server.client,
            "test-anthropic",
            "https://api.anthropic.com",
            &url
        ),
        sync_provider_prices(
            &server.db,
            &server.client,
            "test-anthropic",
            "https://api.anthropic.com",
            &url
        )
    );
    assert_eq!(a.unwrap() + b.unwrap(), 1);
    assert_eq!(
        sync_provider_prices(
            &server.db,
            &server.client,
            "test-anthropic",
            "https://api.anthropic.com",
            &url
        )
        .await
        .unwrap(),
        0
    );
    let active: i64 = sqlx::query_scalar("SELECT count(*) FROM model_pricing WHERE model='claude-opus-5' AND provider IN ('other-host','test-anthropic') AND effective_until IS NULL")
        .fetch_one(&server.db).await.unwrap();
    assert_eq!(active, 2);
    let engine = PricingEngine::new(server.db.clone());
    let result = engine
        .price_with_context(
            Some("test-anthropic"),
            "claude-opus-5",
            RawUsage {
                input: 0,
                output: 0,
                cache_read: 0,
                cache_creation: 1_000_000,
                total: None,
            },
            PromptConvention::Exclusive,
            chrono::Utc::now(),
            PricingContext {
                cache_creation_5m: Some(0),
                cache_creation_1h: Some(1_000_000),
                ..Default::default()
            },
        )
        .await;
    assert_eq!(result.quote.cache_creation_1h_per_1m, Some(10.0));
    assert_eq!(result.cost.total_usd, 10.0);
    mock.assert_async().await;
    server.cleanup().await;
}

/// A full pass must fetch the Anthropic and OpenAI books whatever the agent table
/// holds and whatever keys are configured.
///
/// Anthropic coverage used to be conditional on a `coding_agent_integration_id =
/// 'claude'` row existing at the instant a pass ran. A pass runs at boot + 10s and
/// then once a day, so installing the integration a minute after boot left every
/// Claude call priced from the offline seed for the next 24 hours — which is how
/// Opus 5 was billed at the Opus 4 rate. OpenAI coverage was conditional on a
/// platform key, so a keyless server (every desktop install) offered only the
/// migration-seeded OpenAI models. Both books are public and need no key, so
/// nothing about them should depend on what is deployed.
#[tokio::test]
#[serial]
async fn public_books_are_fetched_with_no_claude_agent_and_no_keys() {
    let server = common::TestServer::start().await;
    let claude_agents: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agents WHERE coding_agent_integration_id = 'claude' AND deleted_at IS NULL",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(claude_agents, 0, "precondition: no Claude integration");

    let mut upstream = mockito::Server::new_async().await;
    let anthropic = upstream
        .mock("GET", "/pricing/anthropic.json")
        .with_status(200)
        // Deliberately not the real rate: the seeded row is already correct, so
        // only a value no seed carries proves the sync is what wrote the row.
        .with_body(
            json!({"claude-opus-5": {"pricing_config": {"pay_as_you_go": {
                "request_token": {"price": 0.0007}, "response_token": {"price": 0.0031}
            }}}})
            .to_string(),
        )
        .expect_at_least(1)
        .create_async()
        .await;
    // A model no seed carries: the only way it reaches `model_pricing` is the sync.
    let openai = upstream
        .mock("GET", "/pricing/openai.json")
        .with_status(200)
        .with_body(
            json!({"gpt-6-sol": {"pricing_config": {"pay_as_you_go": {
                "request_token": {"price": 0.0003}, "response_token": {"price": 0.0012}
            }}}})
            .to_string(),
        )
        .expect_at_least(1)
        .create_async()
        .await;
    // A pass also refreshes OpenRouter; keep the test off the public internet.
    let _openrouter = upstream
        .mock("GET", "/openrouter/models")
        .with_status(200)
        .with_body(json!({"data": []}).to_string())
        .create_async()
        .await;

    let url = upstream.url();
    // SAFETY: the pricing-sync tests are `#[serial]`, so no other thread in this
    // process is reading the environment while these are set.
    unsafe {
        std::env::set_var("PORTKEY_PRICING_BASE_URL", &url);
        std::env::set_var("OPENROUTER_MODELS_URL", format!("{url}/openrouter/models"));
    }
    nasiko_llm_router::routing::pricing_sync::sync_once(
        &server.db,
        &server.client,
        &nasiko_llm_router::GatewayConfig::default(),
    )
    .await;
    unsafe {
        std::env::remove_var("PORTKEY_PRICING_BASE_URL");
        std::env::remove_var("OPENROUTER_MODELS_URL");
    }

    anthropic.assert_async().await;
    let input: f64 = sqlx::query_scalar(
        "SELECT input_price_per_1m::float8 FROM model_pricing \
         WHERE provider = 'anthropic' AND model = 'claude-opus-5' AND effective_until IS NULL",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(input, 7.0, "the synced book must replace the seeded rate");

    openai.assert_async().await;
    let input: f64 = sqlx::query_scalar(
        "SELECT input_price_per_1m::float8 FROM model_pricing \
         WHERE provider = 'openai' AND model = 'gpt-6-sol' AND effective_until IS NULL",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(input, 3.0, "a keyless pass must still price OpenAI models");
    server.cleanup().await;
}

// ── Pricing-sync status on `custom_providers` ────────────────────────────────
//
// What an admin can see about whether a provider's price book is being applied.

/// Real base URLs, so the Portkey slug resolves by host (`novita-ai`, `fireworks-ai`)
/// and never from the label a row happens to be registered under.
const NOVITA_BASE: &str = "https://api.novita.ai/openai/v1";
const FIREWORKS_BASE: &str = "https://api.fireworks.ai/inference/v1";

/// A Portkey price book carrying `models`, each at $0.05 / $0.25 per 1M tokens.
fn price_book(models: &[&str]) -> String {
    let priced = json!({"pricing_config": {"pay_as_you_go": {
        "request_token": {"price": 5e-6}, "response_token": {"price": 2.5e-5}
    }}});
    let book: serde_json::Map<String, Value> = models
        .iter()
        .map(|model| (model.to_string(), priced.clone()))
        .collect();
    Value::Object(book).to_string()
}

/// The pricing-status columns of one `custom_providers` row, as the database holds them.
#[derive(Debug, Default, PartialEq, sqlx::FromRow)]
struct PricingStatus {
    last_pricing_sync_at: Option<chrono::DateTime<chrono::Utc>>,
    last_pricing_sync_status: Option<String>,
    last_pricing_sync_error: Option<String>,
    last_pricing_success_at: Option<chrono::DateTime<chrono::Utc>>,
    last_pricing_success_models: Option<i32>,
}

async fn pricing_status(server: &common::TestServer, label: &str) -> PricingStatus {
    sqlx::query_as(
        "SELECT last_pricing_sync_at, last_pricing_sync_status, last_pricing_sync_error, \
                last_pricing_success_at, last_pricing_success_models \
         FROM custom_providers WHERE label = $1",
    )
    .bind(label)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn seed_superuser(server: &common::TestServer) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('pricing-admin', 'pricing-admin@test.local', true) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// A provider row as registration leaves it, minus the network: the pricing sync only
/// needs its label, base URL and a key the sweep can decrypt.
async fn seed_provider(server: &common::TestServer, created_by: Uuid, label: &str, base_url: &str) {
    sqlx::query(
        "INSERT INTO custom_providers \
           (label, display_name, base_url, encrypted_api_key, default_model, created_by) \
         VALUES ($1, $1, $2, $3, 'any-model', $4)",
    )
    .bind(label)
    .bind(base_url)
    .bind(SecretsCrypto::for_platform_settings().encrypt("test-key"))
    .bind(created_by)
    .execute(&server.db)
    .await
    .unwrap();
}

/// Points the server's own pricing sync (`sync_one_provider`, `sync_once`) at a mock
/// upstream, and restores the environment when dropped — also if an assertion fails.
struct UpstreamEnv;

impl UpstreamEnv {
    fn point_at(url: &str) -> Self {
        // SAFETY: the pricing-sync tests are `#[serial]`, so no other thread in this
        // process is reading the environment while these are set.
        unsafe {
            std::env::set_var("PORTKEY_PRICING_BASE_URL", url);
            std::env::set_var("OPENROUTER_MODELS_URL", format!("{url}/openrouter/models"));
        }
        Self
    }
}

impl Drop for UpstreamEnv {
    fn drop(&mut self) {
        unsafe {
            std::env::remove_var("PORTKEY_PRICING_BASE_URL");
            std::env::remove_var("OPENROUTER_MODELS_URL");
        }
    }
}

#[tokio::test]
#[serial]
async fn a_successful_sync_records_ok_and_the_model_count() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "synced-gateway", NOVITA_BASE).await;
    seed_provider(&server, admin, "bystander", FIREWORKS_BASE).await;
    let mut upstream = mockito::Server::new_async().await;
    let book = upstream
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(200)
        .with_body(price_book(&["model-a", "model-b"]))
        .create_async()
        .await;

    let rows = sync_provider_prices(
        &server.db,
        &server.client,
        "synced-gateway",
        NOVITA_BASE,
        &upstream.url(),
    )
    .await
    .unwrap();

    assert_eq!(rows, 2);
    let status = pricing_status(&server, "synced-gateway").await;
    assert_eq!(status.last_pricing_sync_status.as_deref(), Some("ok"));
    assert_eq!(status.last_pricing_sync_error, None);
    assert!(status.last_pricing_sync_at.is_some());
    assert!(status.last_pricing_success_at.is_some());
    assert_eq!(status.last_pricing_success_models, Some(2));
    // Recording is per label: another provider's row is not touched.
    assert_eq!(
        pricing_status(&server, "bystander").await,
        PricingStatus::default()
    );
    book.assert_async().await;
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_resync_that_changes_nothing_is_still_ok() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "synced-gateway", NOVITA_BASE).await;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(200)
        .with_body(price_book(&["model-a", "model-b"]))
        .expect(2)
        .create_async()
        .await;
    // Avoid borrowing the temporary URL across await.
    let url = upstream.url();
    let sync = || {
        sync_provider_prices(
            &server.db,
            &server.client,
            "synced-gateway",
            NOVITA_BASE,
            &url,
        )
    };

    assert_eq!(sync().await.unwrap(), 2);
    let first = pricing_status(&server, "synced-gateway").await;
    assert_eq!(sync().await.unwrap(), 0, "the same book changes no rows");
    let second = pricing_status(&server, "synced-gateway").await;

    // A zero row count is a sync that found nothing to change, not a failed one.
    assert_eq!(second.last_pricing_sync_status.as_deref(), Some("ok"));
    assert_eq!(second.last_pricing_sync_error, None);
    assert_eq!(second.last_pricing_success_models, Some(2));
    assert!(second.last_pricing_sync_at > first.last_pricing_sync_at);
    assert!(second.last_pricing_success_at > first.last_pricing_success_at);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_failed_sync_records_why_and_keeps_the_last_success() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "synced-gateway", NOVITA_BASE).await;
    let mut healthy = mockito::Server::new_async().await;
    healthy
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(200)
        .with_body(price_book(&["model-a", "model-b"]))
        .create_async()
        .await;
    // Portkey answers 403 for a slug it has no book for.
    let mut missing = mockito::Server::new_async().await;
    missing
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(403)
        .create_async()
        .await;

    sync_provider_prices(
        &server.db,
        &server.client,
        "synced-gateway",
        NOVITA_BASE,
        &healthy.url(),
    )
    .await
    .unwrap();
    let before = pricing_status(&server, "synced-gateway").await;
    let error = sync_provider_prices(
        &server.db,
        &server.client,
        "synced-gateway",
        NOVITA_BASE,
        &missing.url(),
    )
    .await
    .unwrap_err();
    let after = pricing_status(&server, "synced-gateway").await;

    assert_eq!(
        error,
        "price book 'novita-ai' could not be fetched: HTTP 403"
    );
    assert_eq!(after.last_pricing_sync_status.as_deref(), Some("failed"));
    assert_eq!(
        after.last_pricing_sync_error.as_deref(),
        Some(error.as_str())
    );
    assert!(after.last_pricing_sync_at > before.last_pricing_sync_at);
    // The last good sync is still on record, so staleness is readable.
    assert_eq!(
        after.last_pricing_success_at,
        before.last_pricing_success_at
    );
    assert_eq!(after.last_pricing_success_models, Some(2));
    // Fail open: the price rows from the good sync are untouched.
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM model_pricing \
         WHERE provider = 'synced-gateway' AND effective_until IS NULL",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(active, 2);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_book_with_no_valid_models_is_a_failure_not_a_no_op() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "synced-gateway", NOVITA_BASE).await;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(200)
        .with_body("{}")
        .create_async()
        .await;

    let error = sync_provider_prices(
        &server.db,
        &server.client,
        "synced-gateway",
        NOVITA_BASE,
        &upstream.url(),
    )
    .await
    .unwrap_err();

    assert_eq!(error, "price book 'novita-ai' contains no valid models");
    let status = pricing_status(&server, "synced-gateway").await;
    assert_eq!(status.last_pricing_sync_status.as_deref(), Some("failed"));
    assert_eq!(
        status.last_pricing_sync_error.as_deref(),
        Some(error.as_str())
    );
    // Never succeeded, so there is no last good sync to report.
    assert_eq!(status.last_pricing_success_at, None);
    assert_eq!(status.last_pricing_success_models, None);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_background_pass_records_each_custom_provider_by_its_own_outcome() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "gateway-up", NOVITA_BASE).await;
    seed_provider(&server, admin, "gateway-down", FIREWORKS_BASE).await;
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("GET", "/pricing/novita-ai.json")
        .with_status(200)
        .with_body(price_book(&["model-a"]))
        .create_async()
        .await;
    upstream
        .mock("GET", "/pricing/fireworks-ai.json")
        .with_status(404)
        .create_async()
        .await;
    // A pass also refreshes OpenRouter; keep the test off the public internet.
    upstream
        .mock("GET", "/openrouter/models")
        .with_status(200)
        .with_body(json!({"data": []}).to_string())
        .create_async()
        .await;
    let _env = UpstreamEnv::point_at(&upstream.url());

    sync_once(
        &server.db,
        &server.client,
        &nasiko_llm_router::GatewayConfig::default(),
    )
    .await;

    let up = pricing_status(&server, "gateway-up").await;
    assert_eq!(up.last_pricing_sync_status.as_deref(), Some("ok"));
    assert_eq!(up.last_pricing_success_models, Some(1));
    let down = pricing_status(&server, "gateway-down").await;
    assert_eq!(down.last_pricing_sync_status.as_deref(), Some("failed"));
    assert_eq!(
        down.last_pricing_sync_error.as_deref(),
        Some("price book 'fireworks-ai' could not be fetched: HTTP 404")
    );
    assert_eq!(down.last_pricing_success_at, None);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn registration_records_pricing_status_and_the_provider_list_exposes_it() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await.to_string();
    let mut upstream = mockito::Server::new_async().await;
    // The same mock serves the provider's own `/v1/models` and the Portkey books.
    upstream
        .mock("GET", "/v1/models")
        .with_status(200)
        .with_body(json!({"data": [{"id": "model-a"}]}).to_string())
        .expect_at_least(1)
        .create_async()
        .await;
    // A loopback base URL maps to no known host, so the slug is the label.
    upstream
        .mock("GET", "/pricing/priced-gateway.json")
        .with_status(200)
        .with_body(price_book(&["model-a", "model-b", "model-c"]))
        .create_async()
        .await;
    upstream
        .mock("GET", "/pricing/unpriced-gateway.json")
        .with_status(404)
        .create_async()
        .await;
    let _env = UpstreamEnv::point_at(&upstream.url());

    for name in ["Priced Gateway", "Unpriced Gateway"] {
        let created = common::as_superuser(
            server.client.post(server.url("/api/custom-providers")),
            &admin,
            "pricing-admin",
        )
        .json(&json!({
            "display_name": name,
            "base_url": format!("{}/v1", upstream.url()),
            "api_key": "test-key",
        }))
        .send()
        .await
        .unwrap();
        assert_eq!(created.status(), 201, "{name}");
    }
    let list: Value = common::as_superuser(
        server.client.get(server.url("/api/custom-providers")),
        &admin,
        "pricing-admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    let providers = list["data"].as_array().unwrap();
    let provider = |label: &str| {
        providers
            .iter()
            .find(|p| p["label"] == label)
            .unwrap_or_else(|| panic!("no provider {label} in {providers:?}"))
    };
    let priced = provider("priced-gateway");
    assert_eq!(priced["last_pricing_sync_status"], "ok");
    assert_eq!(priced["last_pricing_sync_error"], Value::Null);
    assert_eq!(priced["last_pricing_success_models"], 3);
    assert!(priced["last_pricing_sync_at"].is_string());
    assert!(priced["last_pricing_success_at"].is_string());
    let unpriced = provider("unpriced-gateway");
    assert_eq!(unpriced["last_pricing_sync_status"], "failed");
    assert_eq!(
        unpriced["last_pricing_sync_error"],
        "price book 'unpriced-gateway' could not be fetched: HTTP 404"
    );
    assert!(unpriced["last_pricing_sync_at"].is_string());
    assert_eq!(unpriced["last_pricing_success_at"], Value::Null);
    assert_eq!(unpriced["last_pricing_success_models"], Value::Null);
    // The catalog's own status is a separate record: its model list synced fine.
    assert_eq!(unpriced["last_sync_status"], "ok");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_provider_list_reports_no_pricing_status_before_any_sync() {
    let server = common::TestServer::start().await;
    let admin = seed_superuser(&server).await;
    seed_provider(&server, admin, "never-synced", NOVITA_BASE).await;

    // Any signed-in user may list providers, not only a superuser.
    let list: Value = common::as_member(
        server.client.get(server.url("/api/custom-providers")),
        &admin.to_string(),
        "pricing-admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    let provider = &list["data"][0];
    assert_eq!(provider["label"], "never-synced");
    for field in [
        "last_pricing_sync_at",
        "last_pricing_sync_status",
        "last_pricing_sync_error",
        "last_pricing_success_at",
        "last_pricing_success_models",
    ] {
        assert_eq!(provider[field], Value::Null, "{field}");
    }
    server.cleanup().await;
}

/// Together bills a model with no cached-input price at the standard rate for every input
/// token (docs.together.ai prompt caching). Portkey's book omits the price for such models,
/// so the sync stores the input rate, and the engine reads it back as the provider's own
/// rate rather than guessing a discount.
#[tokio::test]
#[serial]
async fn together_models_without_a_cached_price_are_stored_and_priced_at_the_input_rate() {
    let server = common::TestServer::start().await;
    let mut upstream = mockito::Server::new_async().await;
    // Portkey prices are cents per token: 0.000015 cents = $0.15 per 1M tokens.
    let book = json!({
        "unlisted-model": {"pricing_config": {"pay_as_you_go": {
            "request_token": {"price": 0.000015}, "response_token": {"price": 0.00006}
        }}},
        "listed-model": {"pricing_config": {"pay_as_you_go": {
            "request_token": {"price": 0.000132}, "response_token": {"price": 0.000396},
            "cache_read_input_token": {"price": 0.000013}
        }}}
    });
    upstream
        .mock("GET", "/pricing/together-ai.json")
        .with_status(200)
        .with_body(book.to_string())
        .create_async()
        .await;
    let url = upstream.url();

    sync_provider_prices(
        &server.db,
        &server.client,
        "test-together",
        "https://api.together.ai/v1",
        &url,
    )
    .await
    .unwrap();

    let engine = PricingEngine::new(server.db.clone());
    let one_million_cached = RawUsage {
        input: 0,
        output: 0,
        cache_read: 1_000_000,
        cache_creation: 0,
        total: None,
    };
    let price = |model: &'static str| {
        engine.price_with_context(
            Some("test-together"),
            model,
            one_million_cached,
            PromptConvention::Exclusive,
            chrono::Utc::now(),
            PricingContext::default(),
        )
    };

    let unlisted = price("unlisted-model").await;
    assert_eq!(unlisted.quote.cache_read_per_1m, 0.15);
    assert_eq!(unlisted.quote.cache_read_source, PriceSource::Exact);
    assert_eq!(unlisted.cost.total_usd, 0.15);

    let listed = price("listed-model").await;
    assert_eq!(listed.quote.cache_read_per_1m, 0.13);
    assert_eq!(listed.cost.total_usd, 0.13);
    server.cleanup().await;
}
