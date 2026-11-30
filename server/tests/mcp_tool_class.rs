//! MCP tool classes (TECH-2026-019 §6) against a real database: annotations kept on the catalog
//! row, an administrator's trust and per-tool override through the API, and the classes a harness
//! session's mode is applied with.
//!
//! Requires infra (Postgres :5432, Redis, S3); skips when Postgres is unreachable:
//!   cargo test -p nasiko-server --test mcp_tool_class -- --test-threads=1

mod common;

use nasiko_mcp_gateway::tool_class::{load_limits, store_annotations};
use nasiko_types::mcp_class::McpClass;
use nasiko_types::session_mode::{SessionMode, Verdict};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn init_admin(server: &common::TestServer) -> String {
    let body: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    body["user_id"].as_str().unwrap().to_owned()
}

/// An MCP server connector with two catalog tools, `search` and `delete_row`.
async fn connector_with_tools(server: &common::TestServer) -> Uuid {
    let cid: Uuid = sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, name, url, transport, auth_type) \
         VALUES ('mcp_server', 'db', 'https://db.example.com/mcp', 'streamable_http', 'none') \
         RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    for tool in ["search", "delete_row"] {
        sqlx::query("INSERT INTO mcp_connector_tools (connector_id, tool_name) VALUES ($1, $2)")
            .bind(cid)
            .bind(tool)
            .execute(&server.db)
            .await
            .unwrap();
    }
    cid
}

fn put(
    server: &common::TestServer,
    path: &str,
    admin: &str,
    body: Value,
) -> reqwest::RequestBuilder {
    common::as_superuser(server.client.put(server.url(path)), admin, "admin").json(&body)
}

