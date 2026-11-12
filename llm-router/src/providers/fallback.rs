//! Ordered fallback execution.
//!
//! Try the primary resolved config, then each `fallback_models` entry in order; the
//! first success wins, and only after all are exhausted — or the chain's shared
//! `provider_timeout_secs` deadline passes — do we surface a 502. Each
//! call returns the **effective** provider/model actually used, so usage logging
//! records the fallback when one fires.
//!
//! Key selection (decision §6.5): a fallback whose provider matches the primary reuses
//! the resolved key; a cross-provider fallback uses that provider's platform key (see
//! [`GatewayConfig::platform_key_for`]). A fallback with no usable key is skipped.
//!
//! **Chat only.** Embeddings used to run through here too, which is exactly how an agent
//! could end up with vectors from two different models in one corpus. They now take a
//! single attempt in [`crate::providers::execute_embeddings_once`].

use std::time::Duration;

use futures::stream::BoxStream;
use serde_json::Value;
use tokio::time::Instant;

use super::attempts::AttemptLog;
use super::{ProviderClient, ProviderError, provider_for};
use crate::config::GatewayConfig;
use crate::error::GatewayError;
use crate::ir::{ChatChunk, ChatRequest, ChatResponse};
use crate::resolver::ResolvedConfig;

/// The provider/model actually used for a call.
type Effective = (String, String);

/// Cap on how many distinct parameters we'll adjust-and-retry against one model before
/// giving up on it. A backstop against a provider that keeps rejecting params; real
/// mismatches resolve in one or two fixes.
const MAX_PARAM_FIXES: usize = 4;

/// One parameter adjustment already made against the current model: the param, and the
/// value it was set to (`Value::Null` for a drop). The value is part of the record
/// because a repair is allowed to revisit a param but never to repeat a value.
type ParamFix = (String, Value);

/// The Chat Completions name for the output cap, and the newer name [`OpenAiProvider`]
/// sends it under by default. A strict server accepts one or the other, never both.
///
/// [`OpenAiProvider`]: super::OpenAiProvider
const MAX_TOKENS: &str = "max_tokens";
const MAX_COMPLETION_TOKENS: &str = "max_completion_tokens";

/// Run a non-streaming chat with ordered fallbacks. Returns the response and the
/// effective `(provider, model)`. The whole chain shares one deadline
/// ([`within_provider_deadline`]).
pub async fn execute_chat(
    http: &reqwest::Client,
    cfg: &GatewayConfig,
    primary: &ResolvedConfig,
    req: &ChatRequest,
) -> Result<(ChatResponse, Effective), GatewayError> {
    let mut attempts = AttemptLog::default();
    execute_chat_by(
        http,
        cfg,
        primary,
        req,
        provider_deadline(cfg),
        &mut attempts,
    )
    .await
}

/// [`execute_chat`] against a deadline the caller already holds, so a request that runs
/// more than one chain (the compact-tools re-send) spends one budget, not one per chain.
/// Each attempt that failed, the one the deadline cut off included, is left in `attempts`
/// for the caller to bill.
pub async fn execute_chat_by(
    http: &reqwest::Client,
    cfg: &GatewayConfig,
    primary: &ResolvedConfig,
    req: &ChatRequest,
    deadline: Instant,
    attempts: &mut AttemptLog,
) -> Result<(ChatResponse, Effective), GatewayError> {
    within_provider_deadline(
        cfg,
        deadline,
        chat_attempts(http, cfg, primary, req, attempts),
    )
    .await
}

/// When a provider call starting now must have answered: `provider_timeout_secs` away.
pub fn provider_deadline(cfg: &GatewayConfig) -> Instant {
    Instant::now() + Duration::from_secs(cfg.provider_timeout_secs)
}

/// Run a streaming chat with ordered fallbacks (fallback applies to the *initial*
/// connect failure; once bytes flow, mid-stream errors end the stream). Returns the
/// chunk stream and the effective `(provider, model)`. The deadline covers establishing
/// the stream, never the chunks that follow. Failed attempts are left in `attempts`, as for
/// [`execute_chat_by`].
pub async fn execute_chat_stream(
    http: &reqwest::Client,
    cfg: &GatewayConfig,
    primary: &ResolvedConfig,
    req: &ChatRequest,
    attempts: &mut AttemptLog,
) -> Result<
    (
        BoxStream<'static, Result<ChatChunk, ProviderError>>,
        Effective,
    ),
    GatewayError,
> {
    let deadline = provider_deadline(cfg);
    within_provider_deadline(
        cfg,
        deadline,
        chat_stream_attempts(http, cfg, primary, req, attempts),
    )
    .await
}

/// Bound a whole attempt chain — every fallback and parameter-fix retry — by `deadline`.
/// The client's read timeout bounds one attempt; without this a stalled provider costs it
/// once per attempt, so a chain with two fallbacks would outlast the calling agent's own
/// timeout and the agent would retry while the router still waits.
async fn within_provider_deadline<T>(
    cfg: &GatewayConfig,
    deadline: Instant,
    attempts: impl Future<Output = Result<T, GatewayError>>,
) -> Result<T, GatewayError> {
    let timed_out = || {
        GatewayError::Upstream(format!(
            "no provider answered within {}s across all attempts",
            cfg.provider_timeout_secs
        ))
    };
    // A spent budget sends nothing: polled once, the chain would start an attempt only for
    // the deadline to drop it, and that attempt would be billed as a timed-out call.
    if Instant::now() >= deadline {
        return Err(timed_out());
    }
    tokio::time::timeout_at(deadline, attempts)
        .await
        .unwrap_or_else(|_| Err(timed_out()))
}

