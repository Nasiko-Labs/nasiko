//! The fields a call on a granted key may send, one list per wire format.
//!
//! A list names what is allowed, not what is forbidden: a field a provider adds next month is
//! refused until someone has looked at it. Any other field is `400 not_available_on_granted_key`,
//! naming it, wherever it sits in an object that has a list (the top level, the conversation, a
//! tool definition's kind). Each entry says why it is safe: it carries the conversation, a
//! setting that shapes one call's output, or a hint that names nothing the key's account holds.
//!
//! What stays out, and why: anything that names another model or route (`models`, `route`,
//! provider preferences) because the grant chose the model; tools the provider runs itself and
//! plugins, whose fees are not in the price list (web search is the one admitted exception);
//! background responses, which report no usage; references to objects stored at the provider (a
//! previous response, a conversation, a stored prompt, a file, a vector store, cached content),
//! which read data in the organization's account; `service_tier`, which is billed above the
//! price list; and `store: true`, which keeps the conversation where the account's
//! administrators can read it.

use serde_json::Value;

use super::WireFormat;
use crate::error::GatewayError;

/// Holds a request to the list for its wire format. `body` is the request as the caller sent it.
pub(crate) fn check_fields(format: WireFormat, body: &Value) -> Result<(), GatewayError> {
    let refused = match format {
        WireFormat::ChatCompletions => chat_completions(body),
        WireFormat::Responses => responses(body),
        WireFormat::Messages => messages(body),
        WireFormat::Gemini => walk(body, &GEMINI),
    };
    refused.map_err(|what| {
        GatewayError::NotAvailableOnGrantedKey(what.trim_start_matches('.').to_owned())
    })
}

/// The fields one JSON object may carry. A field whose value holds objects with a list of their
/// own (the object itself, or the items of an array) names that list; the value of any other
/// field is free-form.
struct Fields(&'static [(&'static str, Option<&'static Fields>)]);

impl Fields {
    fn get(&self, key: &str) -> Option<Option<&'static Fields>> {
        self.0
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, nested)| *nested)
    }
}

/// Checks `value` (an object, or an array of them) against `fields`. The error is the path of the
/// first field that is not on a list, such as `.input[2].file_id`. A member that is `null` is not
/// looked at: every provider reads it as absent, and SDKs send them for fields never set.
fn walk(value: &Value, fields: &Fields) -> Result<(), String> {
    match value {
        Value::Object(members) => members
            .iter()
            .filter(|(_, member)| !member.is_null())
            .try_for_each(|(key, member)| match fields.get(key) {
                None => Err(format!(".{key}")),
                Some(None) => Ok(()),
                Some(Some(nested)) => walk(member, nested).map_err(|rest| format!(".{key}{rest}")),
            }),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .try_for_each(|(i, item)| walk(item, fields).map_err(|rest| format!("[{i}]{rest}"))),
        _ => Ok(()),
    }
}

/// Holds the objects of `list` to the `type`s `admits`; an object with no `type` is `default`.
/// Fields are not enough for tools and input items: what a tool or item does is its kind.
fn kinds(
    name: &str,
    list: Option<&Value>,
    default: &str,
    admits: &dyn Fn(&str) -> bool,
) -> Result<(), String> {
    let entries = list.and_then(Value::as_array).into_iter().flatten();
    for (i, entry) in entries.enumerate() {
        let kind = entry.get("type").and_then(Value::as_str).unwrap_or(default);
        if !admits(kind) {
            return Err(format!("{name}[{i}] (type \"{kind}\")"));
        }
        // A namespace only groups tools the caller's agent runs; what is in it is held to the same kinds.
        if kind == "namespace" {
            kinds("tools", entry.get("tools"), default, admits)
                .map_err(|inner| format!("{name}[{i}].{inner}"))?;
        }
    }
    Ok(())
}

/// `member` is read only on the object of `list` whose `key` is `only`; on any other it is refused,
/// so a member admitted for one shape is not admitted wherever the list allows it.
fn member_only_on(
    name: &str,
    list: Option<&Value>,
    member: &str,
    key: &str,
    only: &str,
) -> Result<(), String> {
    // `walk` reads a lone object as well as an array of them, so this does too.
    let entries = list.into_iter().flat_map(|value| match value {
        Value::Array(items) => items.as_slice(),
        one => std::slice::from_ref(one),
    });
    for (i, entry) in entries.enumerate() {
        let present = entry.get(member).is_some_and(|value| !value.is_null());
        if present && entry.get(key).and_then(Value::as_str) != Some(only) {
            return Err(format!("{name}[{i}].{member}"));
        }
    }
    Ok(())
}

/// `store: true` keeps the conversation at the provider, where whoever administers the account can
/// read it. `false`, or no `store`, keeps nothing.
fn refuse_store(body: &Value) -> Result<(), String> {
    match body.get("store") {
        Some(Value::Bool(true)) => Err("store: true".to_owned()),
        _ => Ok(()),
    }
}

fn chat_completions(body: &Value) -> Result<(), String> {
    walk(body, &CHAT)?;
    refuse_store(body)?;
    // Both are tools the caller's agent runs.
    kinds("tools", body.get("tools"), "function", &|kind| {
        matches!(kind, "function" | "custom")
    })
}

