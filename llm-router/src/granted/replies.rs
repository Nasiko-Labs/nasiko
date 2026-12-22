//! What a call on a granted key gets back from the provider.
//!
//! The provider's account is not the caller's to see: its limits, its balance and its
//! organization belong to whoever granted the key. So a provider failure on a granted call is
//! sorted by what it says ([`ProviderVerdict`]) and worded here; only an answer that describes the
//! request alone, which a client acts on (a prompt that is too long), passes through as the
//! provider gave it. No reply carries the provider's account headers ([`strip_account_headers`]).

use axum::http::header::RETRY_AFTER;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use serde_json::Value;

use crate::error::GatewayError;
use crate::grants::{KeyFailure, KeyGrantRef, KeyGrants};
use crate::providers::{KeyOwner, ProviderError, rejected_key_error};

const KEY_REJECTED: &str =
    "The model provider rejected a key your organization granted. Ask an administrator.";
const ACCOUNT_OUT_OF_CREDIT: &str = "The model provider account behind the key your organization \
     granted cannot take calls right now. Ask an administrator.";
const RATE_LIMITED: &str = "The model provider is limiting requests. Try again shortly.";
const NEUTRAL: &str = "The model provider could not serve this request.";
/// The `error.code` of a prompt past the model's window. It describes the request alone, so a
/// stream's failure event keeps it and a client shortens its context.
pub(crate) const CONTEXT_LENGTH_EXCEEDED: &str = "context_length_exceeded";
pub(crate) const CONTEXT_TOO_LONG: &str =
    "The conversation is too long for the model. Shorten it and try again.";

/// What a provider's failure says, whichever provider sent it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ProviderVerdict {
    /// The provider refuses the key itself.
    KeyRejected,
    /// The key's account can no longer pay for calls.
    OutOfCredit,
    /// A rate limit, with the provider's own `Retry-After`.
    RateLimited { retry_after: Option<HeaderValue> },
    /// A 403 that is neither of the above: the account may lack a model or a region, and any
    /// caller can trigger that at will, so it marks nothing.
    Forbidden,
    /// Any other 4xx: it describes the request, not the account.
    RequestError,
    /// The provider failed.
    Upstream5xx,
}

/// `error.code` values OpenAI sends with a 429 when the account's spend, not the call rate, is
/// the limit.
const OPENAI_SPENT_CODES: [&str; 5] = [
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "api_key_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
];

pub(crate) fn classify_openai(status: u16, headers: &HeaderMap, body: &str) -> ProviderVerdict {
    if status == 429 {
        let body = json_body(body);
        let spent = text_at(&body, "/error/type") == Some("insufficient_quota")
            || text_at(&body, "/error/code").is_some_and(|code| OPENAI_SPENT_CODES.contains(&code));
        if spent {
            return ProviderVerdict::OutOfCredit;
        }
    }
    by_status(status, headers)
}

pub(crate) fn classify_anthropic(status: u16, headers: &HeaderMap, body: &str) -> ProviderVerdict {
    let body = json_body(body);
    let account_refused = status == 402 || text_at(&body, "/error/type") == Some("billing_error");
    let spend_limit = status == 429
        && text_at(&body, "/error/details/error_code") == Some("enforced_spend_limit_reached");
    if account_refused || spend_limit {
        return ProviderVerdict::OutOfCredit;
    }
    by_status(status, headers)
}

/// A Gemini spend limit arrives as the same 429 as a rate limit, so only the 402 is told apart.
pub(crate) fn classify_gemini(status: u16, headers: &HeaderMap, body: &str) -> ProviderVerdict {
    if status == 402 {
        return ProviderVerdict::OutOfCredit;
    }
    // Gemini answers a bad key with a 400 where the others send a 401.
    if status == 400 && gemini_names_a_bad_key(body) {
        return ProviderVerdict::KeyRejected;
    }
    by_status(status, headers)
}

const GEMINI_BAD_KEY_MESSAGE: &str = "API key not valid";

