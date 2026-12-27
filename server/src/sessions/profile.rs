//! The profile a harness session runs under: which model it asks the platform's LLM router for,
//! and the settings each harness needs to actually go there.
//!
//! The harness images are generic. They carry no model, no provider and no endpoint, because
//! those are the session user's: the model comes from the key grant that covers the session's
//! agent, else from the LLM config the router resolves for it, the user's own harness agent (the
//! config attached to it, else the user's default, else the platform default), and the router
//! and MCP gateway are reached with the sandbox's own
//! credentials ([`super::identity::session_env`]). What this module adds is the harness-specific
//! shape of those settings — a config object in the env for OpenCode and for Codex, plain env
//! for Claude Code — rendered per turn so a changed setting reaches a running sandbox on its next
//! turn (a handshake-mode shim restarts the harness on a changed configuration).
//!
//! Each harness talks one provider dialect to the router: OpenCode and Codex the OpenAI one,
//! Claude Code the Anthropic one. The router routes a harness agent's calls by that dialect, so
//! a model whose provider is not the dialect's is not rendered: the platform default is used
//! when it fits, and otherwise the harness is left to its own default, which the turn then
//! reports loudly rather than routing a model to the wrong provider.

use std::collections::HashMap;

use nasiko_llm_router::{GatewayConfig, GrantOutlook, KeyGrants};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use crate::coding::proxy::{CodexPosture, CodingAgentKind};

/// The env key that carries the profile's files to the shim (a JSON array of [`ProfileFile`]).
/// The server's configure body moves it into the `files` block; an env-mode shim reads it from
/// its environment. Either way it is written to disk before the harness starts.
pub const FILES_ENV: &str = "HARNESS_FILES";

/// The OpenCode provider id the rendered config registers the router under.
const OPENCODE_PROVIDER: &str = "nasiko";
/// The Codex provider id the rendered config registers the router under.
const CODEX_PROVIDER: &str = "nasiko";
const ROUTER_DISPLAY_NAME: &str = "Nasiko LLM router";

/// Where a session's model came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSource {
    /// The LLM config the router resolves for the session's agent: the one attached to it, else
    /// its owner's default.
    Configured,
    /// The deployment's `DEFAULT_PROVIDER`/`DEFAULT_MODEL`.
    PlatformDefault,
    /// The key grant that covers the session's agent, which runs instead of any config.
    Granted,
}

/// The provider and model a session should ask the router for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: String,
    pub model: String,
    pub source: ModelSource,
}

impl ModelChoice {
    fn platform_default(gateway: &GatewayConfig) -> Self {
        Self {
            provider: gateway.default_provider.clone(),
            model: gateway.default_model.clone(),
            source: ModelSource::PlatformDefault,
        }
    }
}

