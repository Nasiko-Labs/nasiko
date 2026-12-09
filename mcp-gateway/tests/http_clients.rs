//! HTTP-client tests for the MCP gateway providers, using `mockito` to stand up
//! fake MCP backends and a fake Composio v3/v3.1 API. These exercise the wire
//! parsing (JSON vs SSE, nested vs flat Composio envelopes, error handling) that
//! can't be covered by pure unit tests.

use std::collections::HashMap;

use nasiko_mcp_gateway::provider::{
    ComposioProvider, ConnectedAccounts, GenericMcpProvider, ToolProvider,
};
use nasiko_mcp_gateway::types::{MCPServerConfig, ServerType};
use uuid::Uuid;

fn cfg(url: String) -> MCPServerConfig {
    MCPServerConfig {
        connector_id: Uuid::new_v4(),
        kind: ServerType::Mcp,
        name: "serpapi".into(),
        url,
        headers: HashMap::new(),
        transport: "streamable_http".into(),
        trusted: false,
        private_network: false,
        system: false,
        tool_names: vec![],
        instructions: None,
    }
}

// ─── GenericMcpProvider (streamable-HTTP transport) ─────────────────────────

#[tokio::test]
async fn generic_parses_application_json() {
    let mut srv = mockito::Server::new_async().await;
    let m = srv
        .mock("POST", "/mcp")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"search"}]}}"#)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let tools = provider
        .list_tools(
            &cfg(format!("{}/mcp", srv.url())),
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "search");
    m.assert_async().await;
}

#[tokio::test]
async fn generic_parses_event_stream() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("POST", "/mcp")
        .with_status(200)
        .with_header("content-type", "text/event-stream")
        .with_body(
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n",
        )
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"ping","params":{}});
    let resp = provider
        .request(
            &cfg(format!("{}/mcp", srv.url())),
            &body,
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
    assert_eq!(resp["result"]["ok"], true);
}

#[tokio::test]
async fn generic_non_2xx_is_error() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("POST", "/mcp")
        .with_status(500)
        .with_body("boom")
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    assert!(
        provider
            .request(
                &cfg(format!("{}/mcp", srv.url())),
                &body,
                std::time::Duration::from_secs(5),
                None
            )
            .await
            .is_err()
    );
}

#[tokio::test]
async fn generic_injects_auth_headers() {
    let mut srv = mockito::Server::new_async().await;
    let m = srv
        .mock("POST", "/mcp")
        .match_header("authorization", "Bearer sk-xyz")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let mut headers = HashMap::new();
    headers.insert("Authorization".to_string(), "Bearer sk-xyz".to_string());
    let server = MCPServerConfig {
        connector_id: Uuid::new_v4(),
        kind: ServerType::Mcp,
        name: "serpapi".into(),
        url: format!("{}/mcp", srv.url()),
        headers,
        transport: "streamable_http".into(),
        trusted: false,
        private_network: false,
        system: false,
        tool_names: vec![],
        instructions: None,
    };
    provider
        .list_tools(&server, std::time::Duration::from_secs(5), None)
        .await
        .unwrap();
    m.assert_async().await; // fails if the auth header wasn't sent
}

#[tokio::test]
async fn generic_propagates_traceparent_when_provided() {
    let mut srv = mockito::Server::new_async().await;
    let m = srv
        .mock("POST", "/mcp")
        .match_header("traceparent", "00-abc123-def456-01")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    provider
        .list_tools(
            &cfg(format!("{}/mcp", srv.url())),
            std::time::Duration::from_secs(5),
            Some("00-abc123-def456-01"),
        )
        .await
        .unwrap();
    m.assert_async().await; // fails if traceparent wasn't forwarded to the backend
}