fn responses(body: &Value) -> Result<(), String> {
    walk(body, &RESPONSES)?;
    refuse_store(body)?;
    let tool_kinds = |kind: &str| {
        matches!(
            kind,
            // Tools the caller's agent runs, and the grouping of them.
            "function" | "custom" | "namespace" | "local_shell"
            // Web search is the one tool the provider runs that is admitted.
            | "web_search" | "web_search_preview"
        )
    };
    kinds("tools", body.get("tools"), "function", &tool_kinds)?;
    // An `item_reference` reads an item stored at the provider; the rest is the conversation as the
    // caller's agent holds it, tool calls and their outputs included.
    kinds("input", body.get("input"), "message", &|kind| {
        matches!(
            kind,
            "message"
                | "function_call"
                | "function_call_output"
                | "custom_tool_call"
                | "custom_tool_call_output"
                | "local_shell_call"
                | "local_shell_call_output"
                | "reasoning"
                | "web_search_call"
                | "additional_tools"
        )
    })?;
    additional_tools(body.get("input"), &tool_kinds)?;
    untyped_items_are_messages(body.get("input"))
}

/// An `additional_tools` item is the tool list sent as an input item, in place of a top-level
/// `tools`; it is held to the same kinds, and no other item carries `tools`.
fn additional_tools(input: Option<&Value>, admits: &dyn Fn(&str) -> bool) -> Result<(), String> {
    member_only_on("input", input, "tools", "type", "additional_tools")?;
    let items = input.into_iter().flat_map(|value| match value {
        Value::Array(items) => items.as_slice(),
        one => std::slice::from_ref(one),
    });
    for (i, item) in items.enumerate() {
        if item.get("type").and_then(Value::as_str) == Some("additional_tools") {
            kinds("tools", item.get("tools"), "function", admits)
                .map_err(|inner| format!("input[{i}].{inner}"))?;
        }
    }
    Ok(())
}

/// An item with no `type` counts as a message, which `kinds` admits. OpenAI also reads an item
/// that has only an `id` as an `item_reference`, so it is a message only when it has a `role`.
fn untyped_items_are_messages(input: Option<&Value>) -> Result<(), String> {
    let items = input.and_then(Value::as_array).into_iter().flatten();
    for (i, item) in items.enumerate() {
        let typed = item.get("type").is_some_and(Value::is_string);
        let has_role = item.get("role").is_some_and(Value::is_string);
        if !typed && !has_role {
            return Err(format!("input[{i}] (no type)"));
        }
    }
    Ok(())
}

fn messages(body: &Value) -> Result<(), String> {
    walk(body, &MESSAGES)?;
    // Claude Code sends the call's `output_config` on a `system` message; no other message has one.
    member_only_on(
        "messages",
        body.get("messages"),
        "output_config",
        "role",
        "system",
    )?;
    // A tool without a type is one the caller's agent runs, as is `custom`. Web search is the one
    // tool the provider runs that is admitted; its versions differ only by date.
    kinds("tools", body.get("tools"), "custom", &|kind| {
        kind == "custom" || kind.starts_with("web_search_")
    })
}

// ── Chat Completions ─────────────────────────────────────────────────────────────────────────

static CHAT: Fields = Fields(&[
    ("messages", Some(&CHAT_MESSAGE)), // the conversation
    ("model", None), // replaced with the grant's; the caller's value is never used
    ("tools", None), // tools the caller's agent runs; their kinds are held apart
    ("tool_choice", None), // the choice among those tools
    ("parallel_tool_calls", None), // whether the model may call several of those tools at once
    ("temperature", None), // sampling
    ("top_p", None), // sampling
    ("frequency_penalty", None), // sampling
    ("presence_penalty", None), // sampling
    ("logit_bias", None), // sampling
    ("seed", None),  // sampling
    ("n", None),     // more replies per call; the reply's usage counts them all
    ("logprobs", None), // more detail about tokens the call generates anyway
    ("top_logprobs", None), // the same
    ("max_tokens", None), // length
    ("max_completion_tokens", None), // length
    ("stop", None),  // stop sequences
    ("stream", None), // streaming
    ("stream_options", None), // whether the stream reports its usage
    ("response_format", None), // structured output
    ("reasoning_effort", None), // reasoning setting
    ("reasoning", None), // reasoning setting (OpenRouter's spelling)
    ("verbosity", None), // length of the answer
    ("prompt_cache_key", None), // a cache routing hint; names no stored object
    ("safety_identifier", None), // set from the grant by the gateway; the caller's is replaced
    ("store", None), // `true` is refused apart; `false` keeps nothing
    ("usage", None), // asks OpenRouter to report its cost; runs nothing
]);

static CHAT_MESSAGE: Fields = Fields(&[
    ("role", None),                // who is speaking
    ("content", Some(&CHAT_PART)), // the message
    ("name", None),                // a participant's name
    ("tool_calls", None),          // the assistant's earlier calls of the caller's tools
    ("tool_call_id", None),        // which call a tool result answers
    ("refusal", None),             // the assistant's earlier refusal, echoed
    ("reasoning_content", None),   // the assistant's earlier reasoning text, echoed
    ("annotations", None),         // an earlier answer's citations, echoed
    ("reasoning", None),           // an earlier answer's reasoning (OpenRouter's spelling), echoed
    ("reasoning_details", None),   // an earlier answer's reasoning detail, echoed
]);

static CHAT_PART: Fields = Fields(&[
    ("type", None),             // the part's kind
    ("text", None),             // text
    ("image_url", None),        // an image, inline or by URL
    ("input_audio", None),      // audio, inline
    ("video_url", None),        // video by URL
    ("file", Some(&CHAT_FILE)), // a file sent inline
    ("cache_control", None),    // a cache breakpoint, read at the cache's own price
    ("refusal", None),          // the assistant's earlier refusal, echoed
]);

// `file_id` is left out: it reads a file stored in the provider's account.
static CHAT_FILE: Fields = Fields(&[
    ("file_data", None), // the file's bytes, inline
    ("filename", None),  // the name of those bytes
]);

// ── Responses ────────────────────────────────────────────────────────────────────────────────

