//! The rules for a call on a granted key, end to end through the mounted LLM router.
//!
//! A call that runs on a key grant is held to a list of request fields, has the fields the
//! gateway owns set from the grant, and gets the provider's failures back in the gateway's words
//! (`oss/llm-router/src/granted/`). The unit tests there cover each rule on its own; this file
//! covers what only the mounted router shows: that every route applies them, what the upstream
//! really receives, and what the caller and the key's keeper are really told.
//!
//! Every test is `#[serial]`: `GatewayConfig::from_env()` is read once when the app boots, so the
//! upstream stub's address has to be in the environment before the server starts.
//!
//!   cargo test -p nasiko-server --test granted_call_rules -- --test-threads=1

mod common;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use common::TestServer;
use mockito::Matcher;
use nasiko_llm_router::error::GatewayError;
use nasiko_llm_router::grants::{
    GrantAnswer, GrantChoices, GrantOutlook, GrantRequest, KeyFailure, KeyGrant, KeyGrantRef,
    KeyGrants,
};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

const JWT_SECRET: &str = "granted-rules-test-secret";
const PLATFORM_KEY: &str = "sk-platform-test";
const GRANT_KEY: &str = "sk-granted-test";
const END_USER: &str = "person-1";
/// A model name the caller sends that is not the grant's.
const CALLER_MODEL: &str = "caller-model";
/// Text only the provider's own error carries, to be found nowhere in what the caller is told.
const PROVIDER_SECRET: &str = "org-secret-1234";

const CHAT_OK: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":1,
    "model":"gpt-4.1-mini","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},
    "finish_reason":"stop"}],"usage":{"prompt_tokens":11,"completion_tokens":7,"total_tokens":18}}"#;
const RESPONSES_OK: &str = r#"{"id":"resp_1","object":"response","status":"completed",
    "model":"gpt-4.1-mini","output":[{"type":"message","id":"msg_1","role":"assistant",
    "status":"completed","content":[{"type":"output_text","text":"hi","annotations":[]}]}],
    "usage":{"input_tokens":11,"output_tokens":7,"total_tokens":18}}"#;
const MESSAGES_OK: &str = r#"{"id":"msg_1","type":"message","role":"assistant",
    "model":"claude-3-5-haiku-latest","content":[{"type":"text","text":"hi"}],
    "stop_reason":"end_turn","usage":{"input_tokens":11,"output_tokens":7}}"#;
const GEMINI_OK: &str = r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"hi"}]},
    "finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":11,"candidatesTokenCount":7,
    "totalTokenCount":18}}"#;

// ─── The fake host ───────────────────────────────────────────────────────────

/// A host that grants every call a key on `provider` and `model` (or none, for the calls that
/// must run as they do today), and records what it is told about the key.
struct Host {
    provider: &'static str,
    model: &'static str,
    granting: bool,
    failed: Mutex<Vec<KeyFailure>>,
}

impl Host {
    fn granting(provider: &'static str, model: &'static str) -> Arc<Self> {
        Arc::new(Self {
            provider,
            model,
            granting: true,
            failed: Mutex::new(Vec::new()),
        })
    }

    fn not_granting() -> Arc<Self> {
        Arc::new(Self {
            provider: "openai",
            model: "",
            granting: false,
            failed: Mutex::new(Vec::new()),
        })
    }

    fn failed(&self) -> Vec<KeyFailure> {
        self.failed.lock().unwrap().clone()
    }
}

