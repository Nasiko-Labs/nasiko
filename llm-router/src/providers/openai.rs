//! OpenAI provider — the simplest spoke: the agent already speaks OpenAI, so this is
//! ≈passthrough. We override the model with the resolved one (C4), apply the param
//! precedence (resolved wins when set, else the request's), force non-streaming on the
//! non-stream path, call the provider, and report the bare resolved model.
//!
//! This spoke also serves every custom (DB-registered) endpoint, including Azure
//! OpenAI. The bodies are identical across those; only the envelope — URL layout and
//! credential header — differs, and that lives in [`ProviderDialect`] rather than in a
//! forked copy of this file.
//!
//! With `TOKEN_CACHE_MARKERS` on, the built-in OpenAI provider also keys the prompt cache by
//! the agent ([`add_cache_key`]); custom endpoints get no key.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use serde::Serialize;
use serde_json::{Map, Value, json};

use super::dialect::ProviderDialect;
use super::media::{self, DocumentKind, document_kind};
use super::sse::sse_data_stream;
use super::{ProviderClient, ProviderError};
use crate::ir::{
    CACHE_CONTROL, ChatChunk, ChatRequest, ChatResponse, ContentPart, EmbeddingsRequest,
    EmbeddingsResponse, Message, ToolDef, UnsupportedPart,
};
use crate::resolver::{ResolvedConfig, ResolvedEmbeddingConfig};

pub struct OpenAiProvider {
    http: reqwest::Client,
    /// API base, e.g. `https://api.openai.com/v1` (overridable for tests).
    base: String,
    /// Envelope this endpoint speaks — URL layout + credential header.
    dialect: ProviderDialect,
    /// Tool-array cap this endpoint enforces; `0` = uncapped. See [`fit_tools`].
    max_tools: usize,
    /// Key the prompt cache by the agent ([`add_cache_key`]).
    cache_key: bool,
    refuse_document_urls: bool,
    strict_media: bool,
}

impl OpenAiProvider {
    /// A plain OpenAI-compatible endpoint at `base`.
    pub fn new(http: reqwest::Client, base: String) -> Self {
        Self::with_dialect(http, base, ProviderDialect::OpenAi)
    }

    /// An OpenAI-shaped endpoint at `base` reached through `dialect`.
    pub fn with_dialect(http: reqwest::Client, base: String, dialect: ProviderDialect) -> Self {
        Self {
            http,
            base,
            dialect,
            // Uncapped unless the composition root says otherwise, so a provider built
            // anywhere else keeps forwarding exactly what the caller sent.
            max_tools: 0,
            cache_key: false,
            refuse_document_urls: false,
            strict_media: false,
        }
    }

    pub fn with_document_urls_refused(mut self, refused: bool) -> Self {
        self.refuse_document_urls = refused;
        self
    }

    pub fn with_strict_media(mut self, strict: bool) -> Self {
        self.strict_media = strict;
        self
    }

    fn outbound<'a>(
        &self,
        req: &'a ChatRequest,
        cfg: &'a ResolvedConfig,
        stream: bool,
    ) -> Result<Outbound<'a>, ProviderError> {
        self.check_documents(req)?;
        let mut messages: Vec<Cow<'a, Message>> = req
            .messages
            .iter()
            .map(|message| {
                if !message.has_cache_markers() {
                    return Cow::Borrowed(message);
                }
                let mut owned = message.clone();
                owned.strip_cache_markers();
                Cow::Owned(owned)
            })
            .collect();
        if self.strict_media {
            prepare_media(&mut messages)?;
        }
        let mut extra = req.extra.clone();
        if let Some(max_tokens) = cfg.max_tokens.or(req.max_tokens) {
            extra.insert("max_completion_tokens".to_string(), json!(max_tokens));
        }
        if stream {
            extra.insert(
                "stream_options".to_string(),
                json!({ "include_usage": true }),
            );
        }
        if self.cache_key {
            add_cache_key(&mut extra, cfg);
        }
        // A granted key's calls name the person to OpenAI, so one person's abuse is attributable to
        // them and not to the whole key.
        if let Some(grant) = cfg.key_grant.as_ref().filter(|_| cfg.provider == "openai") {
            extra.insert("safety_identifier".to_string(), json!(grant.end_user));
        }
        let tools = self.outbound_tools(req, &messages, &cfg.model);
        Ok(Outbound {
            model: &cfg.model,
            messages,
            tools,
            tool_choice: req.tool_choice.as_ref(),
            temperature: cfg.temperature.or(req.temperature),
            stream,
            extra,
        })
    }

    fn outbound_tools<'a>(
        &self,
        req: &'a ChatRequest,
        messages: &[Cow<'_, Message>],
        model: &str,
    ) -> Option<Cow<'a, [ToolDef]>> {
        let tools = req.tools.as_deref()?;
        let over_cap = self.max_tools != 0 && tools.len() > self.max_tools;
        let marked = tools
            .iter()
            .any(|tool| tool.extra.contains_key(CACHE_CONTROL));
        if !over_cap && !marked {
            return Some(Cow::Borrowed(tools));
        }
        let mut owned = tools.to_vec();
        for tool in &mut owned {
            tool.extra.remove(CACHE_CONTROL);
        }
        let (kept, dropped) = fit_tools(owned, self.max_tools, &latest_user_text(messages));
        if !dropped.is_empty() {
            tracing::warn!(
                target: "nasiko::llm_router::provider",
                model, cap = self.max_tools, kept = kept.len(), dropped = dropped.len(),
                by_server = %dropped_by_server(&dropped),
                "tool array exceeds this endpoint's cap; forwarding the most relevant \
                 subset — a tool trimmed here cannot be called this turn"
            );
        }
        Some(Cow::Owned(kept))
    }

    fn check_documents(&self, req: &ChatRequest) -> Result<(), ProviderError> {
        let by_url = self.refuse_document_urls
            && req
                .messages
                .iter()
                .filter_map(|m| m.content.as_ref()?.as_array())
                .flatten()
                .filter(|part| part["type"] == "file")
                .filter_map(|part| part["file"]["file_data"].as_str())
                .any(|data| data.starts_with("http://") || data.starts_with("https://"));
        if by_url {
            return Err(ProviderError::Rejected(
                "OpenAI does not accept this input: a document given by URL; send its bytes as a base64 data URL in file.file_data".into(),
            ));
        }
        Ok(())
    }

    /// Cap the tool array this endpoint will accept (`0` = uncapped).
    pub fn with_max_tools(mut self, max_tools: usize) -> Self {
        self.max_tools = max_tools;
        self
    }

    /// Key the prompt cache by the agent where the agent set no key (`TOKEN_CACHE_MARKERS`).
    pub fn with_cache_key(mut self, enabled: bool) -> Self {
        self.cache_key = enabled;
        self
    }

    /// Map a non-2xx provider response to a [`ProviderError`]. 429 and 5xx are
    /// retryable (transient); other 4xx are request-shape errors and are not.
    fn status_error(
        status: reqwest::StatusCode,
        headers: reqwest::header::HeaderMap,
        body: String,
    ) -> ProviderError {
        ProviderError::Status {
            status: status.as_u16(),
            message: body,
            retryable: status.as_u16() == 429 || status.is_server_error(),
            headers: Box::new(headers),
        }
    }
}

const OPENAI_IMAGE_TYPES: [&str; 4] = ["image/png", "image/jpeg", "image/gif", "image/webp"];
const OPENAI_FILES_MAX_BYTES: u64 = 50_000_000;
const TOOL_MEDIA_NOTE: &str = "The tool returned images; they are in the next message.";
const TOOL_MEDIA_HEADER: &str = "Images from the tool results above:";

#[derive(Serialize)]
struct Outbound<'a> {
    model: &'a str,
    messages: Vec<Cow<'a, Message>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Cow<'a, [ToolDef]>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f64>,
    stream: bool,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn refused(err: UnsupportedPart) -> ProviderError {
    ProviderError::Rejected(format!(
        "OpenAI does not accept this input: {}",
        err.into_message()
    ))
}

fn prepare_media(messages: &mut Vec<Cow<'_, Message>>) -> Result<(), ProviderError> {
    let mut file_bytes = 0;
    for message in messages.iter_mut() {
        let Some(Value::Array(parts)) = message.content.as_ref() else {
            continue;
        };
        let mut rewrites = Vec::new();
        for (index, part) in parts.iter().enumerate() {
            if let Some(rewritten) = media_rewrite(part, &mut file_bytes)? {
                rewrites.push((index, rewritten));
            }
        }
        if rewrites.is_empty() {
            continue;
        }
        if let Some(Value::Array(parts)) = message.to_mut().content.as_mut() {
            for (index, rewritten) in rewrites {
                parts[index] = rewritten;
            }
        }
    }
    if file_bytes > OPENAI_FILES_MAX_BYTES {
        return Err(refused(UnsupportedPart::new(
            "more than 50 MB of files in one request",
        )));
    }
    move_tool_media(messages);
    Ok(())
}

