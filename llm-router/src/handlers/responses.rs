//! OpenAI Responses endpoint for Codex and other Responses clients.
//!
//! OpenAI requests remain native passthroughs. Anthropic and Gemini requests use
//! the documented lossy translation and carry `x-nasiko-responses-translation`.

use std::sync::{Arc, Mutex};
use std::time::Instant;

use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::extract::rejection::JsonRejection;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use futures::StreamExt;
use serde_json::{Value, json};

use super::auth_layer::rejected_body;
use super::chat::{
    AuthedCaller, RequestSignals, RoutedRequest, lookup_agent_owner, resolve_routed_request_scoped,
};
use crate::LlmRouterCtx;
use crate::error::GatewayError;
use crate::granted::{self, WireFormat, replies};
use crate::grants::{KeyFailure, KeyGrantRef, KeyGrants};
use crate::guardrail::GuardrailOutcome;
use crate::inbound::responses::{
    ResponsesRequest, ResponsesStreamRenderer, TerminalOutcome, parse_request, render_response,
};
use crate::ir::Usage;
use crate::providers::attempts::{failure_of, mid_stream_failure};
use crate::providers::{ProviderError, fallback, provider_for};
use crate::resolver::{PgRegistry, RegistryStore, RequestHint};
use crate::usage::{self, CallFailure, UsageRecord};

// ponytail: a granted call's non-terminal event over this goes on unread and unreworded (an `error` event keeps the provider's words); a check on the event's first bytes would lift it.
const MAX_INSPECTION_BYTES: usize = 1024 * 1024;
/// What a terminal event may hold beyond the request it echoes: the response's own output (images
/// included). With the body limit it bounds the event a granted call reads whole for its usage.
const GRANTED_TERMINAL_MARGIN_BYTES: usize = 16 * 1024 * 1024;
const TRANSLATION_HEADER: &str = "x-nasiko-responses-translation";
const REQUEST_HEADERS: &[&str] = &[
    "x-codex-turn-state",
    "x-codex-turn-metadata",
    "x-codex-beta-features",
    "x-codex-installation-id",
    "x-codex-window-id",
    "x-codex-parent-thread-id",
    "session-id",
    "thread-id",
    "x-client-request-id",
    "x-openai-subagent",
    "x-codex-routing-hint",
    "x-oai-attestation",
    "x-openai-internal-codex-responses-lite",
    "x-responsesapi-include-timing-metrics",
    "openai-beta",
    "traceparent",
    "tracestate",
];
const RESPONSE_HEADERS: &[&str] = &[
    "retry-after",
    "x-request-id",
    "x-oai-request-id",
    "cf-ray",
    "x-codex-turn-state",
    "openai-model",
    "openai-processing-ms",
    "x-reasoning-included",
    "x-models-etag",
];

pub async fn responses(
    State(ctx): State<LlmRouterCtx>,
    Extension(caller): Extension<AuthedCaller>,
    headers: HeaderMap,
    body: Result<Json<Value>, JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(body)) => body,
        Err(rejection) => {
            return rejected_body(rejection, ctx.cfg.max_body_bytes, gateway_error_response);
        }
    };
    let store = PgRegistry::new(ctx.db.clone());
    match responses_core_as(&ctx, &store, caller, &headers, body).await {
        Ok(response) => response,
        Err(error) => gateway_error_response(error),
    }
}

pub(crate) fn gateway_error_response(error: GatewayError) -> Response {
    let status = error.status();
    let code = error_code(&error);
    let retry_after = match &error {
        GatewayError::OwnerAllowanceSpent { retry_after_secs } => Some(*retry_after_secs),
        _ => None,
    };
    let message = if matches!(error, GatewayError::Internal(_)) {
        tracing::error!(error = %error, "Responses handler internal error");
        "Internal server error".to_string()
    } else {
        error.to_string()
    };
    let on = match &error {
        GatewayError::GrantRefused(refusal) => Some(refusal.on),
        _ => None,
    };
    let mut response = responses_error(status, message, code, on);
    if let Some(secs) = retry_after {
        crate::error::mark_allowance_spent(&mut response, secs);
    }
    if let GatewayError::GrantRefused(refusal) = &error {
        crate::error::mark_grant_refused(&mut response, refusal);
    }
    if let GatewayError::GrantedProvider {
        retry_after: Some(value),
        ..
    } = &error
    {
        response.headers_mut().insert(RETRY_AFTER, value.clone());
    }
    response
}

#[cfg(test)]
async fn responses_core(
    ctx: &LlmRouterCtx,
    store: &dyn RegistryStore,
    headers: &HeaderMap,
    body: Value,
) -> Result<Response, GatewayError> {
    let caller = super::chat::authenticate_caller(ctx, store, headers).await?;
    responses_core_as(ctx, store, caller, headers, body).await
}

async fn responses_core_as(
    ctx: &LlmRouterCtx,
    store: &dyn RegistryStore,
    caller: AuthedCaller,
    headers: &HeaderMap,
    mut body: Value,
) -> Result<Response, GatewayError> {
    let (agent_id, owner_id, session, eval) = match caller {
        AuthedCaller::Agent {
            agent_id,
            owner_id,
            eval,
        } => (agent_id, owner_id, None, eval),
        AuthedCaller::Session(claims) => {
            let owner_id = lookup_agent_owner(&ctx.db, &claims.agent_id).await?;
            (claims.agent_id.clone(), owner_id, Some(claims), None)
        }
    };
    let (requested_model, stream, query) = {
        let object = body.as_object().ok_or_else(|| {
            GatewayError::BadRequest("Responses request must be a JSON object".into())
        })?;
        (
            object
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_string),
            object
                .get("stream")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            latest_user_text(object.get("input")),
        )
    };
    let signals = RequestSignals {
        turn_ordinal: user_turn_ordinal(body.get("input")),
        is_tool_continuation: is_tool_continuation(body.get("input")),
        query,
        needs_tools: body
            .get("tools")
            .and_then(Value::as_array)
            .is_some_and(|tools| !tools.is_empty()),
    };
    let mut routed = resolve_routed_request_scoped(
        ctx,
        store,
        headers,
        agent_id,
        owner_id,
        RequestHint {
            provider: Some("openai"),
            model: requested_model.as_deref(),
        },
        signals,
        session,
        eval.as_ref(),
    )
    .await?;
    if let Some(grant) = &routed.resolved.key_grant {
        granted::check_fields(WireFormat::Responses, &body)?;
        granted::apply_grant(
            WireFormat::Responses,
            &mut body,
            grant,
            &routed.resolved.model,
        );
    }
    routed.compression = compress_input(ctx, &routed, &mut body).await;

    // ── content guardrail seam (request) ──────────────────────────────────────────────────
    // One scan on the raw `input` array, before the native/translated split below: the native
    // path forwards `body` untouched otherwise, and the translated path parses this same body
    // via `parse_request` a few lines down — so scanning it here covers both.
    match scan_responses_input(ctx, &mut body).await {
        GuardrailOutcome::Pass => {}
        GuardrailOutcome::Redacted(findings) => {
            tracing::info!(
                target: "nasiko::llm_router::guardrail",
                agent_id = %routed.agent_id,
                rules = ?findings.iter().map(|f| f.rule_name.as_str()).collect::<Vec<_>>(),
                "content guardrail: request redacted before dispatch"
            );
        }
        GuardrailOutcome::Rejected(reason) => {
            tracing::info!(
                target: "nasiko::llm_router::guardrail",
                agent_id = %routed.agent_id,
                %reason,
                "content guardrail: request rejected"
            );
            return Err(GatewayError::BadRequest(reason));
        }
    }

    let attempts = fallback::build_attempts(&routed.resolved, &ctx.cfg);
    let native_primary = routed.resolved.provider == "openai";
    let mut translated = if native_primary {
        None
    } else {
        Some(parse_request(&body)?)
    };
    let mut last_response = None;
    let mut last_error = None;
    for attempt in attempts {
        let native = native_primary && attempt.provider == "openai";
        if !native {
            let parsed = match translated.as_ref() {
                Some(parsed) => parsed,
                None => {
                    translated = Some(parse_request(&body)?);
                    translated.as_ref().expect("inserted above")
                }
            };
            let started = Instant::now();
            match translated_attempt(ctx, &routed, &attempt, parsed, started).await {
                Ok(response) => {
                    forget_unless_routed_model_answered(ctx, &routed, &attempt).await;
                    return Ok(response);
                }
                Err(TranslatedAttemptError::Terminal(response)) => return Ok(*response),
                Err(TranslatedAttemptError::Configuration(error)) => return Err(error),
                Err(TranslatedAttemptError::Retry(error)) => {
                    last_error = Some(error.into());
                    continue;
                }
            }
        }

        let object = body.as_object_mut().expect("Responses body was validated");
        object.insert("model".into(), Value::String(attempt.model.clone()));
        if let Some(temperature) = attempt.temperature {
            object.insert("temperature".into(), json!(temperature));
        }
        if let Some(max_tokens) = attempt.max_tokens {
            object.insert("max_output_tokens".into(), json!(max_tokens));
        }
        let started = Instant::now();
        let request_bytes = serde_json::to_string(&body).ok().map(|s| s.len());
        let mut guard = AttemptGuard::new(ctx, &routed, &attempt, started, stream, request_bytes);
        let mut request = ctx
            .http
            .post(format!(
                "{}/responses",
                ctx.cfg.openai_api_base.trim_end_matches('/')
            ))
            .bearer_auth(&attempt.api_key)
            .json(&body);
        request = forward_request_headers(request, headers);
        let upstream = match request.send().await {
            Ok(upstream) => upstream,
            Err(error) => {
                guard.fail("send", Some(CallFailure::new("transport", None)), &error);
                let retryable = is_retryable_transport_error(&error);
                let error = GatewayError::Upstream(error.to_string());
                if retryable {
                    last_error = Some(error);
                    continue;
                }
                return Err(error);
            }
        };
        let status = upstream.status();
        if !status.is_success() {
            guard.fail_status(status.as_u16());
            let response = passthrough_error(ctx, &attempt, upstream).await?;
            if matches!(status.as_u16(), 404 | 429) || status.is_server_error() {
                last_response = Some(response);
                continue;
            }
            return Ok(response);
        }
        forget_unless_routed_model_answered(ctx, &routed, &attempt).await;
        let status = StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::OK);
        let response = if stream {
            guard.disarm();
            stream_response(
                ctx,
                upstream,
                routed,
                attempt.clone(),
                started,
                status,
                request_bytes,
            )
        } else {
            nonstream_response(
                ctx,
                upstream,
                routed,
                attempt.clone(),
                started,
                status,
                guard,
            )
            .await
        };
        return response.map(|response| without_account_headers(response, &attempt));
    }
    last_response.map(Ok).unwrap_or_else(|| {
        Err(last_error.unwrap_or_else(|| GatewayError::Upstream("no Responses attempts".into())))
    })
}

