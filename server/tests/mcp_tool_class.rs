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
async fn only_a_workspace_admin_sets_trust_or_a_class() {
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

    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1::uuid")
        .bind(&member)
        .execute(&server.db)
        .await
        .unwrap();
    let trusted = common::as_member(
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
    assert_eq!(trusted.status(), 200, "a workspace admin sets trust");
    let class = common::as_member(
        server
            .client
            .put(server.url(&format!("/api/mcp/connectors/{cid}/tools/nope/class"))),
        &member,
        "bob",
    )
    .json(&json!({"class": "read"}))
    .send()
    .await
    .unwrap();
    assert_eq!(
        class.status(),
        404,
        "a workspace admin passes the class gate"
    );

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

/// An administrator who lowers an agent's cap holds the MCP calls of a turn already running to it,
/// not only the next turn's: the gateway holds a session to the lower of the mode its turn
/// recorded and what the agent allows now, and lets it back up when the cap is raised or cleared.
#[tokio::test]
#[serial]
async fn a_lowered_agent_cap_holds_a_running_sessions_gateway_calls_to_it() {
    use nasiko_server::sessions::routes::enforced_mode;

    let (server, admin, agent) = harness_world().await;
    nasiko_server::sessions::SessionStore::new(server.db.clone())
        .find_or_create_for_harness(agent, admin, "ses-capped")
        .await
        .unwrap();
    let set = |column: &'static str, value: Option<&'static str>| {
        let db = server.db.clone();
        async move {
            let sql = match column {
                "turn_mode" => "UPDATE chat_sessions SET turn_mode = $2 WHERE session_id = $1",
                _ => "UPDATE agents SET max_session_mode = $2 WHERE id::text = $1",
            };
            let key = if column == "turn_mode" {
                "ses-capped".to_owned()
            } else {
                agent.to_string()
            };
            sqlx::query(sql)
                .bind(key)
                .bind(value)
                .execute(&db)
                .await
                .unwrap();
        }
    };
    let enforced = || async { enforced_mode(&server.state, "ses-capped", agent).await };

    // An administrator allowed `auto`, and the turn recorded it.
    set("max_session_mode", Some("auto")).await;
    set("turn_mode", Some("auto")).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Auto)));

    // The cap is lowered mid-turn: the recorded `auto` no longer stands.
    set("max_session_mode", Some("plan")).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Plan)));
    set("max_session_mode", Some("ask")).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Ask)));

    // A recorded mode below the cap stays as it is: the cap only ever lowers.
    set("turn_mode", Some("plan")).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Plan)));

    // Raised again, the recorded mode is back in force; with no cap, `auto` stands for an agent
    // that never asks (DECISIONS #48: the ceiling with no cap is `auto`).
    set("turn_mode", Some("auto")).await;
    set("max_session_mode", Some("auto")).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Auto)));
    set("max_session_mode", None).await;
    assert_eq!(enforced().await, Ok(Some(SessionMode::Auto)));
    server.cleanup().await;
}

/// The name the gateway lists `tool` of connector `cid` under.
fn gateway_name(cid: Uuid, tool: &str) -> String {
    format!("{}__{tool}", &cid.simple().to_string()[..16])
}

/// The class the permission gate holds `tool` of connector `cid` to, loaded the way it loads it.
async fn gate_class(
    db: &sqlx::PgPool,
    cid: Uuid,
    tool: &str,
) -> nasiko_types::mcp_class::ToolClass {
    load_limits(db, SessionMode::Ask, &[cid])
        .await
        .unwrap()
        .class_of(cid, tool)
}

