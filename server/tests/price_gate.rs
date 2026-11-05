//! The price gate against real price rows: which of a gated provider's models the gateway may
//! offer and serve (`nasiko_llm_router::routing::price_gate`).
mod common;

use std::time::Duration;

use nasiko_llm_router::routing::price_gate::{ModelAdmission, PgModelAdmission};
use nasiko_secrets::SecretsCrypto;
use serial_test::serial;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

const TOGETHER_BASE: &str = "https://api.together.ai/v1";
const LISTING: &str = "provider listing sync: fetched_at=2026-11-05T00:00:00Z";
const CORRECTION: &str = "reviewed price correction: https://example.test, read 2026-11-05";
const PORTKEY: &str = "portkey pricing sync: https://example.test/pricing/x.json; fetched_at=t";

async fn seed_superuser(server: &common::TestServer) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('gate-admin', 'gate-admin@test.local', true) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// A registered custom provider, as registration leaves it, minus the network. Returns the
/// superuser that registered it.
async fn seed_provider(server: &common::TestServer, label: &str, base_url: &str) -> Uuid {
    let admin = seed_superuser(server).await;
    sqlx::query(
        "INSERT INTO custom_providers \
           (label, display_name, base_url, encrypted_api_key, default_model, created_by) \
         VALUES ($1, $1, $2, $3, 'any-model', $4)",
    )
    .bind(label)
    .bind(base_url)
    .bind(SecretsCrypto::for_platform_settings().encrypt("test-key"))
    .bind(admin)
    .execute(&server.db)
    .await
    .unwrap();
    admin
}

/// A model the provider's own `GET /models` listed.
async fn seed_served(server: &common::TestServer, label: &str, model: &str) {
    sqlx::query("INSERT INTO provider_models (provider, model) VALUES ($1, $2)")
        .bind(label)
        .bind(model)
        .execute(&server.db)
        .await
        .unwrap();
}

/// An active price row for `(label, model)`, its price credited to `notes`.
async fn seed_price(server: &common::TestServer, label: &str, model: &str, notes: &str) {
    sqlx::query(
        "INSERT INTO model_pricing \
           (provider, model, input_price_per_1m, output_price_per_1m, cache_read_price_per_1m, notes) \
         VALUES ($1, $2, 1, 2, 0.1, $3)",
    )
    .bind(label)
    .bind(model)
    .bind(notes)
    .execute(&server.db)
    .await
    .unwrap();
}

fn names(models: &[&str]) -> Vec<String> {
    models.iter().map(|model| model.to_string()).collect()
}

fn admission(server: &common::TestServer) -> PgModelAdmission {
    PgModelAdmission::new(server.db.clone(), Duration::from_secs(30))
}