/// The compression seam for this surface, as `chat_core`'s: after routing (the signals that pick
/// the model were read from the uncompressed input), per agent (`compress_enabled`), on tool
/// results only. Once, before any attempt, so the passthrough and the translated path (which
/// parses this same body) send the same bytes. Originals are stored before the request carrying
/// their markers goes out; only a flow-scoped request can be recovered.
async fn compress_input(
    ctx: &LlmRouterCtx,
    routed: &RoutedRequest,
    body: &mut Value,
) -> crate::compress::Ledger {
    let policy = crate::compress::policy_for(&ctx.cfg, &routed.resolved);
    let recovery = crate::compress::Recovery::for_responses(
        ctx.cfg.compress_recovery_enabled,
        ctx.cfg.compress_recovery_min_bytes,
        routed.flow_id.as_deref(),
        body,
    );
    let Some(input) = body.get_mut("input") else {
        return crate::compress::Ledger::default();
    };
    let stats = crate::compress::apply_responses_input(input, &policy, recovery);
    if stats.messages_touched > 0 {
        tracing::debug!(
            target: "nasiko::llm_router::compress",
            agent_id = %routed.agent_id,
            applied = stats.applied,
            dry_run = stats.dry_run,
            bytes_in = stats.bytes_in,
            bytes_out = stats.bytes_out,
            messages_touched = stats.messages_touched,
            elapsed_us = stats.elapsed_us,
            "compress: Responses tool outputs reduced"
        );
    }
    if !stats.originals.is_empty() {
        match (
            routed.flow_id.as_deref(),
            routed.owner_id.parse::<uuid::Uuid>(),
        ) {
            (Some(flow), Ok(owner)) => {
                crate::recovery::persist(
                    &ctx.db,
                    &stats.originals,
                    flow,
                    owner,
                    routed.agent_id.parse().ok(),
                )
                .await
            }
            _ => tracing::debug!(
                target: "nasiko::llm_router::recovery",
                agent_id = %routed.agent_id,
                count = stats.originals.len(),
                "recovery: request is not flow-scoped; originals not stored"
            ),
        }
    }
    stats.ledger()
}

fn is_retryable_transport_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout()
}

enum TranslatedAttemptError {
    Terminal(Box<Response>),
    Configuration(GatewayError),
    Retry(ProviderError),
}

async fn translated_attempt(
    ctx: &LlmRouterCtx,
    routed: &RoutedRequest,
    attempt: &crate::resolver::ResolvedConfig,
    parsed: &ResponsesRequest,
    started: Instant,
) -> Result<Response, TranslatedAttemptError> {
    if !parsed.advisory_fields.is_empty() {
        tracing::warn!(
            provider = %attempt.provider,
            advisory_fields = ?parsed.advisory_fields,
            "lossy Responses translation accepted advisory controls"
        );
    }
    let mut guard = AttemptGuard::new(
        ctx,
        routed,
        attempt,
        started,
        parsed.stream,
        Some(crate::brevity::estimated_bytes(&parsed.chat)),
    );
    let provider = provider_for(
        &attempt.provider,
        attempt.custom_endpoint.as_ref(),
        &ctx.http,
        &ctx.cfg,
    )
    .map_err(|error| {
        // Nothing was sent: a row, but not a failed call.
        guard.fail("routing", None, &error);
        TranslatedAttemptError::Configuration(error)
    })?;
    let mut request = parsed.chat.clone();
    let mut config = attempt.clone();
    let mut applied = Vec::new();
    loop {
        if parsed.stream {
            match provider.chat_stream(&request, &config).await {
                Ok(stream) => {
                    let response =
                        translated_stream_response(ctx, routed, attempt, parsed, stream, started)
                            .map_err(|error| {
                            guard.fail(
                                "stream_setup",
                                Some(CallFailure::new("stream", None)),
                                &error,
                            );
                            TranslatedAttemptError::Retry(ProviderError::Parse(error.to_string()))
                        })?;
                    guard.disarm();
                    return Ok(response);
                }
                Err(error) => {
                    if fallback::try_fix_param(
                        &*provider,
                        &error,
                        &mut request,
                        &mut config,
                        &mut applied,
                    ) {
                        continue;
                    }
                    guard.fail("provider", failure_of(&error), &error);
                    return Err(translated_failure(ctx, attempt, error).await);
                }
            }
        } else {
            match provider.chat(&request, &config).await {
                Ok(chat) => {
                    let finish_reason = chat
                        .choices
                        .first()
                        .and_then(|choice| choice.finish_reason.clone());
                    let usage = chat.usage.clone().map(|usage| ResponseUsage {
                        usage,
                        cached_tokens: None,
                        reasoning_tokens: None,
                    });
                    let mut value = render_response(chat, &attempt.model, &parsed.tool_kinds)
                        .map_err(|error| {
                            guard.fail("render", Some(CallFailure::new("parse", None)), &error);
                            classify_translated_error(ProviderError::Parse(error.to_string()))
                        })?;

                    // ── content guardrail seam (response, translated path) ───────────────────
                    // Same scan as the native passthrough's `nonstream_response`, over the
                    // Responses-shaped JSON this path rendered from the provider's own reply. A
                    // rejected reply is still billed below: the provider answered and charged.
                    let rejected = match scan_responses_output(ctx, &mut value).await {
                        GuardrailOutcome::Pass => None,
                        GuardrailOutcome::Redacted(findings) => {
                            tracing::info!(
                                target: "nasiko::llm_router::guardrail",
                                agent_id = %routed.agent_id,
                                rules = ?findings.iter().map(|f| f.rule_name.as_str()).collect::<Vec<_>>(),
                                "content guardrail: response redacted"
                            );
                            None
                        }
                        GuardrailOutcome::Rejected(reason) => {
                            tracing::info!(
                                target: "nasiko::llm_router::guardrail",
                                agent_id = %routed.agent_id,
                                %reason,
                                "content guardrail: response rejected"
                            );
                            Some(reason)
                        }
                    };

                    let outcome = response_outcome(&value);
                    let finish_reason = match rejected {
                        Some(_) => Some(crate::guardrail::REJECTED_FINISH_REASON.to_string()),
                        None => outcome.map(outcome_finish_reason).or(finish_reason),
                    };
                    guard.disarm();
                    log_response_usage(
                        ctx,
                        routed.clone(),
                        attempt,
                        started,
                        false,
                        ResponseStreamState {
                            details: usage,
                            finish_reason,
                            failure: outcome.and_then(outcome_failure),
                            request_bytes: Some(crate::brevity::estimated_bytes(&parsed.chat)),
                        },
                    );
                    if let Some(reason) = rejected {
                        return Err(TranslatedAttemptError::Configuration(
                            GatewayError::BadRequest(reason),
                        ));
                    }
                    return Ok(mark_lossy(Json(value).into_response()));
                }
                Err(error) => {
                    if fallback::try_fix_param(
                        &*provider,
                        &error,
                        &mut request,
                        &mut config,
                        &mut applied,
                    ) {
                        continue;
                    }
                    guard.fail("provider", failure_of(&error), &error);
                    return Err(translated_failure(ctx, attempt, error).await);
                }
            }
        }
    }
}

async fn forget_unless_routed_model_answered(
    ctx: &LlmRouterCtx,
    routed: &RoutedRequest,
    attempt: &crate::resolver::ResolvedConfig,
) {
    super::chat::forget_route_that_did_not_answer(
        ctx,
        &routed.agent_id,
        routed.sticky_conv_id.as_deref(),
        &routed.resolved,
        (&attempt.provider, &attempt.model),
    )
    .await;
}

/// A translated attempt's provider failure. A granted call has one attempt, so its failure is
/// final: worded by the gateway, with the key marked when the answer was about it.
async fn translated_failure(
    ctx: &LlmRouterCtx,
    attempt: &crate::resolver::ResolvedConfig,
    error: ProviderError,
) -> TranslatedAttemptError {
    let Some(grant) = &attempt.key_grant else {
        return classify_translated_error(error);
    };
    let reworded =
        replies::granted_error(&*ctx.key_grants, grant.reference, &attempt.provider, error).await;
    TranslatedAttemptError::Terminal(Box::new(mark_lossy(gateway_error_response(reworded))))
}

fn classify_translated_error(error: ProviderError) -> TranslatedAttemptError {
    if error.retryable() || matches!(error, ProviderError::Status { status: 404, .. }) {
        return TranslatedAttemptError::Retry(error);
    }
    let (status, message) = match &error {
        ProviderError::Status {
            status, message, ..
        } if (400..500).contains(status) => (
            StatusCode::from_u16(*status).unwrap_or(StatusCode::BAD_REQUEST),
            message.clone(),
        ),
        ProviderError::Rejected(message) => (StatusCode::BAD_REQUEST, message.clone()),
        _ => (StatusCode::BAD_GATEWAY, error.to_string()),
    };
    TranslatedAttemptError::Terminal(Box::new(mark_lossy(responses_error(
        status,
        message,
        if status.is_client_error() {
            "invalid_request_error"
        } else {
            "upstream_error"
        },
        None,
    ))))
}

fn translated_stream_response(
    ctx: &LlmRouterCtx,
    routed: &RoutedRequest,
    attempt: &crate::resolver::ResolvedConfig,
    parsed: &ResponsesRequest,
    provider_stream: futures::stream::BoxStream<
        'static,
        Result<crate::ir::ChatChunk, ProviderError>,
    >,
    started: Instant,
) -> Result<Response, GatewayError> {
    let usage_state = Arc::new(Mutex::new(ResponseStreamState {
        request_bytes: Some(crate::brevity::estimated_bytes(&parsed.chat)),
        ..Default::default()
    }));
    let guard = ResponsesUsageGuard {
        ctx: ctx.clone(),
        routed: Some((routed.clone(), attempt.clone())),
        started,
        state: Arc::clone(&usage_state),
    };
    let model = attempt.model.clone();
    let content_guardrail = ctx.content_guardrail.clone();
    // What a failure inside the stream needs to tell the key's keeper, which outlives `ctx`.
    let granted_key = attempt.key_grant.as_ref().map(|grant| {
        (
            ctx.key_grants.clone(),
            grant.reference,
            attempt.provider.clone(),
        )
    });
    let mut renderer = ResponsesStreamRenderer::new(model.clone(), parsed.tool_kinds.clone());
    let stream = async_stream::stream! {
        let _guard = guard;
        for frame in renderer.start() { yield Ok::<String, std::io::Error>(frame); }
        futures::pin_mut!(provider_stream);
        while let Some(item) = provider_stream.next().await {
            match item {
                Ok(mut chunk) => {
                    chunk.model = model.clone();
                    if let Some(usage) = chunk.usage.clone() {
                        usage_state.lock().unwrap_or_else(|error| error.into_inner()).details = Some(ResponseUsage {
                            usage,
                            cached_tokens: None,
                            reasoning_tokens: None,
                        });
                    }
                    if let Some(reason) = chunk.choices.first().and_then(|choice| choice.finish_reason.clone()) {
                        usage_state.lock().unwrap_or_else(|error| error.into_inner()).finish_reason = Some(reason);
                    }
                    // Log-only: a streamed reply is not redacted or blocked in place (see
                    // `ContentGuardrail::scan_stream_chunk`'s docs).
                    if let Some(text) = chunk.choices.first().and_then(|c| c.delta.content.as_deref())
                        && !text.is_empty()
                    {
                        content_guardrail.scan_stream_chunk(text).await;
                    }
                    for frame in renderer.render(chunk) { yield Ok(frame); }
                }
                Err(error) => {
                    {
                        let mut state = usage_state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                        state.finish_reason = Some("failed:stream".into());
                        state.failure = Some(mid_stream_failure(&error));
                    }
                    // On a granted call the client reads the gateway's words, not the provider's.
                    let message = match &granted_key {
                        Some((keys, reference, provider)) => {
                            replies::stream_failure(&**keys, *reference, provider, &error).await.to_string()
                        }
                        None => error.to_string(),
                    };
                    for frame in renderer.fail(message) { yield Ok(frame); }
                    return;
                }
            }
        }
        for frame in renderer.finish() { yield Ok(frame); }
        if let Some(outcome) = renderer.outcome() {
            let mut state = usage_state.lock().unwrap_or_else(|error| error.into_inner());
            state.finish_reason = Some(outcome_finish_reason(outcome));
            state.failure = outcome_failure(outcome);
        }
    };
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .header(CACHE_CONTROL, "no-cache")
        .header(TRANSLATION_HEADER, "lossy")
        .body(Body::from_stream(stream))
        .map_err(|error| {
            GatewayError::Internal(format!("failed to build Responses stream: {error}"))
        })
}

fn mark_lossy(mut response: Response) -> Response {
    response.headers_mut().insert(
        TRANSLATION_HEADER,
        "lossy".parse().expect("static header value"),
    );
    response
}