static RESPONSES: Fields = Fields(&[
    ("input", Some(&RESPONSES_ITEM)), // the conversation
    ("instructions", None),           // system text
    ("model", None),                  // replaced with the grant's; the caller's value is never used
    ("tools", None), // tools the caller's agent runs, and web search; kinds held apart
    ("tool_choice", None), // the choice among those tools
    ("parallel_tool_calls", None), // whether the model may call several of them at once
    ("max_tool_calls", None), // bounds how many calls, web searches included
    ("temperature", None), // sampling
    ("top_p", None), // sampling
    ("top_logprobs", None), // more detail about tokens the call generates anyway
    ("max_output_tokens", None), // length
    ("truncation", None), // how an over-long conversation is cut
    ("stream", None), // streaming
    ("stream_options", None), // whether the stream pads its events
    ("text", None),  // structured output and verbosity
    ("reasoning", None), // reasoning setting
    ("include", None), // extra items in the reply, such as encrypted reasoning
    ("prompt_cache_key", None), // a cache routing hint; names no stored object
    ("safety_identifier", None), // set from the grant by the gateway; the caller's is replaced
    ("store", None), // `true` is refused apart; the gateway sends `false`
    ("client_metadata", None), // the client's own telemetry; never read by generation
]);

static RESPONSES_ITEM: Fields = Fields(&[
    ("type", None), // the item's kind; `item_reference` is refused apart
    ("role", None), // who is speaking
    ("content", Some(&RESPONSES_PART)), // the message
    ("id", None),   // the id of an item the caller echoes; nothing is stored to look up
    ("status", None), // echoed
    ("call_id", None), // which call an output answers
    ("name", None), // a tool call's tool
    ("namespace", None), // the group a tool call's tool is in
    ("arguments", None), // a tool call's arguments
    ("input", None), // a custom tool call's input
    ("output", Some(&RESPONSES_PART)), // a tool call's output
    ("summary", None), // an earlier reasoning summary, echoed
    ("encrypted_content", None), // earlier reasoning, echoed back to the model
    ("action", None), // what an earlier shell or search call did
    ("phase", None), // which part of an answer an earlier message was
    ("tools", None), // an `additional_tools` item's tools; their kinds are held apart
]);

// `file_id` is left out: it reads a file stored in the provider's account.
static RESPONSES_PART: Fields = Fields(&[
    ("type", None),        // the part's kind
    ("text", None),        // text
    ("image_url", None),   // an image, inline or by URL
    ("detail", None),      // how closely the image is read
    ("file_data", None),   // a file's bytes, inline
    ("file_url", None),    // a file by URL
    ("filename", None),    // the name of those bytes
    ("annotations", None), // an earlier answer's citations, echoed
    ("logprobs", None),    // an earlier answer's, echoed
    ("refusal", None),     // an earlier answer's refusal, echoed
]);

// ── Messages ─────────────────────────────────────────────────────────────────────────────────

static MESSAGES: Fields = Fields(&[
    ("messages", Some(&MESSAGES_MESSAGE)),  // the conversation
    ("system", Some(&MESSAGES_BLOCK)),      // system text
    ("model", None), // replaced with the grant's; the caller's value is never used
    ("tools", None), // tools the caller's agent runs, and web search; kinds held apart
    ("tool_choice", None), // the choice among those tools
    ("max_tokens", None), // length
    ("temperature", None), // sampling
    ("top_p", None), // sampling
    ("top_k", None), // sampling
    ("stop_sequences", None), // stop sequences
    ("stream", None), // streaming
    ("thinking", None), // reasoning setting
    ("output_config", None), // reasoning effort and structured output
    ("output_format", None), // structured output
    ("context_management", None), // trims this request's own history; names no stored object
    ("cache_control", None), // a cache breakpoint, read at the cache's own price
    ("metadata", Some(&MESSAGES_METADATA)), // the end-user id, which the gateway sets from the grant
]);

static MESSAGES_METADATA: Fields = Fields(&[
    ("user_id", None), // replaced with the grant's end user; the caller's is never used
]);

static MESSAGES_MESSAGE: Fields = Fields(&[
    ("role", None),                     // who is speaking
    ("content", Some(&MESSAGES_BLOCK)), // the message
    ("output_config", None), // a `system` message's reasoning effort and structured output
]);

// `source.file_id` and `container_upload` blocks are left out: they read files stored in the
// provider's account.
static MESSAGES_BLOCK: Fields = Fields(&[
    ("type", None),                     // the block's kind
    ("text", None),                     // text
    ("citations", None),                // citations on a document or an earlier answer, echoed
    ("cache_control", None),            // a cache breakpoint, read at the cache's own price
    ("source", Some(&MESSAGES_SOURCE)), // an image or document, inline or by URL
    ("id", None),                       // a tool call's id, echoed
    ("name", None),                     // a tool call's tool
    ("input", None),                    // a tool call's input
    ("tool_use_id", None),              // which call a result answers
    ("content", Some(&MESSAGES_BLOCK)), // a tool result's content
    ("is_error", None),                 // whether a tool result is an error
    ("thinking", None),                 // earlier thinking, echoed back to the model
    ("signature", None),                // proves that earlier thinking is the model's own
    ("data", None),                     // earlier redacted thinking, echoed
    ("title", None),                    // a document's title
    ("context", None),                  // a document's context
    ("url", None),                      // a web search result's page, echoed
    ("page_age", None),                 // a web search result's age, echoed
    ("encrypted_content", None),        // a web search result's content, echoed
]);

static MESSAGES_SOURCE: Fields = Fields(&[
    ("type", None),                     // how the bytes are given
    ("media_type", None),               // what they are
    ("data", None),                     // the bytes, inline
    ("url", None),                      // or a URL
    ("content", Some(&MESSAGES_BLOCK)), // or the document's own content blocks
]);

// ── Gemini ───────────────────────────────────────────────────────────────────────────────────

