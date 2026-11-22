//! `POST /api/mcp/connectors/{id}/stop`: an uploaded connector's workload is scaled to zero and
//! its row is kept, inactive, so no tool listing offers it while its builds and grants stay.
//! Owner or superuser only; a connector with no workload of its own cannot be stopped.
//!
//!   cargo test -p nasiko-server --test mcp_connector_stop -- --test-threads=1

mod common;

use nasiko_runtime::ContainerId;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn init_admin(server: &common::TestServer) -> String {
    let admin: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    admin["user_id"].as_str().unwrap().to_owned()
}

async fn create_user(server: &common::TestServer, admin_id: &str, username: &str) -> String {
    let user: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        admin_id,
        "admin",
    )
    .json(&json!({"username": username, "email": format!("{username}@test.local")}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    user["id"].as_str().unwrap().to_owned()
}

/// A deployed uploaded connector, as a successful build leaves it.
async fn insert_running_upload(db: &sqlx::PgPool, owner_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, source_kind, build_status, url, is_active) \
         VALUES ('mcp_server', $1::uuid, $2, 'uploaded_build', 'running', 'http://mcp-upload:8080/mcp', true) \
         RETURNING id",
    )
    .bind(owner_id)
    .bind(format!("upload-{}", Uuid::new_v4().simple()))
    .fetch_one(db)
    .await
    .unwrap()
}

async fn insert_external(db: &sqlx::PgPool, owner_id: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, source_kind, url, auth_type, is_active) \
         VALUES ('mcp_server', $1::uuid, $2, 'external_url', 'https://mcp.example.com/mcp', 'none', true) \
         RETURNING id",
    )
    .bind(owner_id)
    .bind(format!("external-{}", Uuid::new_v4().simple()))
    .fetch_one(db)
    .await
    .unwrap()
}

/// (is_active, build_status, url), or `None` once the row is gone.
async fn connector_row(
    db: &sqlx::PgPool,
    id: Uuid,
) -> Option<(bool, Option<String>, Option<String>)> {
    sqlx::query_as("SELECT is_active, build_status, url FROM mcp_connectors WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await
        .unwrap()
}

async fn stop_as_member(server: &common::TestServer, user_id: &str, id: Uuid) -> u16 {
    common::as_member(
        server
            .client
            .post(server.url(&format!("/api/mcp/connectors/{id}/stop"))),
        user_id,
        "member",
    )
    .send()
    .await
    .unwrap()
    .status()
    .as_u16()
}

fn scaled_to_zero(server: &common::TestServer, id: Uuid) -> bool {
    server
        .runtime
        .scaled()
        .contains(&(ContainerId::from_uuid(id), 0))
}

async fn listed_ids(server: &common::TestServer, user_id: &str) -> String {
    common::as_member(
        server.client.get(server.url("/api/mcp/connectors")),
        user_id,
        "member",
    )
    .send()
    .await
    .unwrap()
    .text()
    .await
    .unwrap()
}

#[tokio::test]
#[serial]
async fn stopping_an_uploaded_connector_scales_it_to_zero_and_keeps_its_row_inactive() {
    let server = common::TestServer::start().await;
    let admin_id = init_admin(&server).await;
    let owner = create_user(&server, &admin_id, "stop-owner").await;
    let connector = insert_running_upload(&server.db, &owner).await;
    assert!(
        listed_ids(&server, &owner)
            .await
            .contains(&connector.to_string())
    );

    assert_eq!(stop_as_member(&server, &owner, connector).await, 200);

    assert!(scaled_to_zero(&server, connector));
    assert_eq!(
        connector_row(&server.db, connector).await,
        Some((
            false,
            Some("running".to_owned()),
            Some("http://mcp-upload:8080/mcp".to_owned())
        )),
        "the row stays, with its build state and address, but inactive"
    );
    assert!(
        !listed_ids(&server, &owner)
            .await
            .contains(&connector.to_string()),
        "a stopped connector is offered nowhere"
    );

    assert_eq!(
        stop_as_member(&server, &owner, connector).await,
        200,
        "stopping again succeeds, so a retry is safe"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn only_the_owner_or_a_superuser_can_stop_a_connector() {
    let server = common::TestServer::start().await;
    let admin_id = init_admin(&server).await;
    let owner = create_user(&server, &admin_id, "stop-owner").await;
    let stranger = create_user(&server, &admin_id, "stop-stranger").await;
    let connector = insert_running_upload(&server.db, &owner).await;

    assert_eq!(stop_as_member(&server, &stranger, connector).await, 403);
    assert!(!scaled_to_zero(&server, connector));
    assert_eq!(
        connector_row(&server.db, connector).await.map(|row| row.0),
        Some(true)
    );

    let by_superuser = common::as_superuser(
        server
            .client
            .post(server.url(&format!("/api/mcp/connectors/{connector}/stop"))),
        &admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(by_superuser.status(), 200);
    assert!(scaled_to_zero(&server, connector));

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_connector_with_no_workload_cannot_be_stopped() {
    let server = common::TestServer::start().await;
    let admin_id = init_admin(&server).await;
    let owner = create_user(&server, &admin_id, "stop-owner").await;
    let external = insert_external(&server.db, &owner).await;

    assert_eq!(stop_as_member(&server, &owner, external).await, 400);
    assert!(server.runtime.scaled().is_empty());
    assert_eq!(
        connector_row(&server.db, external).await.map(|row| row.0),
        Some(true)
    );
    assert_eq!(stop_as_member(&server, &owner, Uuid::new_v4()).await, 404);

    server.cleanup().await;
}
