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