async fn chat_attempts(
    http: &reqwest::Client,
    cfg: &GatewayConfig,
    primary: &ResolvedConfig,
    req: &ChatRequest,
    log: &mut AttemptLog,
) -> Result<(ChatResponse, Effective), GatewayError> {
    let attempts = build_attempts(primary, cfg);
    let mut last: Option<GatewayError> = None;
    let total = attempts.len();
    for (i, attempt) in attempts.iter().enumerate() {
        log_request("chat", attempt, i, total);
        let provider = match provider_for(
            &attempt.provider,
            attempt.custom_endpoint.as_ref(),
            http,
            cfg,
        ) {
            Ok(p) => p,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        // Working copies so a parameter-fix retry can mutate the request + config.
        let mut work_req = req.clone();
        let mut work_cfg = attempt.clone();
        let mut applied: Vec<ParamFix> = Vec::new();
        loop {
            log.start(&attempt.provider, &attempt.model, attempt.platform_paid);
            match provider.chat(&work_req, &work_cfg).await {
                Ok(resp) => {
                    log.settle();
                    log_response("chat", attempt, &resp);
                    return Ok((resp, (attempt.provider.clone(), attempt.model.clone())));
                }
                Err(e) => {
                    if try_fix_param(&*provider, &e, &mut work_req, &mut work_cfg, &mut applied) {
                        log.settle();
                        log_param_fix(attempt, &applied.last().unwrap().0, &e);
                        continue;
                    }
                    log.fail(&e);
                    warn_attempt(attempt, &e, i, total);
                    last = Some(e.into());
                    break;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| GatewayError::Upstream("no provider attempts".to_string())))
}

async fn chat_stream_attempts(
    http: &reqwest::Client,
    cfg: &GatewayConfig,
    primary: &ResolvedConfig,
    req: &ChatRequest,
    log: &mut AttemptLog,
) -> Result<
    (
        BoxStream<'static, Result<ChatChunk, ProviderError>>,
        Effective,
    ),
    GatewayError,
> {
    let attempts = build_attempts(primary, cfg);
    let mut last: Option<GatewayError> = None;
    let total = attempts.len();
    for (i, attempt) in attempts.iter().enumerate() {
        log_request("chat_stream", attempt, i, total);
        let provider = match provider_for(
            &attempt.provider,
            attempt.custom_endpoint.as_ref(),
            http,
            cfg,
        ) {
            Ok(p) => p,
            Err(e) => {
                last = Some(e);
                continue;
            }
        };
        // The initial connect (status check) happens before any chunk flows, so a
        // parameter-rejection surfaces here and is safe to fix-and-retry — same as `chat`.
        let mut work_req = req.clone();
        let mut work_cfg = attempt.clone();
        let mut applied: Vec<ParamFix> = Vec::new();
        loop {
            log.start(&attempt.provider, &attempt.model, attempt.platform_paid);
            match provider.chat_stream(&work_req, &work_cfg).await {
                Ok(stream) => {
                    log.settle();
                    tracing::info!(
                        target: "nasiko::llm_router::provider",
                        provider = %attempt.provider,
                        model = %attempt.model,
                        "provider response ← chat_stream established (body streamed as SSE chunks)"
                    );
                    return Ok((stream, (attempt.provider.clone(), attempt.model.clone())));
                }
                Err(e) => {
                    if try_fix_param(&*provider, &e, &mut work_req, &mut work_cfg, &mut applied) {
                        log.settle();
                        log_param_fix(attempt, &applied.last().unwrap().0, &e);
                        continue;
                    }
                    log.fail(&e);
                    warn_attempt(attempt, &e, i, total);
                    last = Some(e.into());
                    break;
                }
            }
        }
    }
    Err(last.unwrap_or_else(|| GatewayError::Upstream("no provider attempts".to_string())))
}

/// Log the outbound request to an upstream LLM — provider + model only (never the
/// prompt/messages or the api key). Emitted per attempt so fallbacks are visible.
fn log_request(op: &str, attempt: &ResolvedConfig, i: usize, total: usize) {
    tracing::info!(
        target: "nasiko::llm_router::provider",
        op,
        provider = %attempt.provider,
        model = %attempt.model,
        attempt = i + 1,
        of = total,
        "provider request → dispatching {op} to upstream LLM (provider/model)"
    );
}

/// Log the response body returned by the upstream LLM. `info!` so it shows at the
/// default log level; bodies can be large, so filter this target down to `warn` if
/// it gets noisy (`RUST_LOG=nasiko::llm_router::provider=warn`).
fn log_response<T: serde::Serialize>(op: &str, attempt: &ResolvedConfig, resp: &T) {
    tracing::info!(
        target: "nasiko::llm_router::provider",
        op,
        provider = %attempt.provider,
        model = %attempt.model,
        response_body = %serde_json::to_string(resp)
            .unwrap_or_else(|e| format!("<serialize error: {e}>")),
        "provider response ← {op} body"
    );
}

fn warn_attempt(attempt: &ResolvedConfig, err: &ProviderError, i: usize, total: usize) {
    let more = i + 1 < total;
    tracing::warn!(
        provider = %attempt.provider, model = %attempt.model, error = %err,
        "llm attempt failed{}", if more { "; trying fallback" } else { "; exhausted" }
    );
}

/// Try to recover from `err` by adjusting a rejected parameter and retrying the *same*
/// model. Two repairs, in order: drop a param the provider says it doesn't accept, or
/// set one it says it needs at a specific value. Either way the param is recorded in
/// `applied`, which caps the total and guards the loop. The one param a drop would be
/// wrong for is the output cap under its newer name: a refused `max_completion_tokens`
/// is renamed to `max_tokens` so the caller's limit survives the retry. Returns `true`
/// when the caller should retry.
pub(crate) fn try_fix_param(
    provider: &dyn ProviderClient,
    err: &ProviderError,
    req: &mut ChatRequest,
    cfg: &mut ResolvedConfig,
    applied: &mut Vec<ParamFix>,
) -> bool {
    if applied.len() >= MAX_PARAM_FIXES {
        return false;
    }
    // Guard against a provider that re-reports the same param: if we already adjusted it
    // (or the adjustment is a no-op), retrying would just fail identically — give up.
    if let Some(param) = provider.droppable_param(err) {
        if applied.iter().any(|(p, _)| p == &param) {
            return false;
        }
        let fixed = if param == MAX_COMPLETION_TOKENS {
            rename_cap_to_max_tokens(req, cfg)
        } else {
            strip_param(req, cfg, &param)
        };
        if !fixed {
            return false;
        }
        applied.push((param, Value::Null));
        return true;
    }
    let Some((param, value)) = provider.repairable_param(err) else {
        return false;
    };
    // A repair, unlike a drop, may legitimately revisit a param it already set: a model
    // that rejects the first remedy names a second one. What it must never do is cycle —
    // a model whose two remedies contradict each other (refusing function tools at its
    // default effort *and* refusing the `'none'` that remedy demands) would otherwise
    // ping-pong until the cap. Re-sending a value this attempt already tried is that
    // cycle, so stop at the point it is first provable rather than four calls later.
    if applied.iter().any(|(p, v)| p == &param && v == &value) {
        return false;
    }
    if !apply_param(req, cfg, &param, value.clone()) {
        return false;
    }
    applied.push((param, value));
    true
}

/// Remove `param` from both the request and the resolved config so the retry omits it.
/// Named params (`temperature`, `max_tokens`) live on both structs; anything else is a
/// passthrough field in the request's `extra` map. `max_completion_tokens` is the wire
/// alias OpenAI uses for `max_tokens`, and both names strip the one output cap wherever it
/// rides (see [`take_token_cap`]). Returns whether anything was actually removed.
fn strip_param(req: &mut ChatRequest, cfg: &mut ResolvedConfig, param: &str) -> bool {
    match param {
        "temperature" => {
            let had = req.temperature.is_some() || cfg.temperature.is_some();
            req.temperature = None;
            cfg.temperature = None;
            had
        }
        MAX_TOKENS | MAX_COMPLETION_TOKENS => take_token_cap(req, cfg).is_some(),
        // The provider adds a cache key from `cfg.agent_id` (`TOKEN_CACHE_MARKERS`), so the
        // key is not in `extra` to remove; clearing the id stops the retry adding it again.
        "prompt_cache_key" | "session_id" => {
            let had = req.extra.remove(param).is_some() || !cfg.agent_id.is_empty();
            cfg.agent_id.clear();
            had
        }
        other => req.extra.remove(other).is_some(),
    }
}

/// Remove the output cap from every place it can ride and return its value. The cap has
/// more than one spelling in flight: the named `max_tokens` on both structs (the resolved
/// one wins, as on the wire), the `max_completion_tokens` a client may have sent through
/// `extra`, and the `max_tokens` that [`rename_cap_to_max_tokens`] parks in `extra`.
/// Clearing all of them is what keeps a retry from carrying two cap fields.
fn take_token_cap(req: &mut ChatRequest, cfg: &mut ResolvedConfig) -> Option<i64> {
    let named = cfg.max_tokens.take().or(req.max_tokens.take());
    let renamed = req.extra.remove(MAX_TOKENS).and_then(|cap| cap.as_i64());
    let alias = req
        .extra
        .remove(MAX_COMPLETION_TOKENS)
        .and_then(|cap| cap.as_i64());
    named.or(renamed).or(alias)
}

/// Answer a refusal of `max_completion_tokens` by sending the same cap as `max_tokens`.
///
/// Stripping it, as any other rejected field is, would also delete the caller's output
/// limit and the retry would run uncapped. `max_tokens` is the name a strict
/// OpenAI-compatible server (Mistral, an older Azure api-version) does accept. The cap
/// moves into `extra` with the named fields cleared: `OpenAiProvider` rebuilds
/// `max_completion_tokens` from the named fields on every attempt, so leaving the cap there
/// would send the refused name again. `extra` is flattened onto the wire, so it goes out as
/// `max_tokens`. Returns whether there was a cap to move.
fn rename_cap_to_max_tokens(req: &mut ChatRequest, cfg: &mut ResolvedConfig) -> bool {
    let Some(cap) = take_token_cap(req, cfg) else {
        return false;
    };
    req.extra.insert(MAX_TOKENS.to_string(), Value::from(cap));
    true
}

/// Set `param` so the retry carries it — the mirror of [`strip_param`], and it has to be
/// a mirror: the named params live on both structs, and writing one into the request's
/// flattened `extra` map instead would serialize it *alongside* the field derived from
/// the struct (a `max_tokens` repair would emit the clamped value and the original
/// `max_completion_tokens`). The resolved config wins on the wire, so both are set.
/// Returns whether the value actually changed — an unchanged one means the retry would
/// fail identically.
fn apply_param(req: &mut ChatRequest, cfg: &mut ResolvedConfig, param: &str, value: Value) -> bool {
    match param {
        "temperature" => {
            let Some(t) = value.as_f64() else {
                return false;
            };
            let changed = cfg.temperature != Some(t) || req.temperature != Some(t);
            req.temperature = Some(t);
            cfg.temperature = Some(t);
            changed
        }
        MAX_TOKENS | MAX_COMPLETION_TOKENS => {
            let Some(n) = value.as_i64() else {
                return false;
            };
            // After a rename the cap rides in `extra`; writing the named fields would have
            // the provider send the refused `max_completion_tokens` beside it.
            if req.extra.contains_key(MAX_TOKENS) {
                let previous = req.extra.insert(MAX_TOKENS.to_string(), Value::from(n));
                return previous != Some(Value::from(n));
            }
            let changed = cfg.max_tokens != Some(n) || req.max_tokens != Some(n);
            req.max_tokens = Some(n);
            cfg.max_tokens = Some(n);
            changed
        }
        other => {
            if req.extra.get(other) == Some(&value) {
                return false;
            }
            req.extra.insert(other.to_string(), value);
            true
        }
    }
}

fn log_param_fix(attempt: &ResolvedConfig, param: &str, err: &ProviderError) {
    tracing::warn!(
        target: "nasiko::llm_router::provider",
        provider = %attempt.provider, model = %attempt.model, param, error = %err,
        "upstream rejected parameter; adjusting it and retrying the same model"
    );
}

/// Build the ordered attempt list: the primary, then each usable fallback.
pub(crate) fn build_attempts(primary: &ResolvedConfig, cfg: &GatewayConfig) -> Vec<ResolvedConfig> {
    let mut attempts = vec![ResolvedConfig {
        fallback_models: Vec::new(),
        ..primary.clone()
    }];

    for entry in &primary.fallback_models {
        let (provider, model) = split_prefixed(entry, &primary.provider);
        // Same provider ⇒ reuse the resolved key (may be a per-user secret). A
        // cross-provider fallback can't use that key, so fall back to the platform
        // key for that provider.
        let api_key = if provider == primary.provider {
            primary.api_key.clone()
        } else {
            cfg.platform_key_for(&provider).to_string()
        };
        if api_key.is_empty() {
            tracing::warn!(%entry, "skipping fallback: no api key available");
            continue;
        }
        // Same-provider fallbacks reuse the primary's key (and payer); cross-provider
        // fallbacks always use the platform key.
        let platform_paid = if provider == primary.provider {
            primary.platform_paid
        } else {
            true
        };
        // A same-provider fallback inherits the primary's endpoint, so a custom
        // provider's own fallback still targets it in the same dialect; a
        // cross-provider fallback uses the built-in base URL (and a custom
        // cross-provider name has no platform key, so it is already skipped by the
        // `is_empty` guard above).
        let custom_endpoint = if provider == primary.provider {
            primary.custom_endpoint.clone()
        } else {
            None
        };
        attempts.push(ResolvedConfig {
            provider,
            model,
            litellm_model: entry.clone(),
            api_key,
            fallback_models: Vec::new(),
            temperature: primary.temperature,
            max_tokens: primary.max_tokens,
            has_llm_config: primary.has_llm_config,
            // Fallback attempts are never pinned — pinning disables fallbacks upstream.
            pinned_model: None,
            // Tier overrides don't apply to fallback attempts.
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid,
            custom_endpoint,
            is_coding_agent: primary.is_coding_agent,
            compress_enabled: primary.compress_enabled,
            agent_id: primary.agent_id.clone(),
        });
    }
    attempts
}

/// Split a `"provider/model"` id; an unprefixed entry inherits the primary provider.
pub(crate) fn split_prefixed(entry: &str, default_provider: &str) -> (String, String) {
    match entry.split_once('/') {
        Some((p, m)) => (p.to_string(), m.to_string()),
        None => (default_provider.to_string(), entry.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_support::{
        MISTRAL_BOTH_CAP_FIELDS, MISTRAL_UNKNOWN_FIELD, carries_only_cap, ok_completion,
    };
    use serde_json::json;

    fn cfg(platform_key: &str) -> GatewayConfig {
        GatewayConfig {
            platform_openai_api_key: platform_key.into(),
            ..Default::default()
        }
    }

    fn primary(provider: &str, fallbacks: Vec<&str>) -> ResolvedConfig {
        ResolvedConfig {
            agent_id: String::new(),
            provider: provider.into(),
            model: "primary-model".into(),
            litellm_model: format!("{provider}/primary-model"),
            api_key: "primary-key".into(),
            fallback_models: fallbacks.into_iter().map(String::from).collect(),
            temperature: Some(0.3),
            max_tokens: Some(100),
            has_llm_config: false,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            compress_enabled: false,
        }
    }

    /// A minimal tool-carrying request, the shape Claude Code sends every turn.
    fn chat_req() -> ChatRequest {
        serde_json::from_value(json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [{
                "type": "function",
                "function": { "name": "Read", "parameters": { "type": "object" } }
            }]
        }))
        .expect("valid chat request")
    }

    /// The gpt-5.x rejection of function tools; `OpenAiProvider` classifies it purely
    /// from the error body, so no network is involved.
    fn reasoning_effort_rejection() -> ProviderError {
        ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Function tools with reasoning_effort are not supported for gpt-5.6 in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'.",
                    "type": "invalid_request_error",
                    "param": "reasoning_effort",
                    "code": serde_json::Value::Null
                }
            })
            .to_string(),
            retryable: false,
        }
    }

    #[test]
    fn a_repairable_rejection_sets_the_param_and_retries_once() {
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let err = reasoning_effort_rejection();
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &provider,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("reasoning_effort"), Some(&json!("none")));
        assert_eq!(
            applied,
            vec![("reasoning_effort".to_string(), json!("none"))]
        );
        // The tools the caller sent are untouched — the repair is additive.
        assert!(req.tools.is_some());

        // Re-reported by the provider ⇒ the retry would fail identically. Give up
        // rather than loop.
        assert!(!try_fix_param(
            &provider,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(applied.len(), 1);
    }

    #[test]
    fn a_droppable_rejection_still_strips_the_param() {
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let err = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unsupported value: 'temperature' does not support 0.3 with this model.",
                    "param": "temperature",
                    "code": "unsupported_value"
                }
            })
            .to_string(),
            retryable: false,
        };
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]); // temperature: Some(0.3)
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &provider,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(cfg.temperature, None);
        assert_eq!(
            applied,
            vec![("temperature".to_string(), serde_json::Value::Null)]
        );
        assert!(!req.extra.contains_key("reasoning_effort"));
    }

    #[test]
    fn an_unrecognized_error_is_never_fixed() {
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(!try_fix_param(
            &provider,
            &ProviderError::Status {
                status: 401,
                message: json!({ "error": { "code": "invalid_api_key" } }).to_string(),
                retryable: false,
            },
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(applied.is_empty());
        assert!(req.extra.is_empty());
        assert_eq!(cfg.temperature, Some(0.3));
    }

    #[test]
    fn param_fixes_are_capped() {
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]);
        let mut applied: Vec<ParamFix> = (0..MAX_PARAM_FIXES)
            .map(|i| (format!("param-{i}"), serde_json::Value::Null))
            .collect();

        assert!(!try_fix_param(
            &provider,
            &reasoning_effort_rejection(),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(!req.extra.contains_key("reasoning_effort"));
    }

    #[test]
    fn a_rejected_router_cache_key_is_dropped_and_not_re_added() {
        // An OpenAI-compatible base that does not know `prompt_cache_key`. The key was added by
        // the provider, not the caller, so the repair has to stop the provider adding it.
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let err = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unrecognized request argument supplied: prompt_cache_key",
                    "type": "invalid_request_error",
                    "param": "prompt_cache_key",
                    "code": "unsupported_parameter"
                }
            })
            .to_string(),
            retryable: false,
        };
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]);
        cfg.agent_id = "agent-1".into();
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &provider,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(cfg.agent_id.is_empty());
        assert!(!try_fix_param(
            &provider,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
    }

    #[test]
    fn same_provider_fallback_reuses_key_cross_provider_uses_platform() {
        let mut p = primary(
            "anthropic",
            vec!["anthropic/claude-haiku", "openai/gpt-4o-mini"],
        );
        p.agent_id = "agent-1".into();
        let attempts = build_attempts(&p, &cfg("sk-platform"));
        assert_eq!(attempts.len(), 3);
        // primary
        assert_eq!(attempts[0].model, "primary-model");
        assert!(attempts[0].fallback_models.is_empty());
        // same-provider fallback → reuse primary key
        assert_eq!(attempts[1].provider, "anthropic");
        assert_eq!(attempts[1].api_key, "primary-key");
        // cross-provider fallback → platform key + carried params
        assert_eq!(attempts[2].provider, "openai");
        assert_eq!(attempts[2].model, "gpt-4o-mini");
        assert_eq!(attempts[2].api_key, "sk-platform");
        assert_eq!(attempts[2].temperature, Some(0.3));
        assert_eq!(attempts[2].max_tokens, Some(100));
        // The same agent, so OpenAI keys its prompt cache as on a direct call.
        assert_eq!(attempts[2].agent_id, "agent-1");
    }

    #[test]
    fn a_prefixed_fallback_keeps_the_slashes_of_its_model_id() {
        // The router queues the configured model behind its own pick as
        // `<provider>/<model>`; a Novita id such as `openai/gpt-oss-120b` must stay whole
        // and on Novita, not be read as an OpenAI model.
        let p = primary("novita-demo", vec!["novita-demo/openai/gpt-oss-120b"]);
        let attempts = build_attempts(&p, &cfg("sk-platform"));
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1].provider, "novita-demo");
        assert_eq!(attempts[1].model, "openai/gpt-oss-120b");
        assert_eq!(attempts[1].api_key, "primary-key");
    }

    #[test]
    fn cross_provider_fallback_skipped_without_platform_key() {
        let p = primary("anthropic", vec!["openai/gpt-4o-mini"]);
        let attempts = build_attempts(&p, &cfg("")); // no platform key
        assert_eq!(attempts.len(), 1); // fallback skipped
        assert_eq!(attempts[0].provider, "anthropic");
    }

    #[test]
    fn cross_provider_fallback_to_custom_name_is_skipped() {
        // A fallback naming a custom (non-built-in) provider gets no platform key
        // (platform_key_for returns "" for non-built-ins), so it is skipped rather
        // than mis-keyed with the OpenAI key.
        let p = primary("openai", vec!["my-gateway/llama-3.1-70b"]);
        let attempts = build_attempts(&p, &cfg("sk-platform"));
        assert_eq!(attempts.len(), 1); // custom-named fallback skipped
        assert_eq!(attempts[0].provider, "openai");
    }

    #[test]
    fn same_provider_custom_fallback_inherits_endpoint() {
        // A same-provider fallback for a custom provider reuses the primary key and
        // carries the primary's endpoint — URL *and* dialect — so the attempt still
        // targets it the same way.
        let mut p = primary("azure-prod", vec!["azure-prod/prod-gpt4o-mini"]);
        let dialect = crate::providers::ProviderDialect::AzureOpenAi {
            api_version: "2024-10-21".into(),
        };
        p.custom_endpoint = Some(crate::resolver::CustomEndpoint {
            base_url: "https://acme.openai.azure.com".into(),
            dialect: dialect.clone(),
        });
        let attempts = build_attempts(&p, &cfg("sk-platform"));
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[1].provider, "azure-prod");
        assert_eq!(attempts[1].api_key, "primary-key"); // same-provider ⇒ reuse key
        let endpoint = attempts[1]
            .custom_endpoint
            .as_ref()
            .expect("same-provider fallback keeps the endpoint");
        assert_eq!(endpoint.base_url, "https://acme.openai.azure.com");
        assert_eq!(endpoint.dialect, dialect);
    }

    #[tokio::test]
    async fn primary_failure_falls_back_to_openai_and_reports_effective() {
        // Primary Anthropic returns 401 (bad key); fallback OpenAI succeeds.
        let mut anthropic = mockito::Server::new_async().await;
        anthropic
            .mock("POST", "/messages")
            .with_status(401)
            .with_body("invalid x-api-key")
            .create_async()
            .await;
        let mut openai = mockito::Server::new_async().await;
        openai
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-4o-mini",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string(),
            )
            .create_async()
            .await;

        let cfg = GatewayConfig {
            anthropic_api_base: anthropic.url(),
            openai_api_base: openai.url(),
            platform_openai_api_key: "sk-platform".into(),
            ..Default::default()
        };
        let primary = ResolvedConfig {
            agent_id: String::new(),
            provider: "anthropic".into(),
            model: "claude-3-5-sonnet-20241022".into(),
            litellm_model: "anthropic/claude-3-5-sonnet-20241022".into(),
            api_key: "sk-bad".into(),
            fallback_models: vec!["openai/gpt-4o-mini".into()],
            temperature: None,
            max_tokens: None,
            has_llm_config: false,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            compress_enabled: false,
        };
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();

        let (resp, (provider, model)) = execute_chat(&reqwest::Client::new(), &cfg, &primary, &req)
            .await
            .unwrap();
        assert_eq!(provider, "openai"); // effective = the fallback
        assert_eq!(model, "gpt-4o-mini");
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn param_rejection_is_dropped_and_retried_on_same_model() {
        // gpt-5.5 rejects a non-default temperature with a 400 naming the param. The
        // executor must drop `temperature` and retry the SAME model (no fallback needed).
        let mut openai = mockito::Server::new_async().await;
        // First call carries temperature → 400 param rejection.
        let rejected = openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(json!({ "temperature": 0.1 })))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "error": {
                        "message": "Unsupported value: 'temperature' does not support 0.1 with this model. Only the default (1) value is supported.",
                        "type": "invalid_request_error",
                        "param": "temperature",
                        "code": "unsupported_value"
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        // Retry without temperature → 200. (mockito matches the first mock whose body
        // matcher matches; the retry omits temperature so it falls through to this one.)
        let ok = openai
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-5.5",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;

        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            platform_openai_api_key: "sk-platform".into(),
            ..Default::default()
        };
        // Temperature comes from the resolved config (as tier routing sets it); no fallbacks.
        let primary = ResolvedConfig {
            agent_id: String::new(),
            provider: "openai".into(),
            model: "gpt-5.5".into(),
            litellm_model: "openai/gpt-5.5".into(),
            api_key: "sk-x".into(),
            fallback_models: vec![],
            temperature: Some(0.1),
            max_tokens: None,
            has_llm_config: false,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            compress_enabled: false,
        };
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();

        let (resp, (provider, model)) = execute_chat(&reqwest::Client::new(), &cfg, &primary, &req)
            .await
            .unwrap();
        rejected.assert_async().await;
        ok.assert_async().await;
        assert_eq!(provider, "openai"); // recovered on the same model, no fallback
        assert_eq!(model, "gpt-5.5");
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn a_model_that_rejects_both_its_default_effort_and_none_recovers_on_the_third_call() {
        // The two-step exchange gpt-6-astra drives: it refuses function tools at its
        // default effort, then refuses the `'none'` that remedy asks for, naming the
        // values it does accept. Neither step is droppable — stripping the param just
        // reinstates the default — so the repair seam has to revisit the same param.
        let mut openai = mockito::Server::new_async().await;
        // Created first ⇒ matched first. The repair's own value, rejected in turn.
        let none_rejected = openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "reasoning_effort": "none" }),
            ))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "error": {
                        "message": "Unsupported value: 'reasoning_effort' does not support 'none' with this model. Supported values are: 'low', 'medium', 'high', and 'xhigh'.",
                        "type": "invalid_request_error",
                        "param": "reasoning_effort",
                        "code": "unsupported_value"
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let low_accepted = openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "reasoning_effort": "low" }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-6-astra",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        // Carries no `reasoning_effort` at all ⇒ the original tool-carrying request.
        let tools_rejected = openai
            .mock("POST", "/chat/completions")
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "error": {
                        "message": "Function tools with reasoning_effort are not supported for gpt-6-astra in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'.",
                        "type": "invalid_request_error",
                        "param": "reasoning_effort",
                        "code": serde_json::Value::Null
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;

        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            ..Default::default()
        };
        let mut p = primary("openai", vec![]);
        p.model = "gpt-6-astra".into();
        p.temperature = None; // keep the exchange to the one param under test
        p.max_tokens = None;

        let (resp, (provider, model)) =
            execute_chat(&reqwest::Client::new(), &cfg, &p, &chat_req())
                .await
                .unwrap();
        tools_rejected.assert_async().await;
        none_rejected.assert_async().await;
        low_accepted.assert_async().await;
        assert_eq!(provider, "openai"); // recovered on the same model, no fallback
        assert_eq!(model, "gpt-6-astra");
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[test]
    fn two_contradictory_remedies_stop_at_the_cycle_rather_than_ping_ponging() {
        // gpt-6-astra refuses function tools at its default effort AND refuses the
        // 'none' that remedy demands, so the two repairs point at each other. Without a
        // value-level guard this burns every one of MAX_PARAM_FIXES before failing.
        let provider =
            crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let none_unsupported = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unsupported value: 'reasoning_effort' does not support 'none' with this model. Supported values are: 'low', 'medium', 'high', and 'xhigh'.",
                    "param": "reasoning_effort",
                    "code": "unsupported_value"
                }
            })
            .to_string(),
            retryable: false,
        };
        let mut req = chat_req();
        let mut cfg = primary("openai", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        // none → rejected → low.
        assert!(try_fix_param(
            &provider,
            &reasoning_effort_rejection(),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("reasoning_effort"), Some(&json!("none")));
        assert!(try_fix_param(
            &provider,
            &none_unsupported,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("reasoning_effort"), Some(&json!("low")));

        // 'low' draws the tools rejection again, whose remedy is the 'none' already
        // tried — the cycle is now provable, so stop instead of swinging back.
        assert!(!try_fix_param(
            &provider,
            &reasoning_effort_rejection(),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(
            applied.len(),
            2,
            "two fixes, not the full budget of {MAX_PARAM_FIXES}"
        );
        assert_eq!(req.extra.get("reasoning_effort"), Some(&json!("low")));
    }

    #[tokio::test]
    async fn an_output_cap_above_the_model_ceiling_is_clamped_not_dropped() {
        // Claude Code asks for 64000 output tokens on every turn; gpt-4o-mini caps at
        // 16384. The rejection's code is `invalid_value`, which the droppable seam does
        // not read — the repair must clamp to the ceiling the message states, and must
        // write it to the named field rather than the flattened `extra` map, or the retry
        // would carry the clamp *and* the original `max_completion_tokens`.
        let mut openai = mockito::Server::new_async().await;
        let rejected = openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "max_completion_tokens": 64000 }),
            ))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "error": {
                        "message": "max_tokens is too large: 64000. This model supports at most 16384 completion tokens, whereas you provided 64000.",
                        "type": "invalid_request_error",
                        "param": "max_tokens",
                        "code": "invalid_value"
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let ok = openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "max_completion_tokens": 16384 }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-4o-mini",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;

        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            ..Default::default()
        };
        let mut p = primary("openai", vec![]);
        p.model = "gpt-4o-mini".into();
        p.temperature = None;
        p.max_tokens = None; // the cap comes from the client, as Claude Code sends it
        let req: ChatRequest = serde_json::from_value(json!({
            "max_tokens": 64000,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();

        let (resp, (_, model)) = execute_chat(&reqwest::Client::new(), &cfg, &p, &req)
            .await
            .unwrap();
        rejected.assert_async().await;
        ok.assert_async().await;
        assert_eq!(model, "gpt-4o-mini");
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn anthropic_deprecated_param_is_dropped_and_retried_on_same_model() {
        // claude-opus-4-8 rejects `temperature` with a 400 naming it in the message text
        // (Anthropic's shape). Temperature comes from the request, the agent is pinned
        // (no fallbacks) — the executor must still drop it and retry the SAME model.
        let mut anthropic = mockito::Server::new_async().await;
        let rejected = anthropic
            .mock("POST", "/messages")
            .match_body(mockito::Matcher::PartialJson(json!({ "temperature": 0.7 })))
            .with_status(400)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "type": "error",
                    "error": {
                        "type": "invalid_request_error",
                        "message": "`temperature` is deprecated for this model."
                    }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;
        let ok = anthropic
            .mock("POST", "/messages")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "msg_01", "type": "message", "role": "assistant",
                    "content": [{ "type": "text", "text": "ok" }],
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 5, "output_tokens": 1 }
                })
                .to_string(),
            )
            .expect(1)
            .create_async()
            .await;

        let cfg = GatewayConfig {
            anthropic_api_base: anthropic.url(),
            ..Default::default()
        };
        let primary = ResolvedConfig {
            agent_id: String::new(),
            provider: "anthropic".into(),
            model: "claude-opus-4-8".into(),
            litellm_model: "anthropic/claude-opus-4-8".into(),
            api_key: "sk-ant".into(),
            fallback_models: vec![], // pinned → no fallbacks
            temperature: None,       // config sets none; the request carries it
            max_tokens: None,
            has_llm_config: true,
            pinned_model: Some("claude-opus-4-8".into()),
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            compress_enabled: false,
        };
        let req: ChatRequest = serde_json::from_value(json!({
            "temperature": 0.7,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();

        let (resp, (provider, model)) = execute_chat(&reqwest::Client::new(), &cfg, &primary, &req)
            .await
            .unwrap();
        rejected.assert_async().await;
        ok.assert_async().await;
        assert_eq!(provider, "anthropic"); // recovered on the same pinned model
        assert_eq!(model, "claude-opus-4-8");
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn all_attempts_exhausted_is_502() {
        let mut openai = mockito::Server::new_async().await;
        openai
            .mock("POST", "/chat/completions")
            .with_status(500)
            .with_body("boom")
            .expect_at_least(1)
            .create_async()
            .await;
        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            platform_openai_api_key: "sk-platform".into(),
            ..Default::default()
        };
        // primary openai + one openai fallback, both hit the failing mock
        let primary = ResolvedConfig {
            agent_id: String::new(),
            provider: "openai".into(),
            model: "gpt-4o".into(),
            litellm_model: "openai/gpt-4o".into(),
            api_key: "sk-x".into(),
            fallback_models: vec!["openai/gpt-4o-mini".into()],
            temperature: None,
            max_tokens: None,
            has_llm_config: false,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            compress_enabled: false,
        };
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let err = execute_chat(&reqwest::Client::new(), &cfg, &primary, &req)
            .await
            .unwrap_err();
        assert!(matches!(err, GatewayError::Upstream(_)));
        assert_eq!(err.status(), axum::http::StatusCode::BAD_GATEWAY);
    }

    fn plain_provider() -> crate::providers::OpenAiProvider {
        crate::providers::OpenAiProvider::new(reqwest::Client::new(), "http://x".into())
    }

    fn rejected(status: u16, body: &str) -> ProviderError {
        ProviderError::Status {
            status,
            message: body.into(),
            retryable: false,
        }
    }

    /// The OpenAI-shaped refusal of a cap sent as `max_tokens`, named by the new spelling.
    fn max_tokens_refused() -> ProviderError {
        rejected(
            400,
            &json!({
                "error": {
                    "message": "Unsupported parameter: 'max_tokens' is not supported with this model. Use 'max_completion_tokens' instead.",
                    "type": "invalid_request_error",
                    "param": "max_tokens",
                    "code": "unsupported_parameter"
                }
            })
            .to_string(),
        )
    }

    #[test]
    fn a_refused_max_completion_tokens_moves_the_cap_to_max_tokens() {
        let mut req = chat_req();
        let mut cfg = primary("mistral", vec![]); // resolved cap: 100
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &plain_provider(),
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        // The limit survives under the other name, and the refused name is gone from
        // every place the provider would rebuild it from.
        assert_eq!(req.extra.get("max_tokens"), Some(&json!(100)));
        assert_eq!(req.max_tokens, None);
        assert_eq!(cfg.max_tokens, None);
        assert!(!req.extra.contains_key("max_completion_tokens"));
        assert_eq!(
            applied,
            vec![("max_completion_tokens".to_string(), Value::Null)]
        );
    }

    #[test]
    fn the_rename_keeps_the_resolved_cap_over_the_requests() {
        let mut req = chat_req();
        req.max_tokens = Some(7);
        let mut cfg = primary("mistral", vec![]); // resolved cap: 100, which wins on the wire
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &plain_provider(),
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("max_tokens"), Some(&json!(100)));
        assert_eq!(req.max_tokens, None);
    }

    #[test]
    fn a_cap_the_client_sent_as_the_alias_survives_the_rename() {
        let mut req = chat_req();
        req.extra
            .insert("max_completion_tokens".to_string(), json!(77));
        let mut cfg = primary("mistral", vec![]);
        cfg.max_tokens = None;
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &plain_provider(),
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("max_tokens"), Some(&json!(77)));
        assert!(!req.extra.contains_key("max_completion_tokens"));
    }

    #[test]
    fn a_refused_cap_with_no_cap_to_move_is_not_fixed() {
        let mut req = chat_req();
        let mut cfg = primary("mistral", vec![]);
        cfg.max_tokens = None;
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(!try_fix_param(
            &plain_provider(),
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(applied.is_empty());
        assert!(!req.extra.contains_key("max_tokens"));
    }

    #[test]
    fn an_unknown_field_is_stripped_and_the_cap_is_left_alone() {
        let mut req = chat_req();
        req.extra
            .insert("definitely_not_a_param".to_string(), json!(1));
        let mut cfg = primary("mistral", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &plain_provider(),
            &rejected(422, MISTRAL_UNKNOWN_FIELD),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(!req.extra.contains_key("definitely_not_a_param"));
        assert_eq!(cfg.max_tokens, Some(100)); // untouched
        assert!(!req.extra.contains_key("max_tokens"));
    }

    #[test]
    fn a_nested_extra_forbidden_is_not_fixed() {
        let nested = r#"{"object":"error","message":{"detail":[{"type":"extra_forbidden","loc":["body","messages",0,"unknown"],"msg":"Extra inputs are not permitted"}]}}"#;
        let mut req = chat_req();
        let mut cfg = primary("mistral", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(!try_fix_param(
            &plain_provider(),
            &rejected(422, nested),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(applied.is_empty());
        assert!(req.messages[0].role == "user" && req.tools.is_some());
    }

    #[test]
    fn azure_refusing_max_completion_tokens_keeps_the_cap_as_max_tokens() {
        // An older Azure api-version answers the new spelling with a bare message. That
        // used to strip the cap and run the retry uncapped.
        let azure = crate::providers::OpenAiProvider::with_dialect(
            reqwest::Client::new(),
            "https://acme.openai.azure.com".into(),
            crate::providers::ProviderDialect::AzureOpenAi {
                api_version: "2023-05-15".into(),
            },
        );
        let err = rejected(
            400,
            r#"{"error":{"code":"BadRequest","message":"Unrecognized request argument supplied: max_completion_tokens"}}"#,
        );
        let mut req = chat_req();
        let mut cfg = primary("azure-prod", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &azure,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("max_tokens"), Some(&json!(100)));
        assert_eq!(cfg.max_tokens, None);
    }

    #[test]
    fn azure_refusing_any_other_param_still_strips_it() {
        let azure = crate::providers::OpenAiProvider::with_dialect(
            reqwest::Client::new(),
            "https://acme.openai.azure.com".into(),
            crate::providers::ProviderDialect::AzureOpenAi {
                api_version: "2023-05-15".into(),
            },
        );
        let err = rejected(
            400,
            r#"{"error":{"code":"BadRequest","message":"Unrecognized request argument supplied: stream_options"}}"#,
        );
        let mut req = chat_req();
        req.extra.insert(
            "stream_options".to_string(),
            json!({ "include_usage": true }),
        );
        let mut cfg = primary("azure-prod", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &azure,
            &err,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(!req.extra.contains_key("stream_options"));
        assert_eq!(cfg.max_tokens, Some(100)); // the cap is not collateral
    }

    #[test]
    fn a_cap_refused_under_both_names_is_dropped_as_the_last_resort() {
        // Neither spelling is accepted, so there is nothing left to preserve the limit
        // with: the rename is followed by a drop, and each step is recorded.
        let provider = plain_provider();
        let mut req = chat_req();
        let mut cfg = primary("mistral", vec![]);
        let mut applied: Vec<ParamFix> = Vec::new();

        assert!(try_fix_param(
            &provider,
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(try_fix_param(
            &provider,
            &max_tokens_refused(),
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert!(!req.extra.contains_key("max_tokens"));
        assert!(!req.extra.contains_key("max_completion_tokens"));
        assert_eq!((req.max_tokens, cfg.max_tokens), (None, None));
        assert_eq!(
            applied,
            vec![
                ("max_completion_tokens".to_string(), Value::Null),
                ("max_tokens".to_string(), Value::Null),
            ]
        );
    }

    #[test]
    fn a_clamp_after_the_rename_updates_the_renamed_cap_only() {
        // After the rename the cap rides in `extra`. A ceiling the model then states must
        // land there, not in the named fields — which would bring `max_completion_tokens`
        // back onto the wire beside it.
        let provider = plain_provider();
        let mut req = chat_req();
        let mut cfg = primary("mistral", vec![]);
        cfg.max_tokens = Some(64000);
        let mut applied: Vec<ParamFix> = Vec::new();
        assert!(try_fix_param(
            &provider,
            &rejected(422, MISTRAL_BOTH_CAP_FIELDS),
            &mut req,
            &mut cfg,
            &mut applied
        ));

        let too_large = rejected(
            400,
            &json!({
                "error": {
                    "message": "max_tokens is too large: 64000. This model supports at most 16384 completion tokens, whereas you provided 64000.",
                    "type": "invalid_request_error",
                    "param": "max_tokens",
                    "code": "invalid_value"
                }
            })
            .to_string(),
        );
        assert!(try_fix_param(
            &provider,
            &too_large,
            &mut req,
            &mut cfg,
            &mut applied
        ));
        assert_eq!(req.extra.get("max_tokens"), Some(&json!(16384)));
        assert_eq!((req.max_tokens, cfg.max_tokens), (None, None));
        assert!(!req.extra.contains_key("max_completion_tokens"));
    }

    /// A Mistral-like custom provider: OpenAI-shaped bodies at `base_url`, resolved cap 100.
    fn mistral_primary(base_url: &str) -> ResolvedConfig {
        let mut p = primary("mistral", vec![]);
        p.model = "ministral-3b-latest".into();
        p.temperature = None;
        p.custom_endpoint = Some(crate::resolver::CustomEndpoint {
            base_url: base_url.into(),
            dialect: crate::providers::ProviderDialect::OpenAi,
        });
        p
    }

    #[tokio::test]
    async fn a_strict_endpoint_refusing_max_completion_tokens_is_retried_with_the_cap_as_max_tokens()
     {
        // The endpoint refuses the name the provider sends by default, in Mistral's 422
        // shape. The retry must carry the same limit under the other name — and only that
        // name, since a strict server rejects the pair.
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::Regex("max_completion_tokens".into()))
            .with_status(422)
            .with_header("content-type", "application/json")
            .with_body(MISTRAL_BOTH_CAP_FIELDS)
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/chat/completions")
            .match_request(|r| carries_only_cap(r, "max_tokens", 100))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .expect(1)
            .create_async()
            .await;

        let (resp, (provider, model)) = execute_chat(
            &reqwest::Client::new(),
            &GatewayConfig::default(),
            &mistral_primary(&server.url()),
            &chat_req(),
        )
        .await
        .unwrap();
        refused.assert_async().await;
        accepted.assert_async().await;
        assert_eq!(
            (provider.as_str(), model.as_str()),
            ("mistral", "ministral-3b-latest")
        );
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn a_strict_endpoint_refusing_max_completion_tokens_is_retried_when_streaming_too() {
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::Regex("max_completion_tokens".into()))
            .with_status(422)
            .with_header("content-type", "application/json")
            .with_body(MISTRAL_BOTH_CAP_FIELDS)
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/chat/completions")
            .match_request(|r| carries_only_cap(r, "max_tokens", 100))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .expect(1)
            .create_async()
            .await;

        let (_stream, (provider, _)) = execute_chat_stream(
            &reqwest::Client::new(),
            &GatewayConfig::default(),
            &mistral_primary(&server.url()),
            &chat_req(),
            &mut AttemptLog::default(),
        )
        .await
        .unwrap();
        refused.assert_async().await;
        accepted.assert_async().await;
        assert_eq!(provider, "mistral");
    }

    #[tokio::test]
    async fn an_unknown_field_is_dropped_and_retried_without_touching_the_default_cap() {
        let mut server = mockito::Server::new_async().await;
        let refused = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "definitely_not_a_param": 1 }),
            ))
            .with_status(422)
            .with_header("content-type", "application/json")
            .with_body(MISTRAL_UNKNOWN_FIELD)
            .expect(1)
            .create_async()
            .await;
        let accepted = server
            .mock("POST", "/chat/completions")
            .match_request(|r| {
                carries_only_cap(r, "max_completion_tokens", 100)
                    && r.utf8_lossy_body()
                        .is_ok_and(|body| !body.contains("definitely_not_a_param"))
            })
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .expect(1)
            .create_async()
            .await;

        let mut req = chat_req();
        req.extra
            .insert("definitely_not_a_param".to_string(), json!(1));
        execute_chat(
            &reqwest::Client::new(),
            &GatewayConfig::default(),
            &mistral_primary(&server.url()),
            &req,
        )
        .await
        .unwrap();
        refused.assert_async().await;
        accepted.assert_async().await;
    }

    #[tokio::test]
    async fn a_nested_extra_forbidden_is_surfaced_without_a_retry() {
        let nested = r#"{"object":"error","message":{"detail":[{"type":"extra_forbidden","loc":["body","messages",0,"unknown"],"msg":"Extra inputs are not permitted"}]},"type":"invalid_request_error","param":null,"code":null,"raw_status_code":422}"#;
        let mut server = mockito::Server::new_async().await;
        let only_call = server
            .mock("POST", "/chat/completions")
            .with_status(422)
            .with_header("content-type", "application/json")
            .with_body(nested)
            .expect(1)
            .create_async()
            .await;

        let result = execute_chat(
            &reqwest::Client::new(),
            &GatewayConfig::default(),
            &mistral_primary(&server.url()),
            &chat_req(),
        )
        .await;
        only_call.assert_async().await; // exactly one request: nothing was dropped and retried
        assert!(result.is_err());
    }

    /// A provider that accepts the connection and never answers costs each attempt its
    /// read timeout. Three attempts at 700 ms would be 2.1 s; the shared 1 s deadline ends
    /// the chain part-way through the second.
    #[tokio::test]
    async fn a_stalled_provider_is_bounded_once_across_all_attempts() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        tokio::spawn(async move {
            // Hold every socket open and silent.
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                seen.fetch_add(1, Ordering::SeqCst);
                held.push(socket);
            }
        });
        let cfg = GatewayConfig {
            openai_api_base: base,
            platform_openai_api_key: "sk-platform".into(),
            provider_timeout_secs: 1,
            ..Default::default()
        };
        let mut primary = primary("openai", vec!["openai/gpt-4o-mini", "openai/gpt-4o"]);
        primary.temperature = None;
        primary.max_tokens = None;
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let http = crate::provider_client(std::time::Duration::from_millis(700));

        let started = std::time::Instant::now();
        let err = execute_chat(&http, &cfg, &primary, &req).await.unwrap_err();
        let elapsed = started.elapsed();

        assert!(
            err.to_string().contains("across all attempts"),
            "expected the chain deadline, got {err}"
        );
        assert_eq!(err.status(), axum::http::StatusCode::BAD_GATEWAY);
        assert!(
            elapsed < std::time::Duration::from_millis(1600),
            "{elapsed:?}"
        );
        // The fallback did run — the deadline, not the read timeout, ended the chain.
        assert!(connections.load(Ordering::SeqCst) >= 2);
    }

    /// The compact-tools re-send runs a second chain against the first one's deadline, so
    /// a request whose first chain spent the budget gets no second budget.
    #[tokio::test]
    async fn a_second_chain_on_a_spent_deadline_ends_at_once() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let cfg = GatewayConfig {
            openai_api_base: base,
            provider_timeout_secs: 1,
            ..Default::default()
        };
        let primary = primary("openai", vec![]);
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let http = reqwest::Client::new();
        let deadline = provider_deadline(&cfg);

        let mut attempts = AttemptLog::default();
        let first = execute_chat_by(&http, &cfg, &primary, &req, deadline, &mut attempts).await;
        assert!(first.is_err());
        // The attempt the deadline cut off held the request at the provider: a failed call.
        let cut_off = attempts.take_failed();
        assert_eq!(cut_off.len(), 1);
        assert_eq!(cut_off[0].failure.class, "timeout");
        let started = std::time::Instant::now();
        let second = execute_chat_by(&http, &cfg, &primary, &req, deadline, &mut attempts).await;

        let err = second.unwrap_err();
        assert!(err.to_string().contains("across all attempts"), "{err}");
        assert!(
            attempts.take_failed().is_empty(),
            "a spent budget sends nothing"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "{:?}",
            started.elapsed()
        );
    }

    /// A primary that answers 503 and a fallback that succeeds are two calls: the failed one
    /// is left in the log for the caller to bill, the success is returned as before.
    #[tokio::test]
    async fn a_failed_primary_before_a_successful_fallback_is_logged_as_its_own_call() {
        let mut openai = mockito::Server::new_async().await;
        openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "model": "primary-model" }),
            ))
            .with_status(503)
            .with_body("overloaded")
            .create_async()
            .await;
        openai
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(json!({ "model": "backup" })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "x", "object": "chat.completion", "created": 1, "model": "backup",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 3, "completion_tokens": 1, "total_tokens": 4 }
                })
                .to_string(),
            )
            .create_async()
            .await;
        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            ..Default::default()
        };
        let primary = primary("openai", vec!["openai/backup"]);
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let mut attempts = AttemptLog::default();

        let (resp, (_, model)) = execute_chat_by(
            &reqwest::Client::new(),
            &cfg,
            &primary,
            &req,
            provider_deadline(&cfg),
            &mut attempts,
        )
        .await
        .unwrap();

        assert_eq!(model, "backup");
        assert_eq!(resp.usage.and_then(|u| u.prompt_tokens), Some(3));
        let failed = attempts.take_failed();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(failed[0].model, "primary-model");
        assert_eq!(failed[0].failure.class, "status");
        assert_eq!(failed[0].failure.http_status, Some(503));
    }

    /// A chain where every attempt fails leaves one failed call per attempt, non-streaming
    /// (429 then 500) and streaming (a 503 before any chunk) alike.
    #[tokio::test]
    async fn an_exhausted_chain_logs_every_failed_attempt() {
        let mut openai = mockito::Server::new_async().await;
        for (model, status) in [("primary-model", 429), ("backup", 500)] {
            openai
                .mock("POST", "/chat/completions")
                .match_body(mockito::Matcher::PartialJson(json!({ "model": model })))
                .with_status(status)
                .with_body("upstream error")
                .create_async()
                .await;
        }
        let cfg = GatewayConfig {
            openai_api_base: openai.url(),
            ..Default::default()
        };
        let primary = primary("openai", vec!["openai/backup"]);
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let http = reqwest::Client::new();

        let mut attempts = AttemptLog::default();
        let err = execute_chat_by(
            &http,
            &cfg,
            &primary,
            &req,
            provider_deadline(&cfg),
            &mut attempts,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::BAD_GATEWAY);
        let statuses: Vec<_> = attempts
            .take_failed()
            .into_iter()
            .map(|f| (f.model, f.failure.http_status))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("primary-model".to_string(), Some(429)),
                ("backup".to_string(), Some(500))
            ]
        );

        let mut streamed = AttemptLog::default();
        let only_primary = ResolvedConfig {
            fallback_models: Vec::new(),
            ..primary
        };
        let mut stream_server = mockito::Server::new_async().await;
        stream_server
            .mock("POST", "/chat/completions")
            .with_status(503)
            .with_body("overloaded")
            .create_async()
            .await;
        let stream_cfg = GatewayConfig {
            openai_api_base: stream_server.url(),
            ..Default::default()
        };
        let streaming_req = ChatRequest {
            stream: Some(true),
            ..req
        };
        assert!(
            execute_chat_stream(
                &http,
                &stream_cfg,
                &only_primary,
                &streaming_req,
                &mut streamed
            )
            .await
            .is_err()
        );
        let failed = streamed.take_failed();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].failure.http_status, Some(503));
    }

    /// An audio part routed to Anthropic is refused by the spoke before any request
    /// leaves, and the caller gets a 400 naming why — not a 502 its SDK would retry.
    #[tokio::test]
    async fn input_the_provider_cannot_accept_is_400_and_never_sent() {
        let mut anthropic = mockito::Server::new_async().await;
        let never_called = anthropic
            .mock("POST", "/messages")
            .expect(0)
            .create_async()
            .await;
        let cfg = GatewayConfig {
            anthropic_api_base: anthropic.url(),
            ..Default::default()
        };
        let req: ChatRequest = serde_json::from_value(json!({ "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": "what is the code?" },
                { "type": "input_audio", "input_audio": { "data": "UklGRg==", "format": "wav" } }
            ]
        }] }))
        .unwrap();
        let err = execute_chat(
            &reqwest::Client::new(),
            &cfg,
            &primary("anthropic", vec![]),
            &req,
        )
        .await
        .unwrap_err();
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert!(
            err.to_string()
                .contains("Anthropic does not accept this input"),
            "{err}"
        );
        assert!(err.to_string().contains("input_audio"), "{err}");
        never_called.assert_async().await;
    }
}