fn forward_request_headers(
    mut request: reqwest::RequestBuilder,
    headers: &HeaderMap,
) -> reqwest::RequestBuilder {
    for name in REQUEST_HEADERS {
        if let Some(value) = headers.get(*name) {
            request = request.header(*name, value);
        }
    }
    request
}

/// Collects one Responses `input`/`output` item's text — whichever of `content` (a conversation
/// message item) or `output` (a tool-result item) it carries, as a bare string or as the
/// `"text"` of each part.
fn item_text_slots<'a>(item: &'a mut Value, slots: &mut Vec<&'a mut String>) {
    let Some(fields) = item.as_object_mut() else {
        return;
    };
    for (key, field) in fields.iter_mut() {
        if key != "content" && key != "output" {
            continue;
        }
        match field {
            Value::String(text) => slots.push(text),
            Value::Array(parts) => {
                for part in parts.iter_mut() {
                    if let Some(Value::String(text)) = part.get_mut("text") {
                        slots.push(text);
                    }
                }
            }
            _ => {}
        }
    }
}

/// Scans every collected string as one batch — one policy read per request, not per fragment
/// — and writes the (possibly redacted) results back in place.
async fn scan_text_slots(ctx: &LlmRouterCtx, slots: Vec<&mut String>) -> GuardrailOutcome {
    if slots.is_empty() {
        return GuardrailOutcome::Pass;
    }
    let mut texts: Vec<String> = slots.iter().map(|text| (**text).clone()).collect();
    let outcome = ctx.content_guardrail.scan_texts(&mut texts).await;
    for (slot, text) in slots.into_iter().zip(texts) {
        *slot = text;
    }
    outcome
}

/// Request-side content-guardrail scan over the Responses `instructions` and `input` (a bare
/// string or an array of items). Run once, before the native/translated split, so both paths
/// are covered by one scan.
async fn scan_responses_input(ctx: &LlmRouterCtx, body: &mut Value) -> GuardrailOutcome {
    let Some(fields) = body.as_object_mut() else {
        return GuardrailOutcome::Pass;
    };
    let mut slots = Vec::new();
    for (key, field) in fields.iter_mut() {
        match (key.as_str(), field) {
            ("instructions" | "input", Value::String(text)) => slots.push(text),
            ("input", Value::Array(items)) => {
                for item in items.iter_mut() {
                    item_text_slots(item, &mut slots);
                }
            }
            _ => {}
        }
    }
    scan_text_slots(ctx, slots).await
}

/// Response-side content-guardrail scan over the Responses `output` array — the final
/// Responses-shaped JSON, whether rendered natively by OpenAI or translated from another
/// provider's reply.
async fn scan_responses_output(ctx: &LlmRouterCtx, value: &mut Value) -> GuardrailOutcome {
    let Some(items) = value.get_mut("output").and_then(Value::as_array_mut) else {
        return GuardrailOutcome::Pass;
    };
    let mut slots = Vec::new();
    for item in items.iter_mut() {
        item_text_slots(item, &mut slots);
    }
    scan_text_slots(ctx, slots).await
}

async fn nonstream_response(
    ctx: &LlmRouterCtx,
    upstream: reqwest::Response,
    routed: RoutedRequest,
    attempt: crate::resolver::ResolvedConfig,
    started: Instant,
    status: StatusCode,
    mut guard: AttemptGuard,
) -> Result<Response, GatewayError> {
    let headers = upstream.headers().clone();
    let bytes = match upstream.bytes().await {
        Ok(bytes) => bytes,
        Err(error) => {
            guard.fail(
                "body_read",
                Some(CallFailure::new("transport", None)),
                &error,
            );
            return Err(GatewayError::Upstream(error.to_string()));
        }
    };
    let mut parsed = serde_json::from_slice::<Value>(&bytes).ok();
    let details = parsed
        .as_ref()
        .and_then(|value| response_usage(value.get("usage")));
    let outcome = parsed.as_ref().and_then(response_outcome);
    let request_bytes = guard.request_bytes();
    // Captured before `routed` moves into `log_response_usage` below.
    let agent_id = routed.agent_id.clone();
    guard.disarm();
    log_response_usage(
        ctx,
        routed,
        &attempt,
        started,
        false,
        ResponseStreamState {
            details,
            finish_reason: outcome.map(outcome_finish_reason),
            failure: outcome.and_then(outcome_failure),
            request_bytes,
        },
    );

    // ── content guardrail seam (response, native passthrough) ────────────────────────────
    // The provider already answered — accounted for above — so this only decides what reaches
    // the caller. `parsed` was already built for usage extraction above, so scanning it here
    // costs no extra parse; only a real match pays for re-serializing the body.
    let body = match parsed.as_mut() {
        Some(value) => match scan_responses_output(ctx, value).await {
            GuardrailOutcome::Pass => Body::from(bytes),
            GuardrailOutcome::Redacted(findings) => {
                tracing::info!(
                    target: "nasiko::llm_router::guardrail",
                    %agent_id,
                    rules = ?findings.iter().map(|f| f.rule_name.as_str()).collect::<Vec<_>>(),
                    "content guardrail: response redacted"
                );
                match serde_json::to_vec(value) {
                    Ok(redacted) => Body::from(redacted),
                    Err(error) => {
                        tracing::error!(%error, "content guardrail: failed to re-serialize a redacted Responses reply; forwarding it unredacted");
                        Body::from(bytes)
                    }
                }
            }
            GuardrailOutcome::Rejected(reason) => {
                tracing::info!(
                    target: "nasiko::llm_router::guardrail",
                    %agent_id,
                    %reason,
                    "content guardrail: response rejected"
                );
                return Err(GatewayError::BadRequest(reason));
            }
        },
        None => Body::from(bytes),
    };
    build_success_response(status, &headers, body)
}

fn stream_response(
    ctx: &LlmRouterCtx,
    upstream: reqwest::Response,
    routed: RoutedRequest,
    attempt: crate::resolver::ResolvedConfig,
    started: Instant,
    status: StatusCode,
    request_bytes: Option<usize>,
) -> Result<Response, GatewayError> {
    let headers = upstream.headers().clone();
    let state = Arc::new(Mutex::new(ResponseStreamState {
        request_bytes,
        ..Default::default()
    }));
    // The provider's own words about its account must not reach the caller, so a granted call's
    // events are held until whole and sent on reworded (`SseInspector::granted`).
    let granted_key = attempt
        .key_grant
        .as_ref()
        .map(|grant| (ctx.key_grants.clone(), grant.reference));
    let guard = ResponsesUsageGuard {
        ctx: ctx.clone(),
        routed: Some((routed, attempt)),
        started,
        state: Arc::clone(&state),
    };
    let bytes = upstream.bytes_stream();
    let terminal_event_limit = ctx
        .cfg
        .max_body_bytes
        .saturating_add(GRANTED_TERMINAL_MARGIN_BYTES);
    let content_guardrail = ctx.content_guardrail.clone();
    let stream = async_stream::stream! {
        let _guard = guard;
        let mut inspector = match granted_key {
            Some(_) => SseInspector::granted(Arc::clone(&state), content_guardrail, terminal_event_limit),
            None => SseInspector::new(Arc::clone(&state), content_guardrail),
        };
        futures::pin_mut!(bytes);
        while let Some(next) = bytes.next().await {
            match next {
                Ok(chunk) => {
                    inspector.push(&chunk).await;
                    match &granted_key {
                        None => yield Ok::<Bytes, std::io::Error>(chunk),
                        Some(granted) => {
                            if let Some(events) = released_events(&mut inspector, granted).await {
                                yield Ok(events);
                            }
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "Responses upstream stream failed midstream");
                    state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).failure =
                        Some(CallFailure::new("stream", None));
                    yield Err(std::io::Error::other(error));
                    return;
                }
            }
        }
        inspector.finish().await;
        if let Some(granted) = &granted_key
            && let Some(events) = released_events(&mut inspector, granted).await
        {
            yield Ok(events);
        }
        if let Some((_, reference)) = &granted_key {
            let state = state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // A call that did not fail has usage; without it no budget counts the call.
            if state.details.is_none() && state.failure.is_none() {
                tracing::error!(
                    ?reference,
                    "a granted call's usage was not read, so no budget counts it"
                );
            }
        }
    };
    build_success_response(status, &headers, Body::from_stream(stream))
}

/// What a granted call's stream sends next. The key is marked before the event that says
/// something about it goes out, as on the translated route.
async fn released_events(
    inspector: &mut SseInspector,
    (keys, reference): &(Arc<dyn KeyGrants>, KeyGrantRef),
) -> Option<Bytes> {
    if let Some(failure) = inspector.take_key_failure() {
        keys.key_failed(*reference, failure).await;
    }
    inspector.take_held()
}

fn build_success_response(
    status: StatusCode,
    upstream_headers: &reqwest::header::HeaderMap,
    body: Body,
) -> Result<Response, GatewayError> {
    let mut builder = Response::builder().status(status);
    for name in [CONTENT_TYPE, CACHE_CONTROL] {
        if let Some(value) = upstream_headers.get(&name) {
            builder = builder.header(name, value);
        }
    }
    builder = copy_response_headers(builder, upstream_headers);
    builder.body(body).map_err(|error| {
        GatewayError::Internal(format!("failed to build Responses response: {error}"))
    })
}

/// The provider's refusal as the caller gets it. On a granted call it is the gateway's own reply
/// when the provider's concerns the account (and the key is marked if it was about the key),
/// and the provider's when it describes only the request.
async fn passthrough_error(
    ctx: &LlmRouterCtx,
    attempt: &crate::resolver::ResolvedConfig,
    upstream: reqwest::Response,
) -> Result<Response, GatewayError> {
    let status =
        StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let headers = upstream.headers().clone();
    let bytes = upstream.bytes().await.map_err(|error| {
        GatewayError::Upstream(format!("failed to read upstream error: {error}"))
    })?;
    if let Some(grant) = &attempt.key_grant
        && let Some(error) = replies::reply(
            &attempt.provider,
            status.as_u16(),
            &headers,
            &String::from_utf8_lossy(&bytes),
        )
    {
        replies::mark_failed_key(&*ctx.key_grants, grant.reference, &error).await;
        return Ok(gateway_error_response(error));
    }
    let mut response = Response::builder().status(status);
    if let Some(content_type) = headers.get(CONTENT_TYPE) {
        response = response.header(CONTENT_TYPE, content_type);
    }
    response = copy_response_headers(response, &headers);
    response
        .body(Body::from(bytes))
        .map(|response| without_account_headers(response, attempt))
        .map_err(|error| {
            GatewayError::Internal(format!("failed to proxy upstream error response: {error}"))
        })
}

/// A reply to a granted call carries none of the provider's account headers.
fn without_account_headers(
    mut response: Response,
    attempt: &crate::resolver::ResolvedConfig,
) -> Response {
    if attempt.key_grant.is_some() {
        replies::strip_account_headers(response.headers_mut());
    }
    response
}

fn copy_response_headers(
    mut builder: axum::http::response::Builder,
    headers: &reqwest::header::HeaderMap,
) -> axum::http::response::Builder {
    for name in RESPONSE_HEADERS {
        if let Some(value) = headers.get(*name) {
            builder = builder.header(*name, value);
        }
    }
    for (name, value) in headers {
        if name.as_str().starts_with("x-ratelimit-")
            || name.as_str().starts_with("x-codex-primary-")
            || name.as_str().starts_with("x-codex-secondary-")
        {
            builder = builder.header(name, value);
        }
    }
    builder
}

