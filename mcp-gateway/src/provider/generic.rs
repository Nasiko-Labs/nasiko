//! Generic streamable-HTTP MCP client.
//!
//! Faithful Rust port of the PoC's `tool_aggregator.call_backend`. This is the
//! shared transport the gateway uses to talk to **any** MCP JSON-RPC endpoint —
//! a generic third-party server (SerpAPI, Firecrawl, …) *and* the per-user
//! Composio Tool Router session URL, which is itself just an MCP endpoint. It is
//! not tied to any auth type: credentials are already baked into
//! `MCPServerConfig.headers` / `.url` by the session resolver before we get here.
//!
//! MCP's streamable-HTTP transport may answer a single JSON-RPC request with
//! either `application/json` or a `text/event-stream` (SSE) body carrying one
//! `data:` frame — this client handles both, exactly like the PoC.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{Value, json};
use uuid::Uuid;

use crate::error::{McpError, Result};
use crate::list_changed::ListChangedWatcher;
use crate::types::{MCPServerConfig, ServerType};

/// Protocol version advertised in the MCP `initialize` handshake when this
/// gateway calls OUT to a backend MCP server. Servers that only speak an
/// older revision negotiate down in their response.
///
/// Distinct from `types::SUPPORTED_PROTOCOL_VERSIONS`/`LATEST_PROTOCOL_VERSION`,
/// which govern what this gateway advertises INWARD to agents calling it —
/// negotiated per client in `protocol::handle_initialize`, not a single pinned
/// constant — a separate concern. Every other outbound call to a backend (probing,
/// OAuth discovery) must reuse *this* constant rather than hardcoding its own
/// copy of the version string: `connectors::probe_initialize` and
/// `oauth`'s discovery probe both used to hardcode the older "2024-11-05"
/// after this one was bumped, so a real, spec-compliant, no-auth backend that
/// only accepts the current version replied 406 to the stale probe — and
/// `classify_response`'s fallback then misreported that 406 as "requires a
/// bearer token", for a reason that had nothing to do with authentication.
pub(crate) const MCP_PROTOCOL_VERSION: &str = "2025-06-18";

/// Default per-request timeout for a `tools/call` forward.
pub const DEFAULT_CALL_TIMEOUT: Duration = Duration::from_secs(60);
/// Shorter timeout for `tools/list` fan-out so one slow backend can't stall the
/// whole aggregation.
pub const LIST_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap on a backend response body — a misbehaving/malicious backend must not be
/// able to force the gateway to buffer an unbounded body into memory.
const MAX_RESPONSE_BYTES: usize = 10 * 1024 * 1024;

/// Read a response body into a string, rejecting anything over [`MAX_RESPONSE_BYTES`]
/// (checks the advertised length first, then enforces while streaming since
/// Content-Length may be absent or dishonest).
async fn read_capped(mut resp: reqwest::Response, server_name: &str) -> Result<String> {
    if let Some(len) = resp.content_length()
        && len as usize > MAX_RESPONSE_BYTES
    {
        return Err(McpError::Backend(format!(
            "backend '{server_name}' response too large ({len} bytes)"
        )));
    }
    let mut buf: Vec<u8> = Vec::new();
    while let Some(chunk) = resp.chunk().await? {
        if buf.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(McpError::Backend(format!(
                "backend '{server_name}' response exceeded {MAX_RESPONSE_BYTES} bytes"
            )));
        }
        buf.extend_from_slice(&chunk);
    }
    String::from_utf8(buf)
        .map_err(|_| McpError::Backend(format!("backend '{server_name}' returned invalid UTF-8")))
}

/// Outcome of one HTTP attempt: a parsed response, or a signal that the backend
/// needs an MCP session we haven't negotiated yet.
enum Attempt {
    Done(Value),
    NeedsSession,
}

/// What opening a backend's server-to-client event stream found.
pub enum ListenOpen {
    /// The backend has no such stream (MCP makes it optional).
    Unsupported,
    /// An open `text/event-stream` response.
    Stream(reqwest::Response),
}