fn media_rewrite(part: &Value, file_bytes: &mut u64) -> Result<Option<Value>, ProviderError> {
    match ContentPart::from_openai_part(part) {
        Ok(ContentPart::File { source, filename }) => {
            let Some((media_type, data)) = source.inline() else {
                return Ok(None);
            };
            match document_kind(media_type) {
                DocumentKind::TextLike => {
                    let text =
                        media::text_document(&source, filename.as_deref()).map_err(refused)?;
                    Ok(Some(json!({ "type": "text", "text": text })))
                }
                DocumentKind::Pdf => {
                    *file_bytes += media::decoded_len(data);
                    Ok(None)
                }
                DocumentKind::Other => Err(refused(UnsupportedPart::new(format!(
                    "'{media_type}' files (it reads PDF; text files are sent as text)"
                )))),
            }
        }
        Ok(image @ ContentPart::Image { .. }) => {
            let ContentPart::Image { source, .. } = &image else {
                return Ok(None);
            };
            let Some(media_type) = source.media_type() else {
                return Ok(None);
            };
            if !OPENAI_IMAGE_TYPES.contains(&media_type) {
                return Err(refused(UnsupportedPart::new(format!(
                    "'{media_type}' images (it reads png, jpeg, gif and webp)"
                ))));
            }
            let rendered = image.to_openai_part();
            Ok((rendered != *part).then_some(rendered))
        }
        _ => Ok(None),
    }
}

fn is_text_part(part: &Value) -> bool {
    part.get("type").and_then(Value::as_str) == Some("text")
}

fn move_tool_media(messages: &mut Vec<Cow<'_, Message>>) {
    let mut i = 0;
    while i < messages.len() {
        if messages[i].role != "tool" {
            i += 1;
            continue;
        }
        let start = i;
        while i < messages.len() && messages[i].role == "tool" {
            i += 1;
        }
        let mut moved = Vec::new();
        for message in &mut messages[start..i] {
            let has_media = matches!(message.content.as_ref(), Some(Value::Array(parts))
                if parts.iter().any(|part| !is_text_part(part)));
            if !has_media {
                continue;
            }
            let Some(Value::Array(parts)) = message.to_mut().content.as_mut() else {
                continue;
            };
            let (text, media): (Vec<Value>, Vec<Value>) = parts.drain(..).partition(is_text_part);
            moved.extend(media);
            *parts = if text.is_empty() {
                vec![json!({ "type": "text", "text": TOOL_MEDIA_NOTE })]
            } else {
                text
            };
        }
        if moved.is_empty() {
            continue;
        }
        let mut content = vec![json!({ "type": "text", "text": TOOL_MEDIA_HEADER })];
        content.extend(moved);
        messages.insert(
            i,
            Cow::Owned(Message {
                role: "user".into(),
                content: Some(Value::Array(content)),
                name: None,
                tool_calls: None,
                tool_call_id: None,
                extra: serde_json::Map::new(),
            }),
        );
        i += 1;
    }
}

/// The field an OpenAI request keys its prompt cache with.
const PROMPT_CACHE_KEY: &str = "prompt_cache_key";

/// Key the prompt cache by the agent unless the agent set its own key. Before GPT-5.6, OpenAI
/// routes requests with the same key and prefix to the same cache; from GPT-5.6 it needs no
/// key, so those models get none. OpenAI's docs suggest about 15 requests a minute per key.
fn add_cache_key(extra: &mut Map<String, Value>, cfg: &ResolvedConfig) {
    if cfg.agent_id.is_empty()
        || !routes_by_cache_key(&cfg.model)
        || extra.contains_key(PROMPT_CACHE_KEY)
    {
        return;
    }
    extra.insert(PROMPT_CACHE_KEY.to_string(), json!(cfg.agent_id));
}

/// Whether OpenAI routes `model` to its cache by `prompt_cache_key`: the models before GPT-5.6,
/// such as `gpt-4o`, `gpt-4.1`, `gpt-5.5` and the `o` series. `false` for a name it can't read.
fn routes_by_cache_key(model: &str) -> bool {
    let model = model.strip_prefix("ft:").unwrap_or(model);
    let model = model.strip_prefix("chat").unwrap_or(model); // `chatgpt-4o-latest`
    if let Some(rest) = model.strip_prefix('o') {
        return rest.starts_with(|c: char| c.is_ascii_digit());
    }
    let Some(version) = model.strip_prefix("gpt-") else {
        return false;
    };
    let major_end = version
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(version.len());
    let Ok(major) = version[..major_end].parse::<u32>() else {
        return false;
    };
    let minor = version[major_end..]
        .strip_prefix('.')
        .map(|rest| {
            rest.chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>()
        })
        .and_then(|digits| digits.parse::<u32>().ok())
        .unwrap_or(0);
    (major, minor) < (5, 6)
}

/// The OpenAI `{"error":{"param":…,"code":"unsupported_…"}}` rejection shape: the name
/// of a parameter the model does not accept, or `None` for any other 400.
fn openai_droppable_param(body: &str) -> Option<String> {
    let body: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    let code = error
        .get("code")
        .and_then(|c| c.as_str())
        .unwrap_or_default();
    // Only these codes mean "this param/value isn't accepted here" — safe to drop.
    if !matches!(code, "unsupported_value" | "unsupported_parameter") {
        return None;
    }
    error
        .get("param")
        .and_then(|p| p.as_str())
        .map(str::to_string)
}

/// The rejections a drop cannot fix: the model names a remedy, so the retry has to *set*
/// a parameter rather than strip one. Three shapes, each gated on `error.param` **and**
/// the remedy wording OpenAI itself prints, so none can misfire on another 400 that
/// merely mentions the field:
///
/// 1. `{"message":"Function tools with reasoning_effort are not supported for gpt-5.6 …
///    set reasoning_effort to 'none'.","param":"reasoning_effort","code":null}` —
///    [`openai_droppable_param`] cannot see this one (the `code` is null rather than an
///    `unsupported_*`) and dropping would not help anyway: we never send
///    `reasoning_effort`, so what the model rejects is its own default. Send the remedy.
/// 2. `{"message":"Unsupported value: 'reasoning_effort' does not support 'none' with this
///    model. Supported values are: 'low', 'medium', 'high', and 'xhigh'.",…,"code":
///    "unsupported_value"}` — a model that still refuses function tools at its default
///    effort but has dropped `'none'`, so it rejects the repair (1) just applied.
///    Dropping the param here would only reinstate the default that failed in (1), which
///    is why this shape must not fall through to the droppable seam.
/// 3. `{"message":"max_tokens is too large: 64000. This model supports at most 16384
///    completion tokens, whereas you provided 64000.",…,"code":"invalid_value"}` — the
///    caller asked for more output than the model allows. Clamp to the stated ceiling;
///    dropping the cap would discard the caller's intent entirely.
fn openai_repairable_param(body: &str) -> Option<(String, Value)> {
    let body: Value = serde_json::from_str(body).ok()?;
    let error = body.get("error")?;
    let param = error.get("param")?.as_str()?;
    let message = error.get("message")?.as_str()?;
    match param {
        "reasoning_effort" if message.contains("reasoning_effort to 'none'") => {
            Some((param.to_string(), json!("none")))
        }
        "reasoning_effort" => Some((param.to_string(), json!(cheapest_listed_value(message)?))),
        "max_tokens" | "max_completion_tokens" => {
            Some((param.to_string(), json!(stated_token_ceiling(message)?)))
        }
        _ => None,
    }
}

/// The first value OpenAI lists in `Supported values are: 'low', 'medium', 'high', and
/// 'xhigh'.` — it enumerates them cheapest first, and the cheapest accepted effort is the
/// closest stand-in for the `'none'` the model refused.
fn cheapest_listed_value(message: &str) -> Option<String> {
    let listed = message.split_once("Supported values are:")?.1;
    let (value, _) = listed.split_once('\'')?.1.split_once('\'')?;
    Some(value.to_string())
}