// `cachedContent` and `serviceTier` are left out, as are `fileData` parts: they read cached content
// or files stored in the provider's account, or bill above the price list.
static GEMINI: Fields = Fields(&[
    ("contents", Some(&GEMINI_CONTENT)),           // the conversation
    ("systemInstruction", Some(&GEMINI_CONTENT)),  // system text
    ("system_instruction", Some(&GEMINI_CONTENT)), // system text, the other spelling Gemini reads
    ("tools", Some(&GEMINI_TOOL)), // tools the caller's agent runs, and Google Search grounding
    ("toolConfig", None),          // the choice among those tools
    ("generationConfig", Some(&GEMINI_GENERATION)), // sampling, length and structured output
    ("safetySettings", None),      // how strictly the provider filters; changes no cost
]);

static GEMINI_CONTENT: Fields = Fields(&[
    ("role", None),                // who is speaking
    ("parts", Some(&GEMINI_PART)), // the message
]);

static GEMINI_PART: Fields = Fields(&[
    ("text", None),             // text
    ("inlineData", None),       // a file or image, inline
    ("functionCall", None),     // the model's earlier call of a caller's tool
    ("functionResponse", None), // a caller's tool's result
    ("thought", None),          // marks earlier thinking, echoed
    ("thoughtSignature", None), // proves that earlier thinking is the model's own
    ("videoMetadata", None),    // clips an inline video
]);

static GEMINI_TOOL: Fields = Fields(&[
    ("functionDeclarations", None), // tools the caller's agent runs
    ("googleSearch", None),         // Google Search grounding, the one provider-run tool admitted
]);