#[tokio::test]
async fn generic_omits_traceparent_when_absent() {
    let mut srv = mockito::Server::new_async().await;
    let m = srv
        .mock("POST", "/mcp")
        .match_header("traceparent", mockito::Matcher::Missing)
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    provider
        .list_tools(
            &cfg(format!("{}/mcp", srv.url())),
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
    m.assert_async().await;
}

// A stateful MCP backend (SDK default) rejects a session-less `tools/list` with
// 400/"session", so the client must run the `initialize` handshake, capture the
// `Mcp-Session-Id`, and retry with it. Proves #4's fix end-to-end.
#[tokio::test]
async fn generic_stateful_backend_negotiates_session() {
    let mut srv = mockito::Server::new_async().await;

    // initialize → issues a session id (distinct from notifications/initialized)
    let init = srv
        .mock("POST", "/mcp")
        .match_body(mockito::Matcher::Regex("\"initialize\"".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_header("mcp-session-id", "sess-123")
        .with_body(r#"{"jsonrpc":"2.0","id":"init","result":{"protocolVersion":"2025-06-18","capabilities":{}}}"#)
        .create_async()
        .await;

    // bare tools/list (no session header) → stateful server rejects it
    let bare = srv
        .mock("POST", "/mcp")
        .match_body(mockito::Matcher::Regex("tools/list".into()))
        .match_header("mcp-session-id", mockito::Matcher::Missing)
        .with_status(400)
        .with_body("Bad Request: Missing session ID")
        .create_async()
        .await;

    // tools/list WITH the negotiated session id → succeeds
    let ok = srv
        .mock("POST", "/mcp")
        .match_body(mockito::Matcher::Regex("tools/list".into()))
        .match_header("mcp-session-id", "sess-123")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"search"}]}}"#)
        .create_async()
        .await;

    // best-effort notifications/initialized follow-up
    srv.mock("POST", "/mcp")
        .match_body(mockito::Matcher::Regex("notifications/initialized".into()))
        .with_status(202)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let tools = provider
        .list_tools(
            &cfg(format!("{}/mcp", srv.url())),
            std::time::Duration::from_secs(5),
            None,
        )
        .await
        .unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "search");

    bare.assert_async().await;
    init.assert_async().await;
    ok.assert_async().await;
}

// A 400 that ISN'T about a session must stay a hard error — the session
// fallback must not swallow unrelated bad-request failures.
#[tokio::test]
async fn generic_non_session_400_stays_error() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("POST", "/mcp")
        .with_status(400)
        .with_body("Bad Request: malformed params")
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
    let body = serde_json::json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}});
    assert!(
        provider
            .request(
                &cfg(format!("{}/mcp", srv.url())),
                &body,
                std::time::Duration::from_secs(5),
                None
            )
            .await
            .is_err()
    );
}

// ─── ComposioProvider (v3 / v3.1) ───────────────────────────────────────────

fn composio(url: String) -> ComposioProvider {
    ComposioProvider::new(reqwest::Client::new(), "ak_test".into(), url)
}

#[tokio::test]
async fn composio_create_auth_config_nested_and_flat_id() {
    let mut srv = mockito::Server::new_async().await;
    // Preferred: id nested under auth_config.
    let m = srv
        .mock("POST", "/api/v3/auth_configs")
        .match_header("x-api-key", "ak_test")
        .with_status(201)
        .with_body(r#"{"toolkit":{"slug":"gmail"},"auth_config":{"id":"ac_nested"}}"#)
        .create_async()
        .await;
    let p = composio(srv.url());
    let created = p
        .create_auth_config("gmail", true, None, None, None)
        .await
        .unwrap();
    assert_eq!(created.auth_config_id, "ac_nested");
    m.assert_async().await;

    // Fallback: flat top-level id.
    let mut srv2 = mockito::Server::new_async().await;
    srv2.mock("POST", "/api/v3/auth_configs")
        .with_status(201)
        .with_body(r#"{"id":"ac_flat"}"#)
        .create_async()
        .await;
    let created = composio(srv2.url())
        .create_auth_config("gmail", true, None, None, None)
        .await
        .unwrap();
    assert_eq!(created.auth_config_id, "ac_flat");
}

#[tokio::test]
async fn composio_initiate_connection_reads_redirect() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("POST", "/api/v3/connected_accounts/link")
        .with_status(200)
        .with_body(r#"{"redirect_url":"https://auth.example/authorize","status":"INITIATED"}"#)
        .create_async()
        .await;
    let out = composio(srv.url())
        .initiate_connection("u1", "ac_1", Some("https://cb"))
        .await
        .unwrap();
    assert_eq!(
        out.redirect_url.as_deref(),
        Some("https://auth.example/authorize")
    );
    assert_eq!(out.status, "INITIATED");
}

#[tokio::test]
async fn composio_check_status_matches_by_auth_config() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock(
        "GET",
        mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()),
    )
    .with_status(200)
    .with_body(
        r#"{"items":[
                {"id":"ca_other","status":"ACTIVE","auth_config":{"id":"ac_other"}},
                {"id":"ca_1","status":"ACTIVE","auth_config":{"id":"ac_1"}}
            ]}"#,
    )
    .create_async()
    .await;
    let out = composio(srv.url())
        .check_connection_status("u1", "ac_1")
        .await
        .unwrap();
    assert_eq!(out.account_id.as_deref(), Some("ca_1"));
    assert_eq!(out.status, "ACTIVE");
}

