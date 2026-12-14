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
    kinds("tools", body.get("tools"), "function", &|kind| {
        matches!(
            kind,
            // Tools the caller's agent runs, and the grouping of them.
            "function" | "custom" | "namespace" | "local_shell"
            // Web search is the one tool the provider runs that is admitted.
            | "web_search" | "web_search_preview"
        )
    })?;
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
        )
    })?;
    untyped_items_are_messages(body.get("input"))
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