/// A connector tool, as the event stream is told of it, comes from the rows the gate classes it
/// from: the same connector lookup (enabled for the agent, one match), the same reading of the
/// tool's annotations and override, so a card shows the class the call was held to.
#[tokio::test]
#[serial]
async fn the_stream_describes_a_connector_tool_from_the_rows_the_gate_classes_it_from() {
    use nasiko_mcp_gateway::tool_class::{set_class_override, set_hints_trusted};
    use nasiko_server::coding::mcp_facts::McpCatalog as _;
    use nasiko_server::sessions::mcp_catalog::{GatewayCatalog, SCHEMA_CAP};

    let (server, _admin, agent) = harness_world().await;
    let cid = connector_with_tools(&server).await;
    let catalog = GatewayCatalog {
        db: server.db.clone(),
        agent_id: agent,
    };
    let search = gateway_name(cid, "search");
    let schema = json!({"type": "object", "properties": {"q": {"type": "string"}}});
    store_annotations(
        &server.db,
        cid,
        &[(
            "search".into(),
            Some(json!({"readOnlyHint": true, "openWorldHint": false})),
        )],
    )
    .await
    .unwrap();
    sqlx::query("UPDATE mcp_connector_tools SET input_schema = $2 WHERE connector_id = $1 AND tool_name = 'search'")
        .bind(cid)
        .bind(&schema)
        .execute(&server.db)
        .await
        .unwrap();

    // Not enabled for the agent: no connector to describe the tool from.
    assert!(catalog.describe(&search).await.is_none());

    sqlx::query("INSERT INTO mcp_agent_connector_access (agent_id, connector_id) VALUES ($1, $2)")
        .bind(agent)
        .bind(cid)
        .execute(&server.db)
        .await
        .unwrap();
    let found = catalog
        .describe(&search)
        .await
        .expect("an enabled connector's tool");
    assert_eq!(found.facts.server, "db");
    assert!(
        !found.facts.trusted,
        "a server is untrusted until an administrator says so"
    );
    assert_eq!(found.facts.hints.read_only, Some(true));
    assert_eq!(found.schema.as_ref(), Some(&schema));
    // The class a card shows is the class the gate holds the call to, trust and override included.
    assert_eq!(
        found.facts.tool_class(),
        gate_class(&server.db, cid, "search").await
    );
    assert_eq!(found.facts.tool_class().class, McpClass::Destructive);

    set_hints_trusted(&server.db, cid, true).await.unwrap();
    let found = catalog.describe(&search).await.unwrap();
    assert!(found.facts.trusted);
    assert_eq!(
        found.facts.tool_class(),
        gate_class(&server.db, cid, "search").await
    );
    assert_eq!(found.facts.tool_class().class, McpClass::Read);

    set_class_override(&server.db, cid, "search", Some(McpClass::Destructive))
        .await
        .unwrap();
    let found = catalog.describe(&search).await.unwrap();
    assert_eq!(found.facts.class_override, Some(McpClass::Destructive));
    assert_eq!(
        found.facts.tool_class(),
        gate_class(&server.db, cid, "search").await
    );

    // A person-facing name wins over the label, and a tool its server never listed is still
    // described (by its connector), without a schema or hints.
    sqlx::query("UPDATE mcp_connectors SET display_name = 'Database' WHERE id = $1")
        .bind(cid)
        .execute(&server.db)
        .await
        .unwrap();
    let unlisted = catalog
        .describe(&gateway_name(cid, "never_listed"))
        .await
        .unwrap();
    assert_eq!(unlisted.facts.server, "Database");
    assert_eq!(unlisted.schema, None);
    assert_eq!(
        unlisted.facts.hints,
        nasiko_types::mcp_class::ToolHints::default()
    );

    // A schema over the cap is read as none; the rest is still described.
    sqlx::query("UPDATE mcp_connector_tools SET input_schema = to_jsonb(repeat('x', $2)) WHERE connector_id = $1 AND tool_name = 'search'")
        .bind(cid)
        .bind(i32::try_from(SCHEMA_CAP).unwrap() + 1)
        .execute(&server.db)
        .await
        .unwrap();
    let oversized = catalog.describe(&search).await.unwrap();
    assert_eq!(oversized.schema, None);
    assert_eq!(oversized.facts.server, "Database");

    // A name that is not a connector's tool, or a connector with a second match, is not described.
    assert!(catalog.describe("GMAIL_SEND_EMAIL").await.is_none());
    let twin = Uuid::from_u128(cid.as_u128() ^ 1);
    sqlx::query("INSERT INTO mcp_connectors (id, provider_type, name, url, transport, auth_type) VALUES ($1, 'mcp_server', 'twin', 'https://twin.example.com/mcp', 'streamable_http', 'none')")
        .bind(twin)
        .execute(&server.db)
        .await
        .unwrap();
    sqlx::query("INSERT INTO mcp_agent_connector_access (agent_id, connector_id) VALUES ($1, $2)")
        .bind(agent)
        .bind(twin)
        .execute(&server.db)
        .await
        .unwrap();
    assert!(
        catalog.describe(&search).await.is_none(),
        "two enabled connectors share the prefix, so it cannot be told which is meant"
    );

    // Disabled for the agent again (the twin gone): not described either.
    sqlx::query("DELETE FROM mcp_connectors WHERE id = $1")
        .bind(twin)
        .execute(&server.db)
        .await
        .unwrap();
    assert!(catalog.describe(&search).await.is_some());
    sqlx::query("UPDATE mcp_agent_connector_access SET enabled = false WHERE connector_id = $1")
        .bind(cid)
        .execute(&server.db)
        .await
        .unwrap();
    assert!(catalog.describe(&search).await.is_none());
    server.cleanup().await;
}