#[derive(Clone)]
pub struct GenericMcpProvider {
    /// SSRF/DNS-rebinding-guarded client — used for every backend whose URL a
    /// user typed in (`server.trusted == false`, the default).
    guarded: reqwest::Client,
    /// Client for Composio backends; defaults to `guarded`.
    composio: reqwest::Client,
    /// Client for backends on a private network the operator opened
    /// (`server.private_network`): `net::private_http_client`. Defaults to `guarded`, which
    /// refuses every private address, so a provider built without one fails closed.
    private: reqwest::Client,
    /// The platform's own shared client — used only for `server.trusted ==
    /// true` (an uploaded-build connector's URL, resolved by
    /// `ContainerRuntime::endpoint()`, never user-typed). See `net.rs`'s
    /// top-of-file doc comment for why both coexist.
    plain: reqwest::Client,
    /// Negotiated `Mcp-Session-Id` per backend URL. In-process (not Redis): an
    /// MCP session is bound to the node that initialized it, so sharing it across
    /// horizontally-scaled nodes would be wrong — each node negotiates its own,
    /// re-negotiating on demand if a cached one goes stale.
    sessions: Arc<Mutex<HashMap<String, String>>>,
    /// Connectors whose server announced `notifications/tools/list_changed` in a response, until
    /// the caller takes the notice ([`take_tools_changed`](Self::take_tools_changed)).
    tools_changed: Arc<Mutex<HashSet<Uuid>>>,
    /// Told when a backend's event stream says its tools changed, between calls. Shared by every
    /// clone of the provider and set once, at startup (`install_watcher`); unset, no stream is
    /// opened and only a notice that rides a call's own response is acted on.
    watcher: Arc<OnceLock<ListChangedWatcher>>,
}

impl GenericMcpProvider {
    /// `guarded` is used for every backend by default; `plain` only for
    /// `server.trusted == true` (see the struct's field docs).
    pub fn new(guarded: reqwest::Client, plain: reqwest::Client) -> Self {
        Self {
            composio: guarded.clone(),
            private: guarded.clone(),
            guarded,
            plain,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            tools_changed: Arc::new(Mutex::new(HashSet::new())),
            watcher: Arc::new(OnceLock::new()),
        }
    }

    /// Give the provider the watcher to tell about `tools/list_changed`. `false` when one is
    /// already installed (the first stays).
    pub fn install_watcher(&self, watcher: ListChangedWatcher) -> bool {
        self.watcher.set(watcher).is_ok()
    }

    /// The installed watcher, when the feature is on.
    pub fn watcher(&self) -> Option<&ListChangedWatcher> {
        self.watcher.get().filter(|w| w.enabled())
    }