/// Whether Gemini's 400 is about the key, read from the fields Gemini sets and not by searching the
/// body: a 400 quotes the request, so any caller could put the words in it, and this verdict marks
/// the key. `body` is the error's JSON, or only its message when the error came inside a stream.
fn gemini_names_a_bad_key(body: &str) -> bool {
    let parsed = json_body(body);
    let by_reason = parsed
        .pointer("/error/details")
        .and_then(Value::as_array)
        .is_some_and(|details| {
            details
                .iter()
                .any(|detail| text_at(detail, "/reason") == Some("API_KEY_INVALID"))
        });
    let message = text_at(&parsed, "/error/message").unwrap_or(body);
    by_reason || message.starts_with(GEMINI_BAD_KEY_MESSAGE)
}

pub(crate) fn classify_openrouter(status: u16, headers: &HeaderMap, body: &str) -> ProviderVerdict {
    // A 402 with a `Retry-After` is not told apart from any other 4xx.
    let out_of_funds = status == 402 && !headers.contains_key(RETRY_AFTER);
    let key_limit = status == 403 && {
        let body = json_body(body);
        text_at(&body, "/error/metadata/limit_source").is_some_and(names_a_budget_or_key_limit)
    };
    if out_of_funds || key_limit {
        return ProviderVerdict::OutOfCredit;
    }
    by_status(status, headers)
}

/// The verdicts every provider shares, for a failure that none of its own signals claimed.
fn by_status(status: u16, headers: &HeaderMap) -> ProviderVerdict {
    match status {
        401 => ProviderVerdict::KeyRejected,
        403 => ProviderVerdict::Forbidden,
        429 => ProviderVerdict::RateLimited {
            retry_after: headers.get(RETRY_AFTER).cloned(),
        },
        500.. => ProviderVerdict::Upstream5xx,
        _ => ProviderVerdict::RequestError,
    }
}

fn classify(provider: &str, status: u16, headers: &HeaderMap, body: &str) -> ProviderVerdict {
    match provider {
        "openai" => classify_openai(status, headers, body),
        "anthropic" => classify_anthropic(status, headers, body),
        "gemini" => classify_gemini(status, headers, body),
        "openrouter" => classify_openrouter(status, headers, body),
        _ => by_status(status, headers),
    }
}

fn names_a_budget_or_key_limit(limit_source: &str) -> bool {
    let limit_source = limit_source.to_ascii_lowercase();
    limit_source.contains("budget") || limit_source.contains("key")
}

fn json_body(body: &str) -> Value {
    serde_json::from_str(body).unwrap_or(Value::Null)
}

fn text_at<'a>(body: &'a Value, pointer: &str) -> Option<&'a str> {
    body.pointer(pointer)?.as_str()
}

/// The gateway's reply to a provider's failure on a granted call, or `None` when the provider's
/// own describes only the request and passes through. `body` is the provider's, as text.
pub(crate) fn reply(
    provider: &str,
    status: u16,
    headers: &HeaderMap,
    body: &str,
) -> Option<GatewayError> {
    verdict_error(classify(provider, status, headers, body))
}

/// The gateway's words for a verdict, or `None` for a [`ProviderVerdict::RequestError`].
fn verdict_error(verdict: ProviderVerdict) -> Option<GatewayError> {
    Some(match verdict {
        ProviderVerdict::KeyRejected => GatewayError::GrantedProvider {
            status: StatusCode::BAD_GATEWAY,
            message: KEY_REJECTED,
            key_failure: Some(KeyFailure::Rejected),
            retry_after: None,
        },
        ProviderVerdict::OutOfCredit => GatewayError::GrantedProvider {
            status: StatusCode::BAD_GATEWAY,
            message: ACCOUNT_OUT_OF_CREDIT,
            key_failure: Some(KeyFailure::OutOfCredit),
            retry_after: None,
        },
        ProviderVerdict::RateLimited { retry_after } => GatewayError::GrantedProvider {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: RATE_LIMITED,
            key_failure: None,
            retry_after,
        },
        ProviderVerdict::Forbidden | ProviderVerdict::Upstream5xx => neutral(),
        ProviderVerdict::RequestError => return None,
    })
}

