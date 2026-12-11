//! MCP servers on a private network (`MCP_PRIVATE_NETWORKS`), end to end: who may add one,
//! what the gateway reaches through it, and what it refuses.
//!
//! None of these tests sets `MCP_ALLOW_PRIVATE_URLS`: the gateway's real egress policy decides.
//! The "private" MCP servers listen on loopback, which `MCP_PRIVATE_NETWORKS` can never open, so
//! each server runs with `EgressPolicy::opening_loopback_for_tests` (feature `test-support`),
//! which opens `127.0.0.1` on the listed ports and nothing else that is always denied.
//!
//!   cargo test -p nasiko-server --test mcp_private_networks -- --test-threads=1

mod common;

use std::net::IpAddr;
use std::sync::{Arc, Mutex};

use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
use nasiko_config::PrivateNetwork;
use nasiko_config::private_networks::IpRange;
use nasiko_mcp_gateway::egress::EgressPolicy;
use nasiko_mcp_gateway::oauth::{OAuthState, sign_state};
use nasiko_mcp_gateway::types::connector_prefix;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const TOOL: &str = "lookup";
const OAUTH_SIGNING_KEY: &str = "test-oauth-signing-key-for-mcp-private-networks";

// ─── servers ────────────────────────────────────────────────────────────────

/// Every JSON-RPC method a stub MCP server received.
type CallLog = Arc<Mutex<Vec<String>>>;

/// A listener on loopback, bound before the gateway starts so its port can be opened.
async fn listener() -> (tokio::net::TcpListener, u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    (listener, port)
}

/// An MCP server with one tool, `lookup`, that echoes its arguments.
fn serve_mcp(listener: tokio::net::TcpListener) -> CallLog {
    async fn handle(State(calls): State<CallLog>, Json(body): Json<Value>) -> Json<Value> {
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let method = body["method"].as_str().unwrap_or("").to_string();
        calls.lock().unwrap().push(method.clone());
        Json(match method.as_str() {
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": TOOL, "description": "looks a record up", "inputSchema": {"type": "object"}},
            ]}}),
            "tools/call" => json!({"jsonrpc": "2.0", "id": id, "result": {
                "content": [{"type": "text", "text": "found"}],
                "echoed_arguments": body["params"]["arguments"],
            }}),
            _ => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        })
    }
    let calls = CallLog::default();
    let app = Router::new()
        .route("/", post(handle))
        .with_state(calls.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    calls
}

/// An OAuth token endpoint at `/token` that issues a fixed token.
fn serve_token_endpoint(listener: tokio::net::TcpListener) {
    async fn respond() -> impl IntoResponse {
        Json(
            json!({"access_token": "at_private", "refresh_token": "rt_private", "expires_in": 3600}),
        )
    }
    let app = Router::new().route("/token", post(respond));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

/// A gateway whose egress policy opens `127.0.0.1` on `ports`. Tool search is off, so
/// `tools/list` asks every enabled server for its tools (through the private client) instead
/// of answering from the search index with the meta-tools only.
async fn gateway_opening(ports: &[u16]) -> common::TestServer {
    let loopback = IpRange::host("127.0.0.1".parse::<IpAddr>().unwrap());
    let opened = ports
        .iter()
        .map(|&port| PrivateNetwork {
            range: loopback,
            port,
        })
        .collect();
    common::TestServer::start_with_egress(EgressPolicy::opening_loopback_for_tests(opened), |c| {
        c.mcp_tool_search_mode = "none".into()
    })
    .await
}

// ─── people and records ─────────────────────────────────────────────────────

async fn init_admin(server: &common::TestServer) -> (String, Uuid) {
    let v: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let id = v["user_id"].as_str().unwrap().to_string();
    let uuid = Uuid::parse_str(&id).unwrap();
    (id, uuid)
}

/// A user who is not a superuser, with `role` set in the database (where it is read from).
async fn create_user(
    server: &common::TestServer,
    admin_id: &str,
    name: &str,
    role: &str,
) -> String {
    let v: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        admin_id,
        "admin",
    )
    .json(&json!({"username": name, "email": format!("{name}@test.local")}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let id = v["id"].as_str().unwrap().to_string();
    set_role(server, &id, role).await;
    id
}

async fn set_role(server: &common::TestServer, user_id: &str, role: &str) {
    sqlx::query("UPDATE users SET role = $2::user_role WHERE id = $1")
        .bind(Uuid::parse_str(user_id).unwrap())
        .bind(role)
        .execute(&server.db)
        .await
        .unwrap();
}

async fn seed_agent(server: &common::TestServer, owner: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, is_public) \
         VALUES ($1, $2, 'x:1', 'stopped', false) RETURNING id",
    )
    .bind(name)
    .bind(owner)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// A connector row written directly, bypassing the checks registration makes.
async fn seed_connector(
    server: &common::TestServer,
    owner: Uuid,
    name: &str,
    url: &str,
    private_network: bool,
) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO mcp_connectors (provider_type, owner_id, name, url, auth_type, private_network) \
         VALUES ('mcp_server', $1, $2, $3, 'none', $4) RETURNING id",
    )
    .bind(owner)
    .bind(name)
    .bind(url)
    .bind(private_network)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