/// The provider and model of the key grant that covers `agent_id` for `owner`, which the router
/// runs instead of any config (`model_pick`, the model its owner picked for the chat, is the
/// grant's hint for which of its models to run); else of the LLM config the router resolves for `agent_id` (the
/// config attached to the agent, else its owner's default: `nasiko_llm_router`'s registry); else
/// the platform default. For a session bound to the user's own harness agent that is the user's
/// choice.
///
/// The model is the config's `model`, else its tier models in the router's own fallback order.
/// A read failure logs and falls back to the platform default: the choice is a preference, and a
/// turn that cannot read it should still run. A grant that refuses the agent, or cannot be read,
/// falls through to the LLM config: the router is the one that refuses the turn.
pub async fn model_choice_for_agent(
    db: &PgPool,
    grants: &dyn KeyGrants,
    agent_id: Uuid,
    owner: Uuid,
    model_pick: Option<&str>,
    gateway: &GatewayConfig,
) -> ModelChoice {
    let platform = ModelChoice::platform_default(gateway);
    match grants.outlook_for(agent_id, owner, model_pick).await {
        Ok(GrantOutlook::Granted(grant)) => {
            return ModelChoice {
                provider: grant.provider,
                model: grant.model,
                source: ModelSource::Granted,
            };
        }
        Ok(GrantOutlook::NotGranted | GrantOutlook::Refused(_)) => {}
        Err(e) => {
            tracing::warn!(%agent_id, error = %e, "harness profile: could not read the agent's key grant; using its LLM config");
        }
    }
    let row: Result<Option<DefaultConfigRow>, sqlx::Error> = sqlx::query_as(
        "SELECT c.provider, c.model, c.tier1_model, c.tier2_model, c.tier3_model \
         FROM agents a \
         JOIN llm_configs c ON c.deleted_at IS NULL \
          AND (c.id = a.llm_config_id OR (c.created_by = a.owner_id AND c.is_default)) \
         WHERE a.id = $1 \
         ORDER BY COALESCE(c.id = a.llm_config_id, false) DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await;
    match row {
        Ok(Some(row)) => choice_from_row(row, platform),
        Ok(None) => platform,
        Err(e) => {
            tracing::warn!(%agent_id, error = %e, "harness profile: could not read the agent's LLM config; using the platform default");
            platform
        }
    }
}

#[derive(sqlx::FromRow)]
struct DefaultConfigRow {
    provider: String,
    model: Option<String>,
    tier1_model: Option<String>,
    tier2_model: Option<String>,
    tier3_model: Option<String>,
}

fn choice_from_row(row: DefaultConfigRow, platform: ModelChoice) -> ModelChoice {
    let model = row
        .model
        .or(row.tier2_model)
        .or(row.tier1_model)
        .or(row.tier3_model)
        .map(|m| m.trim().to_owned())
        .filter(|m| !m.is_empty());
    match model {
        Some(model) => ModelChoice {
            provider: row.provider,
            model,
            source: ModelSource::Configured,
        },
        // A default config with a provider but no model at all names nothing to ask for.
        None => platform,
    }
}

/// One file the shim writes before the harness starts. Mirrors the shim's `FileSpec`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileFile {
    pub path: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<u32>,
}

/// What a harness needs on top of the sandbox's base env to use the session's model.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HarnessProfile {
    pub env: HashMap<String, String>,
    pub files: Vec<ProfileFile>,
}

impl HarnessProfile {
    /// Folds the profile into a sandbox env: its env, and its files as [`FILES_ENV`].
    pub fn apply_to(self, env: &mut HashMap<String, String>) {
        env.extend(self.env);
        if !self.files.is_empty() {
            env.insert(
                FILES_ENV.to_owned(),
                serde_json::to_string(&self.files).expect("profile files serialize"),
            );
        }
    }
}

/// How hard a harness should reason, as the chat's owner picked it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
}

impl Effort {
    /// `None` for anything but the three values a chat may store.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
        }
    }
}

/// Whether `kind` has an effort setting the platform can write. OpenCode has none we can
/// verify for the config shape rendered here (its documented effort settings live under the
/// newer `providers` key), so it is left out rather than written by guess.
pub fn takes_effort(kind: CodingAgentKind) -> bool {
    matches!(kind, CodingAgentKind::Codex | CodingAgentKind::ClaudeCode)
}

/// What [`render`] needs.
#[derive(Debug, Clone, Copy)]
pub struct ProfileInputs<'a> {
    pub kind: CodingAgentKind,
    pub choice: &'a ModelChoice,
    pub platform: &'a ModelChoice,
    /// The router's base URL as the sandbox reaches it (no `/v1`).
    pub llm_base_url: &'a str,
    pub hitl: bool,
    /// The effort the chat's owner picked; written only for a harness that [`takes_effort`].
    pub effort: Option<Effort>,
}