struct SseInspector {
    event: Vec<u8>,
    oversized: bool,
    separator_tail: Vec<u8>,
    state: Arc<Mutex<ResponseStreamState>>,
    content_guardrail: Arc<dyn crate::guardrail::ContentGuardrail>,
    /// On a granted call, the events the stream may send next: each whole event, reworded when it
    /// carries the provider's failure. `None` leaves the chunks to be sent as they came.
    held: Option<Vec<u8>>,
    /// What a failure event said about the key, until the stream takes it.
    key_failure: Option<KeyFailure>,
    /// The size past which the event being read is skipped: `MAX_INSPECTION_BYTES`, or
    /// `terminal_limit` once the event opens as a terminal one.
    limit: usize,
    /// How large a terminal event may be and still be read for its usage. A granted call raises
    /// it, since its terminal event echoes the request; any other call's stays at the limit above.
    terminal_limit: usize,
}

impl SseInspector {
    fn new(
        state: Arc<Mutex<ResponseStreamState>>,
        content_guardrail: Arc<dyn crate::guardrail::ContentGuardrail>,
    ) -> Self {
        Self {
            event: Vec::new(),
            oversized: false,
            separator_tail: Vec::new(),
            state,
            content_guardrail,
            held: None,
            key_failure: None,
            limit: MAX_INSPECTION_BYTES,
            terminal_limit: MAX_INSPECTION_BYTES,
        }
    }

    fn granted(
        state: Arc<Mutex<ResponseStreamState>>,
        content_guardrail: Arc<dyn crate::guardrail::ContentGuardrail>,
        terminal_limit: usize,
    ) -> Self {
        Self {
            held: Some(Vec::new()),
            terminal_limit,
            ..Self::new(state, content_guardrail)
        }
    }

    fn take_held(&mut self) -> Option<Bytes> {
        let held = self.held.as_mut().filter(|held| !held.is_empty())?;
        Some(Bytes::from(std::mem::take(held)))
    }

    fn take_key_failure(&mut self) -> Option<KeyFailure> {
        self.key_failure.take()
    }

    /// Moves the event just read, and the separator that ended it, to `held`.
    fn hold_event(&mut self, separator: &[u8]) {
        let Some(held) = &mut self.held else {
            return;
        };
        match reword_failure(&self.event) {
            Some((event, key_failure)) => {
                held.extend_from_slice(&event);
                self.key_failure = key_failure.or(self.key_failure);
            }
            None => held.extend_from_slice(&self.event),
        }
        held.extend_from_slice(separator);
    }

    async fn push(&mut self, chunk: &[u8]) {
        for &byte in chunk {
            if self.oversized {
                // An event over the limit is not read, so a granted call sends it on as it is.
                if let Some(held) = &mut self.held {
                    held.push(byte);
                }
                self.separator_tail.push(byte);
                if separator_len_at_end(&self.separator_tail).is_some() {
                    self.oversized = false;
                    self.separator_tail.clear();
                } else if self.separator_tail.len() > 3 {
                    self.separator_tail.remove(0);
                }
                continue;
            }

            self.event.push(byte);
            if let Some(separator_len) = separator_len_at_end(&self.event) {
                let separator = self.event.split_off(self.event.len() - separator_len);
                inspect_event(&self.event, &self.state, &self.content_guardrail).await;
                self.hold_event(&separator);
                self.event.clear();
                self.limit = MAX_INSPECTION_BYTES;
            } else if self.event.len() > self.limit {
                if self.limit < self.terminal_limit && opens_terminal_event(&self.event) {
                    self.limit = self.terminal_limit;
                    continue;
                }
                tracing::warn!(
                    limit = self.limit,
                    "Responses SSE event exceeded inspection limit; skipping event"
                );
                let keep_from = self.event.len().saturating_sub(3);
                self.separator_tail
                    .extend_from_slice(&self.event[keep_from..]);
                if let Some(held) = &mut self.held {
                    held.append(&mut self.event);
                }
                self.event.clear();
                self.limit = MAX_INSPECTION_BYTES;
                self.oversized = true;
            }
        }
    }

    async fn finish(&mut self) {
        if !self.oversized && !self.event.is_empty() {
            inspect_event(&self.event, &self.state, &self.content_guardrail).await;
            self.hold_event(&[]);
        }
    }
}

/// Whether the event being read opens as a terminal one, judged from its first line: the
/// `event:` the provider names it by, or else the `type` its data opens with.
fn opens_terminal_event(event: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&event[..event.len().min(128)]);
    let line = head.lines().next().unwrap_or_default();
    let kind = match line.strip_prefix("event:") {
        Some(name) => Some(name.trim()),
        None => line
            .strip_prefix("data:")
            .and_then(|data| data.trim_start().strip_prefix("{\"type\":\""))
            .and_then(|rest| rest.split('"').next()),
    };
    terminal_event_outcome(kind).is_some()
}

fn separator_len_at_end(buffer: &[u8]) -> Option<usize> {
    if buffer.ends_with(b"\r\n\r\n") {
        Some(4)
    } else if buffer.ends_with(b"\n\n") {
        Some(2)
    } else {
        None
    }
}

/// The JSON an SSE event carries in its `data:` lines.
fn event_data(text: &str) -> Option<Value> {
    let data = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:").map(str::trim_start))
        .collect::<Vec<_>>()
        .join("\n");
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data).ok()
}

/// A native stream's `response.failed` or `error` event with the provider's error replaced by the
/// gateway's, and what the provider's error said about the key. `None` for any other event, and
/// for a failure event with no error to replace.
fn reword_failure(event: &[u8]) -> Option<(Vec<u8>, Option<KeyFailure>)> {
    let text = String::from_utf8_lossy(event);
    let mut value = event_data(&text)?;
    // `response.failed` holds its error in the response; `error` holds it flat, or under `error`.
    let at = match value.get("type")?.as_str()? {
        "response.failed" => "/response/error",
        "error" if value.get("error").is_some_and(|error| !error.is_null()) => "/error",
        "error" => "",
        _ => return None,
    };
    let code = value.pointer(&format!("{at}/code")).and_then(Value::as_str);
    let reply = replies::stream_event_reply(code);
    let words = match code {
        Some(replies::CONTEXT_LENGTH_EXCEEDED) => {
            json!({"code": replies::CONTEXT_LENGTH_EXCEEDED, "message": replies::CONTEXT_TOO_LONG})
        }
        _ => json!({"code": error_code(&reply), "message": reply.to_string()}),
    };
    if at.is_empty() {
        value.as_object_mut()?.extend(words.as_object()?.clone());
    } else {
        *value.pointer_mut(at)? = words;
    }
    let mut lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.starts_with("data:"))
        .collect();
    let data = format!("data: {value}");
    lines.push(&data);
    Some((lines.join("\n").into_bytes(), reply.key_failure()))
}

async fn inspect_event(
    event: &[u8],
    state: &Arc<Mutex<ResponseStreamState>>,
    content_guardrail: &Arc<dyn crate::guardrail::ContentGuardrail>,
) {
    let Some(value) = event_data(&String::from_utf8_lossy(event)) else {
        return;
    };
    let kind = value.get("type").and_then(Value::as_str);
    // Log-only, like the translated path's `scan_stream_chunk` — a streamed reply is never
    // redacted or blocked in place (see `ContentGuardrail::scan_stream_chunk`'s docs).
    if kind == Some("response.output_text.delta")
        && let Some(delta) = value.get("delta").and_then(Value::as_str)
        && !delta.is_empty()
    {
        content_guardrail.scan_stream_chunk(delta).await;
    }
    let Some(outcome) = terminal_event_outcome(kind) else {
        return;
    };
    let details = value
        .get("response")
        .and_then(|response| response_usage(response.get("usage")));
    let mut state = state.lock().unwrap_or_else(|error| error.into_inner());
    state.details = details;
    state.finish_reason = Some(outcome_finish_reason(outcome));
    state.failure = outcome_failure(outcome);
}

fn terminal_event_outcome(kind: Option<&str>) -> Option<TerminalOutcome> {
    match kind {
        Some("response.completed") => Some(TerminalOutcome::Completed),
        Some("response.incomplete") => Some(TerminalOutcome::Incomplete),
        Some("response.failed") => Some(TerminalOutcome::Failed),
        _ => None,
    }
}

fn response_outcome(response: &Value) -> Option<TerminalOutcome> {
    match response.get("status").and_then(Value::as_str) {
        Some("completed") => Some(TerminalOutcome::Completed),
        Some("incomplete") => Some(TerminalOutcome::Incomplete),
        Some("failed") => Some(TerminalOutcome::Failed),
        _ => None,
    }
}

fn outcome_finish_reason(outcome: TerminalOutcome) -> String {
    match outcome {
        TerminalOutcome::Completed => "completed",
        TerminalOutcome::Incomplete => "incomplete",
        TerminalOutcome::Failed => "failed:response",
    }
    .into()
}

/// How a Responses call ended, as its usage row records it.
#[derive(Clone, Default)]
struct ResponseStreamState {
    details: Option<ResponseUsage>,
    finish_reason: Option<String>,
    /// Set when the stream broke off, or the provider ended it as `response.failed`.
    failure: Option<CallFailure>,
    /// The bytes sent, for a failed call's prompt estimate when no usage was reported.
    request_bytes: Option<usize>,
}

/// A response the provider itself reported as failed is a failed call; its usage, when
/// reported, is priced as usual.
fn outcome_failure(outcome: TerminalOutcome) -> Option<CallFailure> {
    matches!(outcome, TerminalOutcome::Failed).then_some(CallFailure::new("response_failed", None))
}

#[derive(Clone)]
struct ResponseUsage {
    usage: Usage,
    cached_tokens: Option<i64>,
    reasoning_tokens: Option<i64>,
}

fn response_usage(value: Option<&Value>) -> Option<ResponseUsage> {
    let value = value?;
    Some(ResponseUsage {
        usage: Usage {
            prompt_tokens: value.get("input_tokens").and_then(Value::as_i64),
            completion_tokens: value.get("output_tokens").and_then(Value::as_i64),
            total_tokens: value.get("total_tokens").and_then(Value::as_i64),
            prompt_tokens_details: None,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_creation: None,
        },
        cached_tokens: value
            .get("input_tokens_details")
            .and_then(|details| details.get("cached_tokens"))
            .and_then(Value::as_i64),
        reasoning_tokens: value
            .get("output_tokens_details")
            .and_then(|details| details.get("reasoning_tokens"))
            .and_then(Value::as_i64),
    })
}

struct ResponsesUsageGuard {
    ctx: LlmRouterCtx,
    routed: Option<(RoutedRequest, crate::resolver::ResolvedConfig)>,
    started: Instant,
    state: Arc<Mutex<ResponseStreamState>>,
}

impl Drop for ResponsesUsageGuard {
    fn drop(&mut self) {
        let Some((routed, attempt)) = self.routed.take() else {
            return;
        };
        let state = self
            .state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone();
        log_response_usage(&self.ctx, routed, &attempt, self.started, true, state);
    }
}

struct AttemptGuard {
    ctx: LlmRouterCtx,
    record: Option<UsageRecord>,
    started: Instant,
}

impl AttemptGuard {
    fn new(
        ctx: &LlmRouterCtx,
        routed: &RoutedRequest,
        attempt: &crate::resolver::ResolvedConfig,
        started: Instant,
        streaming: bool,
        // What this attempt sends, so a failure with no reported usage can estimate its prompt.
        request_bytes: Option<usize>,
    ) -> Self {
        Self {
            ctx: ctx.clone(),
            started,
            record: Some(UsageRecord {
                owner_id: routed.owner_id.clone(),
                agent_id: routed.agent_id.clone(),
                operation_type: "direct_llm",
                provider: attempt.provider.clone(),
                model: attempt.model.clone(),
                usage: None,
                cached_tokens: None,
                reasoning_tokens: None,
                latency_ms: started.elapsed().as_millis() as i64,
                streaming,
                finish_reason: None,
                flow_id: routed.flow_id.clone(),
                attribution_source: routed.attribution_source,
                platform_paid: attempt.platform_paid,
                key_grant: attempt.key_grant.clone(),
                // Compressed once before any attempt (`compress_input`).
                compress_metadata: routed.compression.metadata.clone(),
                // /v1/responses does not share chat_core, so IP-2 never runs here (PRD §9).
                brevity_metadata: None,
                compact_tools_metadata: None,
                routing_metadata: routed.routing_metadata.clone(),
                compress_bytes: routed.compression.bytes,
                compact_tools_bytes: None,
                // Only ever written for a failed attempt (a success disarms the guard), where it
                // is the basis of the prompt estimate.
                request_bytes,
                failure: None,
                eval_attempt: routed.eval_attempt.clone(),
            }),
        }
    }

