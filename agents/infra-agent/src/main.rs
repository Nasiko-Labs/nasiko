use std::sync::Arc;

use a2a::*;
use a2a_server::*;
use futures::StreamExt;
use futures::stream::BoxStream;
mod mcp;
mod telemetry;
mod tools;

/// What a caller sees when this agent has no model key at all. At deploy the platform's LLM
/// router puts the agent's gateway token in `OPENAI_API_KEY`, so an empty value means neither
/// the router nor the agent's secrets supplied a key.
const MISSING_KEY_MESSAGE: &str = "OPENAI_API_KEY is not set for this agent. Add it in the agent's secrets, or configure a platform key.";

/// The error a failed model call reports. A rejected key (401/403) is named as one, without
/// the provider's body, which goes to the log instead.
fn llm_error_message(status: reqwest::StatusCode, body: &str) -> String {
    if status == reqwest::StatusCode::UNAUTHORIZED || status == reqwest::StatusCode::FORBIDDEN {
        tracing::warn!(%status, body, "model provider rejected the API key");
        return format!(
            "The model provider rejected this agent's API key (HTTP {}).",
            status.as_u16()
        );
    }
    // The provider's (or the LLM router's) own `error.message` when the body carries one, so the
    // user reads a sentence rather than a JSON dump; the raw body stays in the log.
    let message = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_owned));
    match message {
        Some(message) => {
            tracing::warn!(%status, body, "model call failed");
            format!("LLM API {status}: {message}")
        }
        None => format!("LLM API {status}: {body}"),
    }
}

struct InfraAgent {
    model: String,
    api_key: String,
    base_url: String,
    http: reqwest::Client,
    /// MCP gateway client -- `None` when the platform didn't inject
    /// `MCP_GATEWAY_URL`/`MCP_GATEWAY_TOKEN`. Configured ONCE at startup;
    /// the per-user binding rides the forwarded traceparent (see mcp.rs).
    mcp: Option<Arc<mcp::McpClient>>,
}

/// A tool call as it's incrementally assembled from streamed deltas — the API
/// sends `name` in the first delta for a given `index` and `arguments` in
/// fragments across subsequent deltas, so callers must accumulate by index.
#[derive(Default, Clone)]
struct ToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

/// One event out of a streamed chat completion: incremental text as it's
/// generated, or the terminal state once the stream ends.
enum ChatEvent {
    Content(String),
    Done { tool_calls: Vec<ToolCallBuilder> },
    Error(String),
}

impl InfraAgent {
    fn new(mcp: Option<Arc<mcp::McpClient>>) -> Self {
        Self {
            base_url: std::env::var("OPENAI_BASE_URL")
                .unwrap_or_else(|_| "https://api.openai.com/v1".into()),
            api_key: std::env::var("OPENAI_API_KEY").unwrap_or_default(),
            model: std::env::var("OPENAI_MODEL").unwrap_or_else(|_| "gpt-4o-mini".into()),
            http: reqwest::Client::new(),
            mcp,
        }
    }