#[async_trait]
impl KeyGrants for Host {
    async fn grant_for(&self, _: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError> {
        if !self.granting {
            return Ok(GrantAnswer::NotGranted);
        }
        Ok(GrantAnswer::Granted(KeyGrant {
            reference: KeyGrantRef {
                grant_id: Uuid::new_v4(),
                key_id: Uuid::new_v4(),
            },
            provider: self.provider.into(),
            model: self.model.into(),
            api_key: GRANT_KEY.into(),
            end_user: END_USER.into(),
            record: json!({}),
        }))
    }

    async fn outlook_for(
        &self,
        _: Uuid,
        _: Uuid,
        _: Option<&str>,
    ) -> Result<GrantOutlook, GatewayError> {
        Ok(GrantOutlook::NotGranted)
    }

    async fn choices_for(&self, _: Option<Uuid>, _: Uuid) -> Result<GrantChoices, GatewayError> {
        Ok(GrantChoices::None)
    }

    async fn key_failed(&self, _: KeyGrantRef, failure: KeyFailure) {
        self.failed.lock().unwrap().push(failure);
    }
}

// ─── A running router with a stub upstream ───────────────────────────────────

struct Rig {
    server: TestServer,
    upstream: mockito::ServerGuard,
    host: Arc<Host>,
    bearer: String,
    traceparent: String,
}

impl Rig {
    async fn start(host: Arc<Host>) -> Self {
        let upstream = mockito::Server::new_async().await;
        let url = upstream.url();
        // SAFETY: serialized by #[serial] within this test binary.
        unsafe {
            std::env::set_var("OPENAI_BASE_URL", &url);
            std::env::set_var("ANTHROPIC_BASE_URL", format!("{url}/v1"));
            std::env::set_var("GOOGLE_GEMINI_BASE_URL", format!("{url}/v1beta"));
            std::env::set_var("OPENROUTER_BASE_URL", format!("{url}/api/v1"));
            std::env::set_var("AGENT_JWT_SECRET", JWT_SECRET);
            std::env::set_var("PLATFORM_OPENAI_API_KEY", PLATFORM_KEY);
        }
        let server = TestServer::start_with_key_grants(host.clone()).await;

        let unique = Uuid::new_v4().simple().to_string();
        let owner: Uuid =
            sqlx::query_scalar("INSERT INTO users (username, email) VALUES ($1, $2) RETURNING id")
                .bind(format!("gcr-{unique}"))
                .bind(format!("gcr-{unique}@test.local"))
                .fetch_one(&server.db)
                .await
                .expect("seed user");
        let agent: Uuid = sqlx::query_scalar(
            "INSERT INTO agents (name, owner_id, image, status) \
             VALUES ($1, $2, 'nasiko/echo:1.0.0', 'running') RETURNING id",
        )
        .bind(format!("gcr-agent-{unique}"))
        .bind(owner)
        .fetch_one(&server.db)
        .await
        .expect("seed agent");
        // The owner chats with their own agent: any other caller would run on their own default
        // config when the call is not granted, which is today's rule and not what is tested here.
        let (_, traceparent) = common::open_flow(&server.db, owner, agent).await;
        let bearer = nasiko_llm_router::auth::mint_agent_token(
            &agent.to_string(),
            &owner.to_string(),
            JWT_SECRET,
            3600,
            jsonwebtoken::Algorithm::HS256,
        )
        .expect("mint agent token");
        Self {
            server,
            upstream,
            host,
            bearer,
            traceparent,
        }
    }

    async fn post(&self, path: &str, body: &Value) -> reqwest::Response {
        self.server
            .client
            .post(self.server.url(path))
            .bearer_auth(&self.bearer)
            .header("traceparent", &self.traceparent)
            .json(body)
            .send()
            .await
            .expect("llm request")
    }