    /// The attempt failed at `stage`. `failure` is `None` when nothing reached the provider
    /// (the row is still written, as before, but is not a failed call).
    fn fail(
        &mut self,
        stage: &'static str,
        failure: Option<CallFailure>,
        error: &dyn std::fmt::Display,
    ) {
        if let Some(record) = &mut self.record {
            record.latency_ms = record.latency_ms.max(1);
            record.finish_reason = Some(format!("failed:{stage}"));
            record.failure = failure;
            tracing::warn!(stage, model = %record.model, error = %error, "Responses upstream attempt failed");
        }
    }

    fn fail_status(&mut self, status: u16) {
        if let Some(record) = &mut self.record {
            record.latency_ms = record.latency_ms.max(1);
            record.finish_reason = Some(format!("http:{status}"));
            record.failure = Some(CallFailure::new("status", Some(status)));
            tracing::warn!(status, model = %record.model, "Responses upstream attempt returned non-success status");
        }
    }

    fn disarm(&mut self) {
        self.record = None;
    }

    /// What this attempt sent, for the row written once it is known how the call ended.
    fn request_bytes(&self) -> Option<usize> {
        self.record.as_ref().and_then(|record| record.request_bytes)
    }
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if let Some(mut record) = self.record.take() {
            record.latency_ms = record
                .latency_ms
                .max(self.started.elapsed().as_millis() as i64);
            usage::spawn_log(
                self.ctx.db.clone(),
                self.ctx.pricing.clone(),
                self.ctx.ledger.clone(),
                record,
            );
        }
    }
}

fn log_response_usage(
    ctx: &LlmRouterCtx,
    routed: RoutedRequest,
    attempt: &crate::resolver::ResolvedConfig,
    started: Instant,
    streaming: bool,
    end: ResponseStreamState,
) {
    let ResponseStreamState {
        details,
        finish_reason,
        failure,
        request_bytes,
    } = end;
    let cached_tokens = details.as_ref().and_then(|details| details.cached_tokens);
    let reasoning_tokens = details
        .as_ref()
        .and_then(|details| details.reasoning_tokens);
    usage::spawn_log(
        ctx.db.clone(),
        ctx.pricing.clone(),
        ctx.ledger.clone(),
        UsageRecord {
            owner_id: routed.owner_id,
            agent_id: routed.agent_id,
            operation_type: "direct_llm",
            provider: attempt.provider.clone(),
            model: attempt.model.clone(),
            usage: details.map(|details| details.usage),
            cached_tokens,
            reasoning_tokens,
            latency_ms: started.elapsed().as_millis() as i64,
            streaming,
            finish_reason,
            flow_id: routed.flow_id,
            attribution_source: routed.attribution_source,
            platform_paid: attempt.platform_paid,
            key_grant: attempt.key_grant.clone(),
            compress_metadata: routed.compression.metadata,
            brevity_metadata: None,
            compact_tools_metadata: None,
            routing_metadata: routed.routing_metadata,
            compress_bytes: routed.compression.bytes,
            // Compact tools runs in chat_core only.
            compact_tools_bytes: None,
            // Only a failed call carries it (its prompt estimate); a success keeps the savings
            // ledger's fixed divisor, as before.
            request_bytes: failure.and(request_bytes),
            failure,
            eval_attempt: routed.eval_attempt,
        },
    );
}

/// The latest user message's text for routing, with coding-harness wrappers removed the
/// same way the chat surface does (`routing::latest_user_query`, NAS-1257).
fn latest_user_text(input: Option<&Value>) -> Option<String> {
    let text = input
        .and_then(Value::as_array)?
        .iter()
        .rev()
        .find(|item| item.get("role").and_then(Value::as_str) == Some("user"))
        .and_then(|item| item.get("content"))
        .and_then(content_text)?;
    crate::routing::strip_harness_wrappers(&text)
}

/// Number of top-level user turns so far in a Responses-API `input` array — the
/// `routing::user_turn_ordinal` equivalent for this wire format. Used only for a
/// coding-agent integration's `conv_id` anchor (see `RequestSignals::turn_ordinal`).
fn user_turn_ordinal(input: Option<&Value>) -> usize {
    input
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.get("role").and_then(Value::as_str) == Some("user"))
                .count()
        })
        .unwrap_or(0)
}

/// Whether the `input` array's last item is a tool result — the `routing::is_tool_continuation`
/// equivalent for the Responses API, whose tool results are top-level `function_call_output`
/// (or `custom_tool_call_output`) items rather than a `{role: "tool"}` message.
fn is_tool_continuation(input: Option<&Value>) -> bool {
    input
        .and_then(Value::as_array)
        .and_then(|items| items.last())
        .and_then(|item| item.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t == "function_call_output" || t == "custom_tool_call_output")
}

fn content_text(content: &Value) -> Option<String> {
    if let Some(text) = content.as_str() {
        return Some(text.to_string());
    }
    let text = content
        .as_array()?
        .iter()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then_some(text)
}

fn error_code(error: &GatewayError) -> &'static str {
    match error {
        GatewayError::MissingAuthHeader
        | GatewayError::TokenExpired
        | GatewayError::InvalidToken(_)
        | GatewayError::MissingAgentId
        | GatewayError::TokenRevoked => "invalid_api_key",
        GatewayError::Forbidden(_) => "permission_denied",
        GatewayError::BadRequest(_) => "invalid_request_error",
        GatewayError::NoRegistryEntry(_)
        | GatewayError::SecretNotFound(_)
        | GatewayError::SecretUnreadable(_)
        | GatewayError::NoApiKey { .. }
        | GatewayError::NoSharedUserConfig
        | GatewayError::KeyRejected(_) => "routing_configuration_error",
        GatewayError::GrantRefused(refusal) => refusal.code,
        GatewayError::NotAvailableOnGrantedKey(_) => crate::error::NOT_AVAILABLE_ON_GRANTED_KEY,
        GatewayError::OwnerAllowanceSpent { .. } => "allowance_exhausted",
        GatewayError::GrantedProvider {
            key_failure: Some(failure),
            ..
        } => crate::error::key_failure_code(*failure),
        GatewayError::GrantedProvider { status, .. }
            if *status == StatusCode::TOO_MANY_REQUESTS =>
        {
            "rate_limit_exceeded"
        }
        GatewayError::Upstream(_)
        | GatewayError::UpstreamTimeout(_)
        | GatewayError::GrantedProvider { .. } => "upstream_error",
        GatewayError::Provider { status, .. } if *status == StatusCode::TOO_MANY_REQUESTS => {
            "rate_limit_exceeded"
        }
        GatewayError::Provider { .. } => "invalid_request_error",
        GatewayError::PayloadTooLarge { .. } => "request_too_large",
        GatewayError::StorageUnavailable
        | GatewayError::Busy
        | GatewayError::JwtSecretNotConfigured => "service_unavailable",
        GatewayError::Internal(_) => "internal_error",
    }
}

