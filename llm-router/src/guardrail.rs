//! Chat-IR adapter over [`nasiko_content_guardrail`].
//!
//! The trait itself, its outcome/finding types and the built-in regex patterns live in the
//! standalone `nasiko-content-guardrail` crate — reusable wherever text needs a PII/secret
//! scan, not just here. This module is the one piece that is specific to this router: it
//! knows the shape of [`crate::ir::chat::Message`]'s `content` (a bare string, or an array of
//! parts carrying a `"text"` key) and walks it to build the batch
//! [`nasiko_content_guardrail::ContentGuardrail::scan_texts`] expects, then writes the
//! (possibly redacted) results back in place.
//!
//! Re-exported here so every existing call site (`ctx.content_guardrail`,
//! `crate::guardrail::GuardrailOutcome`, …) keeps working unchanged.

pub use nasiko_content_guardrail::{
    ContentGuardrail, GuardrailFinding, GuardrailOutcome, NoGuardrail, RuleAction,
};

use serde_json::Value;

use crate::ir::chat::{ChatRequest, ChatResponse, Message};

/// The usage row's `finish_reason` for a reply the provider answered (and billed) but a
/// guardrail refused to return.
pub(crate) const REJECTED_FINISH_REASON: &str = "content_guardrail_rejected";

/// Where one scanned text fragment came from, so [`apply_message_texts`] can write it back to
/// the exact spot [`collect_message_texts`] read it from.
enum TextLocation {
    /// The whole `content` was a bare string.
    Whole,
    /// `content` was an array; this is the text-bearing part's index.
    Part(usize),
}

/// Walks every message's `content` in order, collecting each text fragment (a bare string
/// content, or each `"text"`-bearing array part) into one flat batch, alongside where each one
/// came from. The order is deterministic — this crate's own iteration order — so
/// [`apply_message_texts`] can zip the (possibly redacted) results back without re-deriving it.
fn collect_message_texts<'a>(
    messages: impl Iterator<Item = &'a Message>,
) -> (Vec<String>, Vec<(usize, TextLocation)>) {
    let mut texts = Vec::new();
    let mut locations = Vec::new();
    for (msg_index, message) in messages.enumerate() {
        match &message.content {
            Some(Value::String(s)) => {
                texts.push(s.clone());
                locations.push((msg_index, TextLocation::Whole));
            }
            Some(Value::Array(parts)) => {
                for (part_index, part) in parts.iter().enumerate() {
                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                        texts.push(text.to_string());
                        locations.push((msg_index, TextLocation::Part(part_index)));
                    }
                }
            }
            _ => {}
        }
    }
    (texts, locations)
}

/// The inverse of [`collect_message_texts`]: writes `texts` back into the messages they came
/// from, by position. `locations` and `texts` must be the same ones `collect_message_texts`
/// produced for this same set of messages.
fn apply_message_texts<'a>(
    messages: impl Iterator<Item = &'a mut Message>,
    locations: &[(usize, TextLocation)],
    texts: Vec<String>,
) {
    let mut messages: Vec<&mut Message> = messages.collect();
    for ((msg_index, location), text) in locations.iter().zip(texts) {
        let Some(message) = messages.get_mut(*msg_index) else {
            continue;
        };
        match location {
            TextLocation::Whole => {
                message.content = Some(Value::String(text));
            }
            TextLocation::Part(part_index) => {
                if let Some(Value::Array(parts)) = &mut message.content
                    && let Some(obj) = parts.get_mut(*part_index).and_then(Value::as_object_mut)
                {
                    obj.insert("text".to_string(), Value::String(text));
                }
            }
        }
    }
}

/// Scans every message of `req` in one batch — the same one-DB-read-per-request cost the
/// previous `scan_request` method had — and writes any redaction back in place.
pub async fn scan_chat_request(
    guardrail: &dyn ContentGuardrail,
    req: &mut ChatRequest,
) -> GuardrailOutcome {
    let (mut texts, locations) = collect_message_texts(req.messages.iter());
    let outcome = guardrail.scan_texts(&mut texts).await;
    apply_message_texts(req.messages.iter_mut(), &locations, texts);
    outcome
}