    async fn finish(self) {
        self.server.cleanup().await;
    }
}

// ─── The four wire formats a caller speaks ───────────────────────────────────

/// One wire format: where a caller posts, the provider the grant names for it and how that
/// provider's upstream looks.
struct Surface {
    name: &'static str,
    path: &'static str,
    provider: &'static str,
    model: &'static str,
    upstream_path: String,
    key_header: (&'static str, String),
    ok: &'static str,
    /// The smallest body the route admits, naming a model that is not the grant's.
    minimal: Value,
}

fn chat() -> Surface {
    Surface {
        name: "chat completions",
        path: "/v1/chat/completions",
        provider: "openai",
        model: "gpt-4.1-mini",
        upstream_path: "/v1/chat/completions".into(),
        key_header: ("authorization", format!("Bearer {GRANT_KEY}")),
        ok: CHAT_OK,
        minimal: json!({"model": CALLER_MODEL, "messages": [{"role": "user", "content": "hello"}]}),
    }
}

fn responses() -> Surface {
    Surface {
        name: "responses",
        path: "/v1/responses",
        provider: "openai",
        model: "gpt-4.1-mini",
        upstream_path: "/v1/responses".into(),
        key_header: ("authorization", format!("Bearer {GRANT_KEY}")),
        ok: RESPONSES_OK,
        minimal: json!({"model": CALLER_MODEL, "input": "hello"}),
    }
}

fn messages() -> Surface {
    Surface {
        name: "messages",
        path: "/v1/messages",
        provider: "anthropic",
        model: "claude-3-5-haiku-latest",
        upstream_path: "/v1/messages".into(),
        key_header: ("x-api-key", GRANT_KEY.into()),
        ok: MESSAGES_OK,
        minimal: json!({
            "model": CALLER_MODEL, "max_tokens": 10,
            "messages": [{"role": "user", "content": "hello"}],
        }),
    }
}

fn gemini() -> Surface {
    Surface {
        name: "gemini",
        path: "/v1beta/models/caller-model:generateContent",
        provider: "gemini",
        model: "gemini-2.5-flash",
        upstream_path: "/v1beta/models/gemini-2.5-flash:generateContent".into(),
        key_header: ("x-goog-api-key", GRANT_KEY.into()),
        ok: GEMINI_OK,
        minimal: json!({"contents": [{"role": "user", "parts": [{"text": "hello"}]}]}),
    }
}

fn surfaces() -> [Surface; 4] {
    [chat(), responses(), messages(), gemini()]
}

impl Surface {
    /// A 200 from the provider for a call made with the grant's key whose body matches `body`.
    /// Expected to be hit exactly `hits` times, so a test fails on the mock's own count if the
    /// upstream saw anything else.
    async fn mock_ok(
        &self,
        upstream: &mut mockito::ServerGuard,
        body: Matcher,
        hits: usize,
    ) -> mockito::Mock {
        upstream
            .mock("POST", self.upstream_path.as_str())
            .match_header(self.key_header.0, self.key_header.1.as_str())
            .match_body(body)
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(self.ok)
            .expect(hits)
            .create_async()
            .await
    }

    /// Matches only a body that names the grant's model. Gemini's model is in the path, which
    /// `mock_ok` already pins.
    fn names_the_grants_model(&self) -> Matcher {
        match self.provider {
            "gemini" => Matcher::Any,
            _ => Matcher::PartialJson(json!({ "model": self.model })),
        }
    }

