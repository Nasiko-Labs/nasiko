//! A workspace admin (`users.role = 'admin'`) manages every user's MCP connectors, a superuser's
//! and their URL included, uses their tools, and makes them public. A URL changed by anyone but
//! the owner drops every saved login to it. An admin never attaches a member's connector to
//! someone else's harness agent and never reads a member's build logs.
//!
//! `common::sign_token` ignores the role, so the role is set in the database.
//!
//! Requires infra (Postgres, Redis, S3):
//!   cargo test -p nasiko-server --test workspace_admin_mcp -- --test-threads=1

mod common;

use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const URL: &str = "https://example.com/mcp";
const NEW_URL: &str = "https://example.org/mcp";

async fn user(server: &common::TestServer, role: &str, is_superuser: bool) -> Uuid {
    let tag = Uuid::new_v4().simple().to_string();
    sqlx::query_scalar(
        "INSERT INTO users (username, email, role, is_superuser) \
         VALUES ($1, $2, $3::user_role, $4) RETURNING id",
    )
    .bind(format!("u_{}", &tag[..12]))
    .bind(format!("u_{}@test.local", &tag[..12]))
    .bind(role)
    .bind(is_superuser)
    .fetch_one(&server.db)
    .await
    .expect("seed user")
}

async fn connector(server: &common::TestServer, owner: Uuid) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type) \
         VALUES ('mcp_server', $1, $2, $3, 'none') RETURNING id",
    )
    .bind(owner)
    .bind(format!("c-{}", Uuid::new_v4().simple()))
    .bind(URL)
    .fetch_one(&server.db)
    .await
    .expect("seed connector")
}