/// A harness turn's stream, with the catalog the server gives it, shows a call to a gateway tool
/// with its server's facts: the lookup, the upgrade event and the badge all work against rows.
#[tokio::test]
#[serial]
async fn a_gateway_call_in_a_turn_stream_gets_its_facts_from_the_database() {
    use agent_client_protocol::v1::schema::{SessionUpdate, ToolCall, ToolCallStatus, ToolKind};
    use futures::StreamExt as _;
    use nasiko_acp_client::{StopReason, TurnEvent};
    use nasiko_server::coding::sse::{StreamIds, frames};
    use nasiko_server::coding::turn::CodingTurnEvent;
    use nasiko_server::sessions::mcp_catalog::GatewayCatalog;

    let (server, _admin, agent) = harness_world().await;
    let cid = connector_with_tools(&server).await;
    sqlx::query("INSERT INTO mcp_agent_connector_access (agent_id, connector_id) VALUES ($1, $2)")
        .bind(agent)
        .bind(cid)
        .execute(&server.db)
        .await
        .unwrap();
    set_hints_trusted_for(&server, cid).await;

    let name = format!("mcp__nasiko-gateway__{}", gateway_name(cid, "search"));
    let meta = json!({"claudeCode": {"toolName": name}});
    let serde_json::Value::Object(meta) = meta else {
        unreachable!("a JSON object")
    };
    let call = ToolCall::new("t1", name)
        .kind(ToolKind::Other)
        .status(ToolCallStatus::Pending)
        .meta(meta)
        .raw_input(json!({"q": "rows"}));
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let ids = StreamIds {
        task_id: "task-1".into(),
        context_id: "ctx-1".into(),
        agent: "claude-code".into(),
        files: None,
        roots: Default::default(),
        approvals: None,
        mcp: Some(std::sync::Arc::new(GatewayCatalog {
            db: server.db.clone(),
            agent_id: agent,
        })),
    };
    // The stream is lazy: it is consumed from here on, as a client does, while the turn's events
    // come in. (Polled only after the turn ended, it would meet the call and the end at once and
    // drop the lookup, which only decorates.)
    let stream = frames(rx, ids);
    let collected = tokio::spawn(async move { stream.collect::<Vec<String>>().await });
    tx.send(CodingTurnEvent::Turn(TurnEvent::Update(Box::new(
        SessionUpdate::ToolCall(call),
    ))))
    .unwrap();
    // Time for the lookup to run beside the stream, then the turn ends.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    tx.send(CodingTurnEvent::Turn(TurnEvent::Finished(
        StopReason::EndTurn,
    )))
    .unwrap();
    drop(tx);
    let sent = collected.await.expect("the stream ended");
    let facts = sent
        .iter()
        .find(|frame| frame.contains("\"mcp\""))
        .expect("the call was shown again with its server's facts");
    assert!(facts.contains("\"server\":\"db\""), "{facts}");
    assert!(facts.contains("\"tool\":\"search\""), "{facts}");
    server.cleanup().await;
}

/// Trust `cid`'s server, as an administrator does.
async fn set_hints_trusted_for(server: &common::TestServer, cid: Uuid) {
    nasiko_mcp_gateway::tool_class::set_hints_trusted(&server.db, cid, true)
        .await
        .unwrap();
}