/// A native Responses stream's own `response.failed` or `error` event, in the gateway's words.
/// The event has no status line, so what it says is read from its `error.code`.
pub(crate) fn stream_event_reply(code: Option<&str>) -> GatewayError {
    let verdict = match code {
        Some("invalid_api_key") => ProviderVerdict::KeyRejected,
        Some("insufficient_quota") => ProviderVerdict::OutOfCredit,
        Some(code) if OPENAI_SPENT_CODES.contains(&code) => ProviderVerdict::OutOfCredit,
        Some("rate_limit_exceeded") => ProviderVerdict::RateLimited { retry_after: None },
        _ => ProviderVerdict::Upstream5xx,
    };
    verdict_error(verdict).unwrap_or_else(neutral)
}

fn neutral() -> GatewayError {
    GatewayError::GrantedProvider {
        status: StatusCode::BAD_GATEWAY,
        message: NEUTRAL,
        key_failure: None,
        retry_after: None,
    }
}

/// A provider's failure on a granted call as the caller gets it: in the gateway's words when it
/// concerns the account, the provider's own when it describes the request. The key is marked
/// when the answer was about it.
pub(crate) async fn granted_error(
    keys: &dyn KeyGrants,
    reference: KeyGrantRef,
    provider: &str,
    error: ProviderError,
) -> GatewayError {
    let reworded =
        rejected_key_error(&error, provider, KeyOwner::Granted).unwrap_or_else(|| error.into());
    mark_failed_key(keys, reference, &reworded).await;
    reworded
}

/// A provider's failure inside a granted call's stream, always in the gateway's words: the
/// status line was sent long ago, so there is no request error to pass through.
pub(crate) async fn stream_failure(
    keys: &dyn KeyGrants,
    reference: KeyGrantRef,
    provider: &str,
    error: &ProviderError,
) -> GatewayError {
    let reworded = rejected_key_error(error, provider, KeyOwner::Granted).unwrap_or_else(neutral);
    mark_failed_key(keys, reference, &reworded).await;
    reworded
}

/// Tells the keeper of a grant that the provider's answer was about its key. Awaited inline: it
/// runs only on a failure, and the reply does not wait on anything slower than the call that failed.
pub(crate) async fn mark_failed_key(
    keys: &dyn KeyGrants,
    reference: KeyGrantRef,
    error: &GatewayError,
) {
    if let Some(failure) = error.key_failure() {
        keys.key_failed(reference, failure).await;
    }
}

/// Headers that name the provider's account or report its limits, whichever provider sent them.
const ACCOUNT_HEADERS: [&str; 4] = [
    "openai-organization",
    "openai-project",
    "anthropic-organization-id",
    // Kept only on a 429, where `reply` sets it from the verdict.
    "retry-after",
];
const ACCOUNT_HEADER_PREFIXES: [&str; 4] = [
    "x-ratelimit-",
    "anthropic-ratelimit-",
    // Codex's usage windows.
    "x-codex-primary-",
    "x-codex-secondary-",
];