    /// Stream a chat completion, yielding text as the model generates it
    /// instead of buffering the whole response — `nasiko chat` renders each
    /// `ChatEvent::Content` chunk as it arrives rather than dumping the full
    /// answer at once at the end.
    ///
    /// Not `#[tracing::instrument]`'d: that macro spans only the synchronous
    /// call that builds this generator, not its later polling, so it would
    /// close before any HTTP work happens. Instead the generator creates a
    /// `ChatCompletion` span on first poll (inheriting the a2a.execute trace
    /// context) and records `gen_ai.usage.*` on it when the API reports usage —
    /// FinOps/token dashboards aggregate from span attributes, not log events.
    fn chat_stream(
        &self,
        messages: Vec<serde_json::Value>,
        tools: Vec<serde_json::Value>,
        parent_cx: Option<opentelemetry::Context>,
    ) -> impl futures::Stream<Item = ChatEvent> {
        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let base_url = self.base_url.clone();
        let http = self.http.clone();

        async_stream::stream! {
            // Closes when the generator finishes → duration covers the full
            // stream. The remote parent must be set on THIS span explicitly:
            // relying on contextual inheritance from a2a.execute doesn't work —
            // tracing-opentelemetry children inherit the parent's originally
            // sampled (local) trace id, not the one `set_parent` re-homed it to,
            // which strands ChatCompletion spans in an orphan trace.
            let chat_span = tracing::info_span!(
                "ChatCompletion",
                gen_ai.operation.name = "chat",
                gen_ai.provider.name = "openai",
                gen_ai.request.model = %model,
                gen_ai.usage.input_tokens = tracing::field::Empty,
                gen_ai.usage.output_tokens = tracing::field::Empty,
                gen_ai.input.messages = tracing::field::Empty,
                gen_ai.output.messages = tracing::field::Empty,
            );
            // Capture the W3C traceparent before parent_cx is moved into
            // set_parent below; the outbound LLM call needs it so the gateway
            // can attribute tokens to the originating user flow.
            // Propagate chat_span itself (after re-homing it) so the router's `gen_ai.chat`
            // nests under ChatCompletion and the trace view shows the model that ran.
            let traceparent: Option<String> = match parent_cx {
                Some(cx) => {
                    use tracing_opentelemetry::OpenTelemetrySpanExt as _;
                    let fallback = cx.clone();
                    let _ = chat_span.set_parent(cx);
                    telemetry::traceparent_for_context(&chat_span.context())
                        .or_else(|| telemetry::traceparent_for_context(&fallback))
                }
                None => None,
            };
            let capture = telemetry::capture_content();
            if capture {
                chat_span.record(
                    "gen_ai.input.messages",
                    telemetry::genai_input_messages(&messages).to_string().as_str(),
                );
            }

            if api_key.is_empty() {
                yield ChatEvent::Error(MISSING_KEY_MESSAGE.to_owned());
                return;
            }

            let body = serde_json::json!({
                "model": model,
                "messages": messages,
                "tools": tools,
                "temperature": 0.2,
                "stream": true,
                "stream_options": {"include_usage": true},
            });

            let mut req = http
                .post(format!("{base_url}/chat/completions"))
                .bearer_auth(&api_key);
            if let Some(tp) = traceparent {
                req = req.header("traceparent", tp);
            }
            let resp = match req
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) => {
                    yield ChatEvent::Error(format!("HTTP error: {e}"));
                    return;
                }
            };

            if !resp.status().is_success() {
                let status = resp.status();
                let text = resp.text().await.unwrap_or_default();
                yield ChatEvent::Error(llm_error_message(status, &text));
                return;
            }

            let mut byte_stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut tool_calls: Vec<ToolCallBuilder> = Vec::new();
            let mut full_content = String::new();