/// Renders the profile for one harness kind.
pub fn render(inputs: ProfileInputs<'_>) -> HarnessProfile {
    match inputs.kind {
        CodingAgentKind::OpenCode => opencode(inputs),
        CodingAgentKind::Codex => codex(inputs),
        CodingAgentKind::ClaudeCode => claude_code(inputs),
        CodingAgentKind::Nasiko => nasiko(inputs),
    }
}

/// The provider dialect a harness speaks to the router, by the router's provider label.
pub(crate) fn dialect(kind: CodingAgentKind) -> &'static str {
    match kind {
        CodingAgentKind::OpenCode | CodingAgentKind::Codex | CodingAgentKind::Nasiko => "openai",
        CodingAgentKind::ClaudeCode => "anthropic",
    }
}

/// The model to render for `inputs.kind`'s dialect: the choice when its provider matches, else
/// the platform default when that matches, else none (logged).
fn model_for(inputs: &ProfileInputs<'_>) -> Option<String> {
    let dialect = dialect(inputs.kind);
    if inputs.choice.provider == dialect {
        return Some(inputs.choice.model.clone());
    }
    if inputs.platform.provider == dialect {
        tracing::info!(
            harness = ?inputs.kind,
            provider = %inputs.choice.provider,
            model = %inputs.choice.model,
            "harness profile: the session's model is not on the harness's provider dialect; using the platform default"
        );
        return Some(inputs.platform.model.clone());
    }
    tracing::warn!(
        harness = ?inputs.kind,
        provider = %inputs.choice.provider,
        "harness profile: neither the session's model nor the platform default is on the harness's provider dialect; leaving the harness's own default"
    );
    None
}

/// The router's OpenAI-compatible endpoint, or none when no router URL is configured (the
/// base env then leaves the harness's own endpoint too, see `identity::session_env`).
fn router_v1(llm_base_url: &str) -> Option<String> {
    let base = llm_base_url.trim().trim_end_matches('/');
    if base.is_empty() {
        tracing::warn!(
            "harness profile: LLM_GATEWAY_BASE_URL is unset; the harness is not pointed at the router"
        );
        return None;
    }
    Some(format!("{base}/v1"))
}

/// OpenCode: one inline config (`OPENCODE_CONFIG_CONTENT`) that registers the router as an
/// OpenAI provider on the Responses API, selects the model, and flips permissions to `ask` when
/// HITL is on. Responses, not Chat Completions: OpenAI refuses function tools on Chat Completions
/// for a model that only reasons, and OpenCode always sends its tools.
fn opencode(inputs: ProfileInputs<'_>) -> HarnessProfile {
    let mut config = serde_json::Map::new();
    config.insert("$schema".into(), "https://opencode.ai/config.json".into());
    config.insert("autoupdate".into(), false.into());
    if let (Some(model), Some(base_url)) = (model_for(&inputs), router_v1(inputs.llm_base_url)) {
        let qualified = format!("{OPENCODE_PROVIDER}/{model}");
        config.insert("model".into(), qualified.clone().into());
        config.insert("small_model".into(), qualified.into());
        config.insert(
            "provider".into(),
            serde_json::json!({
                OPENCODE_PROVIDER: {
                    "npm": "@ai-sdk/openai",
                    "name": ROUTER_DISPLAY_NAME,
                    "options": {
                        "baseURL": base_url,
                        "apiKey": "{env:OPENAI_API_KEY}",
                    },
                    "models": { model.as_str(): { "name": model.as_str() } },
                }
            }),
        );
    }
    if inputs.hitl {
        config.insert(
            "permission".into(),
            crate::coding::proxy::opencode_ask_permissions(),
        );
        config.insert("agent".into(), crate::coding::proxy::opencode_ask_agents());
    }
    HarnessProfile {
        env: HashMap::from([(
            "OPENCODE_CONFIG_CONTENT".to_owned(),
            serde_json::Value::Object(config).to_string(),
        )]),
        files: Vec::new(),
    }
}