    /// A tool the provider runs itself, as this format spells one, and how a refusal names it.
    fn provider_run_tool(&self) -> (Value, String) {
        match self.name {
            "gemini" => (
                json!([{"codeExecution": {}}]),
                "tools[0].codeExecution".into(),
            ),
            "messages" => (
                json!([{"type": "code_execution_20250522", "name": "x"}]),
                r#"tools[0] (type "code_execution_20250522")"#.into(),
            ),
            // Chat tools are parsed into function tools first, so the entry keeps a `function`.
            "chat completions" => (
                json!([{"type": "code_interpreter", "function": {"name": "x"}}]),
                r#"tools[0] (type "code_interpreter")"#.into(),
            ),
            _ => (
                json!([{"type": "code_interpreter"}]),
                r#"tools[0] (type "code_interpreter")"#.into(),
            ),
        }
    }
}

/// The text of a refusal or failure body, with its `error.code`.
async fn error_of(res: reqwest::Response) -> (String, String) {
    let body: Value = res.json().await.expect("an error body");
    let text = |pointer: &str| {
        body.pointer(pointer)
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    (
        text("/error/code").unwrap_or_default(),
        text("/error/message").unwrap_or_else(|| body.to_string()),
    )
}

// ─── What a granted call may send ────────────────────────────────────────────

/// The fields the harnesses send, as the list admits them. What reaches the upstream is checked
/// for what that wire format's route carries; Messages and Gemini are translated into the
/// gateway's own request and drop most of them, granted or not, so there the test asserts
/// admission and what the route does carry.
async fn assert_admitted_fields_reach_upstream(surface: Surface, body: Value, carried: Matcher) {
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let reached = surface.mock_ok(&mut rig.upstream, carried, 1).await;

    let res = rig.post(surface.path, &body).await;
    let status = res.status();
    let text = res.text().await;
    assert_eq!(status, 200, "{}: {text:?}", surface.name);
    reached.assert_async().await;
    rig.finish().await;
}

#[tokio::test]
#[serial]
async fn every_admitted_field_reaches_the_upstream_on_chat_completions() {
    let body = json!({
        "model": CALLER_MODEL, "stream": false,
        "messages": [
            {"role": "system", "content": "rules"},
            {"role": "user", "content": "hello"},
        ],
        "tools": [{"type": "function", "function": {"name": "Read", "parameters": {"type": "object"}}}],
        "tool_choice": "auto", "parallel_tool_calls": true,
        "temperature": 0.2, "top_p": 0.9, "seed": 7, "max_tokens": 50, "stop": ["END"],
        "response_format": {"type": "json_object"}, "reasoning_effort": "low",
        "prompt_cache_key": "k", "safety_identifier": "someone",
    });
    let carried = Matcher::PartialJson(json!({
        "model": chat().model, "temperature": 0.2, "top_p": 0.9, "seed": 7,
        "max_completion_tokens": 50, "parallel_tool_calls": true,
        "response_format": {"type": "json_object"}, "prompt_cache_key": "k",
        "safety_identifier": END_USER,
    }));
    assert_admitted_fields_reach_upstream(chat(), body, carried).await;
}

#[tokio::test]
#[serial]
async fn every_admitted_field_reaches_the_upstream_on_responses() {
    let body = json!({
        "model": CALLER_MODEL, "instructions": "rules", "stream": false,
        "input": [{"role": "user", "content": [{"type": "input_text", "text": "hello"}]}],
        "tools": [{"type": "web_search"}], "tool_choice": "auto", "parallel_tool_calls": true,
        "max_tool_calls": 4, "temperature": 0.2, "max_output_tokens": 100,
        "text": {"verbosity": "low"}, "reasoning": {"effort": "high"},
        "include": ["reasoning.encrypted_content"], "prompt_cache_key": "k",
        "safety_identifier": "someone", "store": false,
        "client_metadata": {"cli_version": "0.48.0"},
    });
    // The route forwards the body as it stands, so all of it reaches the upstream.
    let carried = Matcher::PartialJson(json!({
        "model": responses().model, "instructions": "rules", "parallel_tool_calls": true,
        "max_tool_calls": 4, "temperature": 0.2, "max_output_tokens": 100,
        "text": {"verbosity": "low"}, "reasoning": {"effort": "high"},
        "prompt_cache_key": "k", "client_metadata": {"cli_version": "0.48.0"},
        "store": false, "safety_identifier": END_USER,
    }));
    assert_admitted_fields_reach_upstream(responses(), body, carried).await;
}

#[tokio::test]
#[serial]
async fn every_admitted_field_reaches_the_upstream_on_messages() {
    let body = json!({
        "model": CALLER_MODEL, "max_tokens": 100, "stream": false,
        "system": [{"type": "text", "text": "rules", "cache_control": {"type": "ephemeral"}}],
        "messages": [{"role": "user", "content": [{"type": "text", "text": "hello"}]}],
        "tools": [{"name": "Read", "input_schema": {"type": "object"}}],
        "tool_choice": {"type": "auto"}, "temperature": 0.2, "top_p": 0.9, "top_k": 5,
        "stop_sequences": ["x"], "metadata": {"user_id": "someone"},
    });
    let carried = Matcher::PartialJson(json!({
        "model": messages().model, "max_tokens": 100, "temperature": 0.2,
        "metadata": {"user_id": END_USER},
    }));
    assert_admitted_fields_reach_upstream(messages(), body, carried).await;
}

#[tokio::test]
#[serial]
async fn every_admitted_field_reaches_the_upstream_on_gemini() {
    let body = json!({
        "systemInstruction": {"parts": [{"text": "rules"}]},
        "contents": [{"role": "user", "parts": [{"text": "hello"}]}],
        "tools": [{"functionDeclarations": [{"name": "Read"}]}],
        "toolConfig": {"functionCallingConfig": {"mode": "AUTO"}},
        "safetySettings": [{"category": "HARM_CATEGORY_HARASSMENT", "threshold": "BLOCK_NONE"}],
        "generationConfig": {"temperature": 0.2, "topP": 0.9, "maxOutputTokens": 10, "seed": 1},
    });
    assert_admitted_fields_reach_upstream(gemini(), body, Matcher::Any).await;
}

async fn assert_refused_by_name(surface: Surface) {
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let never = surface.mock_ok(&mut rig.upstream, Matcher::Any, 0).await;

    let (tool, tool_named) = surface.provider_run_tool();
    let cases = [
        (
            "models",
            json!(["openai/gpt-4o", "anthropic/claude"]),
            "models".to_string(),
        ),
        ("route", json!("fallback"), "route".into()),
        ("plugins", json!([{"id": "web"}]), "plugins".into()),
        ("service_tier", json!("priority"), "service_tier".into()),
        (
            "previous_response_id",
            json!("resp_123"),
            "previous_response_id".into(),
        ),
        ("tools", tool, tool_named),
        ("background", json!(true), "background".into()),
    ];
    for (field, value, named) in cases {
        let mut body = surface.minimal.clone();
        body[field] = value;
        let res = rig.post(surface.path, &body).await;
        assert_eq!(res.status(), 400, "{} {field}", surface.name);
        let (code, message) = error_of(res).await;
        assert_eq!(
            code, "not_available_on_granted_key",
            "{} {field}: {message}",
            surface.name
        );
        assert!(
            message.contains(&named),
            "{} {field}: the refusal should name `{named}`: {message}",
            surface.name
        );
    }
    never.assert_async().await;
    rig.finish().await;
}

#[tokio::test]
#[serial]
async fn a_field_not_on_the_list_is_refused_by_name_on_chat_completions() {
    assert_refused_by_name(chat()).await;
}

#[tokio::test]
#[serial]
async fn a_field_not_on_the_list_is_refused_by_name_on_responses() {
    assert_refused_by_name(responses()).await;
}

#[tokio::test]
#[serial]
async fn a_field_not_on_the_list_is_refused_by_name_on_messages() {
    assert_refused_by_name(messages()).await;
}

#[tokio::test]
#[serial]
async fn a_field_not_on_the_list_is_refused_by_name_on_gemini() {
    assert_refused_by_name(gemini()).await;
}

#[tokio::test]
#[serial]
async fn web_search_is_admitted_on_anthropic_openai_responses_and_gemini() {
    // Anthropic and Gemini translate the body into the gateway's own request and drop the tool;
    // only the Responses route reaches the provider with it (TRD 25 (13)).
    let anthropic = (
        messages(),
        json!({"tools": [{"type": "web_search_20250305", "name": "web_search", "max_uses": 3}]}),
        Matcher::Any,
    );
    let openai = (
        responses(),
        json!({"tools": [{"type": "web_search"}]}),
        Matcher::Regex(r#""type":\s*"web_search""#.into()),
    );
    let google = (
        gemini(),
        json!({"tools": [{"googleSearch": {}}]}),
        Matcher::Any,
    );
    for (surface, extra, reaches) in [anthropic, openai, google] {
        let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
        let reached = surface.mock_ok(&mut rig.upstream, reaches, 1).await;
        let mut body = surface.minimal.clone();
        body["tools"] = extra["tools"].clone();

        let res = rig.post(surface.path, &body).await;
        assert_eq!(
            res.status(),
            200,
            "{}: {:?}",
            surface.name,
            res.text().await
        );
        reached.assert_async().await;
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn openrouter_web_plugin_is_refused() {
    let mut rig = Rig::start(Host::granting("openrouter", "openai/gpt-4o-mini")).await;
    // Whatever route OpenRouter's calls take, nothing may reach it.
    let never = rig
        .upstream
        .mock("POST", Matcher::Any)
        .expect(0)
        .create_async()
        .await;

    for (extra, named) in [
        (
            json!({"plugins": [{"id": "web", "max_results": 5}]}),
            "plugins",
        ),
        (json!({"web_search_options": {}}), "web_search_options"),
    ] {
        let mut body = chat().minimal;
        body.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let res = rig.post("/v1/chat/completions", &body).await;
        assert_eq!(res.status(), 400, "{named}");
        let (code, message) = error_of(res).await;
        assert_eq!(code, "not_available_on_granted_key", "{named}: {message}");
        assert!(message.contains(named), "{named}: {message}");
    }
    never.assert_async().await;
    rig.finish().await;
}

// ─── What the gateway sets from the grant ────────────────────────────────────

#[tokio::test]
#[serial]
async fn model_sent_is_the_grants_on_every_route() {
    for surface in surfaces() {
        let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
        // Only a body naming the grant's model, on the grant's key, matches this mock; the caller
        // named another one.
        let reached = surface
            .mock_ok(&mut rig.upstream, surface.names_the_grants_model(), 1)
            .await;

        let res = rig.post(surface.path, &surface.minimal).await;
        assert_eq!(
            res.status(),
            200,
            "{}: {:?}",
            surface.name,
            res.text().await
        );
        reached.assert_async().await;
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn store_true_is_refused_and_store_goes_out_false() {
    let surface = responses();
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let stored = surface
        .mock_ok(
            &mut rig.upstream,
            Matcher::PartialJson(json!({"store": false})),
            1,
        )
        .await;

    let mut asks_to_store = surface.minimal.clone();
    asks_to_store["store"] = json!(true);
    let res = rig.post(surface.path, &asks_to_store).await;
    assert_eq!(res.status(), 400);
    let (code, message) = error_of(res).await;
    assert_eq!(code, "not_available_on_granted_key", "{message}");
    assert!(message.contains("store"), "{message}");

    // A caller that says nothing, or says false, goes out with `store: false`.
    let res = rig.post(surface.path, &surface.minimal).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    stored.assert_async().await;
    rig.finish().await;
}

#[tokio::test]
#[serial]
async fn end_user_field_is_set() {
    // OpenAI: whatever the caller put in `safety_identifier`, the upstream gets the grant's person.
    for surface in [chat(), responses()] {
        let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
        let named = Matcher::PartialJson(json!({"safety_identifier": END_USER}));
        let reached = surface.mock_ok(&mut rig.upstream, named, 1).await;
        let mut body = surface.minimal.clone();
        body["safety_identifier"] = json!("attacker");

        let res = rig.post(surface.path, &body).await;
        assert_eq!(
            res.status(),
            200,
            "{}: {:?}",
            surface.name,
            res.text().await
        );
        reached.assert_async().await;
        rig.finish().await;
    }

    // Anthropic: the same through `metadata.user_id`.
    let surface = messages();
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let named = Matcher::PartialJson(json!({"metadata": {"user_id": END_USER}}));
    let reached = surface.mock_ok(&mut rig.upstream, named, 1).await;
    let mut body = surface.minimal.clone();
    body["metadata"] = json!({"user_id": "attacker"});

    let res = rig.post(surface.path, &body).await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    reached.assert_async().await;
    rig.finish().await;
}

// ─── What a granted call gets back ───────────────────────────────────────────

/// The two routes whose provider is OpenAI: chat goes through the fallback chain, Responses
/// through its own `passthrough_error`, and a failure must read the same on both.
fn openai_routes() -> [Surface; 2] {
    [chat(), responses()]
}

/// A granted call whose upstream answers `status` with `provider_body`, and what the caller got.
async fn answered_with(
    surface: &Surface,
    status: usize,
    provider_body: &Value,
    extra_header: Option<(&str, &str)>,
) -> (Rig, reqwest::Response) {
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let mut mock = rig
        .upstream
        .mock("POST", surface.upstream_path.as_str())
        .with_status(status)
        .with_header("content-type", "application/json")
        .with_body(provider_body.to_string())
        .expect_at_least(1);
    if let Some((name, value)) = extra_header {
        mock = mock.with_header(name, value);
    }
    mock.create_async().await;
    let res = rig.post(surface.path, &surface.minimal).await;
    (rig, res)
}

#[tokio::test]
#[serial]
async fn rejected_key_marks_the_key_and_answers_502() {
    let rejection = json!({"error": {
        "message": format!("Incorrect API key provided: {PROVIDER_SECRET}"),
        "type": "invalid_request_error", "code": "invalid_api_key"}});
    for surface in openai_routes() {
        let (rig, res) = answered_with(&surface, 401, &rejection, None).await;

        assert_eq!(res.status(), 502, "{}", surface.name);
        let (code, message) = error_of(res).await;
        assert_eq!(code, "provider_key_rejected", "{}", surface.name);
        assert!(
            !message.contains(PROVIDER_SECRET),
            "{}: {message}",
            surface.name
        );
        assert_eq!(
            rig.host.failed(),
            vec![KeyFailure::Rejected],
            "{}",
            surface.name
        );
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn out_of_credit_marks_the_key_and_answers_502() {
    let spent = json!({"error": {
        "message": format!("You exceeded your current quota, {PROVIDER_SECRET}"),
        "type": "insufficient_quota", "code": "insufficient_quota"}});
    for surface in openai_routes() {
        let (rig, res) = answered_with(&surface, 429, &spent, None).await;

        assert_eq!(res.status(), 502, "{}", surface.name);
        let (code, message) = error_of(res).await;
        assert_eq!(code, "provider_account_out_of_credit", "{}", surface.name);
        assert!(
            !message.contains(PROVIDER_SECRET),
            "{}: {message}",
            surface.name
        );
        assert_eq!(
            rig.host.failed(),
            vec![KeyFailure::OutOfCredit],
            "{}",
            surface.name
        );
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn plain_403_and_5xx_mark_nothing() {
    let failure = json!({"error": {
        "message": format!("Project {PROVIDER_SECRET} does not have access to this model"),
        "type": "invalid_request_error"}});
    for surface in openai_routes() {
        for status in [403, 500, 503] {
            let (rig, res) = answered_with(&surface, status, &failure, None).await;

            assert_eq!(res.status(), 502, "{} {status}", surface.name);
            let (_, message) = error_of(res).await;
            assert!(
                message.contains("could not serve this request"),
                "{} {status}: {message}",
                surface.name
            );
            assert!(
                !message.contains(PROVIDER_SECRET),
                "{} {status}: {message}",
                surface.name
            );
            assert_eq!(
                rig.host.failed(),
                vec![],
                "{} {status} says nothing about the key",
                surface.name
            );
            rig.finish().await;
        }
    }
}

#[tokio::test]
#[serial]
async fn provider_429_keeps_status_and_retry_after_with_neutral_body() {
    let limited = json!({"error": {
        "message": format!("Rate limit reached for {PROVIDER_SECRET}"),
        "type": "requests", "code": "rate_limit_exceeded"}});
    for surface in openai_routes() {
        let (rig, res) = answered_with(&surface, 429, &limited, Some(("retry-after", "7"))).await;

        assert_eq!(res.status(), 429, "{}", surface.name);
        assert_eq!(
            res.headers().get("retry-after").map(|v| v.as_bytes()),
            Some(&b"7"[..]),
            "{}",
            surface.name
        );
        let (_, message) = error_of(res).await;
        assert!(
            message.contains("limiting requests"),
            "{}: {message}",
            surface.name
        );
        assert!(
            !message.contains(PROVIDER_SECRET),
            "{}: {message}",
            surface.name
        );
        assert_eq!(
            rig.host.failed(),
            vec![],
            "{}: a rate limit says nothing about the key",
            surface.name
        );
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn a_request_error_comes_back_in_the_providers_words() {
    let too_long = json!({"error": {
        "message": "maximum context length is 128000 tokens", "type": "invalid_request_error",
        "code": "context_length_exceeded"}});
    for surface in openai_routes() {
        let (rig, res) = answered_with(&surface, 400, &too_long, None).await;

        assert_eq!(res.status(), 400, "{}", surface.name);
        let (_, message) = error_of(res).await;
        assert!(
            message.contains("maximum context length"),
            "{}: {message}",
            surface.name
        );
        assert_eq!(rig.host.failed(), vec![], "{}", surface.name);
        rig.finish().await;
    }
}

#[tokio::test]
#[serial]
async fn account_headers_are_removed_from_a_success() {
    let surface = responses();
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    rig.upstream
        .mock("POST", "/v1/responses")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_header("openai-organization", PROVIDER_SECRET)
        .with_header("openai-project", "proj_secret")
        .with_header("x-ratelimit-remaining-requests", "5")
        .with_header("retry-after", "3")
        .with_header("x-request-id", "req_1")
        .with_body(surface.ok)
        .create_async()
        .await;

    let res = rig.post(surface.path, &surface.minimal).await;
    assert_eq!(res.status(), 200);
    let headers = res.headers();
    for account in [
        "openai-organization",
        "openai-project",
        "x-ratelimit-remaining-requests",
        "retry-after",
    ] {
        assert!(
            headers.get(account).is_none(),
            "{account} reached the caller"
        );
    }
    assert!(headers.get("x-request-id").is_some(), "the rest is kept");
    rig.finish().await;
}

#[tokio::test]
#[serial]
async fn error_inside_stream_ends_neutrally() {
    let surface = responses();
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    let mut marked = Vec::new();

    // A native Responses stream's own failure event, worded from its error code.
    for (code, words, key_failure) in [
        (
            "invalid_api_key",
            "provider_key_rejected",
            Some(KeyFailure::Rejected),
        ),
        (
            "insufficient_quota",
            "provider_account_out_of_credit",
            Some(KeyFailure::OutOfCredit),
        ),
        ("server_error", "could not serve this request", None),
    ] {
        let events = format!(
            "event: response.created\ndata: {}\n\nevent: response.failed\ndata: {}\n\n",
            json!({"type": "response.created", "response": {"id": "resp_1", "status": "in_progress"}}),
            json!({"type": "response.failed", "response": {"id": "resp_1", "status": "failed",
                "error": {"code": code, "message": format!("{PROVIDER_SECRET} said {code}")}}}),
        );
        rig.upstream
            .mock("POST", "/v1/responses")
            .match_body(Matcher::PartialJson(json!({"input": code})))
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(events)
            .create_async()
            .await;

        let body = json!({"model": CALLER_MODEL, "input": code, "stream": true});
        let res = rig.post(surface.path, &body).await;
        assert_eq!(res.status(), 200, "{code}");
        let text = res.text().await.expect("a stream body");
        assert!(text.contains(words), "{code}: {text}");
        assert!(!text.contains(PROVIDER_SECRET), "{code}: {text}");
        marked.extend(key_failure);
        assert_eq!(rig.host.failed(), marked, "{code}");
    }
    rig.finish().await;

    // A stream that breaks off mid-way ends cleanly and says nothing of the provider, and the key
    // is not marked for it.
    let surface = chat();
    let mut rig = Rig::start(Host::granting(surface.provider, surface.model)).await;
    rig.upstream
        .mock("POST", "/v1/chat/completions")
        .with_status(200)
        .with_header("content-type", "text/event-stream")
        .with_chunked_body(|out| {
            out.write_all(
                br#"data: {"id":"c1","object":"chat.completion.chunk","created":1,"model":"gpt-4.1-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"hi"},"finish_reason":null}]}

"#,
            )?;
            Err(std::io::Error::other(format!("{PROVIDER_SECRET} connection reset")))
        })
        .create_async()
        .await;
    let mut body = surface.minimal.clone();
    body["stream"] = json!(true);

    let res = rig.post(surface.path, &body).await;
    assert_eq!(res.status(), 200);
    let text = res.text().await.unwrap_or_default();
    assert!(!text.contains(PROVIDER_SECRET), "{text}");
    assert_eq!(
        rig.host.failed(),
        vec![],
        "a broken connection says nothing about the key"
    );
    rig.finish().await;
}

// ─── A call that is not granted ──────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn a_call_without_a_grant_is_untouched() {
    // The same fields a granted call is refused for go through on the caller's own key, and the
    // reply keeps the provider's headers.
    let mut rig = Rig::start(Host::not_granting()).await;
    let own_responses = rig
        .upstream
        .mock("POST", "/v1/responses")
        .match_header("authorization", format!("Bearer {PLATFORM_KEY}").as_str())
        .match_body(Matcher::PartialJson(json!({
            "model": "gpt-4o-mini", "store": true, "previous_response_id": "resp_0",
            "service_tier": "priority", "background": false,
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_header("retry-after", "3")
        .with_header("x-request-id", "req_1")
        .with_body(RESPONSES_OK)
        .expect(1)
        .create_async()
        .await;
    let own_chat = rig
        .upstream
        .mock("POST", "/v1/chat/completions")
        .match_header("authorization", format!("Bearer {PLATFORM_KEY}").as_str())
        .match_body(Matcher::PartialJson(json!({
            "model": "gpt-4o-mini", "service_tier": "flex", "plugins": [{"id": "web"}],
        })))
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(CHAT_OK)
        .expect(1)
        .create_async()
        .await;

    let res = rig
        .post(
            "/v1/responses",
            &json!({
                "model": "gpt-4o-mini", "input": "hello", "store": true,
                "previous_response_id": "resp_0", "service_tier": "priority", "background": false,
            }),
        )
        .await;
    assert_eq!(res.status(), 200, "{:?}", res.headers());
    assert_eq!(
        res.headers().get("retry-after").map(|v| v.as_bytes()),
        Some(&b"3"[..])
    );

    let res = rig
        .post(
            "/v1/chat/completions",
            &json!({"model": "gpt-4o-mini", "messages": [{"role": "user", "content": "hello"}],
                    "service_tier": "flex", "plugins": [{"id": "web"}]}),
        )
        .await;
    assert_eq!(res.status(), 200, "{:?}", res.text().await);
    own_chat.assert_async().await;
    own_responses.assert_async().await;
    rig.finish().await;
}