#[tokio::test]
#[serial]
async fn a_trusted_servers_hints_class_its_tools_and_an_override_wins() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let cid = connector_with_tools(&server).await;
    store_annotations(
        &server.db,
        cid,
        &[
            ("search".into(), Some(json!({"readOnlyHint": true}))),
            ("delete_row".into(), None),
        ],
    )
    .await
    .unwrap();

    // Untrusted (the default): hints are ignored, every tool is destructive.
    let limits = load_limits(&server.db, SessionMode::Plan, &[cid])
        .await
        .unwrap();
    assert_eq!(limits.class_of(cid, "search").class, McpClass::Destructive);
    assert_eq!(limits.verdict(cid, "search"), Verdict::Deny);

    let trusted = put(
        &server,
        &format!("/api/mcp/connectors/{cid}/hints-trust"),
        &admin,
        json!({"trusted": true}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(trusted.status(), 200);
    let limits = load_limits(&server.db, SessionMode::Plan, &[cid])
        .await
        .unwrap();
    assert_eq!(limits.class_of(cid, "search").class, McpClass::Read);
    assert_eq!(limits.verdict(cid, "search"), Verdict::Allow);
    assert_eq!(
        limits.class_of(cid, "delete_row").class,
        McpClass::Destructive
    );

    let overridden = put(
        &server,
        &format!("/api/mcp/connectors/{cid}/tools/delete_row/class"),
        &admin,
        json!({"class": "read"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(overridden.status(), 200);
    let limits = load_limits(&server.db, SessionMode::Plan, &[cid])
        .await
        .unwrap();
    assert_eq!(limits.class_of(cid, "delete_row").class, McpClass::Read);

    let unknown = put(
        &server,
        &format!("/api/mcp/connectors/{cid}/tools/delete_row/class"),
        &admin,
        json!({"class": "dangerous"}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(unknown.status(), 400);
    let missing_tool = put(
        &server,
        &format!("/api/mcp/connectors/{cid}/tools/nope/class"),
        &admin,
        json!({"class": null}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(missing_tool.status(), 404);
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn only_a_superuser_sets_trust_or_a_class() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let cid = connector_with_tools(&server).await;
    let created: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        &admin,
        "admin",
    )
    .json(&json!({"username": "bob", "email": "bob@test.local"}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let member = created["id"].as_str().unwrap().to_owned();
    let refused = common::as_member(
        server
            .client
            .put(server.url(&format!("/api/mcp/connectors/{cid}/hints-trust"))),
        &member,
        "bob",
    )
    .json(&json!({"trusted": true}))
    .send()
    .await
    .unwrap();
    assert_eq!(refused.status(), 403);
    let unknown_connector = put(
        &server,
        &format!("/api/mcp/connectors/{}/hints-trust", Uuid::new_v4()),
        &admin,
        json!({"trusted": true}),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(unknown_connector.status(), 404);
    server.cleanup().await;
}

const SESSION_SECRET: &str = "mcp-tool-class-session-secret";

/// A server that mints sandbox tokens, its admin, and the admin's own opencode harness agent.
async fn harness_world() -> (common::TestServer, Uuid, Uuid) {
    let server =
        common::TestServer::start_with(|c| c.agent_jwt_secret = SESSION_SECRET.into()).await;
    let admin: Uuid = init_admin(&server).await.parse().unwrap();
    let opencode = nasiko_server::sessions::HarnessCatalog::new(server.db.clone())
        .get("opencode")
        .await
        .unwrap()
        .expect("the catalog lists opencode");
    let agent = nasiko_server::sessions::own_agent::ensure(
        &server.db,
        admin,
        &opencode,
        &server.state.config.harness_image_prefix,
    )
    .await
    .unwrap();
    (server, admin, agent)
}

/// `tools/list` on the gateway with the sandbox token of `session_id`, the credential a harness's
/// MCP client carries on every turn.
async fn list_as_session(
    server: &common::TestServer,
    admin: Uuid,
    agent: Uuid,
    session_id: &str,
) -> reqwest::StatusCode {
    let (flow, _) = common::open_flow(&server.db, admin, agent).await;
    sqlx::query("UPDATE flows SET session_id = $1 WHERE flow_id = $2")
        .bind(session_id)
        .bind(&flow)
        .execute(&server.db)
        .await
        .unwrap();
    let token = nasiko_server::sessions::identity::mint_sandbox_token(
        &server.state.config,
        agent,
        admin,
        session_id,
        &flow,
    )
    .unwrap()
    .token;
    server
        .client
        .post(server.url("/api/mcp"))
        .bearer_auth(token)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }))
        .send()
        .await
        .unwrap()
        .status()
}

/// A harness session's sandbox token names its session, so the gateway can hold its calls to the
/// session's mode; a call made with it after the session was deleted must not run with no mode at
/// all.
#[tokio::test]
#[serial]
async fn a_harness_token_whose_session_is_gone_is_refused_not_run_unheld() {
    let (server, admin, agent) = harness_world().await;

    // A live session: its mode is read and the call goes ahead.
    nasiko_server::sessions::SessionStore::new(server.db.clone())
        .find_or_create_for_harness(agent, admin, "ses-live")
        .await
        .unwrap();
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-live").await,
        200
    );
    // The same agent's token for a session that no longer exists: refused.
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-deleted").await,
        403
    );

    // The session still exists but its harness agent was deleted: its mode cannot be worked out,
    // so the call is refused rather than run with no mode.
    sqlx::query("UPDATE agents SET deleted_at = now() WHERE id = $1")
        .bind(agent)
        .execute(&server.db)
        .await
        .unwrap();
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-live").await,
        403
    );
    server.cleanup().await;
}

/// The gateway holds a harness session's MCP calls to the mode its turn recorded, the same mode
/// the turn's own tools run in, instead of working the pick out again at every call; only a
/// session no turn has recorded a mode for has its pick worked out.
#[tokio::test]
#[serial]
async fn the_gateway_holds_a_session_to_the_mode_its_turn_recorded() {
    let (server, admin, agent) = harness_world().await;
    nasiko_server::sessions::SessionStore::new(server.db.clone())
        .find_or_create_for_harness(agent, admin, "ses-turn")
        .await
        .unwrap();
    let record = |mode: Option<&'static str>| {
        let db = server.db.clone();
        async move {
            sqlx::query("UPDATE chat_sessions SET turn_mode = $2 WHERE session_id = $1")
                .bind("ses-turn")
                .bind(mode)
                .execute(&db)
                .await
                .unwrap();
        }
    };

    // An agent row whose harness is unset: the pick can no longer be worked out from it.
    sqlx::query("UPDATE agents SET harness_id = NULL WHERE id = $1")
        .bind(agent)
        .execute(&server.db)
        .await
        .unwrap();
    // No turn has recorded a mode, so the gateway works the pick out, cannot, and refuses.
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-turn").await,
        403
    );

    // A turn recorded the mode it runs in: the gateway holds the call to it, without the pick.
    record(Some("plan")).await;
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-turn").await,
        200
    );
    // No mode on record again: it is never read as "unheld"; the mode is worked out again, which
    // here cannot be done, so refused.
    record(None).await;
    assert_eq!(
        list_as_session(&server, admin, agent, "ses-turn").await,
        403
    );
    server.cleanup().await;
}
