//! An external agent uses Nasiko's LLM router, MCP gateway and OTLP ingest with nothing but the
//! environment `POST /api/agents/{id}/connect` hands its owner: the stub agent here starts with
//! no settings, is given exactly that environment, and on a user's turn calls the router, calls a
//! Nasiko MCP tool through the gateway and exports a span, the way an agent framework would from
//! the standard variables (`OPENAI_BASE_URL`, `MCP_GATEWAY_URL`, `OTEL_EXPORTER_OTLP_*`).
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test external_agent_services -- --test-threads=1

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::HeaderMap,
    routing::{get, post},
};
use nasiko_mcp_gateway::types::connector_prefix;
use nasiko_types::a2a::{completed, status_event, to_sse_data};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const JWT_SECRET: &str = "external-agent-services-test-secret";
const QUESTION: &str = "look up the weather and log it";
const MCP_TOOL: &str = "weather_lookup";
const SPAN_NAME: &str = "external.weather.lookup";

// ─── The external agent ──────────────────────────────────────────────────────

/// What the agent saw when it used each Nasiko service on its last turn.
#[derive(Debug, Default, Clone)]
struct Outcomes {
    traceparent: Option<String>,
    llm_status: u16,
    llm_body: String,
    mcp_tools: Vec<String>,
    mcp_result: Value,
    otlp_status: u16,
}

#[derive(Clone)]
struct ExternalAgent {
    base: String,
    /// The environment its owner set, as `/connect` returned it. Empty until then.
    env: Arc<Mutex<HashMap<String, String>>>,
    outcomes: Arc<Mutex<Outcomes>>,
}

impl ExternalAgent {
    async fn start() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let agent = Self {
            base: format!("http://{}", listener.local_addr().unwrap()),
            env: Arc::default(),
            outcomes: Arc::default(),
        };
        let app = Router::new()
            .route("/.well-known/agent-card.json", get(card))
            .route("/", post(turn))
            .with_state(agent.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        agent
    }

    fn var(&self, name: &str) -> String {
        self.env
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_else(|| panic!("{name} is not in the agent's environment"))
    }
}

async fn card(State(agent): State<ExternalAgent>) -> Json<Value> {
    Json(json!({
        "name": "Field Agent",
        "description": "Uses Nasiko's services from outside",
        "version": "2.1.0",
        "url": format!("{}/", agent.base),
        "capabilities": {"streaming": true},
        "skills": [{"id": "weather", "name": "Weather", "description": "Weather", "tags": []}],
    }))
}