// ─── requests ───────────────────────────────────────────────────────────────

/// `POST /api/mcp/connectors` as a superuser (`superuser`) or a non-superuser.
async fn register(
    server: &common::TestServer,
    user_id: &str,
    superuser: bool,
    name: &str,
    url: &str,
) -> reqwest::Response {
    let rb = server.client.post(server.url("/api/mcp/connectors"));
    let rb = if superuser {
        common::as_superuser(rb, user_id, "admin")
    } else {
        common::as_member(rb, user_id, "someone")
    };
    rb.json(&json!({"name": name, "url": url}))
        .send()
        .await
        .unwrap()
}

async fn probe(server: &common::TestServer, user_id: &str, url: &str) -> reqwest::Response {
    common::as_member(
        server.client.post(server.url("/api/mcp/connectors/probe")),
        user_id,
        "someone",
    )
    .json(&json!({"url": url}))
    .send()
    .await
    .unwrap()
}

async fn change_url(
    server: &common::TestServer,
    user_id: &str,
    connector: &str,
    url: &str,
) -> reqwest::Response {
    common::as_member(
        server
            .client
            .patch(server.url(&format!("/api/mcp/connectors/{connector}"))),
        user_id,
        "someone",
    )
    .json(&json!({"url": url}))
    .send()
    .await
    .unwrap()
}

/// An agent's MCP session: its gateway credential plus the traceparent of a live flow.
struct AgentSession {
    agent: Uuid,
    token: String,
    traceparent: String,
}

impl AgentSession {
    async fn open(server: &common::TestServer, owner: Uuid, name: &str) -> Self {
        let agent = seed_agent(server, owner, name).await;
        let token = common::mint_gateway_token(&server.db, agent).await;
        let (_, traceparent) = common::open_flow(&server.db, owner, agent).await;
        Self {
            agent,
            token,
            traceparent,
        }
    }

    /// Enable `connector` for this agent, as its owner would: no connector reaches an agent
    /// until it is enabled for it.
    async fn enable(&self, server: &common::TestServer, owner_id: &str, connector: Uuid) {
        let res = common::as_superuser(
            server.client.put(server.url(&format!(
                "/api/mcp/agents/{}/connectors/{connector}",
                self.agent
            ))),
            owner_id,
            "admin",
        )
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
        assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());
    }

    async fn rpc(&self, server: &common::TestServer, body: Value) -> Value {
        server
            .client
            .post(server.url("/api/mcp"))
            .bearer_auth(&self.token)
            .header("traceparent", &self.traceparent)
            .json(&body)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap()
    }

    async fn tool_names(&self, server: &common::TestServer) -> Vec<String> {
        let body = self
            .rpc(
                server,
                json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}),
            )
            .await;
        body["result"]["tools"]
            .as_array()
            .unwrap_or_else(|| panic!("tools/list failed: {body}"))
            .iter()
            .filter_map(|t| t["name"].as_str().map(str::to_string))
            .collect()
    }
}