/// Removes the provider's account and rate-limit headers from a reply to a granted call,
/// successful ones included.
pub(crate) fn strip_account_headers(headers: &mut HeaderMap) {
    let account: Vec<HeaderName> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            ACCOUNT_HEADERS.contains(&name)
                || ACCOUNT_HEADER_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .cloned()
        .collect();
    for name in account {
        headers.remove(name);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use axum::response::IntoResponse;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::grants::{GrantAnswer, GrantChoices, GrantOutlook, GrantRequest};

    const PROVIDERS: [&str; 4] = ["openai", "anthropic", "gemini", "openrouter"];

    fn none() -> HeaderMap {
        HeaderMap::new()
    }

    fn with_retry_after(seconds: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(RETRY_AFTER, HeaderValue::from_str(seconds).unwrap());
        headers
    }

    fn verdict(provider: &str, status: u16, headers: &HeaderMap, body: Value) -> ProviderVerdict {
        classify(provider, status, headers, &body.to_string())
    }

    fn rate_limited(retry_after: Option<&str>) -> ProviderVerdict {
        ProviderVerdict::RateLimited {
            retry_after: retry_after.map(|seconds| HeaderValue::from_str(seconds).unwrap()),
        }
    }

    // ── TRD 8.5 signal table: OpenAI ─────────────────────────────────────────────────────────

    #[test]
    fn openai_429_with_error_type_insufficient_quota_is_out_of_credit() {
        let body = json!({"error": {"type": "insufficient_quota", "code": "x", "message": "You exceeded your current quota"}});
        assert_eq!(
            verdict("openai", 429, &none(), body),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn openai_429_with_a_spend_error_code_is_out_of_credit() {
        for code in [
            "credit_balance_exhausted",
            "organization_spend_limit_exceeded",
            "project_spend_limit_exceeded",
            "api_key_spend_limit_exceeded",
            "organization_usage_limit_exceeded",
        ] {
            let body = json!({"error": {"type": "invalid_request_error", "code": code}});
            assert_eq!(
                verdict("openai", 429, &none(), body),
                ProviderVerdict::OutOfCredit,
                "{code}"
            );
        }
    }

    #[test]
    fn openai_429_that_is_a_rate_limit_keeps_its_retry_after() {
        let body = json!({"error": {"type": "tokens", "code": "rate_limit_exceeded",
            "message": "Rate limit reached for gpt-4o in organization org-secret"}});
        assert_eq!(
            verdict("openai", 429, &with_retry_after("7"), body),
            rate_limited(Some("7"))
        );
    }

    #[test]
    fn openai_spend_codes_are_read_only_on_a_429() {
        // A 400 that quotes the words is the request's business, not the account's.
        let body = json!({"error": {"type": "insufficient_quota", "code": "insufficient_quota"}});
        assert_eq!(
            verdict("openai", 400, &none(), body),
            ProviderVerdict::RequestError
        );
    }

    // ── Anthropic ────────────────────────────────────────────────────────────────────────────

    #[test]
    fn anthropic_402_is_out_of_credit() {
        let body = json!({"type": "error", "error": {"type": "billing_error", "message": "x"}});
        assert_eq!(
            verdict("anthropic", 402, &none(), body),
            ProviderVerdict::OutOfCredit
        );
        // Whatever the body says.
        assert_eq!(
            classify("anthropic", 402, &none(), "not json"),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn anthropic_error_type_billing_error_is_out_of_credit() {
        let body = json!({"type": "error", "error": {"type": "billing_error", "message": "x"}});
        assert_eq!(
            verdict("anthropic", 400, &none(), body),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn anthropic_429_with_enforced_spend_limit_reached_is_out_of_credit() {
        let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "x",
            "details": {"error_code": "enforced_spend_limit_reached"}}});
        assert_eq!(
            verdict("anthropic", 429, &none(), body),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn anthropic_429_that_is_a_rate_limit_keeps_its_retry_after() {
        let body = json!({"type": "error", "error": {"type": "rate_limit_error", "message": "x"}});
        assert_eq!(
            verdict("anthropic", 429, &with_retry_after("30"), body),
            rate_limited(Some("30"))
        );
    }

    // ── Gemini ───────────────────────────────────────────────────────────────────────────────

    #[test]
    fn gemini_402_is_out_of_credit() {
        let body = json!({"error": {"code": 402, "message": "x"}});
        assert_eq!(
            verdict("gemini", 402, &none(), body),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn gemini_400_for_a_bad_key_is_key_rejected() {
        let by_reason = json!({"error": {"code": 400, "status": "INVALID_ARGUMENT",
            "message": "something else", "details": [{"reason": "API_KEY_INVALID"}]}});
        assert_eq!(
            verdict("gemini", 400, &none(), by_reason),
            ProviderVerdict::KeyRejected
        );
        let by_message = json!({"error": {"code": 400,
            "message": "API key not valid. Please pass a valid API key."}});
        assert_eq!(
            verdict("gemini", 400, &none(), by_message),
            ProviderVerdict::KeyRejected
        );
        // Inside a stream the adapter keeps only the message.
        assert_eq!(
            classify(
                "gemini",
                400,
                &none(),
                "API key not valid. Please pass a valid API key."
            ),
            ProviderVerdict::KeyRejected
        );
    }

    #[test]
    fn gemini_400_that_only_quotes_the_words_does_not_mark_the_key() {
        // A 400 echoes the request, so any caller could put the words in it.
        for body in [
            json!({"error": {"code": 400, "message": "Unsupported MIME type: audio/API_KEY_INVALID"}}),
            json!({"error": {"code": 400, "message": "Invalid value at 'x': API key not valid"}}),
        ] {
            assert_eq!(
                verdict("gemini", 400, &none(), body),
                ProviderVerdict::RequestError
            );
        }
        assert_eq!(
            classify(
                "gemini",
                400,
                &none(),
                "Unsupported MIME type: audio/API_KEY_INVALID"
            ),
            ProviderVerdict::RequestError
        );
    }

    #[test]
    fn gemini_429_is_a_rate_limit_even_when_it_is_a_spend_limit() {
        // Gemini reports a spend limit as the same 429 as a rate limit: not told apart.
        let body = json!({"error": {"code": 429, "status": "RESOURCE_EXHAUSTED",
            "message": "You exceeded your current quota"}});
        assert_eq!(
            verdict("gemini", 429, &with_retry_after("12"), body),
            rate_limited(Some("12"))
        );
    }

    // ── OpenRouter ───────────────────────────────────────────────────────────────────────────

    #[test]
    fn openrouter_402_with_no_retry_after_is_out_of_credit() {
        let body = json!({"error": {"code": 402, "message": "Payment required"}});
        assert_eq!(
            verdict("openrouter", 402, &none(), body),
            ProviderVerdict::OutOfCredit
        );
    }

    #[test]
    fn openrouter_402_with_a_retry_after_is_not_told_apart_from_any_4xx() {
        let body = json!({"error": {"code": 402, "message": "x"}});
        assert_eq!(
            verdict("openrouter", 402, &with_retry_after("5"), body),
            ProviderVerdict::RequestError
        );
    }

    #[test]
    fn openrouter_403_naming_a_budget_or_key_limit_is_out_of_credit() {
        for source in ["budget", "key", "Key Limit", "org_budget", "api_key_limit"] {
            let body = json!({"error": {"code": 403, "message": "x",
                "metadata": {"limit_source": source}}});
            assert_eq!(
                verdict("openrouter", 403, &none(), body),
                ProviderVerdict::OutOfCredit,
                "{source}"
            );
        }
    }

    #[test]
    fn openrouter_403_naming_no_limit_is_forbidden() {
        for body in [
            json!({"error": {"code": 403, "message": "x", "metadata": {"limit_source": "region"}}}),
            json!({"error": {"code": 403, "message": "model not permitted"}}),
        ] {
            assert_eq!(
                verdict("openrouter", 403, &none(), body),
                ProviderVerdict::Forbidden
            );
        }
    }

    // ── the rows every provider shares ───────────────────────────────────────────────────────

    #[test]
    fn a_401_is_a_rejected_key_on_every_provider() {
        for provider in PROVIDERS {
            assert_eq!(
                classify(provider, 401, &none(), r#"{"error":{"message":"bad key"}}"#),
                ProviderVerdict::KeyRejected,
                "{provider}"
            );
        }
    }

    #[test]
    fn a_403_that_is_none_of_the_above_is_forbidden_on_every_provider() {
        for provider in PROVIDERS {
            assert_eq!(
                classify(
                    provider,
                    403,
                    &none(),
                    r#"{"error":{"message":"no access to model"}}"#
                ),
                ProviderVerdict::Forbidden,
                "{provider}"
            );
        }
    }

    #[test]
    fn a_429_is_a_rate_limit_with_the_providers_retry_after_on_every_provider() {
        for provider in PROVIDERS {
            assert_eq!(
                classify(provider, 429, &with_retry_after("9"), "{}"),
                rate_limited(Some("9")),
                "{provider}"
            );
            assert_eq!(
                classify(provider, 429, &none(), "{}"),
                rate_limited(None),
                "{provider}"
            );
        }
    }

    #[test]
    fn a_5xx_is_an_upstream_failure_on_every_provider() {
        for provider in PROVIDERS {
            for status in [500, 502, 503, 529] {
                assert_eq!(
                    classify(provider, status, &none(), "boom"),
                    ProviderVerdict::Upstream5xx,
                    "{provider} {status}"
                );
            }
        }
    }

    #[test]
    fn any_other_4xx_describes_the_request_on_every_provider() {
        for provider in PROVIDERS {
            for status in [400, 404, 409, 413, 422] {
                assert_eq!(
                    classify(
                        provider,
                        status,
                        &none(),
                        r#"{"error":{"message":"too long"}}"#
                    ),
                    ProviderVerdict::RequestError,
                    "{provider} {status}"
                );
            }
        }
    }

    #[test]
    fn a_provider_with_no_signals_of_its_own_is_read_by_status_alone() {
        assert_eq!(
            classify("vertex", 401, &none(), ""),
            ProviderVerdict::KeyRejected
        );
        assert_eq!(
            classify("vertex", 400, &none(), ""),
            ProviderVerdict::RequestError
        );
    }

    // ── what the caller is told ──────────────────────────────────────────────────────────────

    fn gateway_reply(provider: &str, status: u16, headers: &HeaderMap, body: &str) -> GatewayError {
        reply(provider, status, headers, body)
            .unwrap_or_else(|| panic!("{provider} {status} should be reworded"))
    }

    async fn body_of(error: GatewayError) -> (StatusCode, HeaderMap, Value) {
        let response = error.into_response();
        let (parts, body) = response.into_parts();
        let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        (
            parts.status,
            parts.headers,
            serde_json::from_slice(&bytes).unwrap(),
        )
    }

    #[tokio::test]
    async fn a_rejected_key_answers_502_with_its_own_code_and_marks_it_rejected() {
        for provider in PROVIDERS {
            let error = gateway_reply(
                provider,
                401,
                &none(),
                r#"{"error":{"message":"Incorrect API key provided: sk-live-secret"}}"#,
            );
            assert_eq!(
                error.key_failure(),
                Some(KeyFailure::Rejected),
                "{provider}"
            );
            let (status, _, body) = body_of(error).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{provider}");
            assert_eq!(body["error"]["code"], "provider_key_rejected", "{provider}");
            let message = body["error"]["message"].as_str().unwrap();
            assert!(message.contains("rejected a key"), "{message}");
            assert!(message.contains("Ask an administrator"), "{message}");
            assert!(!message.contains("sk-live-secret"), "{message}");
        }
    }

    #[tokio::test]
    async fn a_spent_account_answers_502_with_its_own_code_and_marks_it_out_of_credit() {
        let cases = [
            (
                "openai",
                429,
                r#"{"error":{"type":"insufficient_quota","message":"org-secret is out"}}"#,
            ),
            (
                "anthropic",
                402,
                r#"{"error":{"type":"billing_error","message":"org-secret is out"}}"#,
            ),
            (
                "gemini",
                402,
                r#"{"error":{"message":"org-secret is out"}}"#,
            ),
            (
                "openrouter",
                402,
                r#"{"error":{"message":"org-secret is out"}}"#,
            ),
        ];
        for (provider, status, body) in cases {
            let error = gateway_reply(provider, status, &none(), body);
            assert_eq!(
                error.key_failure(),
                Some(KeyFailure::OutOfCredit),
                "{provider}"
            );
            let (status, _, body) = body_of(error).await;
            // Neither a 402 (a Budget is used up) nor a 429 (retry).
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{provider}");
            assert_eq!(
                body["error"]["code"], "provider_account_out_of_credit",
                "{provider}"
            );
            assert!(
                !body.to_string().contains("org-secret"),
                "{provider}: {body}"
            );
        }
    }

    #[tokio::test]
    async fn a_plain_403_and_a_5xx_answer_502_with_neutral_text_and_mark_nothing() {
        for provider in PROVIDERS {
            for status in [403, 500, 503] {
                let error = gateway_reply(
                    provider,
                    status,
                    &none(),
                    r#"{"error":{"message":"org-secret lacks region"}}"#,
                );
                assert_eq!(error.key_failure(), None, "{provider} {status}");
                let (status_out, _, body) = body_of(error).await;
                assert_eq!(status_out, StatusCode::BAD_GATEWAY, "{provider} {status}");
                assert_eq!(body["error"]["message"], NEUTRAL, "{provider} {status}");
                assert!(
                    !body.to_string().contains("org-secret"),
                    "{provider} {status}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_429_keeps_its_status_and_retry_after_with_the_gateways_own_text() {
        for provider in PROVIDERS {
            let error = gateway_reply(
                provider,
                429,
                &with_retry_after("11"),
                r#"{"error":{"message":"Rate limit reached in organization org-secret: Limit 30000"}}"#,
            );
            assert_eq!(error.key_failure(), None, "{provider}");
            let (status, headers, body) = body_of(error).await;
            assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{provider}");
            assert_eq!(headers[RETRY_AFTER], "11", "{provider}");
            assert_eq!(body["error"]["message"], RATE_LIMITED, "{provider}");
            assert!(!body.to_string().contains("org-secret"), "{provider}");
        }
    }

    #[test]
    fn a_429_with_no_retry_after_sends_none() {
        let error = gateway_reply("openai", 429, &none(), "{}");
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(!response.headers().contains_key(RETRY_AFTER));
    }

    #[test]
    fn a_failure_that_describes_the_request_is_not_reworded() {
        for provider in PROVIDERS {
            for status in [400, 404, 413, 422] {
                assert!(
                    reply(
                        provider,
                        status,
                        &none(),
                        r#"{"error":{"code":"context_length_exceeded"}}"#
                    )
                    .is_none(),
                    "{provider} {status} passes through"
                );
            }
        }
    }

    // ── a stream's own failure event (the Responses route) ───────────────────────────────────

    #[test]
    fn a_failure_event_is_worded_from_its_error_code() {
        let key = |code| stream_event_reply(code).key_failure();
        assert_eq!(key(Some("invalid_api_key")), Some(KeyFailure::Rejected));
        assert_eq!(
            key(Some("insufficient_quota")),
            Some(KeyFailure::OutOfCredit)
        );
        for code in OPENAI_SPENT_CODES {
            assert_eq!(key(Some(code)), Some(KeyFailure::OutOfCredit), "{code}");
        }
        // A rate limit and anything else mark nothing.
        assert_eq!(key(Some("rate_limit_exceeded")), None);
        assert_eq!(key(Some("server_error")), None);
        assert_eq!(key(None), None);
        assert_eq!(
            stream_event_reply(Some("rate_limit_exceeded")).status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            stream_event_reply(Some("server_error")).status(),
            StatusCode::BAD_GATEWAY
        );
        assert_eq!(stream_event_reply(None).to_string(), NEUTRAL);
    }

    // ── headers ──────────────────────────────────────────────────────────────────────────────

    #[test]
    fn the_providers_account_headers_are_removed_and_the_rest_kept() {
        let mut headers = HeaderMap::new();
        for name in [
            "openai-organization",
            "openai-project",
            "anthropic-organization-id",
            "retry-after",
            "x-ratelimit-limit-requests",
            "x-ratelimit-remaining-tokens",
            "anthropic-ratelimit-requests-limit",
            "anthropic-ratelimit-tokens-reset",
            "x-codex-primary-used-percent",
            "x-codex-secondary-reset-at",
        ] {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static("secret"),
            );
        }
        for name in [
            "content-type",
            "x-request-id",
            "openai-model",
            "x-codex-turn-state",
        ] {
            headers.insert(
                HeaderName::from_static(name),
                HeaderValue::from_static("kept"),
            );
        }
        strip_account_headers(&mut headers);
        let mut left: Vec<&str> = headers.keys().map(HeaderName::as_str).collect();
        left.sort_unstable();
        assert_eq!(
            left,
            [
                "content-type",
                "openai-model",
                "x-codex-turn-state",
                "x-request-id"
            ]
        );
    }

    // ── marking the key ──────────────────────────────────────────────────────────────────────

    /// Records what it is told about a key.
    #[derive(Default)]
    struct Keeper {
        told: Mutex<Vec<(KeyGrantRef, KeyFailure)>>,
    }

    #[async_trait]
    impl KeyGrants for Keeper {
        async fn grant_for(&self, _: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError> {
            Ok(GrantAnswer::NotGranted)
        }
        async fn outlook_for(
            &self,
            _: Uuid,
            _: Uuid,
            _: Option<&str>,
        ) -> Result<GrantOutlook, GatewayError> {
            Ok(GrantOutlook::NotGranted)
        }
        async fn choices_for(
            &self,
            _: Option<Uuid>,
            _: Uuid,
        ) -> Result<GrantChoices, GatewayError> {
            Ok(GrantChoices::None)
        }
        async fn key_failed(&self, reference: KeyGrantRef, failure: KeyFailure) {
            self.told.lock().unwrap().push((reference, failure));
        }
    }

    fn reference() -> KeyGrantRef {
        KeyGrantRef {
            grant_id: Uuid::from_u128(1),
            key_id: Uuid::from_u128(2),
        }
    }

    fn status_error(status: u16, body: &str) -> ProviderError {
        ProviderError::Status {
            status,
            message: body.into(),
            retryable: false,
            headers: Box::default(),
        }
    }

    #[tokio::test]
    async fn the_key_is_marked_once_and_only_for_an_answer_about_the_key() {
        let cases = [
            (401, "", Some(KeyFailure::Rejected)),
            (402, "", None), // openai: a 402 is not one of its signals
            (
                429,
                r#"{"error":{"type":"insufficient_quota"}}"#,
                Some(KeyFailure::OutOfCredit),
            ),
            (429, "{}", None),
            (403, "{}", None),
            (500, "{}", None),
            (400, "{}", None),
        ];
        for (status, body, expected) in cases {
            let keeper = Keeper::default();
            granted_error(&keeper, reference(), "openai", status_error(status, body)).await;
            let told = keeper.told.lock().unwrap().clone();
            let expected: Vec<_> = expected
                .map(|failure| (reference(), failure))
                .into_iter()
                .collect();
            assert_eq!(told, expected, "openai {status} {body}");
        }
    }

    #[tokio::test]
    async fn a_failure_that_describes_the_request_comes_back_in_the_providers_words() {
        let keeper = Keeper::default();
        let body = r#"{"error":{"code":"context_length_exceeded","message":"maximum context length is 128000 tokens"}}"#;
        let error = granted_error(&keeper, reference(), "openai", status_error(400, body)).await;
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert!(
            error.to_string().contains("maximum context length"),
            "{error}"
        );
        assert!(keeper.told.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failure_inside_a_stream_is_always_in_the_gateways_words() {
        // The status line was sent long ago, so even a 400 has no request error to pass through.
        let keeper = Keeper::default();
        let error = stream_failure(
            &keeper,
            reference(),
            "gemini",
            &status_error(400, "context too long for org-secret"),
        )
        .await;
        assert_eq!(error.to_string(), NEUTRAL);
        assert!(keeper.told.lock().unwrap().is_empty());

        let error = stream_failure(
            &keeper,
            reference(),
            "gemini",
            &ProviderError::Transport("connection reset by org-secret".into()),
        )
        .await;
        assert_eq!(error.to_string(), NEUTRAL);
        assert!(keeper.told.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_stream_that_ends_on_a_rejected_key_or_a_spent_account_marks_the_key() {
        let keeper = Keeper::default();
        stream_failure(
            &keeper,
            reference(),
            "gemini",
            &status_error(400, "API key not valid. Please pass a valid API key."),
        )
        .await;
        stream_failure(&keeper, reference(), "gemini", &status_error(402, "x")).await;
        assert_eq!(
            keeper.told.lock().unwrap().clone(),
            [
                (reference(), KeyFailure::Rejected),
                (reference(), KeyFailure::OutOfCredit)
            ]
        );
    }
}