async fn agent(server: &common::TestServer, owner: Uuid, workload_kind: &str) -> Uuid {
    let harness_id = (workload_kind == "harness").then_some("opencode");
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, status, workload_kind, harness_id, image) \
         VALUES ($1, $2, 'running', $3, $4, 'x:1') RETURNING id",
    )
    .bind(format!("a-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .bind(workload_kind)
    .bind(harness_id)
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

fn as_user(rb: reqwest::RequestBuilder, id: Uuid) -> reqwest::RequestBuilder {
    common::as_member(rb, &id.to_string(), "u")
}

async fn update(
    server: &common::TestServer,
    caller: Uuid,
    connector: Uuid,
    body: Value,
) -> reqwest::Response {
    as_user(
        server
            .client
            .patch(server.url(&format!("/api/mcp/connectors/{connector}"))),
        caller,
    )
    .json(&body)
    .send()
    .await
    .unwrap()
}

/// A saved login of `user` to `connector`, plus a static header and an OAuth client on it.
async fn save_logins(server: &common::TestServer, connector: Uuid, user: Uuid) {
    sqlx::query(
        "INSERT INTO mcp_user_connections (user_id, connector_id, status, encrypted_credential) \
         VALUES ($1, $2, 'ACTIVE', 'x')",
    )
    .bind(user)
    .bind(connector)
    .execute(&server.db)
    .await
    .expect("seed connection");
    sqlx::query(
        "UPDATE mcp_connectors SET headers = '{\"X-Key\": \"k\"}', oauth_client_id = 'cid', \
         oauth_client_secret = 's' WHERE id = $1",
    )
    .bind(connector)
    .execute(&server.db)
    .await
    .expect("seed stored credentials");
}

/// Saved logins, and whether a static header or an OAuth client is still stored.
async fn stored_logins(server: &common::TestServer, connector: Uuid) -> (i64, bool) {
    let logins: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mcp_user_connections WHERE connector_id = $1")
            .bind(connector)
            .fetch_one(&server.db)
            .await
            .unwrap();
    let kept: bool = sqlx::query_scalar(
        "SELECT headers IS NOT NULL OR oauth_client_id IS NOT NULL FROM mcp_connectors WHERE id = $1",
    )
    .bind(connector)
    .fetch_one(&server.db)
    .await
    .unwrap();
    (logins, kept)
}

async fn send(
    server: &common::TestServer,
    method: reqwest::Method,
    path: &str,
    caller: Uuid,
) -> u16 {
    as_user(server.client.request(method, server.url(path)), caller)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

#[tokio::test]
#[serial]
async fn admin_manages_a_members_connector_and_its_url() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let other = user(&server, "member", false).await;
    let c = connector(&server, owner).await;

    let detail: Value = as_user(
        server
            .client
            .get(server.url(&format!("/api/mcp/connectors/{c}"))),
        admin,
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    assert_eq!(detail["data"]["can_manage"], true, "{detail}");
    assert_eq!(detail["data"]["can_change_url"], true, "{detail}");

    let renamed = update(
        &server,
        admin,
        c,
        json!({ "description": "by admin", "url": URL }),
    )
    .await;
    assert_eq!(renamed.status(), 200);

    // Resending the stored URL is not a change: saved logins stay.
    save_logins(&server, c, other).await;
    assert_eq!(stored_logins(&server, c).await, (1, true));

    let moved = update(&server, admin, c, json!({ "url": NEW_URL })).await;
    assert_eq!(moved.status(), 200);
    let stored: String = sqlx::query_scalar("SELECT url FROM mcp_connectors WHERE id = $1")
        .bind(c)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(stored, NEW_URL);
    assert_eq!(stored_logins(&server, c).await, (0, false));

    let grants = format!("/api/mcp/connectors/{c}/grants");
    assert_eq!(
        send(&server, reqwest::Method::GET, &grants, admin).await,
        200
    );
    let to_user = format!("{grants}/users/{other}");
    assert_eq!(
        send(&server, reqwest::Method::POST, &to_user, admin).await,
        201
    );
    assert_eq!(
        send(&server, reqwest::Method::DELETE, &to_user, admin).await,
        200
    );
    let public = format!("{grants}/public");
    assert_eq!(
        send(&server, reqwest::Method::POST, &public, admin).await,
        201
    );

    let consumers = format!("/api/mcp/connectors/{c}/consumers");
    assert_eq!(
        send(&server, reqwest::Method::GET, &consumers, admin).await,
        200
    );

    let path = format!("/api/mcp/connectors/{c}");
    assert_eq!(
        send(&server, reqwest::Method::DELETE, &path, admin).await,
        200
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_reaches_a_superusers_connector() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let superuser = user(&server, "member", true).await;
    let c = connector(&server, superuser).await;

    let res = update(&server, admin, c, json!({ "description": "x" })).await;
    assert_eq!(res.status(), 200);
    let grants = format!("/api/mcp/connectors/{c}/grants");
    assert_eq!(
        send(&server, reqwest::Method::GET, &grants, admin).await,
        200
    );
    let path = format!("/api/mcp/connectors/{c}");
    assert_eq!(
        send(&server, reqwest::Method::DELETE, &path, admin).await,
        200
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_attach_a_members_connector_to_their_harness_agent() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let c = connector(&server, owner).await;
    let harness = agent(&server, owner, "harness").await;
    let framework = agent(&server, owner, "agent").await;

    let to_harness = format!("/api/mcp/connectors/{c}/grants/agents/{harness}");
    assert_eq!(
        send(&server, reqwest::Method::POST, &to_harness, admin).await,
        403
    );
    let to_agent = format!("/api/mcp/connectors/{c}/grants/agents/{framework}");
    assert_eq!(
        send(&server, reqwest::Method::POST, &to_agent, admin).await,
        201
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn managed_scope_lists_members_connectors_for_an_admin_only() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let superuser = user(&server, "member", true).await;
    let mine = connector(&server, owner).await;
    let platform = connector(&server, superuser).await;

    let ids = |body: &Value, key: &str| -> Vec<String> {
        body["data"][key]
            .as_array()
            .unwrap_or(&Vec::new())
            .iter()
            .map(|c| c["connector_id"].as_str().unwrap_or_default().to_owned())
            .collect()
    };

    let res = as_user(
        server
            .client
            .get(server.url("/api/mcp/connectors?scope=managed")),
        admin,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    let managed = ids(&body, "connectors");
    assert!(managed.contains(&mine.to_string()), "{body}");
    assert!(managed.contains(&platform.to_string()), "{body}");
    let row = body["data"]["connectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["connector_id"] == mine.to_string())
        .unwrap();
    assert_eq!(row["owner_id"], owner.to_string());
    assert_eq!(row["can_change_url"], true);

    // The default list feeds the gateway's live tool set: an admin uses what they manage.
    let body: Value = as_user(server.client.get(server.url("/api/mcp/connectors")), admin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let visible = serde_json::to_string(&body).unwrap();
    assert!(visible.contains(&mine.to_string()), "{body}");

    let path = "/api/mcp/connectors?scope=managed";
    assert_eq!(send(&server, reqwest::Method::GET, path, owner).await, 403);
    let bad = "/api/mcp/connectors?scope=everything";
    assert_eq!(send(&server, reqwest::Method::GET, bad, admin).await, 400);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_member_still_cannot_manage_another_members_connector() {
    let server = common::TestServer::start().await;
    let a = user(&server, "member", false).await;
    let b = user(&server, "member", false).await;
    let c = connector(&server, b).await;

    let res = update(&server, a, c, json!({ "description": "x" })).await;
    assert_eq!(res.status(), 403);
    let path = format!("/api/mcp/connectors/{c}");
    assert_eq!(send(&server, reqwest::Method::DELETE, &path, a).await, 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_owners_url_change_keeps_saved_logins() {
    let server = common::TestServer::start().await;
    let owner = user(&server, "member", false).await;
    let other = user(&server, "member", false).await;
    let c = connector(&server, owner).await;
    save_logins(&server, c, other).await;

    let moved = update(&server, owner, c, json!({ "url": NEW_URL })).await;
    assert_eq!(moved.status(), 200);
    assert_eq!(stored_logins(&server, c).await, (1, true));

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn only_the_owner_or_a_superuser_reads_build_logs() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let c = connector(&server, owner).await;

    let logs = format!("/api/mcp/connectors/{c}/build-logs");
    assert_eq!(send(&server, reqwest::Method::GET, &logs, admin).await, 403);
    assert_ne!(send(&server, reqwest::Method::GET, &logs, owner).await, 403);
    let status = format!("/api/mcp/connectors/{c}/build-status");
    assert_ne!(
        send(&server, reqwest::Method::GET, &status, admin).await,
        403
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_member_does_not_use_another_members_connector() {
    let server = common::TestServer::start().await;
    let a = user(&server, "member", false).await;
    let b = user(&server, "member", false).await;
    let c = connector(&server, b).await;

    let body: Value = as_user(server.client.get(server.url("/api/mcp/connectors")), a)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !serde_json::to_string(&body)
            .unwrap()
            .contains(&c.to_string())
    );
    let path = format!("/api/mcp/connectors/{c}");
    assert_eq!(send(&server, reqwest::Method::GET, &path, a).await, 404);

    server.cleanup().await;
}