#[tokio::test]
#[serial]
async fn a_gated_provider_admits_only_the_models_a_trusted_source_prices() {
    let server = common::TestServer::start().await;
    seed_provider(&server, "own-together", TOGETHER_BASE).await;
    seed_price(&server, "own-together", "from-the-list", LISTING).await;
    seed_price(&server, "own-together", "corrected", CORRECTION).await;
    seed_price(&server, "own-together", "from-portkey", PORTKEY).await;
    seed_price(
        &server,
        "own-together",
        "by-hand",
        "operator: negotiated rate",
    )
    .await;

    let admitted = admission(&server)
        .admit(
            "own-together",
            &names(&[
                "from-the-list",
                "from-portkey",
                "by-hand",
                "unpriced",
                "corrected",
            ]),
        )
        .await;

    assert_eq!(admitted, names(&["from-the-list", "corrected"]));
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_gated_provider_with_no_trusted_price_admits_everything() {
    let server = common::TestServer::start().await;
    seed_provider(&server, "own-together", TOGETHER_BASE).await;
    seed_price(&server, "own-together", "from-portkey", PORTKEY).await;

    let models = names(&["from-portkey", "unpriced"]);

    assert_eq!(
        admission(&server).admit("own-together", &models).await,
        models
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_provider_the_gate_does_not_cover_admits_everything() {
    let server = common::TestServer::start().await;
    seed_provider(&server, "my-gateway", "https://llm.internal.example/v1").await;
    seed_price(&server, "my-gateway", "trusted", LISTING).await;
    seed_price(&server, "my-gateway", "from-portkey", PORTKEY).await;

    let models = names(&["trusted", "from-portkey", "unpriced"]);

    assert_eq!(
        admission(&server).admit("my-gateway", &models).await,
        models
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_built_in_provider_and_a_removed_one_are_not_judged() {
    let server = common::TestServer::start().await;
    seed_price(&server, "openai", "from-portkey", PORTKEY).await;
    seed_provider(&server, "gone-together", TOGETHER_BASE).await;
    seed_price(&server, "gone-together", "trusted", LISTING).await;
    seed_price(&server, "gone-together", "from-portkey", PORTKEY).await;
    sqlx::query("UPDATE custom_providers SET deleted_at = now() WHERE label = 'gone-together'")
        .execute(&server.db)
        .await
        .unwrap();
    let gate = admission(&server);

    let models = names(&["trusted", "from-portkey", "unpriced"]);

    assert_eq!(
        gate.admit("openai", &models).await,
        models,
        "no registration at all"
    );
    assert_eq!(
        gate.admit("gone-together", &models).await,
        models,
        "soft-deleted"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_verdict_is_kept_for_its_ttl_and_read_afresh_once_it_lapses() {
    let server = common::TestServer::start().await;
    seed_provider(&server, "own-together", TOGETHER_BASE).await;
    seed_price(&server, "own-together", "first", LISTING).await;
    let kept = admission(&server);
    let afresh = PgModelAdmission::new(server.db.clone(), Duration::ZERO);
    let models = names(&["first", "later"]);
    assert_eq!(kept.admit("own-together", &models).await, names(&["first"]));
    assert_eq!(
        afresh.admit("own-together", &models).await,
        names(&["first"])
    );

    // The sync prices `later`.
    seed_price(&server, "own-together", "later", LISTING).await;

    assert_eq!(
        kept.admit("own-together", &models).await,
        names(&["first"]),
        "still inside its ttl"
    );
    assert_eq!(afresh.admit("own-together", &models).await, models);
    server.cleanup().await;
}

/// A gate that cannot read its prices must not take every gated model down with it.
#[tokio::test]
async fn a_database_that_cannot_be_read_admits_everything() {
    let unreachable = PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://u:p@127.0.0.1:5999/none")
        .unwrap();
    let gate = PgModelAdmission::new(unreachable, Duration::from_secs(30));
    let models = names(&["a", "b"]);

    assert_eq!(gate.admit("own-together", &models).await, models);
}

/// What the Router page's model picker shows for a provider.
async fn catalog_models_of(server: &common::TestServer, admin: Uuid, label: &str) -> Vec<String> {
    let catalog: serde_json::Value = common::as_superuser(
        server.client.get(server.url("/api/llm-router/providers")),
        &admin.to_string(),
        "gate-admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let mut models: Vec<String> = catalog["data"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|group| group["provider"] == label)
        .flat_map(|group| group["models"].as_array().unwrap().iter())
        .map(|model| model["model"].as_str().unwrap().to_string())
        .collect();
    models.sort();
    models
}

#[tokio::test]
#[serial]
async fn the_model_picker_hides_what_a_gated_provider_has_no_trusted_price_for() {
    let server = common::TestServer::start().await;
    let admin = seed_provider(&server, "own-together", TOGETHER_BASE).await;
    for model in [
        "from-the-list",
        "corrected",
        "from-portkey",
        "by-hand",
        "unpriced",
    ] {
        seed_served(&server, "own-together", model).await;
    }
    seed_price(&server, "own-together", "from-the-list", LISTING).await;
    seed_price(&server, "own-together", "corrected", CORRECTION).await;
    seed_price(&server, "own-together", "from-portkey", PORTKEY).await;
    seed_price(
        &server,
        "own-together",
        "by-hand",
        "operator: negotiated rate",
    )
    .await;

    let shown = catalog_models_of(&server, admin, "own-together").await;

    assert_eq!(shown, names(&["corrected", "from-the-list"]));
    server.cleanup().await;
}

/// The same rows under a provider the gate does not cover: everything it serves is listed.
#[tokio::test]
#[serial]
async fn the_model_picker_lists_everything_an_ungated_provider_serves() {
    let server = common::TestServer::start().await;
    let admin = seed_provider(&server, "my-gateway", "https://llm.internal.example/v1").await;
    for model in ["trusted", "from-portkey", "unpriced"] {
        seed_served(&server, "my-gateway", model).await;
    }
    seed_price(&server, "my-gateway", "trusted", LISTING).await;
    seed_price(&server, "my-gateway", "from-portkey", PORTKEY).await;

    let shown = catalog_models_of(&server, admin, "my-gateway").await;

    assert_eq!(shown, names(&["from-portkey", "trusted", "unpriced"]));
    server.cleanup().await;
}

/// A gated provider whose first sync has not run has nothing to be judged by: it is listed whole.
#[tokio::test]
#[serial]
async fn the_model_picker_lists_a_gated_provider_whole_until_a_trusted_price_exists() {
    let server = common::TestServer::start().await;
    let admin = seed_provider(&server, "own-together", TOGETHER_BASE).await;
    for model in ["from-portkey", "unpriced"] {
        seed_served(&server, "own-together", model).await;
    }
    seed_price(&server, "own-together", "from-portkey", PORTKEY).await;

    let shown = catalog_models_of(&server, admin, "own-together").await;

    assert_eq!(shown, names(&["from-portkey", "unpriced"]));
    server.cleanup().await;
}