    /// Whether `connector_id`'s server announced since the last call that its tools changed
    /// (`notifications/tools/list_changed`, TECH-2026-019 §6); the notice is taken, so it is
    /// acted on once.
    pub fn take_tools_changed(&self, connector_id: Uuid) -> bool {
        self.tools_changed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&connector_id)
    }

    /// Use `client` for Composio backends instead of `guarded`.
    pub fn with_composio_client(mut self, client: reqwest::Client) -> Self {
        self.composio = client;
        self
    }

    /// Use `client` (`net::private_http_client`) for private-network backends instead of
    /// `guarded`.
    pub fn with_private_client(mut self, client: reqwest::Client) -> Self {
        self.private = client;
        self
    }

    /// The client for private-network backends, for the connector's own probe and OAuth
    /// traffic (`McpState::outbound`).
    pub fn private_client(&self) -> &reqwest::Client {
        &self.private
    }

    /// The client to use for one backend, per its `trusted` and `private_network` flags and
    /// its kind.
    fn client_for(&self, server: &MCPServerConfig) -> &reqwest::Client {
        if server.trusted {
            &self.plain
        } else if server.kind == ServerType::Composio {
            &self.composio
        } else if server.private_network {
            &self.private
        } else {
            &self.guarded
        }
    }

    /// POST a JSON-RPC request to an MCP backend and return the parsed response.
    ///
    /// Handles both transport modes transparently: a **stateless** server works
    /// on the first attempt (no extra round-trip — identical to the bare call);
    /// a **stateful** server (the MCP SDK default, which rejects calls lacking
    /// `Mcp-Session-Id`) triggers a one-time `initialize` handshake whose session
    /// id is then cached per backend and reused. A stale session (server restart)
    /// re-negotiates automatically.
    ///
    /// Errors (transport failure, non-2xx, empty stream, bad JSON) are returned
    /// as [`McpError::Backend`] / transport errors so callers can decide whether
    /// to skip the backend (aggregation) or surface the failure (single call).
    pub async fn request(
        &self,
        server: &MCPServerConfig,
        body: &Value,
        timeout: Duration,
        traceparent: Option<&str>,
    ) -> Result<Value> {
        let cached = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&server.url)
            .cloned();
        // Fast path: stateless backends (and already-negotiated sessions) return
        // here on the first attempt, exactly like the original bare request.
        if let Attempt::Done(v) = self
            .send_once(server, body, timeout, traceparent, cached.as_deref())
            .await?
        {
            return Ok(v);
        }
        // Stateful backend with no valid session yet: initialize, cache, retry once.
        let session_id = self
            .initialize_session(server, timeout, traceparent)
            .await?;
        if let Some(sid) = &session_id {
            self.sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(server.url.clone(), sid.clone());
        }
        match self
            .send_once(server, body, timeout, traceparent, session_id.as_deref())
            .await?
        {
            Attempt::Done(v) => Ok(v),
            Attempt::NeedsSession => Err(McpError::Backend(format!(
                "backend '{}' still requires a session after initialize",
                server.name
            ))),
        }
    }

    /// One HTTP attempt. Returns [`Attempt::NeedsSession`] (instead of erroring)
    /// when the backend rejects the call for lack of a valid MCP session, so
    /// [`request`](Self::request) can negotiate one and retry.
    async fn send_once(
        &self,
        server: &MCPServerConfig,
        body: &Value,
        timeout: Duration,
        traceparent: Option<&str>,
        session_id: Option<&str>,
    ) -> Result<Attempt> {
        // `.json()` sets the body and Content-Type. We add Accept for both
        // response encodings, then layer the per-server auth headers on top.
        let mut req = self
            .client_for(server)
            .post(&server.url)
            .timeout(timeout)
            .header("Accept", "application/json, text/event-stream")
            .json(body);
        // Propagate the agent's inbound trace context to the backend so a tool
        // call shows up in the same distributed trace, not as an orphan span.
        if let Some(tp) = traceparent {
            req = req.header("traceparent", tp);
        }
        if let Some(sid) = session_id {
            req = req.header("Mcp-Session-Id", sid);
        }
        for (k, v) in server
            .headers
            .iter()
            .filter(|(k, _)| crate::net::connector_header_allowed(k))
        {
            req = req.header(k.as_str(), v.as_str());
        }

        let resp = req.send().await?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let text = read_capped(resp, &server.name).await?;

        if !status.is_success() {
            // A stateful backend answers a session-less (or stale-session) call
            // with 400/404 mentioning "session" — signal a re-negotiation rather
            // than surfacing it as a hard error.
            let code = status.as_u16();
            if (code == 400 || code == 404) && text.to_lowercase().contains("session") {
                return Ok(Attempt::NeedsSession);
            }
            return Err(McpError::Backend(format!(
                "backend '{}' returned HTTP {}: {}",
                server.name,
                code,
                truncate(&text, 200),
            )));
        }

        if announces_tools_changed(&content_type, &text) {
            self.tools_changed
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(server.connector_id);
        }
        let parsed = parse_jsonrpc(&content_type, &text, &server.name)?;
        // Some backends don't follow the "400/404 + 'session'" convention
        // above — they answer with HTTP 200 and a JSON-RPC-level `error`
        // instead. Recognize that too so the initialize+retry dance still
        // fires for them, rather than treating the error as a normal response.
        if let Some(msg) = parsed
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            && msg.to_lowercase().contains("session")
        {
            return Ok(Attempt::NeedsSession);
        }
        Ok(Attempt::Done(parsed))
    }

    /// Open the backend's server-to-client event stream (`GET` on its endpoint), the channel
    /// MCP servers announce `tools/list_changed` on between calls. The caller reads it.
    ///
    /// Unlike a call, the response is returned unread and the request has no overall timeout
    /// (it would end the stream); `timeout` bounds only the wait for the response head.
    pub async fn open_list_changed_stream(
        &self,
        server: &MCPServerConfig,
        timeout: Duration,
    ) -> Result<ListenOpen> {
        let cached = self
            .sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&server.url)
            .cloned();
        let session = match cached {
            Some(sid) => Some(sid),
            None => {
                let sid = self.initialize_session(server, timeout, None).await?;
                if let Some(sid) = &sid {
                    self.sessions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(server.url.clone(), sid.clone());
                }
                sid
            }
        };
        let mut req = self
            .client_for(server)
            .get(&server.url)
            .header("Accept", "text/event-stream");
        if let Some(sid) = &session {
            req = req.header("Mcp-Session-Id", sid);
        }
        for (k, v) in server
            .headers
            .iter()
            .filter(|(k, _)| crate::net::connector_header_allowed(k))
        {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = tokio::time::timeout(timeout, req.send())
            .await
            .map_err(|_| {
                McpError::Backend(format!(
                    "backend '{}' did not open its event stream in time",
                    server.name
                ))
            })??;
        classify_stream_response(self, server, session.as_deref(), resp)
    }

    /// Perform the MCP `initialize` handshake, returning the negotiated
    /// `Mcp-Session-Id` (None for a stateless server that issues none). Sends the
    /// spec-required `notifications/initialized` follow-up when a session exists.
    async fn initialize_session(
        &self,
        server: &MCPServerConfig,
        timeout: Duration,
        traceparent: Option<&str>,
    ) -> Result<Option<String>> {
        let init = json!({
            "jsonrpc": "2.0",
            "id": "init",
            "method": "initialize",
            "params": {
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "nasiko-mcp-gateway", "version": env!("CARGO_PKG_VERSION")},
            },
        });

        let mut req = self
            .client_for(server)
            .post(&server.url)
            .timeout(timeout)
            .header("Accept", "application/json, text/event-stream")
            .json(&init);
        if let Some(tp) = traceparent {
            req = req.header("traceparent", tp);
        }
        for (k, v) in server
            .headers
            .iter()
            .filter(|(k, _)| crate::net::connector_header_allowed(k))
        {
            req = req.header(k.as_str(), v.as_str());
        }

        let resp = req.send().await?;
        let status = resp.status();
        let session_id = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let text = read_capped(resp, &server.name).await?;
        if !status.is_success() {
            return Err(McpError::Backend(format!(
                "backend '{}' initialize failed HTTP {}: {}",
                server.name,
                status.as_u16(),
                truncate(&text, 200),
            )));
        }

        // Complete the handshake so the server marks the session ready (spec
        // requires this before normal requests). Best-effort — it returns 202
        // with no body — and only meaningful when a session was actually issued.
        if let Some(sid) = &session_id {
            let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            let mut n = self
                .client_for(server)
                .post(&server.url)
                .timeout(timeout)
                .header("Accept", "application/json, text/event-stream")
                .header("Mcp-Session-Id", sid)
                .json(&note);
            if let Some(tp) = traceparent {
                n = n.header("traceparent", tp);
            }
            for (k, v) in server
                .headers
                .iter()
                .filter(|(k, _)| crate::net::connector_header_allowed(k))
            {
                n = n.header(k.as_str(), v.as_str());
            }
            let _ = n.send().await;
        }

        Ok(session_id)
    }

    /// Fetch a backend's tool list. Returns the raw `result.tools` array
    /// (each tool preserved verbatim so the aggregator can namespace `name`).
    pub async fn list_tools(
        &self,
        server: &MCPServerConfig,
        timeout: Duration,
        traceparent: Option<&str>,
    ) -> Result<Vec<Value>> {
        let body = json!({"jsonrpc": "2.0", "method": "tools/list", "id": 1, "params": {}});
        let resp = self.request(server, &body, timeout, traceparent).await?;
        // A JSON-RPC `error` response has no `result` key at all — treating
        // that as "zero tools" (the old `unwrap_or_default` behavior) is
        // indistinguishable from a backend that genuinely has no tools, and
        // silently hides a real failure. Surface it instead.
        if let Some(err) = resp.get("error") {
            let msg = err
                .get("message")
                .and_then(|m| m.as_str())
                .unwrap_or("unknown error");
            return Err(McpError::Backend(format!(
                "backend '{}' tools/list failed: {msg}",
                server.name
            )));
        }
        let tools = resp
            .get("result")
            .and_then(|r| r.get("tools"))
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        Ok(tools)
    }

    /// Forward a `tools/call` to a backend and return its full JSON-RPC response
    /// (the gateway passes the backend's result straight through to the agent).
    pub async fn call_tool(
        &self,
        server: &MCPServerConfig,
        req_id: &Value,
        tool_name: &str,
        arguments: &Value,
        timeout: Duration,
        traceparent: Option<&str>,
    ) -> Result<Value> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "tools/call",
            "params": {"name": tool_name, "arguments": arguments},
        });
        self.request(server, &body, timeout, traceparent).await
    }
}