            while let Some(chunk) = byte_stream.next().await {
                let chunk = match chunk {
                    Ok(c) => c,
                    Err(e) => {
                        yield ChatEvent::Error(format!("stream error: {e}"));
                        return;
                    }
                };
                buf.push_str(&String::from_utf8_lossy(&chunk));

                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_string();
                    buf.drain(..=pos);

                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let data = data.trim();
                    if data.is_empty() || data == "[DONE]" {
                        continue;
                    }

                    let event: serde_json::Value = match serde_json::from_str(data) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    // The final chunk (when `stream_options.include_usage` is set) carries
                    // top-level `usage` and typically an empty `choices` array — check it
                    // independently rather than after the `choices`-dependent early return.
                    if let Some(usage) = event.get("usage").filter(|u| !u.is_null()) {
                        let input = usage.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        let output = usage.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                        chat_span.record("gen_ai.usage.input_tokens", input);
                        chat_span.record("gen_ai.usage.output_tokens", output);
                        tracing::info!(
                            gen_ai.operation.name = "chat",
                            gen_ai.request.model = %model,
                            gen_ai.usage.input_tokens = input,
                            gen_ai.usage.output_tokens = output,
                            "chat completion usage",
                        );
                    }

                    let Some(choice) = event["choices"].get(0) else { continue };
                    let delta = &choice["delta"];

                    if let Some(content) = delta["content"].as_str()
                        && !content.is_empty()
                    {
                        full_content.push_str(content);
                        yield ChatEvent::Content(content.to_string());
                    }

                    if let Some(calls) = delta["tool_calls"].as_array() {
                        for call in calls {
                            let idx = call["index"].as_u64().unwrap_or(0) as usize;
                            if tool_calls.len() <= idx {
                                tool_calls.resize(idx + 1, ToolCallBuilder::default());
                            }
                            if let Some(id) = call["id"].as_str() {
                                tool_calls[idx].id = id.to_string();
                            }
                            if let Some(name) = call["function"]["name"].as_str() {
                                tool_calls[idx].name.push_str(name);
                            }
                            if let Some(args) = call["function"]["arguments"].as_str() {
                                tool_calls[idx].arguments.push_str(args);
                            }
                        }
                    }
                }
            }

            if capture {
                let calls_json: Vec<serde_json::Value> = tool_calls
                    .iter()
                    .filter(|tc| !tc.name.is_empty())
                    .map(|tc| serde_json::json!({
                        "id": tc.id,
                        "function": {"name": tc.name, "arguments": tc.arguments},
                    }))
                    .collect();
                let finish_reason = if calls_json.is_empty() { "stop" } else { "tool_call" };
                chat_span.record(
                    "gen_ai.output.messages",
                    telemetry::genai_output_message(&full_content, &calls_json, finish_reason)
                        .to_string()
                        .as_str(),
                );
            }

            yield ChatEvent::Done { tool_calls };
        }
    }
}

impl AgentExecutor for InfraAgent {
    fn execute(
        &self,
        ctx: ExecutorContext,
    ) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        // Join the caller's W3C trace (the platform forwards `traceparent`
        // through the agent proxy/orchestrator). Without adopting it, the OTel
        // SDK mints a fresh root trace id per request and the control plane's
        // session-trace view can never find this agent's spans.
        let remote_cx = ctx
            .service_params
            .get("traceparent")
            .and_then(|v| v.first())
            .and_then(|tp| telemetry::remote_context_from_traceparent(tp));

        // The same header, kept verbatim: gateway tool calls forward it so the
        // platform can resolve the user and authorize this agent as a recorded
        // participant of that flow (docs/MCP_GATEWAY_AGENT_AUTH.md).
        let traceparent = ctx
            .service_params
            .get("traceparent")
            .and_then(|v| v.first())
            .cloned()
            .unwrap_or_default();

        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();

