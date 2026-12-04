//! A listed internal agent (migration 0131): shown in the agent list to whoever may access it, like any other agent,
//! while an unlisted internal agent stays out of it, and neither is a routing candidate.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test listed_internal_agent -- --test-threads=1
mod common;

use serde_json::Value;
use serial_test::serial;
use uuid::Uuid;

async fn user(server: &common::TestServer, name: &str, superuser: bool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser, is_active) VALUES ($1, $2, $3, true) RETURNING id",
    )
    .bind(name)
    .bind(format!("{name}@local.test"))
    .bind(superuser)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn internal_agent(server: &common::TestServer, name: &str, owner: Uuid, listed: bool) {
    sqlx::query(
        "INSERT INTO agents (name, owner_id, status, is_internal, listed, is_public) \
         VALUES ($1, $2, 'running', true, $3, false)",
    )
    .bind(name)
    .bind(owner)
    .bind(listed)
    .execute(&server.db)
    .await
    .unwrap();
}

async fn listed_names(server: &common::TestServer, rb: reqwest::RequestBuilder) -> Vec<String> {
    let body: Value = rb.send().await.unwrap().json().await.unwrap();
    let rows = body
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| body.as_array())
        .cloned()
        .unwrap_or_default();
    let _ = server;
    rows.iter()
        .filter_map(|a| a["name"].as_str().map(str::to_string))
        .collect()
}

#[tokio::test]
#[serial]
async fn a_listed_internal_agent_is_in_the_list_for_whoever_may_access_it_only() {
    let server = common::TestServer::start().await;
    let root = user(&server, "listed-root", true).await;
    let member = user(&server, "listed-member", false).await;
    internal_agent(&server, "listed-observer", root, true).await;
    internal_agent(&server, "hidden-generator", root, false).await;

    let as_root = listed_names(
        &server,
        common::as_superuser(
            server.client.get(server.url("/api/agents")),
            &root.to_string(),
            "listed-root",
        ),
    )
    .await;
    assert!(
        as_root.contains(&"listed-observer".to_string()),
        "{as_root:?}"
    );
    assert!(
        !as_root.contains(&"hidden-generator".to_string()),
        "{as_root:?}"
    );

    // Private and not granted: a member sees neither.
    let as_member = listed_names(
        &server,
        common::as_member(
            server.client.get(server.url("/api/agents")),
            &member.to_string(),
            "listed-member",
        ),
    )
    .await;
    assert!(
        !as_member.contains(&"listed-observer".to_string()),
        "{as_member:?}"
    );

    // Never a routing candidate, not even for the owner it is listed to.
    let candidates =
        nasiko_orchestrator::agent_registry::get_agents_for_user(root, &[], &server.db)
            .await
            .unwrap();
    assert!(
        !candidates
            .iter()
            .any(|a| a.name == "listed-observer" || a.name == "hidden-generator"),
        "{:?}",
        candidates.iter().map(|a| &a.name).collect::<Vec<_>>()
    );
    server.cleanup().await;
}

/// Direct chat to a listed internal agent is a superuser's only: one that a member could otherwise
/// access (here public, as an edition's grant would make it) is still answered as not found.
#[tokio::test]
#[serial]
async fn only_a_superuser_reaches_a_listed_internal_agent_by_direct_chat() {
    let server = common::TestServer::start().await;
    let root = user(&server, "chat-root", true).await;
    let member = user(&server, "chat-member", false).await;
    internal_agent(&server, "chat-observer", root, true).await;
    sqlx::query("UPDATE agents SET is_public = true WHERE name = 'chat-observer'")
        .execute(&server.db)
        .await
        .unwrap();
    let body = serde_json::json!({
        "jsonrpc": "2.0",
        "id": "1",
        "method": "message/send",
        "params": {
            "message": {
                "messageId": Uuid::new_v4().to_string(),
                "role": "ROLE_USER",
                "parts": [{ "text": "hello" }]
            },
            "metadata": { "agent_id": "chat-observer" }
        }
    });
    let res = common::as_member(
        server.client.post(server.url("/api/orchestrator/a2a")),
        &member.to_string(),
        "chat-member",
    )
    .json(&body)
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 404);
    server.cleanup().await;
}