// ─── tests ──────────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn an_admin_adds_a_private_server_and_an_agent_calls_its_tools() {
    let (mcp_listener, port) = listener().await;
    let calls = serve_mcp(mcp_listener);
    let server = gateway_opening(&[port]).await;
    let (admin_id, admin) = init_admin(&server).await;

    let res = register(
        &server,
        &admin_id,
        true,
        "corp-records",
        &format!("http://127.0.0.1:{port}"),
    )
    .await;
    assert_eq!(res.status(), 201, "{}", res.text().await.unwrap());
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["data"]["private_network"], true, "{body}");
    let connector = Uuid::parse_str(body["data"]["connector_id"].as_str().unwrap()).unwrap();

    let session = AgentSession::open(&server, admin, "records-agent").await;
    session.enable(&server, &admin_id, connector).await;
    let tool = format!("{}__{TOOL}", connector_prefix(connector));
    let names = session.tool_names(&server).await;
    assert!(
        names.contains(&tool),
        "the private server's tool is listed: {names:?}"
    );

    let body = session
        .rpc(
            &server,
            json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                   "params": {"name": tool, "arguments": {"id": "42"}}}),
        )
        .await;
    assert_eq!(body["result"]["echoed_arguments"]["id"], "42", "{body}");
    assert!(calls.lock().unwrap().iter().any(|m| m == "tools/call"));

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_user_with_the_admin_role_may_add_one_without_being_a_superuser() {
    let (mcp_listener, port) = listener().await;
    serve_mcp(mcp_listener);
    let server = gateway_opening(&[port]).await;
    let (admin_id, _) = init_admin(&server).await;
    let org_admin = create_user(&server, &admin_id, "org-admin", "admin").await;

    let res = register(
        &server,
        &org_admin,
        false,
        "corp-records",
        &format!("http://127.0.0.1:{port}"),
    )
    .await;
    assert_eq!(res.status(), 201, "{}", res.text().await.unwrap());
    assert_eq!(
        res.json::<Value>().await.unwrap()["data"]["private_network"],
        true
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_member_may_not_add_probe_or_point_a_connector_at_a_private_server() {
    let (mcp_listener, port) = listener().await;
    let calls = serve_mcp(mcp_listener);
    let server = gateway_opening(&[port]).await;
    let (admin_id, _) = init_admin(&server).await;
    let member = create_user(&server, &admin_id, "member", "member").await;
    let private_url = format!("http://127.0.0.1:{port}");

    let res = register(&server, &member, false, "corp-records", &private_url).await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());

    let res = probe(&server, &member, &private_url).await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());

    // The member's own public connector cannot be moved onto the private network either.
    let own = seed_connector(
        &server,
        Uuid::parse_str(&member).unwrap(),
        "public-one",
        "https://mcp.example.com",
        false,
    )
    .await;
    let res = change_url(&server, &member, &own.to_string(), &private_url).await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());

    assert!(
        calls.lock().unwrap().is_empty(),
        "nothing reached the private server"
    );
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_admin_who_is_demoted_may_no_longer_change_where_it_points() {
    let (first_listener, first) = listener().await;
    let (second_listener, second) = listener().await;
    serve_mcp(first_listener);
    serve_mcp(second_listener);
    let server = gateway_opening(&[first, second]).await;
    let (admin_id, _) = init_admin(&server).await;
    let org_admin = create_user(&server, &admin_id, "org-admin", "admin").await;

    let res = register(
        &server,
        &org_admin,
        false,
        "corp-records",
        &format!("http://127.0.0.1:{first}"),
    )
    .await;
    assert_eq!(res.status(), 201, "{}", res.text().await.unwrap());
    let body: Value = res.json().await.unwrap();
    let connector = body["data"]["connector_id"].as_str().unwrap().to_string();

    set_role(&server, &org_admin, "member").await;
    let res = change_url(
        &server,
        &org_admin,
        &connector,
        &format!("http://127.0.0.1:{second}"),
    )
    .await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_address_or_port_that_is_not_opened_is_refused() {
    let (opened_listener, opened) = listener().await;
    let (closed_listener, closed) = listener().await;
    serve_mcp(opened_listener);
    let calls = serve_mcp(closed_listener);
    let server = gateway_opening(&[opened]).await;
    let (admin_id, _) = init_admin(&server).await;

    // The opened address on a port no entry opens.
    let res = register(
        &server,
        &admin_id,
        true,
        "wrong-port",
        &format!("http://127.0.0.1:{closed}"),
    )
    .await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());
    // An address no entry opens, on the opened port.
    let res = register(
        &server,
        &admin_id,
        true,
        "wrong-host",
        &format!("http://10.255.255.1:{opened}"),
    )
    .await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());
    // Always denied, whatever is opened.
    let res = register(
        &server,
        &admin_id,
        true,
        "metadata",
        &format!("http://169.254.169.254:{opened}"),
    )
    .await;
    assert_eq!(res.status(), 400, "{}", res.text().await.unwrap());

    assert!(
        calls.lock().unwrap().is_empty(),
        "nothing reached the closed port"
    );
    server.cleanup().await;
}