/// The ceiling OpenAI states in `This model supports at most 16384 completion tokens`.
/// Digit grouping is tolerated so a `16,384` never parses as `16`.
fn stated_token_ceiling(message: &str) -> Option<i64> {
    let digits: String = message
        .split_once("supports at most")?
        .1
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == ',')
        .filter(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Prefix every MCP-sourced tool carries (`mcp__<server>__<tool>`). A tool without it
/// is the caller's own — the client's built-ins — and is never the thing to trim: it is
/// what the agent actually works with, and there are only ever a handful.
const MCP_PREFIX: &str = "mcp__";

/// BM25 term-frequency saturation and length-normalization constants (the standard
/// defaults; this ranking only has to order tools sensibly, not be tuned).
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.75;

/// Reduce `tools` to `cap` entries, returning the kept set (in the caller's original
/// order) and the names dropped.
///
/// OpenAI's `/v1/chat/completions` rejects more than 128 tools outright, so a client
/// with several MCP servers attached cannot talk to *any* OpenAI model without this —
/// the alternative is not a degraded answer but a 400 on every turn. Two rules, in
/// order: keep the caller's own tools, then spend what is left of the budget on the MCP
/// tools whose name and description best match the current turn. Dropping is real
/// capability loss, which is why it is ranked rather than arbitrary and logged loudly.
pub(crate) fn fit_tools(
    tools: Vec<ToolDef>,
    cap: usize,
    query: &str,
) -> (Vec<ToolDef>, Vec<String>) {
    if cap == 0 || tools.len() <= cap {
        return (tools, Vec::new());
    }
    let (core, optional): (Vec<usize>, Vec<usize>) =
        (0..tools.len()).partition(|&i| !tools[i].function.name.starts_with(MCP_PREFIX));

    // The caller's own tools come first, and only a pathological client sends more of
    // those than the cap — truncate rather than panic if one does.
    let mut keep: HashSet<usize> = core.into_iter().take(cap).collect();
    let budget = cap.saturating_sub(keep.len());
    if budget > 0 {
        keep.extend(
            rank_by_relevance(&tools, &optional, query)
                .into_iter()
                .take(budget),
        );
    }

    let mut dropped = Vec::new();
    let kept = tools
        .into_iter()
        .enumerate()
        .filter_map(|(i, tool)| {
            if keep.contains(&i) {
                Some(tool)
            } else {
                dropped.push(tool.function.name);
                None
            }
        })
        .collect();
    (kept, dropped)
}

/// Order `candidates` (indices into `tools`) by BM25 relevance to `query`, best first.
/// An empty query carries no signal, so the caller's order stands.
fn rank_by_relevance(tools: &[ToolDef], candidates: &[usize], query: &str) -> Vec<usize> {
    let terms = tokenize(query);
    if terms.is_empty() || candidates.is_empty() {
        return candidates.to_vec();
    }
    let docs: Vec<Vec<String>> = candidates
        .iter()
        .map(|&i| tokenize(&tool_text(&tools[i])))
        .collect();
    let n = docs.len() as f64;
    let avg_len = (docs.iter().map(Vec::len).sum::<usize>() as f64 / n).max(1.0);
    // Document frequency per query term, computed once rather than per document.
    let dfs: Vec<f64> = terms
        .iter()
        .map(|t| docs.iter().filter(|d| d.contains(t)).count() as f64)
        .collect();

    let mut scored: Vec<(usize, f64)> = candidates
        .iter()
        .copied()
        .zip(&docs)
        .map(|(idx, doc)| (idx, bm25(&terms, &dfs, doc, n, avg_len)))
        .collect();
    // `sort_by` is stable, so equally irrelevant tools keep the caller's order.
    scored.sort_by(|a, b| b.1.total_cmp(&a.1));
    scored.into_iter().map(|(i, _)| i).collect()
}

fn bm25(terms: &[String], dfs: &[f64], doc: &[String], n: f64, avg_len: f64) -> f64 {
    let len = doc.len() as f64;
    terms
        .iter()
        .zip(dfs)
        .map(|(term, &df)| {
            let tf = doc.iter().filter(|w| *w == term).count() as f64;
            if tf == 0.0 {
                return 0.0;
            }
            let idf = ((n - df + 0.5) / (df + 0.5) + 1.0).ln();
            idf * (tf * (BM25_K1 + 1.0)) / (tf + BM25_K1 * (1.0 - BM25_B + BM25_B * len / avg_len))
        })
        .sum()
}

/// The text a tool is matched on: its name (which carries the server and verb) plus its
/// description. The argument schema is deliberately excluded — it is mostly type noise.
fn tool_text(tool: &ToolDef) -> String {
    match &tool.function.description {
        Some(d) => format!("{} {d}", tool.function.name),
        None => tool.function.name.clone(),
    }
}

/// Lowercased alphanumeric runs. Splitting on non-alphanumerics breaks
/// `mcp__linear__list_issues` into its parts; single characters carry no signal.
fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() > 1)
        .map(str::to_lowercase)
        .collect()
}

/// The latest user turn — what the tools for *this* request should be relevant to.
pub(crate) fn latest_user_text<M: std::borrow::Borrow<Message>>(messages: &[M]) -> String {
    messages
        .iter()
        .map(|m| m.borrow())
        .rev()
        .find(|m| m.role == "user")
        .and_then(|m| m.text())
        .unwrap_or_default()
}

/// `mcp__linear__list_issues` → `linear`, so the warning says which integrations lost
/// tools rather than printing a hundred names.
fn server_of(name: &str) -> &str {
    name.strip_prefix(MCP_PREFIX)
        .and_then(|rest| rest.split("__").next())
        .unwrap_or("caller")
}