        let user_text = ctx
            .message
            .as_ref()
            .map(|m| {
                m.parts
                    .iter()
                    .filter_map(|p| match &p.content {
                        PartContent::Text(t) => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        // GenAI agent-span semconv: the A2A request/response is the agent
        // invocation, so record it as invoke_agent with the exchanged messages
        // (content gated by the platform capture flag). `session.id` lets the
        // control plane find this trace by A2A contextId directly in Tempo.
        let agent_name =
            std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| env!("CARGO_PKG_NAME").into());
        let span = tracing::info_span!(
            "a2a.execute",
            otel.kind = "server",
            gen_ai.operation.name = "invoke_agent",
            gen_ai.agent.name = %agent_name,
            session.id = %context_id,
            gen_ai.input.messages = tracing::field::Empty,
            gen_ai.output.messages = tracing::field::Empty,
        );
        if let Some(ref cx) = remote_cx {
            use tracing_opentelemetry::OpenTelemetrySpanExt as _;
            let _ = span.set_parent(cx.clone());
        }
        let capture = telemetry::capture_content();
        if capture && !user_text.is_empty() {
            span.record(
                "gen_ai.input.messages",
                telemetry::genai_text_message("user", &user_text)
                    .to_string()
                    .as_str(),
            );
        }

        let model = self.model.clone();
        let api_key = self.api_key.clone();
        let base_url = self.base_url.clone();
        let http = self.http.clone();
        let mcp = self.mcp.clone();
        let record_span = span.clone();

        let stream = async_stream::stream! {
            yield Ok(status_working(&task_id, &context_id, None));

            let agent = InfraAgent { model, api_key, base_url, http, mcp: mcp.clone() };


            let system = "\
        You are an Infrastructure Engineer assistant. You MUST use your tools for every answer — never \
        respond from memory alone. Every claim must be backed by tool output.\n\n\
        Tools:\n\
        - terraform_modules — search Terraform Registry for IaC modules\n\
        - terraform_provider — provider details (version, downloads, tier, source repo)\n\
        - dns_lookup — resolve DNS records (A, AAAA, CNAME, MX, TXT, etc.)\n\
        - ssl_check — verify TLS certificates and expiry dates\n\
        - ip_info — IP geolocation and network information\n\n\
        Rules:\n\
        - ALWAYS call at least one tool before answering\n\
        - For 'find a Terraform module for X': use terraform_modules\n\
        - For domain diagnostics: dns_lookup first, then ssl_check\n\
        - Always include specific versions and pin recommendations\n\
        - All data must come from tool output, never from memory";

            // One session per request: `tools/list` is query-aware, so the set
            // depends on this request's traceparent and grows when the model
            // searches (see mcp.rs).
            let mut mcp_session = match &mcp {
                Some(client) => {
                    Some(mcp::McpSession::open(client.clone(), &traceparent).await)
                }
                None => None,
            };

            // The prompt above lists only the built-ins, so without this the model
            // keeps answering account questions with web_search (see mcp.rs).
            let system = match &mcp_session {
                Some(session) => format!("{system}{}", session.system_prompt_hint()),
                None => system.to_string(),
            };

            let mut messages = vec![
                serde_json::json!({"role": "system", "content": system}),
                serde_json::json!({"role": "user", "content": user_text}),
            ];

            let artifact_id = new_artifact_id();
            let mut streamed_any = false;
            // Accumulated across every round (not just the final one) so it
            // matches exactly what was streamed to the caller as artifact
            // text. Recorded on `record_span` *before* the terminal
            // status_completed event below, not after: once that event is
            // yielded, the A2A proxy forwards it and stops polling this
            // generator, so anything after the yield never runs.
            let mut full_text = String::new();

            'rounds: for _ in 0..6 {
                // Rebuilt every round: a `nasiko_search_tools` call adds the
                // tools it found, and the model can only call what it is shown.
                let mut tool_defs = tools::definitions();
                if let Some(session) = &mcp_session {
                    tool_defs.extend(session.tool_defs().iter().cloned());
                }
                let mut round_content = String::new();
                let mut round_tool_calls: Vec<ToolCallBuilder> = Vec::new();
                let mut round_stream = std::pin::pin!(agent.chat_stream(messages.clone(), tool_defs.clone(), remote_cx.clone()));

                while let Some(event) = round_stream.next().await {
                    match event {
                        ChatEvent::Content(delta) => {
                            round_content.push_str(&delta);
                            full_text.push_str(&delta);
                            yield Ok(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                                task_id: task_id.clone(),
                                context_id: context_id.clone(),
                                artifact: Artifact {
                                    artifact_id: artifact_id.clone(),
                                    name: None,
                                    description: None,
                                    parts: vec![Part::text(&delta)],
                                    metadata: None,
                                    extensions: None,
                                },
                                append: Some(streamed_any),
                                last_chunk: Some(false),
                                metadata: None,
                            }));
                            streamed_any = true;
                        }
                        ChatEvent::Done { tool_calls } => {
                            round_tool_calls = tool_calls;
                        }
                        ChatEvent::Error(e) => {
                            yield Ok(status_failed(&task_id, &context_id, &e));
                            return;
                        }
                    }
                }

                let real_calls: Vec<&ToolCallBuilder> =
                    round_tool_calls.iter().filter(|tc| !tc.name.is_empty()).collect();

                if real_calls.is_empty() {
                    // Final round: plain content, already streamed above.
                    break 'rounds;
                }

                let tool_calls_json: Vec<serde_json::Value> = real_calls
                    .iter()
                    .enumerate()
                    .map(|(i, tc)| serde_json::json!({
                        "id": if tc.id.is_empty() { format!("call_{i}") } else { tc.id.clone() },
                        "type": "function",
                        "function": {"name": tc.name, "arguments": tc.arguments},
                    }))
                    .collect();

                messages.push(serde_json::json!({
                    "role": "assistant",
                    "content": if round_content.is_empty() { serde_json::Value::Null } else { round_content.clone().into() },
                    "tool_calls": tool_calls_json,
                }));

                for (tc, tc_json) in real_calls.iter().zip(tool_calls_json.iter()) {
                    let preview = extract_preview(&tc.arguments);
                    yield Ok(status_working(
                        &task_id, &context_id,
                        Some(&format!("{}: {preview}", tc.name)),
                    ));

                    let result = match &mut mcp_session {
                        Some(session) if session.handles(&tc.name) => {
                            session.call_tool(&tc.name, &tc.arguments).await
                        }
                        _ => tools::execute(&tc.name, &tc.arguments).await,
                    };

                    messages.push(serde_json::json!({
                        "role": "tool",
                        "tool_call_id": tc_json["id"].clone(),
                        "content": result,
                    }));
                }
            }

            if streamed_any {
                yield Ok(StreamResponse::ArtifactUpdate(TaskArtifactUpdateEvent {
                    task_id: task_id.clone(),
                    context_id: context_id.clone(),
                    artifact: Artifact {
                        artifact_id: artifact_id.clone(),
                        name: None,
                        description: None,
                        parts: vec![Part::text("")],
                        metadata: None,
                        extensions: None,
                    },
                    append: Some(true),
                    last_chunk: Some(true),
                    metadata: None,
                }));
            }

            if capture && !full_text.is_empty() {
                record_span.record(
                    "gen_ai.output.messages",
                    telemetry::genai_text_message("assistant", &full_text)
                        .to_string()
                        .as_str(),
                );
            }
            yield Ok(status_completed(&task_id, &context_id));
        };