/// Parse an MCP response body into a JSON value. The streamable-HTTP transport
/// may answer with either `application/json` or a `text/event-stream` (SSE) body
/// carrying the JSON-RPC response, possibly after notifications the server sends
/// first (`notifications/tools/list_changed`, progress) — the response is the
/// first frame that is not a notification. `pub(crate)` so
/// `connectors::probe_initialize` can reuse it (best-effort `instructions`
/// capture from a raw, possibly-SSE, probe response).
pub(crate) fn parse_jsonrpc(content_type: &str, text: &str, server_name: &str) -> Result<Value> {
    if content_type.contains("text/event-stream") {
        for frame in sse_frames(text) {
            let frame: Value = serde_json::from_str(frame)?;
            if !is_notification(&frame) {
                return Ok(frame);
            }
        }
        return Err(McpError::Backend(format!(
            "backend '{server_name}' returned no response in its event-stream"
        )));
    }
    Ok(serde_json::from_str(text)?)
}

/// The non-empty `data:` payloads of an SSE body.
fn sse_frames(text: &str) -> impl Iterator<Item = &str> {
    text.lines()
        .filter_map(|raw| raw.trim().strip_prefix("data:"))
        .map(str::trim)
        .filter(|data| !data.is_empty() && *data != "[DONE]")
}