// Two accounts for the SAME auth_config (a common real case: a first OAuth
// attempt expired, then a successful retry). The client must pick the ACTIVE
// one regardless of array order — never bind to the dead EXPIRED account.
#[tokio::test]
async fn composio_check_status_prefers_active_over_expired_regardless_of_order() {
    // Dead account listed FIRST — the old "return first match" would pick it.
    let mut srv = mockito::Server::new_async().await;
    srv.mock(
        "GET",
        mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()),
    )
    .with_status(200)
    .with_body(
        r#"{"items":[
                {"id":"ca_expired","status":"EXPIRED","auth_config":{"id":"ac_1"}},
                {"id":"ca_active","status":"ACTIVE","auth_config":{"id":"ac_1"}}
            ]}"#,
    )
    .create_async()
    .await;
    let out = composio(srv.url())
        .check_connection_status("u1", "ac_1")
        .await
        .unwrap();
    assert_eq!(
        out.account_id.as_deref(),
        Some("ca_active"),
        "must pick the ACTIVE account, not the expired one"
    );
    assert_eq!(out.status, "ACTIVE");

    // Same, ACTIVE listed first — must still pick ACTIVE (order-independent).
    let mut srv2 = mockito::Server::new_async().await;
    srv2.mock(
        "GET",
        mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()),
    )
    .with_status(200)
    .with_body(
        r#"{"items":[
                {"id":"ca_active","status":"ACTIVE","auth_config":{"id":"ac_1"}},
                {"id":"ca_expired","status":"EXPIRED","auth_config":{"id":"ac_1"}}
            ]}"#,
    )
    .create_async()
    .await;
    let out2 = composio(srv2.url())
        .check_connection_status("u1", "ac_1")
        .await
        .unwrap();
    assert_eq!(out2.account_id.as_deref(), Some("ca_active"));
}

// Multiple ACTIVE accounts → prefer the most recent by timestamp.
#[tokio::test]
async fn composio_check_status_breaks_active_ties_by_recency() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("GET", mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()))
        .with_status(200)
        .with_body(
            r#"{"items":[
                {"id":"ca_new","status":"ACTIVE","auth_config":{"id":"ac_1"},"created_at":"2026-02-01T00:00:00Z"},
                {"id":"ca_old","status":"ACTIVE","auth_config":{"id":"ac_1"},"created_at":"2026-01-01T00:00:00Z"}
            ]}"#,
        )
        .create_async()
        .await;
    let out = composio(srv.url())
        .check_connection_status("u1", "ac_1")
        .await
        .unwrap();
    assert_eq!(
        out.account_id.as_deref(),
        Some("ca_new"),
        "newest ACTIVE by created_at must win"
    );
}

// No ACTIVE account → still report the (newest) non-active status, so the
// callback correctly says "not active yet" instead of binding a dead account.
#[tokio::test]
async fn composio_check_status_reports_non_active_when_none_active() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock(
        "GET",
        mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()),
    )
    .with_status(200)
    .with_body(
        r#"{"items":[
                {"id":"ca_expired","status":"EXPIRED","auth_config":{"id":"ac_1"}}
            ]}"#,
    )
    .create_async()
    .await;
    let out = composio(srv.url())
        .check_connection_status("u1", "ac_1")
        .await
        .unwrap();
    assert_eq!(out.status, "EXPIRED");
    assert_eq!(out.account_id.as_deref(), Some("ca_expired"));
}

#[tokio::test]
async fn composio_check_status_not_found() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock(
        "GET",
        mockito::Matcher::Regex("/api/v3/connected_accounts.*".into()),
    )
    .with_status(200)
    .with_body(r#"{"items":[]}"#)
    .create_async()
    .await;
    let out = composio(srv.url())
        .check_connection_status("u1", "ac_missing")
        .await
        .unwrap();
    assert_eq!(out.status, "NOT_FOUND");
    assert!(out.account_id.is_none());
}