        // Poll the stream inside `span` so every span created during execution
        // (ChatCompletion, tool calls) lands under the remote parent — even
        // though the body streams after the HTTP handler has returned.
        // (tracing's Instrumented wraps Futures, not Streams, so instrument
        // each item-poll future rather than the stream itself.)
        use tracing::Instrument as _;
        Box::pin(async_stream::stream! {
            let mut inner = std::pin::pin!(stream);
            while let Some(item) = inner.next().instrument(span.clone()).await {
                yield item;
            }
        })
    }

    fn cancel(&self, ctx: ExecutorContext) -> BoxStream<'static, Result<StreamResponse, A2AError>> {
        let task_id = ctx.task_id.clone();
        let context_id = ctx.context_id.clone();
        Box::pin(futures::stream::once(async move {
            Ok(status_completed(&task_id, &context_id))
        }))
    }
}

#[tokio::main]
async fn main() {
    telemetry::init();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8000);

    // MCP gateway: configured once from the deploy-injected env. Only a health
    // check here — the tool set is query-scoped and fetched per request
    // (docs/MCP_TOOL_SEARCH_DESIGN.md), see McpSession.
    let mcp = mcp::McpClient::from_env().map(Arc::new);
    if let Some(client) = &mcp {
        client.probe().await;
    }

    let handler = Arc::new(DefaultRequestHandler::new(
        InfraAgent::new(mcp),
        InMemoryTaskStore::new(),
    ));

    let agent_card = AgentCard {
        name: "Infrastructure Manager".to_string(),
        description: "Terraform module search, DNS resolution, IP geolocation, and provider info"
            .to_string(),
        version: "1.0.0".to_string(),
        provider: Some(AgentProvider {
            organization: "Nasiko".to_string(),
            url: "https://nasiko.io".to_string(),
        }),
        capabilities: AgentCapabilities {
            streaming: Some(true),
            push_notifications: Some(false),
            extensions: None,
            extended_agent_card: None,
        },
        skills: vec![
            AgentSkill {
                id: "terraform-search".into(),
                name: "Terraform Registry".into(),
                description: "Search for Terraform modules and provider documentation".into(),
                tags: vec!["infrastructure".into(), "terraform".into(), "iac".into()],
                examples: Some(vec!["Find a Terraform module for AWS VPC".into()]),
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            },
            AgentSkill {
                id: "dns-lookup".into(),
                name: "DNS Lookup".into(),
                description: "Resolve DNS records (A, AAAA, CNAME, MX, TXT, NS) for any domain"
                    .into(),
                tags: vec!["infrastructure".into(), "dns".into(), "networking".into()],
                examples: Some(vec!["What DNS records does github.com have?".into()]),
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            },
            AgentSkill {
                id: "ip-geolocation".into(),
                name: "IP Geolocation".into(),
                description: "Get geolocation and network info for an IP address".into(),
                tags: vec!["infrastructure".into(), "networking".into(), "ip".into()],
                examples: Some(vec!["Where is IP 8.8.8.8 located?".into()]),
                input_modes: None,
                output_modes: None,
                security_requirements: None,
            },
        ],
        default_input_modes: vec!["text/plain".to_string()],
        default_output_modes: vec!["text/plain".to_string()],
        supported_interfaces: vec![AgentInterface::new(
            &format!("http://0.0.0.0:{port}/"),
            TRANSPORT_PROTOCOL_JSONRPC,
        )],
        security_schemes: None,
        security_requirements: None,
        documentation_url: None,
        icon_url: None,
        signatures: None,
    };

    let card_producer = Arc::new(StaticAgentCard::new(agent_card));

    let app = axum::Router::new()
        .merge(a2a_server::jsonrpc::jsonrpc_router(handler.clone()))
        .merge(a2a_server::agent_card::agent_card_router(card_producer))
        .layer(tower_http::trace::TraceLayer::new_for_http());

    tracing::info!("Infrastructure Manager listening on 0.0.0.0:{port}");

    let listener = tokio::net::TcpListener::bind(format!("0.0.0.0:{port}"))
        .await
        .expect("failed to bind");

    axum::serve(listener, app).await.expect("server failed");
}

