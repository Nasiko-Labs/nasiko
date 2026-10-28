//! Fixtures shared by the provider tests: response bodies captured verbatim from
//! `api.mistral.ai`, and a wire-level check on the outbound output cap.

use serde_json::{Value, json};

/// The smallest successful chat-completions body the providers will parse.
pub(crate) fn ok_completion() -> String {
    json!({
        "id": "chatcmpl-1", "object": "chat.completion", "model": "m",
        "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
        "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
    })
    .to_string()
}

/// Mistral's answer (HTTP 422) to an unknown request field, `definitely_not_a_param`.
pub(crate) const MISTRAL_UNKNOWN_FIELD: &str = r#"{"object":"error","message":{"detail":[{"type":"extra_forbidden","loc":["body","definitely_not_a_param"],"msg":"Extra inputs are not permitted","input":1}]},"type":"invalid_request_error","param":null,"code":null,"raw_status_code":422}"#;

/// Mistral's answer (HTTP 422) to `max_tokens` and `max_completion_tokens` sent together:
/// it objects to the second of the two.
pub(crate) const MISTRAL_BOTH_CAP_FIELDS: &str = r#"{"object":"error","message":{"detail":[{"type":"extra_forbidden","loc":["body","max_completion_tokens"],"msg":"Extra inputs are not permitted","input":50}]},"type":"invalid_request_error","param":null,"code":null,"raw_status_code":422}"#;

/// The output-cap field names a request body can carry.
const CAP_FIELDS: [&str; 2] = ["max_tokens", "max_completion_tokens"];

/// Whether an outbound request carries exactly one output-cap field, named `field` and set
/// to `cap`. A strict server rejects both names together, so "the right one" is not enough:
/// the other must be absent.
pub(crate) fn carries_only_cap(request: &mockito::Request, field: &str, cap: i64) -> bool {
    let Ok(body) = request.body() else {
        return false;
    };
    let Ok(body) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    let present: Vec<&str> = CAP_FIELDS
        .into_iter()
        .filter(|name| body.get(*name).is_some())
        .collect();
    present == [field] && body[field] == cap
}