fn dropped_by_server(dropped: &[String]) -> String {
    let mut counts: Vec<(&str, usize)> = dropped
        .iter()
        .fold(BTreeMap::new(), |mut acc, name| {
            *acc.entry(server_of(name)).or_insert(0) += 1;
            acc
        })
        .into_iter()
        .collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    counts
        .iter()
        .map(|(server, n)| format!("{server}={n}"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[async_trait]
impl ProviderClient for OpenAiProvider {
    async fn chat(
        &self,
        req: &ChatRequest,
        cfg: &ResolvedConfig,
    ) -> Result<ChatResponse, ProviderError> {
        let out = self.outbound(req, cfg, false)?;

        let resp = self
            .dialect
            .authorize(
                self.http
                    .post(self.dialect.chat_url(&self.base, &cfg.model)),
                &cfg.api_key,
            )
            .json(&out)
            .send()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::status_error(status, headers, body));
        }

        let mut parsed: ChatResponse = resp
            .json()
            .await
            .map_err(|e| ProviderError::Parse(e.to_string()))?;
        parsed.model = cfg.model.clone(); // report the bare resolved model id
        Ok(parsed)
    }

    async fn chat_stream(
        &self,
        req: &ChatRequest,
        cfg: &ResolvedConfig,
    ) -> Result<BoxStream<'static, Result<ChatChunk, ProviderError>>, ProviderError> {
        let out = self.outbound(req, cfg, true)?;

        let resp = self
            .dialect
            .authorize(
                self.http
                    .post(self.dialect.chat_url(&self.base, &cfg.model)),
                &cfg.api_key,
            )
            .json(&out)
            .send()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::status_error(status, headers, body));
        }

        // OpenAI chunks are already in IR shape; parse each, normalize the model.
        let model = cfg.model.clone();
        let data = sse_data_stream(resp.bytes_stream());
        let stream = async_stream::stream! {
            futures::pin_mut!(data);
            while let Some(item) = data.next().await {
                match item {
                    Err(e) => { yield Err(e); return; }
                    Ok(payload) => {
                        if payload.trim() == "[DONE]" {
                            break;
                        }
                        // Skip unparseable lines (comments/keep-alives) rather than failing.
                        if let Ok(mut chunk) = serde_json::from_str::<ChatChunk>(&payload) {
                            chunk.model = model.clone();
                            yield Ok(chunk);
                        }
                    }
                }
            }
        };
        Ok(Box::pin(stream))
    }

    async fn embeddings(
        &self,
        req: &EmbeddingsRequest,
        cfg: &ResolvedEmbeddingConfig,
    ) -> Result<EmbeddingsResponse, ProviderError> {
        let mut out = req.clone();
        out.model = Some(cfg.model.clone());

        let resp = self
            .dialect
            .authorize(
                self.http
                    .post(self.dialect.embeddings_url(&self.base, &cfg.model)),
                &cfg.api_key,
            )
            .json(&out)
            .send()
            .await
            .map_err(|e| ProviderError::Transport(e.to_string()))?;

        let status = resp.status();
        if !status.is_success() {
            let headers = resp.headers().clone();
            let body = resp.text().await.unwrap_or_default();
            return Err(Self::status_error(status, headers, body));
        }

        let mut parsed: EmbeddingsResponse = resp
            .json()
            .await
            .map_err(|e| ProviderError::Parse(e.to_string()))?;
        parsed.model = cfg.model.clone();
        Ok(parsed)
    }

    /// OpenAI reports a model/parameter mismatch as a 400 whose body names the offending
    /// field: `{"error":{"param":"temperature","code":"unsupported_value",...}}`. When
    /// that's the shape, return the param so the executor can drop it and retry the same
    /// model (dropping a param makes OpenAI apply its default — e.g. temperature → 1).
    /// This is general: any param OpenAI rejects this way is handled without special-casing.
    ///
    /// A dialect that reports the same class of failure differently (Azure names the
    /// field in a bare message) gets a second look through
    /// [`ProviderDialect::extra_droppable_param`]. A strict Pydantic server (Mistral)
    /// reports an unknown field as an HTTP 422 instead of a 400; a 422 is read *only*
    /// through that dialect reader, so an arbitrary 422 is never taken for a droppable
    /// param and the OpenAI-shaped recognizers keep their 400-only scope.
    fn droppable_param(&self, err: &ProviderError) -> Option<String> {
        let ProviderError::Status {
            status, message, ..
        } = err
        else {
            return None;
        };
        if *status == 422 {
            return self.dialect.extra_droppable_param(message);
        }
        if *status != 400 {
            return None;
        }
        // A rejection the model itself tells us how to repair is never also a drop:
        // stripping the param would reinstate the very default it refused. Checked first
        // so shape (2) in [`openai_repairable_param`] — which does carry an
        // `unsupported_value` code — reaches the repair seam instead of being swallowed
        // here as an (unfixable) drop.
        if openai_repairable_param(message).is_some() {
            return None;
        }
        openai_droppable_param(message).or_else(|| self.dialect.extra_droppable_param(message))
    }

    /// The rejection classes a drop cannot fix — a reasoning model refusing function tools
    /// at its default effort, and an output cap above the model's ceiling. See
    /// [`openai_repairable_param`].
    fn repairable_param(&self, err: &ProviderError) -> Option<(String, Value)> {
        let ProviderError::Status {
            status, message, ..
        } = err
        else {
            return None;
        };
        if *status != 400 {
            return None;
        }
        openai_repairable_param(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::test_support::{
        MISTRAL_BOTH_CAP_FIELDS, MISTRAL_UNKNOWN_FIELD, carries_only_cap,
    };
    use serde_json::json;

    fn resolved(model: &str, temperature: Option<f64>) -> ResolvedConfig {
        ResolvedConfig {
            agent_id: String::new(),
            compress_enabled: false,
            provider: "openai".into(),
            model: model.into(),
            litellm_model: format!("openai/{model}"),
            api_key: "sk-test".into(),
            fallback_models: vec![],
            temperature,
            max_tokens: None,
            has_llm_config: false,
            pinned_model: None,
            tier1_model: None,
            tier2_model: None,
            tier3_model: None,
            platform_paid: true,
            custom_endpoint: None,
            is_coding_agent: false,
            coding_integration: None,
            is_discovered_agent: false,
            key_grant: None,
        }
    }

    fn ok_reply() -> String {
        json!({
            "id": "c1", "object": "chat.completion", "model": "gpt-4o",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
        })
        .to_string()
    }

    async fn builtin_openai(
        server: &mut mockito::ServerGuard,
        expected_messages: Value,
        hits: usize,
    ) -> (Box<dyn ProviderClient>, mockito::Mock) {
        let mock = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "messages": expected_messages }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_reply())
            .expect(hits)
            .create_async()
            .await;
        let cfg = crate::config::GatewayConfig {
            openai_api_base: server.url(),
            ..Default::default()
        };
        let provider =
            super::super::provider_for("openai", None, &reqwest::Client::new(), &cfg).unwrap();
        (provider, mock)
    }

    fn b64(bytes: &[u8]) -> String {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    fn ask_with(part: Value) -> ChatRequest {
        serde_json::from_value(json!({ "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "what does it say?" }, part
        ]}]}))
        .unwrap()
    }

    #[tokio::test]
    async fn a_text_document_reaches_openai_as_a_text_part() {
        let mut server = mockito::Server::new_async().await;
        let (provider, mock) = builtin_openai(
            &mut server,
            json!([{ "role": "user", "content": [
                { "type": "text", "text": "what does it say?" },
                { "type": "text", "text": "File: data.csv\n\nregion,q2\nEMEA,913" }
            ]}]),
            1,
        )
        .await;
        let req = ask_with(json!({ "type": "file", "file": {
            "file_data": format!("data:text/csv;base64,{}", b64(b"region,q2\nEMEA,913")),
            "filename": "data.csv"
        }}));

        provider
            .chat(&req, &resolved("gpt-4o", None))
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn a_word_document_reaches_openai_as_the_text_it_holds() {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        zip.start_file(
            "word/document.xml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(
            br#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Contract CN-58213</w:t></w:r></w:p></w:body></w:document>"#,
        )
        .unwrap();
        let docx = zip.finish().unwrap().into_inner();

        let mut server = mockito::Server::new_async().await;
        let (provider, mock) = builtin_openai(
            &mut server,
            json!([{ "role": "user", "content": [
                { "type": "text", "text": "what does it say?" },
                { "type": "text", "text": "File: contract.docx\n\nContract CN-58213" }
            ]}]),
            1,
        )
        .await;
        let req = ask_with(json!({ "type": "file", "file": {
            "file_data": format!(
                "data:application/vnd.openxmlformats-officedocument.wordprocessingml.document;base64,{}",
                b64(&docx)
            ),
            "filename": "contract.docx"
        }}));

        provider
            .chat(&req, &resolved("gpt-4o", None))
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn an_anthropic_text_document_reaches_openai_as_a_text_part() {
        use crate::inbound::InboundParser;
        let mut server = mockito::Server::new_async().await;
        let (provider, mock) = builtin_openai(
            &mut server,
            json!([{ "role": "user", "content": [
                { "type": "text", "text": "File: sales.csv\n\nregion,q2\nEMEA,913" }
            ]}]),
            1,
        )
        .await;
        let req = crate::inbound::anthropic::AnthropicInbound
            .parse_chat(json!({
                "model": "claude-haiku-5-5",
                "max_tokens": 64,
                "messages": [{ "role": "user", "content": [
                    { "type": "document", "title": "sales.csv",
                      "source": { "type": "text", "data": "region,q2\nEMEA,913" } }
                ] }]
            }))
            .unwrap();

        provider
            .chat(&req, &resolved("gpt-4o", None))
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn a_file_or_image_type_openai_cannot_read_is_refused_before_sending() {
        let doc = "application/msword";
        let cases = [
            (
                json!({ "type": "file", "file": {
                    "file_data": format!("data:{doc};base64,0M8R4A=="), "filename": "r.doc"
                }}),
                doc,
            ),
            (
                json!({ "type": "image_url", "image_url": { "url": "data:image/tiff;base64,SUkqAA==" } }),
                "image/tiff",
            ),
        ];
        for (part, named) in cases {
            let mut server = mockito::Server::new_async().await;
            let (provider, mock) = builtin_openai(&mut server, json!([]), 0).await;

            let err = provider
                .chat(&ask_with(part), &resolved("gpt-4o", None))
                .await
                .unwrap_err();

            let ProviderError::Rejected(message) = err else {
                panic!("expected a by-name refusal, got {err:?}");
            };
            assert!(
                message.starts_with("OpenAI does not accept this input"),
                "{message}"
            );
            assert!(message.contains(named), "{message}");
            mock.assert_async().await;
        }
    }

    fn tool_call(id: &str) -> Value {
        json!({ "id": id, "type": "function", "function": { "name": "read_file", "arguments": "{}" } })
    }

    fn image(data: &str) -> Value {
        json!({ "type": "image_url", "image_url": { "url": format!("data:image/png;base64,{data}") } })
    }

    #[tokio::test]
    async fn images_in_tool_results_follow_the_tool_run_as_one_user_message() {
        let mut server = mockito::Server::new_async().await;
        let (provider, mock) = builtin_openai(
            &mut server,
            json!([
                { "role": "user", "content": "compare the two files" },
                { "role": "assistant", "tool_calls": [tool_call("c1"), tool_call("c2")] },
                { "role": "tool", "tool_call_id": "c1", "content": [{ "type": "text", "text": "first" }] },
                { "role": "tool", "tool_call_id": "c2", "content": [
                    { "type": "text", "text": "The tool returned images; they are in the next message." }
                ]},
                { "role": "user", "content": [
                    { "type": "text", "text": "Images from the tool results above:" },
                    image("AAAA"), image("BBBB"), image("CCCC")
                ]}
            ]),
            1,
        )
        .await;
        let req: ChatRequest = serde_json::from_value(json!({ "messages": [
            { "role": "user", "content": "compare the two files" },
            { "role": "assistant", "tool_calls": [tool_call("c1"), tool_call("c2")] },
            { "role": "tool", "tool_call_id": "c1", "content": [
                { "type": "text", "text": "first" }, image("AAAA")
            ]},
            { "role": "tool", "tool_call_id": "c2", "content": [image("BBBB"), image("CCCC")] }
        ]}))
        .unwrap();

        provider
            .chat(&req, &resolved("gpt-4o", None))
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[tokio::test]
    async fn a_tool_run_without_images_is_sent_unchanged() {
        let mut server = mockito::Server::new_async().await;
        let messages = json!([
            { "role": "user", "content": "hi" },
            { "role": "assistant", "tool_calls": [tool_call("c1")] },
            { "role": "tool", "tool_call_id": "c1", "content": "plain result" }
        ]);
        let (provider, mock) = builtin_openai(&mut server, messages.clone(), 1).await;
        let req: ChatRequest = serde_json::from_value(json!({ "messages": messages })).unwrap();

        provider
            .chat(&req, &resolved("gpt-4o", None))
            .await
            .unwrap();

        mock.assert_async().await;
    }

    #[test]
    fn droppable_param_extracts_offending_field_from_openai_400() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        // The exact error shape gpt-5.5 returns for a non-default temperature.
        let unsupported = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unsupported value: 'temperature' does not support 0.1 with this model. Only the default (1) value is supported.",
                    "type": "invalid_request_error",
                    "param": "temperature",
                    "code": "unsupported_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(
            provider.droppable_param(&unsupported).as_deref(),
            Some("temperature")
        );

        // A different code (bad key, model not found, quota) is not a droppable param.
        let other_400 = ProviderError::Status {
            status: 400,
            message: json!({ "error": { "code": "invalid_api_key", "param": "temperature" } })
                .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(provider.droppable_param(&other_400), None);

        // 5xx / transport / unparseable bodies are never a droppable param.
        assert_eq!(
            provider.droppable_param(&ProviderError::Status {
                status: 500,
                message: "boom".into(),
                retryable: true,
                headers: Default::default()
            }),
            None
        );
        assert_eq!(
            provider.droppable_param(&ProviderError::Transport("timeout".into())),
            None
        );
        assert_eq!(
            provider.droppable_param(&ProviderError::Status {
                status: 400,
                message: "not json".into(),
                retryable: false,
                headers: Default::default()
            }),
            None
        );
    }

    /// The verbatim body a gpt-5.x reasoning model returns when a request carries
    /// function tools — every Claude Code turn, which always sends its tool set.
    fn reasoning_effort_rejection() -> ProviderError {
        ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Function tools with reasoning_effort are not supported for gpt-5.6 in /v1/chat/completions. To use function tools, use /v1/responses or set reasoning_effort to 'none'.",
                    "type": "invalid_request_error",
                    "param": "reasoning_effort",
                    "code": Value::Null
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        }
    }

    /// The follow-on rejection from a model that refuses function tools at its default
    /// effort *and* has dropped `'none'` — i.e. it rejects the repair we just applied.
    fn effort_none_unsupported_rejection() -> ProviderError {
        ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unsupported value: 'reasoning_effort' does not support 'none' with this model. Supported values are: 'low', 'medium', 'high', and 'xhigh'.",
                    "type": "invalid_request_error",
                    "param": "reasoning_effort",
                    "code": "unsupported_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        }
    }

    /// The rejection a model returns when the caller's output cap exceeds its ceiling —
    /// every Claude Code turn, which asks for 64000 regardless of the resolved model.
    fn max_tokens_too_large_rejection() -> ProviderError {
        ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "max_tokens is too large: 64000. This model supports at most 16384 completion tokens, whereas you provided 64000.",
                    "type": "invalid_request_error",
                    "param": "max_tokens",
                    "code": "invalid_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        }
    }

    #[test]
    fn repairable_param_recognizes_the_reasoning_effort_rejection() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        assert_eq!(
            provider.repairable_param(&reasoning_effort_rejection()),
            Some(("reasoning_effort".to_string(), json!("none")))
        );
    }

    #[test]
    fn repairable_param_takes_the_cheapest_effort_a_model_without_none_lists() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        assert_eq!(
            provider.repairable_param(&effort_none_unsupported_rejection()),
            Some(("reasoning_effort".to_string(), json!("low")))
        );
    }

    #[test]
    fn repairable_param_clamps_an_output_cap_to_the_stated_ceiling() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        assert_eq!(
            provider.repairable_param(&max_tokens_too_large_rejection()),
            Some(("max_tokens".to_string(), json!(16384)))
        );

        // Digit grouping must not truncate the ceiling to 16.
        let grouped = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "max_tokens is too large: 64000. This model supports at most 16,384 completion tokens.",
                    "param": "max_completion_tokens",
                    "code": "invalid_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(
            provider.repairable_param(&grouped),
            Some(("max_completion_tokens".to_string(), json!(16384)))
        );

        // The right param with no stated ceiling names no remedy, so it is not repairable.
        let no_ceiling = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "max_tokens must be a positive integer.",
                    "param": "max_tokens",
                    "code": "invalid_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(provider.repairable_param(&no_ceiling), None);
    }

    #[test]
    fn the_two_recovery_seams_never_both_claim_an_error() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        // A drop cannot fix the reasoning rejection (we never sent the param), so the
        // droppable seam must not claim it — its `code` is null, not `unsupported_*`.
        assert_eq!(
            provider.droppable_param(&reasoning_effort_rejection()),
            None
        );

        // These two DO carry codes the droppable seam reads, so the repair must win: a
        // drop here reinstates the default effort that failed one call earlier, or throws
        // away the caller's output cap instead of clamping it.
        assert_eq!(
            provider.droppable_param(&effort_none_unsupported_rejection()),
            None
        );
        assert_eq!(
            provider.droppable_param(&max_tokens_too_large_rejection()),
            None
        );

        // And the repair seam must not claim a plain droppable-param rejection.
        let unsupported = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Unsupported value: 'temperature' does not support 0.1 with this model.",
                    "param": "temperature",
                    "code": "unsupported_value"
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(provider.repairable_param(&unsupported), None);
    }

    #[test]
    fn repairable_param_ignores_anything_but_this_exact_rejection() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());

        // Right param, different complaint — no remedy to apply, so not repairable.
        let other_complaint = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "Invalid value for 'reasoning_effort': expected one of low, medium, high.",
                    "param": "reasoning_effort",
                    "code": Value::Null
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(provider.repairable_param(&other_complaint), None);

        // The remedy text alone, under a different param, is not enough either.
        let other_param = ProviderError::Status {
            status: 400,
            message: json!({
                "error": {
                    "message": "set reasoning_effort to 'none'",
                    "param": "tools",
                    "code": Value::Null
                }
            })
            .to_string(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(provider.repairable_param(&other_param), None);

        // 5xx / transport / unparseable bodies are never repairable.
        assert_eq!(
            provider.repairable_param(&ProviderError::Status {
                status: 500,
                message: "boom".into(),
                retryable: true,
                headers: Default::default()
            }),
            None
        );
        assert_eq!(
            provider.repairable_param(&ProviderError::Transport("timeout".into())),
            None
        );
        assert_eq!(
            provider.repairable_param(&ProviderError::Status {
                status: 400,
                message: "not json".into(),
                retryable: false,
                headers: Default::default()
            }),
            None
        );
    }

    fn tool(name: &str, description: &str) -> ToolDef {
        serde_json::from_value(json!({
            "type": "function",
            "function": {
                "name": name,
                "description": description,
                "parameters": { "type": "object", "properties": {} }
            }
        }))
        .expect("valid tool")
    }

    fn names(tools: &[ToolDef]) -> Vec<&str> {
        tools.iter().map(|t| t.function.name.as_str()).collect()
    }

    #[test]
    fn a_tool_array_within_the_cap_is_forwarded_untouched() {
        let tools = vec![
            tool("Read", "read a file"),
            tool("mcp__linear__x", "issues"),
        ];
        let (kept, dropped) = fit_tools(tools.clone(), 128, "anything");
        assert_eq!(names(&kept), names(&tools));
        assert!(dropped.is_empty());

        // cap 0 means the endpoint has no limit — never trim, however many there are.
        let (kept, dropped) = fit_tools(tools.clone(), 0, "anything");
        assert_eq!(kept.len(), 2);
        assert!(dropped.is_empty());
    }

    #[test]
    fn the_callers_own_tools_survive_and_mcp_tools_are_kept_by_relevance() {
        // One built-in plus three MCP tools, budget for two of them. The built-in is
        // never a candidate for trimming, so exactly one MCP tool must lose.
        let tools = vec![
            tool("Read", "read a file from disk"),
            tool(
                "mcp__figma__get_screenshot",
                "capture a screenshot of a frame",
            ),
            tool("mcp__linear__list_issues", "list issues in a linear team"),
            tool("mcp__slack__post", "send a chat message to a channel"),
        ];
        let (kept, dropped) = fit_tools(tools, 3, "list the open linear issues for my team");

        assert!(
            names(&kept).contains(&"Read"),
            "built-ins are never trimmed"
        );
        assert!(
            names(&kept).contains(&"mcp__linear__list_issues"),
            "the tool matching the turn must survive: {:?}",
            names(&kept)
        );
        assert_eq!(kept.len(), 3);
        assert_eq!(dropped.len(), 1);
        // Survivors keep the caller's ordering, not the ranking's.
        assert_eq!(names(&kept)[0], "Read");
    }

    #[test]
    fn with_no_query_to_rank_against_the_callers_order_decides() {
        let tools = vec![
            tool("mcp__a__one", "alpha"),
            tool("mcp__b__two", "beta"),
            tool("mcp__c__three", "gamma"),
        ];
        let (kept, dropped) = fit_tools(tools, 2, "");
        assert_eq!(names(&kept), vec!["mcp__a__one", "mcp__b__two"]);
        assert_eq!(dropped, vec!["mcp__c__three".to_string()]);
    }

    #[test]
    fn more_caller_tools_than_the_cap_truncates_rather_than_panicking() {
        let tools = vec![tool("A", "a"), tool("B", "b"), tool("C", "c")];
        let (kept, dropped) = fit_tools(tools, 2, "q");
        assert_eq!(kept.len(), 2);
        assert_eq!(dropped.len(), 1);
    }

    #[test]
    fn the_dropped_summary_counts_per_mcp_server() {
        let dropped = vec![
            "mcp__linear__a".to_string(),
            "mcp__linear__b".to_string(),
            "mcp__figma__c".to_string(),
            "Read".to_string(),
        ];
        assert_eq!(dropped_by_server(&dropped), "linear=2 caller=1 figma=1");
    }

    #[tokio::test]
    async fn an_oversized_tool_array_is_cut_to_the_cap_before_the_call() {
        // The shape that 502s today: a client with several MCP servers attached sends
        // far more tools than /v1/chat/completions accepts.
        let mut server = mockito::Server::new_async().await;
        // The assertion lives in the matcher: a body that isn't exactly 128 tools, led by
        // the caller's own, does not match, and the call then fails instead of passing.
        let m = server
            .mock("POST", "/chat/completions")
            .match_request(|req| {
                let body: Value = serde_json::from_slice(req.body().unwrap()).unwrap();
                let tools = body["tools"].as_array().expect("tools forwarded");
                tools.len() == 128 && tools[0]["function"]["name"] == "Read"
            })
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
            .create_async()
            .await;

        let mut tools = vec![tool("Read", "read a file")];
        tools.extend((0..241).map(|i| tool(&format!("mcp__srv__t{i}"), "a tool")));
        let req = ChatRequest {
            tools: Some(tools),
            ..serde_json::from_value(json!({
                "messages": [{ "role": "user", "content": "hi" }]
            }))
            .unwrap()
        };

        let provider =
            OpenAiProvider::new(reqwest::Client::new(), server.url()).with_max_tools(128);
        provider
            .chat(&req, &resolved("gpt-5.5", None))
            .await
            .unwrap();

        m.assert_async().await;
    }

    fn ok_completion() -> String {
        json!({
            "id": "chatcmpl-1", "object": "chat.completion", "model": "gpt-5.5",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "ok" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
        })
        .to_string()
    }

    /// An Anthropic-SDK agent's request, marked on its system prompt, tool, tool call and tool
    /// result, as the router parses it. Served by OpenAI when resolved there or on a fallback hop.
    fn marked_anthropic_request() -> ChatRequest {
        use crate::inbound::{AnthropicInbound, InboundParser};
        let ephemeral = json!({ "type": "ephemeral" });
        AnthropicInbound
            .parse_chat(json!({
                "model": "claude-sonnet-4-5",
                "max_tokens": 1024,
                "system": [{ "type": "text", "text": "You are a coding agent.", "cache_control": ephemeral }],
                "tools": [{ "name": "read", "input_schema": { "type": "object" }, "cache_control": ephemeral }],
                "messages": [
                    { "role": "user", "content": "Fix the test." },
                    { "role": "assistant", "content": [
                        { "type": "tool_use", "id": "toolu_1", "name": "read", "input": {}, "cache_control": ephemeral }
                    ]},
                    { "role": "user", "content": [
                        { "type": "tool_result", "tool_use_id": "toolu_1", "content": "fn main() {}", "cache_control": ephemeral }
                    ]}
                ]
            }))
            .unwrap()
    }

    /// Matches an OpenAI request that carries the agent's prompt but no `cache_control`, which is
    /// not part of OpenAI's API.
    fn unmarked_body(req: &mockito::Request) -> bool {
        let body = String::from_utf8_lossy(req.body().unwrap()).into_owned();
        !body.contains("cache_control") && body.contains("You are a coding agent.")
    }

    #[tokio::test]
    async fn an_anthropic_agents_cache_markers_never_reach_openai() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/chat/completions")
            .match_request(unmarked_body)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .create_async()
            .await;

        OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat(&marked_anthropic_request(), &resolved("gpt-5.5", None))
            .await
            .unwrap();

        m.assert_async().await;
    }

    fn document_request(file_data: &str) -> ChatRequest {
        serde_json::from_value(json!({ "messages": [{ "role": "user", "content": [
            { "type": "text", "text": "What does it say?" },
            { "type": "file", "file": { "file_data": file_data, "filename": "q3.pdf" } }
        ]}]}))
        .unwrap()
    }

    #[tokio::test]
    async fn openai_refuses_a_document_given_by_url_by_name_before_any_call() {
        let mut server = mockito::Server::new_async().await;
        let upstream = server
            .mock("POST", "/chat/completions")
            .expect(0)
            .create_async()
            .await;
        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url())
            .with_document_urls_refused(true);

        for url in ["https://example.com/q3.pdf", "http://example.com/q3.pdf"] {
            let chat = provider
                .chat(&document_request(url), &resolved("gpt-4o", None))
                .await
                .unwrap_err();
            let stream = provider
                .chat_stream(&document_request(url), &resolved("gpt-4o", None))
                .await
                .err()
                .unwrap();

            for err in [chat, stream] {
                assert!(
                    matches!(&err, ProviderError::Rejected(msg) if msg.contains("a document given by URL")),
                    "{err:?}"
                );
            }
        }
        upstream.assert_async().await;
    }

    #[tokio::test]
    async fn openai_still_takes_inline_documents_and_image_urls() {
        let mut server = mockito::Server::new_async().await;
        let upstream = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .expect(2)
            .create_async()
            .await;
        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url())
            .with_document_urls_refused(true);
        let image_by_url: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": [
                { "type": "image_url", "image_url": { "url": "https://example.com/cat.png" } }
            ]}]}))
            .unwrap();

        provider
            .chat(
                &document_request("data:application/pdf;base64,JVBERi0="),
                &resolved("gpt-4o", None),
            )
            .await
            .unwrap();
        provider
            .chat(&image_by_url, &resolved("gpt-4o", None))
            .await
            .unwrap();

        upstream.assert_async().await;
    }

    #[tokio::test]
    async fn an_openai_compatible_endpoint_that_was_not_told_to_refuse_forwards_document_urls() {
        let mut server = mockito::Server::new_async().await;
        let upstream = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .create_async()
            .await;

        OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat(
                &document_request("https://example.com/q3.pdf"),
                &resolved("gpt-4o", None),
            )
            .await
            .unwrap();

        upstream.assert_async().await;
    }

    #[tokio::test]
    async fn an_anthropic_agents_cache_markers_never_reach_openai_when_streaming() {
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/chat/completions")
            .match_request(unmarked_body)
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .create_async()
            .await;

        let mut req = marked_anthropic_request();
        req.stream = Some(true);
        let stream = OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat_stream(&req, &resolved("gpt-5.5", None))
            .await
            .unwrap();
        let _: Vec<_> = stream.collect().await;

        m.assert_async().await;
    }

    #[tokio::test]
    async fn openai_prompt_cache_fields_reach_openai_unchanged() {
        use crate::inbound::{InboundParser, OpenAiInbound};
        let req = OpenAiInbound
            .parse_chat(json!({
                "model": "gpt-5.5",
                "messages": [{ "role": "user", "content": "hi" }],
                "prompt_cache_key": "agent-42",
                "prompt_cache_retention": "24h"
            }))
            .unwrap();

        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(json!({
                "prompt_cache_key": "agent-42",
                "prompt_cache_retention": "24h"
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .create_async()
            .await;

        OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat(&req, &resolved("gpt-5.5", None))
            .await
            .unwrap();

        m.assert_async().await;
    }

    /// The body OpenAI receives for `req`.
    async fn sent_body(req: &ChatRequest) -> serde_json::Value {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(serde_json::Value::Null));
        let capture = std::sync::Arc::clone(&seen);
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body_from_request(move |request| {
                *capture.lock().unwrap() = serde_json::from_slice(request.body().unwrap()).unwrap();
                ok_completion().into_bytes()
            })
            .create_async()
            .await;

        OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat(req, &resolved("gpt-5.5", None))
            .await
            .unwrap();
        seen.lock().unwrap().take()
    }

    #[tokio::test]
    async fn a_turn_that_skips_brevity_shares_the_prefix_of_one_that_applied_it() {
        // OpenAI caches by prefix, with no markers: everything before the directive must match.
        let cfg = crate::config::GatewayConfig {
            brevity_enabled: true,
            brevity_min_bytes: 0,
            ..Default::default()
        };
        let brevity_on = ResolvedConfig {
            compress_enabled: true,
            ..resolved("gpt-5.5", None)
        };
        let tool = json!({ "type": "function", "function": { "name": "logs" } });
        let mut first: ChatRequest = serde_json::from_value(json!({
            "messages": [
                { "role": "system", "content": "You are helpful." },
                { "role": "user", "content": "why did the deploy fail?" }
            ],
            "tools": [tool]
        }))
        .unwrap();
        crate::brevity::apply(&mut first, &cfg, &brevity_on, None).unwrap();
        let mut second: ChatRequest = serde_json::from_value(json!({
            "messages": [
                { "role": "system", "content": "You are helpful." },
                { "role": "user", "content": "why did the deploy fail?" },
                { "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": { "name": "logs", "arguments": "{}" }
                }]},
                { "role": "tool", "tool_call_id": "call_1", "content": "exit 1" }
            ],
            "tools": [tool]
        }))
        .unwrap();
        assert_eq!(
            crate::brevity::apply(&mut second, &cfg, &brevity_on, None),
            Err(crate::brevity::Skipped::ToolContinuation)
        );

        let first = sent_body(&first).await;
        let second = sent_body(&second).await;

        assert_eq!(first["tools"], second["tools"]);
        let (directive, before) = first["messages"].as_array().unwrap().split_last().unwrap();
        assert_eq!(directive["content"], crate::brevity::DIRECTIVE);
        assert_eq!(
            before,
            &second["messages"].as_array().unwrap()[..before.len()]
        );
    }

    #[tokio::test]
    async fn azure_dialect_addresses_the_deployment_with_an_api_key_header() {
        // The whole point of the dialect: same body, different envelope. Azure puts the
        // deployment in the path, demands `?api-version=`, and takes the credential in
        // `api-key` — `Authorization: Bearer` there means an Entra ID token and fails.
        let mut server = mockito::Server::new_async().await;
        let m = server
            .mock(
                "POST",
                "/openai/deployments/prod-gpt4o/chat/completions?api-version=2024-10-21",
            )
            .match_header("api-key", "sk-test")
            .match_header("authorization", mockito::Matcher::Missing)
            .match_body(mockito::Matcher::PartialJson(
                json!({ "model": "prod-gpt4o", "stream": false }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "id": "chatcmpl-1",
                    "object": "chat.completion",
                    "model": "gpt-4o-2024-08-06",
                    "choices": [{ "index": 0, "message": { "role": "assistant", "content": "hi" }, "finish_reason": "stop" }],
                    "usage": { "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2 }
                })
                .to_string(),
            )
            .create_async()
            .await;

        let provider = OpenAiProvider::with_dialect(
            reqwest::Client::new(),
            server.url(),
            ProviderDialect::AzureOpenAi {
                api_version: "2024-10-21".into(),
            },
        );
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();
        // The resolved "model" is the Azure deployment name.
        let resp = provider
            .chat(&req, &resolved("prod-gpt4o", None))
            .await
            .unwrap();

        m.assert_async().await;
        assert_eq!(resp.model, "prod-gpt4o");
    }

    #[test]
    fn azure_param_rejection_without_a_param_field_is_still_droppable() {
        // Azure rejects a param its api-version doesn't know with a bare message and no
        // `param` field, so the OpenAI shape alone would miss it and the call would fail
        // instead of retrying without the param.
        let azure = OpenAiProvider::with_dialect(
            reqwest::Client::new(),
            "https://acme.openai.azure.com".into(),
            ProviderDialect::AzureOpenAi {
                api_version: "2023-05-15".into(),
            },
        );
        let err = ProviderError::Status {
            status: 400,
            message: r#"{"error":{"code":"BadRequest","message":"Unrecognized request argument supplied: max_completion_tokens"}}"#.into(),
            retryable: false,
            headers: Default::default(),
        };
        assert_eq!(
            azure.droppable_param(&err).as_deref(),
            Some("max_completion_tokens")
        );
        // The plain dialect does not read Azure's shape.
        let plain = OpenAiProvider::new(reqwest::Client::new(), "https://x".into());
        assert_eq!(plain.droppable_param(&err), None);
    }

    #[tokio::test]
    async fn chat_overrides_model_applies_precedence_and_reports_bare_model() {
        let mut server = mockito::Server::new_async().await;
        let provider_body = json!({
            "id": "chatcmpl-1",
            "object": "chat.completion",
            // OpenAI may echo a dated model; we must report the bare resolved one.
            "model": "gpt-4o-mini-2024-07-18",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": "hello" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7 }
        });
        let m = server
            .mock("POST", "/chat/completions")
            // outbound must carry the RESOLVED model (request's "gpt-4o" discarded),
            // the resolved temperature (0.2, not the request's 0.9), and stream:false.
            .match_body(mockito::Matcher::PartialJson(json!({
                "model": "gpt-4o-mini", "temperature": 0.2, "stream": false,
                // request's max_tokens must be emitted as max_completion_tokens
                "max_completion_tokens": 256
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(provider_body.to_string())
            .create_async()
            .await;

        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url());
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{ "role": "user", "content": "hi" }],
            "temperature": 0.9,
            "max_tokens": 256
        }))
        .unwrap();
        let resp = provider
            .chat(&req, &resolved("gpt-4o-mini", Some(0.2)))
            .await
            .unwrap();

        m.assert_async().await;
        assert_eq!(resp.model, "gpt-4o-mini"); // bare resolved id, not the echoed dated one
        assert_eq!(resp.choices[0].message.text().as_deref(), Some("hello"));
        assert_eq!(resp.choices[0].finish_reason.as_deref(), Some("stop"));
        assert_eq!(resp.usage.unwrap().total_tokens, Some(7));
    }

    #[tokio::test]
    async fn embeddings_overrides_model_and_parses() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/embeddings")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "model": "text-embedding-3-small" }),
            ))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "object": "list",
                    "data": [{ "object": "embedding", "embedding": [0.5, 0.6], "index": 0 }],
                    "model": "text-embedding-3-small-v2",
                    "usage": { "prompt_tokens": 2, "total_tokens": 2 }
                })
                .to_string(),
            )
            .create_async()
            .await;
        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url());
        let req: crate::ir::EmbeddingsRequest =
            serde_json::from_value(json!({ "model": "whatever", "input": "hi" })).unwrap();
        let resp = provider
            .embeddings(
                &req,
                &ResolvedEmbeddingConfig::for_test("openai", "text-embedding-3-small", "sk-test"),
            )
            .await
            .unwrap();
        assert_eq!(resp.model, "text-embedding-3-small"); // bare resolved
        assert_eq!(resp.data[0].embedding[0], 0.5);
    }

    #[tokio::test]
    async fn server_error_is_retryable() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(503)
            .with_body("overloaded")
            .create_async()
            .await;
        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url());
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let err = provider
            .chat(&req, &resolved("gpt-4o-mini", None))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::Status {
                retryable: true,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn chat_stream_parses_sse_chunks_and_overrides_model() {
        let mut server = mockito::Server::new_async().await;
        let sse = concat!(
            "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"Hel\"}}]}\n\n",
            "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"lo\"}}]}\n\n",
            "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"model\":\"gpt-4o\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":2,\"total_tokens\":3}}\n\n",
            "data: [DONE]\n\n",
        );
        server
            .mock("POST", "/chat/completions")
            .match_body(mockito::Matcher::PartialJson(
                json!({ "stream": true, "stream_options": { "include_usage": true } }),
            ))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(sse)
            .create_async()
            .await;

        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url());
        let req: ChatRequest = serde_json::from_value(json!({
            "model": "gpt-4o", "stream": true,
            "messages": [{ "role": "user", "content": "hi" }]
        }))
        .unwrap();
        let stream = provider
            .chat_stream(&req, &resolved("gpt-4o-mini", None))
            .await
            .unwrap();
        let chunks: Vec<ChatChunk> = stream.filter_map(|r| async { r.ok() }).collect().await;

        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].model, "gpt-4o-mini"); // normalized to resolved
        assert_eq!(chunks[0].choices[0].delta.content.as_deref(), Some("Hel"));
        assert_eq!(chunks[1].choices[0].delta.content.as_deref(), Some("lo"));
        assert_eq!(chunks[2].choices[0].finish_reason.as_deref(), Some("stop"));
        assert_eq!(chunks[2].usage.as_ref().unwrap().total_tokens, Some(3));
    }

    #[tokio::test]
    async fn client_error_is_not_retryable() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/chat/completions")
            .with_status(400)
            .with_body("bad request")
            .create_async()
            .await;
        let provider = OpenAiProvider::new(reqwest::Client::new(), server.url());
        let req: ChatRequest =
            serde_json::from_value(json!({ "messages": [{ "role": "user", "content": "hi" }] }))
                .unwrap();
        let err = provider
            .chat(&req, &resolved("gpt-4o-mini", None))
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ProviderError::Status {
                retryable: false,
                status: 400,
                ..
            }
        ));
    }

    fn rejection(status: u16, body: &str) -> ProviderError {
        ProviderError::Status {
            status,
            message: body.into(),
            retryable: false,
            headers: Default::default(),
        }
    }

    #[test]
    fn a_mistral_422_names_a_droppable_param_through_the_plain_dialect() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        assert_eq!(
            provider
                .droppable_param(&rejection(422, MISTRAL_UNKNOWN_FIELD))
                .as_deref(),
            Some("definitely_not_a_param")
        );
        assert_eq!(
            provider
                .droppable_param(&rejection(422, MISTRAL_BOTH_CAP_FIELDS))
                .as_deref(),
            Some("max_completion_tokens")
        );

        // Azure reads its own shape, so the same body is not its rejection to claim.
        let azure = OpenAiProvider::with_dialect(
            reqwest::Client::new(),
            "https://acme.openai.azure.com".into(),
            ProviderDialect::AzureOpenAi {
                api_version: "2024-10-21".into(),
            },
        );
        assert_eq!(
            azure.droppable_param(&rejection(422, MISTRAL_UNKNOWN_FIELD)),
            None
        );
    }

    #[test]
    fn an_arbitrary_422_is_never_a_droppable_param() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://x".into());
        let openai_shaped = json!({
            "error": {
                "message": "Unsupported value: 'temperature' does not support 0.1 with this model.",
                "param": "temperature",
                "code": "unsupported_value"
            }
        })
        .to_string();
        for body in [
            // OpenAI's own droppable shape keeps its 400-only scope.
            openai_shaped.as_str(),
            // A different validation failure on a top-level field.
            r#"{"object":"error","message":{"detail":[{"type":"missing","loc":["body","messages"]}]}}"#,
            r#"{"detail":"Unprocessable Entity"}"#,
            "not json",
        ] {
            assert_eq!(
                provider.droppable_param(&rejection(422, body)),
                None,
                "body {body}"
            );
        }
        // And the same Mistral body on a status that is neither 400 nor 422 is not read.
        assert_eq!(
            provider.droppable_param(&rejection(500, MISTRAL_UNKNOWN_FIELD)),
            None
        );
    }

    /// Assert, through the wire, that one `chat` call sends exactly the cap field `field`
    /// set to `cap` — and not its alias beside it, which a strict server rejects.
    async fn assert_chat_sends_only_cap(req: ChatRequest, field: &'static str, cap: i64) {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .match_request(move |r| carries_only_cap(r, field, cap))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(ok_completion())
            .expect(1)
            .create_async()
            .await;
        // Called directly, as react-agent does: no retry loop sits between us and the wire.
        OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat(&req, &resolved("gpt-4o-mini", None))
            .await
            .unwrap();
        mock.assert_async().await;
    }

    fn chat_request(extra: Value) -> ChatRequest {
        let mut body = json!({ "messages": [{ "role": "user", "content": "hi" }] });
        body.as_object_mut()
            .expect("literal is an object")
            .extend(extra.as_object().expect("extra is an object").clone());
        serde_json::from_value(body).expect("valid chat request")
    }

    #[tokio::test]
    async fn a_named_cap_is_sent_as_the_single_default_max_completion_tokens() {
        assert_chat_sends_only_cap(
            chat_request(json!({ "max_tokens": 256 })),
            "max_completion_tokens",
            256,
        )
        .await;
    }

    #[tokio::test]
    async fn a_client_sending_both_spellings_reaches_the_wire_with_one() {
        // The resolved/named cap wins and replaces the alias; the two never ride together.
        assert_chat_sends_only_cap(
            chat_request(json!({ "max_tokens": 256, "max_completion_tokens": 64 })),
            "max_completion_tokens",
            256,
        )
        .await;
    }

    #[tokio::test]
    async fn a_client_alias_alone_passes_through_untouched() {
        assert_chat_sends_only_cap(
            chat_request(json!({ "max_completion_tokens": 64 })),
            "max_completion_tokens",
            64,
        )
        .await;
    }

    #[tokio::test]
    async fn a_cap_parked_in_extra_goes_out_as_max_tokens_alone() {
        // The shape the retry loop leaves after a provider refuses `max_completion_tokens`:
        // the named fields are empty and the cap rides in `extra`. The provider must send
        // it as it is, not rebuild `max_completion_tokens` beside it.
        let mut req = chat_request(json!({}));
        req.extra.insert("max_tokens".to_string(), json!(100));
        assert_chat_sends_only_cap(req, "max_tokens", 100).await;
    }

    #[tokio::test]
    async fn the_streaming_path_also_sends_a_single_max_completion_tokens() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/chat/completions")
            .match_request(|r| carries_only_cap(r, "max_completion_tokens", 100))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body("data: [DONE]\n\n")
            .expect(1)
            .create_async()
            .await;
        let stream = OpenAiProvider::new(reqwest::Client::new(), server.url())
            .chat_stream(
                &chat_request(json!({ "max_tokens": 100, "stream": true })),
                &resolved("gpt-4o-mini", None),
            )
            .await
            .unwrap();
        assert_eq!(stream.count().await, 0); // only `[DONE]`; nothing to parse
        mock.assert_async().await;
    }

    const AGENT: &str = "0f8e4d2a-5c1b-4f3e-9a7d-2b6c8e1f4a90";

    /// `resolved` for a call from a known agent.
    fn agent_call(model: &str) -> ResolvedConfig {
        ResolvedConfig {
            agent_id: AGENT.into(),
            ..resolved(model, None)
        }
    }

    fn plain_request() -> ChatRequest {
        serde_json::from_value(json!({
            "messages": [{ "role": "user", "content": "Fix the failing test." }]
        }))
        .unwrap()
    }

    /// The body the endpoint receives for a plain request from an agent on `model`, through
    /// `provider_for` with `cfg`: built-in OpenAI, or an OpenAI-shaped custom endpoint.
    async fn gateway_body(
        cfg: crate::config::GatewayConfig,
        custom: bool,
        model: &str,
        stream: bool,
    ) -> Value {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
        let capture = std::sync::Arc::clone(&seen);
        let mut server = mockito::Server::new_async().await;
        let _m = server
            .mock("POST", "/chat/completions")
            .with_status(200)
            .with_body_from_request(move |request| {
                *capture.lock().unwrap() = serde_json::from_slice(request.body().unwrap()).unwrap();
                if stream {
                    b"data: [DONE]\n\n".to_vec()
                } else {
                    ok_completion().into_bytes()
                }
            })
            .create_async()
            .await;
        let cfg = crate::config::GatewayConfig {
            openai_api_base: server.url(),
            ..cfg
        };
        let endpoint = crate::resolver::CustomEndpoint {
            base_url: server.url(),
            dialect: ProviderDialect::OpenAi,
            public_only: false,
        };
        let (name, endpoint) = if custom {
            ("self-hosted", Some(&endpoint))
        } else {
            ("openai", None)
        };
        let provider =
            crate::providers::provider_for(name, endpoint, &reqwest::Client::new(), &cfg).unwrap();

        if stream {
            let chunks = provider
                .chat_stream(&plain_request(), &agent_call(model))
                .await
                .unwrap();
            chunks.collect::<Vec<_>>().await;
        } else {
            provider
                .chat(&plain_request(), &agent_call(model))
                .await
                .unwrap();
        }
        seen.lock().unwrap().take()
    }

    #[test]
    fn openai_models_before_gpt_5_6_route_by_the_cache_key() {
        for model in [
            "gpt-4o",
            "gpt-4o-mini",
            "chatgpt-4o-latest",
            "gpt-4.1-mini",
            "gpt-5",
            "gpt-5.5",
            "gpt-5.5-pro",
            "o3",
            "o4-mini",
            "ft:gpt-4.1-mini:acme::abc123",
        ] {
            assert!(routes_by_cache_key(model), "{model}");
        }
        for model in [
            "gpt-5.6",
            "gpt-5.10",
            "gpt-6",
            "omni-moderation-latest",
            "text-embedding-3-small",
        ] {
            assert!(!routes_by_cache_key(model), "{model}");
        }
    }

    #[test]
    fn the_router_keys_the_prompt_cache_by_agent_unless_the_agent_did() {
        let mut out = plain_request();
        add_cache_key(&mut out.extra, &agent_call("gpt-5.5"));
        assert_eq!(out.extra[PROMPT_CACHE_KEY], AGENT);

        let mut own: ChatRequest = serde_json::from_value(json!({
            "messages": [{ "role": "user", "content": "Fix the failing test." }],
            "prompt_cache_key": "user-7"
        }))
        .unwrap();
        add_cache_key(&mut own.extra, &agent_call("gpt-5.5"));
        assert_eq!(own.extra[PROMPT_CACHE_KEY], "user-7");
    }

    #[test]
    fn only_the_messages_and_tools_that_change_are_copied_for_openai() {
        let provider = OpenAiProvider::new(reqwest::Client::new(), "http://unused".into())
            .with_strict_media(true)
            .with_max_tools(2);
        let png = "iVBORw0KGgo=";
        let req: ChatRequest = serde_json::from_value(json!({
            "messages": [
                { "role": "system", "content": "be brief" },
                { "role": "user", "content": [{ "type": "text", "text": "old turn" }, image(png)] },
                { "role": "user", "content": [{ "type": "text", "text": "marked", "cache_control": { "type": "ephemeral" } }] },
                { "role": "user", "content": [{ "type": "image_url", "image_url": { "url": format!("data:IMAGE/PNG;base64,{png}") } }] },
                { "role": "user", "content": "plain" }
            ],
            "tools": [
                { "type": "function", "function": { "name": "a", "parameters": {} } },
                { "type": "function", "function": { "name": "b", "parameters": {} } }
            ]
        }))
        .unwrap();
        let cfg = resolved("gpt-4o", None);

        let out = provider.outbound(&req, &cfg, false).unwrap();
        let copied: Vec<bool> = out
            .messages
            .iter()
            .map(|m| matches!(m, Cow::Owned(_)))
            .collect();
        assert_eq!(copied, [false, false, true, true, false]);
        assert!(matches!(out.tools, Some(Cow::Borrowed(_))));
        let body = serde_json::to_value(&out).unwrap();
        assert!(
            body["messages"][2]["content"][0]
                .get("cache_control")
                .is_none()
        );
        assert_eq!(
            body["messages"][3]["content"][0]["image_url"]["url"],
            format!("data:image/png;base64,{png}")
        );

        let mut over_cap = req.clone();
        over_cap.messages.truncate(1);
        over_cap.tools.as_mut().unwrap().push(
            serde_json::from_value(
                json!({ "type": "function", "function": { "name": "c", "parameters": {} } }),
            )
            .unwrap(),
        );
        let out = provider.outbound(&over_cap, &cfg, false).unwrap();
        assert!(matches!(out.tools, Some(Cow::Owned(ref kept)) if kept.len() == 2));
    }

    #[test]
    fn gpt_5_6_and_a_call_without_an_agent_get_no_cache_key() {
        let mut newer = plain_request();
        add_cache_key(&mut newer.extra, &agent_call("gpt-5.6"));
        let mut no_agent = plain_request();
        add_cache_key(&mut no_agent.extra, &resolved("gpt-5.5", None));

        assert!(!newer.extra.contains_key(PROMPT_CACHE_KEY));
        assert!(!no_agent.extra.contains_key(PROMPT_CACHE_KEY));
    }

    #[tokio::test]
    async fn the_default_gateway_config_keys_openais_prompt_cache_by_agent() {
        for stream in [false, true] {
            let body = gateway_body(Default::default(), false, "gpt-5.5", stream).await;

            assert_eq!(body[PROMPT_CACHE_KEY], AGENT, "stream: {stream}");
        }
    }

    #[tokio::test]
    async fn a_custom_openai_shaped_endpoint_gets_no_cache_key() {
        // A self-hosted server may not know the field, so only OpenAI itself gets it.
        let body = gateway_body(Default::default(), true, "gpt-5.5", false).await;

        assert_eq!(body["messages"][0]["content"], "Fix the failing test.");
        assert!(body.get(PROMPT_CACHE_KEY).is_none());
    }

    #[tokio::test]
    async fn without_the_flag_openai_gets_no_cache_key() {
        let off = crate::config::GatewayConfig {
            cache_markers_enabled: false,
            ..Default::default()
        };

        let body = gateway_body(off, false, "gpt-5.5", false).await;

        assert_eq!(body["messages"][0]["content"], "Fix the failing test.");
        assert!(body.get(PROMPT_CACHE_KEY).is_none());
    }
}