// ─── Event helpers ──────────────────────────────────────────────────────────

fn status_working(task_id: &str, context_id: &str, msg: Option<&str>) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.into(),
        context_id: context_id.into(),
        status: TaskStatus {
            state: TaskState::Working,
            message: msg.map(|t| Message {
                message_id: new_message_id(),
                context_id: Some(context_id.into()),
                task_id: Some(task_id.into()),
                role: Role::Agent,
                parts: vec![Part::text(t)],
                metadata: None,
                extensions: None,
                reference_task_ids: None,
            }),
            timestamp: Some(chrono::Utc::now()),
        },
        metadata: None,
    })
}

fn status_completed(task_id: &str, context_id: &str) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.into(),
        context_id: context_id.into(),
        status: TaskStatus {
            state: TaskState::Completed,
            message: None,
            timestamp: Some(chrono::Utc::now()),
        },
        metadata: None,
    })
}

fn extract_preview(args: &str) -> String {
    serde_json::from_str::<serde_json::Value>(args)
        .ok()
        .and_then(|v| {
            v.as_object()?.values().find_map(|val| {
                val.as_str().map(|s| {
                    if s.len() > 60 {
                        format!("{}...", &s[..60])
                    } else {
                        s.to_string()
                    }
                })
            })
        })
        .unwrap_or_else(|| "...".into())
}

fn status_failed(task_id: &str, context_id: &str, error: &str) -> StreamResponse {
    StreamResponse::StatusUpdate(TaskStatusUpdateEvent {
        task_id: task_id.into(),
        context_id: context_id.into(),
        status: TaskStatus {
            state: TaskState::Failed,
            message: Some(Message {
                message_id: new_message_id(),
                context_id: Some(context_id.into()),
                task_id: Some(task_id.into()),
                role: Role::Agent,
                parts: vec![Part::text(error)],
                metadata: None,
                extensions: None,
                reference_task_ids: None,
            }),
            timestamp: Some(chrono::Utc::now()),
        },
        metadata: None,
    })
}