/// Codex: one config object (`CODEX_CONFIG`, which the adapter puts over Codex's config files) naming
/// the router as a Responses-API provider authenticated from `OPENAI_API_KEY`, and, when the session
/// asks before acting (`hitl`), Codex's web search off ([`CodexPosture`]). Codex's approvals are its
/// mode, which the adapter switches per turn: Codex 0.172 refuses `approval_policy = "untrusted"` as
/// a config setting anyway.
///
/// Env, never `~/.codex/config.toml`: a user's Codex sessions in one harness agent share a home, so
/// two sessions on different models would overwrite each other's file, and the file is the user's own.
fn codex(inputs: ProfileInputs<'_>) -> HarnessProfile {
    let mut config = serde_json::Map::new();
    if let Some(base_url) = router_v1(inputs.llm_base_url) {
        config.insert("model_provider".into(), CODEX_PROVIDER.into());
        config.insert(
            "model_providers".into(),
            serde_json::json!({
                CODEX_PROVIDER: {
                    "name": ROUTER_DISPLAY_NAME,
                    "base_url": base_url,
                    "env_key": "OPENAI_API_KEY",
                    "wire_api": "responses",
                }
            }),
        );
    }
    if let Some(model) = model_for(&inputs) {
        config.insert("model".into(), model.into());
    }
    if let Some(effort) = inputs.effort {
        config.insert("model_reasoning_effort".into(), effort.as_str().into());
    }
    HarnessProfile {
        env: CodexPosture::for_session(inputs.hitl)
            .config_env(config)
            .into_iter()
            .collect(),
        files: Vec::new(),
    }
}

/// Claude Code: env only. It reads `ANTHROPIC_BASE_URL`/`ANTHROPIC_API_KEY` from the base env;
/// this names the model and the effort (`CLAUDE_CODE_EFFORT_LEVEL`) and keeps it from calling
/// anything but the router.
fn claude_code(inputs: ProfileInputs<'_>) -> HarnessProfile {
    let mut env = HashMap::from([(
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC".to_owned(),
        "1".to_owned(),
    )]);
    if let Some(model) = model_for(&inputs) {
        env.insert("ANTHROPIC_MODEL".to_owned(), model);
    }
    if let Some(effort) = inputs.effort {
        env.insert(
            "CLAUDE_CODE_EFFORT_LEVEL".to_owned(),
            effort.as_str().to_owned(),
        );
    }
    HarnessProfile {
        env,
        files: Vec::new(),
    }
}