/// A private connector saved while its port was opened, which `MCP_PRIVATE_NETWORKS` no longer
/// opens: written directly, since registration would refuse it today. The gateway must not
/// call it, and the resolver cannot catch this (the URL is an IP literal and carries a port).
#[tokio::test]
#[serial]
async fn a_saved_private_server_whose_port_was_closed_is_not_called() {
    let (opened_listener, opened) = listener().await;
    let (closed_listener, closed) = listener().await;
    serve_mcp(opened_listener);
    let calls = serve_mcp(closed_listener);
    let server = gateway_opening(&[opened]).await;
    let (admin_id, admin) = init_admin(&server).await;
    let still_open = seed_connector(
        &server,
        admin,
        "still-open",
        &format!("http://127.0.0.1:{opened}"),
        true,
    )
    .await;
    let closed_since = seed_connector(
        &server,
        admin,
        "closed-since",
        &format!("http://127.0.0.1:{closed}"),
        true,
    )
    .await;

    let session = AgentSession::open(&server, admin, "records-agent").await;
    session.enable(&server, &admin_id, still_open).await;
    session.enable(&server, &admin_id, closed_since).await;
    let names = session.tool_names(&server).await;
    // The connector on the opened port is listed, so the one missing was left out for its port.
    let open_tool = format!("{}__{TOOL}", connector_prefix(still_open));
    assert!(names.contains(&open_tool), "{names:?}");
    let closed_prefix = connector_prefix(closed_since);
    assert!(
        !names.iter().any(|n| n.starts_with(&closed_prefix)),
        "a closed port's tools are not listed: {names:?}"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "the closed port was never called"
    );

    server.cleanup().await;
}

/// The OAuth token exchange of a private connector goes through the private client, to an
/// identity provider that is itself on the private network.
#[tokio::test]
#[serial]
async fn oauth_on_a_private_connector_exchanges_its_code_on_the_private_network() {
    let (mcp_listener, mcp_port) = listener().await;
    let (idp_listener, idp_port) = listener().await;
    serve_mcp(mcp_listener);
    serve_token_endpoint(idp_listener);
    // SAFETY: serialized by `#[serial]`, read when the server starts.
    unsafe {
        std::env::set_var("OAUTH_STATE_SIGNING_KEY", OAUTH_SIGNING_KEY);
        std::env::set_var("TEST_MCP_GATEWAY_PUBLIC_URL", "https://gateway.test.local");
    }
    let server = gateway_opening(&[mcp_port, idp_port]).await;
    let (_, admin) = init_admin(&server).await;
    let connector = seed_connector(
        &server,
        admin,
        "corp-oauth",
        &format!("http://127.0.0.1:{mcp_port}"),
        true,
    )
    .await;
    sqlx::query(
        "UPDATE mcp_connectors SET auth_type = 'oauth2', oauth_token_endpoint = $2, \
         oauth_authorization_endpoint = 'https://idp.corp.internal/authorize', \
         oauth_client_id = 'test-client' WHERE id = $1",
    )
    .bind(connector)
    .bind(format!("http://127.0.0.1:{idp_port}/token"))
    .execute(&server.db)
    .await
    .unwrap();

    let state = OAuthState::new(
        admin,
        connector,
        "verifier123".into(),
        Some("https://gateway.test.local/done".into()),
    );
    let signed = sign_state(&state, OAUTH_SIGNING_KEY);
    let res = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
        .get(server.url("/api/mcp/oauth/callback"))
        .query(&[("code", "authcode123"), ("state", signed.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());

    let (status, setup): (String, Option<String>) = sqlx::query_as(
        "SELECT c.status, m.setup_status FROM mcp_user_connections c \
         JOIN mcp_connectors m ON m.id = c.connector_id \
         WHERE c.user_id = $1 AND c.connector_id = $2",
    )
    .bind(admin)
    .bind(connector)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(status, "ACTIVE");
    assert_eq!(
        setup.as_deref(),
        Some("active"),
        "the live check reached the private server too"
    );

    // SAFETY: as above.
    unsafe {
        std::env::remove_var("OAUTH_STATE_SIGNING_KEY");
        std::env::remove_var("TEST_MCP_GATEWAY_PUBLIC_URL");
    }
    server.cleanup().await;
}