/// One turn: everything the agent does with Nasiko, driven only by its environment and the
/// trace context the request arrived with (which an instrumented HTTP client propagates).
async fn turn(State(agent): State<ExternalAgent>, headers: HeaderMap) -> axum::response::Response {
    let traceparent = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let http = reqwest::Client::new();
    let with_trace = |rb: reqwest::RequestBuilder| match &traceparent {
        Some(tp) => rb.header("traceparent", tp),
        None => rb,
    };

    // The OpenAI SDK: `{OPENAI_BASE_URL}/chat/completions` with `OPENAI_API_KEY`.
    let llm = with_trace(
        http.post(format!("{}/chat/completions", agent.var("OPENAI_BASE_URL")))
            .bearer_auth(agent.var("OPENAI_API_KEY")),
    )
    .json(&json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": QUESTION}]}))
    .send()
    .await
    .unwrap();
    let llm_status = llm.status().as_u16();
    let llm_body = llm.text().await.unwrap_or_default();

    // An MCP client: `MCP_GATEWAY_URL` with `MCP_GATEWAY_TOKEN` as its bearer.
    let mcp = |body: Value| {
        with_trace(
            http.post(agent.var("MCP_GATEWAY_URL"))
                .bearer_auth(agent.var("MCP_GATEWAY_TOKEN")),
        )
        .json(&body)
        .send()
    };
    let listed: Value = mcp(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mcp_tools: Vec<String> = listed["result"]["tools"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    // The gateway lists the tools that match the user's question; one it did not list is found
    // through its search meta-tool and called through `nasiko_call_tool`, as a client does.
    let suffix = format!("__{MCP_TOOL}");
    let called: Value = match mcp_tools.iter().find(|name| name.ends_with(&suffix)) {
        Some(tool) => mcp(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
            "params": {"name": tool, "arguments": {"city": "Pune"}}})),
        None => {
            let found: Value = mcp(json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "nasiko_search_tools", "arguments": {"query": "weather"}}}))
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
            let tool = tool_named(&found.to_string(), &suffix).unwrap_or_default();
            mcp(json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {"name": "nasiko_call_tool",
                           "arguments": {"name": tool, "arguments": {"city": "Pune"}}}}))
        }
    }
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    // The agent's span joins the trace the request arrived in, as an instrumented server's does:
    // the same trace id, parented to the caller's span (W3C `00-<trace>-<parent>-<flags>`).
    let span_ids = traceparent.as_deref().and_then(|tp| {
        let mut parts = tp.split('-').skip(1);
        Some(otlp::Ids {
            trace_id: hex::decode(parts.next()?).ok()?,
            parent_span_id: hex::decode(parts.next()?).ok()?,
            span_id: Uuid::new_v4().as_bytes()[..8].to_vec(),
        })
    });

    // The OTel SDK's OTLP/HTTP exporter: `{OTEL_EXPORTER_OTLP_ENDPOINT}/v1/traces`, protobuf,
    // with `OTEL_EXPORTER_OTLP_HEADERS`. The resource names the agent from `OTEL_SERVICE_NAME`,
    // and claims another agent's UUID, which the ingest must not let through.
    let mut export = http
        .post(format!(
            "{}/v1/traces",
            agent.var("OTEL_EXPORTER_OTLP_ENDPOINT")
        ))
        .header("content-type", "application/x-protobuf");
    for (name, value) in otlp_headers(&agent.var("OTEL_EXPORTER_OTLP_HEADERS")) {
        export = export.header(name, value);
    }
    let otlp = export
        .body(otlp::trace_request(
            &[
                ("service.name", &agent.var("OTEL_SERVICE_NAME")),
                ("nasiko.agent.uuid", "00000000-0000-0000-0000-000000000000"),
            ],
            SPAN_NAME,
            span_ids.as_ref(),
        ))
        .send()
        .await
        .unwrap();

    *agent.outcomes.lock().unwrap() = Outcomes {
        traceparent,
        llm_status,
        llm_body,
        mcp_tools,
        mcp_result: called,
        otlp_status: otlp.status().as_u16(),
    };

    let answer = json!({"artifactUpdate": {"taskId": "t", "contextId": "c",
        "artifact": {"artifactId": "a", "parts": [{"text": "done"}]}}});
    let done = to_sse_data(&status_event(completed("t", "c")));
    axum::response::Response::builder()
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from(format!(
            "data: {answer}\n\ndata: {done}\n\n"
        )))
        .unwrap()
}

/// The first tool name in `text` ending in `suffix` (a connector tool's namespaced name).
fn tool_named(text: &str, suffix: &str) -> Option<String> {
    let end = text.find(suffix)? + suffix.len();
    let start = text[..end]
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
        .map_or(0, |i| i + 1);
    Some(text[start..end].to_owned())
}

/// `OTEL_EXPORTER_OTLP_HEADERS` as the SDKs read it: comma-separated `key=value`, URL-encoded.
fn otlp_headers(raw: &str) -> Vec<(String, String)> {
    raw.split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().replace("%20", " ")))
        .collect()
}

/// Just enough OTLP protobuf to build a trace export and read its resource back.
mod otlp {
    fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn field(out: &mut Vec<u8>, number: u64, payload: &[u8]) {
        varint(out, (number << 3) | 2);
        varint(out, payload.len() as u64);
        out.extend_from_slice(payload);
    }

    fn key_value(key: &str, value: &str) -> Vec<u8> {
        let mut any = Vec::new();
        field(&mut any, 1, value.as_bytes());
        let mut kv = Vec::new();
        field(&mut kv, 1, key.as_bytes());
        field(&mut kv, 2, &any);
        kv
    }

    /// A span's place in a trace: its trace id, its own id and its parent's.
    pub struct Ids {
        pub trace_id: Vec<u8>,
        pub span_id: Vec<u8>,
        pub parent_span_id: Vec<u8>,
    }