/// Scans every choice's message of `resp` in one batch and writes any redaction back in place.
pub async fn scan_chat_response(
    guardrail: &dyn ContentGuardrail,
    resp: &mut ChatResponse,
) -> GuardrailOutcome {
    let (mut texts, locations) =
        collect_message_texts(resp.choices.iter().map(|choice| &choice.message));
    let outcome = guardrail.scan_texts(&mut texts).await;
    apply_message_texts(
        resp.choices.iter_mut().map(|choice| &mut choice.message),
        &locations,
        texts,
    );
    outcome
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use serde_json::json;

    use super::*;
    use crate::ir::chat::Choice;

    struct Upper;

    #[async_trait]
    impl ContentGuardrail for Upper {
        async fn scan_texts(&self, texts: &mut Vec<String>) -> GuardrailOutcome {
            for t in texts.iter_mut() {
                *t = t.to_uppercase();
            }
            GuardrailOutcome::Pass
        }
    }

    fn message(content: Value) -> Message {
        Message {
            role: "user".into(),
            content: Some(content),
            name: None,
            tool_calls: None,
            tool_call_id: None,
            extra: Default::default(),
        }
    }

    #[tokio::test]
    async fn scan_chat_request_rewrites_a_bare_string_message() {
        let mut req = ChatRequest {
            model: None,
            messages: vec![message(json!("hello"))],
            tools: None,
            tool_choice: None,
            temperature: None,
            max_tokens: None,
            stream: None,
            extra: Default::default(),
        };
        scan_chat_request(&Upper, &mut req).await;
        assert_eq!(req.messages[0].content, Some(json!("HELLO")));
    }

    #[tokio::test]
    async fn scan_chat_request_rewrites_only_text_parts_of_a_multimodal_array() {
        let mut req = ChatRequest {
            model: None,
            messages: vec![message(json!([
                {"type": "text", "text": "hello"},
                {"type": "image_url", "image_url": {"url": "https://example.com/x.png"}},
                {"type": "text", "text": "world"},
            ]))],
            tools: None,
            tool_choice: None,
            temperature: None,
            max_tokens: None,
            stream: None,
            extra: Default::default(),
        };
        scan_chat_request(&Upper, &mut req).await;
        let parts = req.messages[0]
            .content
            .as_ref()
            .unwrap()
            .as_array()
            .unwrap();
        assert_eq!(parts[0]["text"], json!("HELLO"));
        assert_eq!(parts[1]["type"], json!("image_url"));
        assert_eq!(parts[2]["text"], json!("WORLD"));
    }

    #[tokio::test]
    async fn scan_chat_response_rewrites_every_choices_message() {
        let mut resp = ChatResponse {
            id: "x".into(),
            object: "chat.completion".into(),
            created: None,
            model: "m".into(),
            choices: vec![
                Choice {
                    index: 0,
                    message: message(json!("one")),
                    finish_reason: None,
                },
                Choice {
                    index: 1,
                    message: message(json!("two")),
                    finish_reason: None,
                },
            ],
            usage: None,
            extra: Default::default(),
        };
        scan_chat_response(&Upper, &mut resp).await;
        assert_eq!(resp.choices[0].message.content, Some(json!("ONE")));
        assert_eq!(resp.choices[1].message.content, Some(json!("TWO")));
    }

    #[tokio::test]
    async fn no_guardrail_leaves_everything_unchanged() {
        let mut req = ChatRequest {
            model: None,
            messages: vec![message(json!("jane@example.com"))],
            tools: None,
            tool_choice: None,
            temperature: None,
            max_tokens: None,
            stream: None,
            extra: Default::default(),
        };
        let outcome = scan_chat_request(&NoGuardrail, &mut req).await;
        assert_eq!(outcome, GuardrailOutcome::Pass);
        assert_eq!(req.messages[0].content, Some(json!("jane@example.com")));
    }

    #[tokio::test]
    async fn a_null_or_absent_content_is_left_alone() {
        let mut req = ChatRequest {
            model: None,
            messages: vec![Message {
                role: "assistant".into(),
                content: None,
                name: None,
                tool_calls: None,
                tool_call_id: None,
                extra: Default::default(),
            }],
            tools: None,
            tool_choice: None,
            temperature: None,
            max_tokens: None,
            stream: None,
            extra: Default::default(),
        };
        scan_chat_request(&Upper, &mut req).await;
        assert_eq!(req.messages[0].content, None);
    }
}