#[tokio::test]
async fn composio_list_toolkit_tools_calls_v3_1_with_singular_toolkit_slug() {
    // Guards the v3 → v3.1 migration (see `list_toolkit_tools`'s doc comment in
    // composio.rs): v3's plural `toolkit_slugs` filter was unreliable, so the client must send
    // v3.1's documented singular `toolkit_slug` against `/api/v3.1/tools` — not the old
    // `/api/v3/tools` endpoint or the old plural param name.
    let mut srv = mockito::Server::new_async().await;
    let m = srv
        .mock("GET", "/api/v3.1/tools")
        .match_query(mockito::Matcher::UrlEncoded(
            "toolkit_slug".into(),
            "github".into(),
        ))
        .with_status(200)
        .with_body(
            r#"{"items":[
                {"slug":"GITHUB_CREATE_AN_ISSUE","description":"create issue"},
                {"slug":"GITHUB_LIST_REPOS","description":"list repos","toolkit":{"slug":"github"}}
            ]}"#,
        )
        .create_async()
        .await;

    let tools = composio(srv.url())
        .list_toolkit_tools("github")
        .await
        .unwrap();

    m.assert_async().await;
    let names: Vec<&str> = tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, vec!["GITHUB_CREATE_AN_ISSUE", "GITHUB_LIST_REPOS"]);
    assert_eq!(tools[0].description.as_deref(), Some("create issue"));
}