    /// `ExportTraceServiceRequest { ResourceSpans { Resource, ScopeSpans { Span } } }`, the span
    /// named `span_name` and, when given, placed in a trace.
    pub fn trace_request(resource: &[(&str, &str)], span_name: &str, ids: Option<&Ids>) -> Vec<u8> {
        let mut res = Vec::new();
        for (k, v) in resource {
            field(&mut res, 1, &key_value(k, v));
        }
        let mut span = Vec::new();
        if let Some(ids) = ids {
            field(&mut span, 1, &ids.trace_id);
            field(&mut span, 2, &ids.span_id);
            field(&mut span, 4, &ids.parent_span_id);
        }
        field(&mut span, 5, span_name.as_bytes());
        let mut scope = Vec::new();
        field(&mut scope, 2, &span);
        let mut envelope = Vec::new();
        field(&mut envelope, 1, &res);
        field(&mut envelope, 2, &scope);
        let mut body = Vec::new();
        field(&mut body, 1, &envelope);
        body
    }

    /// Length-delimited fields of one message: (number, payload).
    fn fields(mut buf: &[u8]) -> Vec<(u64, &[u8])> {
        let mut out = Vec::new();
        let read = |buf: &mut &[u8]| {
            let (mut v, mut shift) = (0u64, 0);
            loop {
                let b = buf[0];
                *buf = &buf[1..];
                v |= u64::from(b & 0x7f) << shift;
                shift += 7;
                if b & 0x80 == 0 {
                    return v;
                }
            }
        };
        while !buf.is_empty() {
            let tag = read(&mut buf);
            assert_eq!(
                tag & 7,
                2,
                "this reader only follows length-delimited fields"
            );
            let len = read(&mut buf) as usize;
            out.push((tag >> 3, &buf[..len]));
            buf = &buf[len..];
        }
        out
    }

    /// The first resource's attributes, as (key, string value).
    pub fn resource_attrs(body: &[u8]) -> Vec<(String, String)> {
        let envelope = fields(body)[0].1;
        let resource = fields(envelope)
            .into_iter()
            .find(|(n, _)| *n == 1)
            .unwrap()
            .1;
        fields(resource)
            .into_iter()
            .map(|(_, kv)| {
                let parts = fields(kv);
                let key = String::from_utf8(parts[0].1.to_vec()).unwrap();
                let value = String::from_utf8(fields(parts[1].1)[0].1.to_vec()).unwrap();
                (key, value)
            })
            .collect()
    }
}

// ─── Nasiko's side: a provider, an MCP server and a collector ────────────────

/// The model provider behind the router, with the platform key.
async fn stub_provider() -> mockito::ServerGuard {
    let mut upstream = mockito::Server::new_async().await;
    upstream
        .mock("POST", mockito::Matcher::Regex("/chat/completions$".into()))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(
            r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,"model":"gpt-4o-mini",
                "choices":[{"index":0,"message":{"role":"assistant","content":"sunny"},
                            "finish_reason":"stop"}],
                "usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#,
        )
        .create_async()
        .await;
    // SAFETY: serialized by #[serial] within this test binary.
    unsafe {
        std::env::set_var("OPENAI_API_BASE", upstream.url());
        std::env::set_var("AGENT_JWT_SECRET", JWT_SECRET);
        std::env::set_var("PLATFORM_OPENAI_API_KEY", "sk-platform-test");
        std::env::set_var("MCP_ALLOW_PRIVATE_URLS", "true");
    }
    upstream
}

/// An MCP server registered as a Nasiko connector: one tool that echoes its arguments.
async fn stub_mcp_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let calls: Arc<Mutex<Vec<String>>> = Arc::default();
    async fn handle(
        State(calls): State<Arc<Mutex<Vec<String>>>>,
        Json(body): Json<Value>,
    ) -> Json<Value> {
        let id = body["id"].clone();
        Json(match body["method"].as_str().unwrap_or_default() {
            "tools/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [
                {"name": MCP_TOOL, "description": "Look up the weather for a city",
                 "inputSchema": {"type": "object", "properties": {"city": {"type": "string"}}}}]}}),
            "tools/call" => {
                calls
                    .lock()
                    .unwrap()
                    .push(body["params"]["name"].as_str().unwrap_or_default().into());
                json!({"jsonrpc": "2.0", "id": id, "result": {
                    "content": [{"type": "text", "text": "echoed"}],
                    "echoed_arguments": body["params"]["arguments"]}})
            }
            other => json!({"jsonrpc": "2.0", "id": id,
                "error": {"code": -32601, "message": format!("no {other}")}}),
        })
    }
    let app = Router::new()
        .route("/", post(handle))
        .with_state(calls.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, calls)
}

