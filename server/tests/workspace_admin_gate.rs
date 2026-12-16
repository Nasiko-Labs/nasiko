//! The workspace-admin gate (`rbac::require_workspace_admin`, `rbac::is_workspace_admin`): a superuser
//! or a user with `role = 'admin'` passes, a member does not, and a demotion counts on the next request.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test workspace_admin_gate -- --test-threads=1

mod common;

use serde_json::json;
use serial_test::serial;
use uuid::Uuid;

const GATED: [(&str, &str); 6] = [
    ("POST", "/api/admin/tiering/run"),
    ("POST", "/api/observability/lakehouse/tier"),
    ("GET", "/api/observability/resources"),
    ("GET", "/api/settings/composio"),
    ("GET", "/api/settings/mcp-catalog"),
    ("GET", "/api/mcp/auth-configs"),
];

async fn seed_user(server: &common::TestServer, username: &str, role: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO users (username, email, is_superuser, role) VALUES ($1, $2, false, $3::user_role) RETURNING id",
    )
    .bind(username)
    .bind(format!("{username}@test.local"))
    .bind(role)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn superuser_id(server: &common::TestServer) -> Uuid {
    let admin: serde_json::Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    admin["user_id"].as_str().unwrap().parse().unwrap()
}

async fn status_of(server: &common::TestServer, method: &str, path: &str, token: &str) -> u16 {
    let rb = match method {
        "POST" => server.client.post(server.url(path)),
        _ => server.client.get(server.url(path)),
    };
    rb.bearer_auth(token)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

fn token(id: Uuid, name: &str, superuser: bool) -> String {
    common::sign_token(&id.to_string(), name, superuser, "")
}

#[tokio::test]
#[serial]
async fn member_is_refused_and_admins_pass() {
    let server = common::TestServer::start().await;
    let super_id = superuser_id(&server).await;
    let admin_id = seed_user(&server, "ws-admin", "admin").await;
    let member_id = seed_user(&server, "ws-member", "member").await;

    for (method, path) in GATED {
        let member = status_of(&server, method, path, &token(member_id, "ws-member", false)).await;
        assert_eq!(member, 403, "{method} {path}: a member is refused");

        let admin = status_of(&server, method, path, &token(admin_id, "ws-admin", false)).await;
        assert!(
            admin != 403 && admin != 401,
            "{method} {path}: an admin passes, got {admin}"
        );

        let sup = status_of(&server, method, path, &token(super_id, "admin", true)).await;
        assert!(
            sup != 403 && sup != 401,
            "{method} {path}: a superuser passes, got {sup}"
        );
    }

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn demoted_admin_is_refused_on_the_next_request() {
    let server = common::TestServer::start().await;
    let admin_id = seed_user(&server, "ws-admin", "admin").await;
    let admin = token(admin_id, "ws-admin", false);
    let path = "/api/observability/resources";

    assert_ne!(status_of(&server, "GET", path, &admin).await, 403);

    sqlx::query("UPDATE users SET role = 'member' WHERE id = $1")
        .bind(admin_id)
        .execute(&server.db)
        .await
        .unwrap();

    assert_eq!(
        status_of(&server, "GET", path, &admin).await,
        403,
        "same token, role read live"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn context_tiers_are_written_by_workspace_admins_only() {
    let server = common::TestServer::start().await;
    let admin_id = seed_user(&server, "ws-admin", "admin").await;
    let member_id = seed_user(&server, "ws-member", "member").await;
    let url = server.url("/api/settings/context-tiers");
    let body = json!({
        "pacms_budget": {"low": 500, "medium": 1000, "high": 5000},
        "context_k": {"low": 1, "medium": 5, "high": 20},
        "compress_history": false,
        "pool_size": 150,
        "mandatory_recent": 3,
        "compress_min_bytes": 1024,
        "expected_updated_at": chrono::Utc::now(),
    });
    let put = |id: Uuid, name: &str| {
        server
            .client
            .put(&url)
            .bearer_auth(token(id, name, false))
            .json(&body)
    };

    let member = put(member_id, "ws-member").send().await.unwrap().status();
    assert_eq!(member, 403, "a member is refused");
    let admin = put(admin_id, "ws-admin").send().await.unwrap().status();
    assert!(
        admin != 403 && admin != 401,
        "an admin passes the gate, got {admin}"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn model_registry_is_written_by_workspace_admins_only() {
    let server = common::TestServer::start().await;
    let admin_id = seed_user(&server, "ws-admin", "admin").await;
    let member_id = seed_user(&server, "ws-member", "member").await;
    let url = server.url("/api/model-registry");
    let body = json!({"provider": "openai", "tier": 1, "model": "gpt-4o"});
    let put = |id: Uuid, name: &str| {
        server
            .client
            .put(&url)
            .bearer_auth(token(id, name, false))
            .json(&body)
    };

    let member = put(member_id, "ws-member").send().await.unwrap().status();
    assert_eq!(member, 403, "a member is refused");
    let admin = put(admin_id, "ws-admin").send().await.unwrap().status();
    assert!(
        admin != 403 && admin != 401,
        "an admin passes the gate, got {admin}"
    );

    let read = server
        .client
        .get(&url)
        .bearer_auth(token(member_id, "ws-member", false))
        .send()
        .await
        .unwrap()
        .status();
    assert_eq!(read, 200, "the read stays open to members");

    server.cleanup().await;
}
