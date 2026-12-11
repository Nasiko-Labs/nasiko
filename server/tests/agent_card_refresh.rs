//! An agent that registers its task store gets its stored card refreshed from the card it serves.
//!
//! Durable recovery decides from the stored card (`agents.capabilities`) whether an agent can
//! finish a task after a restart. The deploy-time card fetch can miss a slow-starting agent, or
//! read the previous version's pod mid-rollout, and its `COALESCE` then keeps the old card, so
//! recovery stays silently off. The task-store registration comes from the agent's new process as
//! it starts, so the card fetched then is the one it actually serves.
//!
//! `just infra` then `cargo test -p nasiko-server --test agent_card_refresh -- --test-threads=1`

mod common;

use std::time::Duration;

use axum::{Json, Router, routing::get};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const RESUMABLE: &str = "urn:nasiko:a2a:resumable-tasks:v1";

/// An agent serving a card that declares the resumable-tasks extension.
async fn start_card_server() -> String {
    let card = json!({
        "name": "card-refresh-agent",
        "description": "serves its card",
        "version": "0.3.1",
        "capabilities": {"streaming": true, "extensions": [{"uri": RESUMABLE, "required": false}]},
        "skills": [],
    });
    let app = Router::new().route(
        "/.well-known/agent-card.json",
        get(move || {
            let card = card.clone();
            async move { Json(card) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

/// An agent at `url` whose stored card predates the extension.
async fn seed_agent_with_stale_card(server: &common::TestServer, url: &str) -> Uuid {
    let owner: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email) VALUES ($1, $1 || '@test.local') RETURNING id",
    )
    .bind(format!("card-owner-{}", Uuid::new_v4()))
    .fetch_one(&server.db)
    .await
    .expect("seed user");
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status, capabilities)
         VALUES ($1, $2, $3, 'running', $4) RETURNING id",
    )
    .bind(format!("card-refresh-agent-{}", Uuid::new_v4()))
    .bind(owner)
    .bind(url)
    .bind(json!({"streaming": true}))
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

async fn register(server: &common::TestServer, agent_id: Uuid, capabilities: Value) {
    let token = nasiko_server::agent_state::mint_state_token(&server.db, agent_id)
        .await
        .expect("mint state token");
    let res = server
        .client
        .post(server.url("/api/agent-state/register"))
        .bearer_auth(token)
        .json(&json!({ "capabilities": capabilities }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status().as_u16(), 204);
}

async fn declares_resumable(server: &common::TestServer, agent_id: Uuid) -> bool {
    sqlx::query_scalar(
        "SELECT COALESCE(capabilities->'extensions' @> $2::jsonb, false) FROM agents WHERE id = $1",
    )
    .bind(agent_id)
    .bind(json!([{ "uri": RESUMABLE }]))
    .fetch_one(&server.db)
    .await
    .unwrap()
}

#[tokio::test]
#[serial]
async fn registering_a_task_store_refreshes_a_stale_stored_card() {
    let server = common::TestServer::start().await;
    let url = start_card_server().await;
    let agent_id = seed_agent_with_stale_card(&server, &url).await;
    assert!(!declares_resumable(&server, agent_id).await);

    register(&server, agent_id, json!(["tasks"])).await;

    for _ in 0..50 {
        if declares_resumable(&server, agent_id).await {
            server.cleanup().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("the stored card was not refreshed after the task store registered");
}

#[tokio::test]
#[serial]
async fn registering_only_a_key_value_store_leaves_the_card_alone() {
    let server = common::TestServer::start().await;
    let url = start_card_server().await;
    let agent_id = seed_agent_with_stale_card(&server, &url).await;

    register(&server, agent_id, json!(["kv"])).await;

    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!declares_resumable(&server, agent_id).await);
    server.cleanup().await;
}