/// Nasiko's harness: env only. `OPENAI_API_KEY` (the session token) comes from the base env;
/// this pins the router endpoint and model, and turns on read-only mode when HITL is on.
fn nasiko(inputs: ProfileInputs<'_>) -> HarnessProfile {
    let mut env = HashMap::new();
    if let Some(base_url) = router_v1(inputs.llm_base_url) {
        env.insert("OPENAI_BASE_URL".to_owned(), base_url);
    }
    if let Some(model) = model_for(&inputs) {
        env.insert("NASIKO_HARNESS_MODEL".to_owned(), model);
    }
    env.insert(
        "NASIKO_HARNESS_READ_ONLY".to_owned(),
        if inputs.hitl { "1" } else { "0" }.to_owned(),
    );
    HarnessProfile {
        env,
        files: Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(provider: &str, model: &str, source: ModelSource) -> ModelChoice {
        ModelChoice {
            provider: provider.into(),
            model: model.into(),
            source,
        }
    }

    fn platform() -> ModelChoice {
        choice("openai", "gpt-4o-mini", ModelSource::PlatformDefault)
    }

    fn inputs<'a>(
        kind: CodingAgentKind,
        choice: &'a ModelChoice,
        platform: &'a ModelChoice,
        hitl: bool,
    ) -> ProfileInputs<'a> {
        ProfileInputs {
            kind,
            choice,
            platform,
            llm_base_url: "https://cp.example/api/llm/",
            hitl,
            effort: None,
        }
    }

    fn opencode_config(profile: &HarnessProfile) -> serde_json::Value {
        serde_json::from_str(&profile.env["OPENCODE_CONFIG_CONTENT"]).unwrap()
    }

    fn codex_config(profile: &HarnessProfile) -> serde_json::Value {
        serde_json::from_str(&profile.env[crate::coding::proxy::CODEX_CONFIG_ENV]).unwrap()
    }

    #[test]
    fn nasiko_renders_router_model_and_read_only_env() {
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::Nasiko, &user, &platform(), false));
        assert!(profile.files.is_empty());
        assert_eq!(
            profile.env["OPENAI_BASE_URL"],
            "https://cp.example/api/llm/v1"
        );
        assert_eq!(profile.env["NASIKO_HARNESS_MODEL"], "gpt-4o");
        assert_eq!(profile.env["NASIKO_HARNESS_READ_ONLY"], "0");
        let profile = render(inputs(CodingAgentKind::Nasiko, &user, &platform(), true));
        assert_eq!(profile.env["NASIKO_HARNESS_READ_ONLY"], "1");
    }

    #[test]
    fn nasiko_off_dialect_model_falls_back_to_platform_default() {
        let user = choice("anthropic", "claude-sonnet-4-6", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::Nasiko, &user, &platform(), false));
        assert_eq!(profile.env["NASIKO_HARNESS_MODEL"], "gpt-4o-mini");
        let plat = platform();
        let mut i = inputs(CodingAgentKind::Nasiko, &user, &plat, false);
        i.llm_base_url = "";
        assert!(!render(i).env.contains_key("OPENAI_BASE_URL"));
    }

    #[test]
    fn opencode_registers_the_router_and_selects_the_users_model() {
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::OpenCode, &user, &platform(), false));
        assert!(profile.files.is_empty());
        let config = opencode_config(&profile);
        assert_eq!(config["model"], "nasiko/gpt-4o");
        assert_eq!(config["small_model"], "nasiko/gpt-4o");
        assert_eq!(config["autoupdate"], false);
        let provider = &config["provider"]["nasiko"];
        assert_eq!(provider["npm"], "@ai-sdk/openai");
        assert_eq!(
            provider["options"]["baseURL"],
            "https://cp.example/api/llm/v1"
        );
        assert_eq!(provider["options"]["apiKey"], "{env:OPENAI_API_KEY}");
        assert!(provider["models"]["gpt-4o"].is_object());
        assert!(config.get("permission").is_none());
    }

    #[test]
    fn opencode_hitl_adds_the_ask_permissions_beside_the_model() {
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::OpenCode, &user, &platform(), true));
        let config = opencode_config(&profile);
        assert_eq!(config["permission"]["edit"], "ask");
        assert_eq!(config["permission"]["bash"], "ask");
        assert_eq!(config["permission"]["webfetch"], "ask");
        assert_eq!(config["permission"]["websearch"], "ask");
        assert_eq!(config["model"], "nasiko/gpt-4o");
        // The agent `auto_edit` maps to: edits allowed, any outside directory asked about.
        let auto_edit = &config["agent"]["auto-edit"];
        assert_eq!(auto_edit["mode"], "primary");
        assert_eq!(auto_edit["permission"]["edit"], "allow");
        assert_eq!(auto_edit["permission"]["external_directory"], "ask");
        assert!(auto_edit["permission"].get("bash").is_none());
    }

    #[test]
    fn opencode_without_the_posture_adds_no_agent() {
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::OpenCode, &user, &platform(), false));
        assert!(opencode_config(&profile).get("agent").is_none());
    }

    #[test]
    fn a_model_off_the_harness_dialect_falls_back_to_the_platform_default() {
        let user = choice("anthropic", "claude-sonnet-4-6", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::OpenCode, &user, &platform(), false));
        assert_eq!(opencode_config(&profile)["model"], "nasiko/gpt-4o-mini");

        // And when the platform default is off it too, nothing is rendered.
        let gemini = choice("gemini", "gemini-2.5-pro", ModelSource::PlatformDefault);
        let profile = render(inputs(CodingAgentKind::OpenCode, &user, &gemini, false));
        let config = opencode_config(&profile);
        assert!(config.get("model").is_none());
        assert!(config.get("provider").is_none());
        assert_eq!(config["autoupdate"], false);
    }

    #[test]
    fn codex_is_one_config_object_in_the_env_and_no_file() {
        let user = choice("openai", "gpt-5.4", ModelSource::Configured);
        let profile = render(inputs(CodingAgentKind::Codex, &user, &platform(), true));
        assert!(profile.files.is_empty());
        assert_eq!(profile.env.len(), 1, "{:?}", profile.env);
        assert_eq!(
            codex_config(&profile),
            serde_json::json!({
                "model_provider": "nasiko",
                "model": "gpt-5.4",
                "web_search": "disabled",
                "model_providers": {
                    "nasiko": {
                        "name": "Nasiko LLM router",
                        "base_url": "https://cp.example/api/llm/v1",
                        "env_key": "OPENAI_API_KEY",
                        "wire_api": "responses",
                    }
                },
            })
        );
    }

    #[test]
    fn codex_searches_the_web_only_in_a_session_that_need_not_ask() {
        let user = choice("openai", "gpt-5.4", ModelSource::Configured);
        let config = |asks| {
            codex_config(&render(inputs(
                CodingAgentKind::Codex,
                &user,
                &platform(),
                asks,
            )))
        };
        assert_eq!(config(true)["web_search"], "disabled");
        assert!(config(false).get("web_search").is_none());
    }

    #[test]
    fn codex_writes_the_picked_effort() {
        let user = choice("openai", "gpt-5.4", ModelSource::Configured);
        let plat = platform();
        let mut i = inputs(CodingAgentKind::Codex, &user, &plat, false);
        i.effort = Some(Effort::High);
        assert_eq!(codex_config(&render(i))["model_reasoning_effort"], "high");

        i.effort = None;
        assert!(
            codex_config(&render(i))
                .get("model_reasoning_effort")
                .is_none()
        );
    }

    #[test]
    fn claude_code_writes_the_picked_effort() {
        let user = choice("anthropic", "claude-sonnet-4-6", ModelSource::Configured);
        let plat = platform();
        let mut i = inputs(CodingAgentKind::ClaudeCode, &user, &plat, false);
        i.effort = Some(Effort::Low);
        assert_eq!(render(i).env["CLAUDE_CODE_EFFORT_LEVEL"], "low");

        i.effort = None;
        assert!(!render(i).env.contains_key("CLAUDE_CODE_EFFORT_LEVEL"));
    }

    #[test]
    fn a_harness_without_an_effort_setting_writes_none() {
        assert!(!takes_effort(CodingAgentKind::OpenCode));
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let plat = platform();
        let mut i = inputs(CodingAgentKind::OpenCode, &user, &plat, false);
        i.effort = Some(Effort::High);
        assert!(!render(i).env["OPENCODE_CONFIG_CONTENT"].contains("ffort"));
    }

    #[test]
    fn efforts_parse_only_the_three_stored_values() {
        for e in [Effort::Low, Effort::Medium, Effort::High] {
            assert_eq!(Effort::parse(e.as_str()), Some(e));
        }
        assert_eq!(Effort::parse("max"), None);
    }

    #[test]
    fn a_pick_off_the_harness_dialect_keeps_the_fallback() {
        // The user's pick is an Anthropic model, the harness speaks the OpenAI dialect: the
        // platform default is rendered, and the effort still applies.
        let picked = choice("anthropic", "claude-sonnet-4-6", ModelSource::Granted);
        let plat = platform();
        let mut i = inputs(CodingAgentKind::Codex, &picked, &plat, false);
        i.effort = Some(Effort::Medium);
        let config = codex_config(&render(i));
        assert_eq!(config["model"], "gpt-4o-mini");
        assert_eq!(config["model_reasoning_effort"], "medium");
    }

    #[test]
    fn without_a_router_url_no_provider_is_registered() {
        let user = choice("openai", "gpt-4o", ModelSource::Configured);
        let platform = platform();
        let mut inputs = inputs(CodingAgentKind::OpenCode, &user, &platform, true);
        inputs.llm_base_url = " ";
        let config = opencode_config(&render(inputs));
        assert!(config.get("model").is_none());
        assert!(config.get("provider").is_none());
        assert_eq!(config["permission"]["bash"], "ask");

        inputs.kind = CodingAgentKind::Codex;
        assert_eq!(
            codex_config(&render(inputs)),
            serde_json::json!({ "model": "gpt-4o", "web_search": "disabled" })
        );
    }

    #[test]
    fn claude_code_is_env_only_and_takes_an_anthropic_model() {
        let user = choice("anthropic", "claude-sonnet-4-6", ModelSource::Configured);
        let profile = render(inputs(
            CodingAgentKind::ClaudeCode,
            &user,
            &platform(),
            false,
        ));
        assert!(profile.files.is_empty());
        assert_eq!(profile.env["ANTHROPIC_MODEL"], "claude-sonnet-4-6");
        assert_eq!(profile.env["CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"], "1");

        let openai_user = choice("openai", "gpt-4o", ModelSource::Configured);
        let profile = render(inputs(
            CodingAgentKind::ClaudeCode,
            &openai_user,
            &platform(),
            false,
        ));
        assert!(!profile.env.contains_key("ANTHROPIC_MODEL"));
    }

    #[test]
    fn apply_to_carries_the_files_as_json_env() {
        let profile = HarnessProfile {
            env: HashMap::from([("SETTING".to_owned(), "on".to_owned())]),
            files: vec![ProfileFile {
                path: "~/.harness/settings".to_owned(),
                content: "x".to_owned(),
                mode: None,
            }],
        };
        let mut env = HashMap::from([("A".to_owned(), "b".to_owned())]);
        profile.clone().apply_to(&mut env);
        assert_eq!(env["A"], "b");
        assert_eq!(env["SETTING"], "on");
        let files: Vec<ProfileFile> = serde_json::from_str(&env[FILES_ENV]).unwrap();
        assert_eq!(files, profile.files);
        assert!(!env[FILES_ENV].contains("\"mode\""));

        let mut env = HashMap::new();
        HarnessProfile::default().apply_to(&mut env);
        assert!(env.is_empty());
    }

    #[test]
    fn the_default_config_row_names_the_model_in_router_order() {
        let row = |model: Option<&str>, t1: Option<&str>, t2: Option<&str>, t3: Option<&str>| {
            DefaultConfigRow {
                provider: "anthropic".into(),
                model: model.map(Into::into),
                tier1_model: t1.map(Into::into),
                tier2_model: t2.map(Into::into),
                tier3_model: t3.map(Into::into),
            }
        };
        let pick = |r| choice_from_row(r, platform());
        assert_eq!(
            pick(row(Some("m"), Some("1"), Some("2"), Some("3"))).model,
            "m"
        );
        assert_eq!(pick(row(None, Some("1"), Some("2"), Some("3"))).model, "2");
        assert_eq!(pick(row(None, Some("1"), None, Some("3"))).model, "1");
        assert_eq!(pick(row(None, None, None, Some("3"))).model, "3");
        let picked = pick(row(Some(" m "), None, None, None));
        assert_eq!(
            (picked.provider.as_str(), picked.source),
            ("anthropic", ModelSource::Configured)
        );
        assert_eq!(pick(row(Some("  "), None, None, None)), platform());
    }
}