// `responseModalities`, `speechConfig` and `imageConfig` are left out: audio and image output are
// billed above the price list.
static GEMINI_GENERATION: Fields = Fields(&[
    ("stopSequences", None),      // stop sequences
    ("responseMimeType", None),   // structured output
    ("responseSchema", None),     // structured output
    ("responseJsonSchema", None), // structured output
    ("candidateCount", None),     // more replies per call; the usage counts them all
    ("maxOutputTokens", None),    // length
    ("temperature", None),        // sampling
    ("topP", None),               // sampling
    ("topK", None),               // sampling
    ("seed", None),               // sampling
    ("presencePenalty", None),    // sampling
    ("frequencyPenalty", None),   // sampling
    ("responseLogprobs", None),   // more detail about tokens the call generates anyway
    ("logprobs", None),           // the same
    ("thinkingConfig", None),     // reasoning setting
]);

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// The field a refused body is named by, or `None` when the body is admitted.
    fn refusal(format: WireFormat, body: Value) -> Option<String> {
        match check_fields(format, &body) {
            Ok(()) => None,
            Err(GatewayError::NotAvailableOnGrantedKey(what)) => Some(what),
            Err(other) => panic!("a refusal of the wrong kind: {other}"),
        }
    }

    fn assert_admitted(format: WireFormat, body: Value) {
        let refused = refusal(format, body.clone());
        assert_eq!(refused, None, "{format:?} refused an admitted body: {body}");
    }

    fn assert_refused(format: WireFormat, body: Value, named: &str) {
        let refused = refusal(format, body.clone());
        assert_eq!(
            refused.as_deref(),
            Some(named),
            "{format:?} should refuse {body} naming {named}"
        );
    }

    /// `body` with `extra` merged into its top level.
    fn with(mut body: Value, extra: Value) -> Value {
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        body
    }

    fn chat() -> Value {
        json!({"messages": [{"role": "user", "content": "hello"}]})
    }

    fn responses() -> Value {
        json!({"input": "hello"})
    }

    fn messages() -> Value {
        json!({"max_tokens": 10, "messages": [{"role": "user", "content": "hello"}]})
    }

    fn gemini() -> Value {
        json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]})
    }

    /// What every format refuses, whatever it is called there: another model or route, plugins, a
    /// tier, a stored object, a background run (TRD 8.4).
    fn refused_everywhere() -> [(&'static str, Value); 6] {
        [
            ("models", json!(["openai/gpt-4o", "anthropic/claude"])),
            ("route", json!("fallback")),
            ("plugins", json!([{"id": "web"}])),
            ("service_tier", json!("priority")),
            ("previous_response_id", json!("resp_123")),
            ("background", json!(true)),
        ]
    }

    // ── a field that is not on the list ──────────────────────────────────────────────────────

    #[test]
    fn a_field_not_on_the_list_is_refused_by_name_on_every_format() {
        for (format, base) in [
            (WireFormat::ChatCompletions, chat()),
            (WireFormat::Responses, responses()),
            (WireFormat::Messages, messages()),
            (WireFormat::Gemini, gemini()),
        ] {
            for (field, value) in refused_everywhere() {
                assert_refused(format, with(base.clone(), json!({ field: value })), field);
            }
        }
    }

    #[test]
    fn a_field_a_provider_adds_next_month_is_refused_until_someone_has_looked_at_it() {
        for (format, base) in [
            (WireFormat::ChatCompletions, chat()),
            (WireFormat::Responses, responses()),
            (WireFormat::Messages, messages()),
            (WireFormat::Gemini, gemini()),
        ] {
            assert_refused(
                format,
                with(base, json!({"a_field_from_next_month": 1})),
                "a_field_from_next_month",
            );
        }
    }

    #[test]
    fn a_null_member_is_read_as_absent_by_every_format() {
        // SDKs send `null` for fields never set; every provider reads it as absent.
        assert_admitted(
            WireFormat::Responses,
            with(
                responses(),
                json!({"previous_response_id": null, "conversation": null}),
            ),
        );
        assert_admitted(
            WireFormat::ChatCompletions,
            json!({"messages": [{"role": "user", "content": "hi", "audio": null}], "models": null}),
        );
        assert_admitted(
            WireFormat::Messages,
            with(messages(), json!({"container": null})),
        );
        assert_admitted(
            WireFormat::Gemini,
            with(gemini(), json!({"cachedContent": null})),
        );
        // A value is still a value.
        assert_refused(
            WireFormat::Responses,
            with(responses(), json!({"previous_response_id": "resp_1"})),
            "previous_response_id",
        );
    }

    #[test]
    fn a_nested_field_is_named_with_its_path() {
        assert_refused(
            WireFormat::ChatCompletions,
            json!({"messages": [
                {"role": "user", "content": "hi"},
                {"role": "user", "content": [{"type": "file", "file": {"file_id": "file-1"}}]},
            ]}),
            "messages[1].content[0].file.file_id",
        );
        assert_refused(
            WireFormat::Responses,
            json!({"input": [
                {"role": "user", "content": [{"type": "input_file", "file_id": "file-1"}]},
            ]}),
            "input[0].content[0].file_id",
        );
        assert_refused(
            WireFormat::Messages,
            json!({"messages": [{"role": "user", "content": [
                {"type": "document", "source": {"type": "file", "file_id": "file_1"}},
            ]}]}),
            "messages[0].content[0].source.file_id",
        );
        assert_refused(
            WireFormat::Gemini,
            json!({"contents": [{"role": "user", "parts": [
                {"fileData": {"fileUri": "files/abc", "mimeType": "application/pdf"}},
            ]}]}),
            "contents[0].parts[0].fileData",
        );
    }

    // ── provider-run tools ───────────────────────────────────────────────────────────────────

    #[test]
    fn a_tool_the_provider_runs_is_refused_on_every_format() {
        for kind in [
            "code_interpreter",
            "image_generation",
            "file_search",
            "mcp",
            "computer_use_preview",
        ] {
            let tool = json!({"type": kind});
            assert_refused(
                WireFormat::ChatCompletions,
                with(chat(), json!({"tools": [tool.clone()]})),
                &format!("tools[0] (type \"{kind}\")"),
            );
            assert_refused(
                WireFormat::Responses,
                with(responses(), json!({"tools": [tool]})),
                &format!("tools[0] (type \"{kind}\")"),
            );
        }
        for kind in ["code_execution_20250522", "bash_20250124", "mcp_toolset"] {
            assert_refused(
                WireFormat::Messages,
                with(messages(), json!({"tools": [{"type": kind, "name": "x"}]})),
                &format!("tools[0] (type \"{kind}\")"),
            );
        }
        for tool in [
            "codeExecution",
            "urlContext",
            "googleSearchRetrieval",
            "fileSearch",
            "retrieval",
        ] {
            assert_refused(
                WireFormat::Gemini,
                with(gemini(), json!({"tools": [{ tool: {} }]})),
                &format!("tools[0].{tool}"),
            );
        }
    }

    #[test]
    fn a_provider_run_tool_inside_a_namespace_is_refused_too() {
        assert_refused(
            WireFormat::Responses,
            with(
                responses(),
                json!({"tools": [{"type": "namespace", "name": "mcp__x", "tools": [
                    {"type": "function", "name": "ok", "parameters": {"type": "object"}},
                    {"type": "code_interpreter"},
                ]}]}),
            ),
            "tools[0].tools[1] (type \"code_interpreter\")",
        );
    }

    #[test]
    fn a_tool_the_callers_agent_runs_is_admitted() {
        let function = json!({"type": "function", "function": {"name": "Read", "parameters": {"type": "object"}}});
        assert_admitted(
            WireFormat::ChatCompletions,
            with(
                chat(),
                json!({"tools": [function, {"type": "custom", "custom": {"name": "patch"}}]}),
            ),
        );
        assert_admitted(
            WireFormat::Responses,
            with(
                responses(),
                json!({"tools": [
                    {"type": "function", "name": "Read", "parameters": {"type": "object"}},
                    {"type": "custom", "name": "apply_patch"},
                    {"type": "local_shell"},
                    {"type": "namespace", "name": "mcp__nasiko", "tools": [
                        {"type": "function", "name": "nasiko_call_tool", "parameters": {"type": "object"}},
                    ]},
                ]}),
            ),
        );
        // A Messages tool with no `type` is one the caller's agent runs.
        assert_admitted(
            WireFormat::Messages,
            with(
                messages(),
                json!({"tools": [
                    {"name": "Read", "input_schema": {"type": "object"}},
                    {"type": "custom", "name": "Edit", "input_schema": {"type": "object"}},
                ]}),
            ),
        );
        assert_admitted(
            WireFormat::Gemini,
            with(
                gemini(),
                json!({"tools": [{"functionDeclarations": [{"name": "Read"}]}]}),
            ),
        );
    }

    // ── web search is the one provider-run tool admitted ─────────────────────────────────────

    #[test]
    fn web_search_is_admitted_on_anthropic_openai_responses_and_gemini() {
        assert_admitted(
            WireFormat::Messages,
            with(
                messages(),
                json!({"tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 3}]}),
            ),
        );
        // Anthropic's versions differ only by date.
        assert_admitted(
            WireFormat::Messages,
            with(
                messages(),
                json!({"tools": [{"type": "web_search_20260209", "name": "web_search"}]}),
            ),
        );
        for kind in ["web_search", "web_search_preview"] {
            assert_admitted(
                WireFormat::Responses,
                with(responses(), json!({"tools": [{"type": kind}]})),
            );
        }
        assert_admitted(
            WireFormat::Gemini,
            with(gemini(), json!({"tools": [{"googleSearch": {}}]})),
        );
    }

    #[test]
    fn openrouter_web_plugin_is_refused() {
        // The plugin is a choice among paid search engines, not the provider's own search.
        assert_refused(
            WireFormat::ChatCompletions,
            with(
                chat(),
                json!({"plugins": [{"id": "web", "max_results": 5}]}),
            ),
            "plugins",
        );
        assert_refused(
            WireFormat::ChatCompletions,
            with(chat(), json!({"web_search_options": {}})),
            "web_search_options",
        );
        assert_refused(
            WireFormat::ChatCompletions,
            with(
                chat(),
                json!({"tools": [{"type": "openrouter:web_search"}]}),
            ),
            "tools[0] (type \"openrouter:web_search\")",
        );
    }

    // ── objects stored at the provider ───────────────────────────────────────────────────────

    #[test]
    fn a_reference_to_an_object_stored_at_the_provider_is_refused() {
        // Responses: an item reference, a conversation, a stored prompt, a file id.
        assert_refused(
            WireFormat::Responses,
            json!({"input": [{"type": "item_reference", "id": "msg_1"}]}),
            "input[0] (type \"item_reference\")",
        );
        assert_refused(
            WireFormat::Responses,
            with(responses(), json!({"conversation": "conv_1"})),
            "conversation",
        );
        assert_refused(
            WireFormat::Responses,
            with(responses(), json!({"prompt": {"id": "pmpt_1"}})),
            "prompt",
        );
        // An item with only an `id` is read by OpenAI as an item reference.
        assert_refused(
            WireFormat::Responses,
            json!({"input": [{"id": "msg_1"}]}),
            "input[0] (no type)",
        );
        assert_refused(
            WireFormat::Responses,
            json!({"input": [{"id": "msg_1", "type": null}]}),
            "input[0] (no type)",
        );
        // Anthropic: a file id and a container upload.
        assert_refused(
            WireFormat::Messages,
            json!({"max_tokens": 5, "messages": [{"role": "user", "content": [
                {"type": "container_upload", "file_id": "file_1"},
            ]}]}),
            "messages[0].content[0].file_id",
        );
        assert_refused(
            WireFormat::Messages,
            with(messages(), json!({"container": "container_1"})),
            "container",
        );
        // Gemini: cached content.
        assert_refused(
            WireFormat::Gemini,
            with(gemini(), json!({"cachedContent": "cachedContents/abc"})),
            "cachedContent",
        );
    }

    #[test]
    fn an_item_with_a_role_and_no_type_is_a_message() {
        assert_admitted(
            WireFormat::Responses,
            json!({"input": [
                {"role": "user", "content": "hi"},
                {"role": "user", "type": null, "content": "again"},
            ]}),
        );
    }

    // ── a service tier, a background run ─────────────────────────────────────────────────────

    #[test]
    fn a_service_tier_is_refused_by_the_name_each_format_gives_it() {
        assert_refused(
            WireFormat::ChatCompletions,
            with(chat(), json!({"service_tier": "flex"})),
            "service_tier",
        );
        assert_refused(
            WireFormat::Responses,
            with(responses(), json!({"service_tier": "priority"})),
            "service_tier",
        );
        assert_refused(
            WireFormat::Messages,
            with(messages(), json!({"service_tier": "auto"})),
            "service_tier",
        );
        assert_refused(
            WireFormat::Gemini,
            with(gemini(), json!({"serviceTier": "priority"})),
            "serviceTier",
        );
    }

    // ── store ────────────────────────────────────────────────────────────────────────────────

    #[test]
    fn store_true_is_refused_and_false_is_admitted() {
        for (format, base) in [
            (WireFormat::ChatCompletions, chat()),
            (WireFormat::Responses, responses()),
        ] {
            assert_refused(
                format,
                with(base.clone(), json!({"store": true})),
                "store: true",
            );
            assert_admitted(format, with(base.clone(), json!({"store": false})));
            assert_admitted(format, with(base, json!({"store": null})));
        }
    }

    // ── what is admitted ─────────────────────────────────────────────────────────────────────

    #[test]
    fn the_conversation_and_every_setting_on_the_list_is_admitted_on_chat_completions() {
        assert_admitted(
            WireFormat::ChatCompletions,
            json!({
                "model": "gpt-4o", "stream": true, "stream_options": {"include_usage": true},
                "messages": [
                    {"role": "system", "content": "rules"},
                    {"role": "user", "name": "a", "content": [
                        {"type": "text", "text": "look", "cache_control": {"type": "ephemeral"}},
                        {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}},
                        {"type": "input_audio", "input_audio": {"data": "AAAA", "format": "wav"}},
                        {"type": "video_url", "video_url": {"url": "https://example.test/v.mp4"}},
                        {"type": "file", "file": {"file_data": "data:application/pdf;base64,AAAA", "filename": "a.pdf"}},
                    ]},
                    {"role": "assistant", "content": null, "refusal": null, "reasoning_content": "t",
                     "annotations": [], "reasoning": "t", "reasoning_details": [],
                     "tool_calls": [{"id": "c1", "type": "function", "function": {"name": "f", "arguments": "{}"}}]},
                    {"role": "tool", "tool_call_id": "c1", "content": "done"},
                ],
                "tool_choice": "auto", "parallel_tool_calls": true,
                "temperature": 0.2, "top_p": 0.9, "frequency_penalty": 0, "presence_penalty": 0,
                "logit_bias": {}, "seed": 1, "n": 1, "logprobs": true, "top_logprobs": 2,
                "max_tokens": 10, "max_completion_tokens": 10, "stop": ["x"],
                "response_format": {"type": "json_object"}, "reasoning_effort": "low",
                "reasoning": {"effort": "low"}, "verbosity": "low", "prompt_cache_key": "k",
                "safety_identifier": "someone", "store": false, "usage": {"include": true},
            }),
        );
    }

    #[test]
    fn the_conversation_and_every_setting_on_the_list_is_admitted_on_responses() {
        assert_admitted(
            WireFormat::Responses,
            json!({
                "model": "gpt-5", "instructions": "rules", "stream": true,
                "stream_options": {"include_obfuscation": false},
                "input": [
                    {"role": "developer", "content": [{"type": "input_text", "text": "rules"}]},
                    {"role": "user", "content": [
                        {"type": "input_text", "text": "look"},
                        {"type": "input_image", "image_url": "data:image/png;base64,AAAA", "detail": "low"},
                        {"type": "input_file", "file_data": "AAAA", "filename": "a.pdf"},
                        {"type": "input_file", "file_url": "https://example.test/a.pdf"},
                    ]},
                    {"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "AAAA"},
                    {"type": "message", "role": "assistant", "id": "msg_1", "status": "completed",
                     "phase": "final_answer", "content": [{"type": "output_text", "text": "ok",
                     "annotations": [], "logprobs": []}, {"type": "refusal", "refusal": "no"}]},
                    {"type": "function_call", "call_id": "c1", "name": "f", "namespace": "n", "arguments": "{}"},
                    {"type": "function_call_output", "call_id": "c1", "output": "done"},
                    {"type": "custom_tool_call", "call_id": "c2", "name": "patch", "input": "x"},
                    {"type": "custom_tool_call_output", "call_id": "c2",
                     "output": [{"type": "input_text", "text": "ok"}]},
                    {"type": "local_shell_call", "call_id": "c3", "action": {"type": "exec", "command": ["ls"]}},
                    {"type": "local_shell_call_output", "call_id": "c3", "output": "x"},
                    {"type": "web_search_call", "id": "ws_1", "status": "completed", "action": {"type": "search"}},
                ],
                "tools": [{"type": "web_search"}], "tool_choice": "auto", "parallel_tool_calls": true,
                "max_tool_calls": 4, "temperature": 0.2, "top_p": 0.9, "top_logprobs": 2,
                "max_output_tokens": 100, "truncation": "disabled",
                "text": {"verbosity": "low"}, "reasoning": {"effort": "high"},
                "include": ["reasoning.encrypted_content"], "prompt_cache_key": "k",
                "safety_identifier": "someone", "store": false,
                "client_metadata": {"cli_version": "0.48.0"},
            }),
        );
    }

    #[test]
    fn the_conversation_and_every_setting_on_the_list_is_admitted_on_messages() {
        assert_admitted(
            WireFormat::Messages,
            json!({
                "model": "claude-sonnet-4-5", "max_tokens": 100, "stream": true,
                "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
                "messages": [
                    {"role": "user", "content": [
                        {"type": "text", "text": "look", "citations": []},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}},
                        {"type": "image", "source": {"type": "url", "url": "https://example.test/a.png"}},
                        {"type": "document", "title": "t", "context": "c", "citations": {"enabled": true},
                         "source": {"type": "content", "content": [{"type": "text", "text": "body"}]}},
                    ]},
                    {"role": "assistant", "content": [
                        {"type": "thinking", "thinking": "t", "signature": "s"},
                        {"type": "redacted_thinking", "data": "AAAA"},
                        {"type": "tool_use", "id": "t1", "name": "Read", "input": {}},
                        {"type": "web_search_tool_result", "tool_use_id": "t2", "content": [
                            {"type": "web_search_result", "url": "https://example.test", "title": "x",
                             "page_age": "1d", "encrypted_content": "AAAA"}]},
                    ]},
                    {"role": "user", "content": [
                        {"type": "tool_result", "tool_use_id": "t1", "is_error": false,
                         "content": [{"type": "text", "text": "ok"}], "cache_control": {"type": "ephemeral"}},
                    ]},
                ],
                "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
                "tool_choice": {"type": "auto"}, "temperature": 0.2, "top_p": 0.9, "top_k": 5,
                "stop_sequences": ["x"], "thinking": {"type": "enabled", "budget_tokens": 1024},
                "output_config": {"effort": "high"}, "output_format": {"type": "json_schema"},
                "context_management": {"edits": []}, "cache_control": {"type": "ephemeral"},
                "metadata": {"user_id": "someone"},
            }),
        );
        // `metadata` carries the end-user id and nothing else.
        assert_refused(
            WireFormat::Messages,
            with(
                messages(),
                json!({"metadata": {"user_id": "a", "tenant": "b"}}),
            ),
            "metadata.tenant",
        );
    }

    #[test]
    fn the_conversation_and_every_setting_on_the_list_is_admitted_on_gemini() {
        assert_admitted(
            WireFormat::Gemini,
            json!({
                "systemInstruction": {"parts": [{"text": "rules"}]},
                "system_instruction": {"parts": [{"text": "rules"}]},
                "contents": [
                    {"role": "user", "parts": [
                        {"text": "look"},
                        {"inlineData": {"mimeType": "image/png", "data": "AAAA"}, "videoMetadata": {"startOffset": "1s"}},
                    ]},
                    {"role": "model", "parts": [
                        {"text": "t", "thought": true, "thoughtSignature": "s"},
                        {"functionCall": {"name": "f", "args": {}}},
                    ]},
                    {"role": "user", "parts": [{"functionResponse": {"name": "f", "response": {}}}]},
                ],
                "tools": [{"functionDeclarations": [{"name": "f"}]}, {"googleSearch": {}}],
                "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
                "safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE"}],
                "generationConfig": {
                    "stopSequences": ["x"], "responseMimeType": "application/json",
                    "responseSchema": {}, "responseJsonSchema": {}, "candidateCount": 1,
                    "maxOutputTokens": 10, "temperature": 0.2, "topP": 0.9, "topK": 5, "seed": 1,
                    "presencePenalty": 0, "frequencyPenalty": 0, "responseLogprobs": true,
                    "logprobs": 2, "thinkingConfig": {"thinkingBudget": 128},
                },
            }),
        );
        // Audio and image output are billed above the price list.
        for field in ["responseModalities", "speechConfig", "imageConfig"] {
            assert_refused(
                WireFormat::Gemini,
                with(gemini(), json!({"generationConfig": { field: "x" }})),
                &format!("generationConfig.{field}"),
            );
        }
    }

    #[test]
    fn additional_tools_items_are_held_to_the_kinds_of_top_level_tools() {
        let function = json!({"type": "function", "name": "ok", "parameters": {"type": "object"}});
        let item = |tools: Value| json!({"input": [{"type": "additional_tools", "role": "developer", "tools": tools}]});
        assert_admitted(
            WireFormat::Responses,
            item(
                json!([function, {"type": "web_search"}, {"type": "namespace", "name": "n", "tools": [function]}]),
            ),
        );
        // What a top-level `tools` refuses is refused here, grouped or not.
        assert_refused(
            WireFormat::Responses,
            item(json!([function, {"type": "code_interpreter"}])),
            "input[0].tools[1] (type \"code_interpreter\")",
        );
        assert_refused(
            WireFormat::Responses,
            item(json!([{"type": "namespace", "name": "n", "tools": [{"type": "file_search"}]}])),
            "input[0].tools[0].tools[0] (type \"file_search\")",
        );
        // Only an `additional_tools` item carries `tools`, and no other new member comes with it.
        assert_refused(
            WireFormat::Responses,
            json!({"input": [{"role": "user", "content": "hi", "tools": [function]}]}),
            "input[0].tools",
        );
        assert_refused(
            WireFormat::Responses,
            json!({"input": [{"type": "additional_tools", "tools": [function], "file_id": "f"}]}),
            "input[0].file_id",
        );
        // The same when `input` is one object, which the field lists read as they read an array.
        assert_refused(
            WireFormat::Responses,
            json!({"input": {"role": "user", "content": "hi", "tools": [function]}}),
            "input[0].tools",
        );
        assert_refused(
            WireFormat::Responses,
            json!({"input": {"type": "additional_tools", "tools": [{"type": "code_interpreter"}]}}),
            "input[0].tools[0] (type \"code_interpreter\")",
        );
    }

    #[test]
    fn a_system_message_may_carry_output_config_and_nothing_else_new() {
        let system = |extra: Value| {
            let message = with(json!({"role": "system", "content": "be brief"}), extra);
            json!({"max_tokens": 10, "messages": [{"role": "user", "content": "hello"}, message]})
        };
        assert_admitted(
            WireFormat::Messages,
            system(json!({"output_config": {"effort": "medium"}})),
        );
        assert_refused(
            WireFormat::Messages,
            system(json!({"service_tier": "x"})),
            "messages[1].service_tier",
        );
        // Its content is held to the blocks of any message.
        assert_refused(
            WireFormat::Messages,
            json!({"max_tokens": 10, "messages": [{"role": "system", "content": [{"type": "text", "file_id": "f"}]}]}),
            "messages[0].content[0].file_id",
        );
        // On any other message it is still a field the list does not know.
        assert_refused(
            WireFormat::Messages,
            with(
                messages(),
                json!({"messages": [{"role": "user", "content": "hi", "output_config": {}}]}),
            ),
            "messages[0].output_config",
        );
        assert_refused(
            WireFormat::Messages,
            with(
                messages(),
                json!({"messages": {"role": "user", "content": "hi", "output_config": {}}}),
            ),
            "messages[0].output_config",
        );
    }

    // ── what the harnesses send today ────────────────────────────────────────────────────────

    /// One request each harness really sent, per wire format and per way of choosing the model:
    /// the CLI run with an empty home, a dummy key, and its base URL on a local listener that kept
    /// only the path and the JSON body (`tests/fixtures/harness_requests/README.md`). Field names
    /// and short values are as sent; ids, paths and long prose are replaced or cut.
    ///
    /// OpenCode's fixture is owed: it was not installed where these were captured.
    const HARNESS_REQUESTS: [(&str, WireFormat, &str); 4] = [
        (
            "claude_code_messages_default_model",
            WireFormat::Messages,
            include_str!(
                "../../tests/fixtures/harness_requests/claude_code_messages_default_model.json"
            ),
        ),
        (
            "claude_code_messages_pinned_model",
            WireFormat::Messages,
            include_str!(
                "../../tests/fixtures/harness_requests/claude_code_messages_pinned_model.json"
            ),
        ),
        (
            "codex_responses_default_model",
            WireFormat::Responses,
            include_str!(
                "../../tests/fixtures/harness_requests/codex_responses_default_model.json"
            ),
        ),
        (
            "codex_responses_pinned_model",
            WireFormat::Responses,
            include_str!("../../tests/fixtures/harness_requests/codex_responses_pinned_model.json"),
        ),
    ];

    /// A harness update that sends a field the lists do not know gives everyone on a shared key a
    /// 400. This replays what the harnesses send today, so the lists are widened with the harness
    /// and not after the first complaint. Re-capture when a harness is bumped.
    #[test]
    fn harness_requests_today_are_admitted() {
        let refused: Vec<String> = HARNESS_REQUESTS
            .iter()
            .filter_map(|(name, format, fixture)| {
                let body: Value = serde_json::from_str(fixture)
                    .unwrap_or_else(|error| panic!("fixture {name} is not JSON: {error}"));
                refusal(*format, body).map(|field| format!("{name}: {field}"))
            })
            .collect();
        assert!(
            refused.is_empty(),
            "a granted key refuses what a harness sends today: {refused:#?}"
        );
    }
}