#[tokio::test]
async fn composio_create_session_nested_and_flat() {
    // Nested `mcp` envelope.
    let mut srv = mockito::Server::new_async().await;
    srv.mock("POST", "/api/v3.1/tool_router/session")
        .with_status(200)
        .with_body(r#"{"session_id":"s1","mcp":{"url":"https://mcp.composio/x","headers":{"x-api-key":"k"}}}"#)
        .create_async()
        .await;
    let accounts: ConnectedAccounts = HashMap::new();
    let s = composio(srv.url())
        .create_session("u1", &accounts)
        .await
        .unwrap();
    assert_eq!(s.session_id, "s1");
    assert_eq!(s.mcp_url, "https://mcp.composio/x");
    // x-api-key is always injected (the real API omits headers; the MCP url 401s
    // without it), overriding whatever the response carried.
    assert_eq!(
        s.mcp_headers.get("x-api-key").map(String::as_str),
        Some("ak_test")
    );

    // Flat envelope (id / mcp_url), no headers in response → x-api-key still injected.
    let mut srv2 = mockito::Server::new_async().await;
    srv2.mock("POST", "/api/v3.1/tool_router/session")
        .with_status(200)
        .with_body(r#"{"id":"s2","mcp_url":"https://mcp/y"}"#)
        .create_async()
        .await;
    let s = composio(srv2.url())
        .create_session("u1", &accounts)
        .await
        .unwrap();
    assert_eq!(s.session_id, "s2");
    assert_eq!(s.mcp_url, "https://mcp/y");
    assert_eq!(
        s.mcp_headers.get("x-api-key").map(String::as_str),
        Some("ak_test")
    );
}

#[tokio::test]
async fn composio_reuse_session_404_is_none() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("GET", "/api/v3.1/tool_router/session/dead")
        .with_status(404)
        .create_async()
        .await;
    assert!(
        composio(srv.url())
            .reuse_session("dead")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn composio_patch_and_revoke_status_semantics() {
    let mut srv = mockito::Server::new_async().await;
    srv.mock("PATCH", "/api/v3.1/tool_router/session/s1")
        .with_status(200)
        .create_async()
        .await;
    srv.mock("POST", "/api/v3.1/connected_accounts/ca_1/revoke")
        .with_status(200)
        .create_async()
        .await;
    let accounts: ConnectedAccounts = HashMap::new();
    let p = composio(srv.url());
    assert!(p.patch_session("s1", &accounts).await.unwrap());
    assert!(p.revoke_connection("ca_1").await.unwrap());

    // Failures degrade to false, not error.
    let mut srv2 = mockito::Server::new_async().await;
    srv2.mock("PATCH", "/api/v3.1/tool_router/session/s2")
        .with_status(500)
        .create_async()
        .await;
    srv2.mock("POST", "/api/v3.1/connected_accounts/ca_2/revoke")
        .with_status(404)
        .create_async()
        .await;
    let p2 = composio(srv2.url());
    assert!(!p2.patch_session("s2", &accounts).await.unwrap());
    assert!(!p2.revoke_connection("ca_2").await.unwrap());
}

// ─── SSRF-guard `trusted` split (Step 7) ─────────────────────────────────────
//
// The single most important test in the whole MCP-server-upload plan: proves
// `trusted: true` configs route around the SSRF guard (as an uploaded-build
// connector's platform-resolved container address must), while `trusted: false`
// configs are still rejected exactly as before. Deliberately targets the mock
// server via the *hostname* "localhost", not the literal IP "127.0.0.1" —
// reqwest/hyper only invoke a custom DNS `Resolve` implementation (which is
// where `GuardedResolver` lives) for hostnames; a literal IP in the URL bypasses
// resolution entirely, which would make this test pass regardless of whether
// the guard actually works.

fn loopback_cfg(port: u16, trusted: bool) -> MCPServerConfig {
    MCPServerConfig {
        connector_id: Uuid::new_v4(),
        kind: ServerType::Mcp,
        name: "loopback-test".into(),
        url: format!("http://localhost:{port}/mcp"),
        headers: HashMap::new(),
        transport: "streamable_http".into(),
        trusted,
        private_network: false,
        system: false,
        tool_names: vec![],
        instructions: None,
    }
}

#[tokio::test]
async fn trusted_config_bypasses_ssrf_guard_against_loopback() {
    let mut srv = mockito::Server::new_async().await;
    let port = srv.socket_address().port();
    let m = srv
        .mock("POST", "/mcp")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(
        nasiko_mcp_gateway::net::guarded_http_client(),
        reqwest::Client::new(),
    );
    let server = loopback_cfg(port, true);
    provider
        .list_tools(&server, std::time::Duration::from_secs(5), None)
        .await
        .expect("trusted=true must reach a loopback backend via the plain client");
    m.assert_async().await;
}

#[tokio::test]
async fn untrusted_config_is_still_rejected_by_ssrf_guard_against_loopback() {
    let mut srv = mockito::Server::new_async().await;
    let port = srv.socket_address().port();
    // No mock registered — if the guard fails to reject, the request would 404,
    // which would also fail the assertion below, but for the wrong reason. The
    // guard must fail at DNS-resolution time, before any HTTP request is sent.
    let _never_called = srv
        .mock("POST", "/mcp")
        .expect(0)
        .with_status(200)
        .create_async()
        .await;

    let provider = GenericMcpProvider::new(
        nasiko_mcp_gateway::net::guarded_http_client(),
        reqwest::Client::new(),
    );
    let server = loopback_cfg(port, false);
    let err = provider
        .list_tools(&server, std::time::Duration::from_secs(5), None)
        .await
        .expect_err("trusted=false must be rejected by the SSRF guard for a loopback address");
    // reqwest wraps the resolver's error ("http error: error sending request...")
    // so the guard's own message lives in the `source()` chain, not top-level
    // Display — walk it to confirm this is genuinely GuardedResolver's rejection
    // and not some other transport failure.
    let mut cause: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(&err);
    let mut found = false;
    while let Some(e) = cause {
        if e.to_string().contains("did not resolve to any allowed") {
            found = true;
            break;
        }
        cause = e.source();
    }
    assert!(
        found,
        "expected the GuardedResolver's rejection in the error chain, got: {err}"
    );
    _never_called.assert_async().await;
}

/// User-registered servers get a new connection per request; Composio reuses one.
#[tokio::test]
async fn only_composio_reuses_connections() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for (kind, expected) in [(ServerType::Mcp, 2), (ServerType::Composio, 1)] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                counter.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
                    let reply = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                        body.len()
                    );
                    let mut buf = [0u8; 8192];
                    while sock.read(&mut buf).await.is_ok_and(|n| n > 0) {
                        if sock.write_all(reply.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let provider = GenericMcpProvider::new(
            nasiko_mcp_gateway::net::guarded_http_client_no_reuse(),
            reqwest::Client::new(),
        )
        .with_composio_client(nasiko_mcp_gateway::net::guarded_http_client());
        // The literal IP skips the guard's resolver.
        let server = MCPServerConfig {
            kind,
            url: format!("http://{addr}/mcp"),
            ..loopback_cfg(addr.port(), false)
        };
        for _ in 0..2 {
            provider
                .list_tools(&server, std::time::Duration::from_secs(5), None)
                .await
                .unwrap();
        }
        assert_eq!(accepted.load(Ordering::SeqCst), expected, "{kind:?}");
    }
}