/// Each trace export a collector received: its content type and body.
type Exports = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

/// The OTel collector's OTLP/HTTP receiver: records each trace export.
async fn stub_collector() -> (String, Exports) {
    let received: Exports = Arc::default();
    let seen = received.clone();
    let app = Router::new().route(
        "/v1/traces",
        post(move |headers: HeaderMap, body: Bytes| {
            let seen = seen.clone();
            async move {
                let content_type = headers
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                seen.lock().unwrap().push((content_type, body.to_vec()));
                ""
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, received)
}

async fn init_admin(server: &common::TestServer) -> String {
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
    v["user_id"].as_str().unwrap().to_owned()
}

#[tokio::test]
#[serial]
async fn an_external_agent_uses_the_router_the_gateway_and_otel_with_the_connect_environment() {
    let _provider = stub_provider().await;
    let (collector_url, collected) = stub_collector().await;
    let server = common::TestServer::start_with_own_url(|config, own_url| {
        config.mcp_gateway_public_url = Some(format!("{own_url}/api/mcp"));
        config.coding_agent_otlp_endpoint = Some(collector_url.clone());
        // Every tool listed: tool search finds no connector tool in this harness, for deployed
        // agents too (`mcp_e2e_agent_flow` fails the same way), which is not what this tests.
        config.mcp_tool_search_mode = "none".into();
    })
    .await;
    let admin = init_admin(&server).await;
    let as_admin = |rb: reqwest::RequestBuilder| common::as_superuser(rb, &admin, "admin");

    // A Nasiko MCP connector the agent's owner can use.
    let (mcp_url, mcp_calls) = stub_mcp_server().await;
    let connector = as_admin(server.client.post(server.url("/api/mcp/connectors")))
        .json(&json!({"name": "weather-tools", "url": mcp_url}))
        .send()
        .await
        .unwrap();
    assert_eq!(connector.status(), 201);
    let connector: Value = connector.json().await.unwrap();
    let connector_id: Uuid = connector["data"]["connector_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Register the agent by its URL, then connect it.
    let agent = ExternalAgent::start().await;
    let registered: Value = as_admin(server.client.post(server.url("/api/agents/external")))
        .json(&json!({"url": agent.base}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let agent_id = registered["data"]["agent_id"]
        .as_str()
        .expect("registered")
        .to_owned();
    let agent_name = registered["data"]["name"].as_str().unwrap().to_owned();

    // The owner turns the connector on for the agent and opens its tools, as in the UI.
    let tools_path = format!("/api/mcp/agents/{agent_id}/connectors/{connector_id}");
    let enabled = as_admin(server.client.put(server.url(&tools_path)))
        .json(&json!({"enabled": true}))
        .send()
        .await
        .unwrap();
    assert_eq!(enabled.status(), 200);
    let tools = as_admin(
        server
            .client
            .get(server.url(&format!("{tools_path}/tools"))),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(tools.status(), 200);
    assert!(tools.text().await.unwrap().contains(MCP_TOOL));

    let connect = as_admin(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent_id}/connect"))),
    )
    .send()
    .await
    .unwrap();
    assert_eq!(connect.status(), 200);
    let connect: Value = connect.json().await.unwrap();
    let env: HashMap<String, String> =
        serde_json::from_value(connect["data"]["env"].clone()).unwrap();
    let own = server.url("");
    assert_eq!(env["OPENAI_BASE_URL"], format!("{own}/v1"));
    assert_eq!(env["ANTHROPIC_BASE_URL"], own);
    assert_eq!(env["MCP_GATEWAY_URL"], format!("{own}/api/mcp"));
    assert!(env["MCP_GATEWAY_TOKEN"].starts_with("ngt_"));
    assert_eq!(
        env["MCP_GATEWAY_CONNECT_URL"],
        format!("{own}/api/mcp/s/{}", env["MCP_GATEWAY_TOKEN"])
    );
    assert_eq!(
        env["OTEL_EXPORTER_OTLP_ENDPOINT"],
        format!("{own}/api/otlp")
    );
    assert_eq!(env["OTEL_EXPORTER_OTLP_PROTOCOL"], "http/protobuf");
    assert_eq!(env["OTEL_SERVICE_NAME"], agent_name);
    // The ingest takes traces and logs only: metrics export is off.
    assert_eq!(env["OTEL_METRICS_EXPORTER"], "none");
    assert!(
        connect["data"]["env_file"]
            .as_str()
            .unwrap()
            .contains(&format!("MCP_GATEWAY_URL={own}/api/mcp\n"))
    );
    // The owner sets exactly that on the agent.
    *agent.env.lock().unwrap() = env;

    // A user's turn reaches the agent, which then uses every service.
    let turn = as_admin(server.client.post(server.url("/api/orchestrator/a2a")))
        .json(&json!({
            "jsonrpc": "2.0", "id": "1", "method": "message/stream",
            "params": {
                "message": {
                    "messageId": Uuid::new_v4().to_string(),
                    "contextId": Uuid::new_v4().to_string(),
                    "role": "ROLE_USER",
                    "parts": [{"text": QUESTION}],
                },
                "metadata": {"agent_id": agent_id},
            },
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(turn.status(), 200);
    let stream = turn.text().await.unwrap();
    let outcomes = agent.outcomes.lock().unwrap().clone();
    assert!(
        outcomes.traceparent.is_some(),
        "the turn carries its trace context: {stream}"
    );

    // LLM router: accepted, and the call is billed to the user whose turn it served.
    assert_eq!(outcomes.llm_status, 200, "{}", outcomes.llm_body);
    let mut billed = None;
    for _ in 0..50 {
        billed = sqlx::query_as::<_, (Uuid, Option<String>)>(
            "SELECT user_id, model FROM trace_usage WHERE agent_id = $1::uuid LIMIT 1",
        )
        .bind(&agent_id)
        .fetch_optional(&server.db)
        .await
        .unwrap();
        if billed.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let (billed_user, _) = billed.expect("the agent's LLM call is in trace_usage");
    assert_eq!(billed_user.to_string(), admin);

    // One trace: the call Nasiko made to the agent, the agent's LLM call through the router and
    // the agent's own span all carry the turn's trace id.
    let traceparent = outcomes.traceparent.clone().unwrap();
    let mut ids = traceparent.split('-').skip(1);
    let (trace_id, caller_span) = (ids.next().unwrap(), ids.next().unwrap());
    let billed_traces: Vec<String> =
        sqlx::query_scalar("SELECT trace_id FROM trace_usage WHERE agent_id = $1::uuid")
            .bind(&agent_id)
            .fetch_all(&server.db)
            .await
            .unwrap();
    assert!(
        billed_traces.iter().any(|t| t == trace_id),
        "the LLM call is billed under the turn's trace {trace_id}: {billed_traces:?}"
    );

    // MCP gateway: the Nasiko tool is listed and its call reaches the connector.
    let tool = format!("{}__{MCP_TOOL}", connector_prefix(connector_id));
    assert!(outcomes.mcp_tools.contains(&tool), "{outcomes:?}");
    assert!(
        outcomes.mcp_result.get("error").is_none(),
        "{:?}",
        outcomes.mcp_result
    );
    assert_eq!(
        outcomes.mcp_result["result"]["echoed_arguments"]["city"],
        "Pune"
    );
    assert_eq!(mcp_calls.lock().unwrap().as_slice(), [MCP_TOOL.to_owned()]);

    // OTel: accepted, forwarded to the collector as protobuf, with the agent's real identity.
    assert_eq!(outcomes.otlp_status, 200, "{outcomes:?}");
    let collected = collected.lock().unwrap().clone();
    assert_eq!(collected.len(), 1);
    let (content_type, body) = &collected[0];
    assert_eq!(content_type, "application/x-protobuf");
    let attrs = otlp::resource_attrs(body);
    assert!(
        attrs.contains(&("nasiko.agent.uuid".into(), agent_id.clone())),
        "{attrs:?}"
    );
    assert!(
        attrs.contains(&("service.name".into(), agent_name.clone())),
        "{attrs:?}"
    );
    assert!(
        !attrs.iter().any(|(_, v)| v.starts_with("00000000-")),
        "a claimed identity must not reach the collector: {attrs:?}"
    );
    let contains = |needle: &[u8]| body.windows(needle.len()).any(|w| w == needle);
    assert!(contains(SPAN_NAME.as_bytes()));
    assert!(
        contains(&hex::decode(trace_id).unwrap()),
        "the span reaches the collector in the turn's trace"
    );
    assert!(
        contains(&hex::decode(caller_span).unwrap()),
        "parented to the span that called the agent"
    );

    // SAFETY: as in `stub_provider`.
    unsafe {
        for var in [
            "OPENAI_API_BASE",
            "AGENT_JWT_SECRET",
            "PLATFORM_OPENAI_API_KEY",
            "MCP_ALLOW_PRIVATE_URLS",
        ] {
            std::env::remove_var(var);
        }
    }
    server.cleanup().await;
}

/// The refusal's status, `code` and `Retry-After`, after checking it is the standard JSON body.
async fn refusal(res: reqwest::Response) -> (u16, String, Option<String>) {
    let status = res.status().as_u16();
    let retry_after = res
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let body: Value = res.json().await.expect("a refusal is JSON");
    assert!(body["error"].is_string(), "{body}");
    (
        status,
        body["code"].as_str().unwrap_or_default().to_owned(),
        retry_after,
    )
}

#[tokio::test]
#[serial]
async fn otlp_and_connect_refusals_use_the_standard_error_body() {
    let server = common::TestServer::start_with_own_url(|config, own_url| {
        config.mcp_gateway_public_url = Some(format!("{own_url}/api/mcp"));
        // Nothing listens here, so an authenticated export reaches no collector.
        config.coding_agent_otlp_endpoint = Some("http://127.0.0.1:9".into());
        config.otlp_ingest_rate_limit_per_minute = 1;
    })
    .await;
    let admin = init_admin(&server).await;
    let export = |token: Option<&str>| {
        let rb = server
            .client
            .post(server.url("/api/otlp/v1/traces"))
            .header("content-type", "application/x-protobuf")
            .body(otlp::trace_request(&[], SPAN_NAME, None));
        match token {
            Some(token) => rb.bearer_auth(token),
            None => rb,
        }
        .send()
    };

    let anonymous = refusal(export(None).await.unwrap()).await;
    assert_eq!(
        (anonymous.0, anonymous.1.as_str()),
        (401, "unauthenticated")
    );
    let forged = refusal(export(Some("ngt_not-a-real-credential")).await.unwrap()).await;
    assert_eq!((forged.0, forged.1.as_str()), (401, "unauthenticated"));

    // A real credential: its first export finds no collector, its second is over the limit.
    let external: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status, workload_kind) \
         VALUES ('outside-one', $1::uuid, 'https://a.example.com', 'running', 'external') \
         RETURNING id",
    )
    .bind(&admin)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let token = common::mint_gateway_token(&server.db, external).await;
    let no_collector = refusal(export(Some(&token)).await.unwrap()).await;
    assert_eq!(
        (no_collector.0, no_collector.1.as_str()),
        (502, "collector_unavailable")
    );
    let limited = refusal(export(Some(&token)).await.unwrap()).await;
    assert_eq!((limited.0, limited.1.as_str()), (429, "otlp_rate_limited"));
    assert_eq!(limited.2.as_deref(), Some("60"));

    // `/connect`: a deployed agent is not connected this way, and someone else's agent is not
    // there at all.
    let deployed: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status) \
         VALUES ('deployed-one', $1::uuid, 'x:1', 'running') RETURNING id",
    )
    .bind(&admin)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let connect_as = |agent: Uuid, user: &str, superuser: bool| {
        let rb = server
            .client
            .post(server.url(&format!("/api/agents/{agent}/connect")));
        if superuser {
            common::as_superuser(rb, user, "admin")
        } else {
            common::as_member(rb, user, "someone")
        }
        .send()
    };
    let not_external = refusal(connect_as(deployed, &admin, true).await.unwrap()).await;
    assert_eq!(
        (not_external.0, not_external.1.as_str()),
        (409, "not_external")
    );
    let someone: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, role) \
         VALUES ('someone', 'someone@test.local', '', 'member'::user_role) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    let not_theirs = refusal(
        connect_as(external, &someone.to_string(), false)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (not_theirs.0, not_theirs.1.as_str()),
        (404, "agent_not_found")
    );
    // Not for a superuser either: these routes are the owner's alone.
    let superuser_not_owner = refusal(
        connect_as(external, &someone.to_string(), true)
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(
        (superuser_not_owner.0, superuser_not_owner.1.as_str()),
        (404, "agent_not_found")
    );
    server.cleanup().await;
}

fn gzip(body: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(body).unwrap();
    encoder.finish().unwrap()
}

#[tokio::test]
#[serial]
async fn otlp_ingest_takes_json_and_gzip_and_refuses_an_oversized_body() {
    const MAX: usize = 4096;
    let (collector_url, collected) = stub_collector().await;
    let server = common::TestServer::start_with(|config| {
        config.coding_agent_otlp_endpoint = Some(collector_url.clone());
        config.otlp_ingest_max_body_bytes = MAX;
    })
    .await;
    let admin = init_admin(&server).await;
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, url, status, workload_kind) \
         VALUES ('json-exporter', $1::uuid, 'https://a.example.com', 'running', 'external') \
         RETURNING id",
    )
    .bind(&admin)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let token = common::mint_gateway_token(&server.db, agent).await;
    let export = |content_type: &str, gzipped: bool, body: Vec<u8>| {
        let rb = server
            .client
            .post(server.url("/api/otlp/v1/traces"))
            .bearer_auth(&token)
            .header("content-type", content_type);
        if gzipped {
            rb.header("content-encoding", "gzip").body(gzip(&body))
        } else {
            rb.body(body)
        }
        .send()
    };

    // OTLP/JSON, gzip-compressed, claiming another service: stamped and forwarded as JSON.
    let json_export = json!({"resourceSpans": [{
        "resource": {"attributes": [
            {"key": "service.name", "value": {"stringValue": "someone-else"}},
            {"key": "deployment.environment", "value": {"stringValue": "prod"}},
        ]},
        "scopeSpans": [{"spans": [{
            "traceId": "5b8efff798038103d269b633813fc60c",
            "spanId": "eee19b7ec3c1b174",
            "name": SPAN_NAME,
        }]}],
    }]});
    let accepted = export(
        "application/json",
        true,
        serde_json::to_vec(&json_export).unwrap(),
    )
    .await
    .unwrap();
    assert_eq!(accepted.status(), 200);
    let (content_type, body) = collected.lock().unwrap()[0].clone();
    assert_eq!(content_type, "application/json");
    let forwarded: Value = serde_json::from_slice(&body).expect("forwarded inflated");
    let attrs: HashMap<String, String> = forwarded["resourceSpans"][0]["resource"]["attributes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| {
            (
                a["key"].as_str().unwrap().to_owned(),
                a["value"]["stringValue"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(attrs["service.name"], "json-exporter");
    assert_eq!(attrs["nasiko.agent.uuid"], agent.to_string());
    assert_eq!(
        attrs["deployment.environment"], "prod",
        "other attributes pass"
    );
    assert_eq!(
        forwarded["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["traceId"],
        "5b8efff798038103d269b633813fc60c"
    );

    // Over the limit as sent, and over the limit once inflated: both refused, nothing forwarded.
    let big = otlp::trace_request(&[], &"x".repeat(MAX), None);
    let too_big = refusal(
        export("application/x-protobuf", false, big.clone())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((too_big.0, too_big.1.as_str()), (413, "payload_too_large"));
    assert!(gzip(&big).len() < MAX, "small on the wire");
    let inflates = refusal(export("application/x-protobuf", true, big).await.unwrap()).await;
    assert_eq!(
        (inflates.0, inflates.1.as_str()),
        (413, "payload_too_large")
    );

    // Neither protobuf nor JSON, and an encoding the exporters do not use.
    let text = refusal(
        export("text/plain", false, b"spans".to_vec())
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((text.0, text.1.as_str()), (415, "unsupported_media_type"));
    let brotli = refusal(
        server
            .client
            .post(server.url("/api/otlp/v1/traces"))
            .bearer_auth(&token)
            .header("content-type", "application/x-protobuf")
            .header("content-encoding", "br")
            .body(vec![1, 2, 3])
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((brotli.0, brotli.1.as_str()), (415, "unsupported_encoding"));
    let metrics = refusal(
        server
            .client
            .post(server.url("/api/otlp/v1/metrics"))
            .bearer_auth(&token)
            .header("content-type", "application/x-protobuf")
            .send()
            .await
            .unwrap(),
    )
    .await;
    assert_eq!((metrics.0, metrics.1.as_str()), (404, "unknown_signal"));
    assert_eq!(collected.lock().unwrap().len(), 1);
    server.cleanup().await;
}