/// `on` is set only by a key grant's refusal ([`GatewayError::GrantRefused`]): whose grant it is.
fn responses_error(
    status: StatusCode,
    message: String,
    code: &'static str,
    on: Option<&'static str>,
) -> Response {
    let mut body = json!({
        "error": {
            "message": message,
            "type": if status == StatusCode::UNAUTHORIZED {
                "authentication_error"
            } else if status.is_server_error() {
                "server_error"
            } else {
                "invalid_request_error"
            },
            "param": Value::Null,
            "code": code,
        }
    });
    if let Some(on) = on {
        body["error"]["on"] = json!(on);
    }
    (status, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use jsonwebtoken::Algorithm;
    use sqlx::PgPool;
    use std::time::Duration;
    use uuid::Uuid;

    use crate::config::GatewayConfig;
    use crate::resolver::{AgentConfigResult, ConfigCache, LLMConfig};

    const AGENT: &str = "11111111-1111-1111-1111-111111111111";
    const OWNER: &str = "22222222-2222-2222-2222-222222222222";
    const SECRET: &str = "responses-secret";

    struct Store {
        provider: &'static str,
        fallback_models: Vec<String>,
        tier1_model: Option<&'static str>,
    }

    struct NoTiers;

    #[async_trait]
    impl crate::routing::TierRegistry for NoTiers {
        async fn model_for(&self, _: &str, _: crate::routing::Tier, _: bool) -> Option<String> {
            None
        }
    }

    impl Store {
        fn new(provider: &'static str) -> Self {
            Self {
                provider,
                fallback_models: Vec::new(),
                tier1_model: None,
            }
        }

        fn tiered(provider: &'static str, tier1_model: &'static str) -> Self {
            Self {
                tier1_model: Some(tier1_model),
                ..Self::new(provider)
            }
        }
    }

    #[async_trait]
    impl RegistryStore for Store {
        async fn fetch_llm_config(
            &self,
            _: Uuid,
        ) -> Result<Option<AgentConfigResult>, sqlx::Error> {
            Ok(Some(AgentConfigResult {
                compress_enabled: false,
                config: Some(LLMConfig {
                    provider: self.provider.into(),
                    model: Some("resolved-model".into()),
                    fallback_models: self.fallback_models.clone(),
                    temperature: Some(0.2),
                    max_tokens: Some(4096),
                    api_key_secret_name: None,
                    pinned: false,
                    pinned_model: None,
                    tier1_model: self.tier1_model.map(str::to_string),
                    tier2_model: None,
                    tier3_model: None,
                    embedding_provider: None,
                    embedding_model: None,
                    embedding_api_key_secret_name: None,
                    embedding_model_override: false,
                }),
                agent_pinned_model: None,
                is_coding_agent: true,
                coding_integration: None,
                is_discovered_agent: false,
            }))
        }

        async fn fetch_live_flow(
            &self,
            _: &str,
            _: Uuid,
            _: i64,
        ) -> Result<Option<crate::routing::attribution::LiveFlow>, sqlx::Error> {
            Ok(None)
        }

        async fn fetch_agent_owner(&self, _: Uuid) -> Result<Option<Uuid>, sqlx::Error> {
            Ok(Uuid::parse_str(OWNER).ok())
        }

        async fn fetch_user_secret(&self, _: Uuid, _: &str) -> Result<Option<String>, sqlx::Error> {
            Ok(None)
        }

        async fn fetch_custom_provider(
            &self,
            _: &str,
            _: Option<Uuid>,
        ) -> Result<Option<crate::resolver::CustomProvider>, sqlx::Error> {
            Ok(None)
        }
        async fn fetch_org_embedding_default(
            &self,
        ) -> Result<Option<crate::resolver::OrgEmbeddingDefault>, sqlx::Error> {
            Ok(None)
        }
    }

    fn ctx(base: String) -> LlmRouterCtx {
        let provider_base = base.clone();
        LlmRouterCtx {
            db: PgPool::connect_lazy("postgres://u:p@127.0.0.1:5999/none").unwrap(),
            http: reqwest::Client::new(),
            cfg: Arc::new(GatewayConfig {
                agent_jwt_secret: SECRET.into(),
                openai_api_base: base,
                anthropic_api_base: provider_base.clone(),
                gemini_api_base: provider_base,
                platform_openai_api_key: "upstream-key".into(),
                platform_anthropic_api_key: "anthropic-key".into(),
                platform_gemini_api_key: "gemini-key".into(),
                ..Default::default()
            }),
            cache: Arc::new(ConfigCache::new(Duration::from_secs(30))),
            router_cache: Arc::new(crate::routing::NoopCache),
            tier_registry: Arc::new(NoTiers),
            cell_store: Arc::new(crate::routing::InMemoryCellStore::new()),
            salience_gate: Arc::new(crate::routing::salience::AllowAllGate),
            classifier: Arc::new(crate::routing::RegexClassifier),
            pricing: Arc::new(nasiko_pricing::PricingEngine::new(
                PgPool::connect_lazy("postgres://u:p@127.0.0.1:5999/none").unwrap(),
            )),
            price_gate: Arc::new(crate::routing::price_gate::PriceGate::off()),
            refused_picks: Arc::default(),
            body_permits: crate::handlers::auth_layer::body_permit_pool(256 * 1024 * 1024),
            attachment_store: Arc::new(crate::attachments::NoAttachmentStore),
            attachment_cache: Arc::new(crate::attachments::AttachmentCache::new(
                1024 * 1024,
                crate::attachments::ATTACHMENT_CACHE_TTL,
            )),
            marker_signer: None,
            ledger: Arc::new(nasiko_pricing::NoUsageLedger),
            payer: Arc::new(crate::payer::CallerPays),
            key_grants: Arc::new(crate::grants::NoKeyGrants),
            turn_recorder: Arc::new(crate::turns::NoTurnRecorder),
            content_guardrail: Arc::new(crate::guardrail::NoGuardrail),
        }
    }

    fn headers() -> HeaderMap {
        let token =
            crate::auth::mint_agent_token(AGENT, OWNER, SECRET, 3600, Algorithm::HS256).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert("authorization", format!("Bearer {token}").parse().unwrap());
        headers
    }

    async fn body(response: Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    #[tokio::test]
    async fn auth_is_required_before_upstream() {
        let ctx = ctx("http://unused".into());
        let request = axum::http::Request::post("/v1/responses")
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let response = tower::ServiceExt::oneshot(crate::router(ctx), request)
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["error"]["code"], "invalid_api_key");
    }

    #[tokio::test]
    async fn internal_error_details_are_not_exposed() {
        let response =
            gateway_error_response(GatewayError::Internal("database password leaked".into()));
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["error"]["message"], "Internal server error");
        assert_eq!(value["error"]["type"], "server_error");
        assert_eq!(value["error"]["code"], "internal_error");
    }

    #[tokio::test]
    async fn a_grant_refusal_is_a_403_with_code_and_on_and_is_marked() {
        let response =
            gateway_error_response(GatewayError::GrantRefused(crate::grants::GrantRefusal {
                code: "key_paused",
                on: "caller",
                message: "your access is paused".into(),
            }));
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            response
                .extensions()
                .get::<crate::error::GrantRefusedMark>(),
            Some(&crate::error::GrantRefusedMark {
                code: "key_paused",
                on: "caller"
            })
        );
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["error"]["code"], "key_paused");
        assert_eq!(value["error"]["on"], "caller");
        assert_eq!(value["error"]["message"], "your access is paused");

        // No other error carries `on`.
        let other = gateway_error_response(GatewayError::Forbidden("no flow".into()));
        assert!(
            other
                .extensions()
                .get::<crate::error::GrantRefusedMark>()
                .is_none()
        );
        let value: Value = serde_json::from_slice(&body(other).await).unwrap();
        assert!(value["error"].get("on").is_none(), "{value}");
    }

    #[tokio::test]
    async fn a_spent_allowance_is_a_429_allowance_exhausted() {
        let response = gateway_error_response(GatewayError::OwnerAllowanceSpent {
            retry_after_secs: 120,
        });
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "120");
        assert_eq!(
            response.extensions().get::<crate::error::AllowanceSpent>(),
            Some(&crate::error::AllowanceSpent {
                retry_after_secs: 120
            })
        );
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["error"]["code"], "allowance_exhausted");
        assert_eq!(value["error"]["type"], "invalid_request_error");
        assert!(
            value["error"]["message"]
                .as_str()
                .is_some_and(|m| { m.starts_with("Today's free model calls are used up.") })
        );
    }

    #[tokio::test]
    async fn nonstream_overrides_model_key_and_params_and_preserves_unknown_fields() {
        let mut server = mockito::Server::new_async().await;
        let request = server
            .mock("POST", "/responses")
            .match_header("authorization", "Bearer upstream-key")
            .match_body(mockito::Matcher::PartialJson(json!({
                "model": "resolved-model",
                "temperature": 0.2,
                "max_output_tokens": 4096,
                "instructions": "keep",
                "reasoning": {"effort":"high"},
                "input": [{"role":"user","content":[{"type":"input_text","text":"hello"}]}],
                "tools": [{"type":"custom","name":"apply_patch","format":{"type":"grammar","syntax":"lark","definition":"start: /.+/"}}],
                "include": ["reasoning.encrypted_content"],
                "text": {"verbosity":"low"},
                "store": false,
                "custom": {"kept":true}
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_header("x-request-id", "request-1")
            .with_header("x-oai-request-id", "oai-request-1")
            .with_header("cf-ray", "ray-1")
            .with_header("x-codex-primary-model", "primary-model")
            .with_header("x-codex-secondary-region", "secondary-region")
            .with_header("openai-model", "resolved-model")
            .with_header("x-ratelimit-remaining-requests", "9")
            .with_body(
                json!({
                    "id":"resp_1", "status":"completed", "output":[],
                    "usage":{"input_tokens":3,"output_tokens":2,"total_tokens":5,
                        "input_tokens_details":{"cached_tokens":1},
                        "output_tokens_details":{"reasoning_tokens":1}}
                })
                .to_string(),
            )
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()), &Store::new("openai"), &headers(),
            json!({
                "model":"requested", "instructions":"keep",
                "input":[{"role":"user","content":[{"type":"input_text","text":"hello"}]}],
                "tools":[{"type":"custom","name":"apply_patch","format":{"type":"grammar","syntax":"lark","definition":"start: /.+/"}}],
                "reasoning":{"effort":"high"}, "include":["reasoning.encrypted_content"],
                "text":{"verbosity":"low"}, "store":false, "custom":{"kept":true}
            }),
        ).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-request-id"], "request-1");
        assert_eq!(response.headers()["x-oai-request-id"], "oai-request-1");
        assert_eq!(response.headers()["cf-ray"], "ray-1");
        assert_eq!(response.headers()["x-codex-primary-model"], "primary-model");
        assert_eq!(
            response.headers()["x-codex-secondary-region"],
            "secondary-region"
        );
        assert_eq!(response.headers()["openai-model"], "resolved-model");
        assert_eq!(response.headers()["x-ratelimit-remaining-requests"], "9");
        assert!(!response.headers().contains_key(TRANSLATION_HEADER));
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["id"], "resp_1");
        request.assert_async().await;
    }

    #[tokio::test]
    async fn streaming_bytes_and_completed_usage_event_pass_through() {
        let mut server = mockito::Server::new_async().await;
        let sse = concat!(
            "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"hi\"}\n\n",
            "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"usage\":{\"input_tokens\":2,\"output_tokens\":1,\"total_tokens\":3,\"input_tokens_details\":{\"cached_tokens\":1},\"output_tokens_details\":{\"reasoning_tokens\":1}}}}\n\n"
        );
        let request = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"stream":true,"model":"resolved-model"}),
            ))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_header("x-codex-turn-state", "turn-state-1")
            .with_body(sse)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("openai"),
            &headers(),
            json!({"model":"requested","stream":true,"input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[CONTENT_TYPE], "text/event-stream");
        assert_eq!(response.headers()["x-codex-turn-state"], "turn-state-1");
        assert!(!response.headers().contains_key(TRANSLATION_HEADER));
        assert_eq!(body(response).await, sse.as_bytes());
        request.assert_async().await;
    }

    #[tokio::test]
    async fn anthropic_text_and_custom_tool_calls_render_as_responses() {
        let mut server = mockito::Server::new_async().await;
        let request = server.mock("POST", "/messages")
            .match_header("x-api-key", "anthropic-key")
            .match_body(mockito::Matcher::PartialJson(json!({
                "model":"resolved-model",
                "system":[{"type":"text","text":"be useful","cache_control":{"type":"ephemeral"}}],
                "messages":[{"role":"user","content":[{"type":"text","text":"edit","cache_control":{"type":"ephemeral"}}]}],
                "tools":[{"name":"apply_patch","input_schema":{"type":"object","properties":{"input":{"type":"string"}},"required":["input"],"additionalProperties":false}}]
            })))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({
                "id":"msg_1","type":"message","role":"assistant",
                "content":[{"type":"text","text":"Applying."},{"type":"tool_use","id":"call_keep","name":"apply_patch","input":{"input":"*** Begin Patch"}}],
                "stop_reason":"tool_use","usage":{"input_tokens":8,"output_tokens":4}
            }).to_string()).create_async().await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("anthropic"),
            &headers(),
            json!({
                "instructions":"be useful","input":[{"role":"user","content":"edit"}],
                "tools":[{"type":"custom","name":"apply_patch","description":"patch files"}]
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[TRANSLATION_HEADER], "lossy");
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["status"], "completed");
        assert_eq!(value["output"][0]["content"][0]["text"], "Applying.");
        assert_eq!(value["output"][1]["type"], "custom_tool_call");
        assert_eq!(value["output"][1]["call_id"], "call_keep");
        assert_eq!(value["output"][1]["input"], "*** Begin Patch");
        assert_eq!(value["usage"]["total_tokens"], 12);
        request.assert_async().await;
    }

    #[tokio::test]
    async fn gemini_text_and_function_calls_render_as_responses() {
        let mut server = mockito::Server::new_async().await;
        let request = server.mock("POST", "/models/resolved-model:generateContent")
            .match_header("x-goog-api-key", "gemini-key")
            .match_body(mockito::Matcher::PartialJson(json!({
                "contents":[{"role":"user","parts":[{"text":"weather"}]}],
                "tools":[{"functionDeclarations":[{"name":"weather","parametersJsonSchema":{"type":"object"}}]}]
            })))
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({
                "responseId":"gem_1","candidates":[{"content":{"role":"model","parts":[{"text":"Checking."},{"functionCall":{"name":"weather","args":{"city":"Paris"}}}]},"finishReason":"STOP"}],
                "usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":2,"totalTokenCount":5}
            }).to_string()).create_async().await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("gemini"),
            &headers(),
            json!({
                "input":[{"role":"user","content":"weather"}],
                "tools":[{"type":"function","name":"weather","parameters":{"type":"object"}}]
            }),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[TRANSLATION_HEADER], "lossy");
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["output"][0]["content"][0]["text"], "Checking.");
        assert_eq!(value["output"][1]["type"], "function_call");
        assert_eq!(value["output"][1]["name"], "weather");
        assert_eq!(value["model"], "resolved-model");
        request.assert_async().await;
    }

    #[tokio::test]
    async fn provider_blocking_reasons_render_failed_without_calls() {
        for (provider, path, provider_body) in [
            (
                "anthropic",
                "/messages",
                json!({
                    "id":"m","content":[{"type":"tool_use","id":"c","name":"f","input":{}}],
                    "stop_reason":"refusal","usage":{"input_tokens":1,"output_tokens":1}
                }),
            ),
            (
                "gemini",
                "/models/resolved-model:generateContent",
                json!({
                    "candidates":[{"content":{"parts":[{"functionCall":{"name":"f","args":{}}}]},"finishReason":"SAFETY"}],
                    "usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":1,"totalTokenCount":2}
                }),
            ),
        ] {
            let mut server = mockito::Server::new_async().await;
            server
                .mock("POST", path)
                .with_status(200)
                .with_header("content-type", "application/json")
                .with_body(provider_body.to_string())
                .create_async()
                .await;
            let response = responses_core(
                &ctx(server.url()),
                &Store::new(provider),
                &headers(),
                json!({"input":"hi","tools":[{"type":"function","name":"f"}]}),
            )
            .await
            .unwrap();
            let value: Value = serde_json::from_slice(&body(response).await).unwrap();
            assert_eq!(value["status"], "failed", "{provider}: {value}");
            assert_eq!(value["error"]["code"], "content_filter");
            assert!(value["output"].as_array().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn translated_stream_has_terminal_response_event_and_no_done_sentinel() {
        let mut server = mockito::Server::new_async().await;
        let upstream = concat!(
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_s\",\"usage\":{\"input_tokens\":2}}}\n\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        server
            .mock("POST", "/messages")
            .match_body(mockito::Matcher::PartialJson(json!({"stream":true})))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(upstream)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("anthropic"),
            &headers(),
            json!({"stream":true,"input":[{"role":"user","content":"hi"}]}),
        )
        .await
        .unwrap();
        assert_eq!(response.headers()[TRANSLATION_HEADER], "lossy");
        let body = String::from_utf8(body(response).await).unwrap();
        assert!(body.contains("event: response.created"));
        assert!(body.contains("event: response.output_text.delta"));
        assert!(body.contains("event: response.completed"));
        assert!(body.contains("\"total_tokens\":3"));
        assert!(!body.contains("[DONE]"));
    }

    #[tokio::test]
    async fn translated_max_tokens_is_incomplete_nonstream_and_stream() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/messages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id":"m1","content":[{"type":"text","text":"partial"}],
                    "stop_reason":"max_tokens","usage":{"input_tokens":2,"output_tokens":3}
                })
                .to_string(),
            )
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("anthropic"),
            &headers(),
            json!({"input":"hi","stream":false}),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["status"], "incomplete");
        assert_eq!(value["incomplete_details"]["reason"], "max_output_tokens");

        server.reset();
        server
            .mock("POST", "/messages")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(concat!(
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m2\",\"usage\":{\"input_tokens\":2}}}\n\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"partial\"}}\n\n",
                "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":3}}\n\n",
                "data: {\"type\":\"message_stop\"}\n\n"
            ))
            .create_async().await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("anthropic"),
            &headers(),
            json!({"input":"hi","stream":true}),
        )
        .await
        .unwrap();
        let stream = String::from_utf8(body(response).await).unwrap();
        assert_eq!(stream.matches("event: response.incomplete").count(), 1);
        assert!(!stream.contains("event: response.completed"));
        assert!(stream.contains("\"reason\":\"max_output_tokens\""));
    }

    #[tokio::test]
    async fn malformed_or_premature_translated_stream_fails_exactly_once() {
        for (provider, path, payload) in [
            ("anthropic", "/messages", "data: {not-json}\n\n"),
            (
                "anthropic",
                "/messages",
                "data: {\"type\":\"message_start\",\"message\":{\"id\":\"m\"}}\n\n",
            ),
            (
                "gemini",
                "/models/resolved-model:streamGenerateContent?alt=sse",
                "data: {\"error\":{\"code\":503,\"message\":\"down\"}}\n\n",
            ),
        ] {
            let mut server = mockito::Server::new_async().await;
            server
                .mock("POST", path)
                .with_status(200)
                .with_header("content-type", "text/event-stream")
                .with_body(payload)
                .create_async()
                .await;
            let response = responses_core(
                &ctx(server.url()),
                &Store::new(provider),
                &headers(),
                json!({"input":"hi","stream":true}),
            )
            .await
            .unwrap();
            let stream = String::from_utf8(body(response).await).unwrap();
            assert_eq!(
                stream.matches("event: response.failed").count(),
                1,
                "{stream}"
            );
            assert!(!stream.contains("event: response.completed"), "{stream}");
        }
    }

    #[tokio::test]
    async fn malformed_translated_tool_call_returns_failed_response() {
        let mut server = mockito::Server::new_async().await;
        server.mock("POST", "/models/resolved-model:generateContent")
            .with_status(200).with_header("content-type", "application/json")
            .with_body(json!({
                "candidates":[{"content":{"parts":[{"functionCall":{"name":"custom","args":{"wrong":true}}}]},"finishReason":"STOP"}]
            }).to_string()).create_async().await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("gemini"),
            &headers(),
            json!({"input":"hi","tools":[{"type":"custom","name":"custom"}]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["status"], "failed");
        assert_eq!(value["error"]["code"], "invalid_tool_call");
        assert!(value["output"].as_array().unwrap().is_empty());
    }

    #[tokio::test]
    async fn unsupported_provider_configuration_is_terminal_internal_error() {
        let context = ctx("http://unused".into());
        let attempt = crate::resolver::ResolvedConfig {
            agent_id: String::new(),
            provider: "unsupported".into(),
            model: "model".into(),
            litellm_model: "unsupported/model".into(),
            api_key: "key".into(),
            fallback_models: vec![],
            temperature: None,
            max_tokens: None,
            has_llm_config: true,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: false,
            custom_endpoint: None,
            is_coding_agent: false,
            coding_integration: None,
            is_discovered_agent: false,
            compress_enabled: false,
            key_grant: None,
        };
        let routed = RoutedRequest {
            agent_id: AGENT.into(),
            owner_id: OWNER.into(),
            resolved: attempt.clone(),
            flow_id: None,
            attribution_source: None,
            compression: crate::compress::Ledger::default(),
            router_pick: None,
            routing_metadata: None,
            sticky_conv_id: None,
            eval_attempt: None,
        };
        let parsed = parse_request(&json!({"input":"hi"})).unwrap();
        let result = translated_attempt(&context, &routed, &attempt, &parsed, Instant::now()).await;
        assert!(matches!(
            result,
            Err(TranslatedAttemptError::Configuration(
                GatewayError::Internal(_)
            ))
        ));
    }

    #[tokio::test]
    async fn native_upstream_errors_are_passed_through() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/responses")
            .with_status(429)
            .with_header("content-type", "application/json")
            .with_header("retry-after", "3")
            .with_header("x-request-id", "request-error")
            .with_header("x-oai-request-id", "oai-request-error")
            .with_header("cf-ray", "ray-error")
            .with_header("x-codex-primary-error", "primary-error")
            .with_header("x-codex-secondary-error", "secondary-error")
            .with_header("x-codex-turn-state", "next-state")
            .with_header("x-ratelimit-reset-requests", "10ms")
            .with_body(r#"{"error":{"code":"rate_limit_exceeded","message":"slow down"}}"#)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("openai"),
            &headers(),
            json!({"model":"requested","input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(response.headers()["retry-after"], "3");
        assert_eq!(response.headers()["x-request-id"], "request-error");
        assert_eq!(response.headers()["x-oai-request-id"], "oai-request-error");
        assert_eq!(response.headers()["cf-ray"], "ray-error");
        assert_eq!(response.headers()["x-codex-primary-error"], "primary-error");
        assert_eq!(
            response.headers()["x-codex-secondary-error"],
            "secondary-error"
        );
        assert_eq!(response.headers()["x-codex-turn-state"], "next-state");
        assert_eq!(response.headers()["x-ratelimit-reset-requests"], "10ms");
        assert!(
            String::from_utf8(body(response).await)
                .unwrap()
                .contains("rate_limit_exceeded")
        );
    }

    #[tokio::test]
    async fn request_headers_use_a_strict_codex_allowlist() {
        let mut server = mockito::Server::new_async().await;
        let request = server
            .mock("POST", "/responses")
            .match_header("authorization", "Bearer upstream-key")
            .match_header("x-codex-turn-state", "turn-state")
            .match_header("x-codex-turn-metadata", "turn-metadata")
            .match_header("x-codex-installation-id", "installation")
            .match_header("session-id", "session")
            .match_header("thread-id", "thread")
            .match_header("x-client-request-id", "thread")
            .match_header("openai-project", mockito::Matcher::Missing)
            .match_header("x-api-key", mockito::Matcher::Missing)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"resp_headers","usage":{}}"#)
            .create_async()
            .await;
        let mut inbound = headers();
        inbound.insert("x-codex-turn-state", "turn-state".parse().unwrap());
        inbound.insert("x-codex-turn-metadata", "turn-metadata".parse().unwrap());
        inbound.insert("x-codex-installation-id", "installation".parse().unwrap());
        inbound.insert("session-id", "session".parse().unwrap());
        inbound.insert("thread-id", "thread".parse().unwrap());
        inbound.insert("x-client-request-id", "thread".parse().unwrap());
        inbound.insert("openai-project", "unsafe-project".parse().unwrap());
        inbound.insert("x-api-key", "unsafe-key".parse().unwrap());
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("openai"),
            &inbound,
            json!({"model":"requested","input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        request.assert_async().await;
    }

    #[tokio::test]
    async fn same_provider_and_cross_provider_fallbacks_are_supported() {
        let mut server = mockito::Server::new_async().await;
        let primary = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"resolved-model"}),
            ))
            .with_status(503)
            .with_body("unavailable")
            .create_async()
            .await;
        let fallback = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"gpt-fallback"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"resp_fallback","usage":{}}"#)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store {
                provider: "openai",
                fallback_models: vec!["openai/gpt-fallback".into()],
                tier1_model: None,
            },
            &headers(),
            json!({"model":"requested","input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        primary.assert_async().await;
        fallback.assert_async().await;

        let anthropic = server
            .mock("POST", "/messages")
            .match_body(mockito::Matcher::PartialJson(json!({
                "model":"claude-opus-4",
                "messages":[{"role":"user","content":[{"type":"text","text":"hello","cache_control":{"type":"ephemeral"}}]}]
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id":"msg_fallback","type":"message","role":"assistant",
                    "content":[{"type":"text","text":"from claude"}],
                    "stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":2}
                })
                .to_string(),
            )
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store {
                provider: "openai",
                fallback_models: vec!["anthropic/claude-opus-4".into()],
                tier1_model: None,
            },
            &headers(),
            json!({"model":"requested","input":[{"role":"user","content":"hello"}]}),
        )
        .await
        .unwrap();
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["model"], "claude-opus-4");
        assert_eq!(value["output"][0]["content"][0]["text"], "from claude");
        anthropic.assert_async().await;
    }

    #[tokio::test]
    async fn a_missing_tier_model_falls_back_to_the_configured_model_and_drops_the_sticky_choice() {
        let mut server = mockito::Server::new_async().await;
        for model in ["gpt-5.5", "gpt-5.4", "gpt-4o-mini"] {
            server
                .mock("POST", "/responses")
                .match_body(mockito::Matcher::PartialJson(json!({ "model": model })))
                .with_status(404)
                .with_header("content-type", "application/json")
                .with_body(
                    r#"{"error":{"message":"The model does not exist","code":"model_not_found"}}"#,
                )
                .create_async()
                .await;
        }
        let configured = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"resolved-model"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"resp_configured","usage":{}}"#)
            .expect(1)
            .create_async()
            .await;
        let mut context = ctx(server.url());
        context.tier_registry = Arc::new(crate::routing::registry::test_support::StubRegistry);
        let log = Arc::new(crate::routing::cache::test_support::ForgetLog::default());
        context.router_cache = log.clone();
        let response = responses_core(
            &context,
            &Store::tiered("openai", "gpt-5.5"),
            &headers(),
            json!({"model":"requested","input":[{"role":"user","content":"write a function that reverses a string"}]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        configured.assert_async().await;
        assert_eq!(log.forgotten.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_missing_translated_tier_model_falls_back_to_the_configured_model() {
        let mut server = mockito::Server::new_async().await;
        for model in ["claude-opus-4-8", "claude-sonnet-4-6", "claude-haiku-4-5"] {
            server
                .mock("POST", "/messages")
                .match_body(mockito::Matcher::PartialJson(json!({ "model": model })))
                .with_status(404)
                .with_header("content-type", "application/json")
                .with_body(r#"{"type":"error","error":{"type":"not_found_error","message":"model: not found"}}"#)
                .create_async()
                .await;
        }
        let configured = server
            .mock("POST", "/messages")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"resolved-model"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id":"msg_configured","type":"message","role":"assistant",
                    "content":[{"type":"text","text":"ok"}],
                    "stop_reason":"end_turn","usage":{"input_tokens":2,"output_tokens":2}
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let mut context = ctx(server.url());
        context.tier_registry = Arc::new(crate::routing::registry::test_support::StubRegistry);
        let log = Arc::new(crate::routing::cache::test_support::ForgetLog::default());
        context.router_cache = log.clone();
        let response = responses_core(
            &context,
            &Store::tiered("anthropic", "claude-opus-4-8"),
            &headers(),
            json!({"model":"requested","input":[{"role":"user","content":"write a function that reverses a string"}]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        configured.assert_async().await;
        assert_eq!(log.forgotten.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn fallback_retries_429_but_not_400() {
        let mut server = mockito::Server::new_async().await;
        let bad_request = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"resolved-model"}),
            ))
            .with_status(400)
            .with_body("bad request")
            .create_async()
            .await;
        let unused_fallback = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"gpt-fallback"}),
            ))
            .expect(0)
            .with_status(200)
            .create_async()
            .await;
        let store = Store {
            provider: "openai",
            fallback_models: vec!["openai/gpt-fallback".into()],
            tier1_model: None,
        };
        let response = responses_core(
            &ctx(server.url()),
            &store,
            &headers(),
            json!({"model":"requested","input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(!response.headers().contains_key(TRANSLATION_HEADER));
        bad_request.assert_async().await;
        unused_fallback.assert_async().await;

        server.reset();
        let rate_limited = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"resolved-model"}),
            ))
            .with_status(429)
            .with_body("slow down")
            .create_async()
            .await;
        let fallback = server
            .mock("POST", "/responses")
            .match_body(mockito::Matcher::PartialJson(
                json!({"model":"gpt-fallback"}),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"id":"resp_fallback","usage":{}}"#)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &store,
            &headers(),
            json!({"model":"requested","input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        rate_limited.assert_async().await;
        fallback.assert_async().await;
    }

    #[tokio::test]
    async fn translated_provider_400_is_responses_shaped_and_does_not_fallback() {
        let mut server = mockito::Server::new_async().await;
        let rejected = server
            .mock("POST", "/messages")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(r#"{"type":"error","error":{"message":"bad tool schema"}}"#)
            .expect(1)
            .create_async()
            .await;
        let fallback = server
            .mock("POST", "/models/gemini-fallback:generateContent")
            .with_status(200)
            .expect(0)
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store {
                provider: "anthropic",
                fallback_models: vec!["gemini/gemini-fallback".into()],
                tier1_model: None,
            },
            &headers(),
            json!({"input":"hello"}),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(response.headers()[TRANSLATION_HEADER], "lossy");
        let value: Value = serde_json::from_slice(&body(response).await).unwrap();
        assert_eq!(value["error"]["type"], "invalid_request_error");
        assert_eq!(value["error"]["code"], "invalid_request_error");
        rejected.assert_async().await;
        fallback.assert_async().await;
    }

    #[tokio::test]
    async fn huge_malformed_sse_event_is_passed_through() {
        let mut server = mockito::Server::new_async().await;
        let sse = format!(
            "data: {{\"unterminated\":\"{}\"",
            "x".repeat(MAX_INSPECTION_BYTES + 1)
        );
        server
            .mock("POST", "/responses")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse.clone())
            .create_async()
            .await;
        let response = responses_core(
            &ctx(server.url()),
            &Store::new("openai"),
            &headers(),
            json!({"model":"requested","stream":true,"input":[]}),
        )
        .await
        .unwrap();
        assert_eq!(body(response).await, sse.as_bytes());
    }

    #[tokio::test]
    async fn oversized_sse_event_is_skipped_and_later_completion_is_inspected() {
        let state = Arc::new(Mutex::new(ResponseStreamState::default()));
        let mut inspector =
            SseInspector::new(Arc::clone(&state), Arc::new(crate::guardrail::NoGuardrail));
        let oversized = format!("data: {}", "x".repeat(MAX_INSPECTION_BYTES + 1));
        for chunk in oversized.as_bytes().chunks(8191) {
            inspector.push(chunk).await;
            assert!(inspector.event.len() <= MAX_INSPECTION_BYTES);
            assert!(inspector.separator_tail.len() <= 3);
        }
        inspector.push(b"\r\n").await;
        inspector.push(b"\r").await;
        inspector.push(b"\n").await;
        inspector
            .push(
                b"data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":2,\"output_tokens\":1,\"total_tokens\":3}}}\n",
            )
            .await;
        inspector.push(b"\n").await;
        inspector.finish().await;

        let usage = state
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .details
            .clone()
            .expect("completion usage should be captured");
        assert_eq!(usage.usage.total_tokens, Some(3));
        assert_eq!(
            state
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .finish_reason
                .as_deref(),
            Some("completed")
        );
    }

    #[test]
    fn routing_query_drops_harness_reminders() {
        let input = json!([
            {"role": "user", "content": "first prompt"},
            {"role": "user", "content": [
                {"type": "input_text", "text": "<system-reminder>harness rules</system-reminder>"},
                {"type": "input_text", "text": "refactor this function"},
            ]},
        ]);
        assert_eq!(
            latest_user_text(Some(&input)).as_deref(),
            Some("refactor this function")
        );
        let only_reminder = json!([
            {"role": "user", "content": "<system-reminder>harness rules</system-reminder>"},
        ]);
        assert_eq!(latest_user_text(Some(&only_reminder)), None);
    }

    #[tokio::test]
    async fn inspector_accounts_for_all_terminal_outcomes() {
        for (event, expected) in [
            ("response.completed", "completed"),
            ("response.incomplete", "incomplete"),
            ("response.failed", "failed:response"),
        ] {
            let state = Arc::new(Mutex::new(ResponseStreamState::default()));
            let content_guardrail: Arc<dyn crate::guardrail::ContentGuardrail> =
                Arc::new(crate::guardrail::NoGuardrail);
            inspect_event(
                format!(
                    "data: {{\"type\":\"{event}\",\"response\":{{\"usage\":{{\"input_tokens\":2,\"output_tokens\":1,\"total_tokens\":3}}}}}}"
                )
                .as_bytes(),
                &state,
                &content_guardrail,
            )
            .await;
            let state = state.lock().unwrap_or_else(|error| error.into_inner());
            assert_eq!(state.finish_reason.as_deref(), Some(expected));
            assert_eq!(state.details.as_ref().unwrap().usage.total_tokens, Some(3));
        }
    }

    #[tokio::test]
    async fn attempt_guard_can_be_disarmed_without_a_database() {
        let context = ctx("http://unused".into());
        let routed = RoutedRequest {
            agent_id: AGENT.into(),
            owner_id: OWNER.into(),
            resolved: crate::resolver::ResolvedConfig {
                agent_id: String::new(),
                provider: "openai".into(),
                model: "model".into(),
                litellm_model: "openai/model".into(),
                api_key: "key".into(),
                fallback_models: vec![],
                temperature: None,
                max_tokens: None,
                has_llm_config: true,
                pinned_model: None,
                tier1_model: None,
                tier2_model: None,
                tier3_model: None,
                platform_paid: true,
                custom_endpoint: None,
                is_coding_agent: false,
                coding_integration: None,
                is_discovered_agent: false,
                compress_enabled: false,
                key_grant: None,
            },
            flow_id: None,
            attribution_source: None,
            compression: crate::compress::Ledger::default(),
            router_pick: None,
            routing_metadata: None,
            sticky_conv_id: None,
            eval_attempt: None,
        };
        let mut guard = AttemptGuard::new(
            &context,
            &routed,
            &routed.resolved,
            Instant::now(),
            false,
            Some(400),
        );
        let record = guard.record.as_ref().unwrap();
        assert_eq!(record.provider, "openai");
        assert_eq!(record.model, "model");
        assert!(record.platform_paid);
        assert!(record.finish_reason.is_none());
        assert!(record.failure.is_none(), "armed is not yet failed");
        guard.disarm();
        assert!(guard.record.is_none());
    }

    /// An attempt the provider answered with an error is a failed call; one never sent is not.
    #[tokio::test]
    async fn attempt_guard_marks_only_calls_that_reached_the_provider_as_failed() {
        let context = ctx("http://unused".into());
        let routed = RoutedRequest {
            agent_id: AGENT.into(),
            owner_id: OWNER.into(),
            resolved: crate::resolver::ResolvedConfig {
                agent_id: String::new(),
                provider: "openai".into(),
                model: "model".into(),
                litellm_model: "openai/model".into(),
                api_key: "key".into(),
                fallback_models: vec![],
                temperature: None,
                max_tokens: None,
                has_llm_config: true,
                pinned_model: None,
                tier1_model: None,
                tier2_model: None,
                tier3_model: None,
                platform_paid: true,
                custom_endpoint: None,
                is_coding_agent: false,
                coding_integration: None,
                is_discovered_agent: false,
                compress_enabled: false,
                key_grant: None,
            },
            flow_id: None,
            attribution_source: None,
            compression: crate::compress::Ledger::default(),
            router_pick: None,
            routing_metadata: None,
            sticky_conv_id: None,
            eval_attempt: None,
        };
        let mut guard = AttemptGuard::new(
            &context,
            &routed,
            &routed.resolved,
            Instant::now(),
            false,
            Some(400),
        );
        guard.fail_status(503);
        let record = guard.record.as_ref().unwrap();
        assert_eq!(record.failure, Some(CallFailure::new("status", Some(503))));
        assert_eq!(record.request_bytes, Some(400));
        guard.fail("routing", None, &"no provider");
        assert!(guard.record.as_ref().unwrap().failure.is_none());
        guard.disarm();
    }

    /// Upper-cases every text it is handed and counts its batches.
    #[derive(Default)]
    struct CountingUpper(std::sync::atomic::AtomicUsize);

    #[async_trait]
    impl crate::guardrail::ContentGuardrail for CountingUpper {
        async fn scan_texts(&self, texts: &mut Vec<String>) -> GuardrailOutcome {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            for text in texts.iter_mut() {
                *text = text.to_uppercase();
            }
            GuardrailOutcome::Pass
        }
    }

    fn guarded_ctx(guardrail: Arc<CountingUpper>) -> LlmRouterCtx {
        LlmRouterCtx {
            content_guardrail: guardrail,
            ..ctx("http://127.0.0.1:1".into())
        }
    }

    #[tokio::test]
    async fn responses_input_scan_covers_a_string_input_and_instructions() {
        let guardrail = Arc::new(CountingUpper::default());
        let ctx = guarded_ctx(Arc::clone(&guardrail));
        let mut body = json!({"model": "gpt-4o", "instructions": "be brief", "input": "my ssn"});
        scan_responses_input(&ctx, &mut body).await;
        assert_eq!(body["instructions"], json!("BE BRIEF"));
        assert_eq!(body["input"], json!("MY SSN"));
        assert_eq!(body["model"], json!("gpt-4o"));
    }

    #[tokio::test]
    async fn responses_input_scan_is_one_batch_for_every_item() {
        let guardrail = Arc::new(CountingUpper::default());
        let ctx = guarded_ctx(Arc::clone(&guardrail));
        let mut body = json!({"input": [
            {"role": "user", "content": "one"},
            {"role": "user", "content": [{"type": "input_text", "text": "two"}]},
            {"type": "function_call_output", "call_id": "c", "output": "three"},
        ]});
        scan_responses_input(&ctx, &mut body).await;
        assert_eq!(guardrail.0.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(body["input"][0]["content"], json!("ONE"));
        assert_eq!(body["input"][1]["content"][0]["text"], json!("TWO"));
        assert_eq!(body["input"][2]["output"], json!("THREE"));
        assert_eq!(body["input"][2]["call_id"], json!("c"));
    }
}
