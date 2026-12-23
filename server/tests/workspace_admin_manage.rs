//! A workspace admin (`users.role = 'admin'`) manages other members' agents, but never changes
//! their code, transfers them or reads their builds, never reaches a harness agent, a superuser's
//! agent or a deleted one, and gains no right to call them.
//!
//! `common::sign_token` ignores the role, so the role is set in the database.
//!
//! Requires infra (Postgres, Redis, S3):
//!   cargo test -p nasiko-server --test workspace_admin_manage -- --test-threads=1

mod common;

use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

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

async fn agent(server: &common::TestServer, owner: Uuid, workload_kind: &str) -> Uuid {
    let harness_id = (workload_kind == "harness").then_some("opencode");
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, status, workload_kind, harness_id, image) \
         VALUES ($1, $2, 'running', $3, $4, 'registry.local/team/agent:1') RETURNING id",
    )
    .bind(format!("a-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .bind(workload_kind)
    .bind(harness_id)
    .fetch_one(&server.db)
    .await
    .expect("seed agent")
}

fn member(rb: reqwest::RequestBuilder, id: Uuid) -> reqwest::RequestBuilder {
    common::as_member(rb, &id.to_string(), "u")
}

async fn rename(server: &common::TestServer, caller: Uuid, agent: Uuid) -> reqwest::Response {
    member(
        server
            .client
            .put(server.url(&format!("/api/agents/{agent}"))),
        caller,
    )
    .json(&json!({ "display_name": "Renamed" }))
    .send()
    .await
    .unwrap()
}

async fn code_of(res: reqwest::Response) -> (u16, String) {
    let status = res.status().as_u16();
    let body: Value = res.json().await.unwrap_or(Value::Null);
    (status, body["code"].as_str().unwrap_or_default().to_owned())
}

#[tokio::test]
#[serial]
async fn admin_edits_and_deletes_a_members_agent() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    assert_eq!(rename(&server, admin, agent).await.status(), 200);

    let deleted = member(
        server
            .client
            .delete(server.url(&format!("/api/agents/{agent}"))),
        admin,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(deleted.status(), 200);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_change_a_members_code() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    for body in [
        json!({ "image": "registry.local/team/agent:2" }),
        json!({ "version": "2.0.0" }),
        json!({ "url": "https://example.com/a2a" }),
    ] {
        let res = member(
            server
                .client
                .put(server.url(&format!("/api/agents/{agent}"))),
            admin,
        )
        .json(&body)
        .send()
        .await
        .unwrap();
        assert_eq!(
            code_of(res).await,
            (403, "code_change_not_allowed".into()),
            "{body}"
        );
    }

    let update = member(
        server
            .client
            .put(server.url(&format!("/api/agents/{agent}/update"))),
        admin,
    )
    .multipart(reqwest::multipart::Form::new().text("version", "patch"))
    .send()
    .await
    .unwrap();
    assert_eq!(
        code_of(update).await,
        (403, "code_change_not_allowed".into())
    );

    let rollback = member(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent}/rollback"))),
        admin,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(
        code_of(rollback).await,
        (403, "code_change_not_allowed".into())
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_transfer_a_members_agent() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let other = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    for to in [admin, other] {
        let res = member(
            server
                .client
                .put(server.url(&format!("/api/agents/{agent}/owner"))),
            admin,
        )
        .json(&json!({ "new_owner_id": to }))
        .send()
        .await
        .unwrap();
        assert_eq!(
            code_of(res).await,
            (403, "owner_transfer_not_allowed".into())
        );
    }
    let still: Uuid = sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1")
        .bind(agent)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(still, owner);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_read_a_members_builds() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;
    let build: Uuid = sqlx::query_scalar(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference, status) \
         VALUES ($1, '1.0.0', 'registry.local/team/agent:1', 'failed') RETURNING id",
    )
    .bind(agent)
    .fetch_one(&server.db)
    .await
    .expect("seed build");

    let get =
        |caller: Uuid, path: String| member(server.client.get(server.url(&path)), caller).send();
    assert_eq!(
        get(owner, format!("/api/builds/{build}"))
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(
        get(admin, format!("/api/builds/{build}"))
            .await
            .unwrap()
            .status(),
        404
    );
    assert_eq!(
        get(admin, format!("/api/builds/{build}/logs"))
            .await
            .unwrap()
            .status(),
        404
    );

    let listed: Value = get(admin, format!("/api/builds/agent/{agent}"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listed, json!({ "available": false }));

    let all: Value = get(admin, "/api/builds".into())
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !all.to_string().contains(&build.to_string()),
        "admin's build list shows a member's build: {all}"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_does_not_reach_harness_superuser_or_deleted_agents() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let superuser = user(&server, "member", true).await;
    let harness = agent(&server, owner, "harness").await;
    let platform = agent(&server, superuser, "agent").await;
    let deleted = agent(&server, owner, "agent").await;
    sqlx::query("UPDATE agents SET deleted_at = now() WHERE id = $1")
        .bind(deleted)
        .execute(&server.db)
        .await
        .unwrap();

    for target in [harness, platform] {
        assert_eq!(rename(&server, admin, target).await.status(), 403);
    }
    assert_ne!(rename(&server, admin, deleted).await.status(), 200);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_member_still_cannot_manage_another_members_agent() {
    let server = common::TestServer::start().await;
    let caller = user(&server, "member", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    assert_eq!(rename(&server, caller, agent).await.status(), 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn detail_tells_an_admin_they_manage_but_neither_change_code_nor_invoke() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    let res = member(
        server
            .client
            .get(server.url(&format!("/api/agents/{agent}"))),
        admin,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["data"]["can_manage"], true);
    assert_eq!(body["data"]["can_change_code"], false);
    assert_eq!(body["data"]["can_invoke"], false);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_lists_members_agents_but_not_harness_or_superuser_agents() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let superuser = user(&server, "member", true).await;
    let theirs = agent(&server, owner, "agent").await;
    let harness = agent(&server, owner, "harness").await;
    let platform = agent(&server, superuser, "agent").await;

    let res = member(
        server.client.get(server.url("/api/agents?limit=100")),
        admin,
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let total: usize = res
        .headers()
        .get("x-total-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse().ok())
        .expect("x-total-count");
    let body: Value = res.json().await.unwrap();
    let rows = body
        .as_array()
        .or_else(|| body["data"].as_array())
        .cloned()
        .unwrap_or_default();
    let ids: Vec<String> = rows
        .iter()
        .filter_map(|a| a["id"].as_str().map(str::to_owned))
        .collect();
    assert!(ids.contains(&theirs.to_string()));
    assert!(!ids.contains(&harness.to_string()));
    assert!(!ids.contains(&platform.to_string()));
    assert_eq!(total, ids.len());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_import_their_own_secrets_into_a_members_agent() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    let res = member(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent}/secrets/import"))),
        admin,
    )
    .json(&json!({ "secret_names": [] }))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn admin_cannot_mint_a_members_agent_credential() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    for path in ["llm-token", "mcp-token"] {
        let res = member(
            server
                .client
                .post(server.url(&format!("/api/agents/{agent}/{path}"))),
            admin,
        )
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), 403, "{path}");
    }

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_demoted_admin_is_refused_on_the_next_request() {
    let server = common::TestServer::start().await;
    let admin = user(&server, "admin", false).await;
    let owner = user(&server, "member", false).await;
    let agent = agent(&server, owner, "agent").await;

    assert_eq!(rename(&server, admin, agent).await.status(), 200);
    sqlx::query("UPDATE users SET role = 'member' WHERE id = $1")
        .bind(admin)
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(rename(&server, admin, agent).await.status(), 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn me_says_who_manages_every_users_resources() {
    let server = common::TestServer::start().await;
    for (role, is_superuser, expected) in [
        ("admin", false, true),
        ("member", true, true),
        ("member", false, false),
    ] {
        let id = user(&server, role, is_superuser).await;
        let body: Value = common::as_member(
            server.client.get(server.url("/api/me")),
            &id.to_string(),
            "u",
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
        assert_eq!(
            body["manages_all_resources"], expected,
            "{role} {is_superuser}: {body}"
        );
    }
    server.cleanup().await;
}