/// A JSON-RPC notification: a method and no id.
fn is_notification(frame: &Value) -> bool {
    frame.get("method").is_some() && frame.get("id").is_none()
}

/// Whether `frame` is the `notifications/tools/list_changed` notification.
pub(crate) fn is_tools_list_changed(frame: &Value) -> bool {
    is_notification(frame) && frame["method"] == "notifications/tools/list_changed"
}

/// Whether an SSE body carries `notifications/tools/list_changed`.
fn announces_tools_changed(content_type: &str, text: &str) -> bool {
    content_type.contains("text/event-stream")
        && sse_frames(text).any(|frame| {
            serde_json::from_str::<Value>(frame).is_ok_and(|frame| is_tools_list_changed(&frame))
        })
}

/// What an event-stream `GET` answered: a stream, "no stream here", or a failure worth retrying.
fn classify_stream_response(
    provider: &GenericMcpProvider,
    server: &MCPServerConfig,
    session: Option<&str>,
    resp: reqwest::Response,
) -> Result<ListenOpen> {
    let status = resp.status();
    if status.is_success() {
        let is_stream = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.contains("text/event-stream"));
        return Ok(if is_stream {
            ListenOpen::Stream(resp)
        } else {
            ListenOpen::Unsupported
        });
    }
    match status.as_u16() {
        // 404 on a request that carried a session is the session having ended, not a missing
        // stream: forget it so the next attempt negotiates a new one.
        404 if session.is_some() => {
            provider
                .sessions
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(&server.url);
            Err(McpError::Backend(format!(
                "backend '{}' ended its MCP session",
                server.name
            )))
        }
        404 | 405 | 501 => Ok(ListenOpen::Unsupported),
        code => Err(McpError::Backend(format!(
            "backend '{}' refused its event stream: HTTP {code}",
            server.name
        ))),
    }
}

/// Truncate on a char boundary for safe error messages.
fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SSE: &str = "text/event-stream";

    #[test]
    fn the_response_is_found_after_notifications_the_server_sends_first() {
        let body = "event: message\n\
            data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n\
            data: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{\"ok\":true}}\n\n";
        let parsed = parse_jsonrpc(SSE, body, "db").unwrap();
        assert_eq!(parsed["id"], 7);
        assert_eq!(parsed["result"]["ok"], true);
        assert!(announces_tools_changed(SSE, body));
    }

    #[test]
    fn a_plain_response_announces_nothing() {
        let body = "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
        assert!(!announces_tools_changed(SSE, body));
        assert!(!announces_tools_changed(
            "application/json",
            "{\"method\":\"notifications/tools/list_changed\"}"
        ));
        let other = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n\
            data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n\n";
        assert!(!announces_tools_changed(SSE, other));
    }

    #[test]
    fn an_event_stream_of_only_notifications_has_no_response() {
        let body =
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n\n";
        assert!(parse_jsonrpc(SSE, body, "db").is_err());
    }

    #[test]
    fn a_notice_is_taken_once_per_connector() {
        let provider = GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new());
        let (changed, other) = (Uuid::new_v4(), Uuid::new_v4());
        provider.tools_changed.lock().unwrap().insert(changed);
        assert!(!provider.take_tools_changed(other));
        assert!(provider.take_tools_changed(changed));
        assert!(!provider.take_tools_changed(changed), "acted on once");
    }
}
