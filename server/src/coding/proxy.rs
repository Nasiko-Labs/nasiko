//! Agent-proxy support for coding agents: tell a coding agent apart from an
//! ordinary HTTP agent, and build the container spec a turn deploys.
//!
//! The agent proxy serves one inbound API for every agent. An ordinary agent is
//! an HTTP server it reverse-proxies to; a coding agent has no HTTP port and is
//! driven over a stdio turn instead. These helpers give the proxy the two things
//! it needs to take the coding-agent branch: a way to recognize one, and the
//! [`DeploymentSpec`] to bring its container up.

use nasiko_runtime::{ContainerId, DeploymentSpec, WorkloadKind};
use nasiko_types::session_mode::SessionMode;
use sqlx::PgPool;
use uuid::Uuid;

/// The catalog facts a coding-agent turn needs that the normal proxy resolve
/// doesn't carry: the container image, its owner (for the per-agent workspace),
/// the human-readable name, and the ACP command to drive it.
#[derive(Debug, Clone)]
pub struct CodingAgentTarget {
    pub name: String,
    pub image: String,
    pub owner_id: Uuid,
    pub writable_path: Option<String>,
    /// The stdio command Nasiko execs in the container to start the ACP session,
    /// derived from the image (see [`derive_acp_command`]). Per-agent, so one
    /// server can drive OpenCode, Claude Code and Codex agents side by side.
    pub acp_command: Vec<String>,
    /// Whether this agent gates its tool use behind human approval (NAS-842).
    pub hitl_enabled: bool,
}

/// The facts a harness-session turn needs about its agent, the user's own harness agent
/// (`sessions::own_agent`). The agent row is a routable identity, not a deployment: the sandbox's
/// image and argv come from the harness catalog.
#[derive(Debug, Clone)]
pub struct HarnessTarget {
    pub agent_id: Uuid,
    pub name: String,
    pub owner_id: Uuid,
    /// The `harness_catalog` id this agent fronts (`opencode`, `codex`, ...).
    pub harness_id: String,
    /// Whether tool use is gated behind human approval.
    pub hitl_enabled: bool,
    /// The highest session mode an administrator allows on this agent; `None` is no cap.
    pub max_session_mode: Option<SessionMode>,
}

/// What an A2A request to a code-driving agent resolves to.
#[derive(Debug, Clone)]
pub enum AgentTarget {
    /// The exec-based ACP agent (`workload_kind = 'acp_coding_agent'`).
    Coding(CodingAgentTarget),
    /// A sandbox-per-session harness (`workload_kind = 'harness'`).
    Harness(HarnessTarget),
}

impl AgentTarget {
    /// The agent's display name, for the synthetic card a non-chat request gets.
    pub fn name(&self) -> &str {
        match self {
            Self::Coding(t) => &t.name,
            Self::Harness(t) => &t.name,
        }
    }
}

/// The coding-agent kinds Nasiko knows how to drive over ACP.
///
/// Each exposes ACP through a different entry point and selects its model a
/// different way, so the *kind* — not the raw image string — is what the rest of
/// this module branches on. There is deliberately no "default" kind: every kind
/// is treated the same, and an image that matches none is a misconfiguration the
/// caller rejects (see [`classify_image`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodingAgentKind {
    /// Driven with `opencode acp`; model + permissions come from the image's own
    /// baked `opencode.json`.
    OpenCode,
    /// Driven with `claude-agent-acp`; routes via env and asks by default.
    ClaudeCode,
    /// Driven with `codex-acp`; routes via its baked config, asks only when forced.
    Codex,
    /// Nasiko's own harness, driven with `nasiko-harness acp`; routes via env. Only reached
    /// through the harness catalog (`nasiko`), never classified from an image name.
    Nasiko,
}

/// A harness catalog id that names no kind Nasiko can drive.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("harness {0:?} is not a known ACP kind")]
pub struct UnknownHarness(pub String);

impl CodingAgentKind {
    /// The kind a harness catalog id names (`opencode`, `claude-code`, `codex`). The catalog id
    /// is data the operator controls; unlike the image name it survives a mirrored or retagged
    /// image.
    pub fn from_harness_id(id: &str) -> Result<Self, UnknownHarness> {
        match id {
            "opencode" => Ok(Self::OpenCode),
            "claude-code" => Ok(Self::ClaudeCode),
            "codex" => Ok(Self::Codex),
            "nasiko" => Ok(Self::Nasiko),
            other => Err(UnknownHarness(other.to_owned())),
        }
    }
}

/// Classify a coding agent's container image into a [`CodingAgentKind`], or
/// `None` when the image matches no kind Nasiko can drive.
///
/// Keyed off a recognizable token in the image reference. There is **no default
/// kind**: an image that is neither OpenCode, Claude Code nor Codex cannot be run
/// with any of their adapters, so the caller must reject it rather than guess —
/// silently assuming one adapter would just fail obscurely at attach time.
pub fn classify_image(image: &str) -> Option<CodingAgentKind> {
    let lower = image.to_ascii_lowercase();
    if lower.contains("claude") {
        Some(CodingAgentKind::ClaudeCode)
    } else if lower.contains("codex") {
        Some(CodingAgentKind::Codex)
    } else if lower.contains("opencode") {
        Some(CodingAgentKind::OpenCode)
    } else {
        None
    }
}

/// Derive the ACP stdio command for a coding agent's image, or `None` when the
/// image is not a recognized kind (see [`classify_image`]).
///
/// Each kind has its own entry point (`opencode acp`, `claude-agent-acp`,
/// `codex-acp`), with no arguments: what makes each ask before acting comes from
/// elsewhere. OpenCode is nudged via `OPENCODE_CONFIG_CONTENT` (see
/// [`routed_model_env`]); Claude Code asks by default (its `claude-agent-acp`
/// adapter runs in `permissionMode = "default"`); and the Codex harness image
/// starts its adapter in Workspace access, which the image patches to ask before
/// every patch and every command its rules do not allow
/// (`agents/harnesses/codex/patch-modes.mjs`); a deployed Codex agent with HITL on,
/// whose image may lack that patch, is put in Read-only before every prompt and
/// refused when it cannot be (`turn::hold_codex_to_asking`). The Codex adapter takes no `-c`
/// flags: its web search is turned off through [`CODEX_CONFIG_ENV`] instead (see
/// [`routed_model_env`]).
pub fn derive_acp_command(image: &str) -> Option<Vec<String>> {
    let command = match classify_image(image)? {
        CodingAgentKind::ClaudeCode => vec!["claude-agent-acp".to_owned()],
        CodingAgentKind::Codex => vec!["codex-acp".to_owned()],
        CodingAgentKind::OpenCode => vec!["opencode".to_owned(), "acp".to_owned()],
        CodingAgentKind::Nasiko => vec!["nasiko-harness".to_owned(), "acp".to_owned()],
    };
    Some(command)
}

/// The env var `codex-acp` reads its Codex config from when it starts: a JSON object of
/// `config.toml` settings, which it merges into every session's config and puts over the files.
pub const CODEX_CONFIG_ENV: &str = "CODEX_CONFIG";

/// What a Codex harness session is started with that a turn cannot change: whether Codex's
/// built-in web search is on. How Codex asks is its mode, which the adapter switches per turn
/// (`coding::modes::harness_modes`), and every mode runs with Codex's own sandbox off (the image
/// patches the adapter's modes, `agents/harnesses/codex/patch-modes.mjs`): the session's sandbox is
/// where its commands, installs and edits run.
///
/// Codex's web search is a tool its model calls with no approval at all, so it would be a fetch no
/// person approved: it is off whenever the session's agent must ask before it acts (below `auto`,
/// or under HITL). It is a config setting, read when Codex starts, so a session records the
/// posture its sandbox was started with and a turn that needs the other one restarts the harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodexPosture {
    pub web_search: bool,
}

impl CodexPosture {
    /// The posture of a session whose agent must ask before it acts (`asks`), or need not.
    pub fn for_session(asks: bool) -> Self {
        Self { web_search: !asks }
    }

    /// `config`, Codex's settings, with this posture's added, as the variable that carries them
    /// ([`CODEX_CONFIG_ENV`]). With search on, Codex's own default stands. `None` when nothing is
    /// set at all.
    pub fn config_env(
        self,
        mut config: serde_json::Map<String, serde_json::Value>,
    ) -> Option<(String, String)> {
        if !self.web_search {
            config.insert("web_search".to_owned(), "disabled".into());
        }
        (!config.is_empty()).then(|| {
            let config = serde_json::Value::Object(config);
            (CODEX_CONFIG_ENV.to_owned(), config.to_string())
        })
    }

    /// The text a session records for the sandbox started in this posture, so a later turn that
    /// needs the other posture knows the harness must be restarted on it.
    pub fn key(self) -> String {
        let search = if self.web_search { "on" } else { "off" };
        format!("codex:web-search-{search}")
    }
}

/// OpenCode's permissions an ask posture turns from `allow` to `ask`: every file change (`edit`
/// covers its edit, write and apply_patch tools), every shell command (`bash`), and both ways it
/// reaches the network (`webfetch`, `websearch`). Everything else stays at OpenCode's own defaults.
pub fn opencode_ask_permissions() -> serde_json::Value {
    serde_json::json!({ "edit": "ask", "bash": "ask", "webfetch": "ask", "websearch": "ask" })
}

/// The OpenCode agent (one of its modes) that `auto_edit` maps to (TECH-2026-019 §4: `build` with
/// edits allowed). The posture's `edit: ask` would make every edit wait for a person, so this agent
/// allows them, and OpenCode switches to it natively, with no restart.
pub const OPENCODE_AUTO_EDIT_AGENT: &str = "auto-edit";

/// The agents an ask posture adds beside OpenCode's own `build` and `plan`: [`OPENCODE_AUTO_EDIT_AGENT`],
/// which is `build` with `edit: allow`. An agent's permissions apply after the global ones and the
/// last matching rule wins, so `bash`, `webfetch` and `websearch` still ask. `external_directory:
/// ask` makes any path outside the session's directory ask first, including `/tmp`, which OpenCode
/// otherwise allows: an edit allowed inside the workspace must not be allowed outside it.
pub fn opencode_ask_agents() -> serde_json::Value {
    serde_json::json!({
        OPENCODE_AUTO_EDIT_AGENT: {
            "mode": "primary",
            "description": "Edits the workspace without asking; commands still ask",
            "permission": { "edit": "allow", "external_directory": "ask" },
        }
    })
}

/// The env that flips OpenCode's permissions from `allow` to `ask` (see [`routed_model_env`]).
pub fn opencode_hitl_env() -> std::collections::HashMap<String, String> {
    let config = serde_json::json!({
        "permission": opencode_ask_permissions(),
        "agent": opencode_ask_agents(),
    });
    std::collections::HashMap::from([("OPENCODE_CONFIG_CONTENT".to_owned(), config.to_string())])
}

/// Per-turn env a coding agent needs beyond the base routing wiring.
///
/// Routing itself — the router base URL and the session-token key — is injected
/// by the proxy, and every coding-agent image now bakes its own default model
/// (the `nasiko` provider for OpenCode and for Codex, pure env for Claude
/// Code), so there is nothing to inject for routing.
///
/// What cannot live in the image is what HITL changes: `hitl_enabled` is a
/// per-agent toggle (the same image is deployed with HITL on or off).
/// OpenCode's permissions default to `"allow"` — it acts silently and never
/// sends `session/request_permission` — so when HITL is on the server forces
/// them to `"ask"` via `OPENCODE_CONFIG_CONTENT` (an inline config that
/// *merges* over the image's `opencode.json`, leaving its baked model intact).
/// Codex's web search is a tool its model calls without asking, so under HITL
/// it is turned off ([`CodexPosture::config_env`]). Codex's image and Claude
/// Code ask by default (see [`derive_acp_command`]); with HITL off no agent
/// needs anything here.
pub fn routed_model_env(
    image: &str,
    hitl_enabled: bool,
) -> std::collections::HashMap<String, String> {
    match classify_image(image) {
        Some(CodingAgentKind::OpenCode) if hitl_enabled => opencode_hitl_env(),
        Some(CodingAgentKind::Codex) => CodexPosture::for_session(hitl_enabled)
            .config_env(serde_json::Map::new())
            .into_iter()
            .collect(),
        _ => std::collections::HashMap::new(),
    }
}

/// Why [`load_agent_target`] could not produce a drivable coding-agent target.
#[derive(Debug, thiserror::Error)]
pub enum LoadTargetError {
    #[error(transparent)]
    Db(#[from] sqlx::Error),
    /// The agent is marked a coding agent but its image matches no kind Nasiko
    /// can drive, so there is no ACP command to launch it with. A deploy-time
    /// mistake that we surface loudly here rather than guessing an adapter.
    #[error(
        "coding-agent image {image:?} is not a recognized ACP kind \
         (the image name must contain 'opencode', 'claude', or 'codex')"
    )]
    UnrecognizedImage { image: String },
    /// A harness-kind agent with no `harness_id`: the seeding left it half-made.
    #[error("harness agent {agent_id} has no harness_id")]
    HarnessUnset { agent_id: Uuid },
}

/// The `agents` columns [`load_agent_target`] reads: `(name, image, owner_id, writable_path,
/// hitl_enabled, workload_kind, harness_id, max_session_mode)`.
type AnyTargetRow = (
    String,
    Option<String>,
    Uuid,
    Option<String>,
    bool,
    String,
    Option<String>,
    Option<String>,
);

/// Resolve `agent_id` to the code-driving target it names, or `None` for an ordinary agent
/// (the proxy then takes its HTTP path). One query serves both kinds, so a plain agent costs
/// the request a single lookup.
///
/// A coding agent with no `image` is a misconfiguration we can't deploy, so it is treated as
/// "not a coding agent" rather than failing every request; one whose image matches no known
/// kind fails loudly with [`LoadTargetError::UnrecognizedImage`] rather than being driven with
/// the wrong command. A harness-kind row without a
/// `harness_id` is a seeding fault and is reported as [`LoadTargetError::HarnessUnset`].
pub async fn load_agent_target(
    db: &PgPool,
    agent_id: Uuid,
) -> Result<Option<AgentTarget>, LoadTargetError> {
    let row: Option<AnyTargetRow> = sqlx::query_as(
        "SELECT name, image, owner_id, writable_path, hitl_enabled, workload_kind, harness_id, \
                max_session_mode \
         FROM agents \
         WHERE id = $1 AND workload_kind IN ('acp_coding_agent', 'harness') \
           AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await?;
    let Some((name, image, owner_id, writable_path, hitl_enabled, kind, harness_id, max_mode)) =
        row
    else {
        return Ok(None);
    };
    if kind == "harness" {
        let harness_id = harness_id.ok_or(LoadTargetError::HarnessUnset { agent_id })?;
        return Ok(Some(AgentTarget::Harness(HarnessTarget {
            agent_id,
            name,
            owner_id,
            harness_id,
            hitl_enabled,
            max_session_mode: stored_ceiling(max_mode.as_deref(), agent_id),
        })));
    }
    let Some(image) = image else {
        return Ok(None);
    };
    coding_target(name, image, owner_id, writable_path, hitl_enabled)
        .map(|t| Some(AgentTarget::Coding(t)))
}

/// The cap stored on an agent. The column's CHECK constraint makes an unparseable value
/// impossible, but if one ever appears the safe reading is the strictest mode, never "no cap".
pub(crate) fn stored_ceiling(stored: Option<&str>, agent_id: Uuid) -> Option<SessionMode> {
    let stored = stored?;
    Some(stored.parse().unwrap_or_else(|_| {
        tracing::error!(%agent_id, stored, "unreadable max_session_mode; treating it as plan");
        SessionMode::Plan
    }))
}

/// Build the exec-path target, rejecting an image no adapter can drive.
fn coding_target(
    name: String,
    image: String,
    owner_id: Uuid,
    writable_path: Option<String>,
    hitl_enabled: bool,
) -> Result<CodingAgentTarget, LoadTargetError> {
    let acp_command =
        derive_acp_command(&image).ok_or_else(|| LoadTargetError::UnrecognizedImage {
            image: image.clone(),
        })?;
    Ok(CodingAgentTarget {
        name,
        image,
        owner_id,
        writable_path,
        acp_command,
        hitl_enabled,
    })
}

/// Build the container spec for a coding agent.
///
/// A coding agent always gets a writable workspace volume (each session runs in
/// its own subdirectory there) and exposes no inbound port — it's reached over
/// the per-session stdio attach, not HTTP.
pub fn build_spec(agent_id: Uuid, target: &CodingAgentTarget) -> DeploymentSpec {
    DeploymentSpec {
        container_id: ContainerId::from_uuid(agent_id),
        name: target.name.clone(),
        image: target.image.clone(),
        min_replicas: 1,
        max_replicas: 1,
        replica_target: None,
        env_vars: std::collections::HashMap::new(),
        // No inbound HTTP port — the runtime permits an empty list for this kind.
        ports: Vec::new(),
        resources: None,
        image_pull_secret_name: None,
        image_pull_credential_seed: None,
        harden: false,
        network_override: None,
        workload_kind: WorkloadKind::AcpCodingAgent,
        // Always writable: the per-session workspace lives on the shared volume.
        writable: true,
        writable_path: target.writable_path.clone(),
        owner_id: target.owner_id,
        force_pull: false,
        parkable: false,
        overrides: Default::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_ids_map_to_kinds_and_unknown_ids_are_an_error() {
        assert_eq!(
            CodingAgentKind::from_harness_id("codex"),
            Ok(CodingAgentKind::Codex)
        );
        assert_eq!(
            CodingAgentKind::from_harness_id("claude-code"),
            Ok(CodingAgentKind::ClaudeCode)
        );
        assert_eq!(
            CodingAgentKind::from_harness_id("opencode"),
            Ok(CodingAgentKind::OpenCode)
        );
        assert_eq!(
            CodingAgentKind::from_harness_id("nasiko"),
            Ok(CodingAgentKind::Nasiko)
        );
        assert_eq!(
            CodingAgentKind::from_harness_id("mystery"),
            Err(UnknownHarness("mystery".into()))
        );
    }

    #[test]
    fn classify_image_recognizes_known_kinds_and_rejects_others() {
        assert_eq!(
            classify_image("registry/opencode:0.1.0-acp"),
            Some(CodingAgentKind::OpenCode)
        );
        assert_eq!(
            classify_image("claude-code:acp"),
            Some(CodingAgentKind::ClaudeCode)
        );
        assert_eq!(
            classify_image("myorg/codex:v1"),
            Some(CodingAgentKind::Codex)
        );
        // No default kind: an unrecognized image is not silently an OpenCode.
        assert_eq!(classify_image("some/mystery-agent:1"), None);
    }

    #[test]
    fn acp_command_is_derived_from_the_image() {
        assert_eq!(
            derive_acp_command("registry/opencode:0.1.0-acp").unwrap(),
            ["opencode", "acp"]
        );
        assert_eq!(
            derive_acp_command("claude-code:acp").unwrap(),
            ["claude-agent-acp"]
        );
        assert_eq!(derive_acp_command("myorg/codex:v1").unwrap(), ["codex-acp"]);
        // Unrecognized images have no command — the caller must reject them,
        // rather than being driven with a guessed adapter.
        assert_eq!(derive_acp_command("some/mystery-agent:1"), None);
    }

    #[test]
    fn codex_searches_the_web_only_when_its_session_need_not_ask() {
        let asking = CodexPosture::for_session(true);
        assert!(!asking.web_search);
        let unrestricted = CodexPosture::for_session(false);
        assert!(unrestricted.web_search);
        assert_eq!(unrestricted.config_env(serde_json::Map::new()), None);
    }

    #[test]
    fn codex_posture_keys_tell_the_two_postures_apart() {
        let (asking, unrestricted) = (
            CodexPosture::for_session(true).key(),
            CodexPosture::for_session(false).key(),
        );
        assert_ne!(asking, unrestricted);
        assert_eq!(asking, "codex:web-search-off");
        assert_eq!(unrestricted, "codex:web-search-on");
    }

    #[test]
    fn routed_model_env_is_empty_without_hitl_and_for_claude_code() {
        // The model is baked in each image now, so nothing is injected for
        // routing — with HITL off, every kind gets an empty map.
        for image in [
            "registry/opencode:0.1.0",
            "claude-code:acp",
            "myorg/codex:v1",
        ] {
            assert!(
                routed_model_env(image, false).is_empty(),
                "{image} without HITL must inject nothing"
            );
        }
        // Claude Code asks by default, so still nothing even with HITL on.
        assert!(routed_model_env("claude-code:acp", true).is_empty());
    }

    #[test]
    fn routed_model_env_turns_codex_web_search_off_under_hitl() {
        let env = routed_model_env("myorg/codex:v1", true);
        assert_eq!(env.len(), 1, "only Codex's config: {env:?}");
        let config: serde_json::Value = serde_json::from_str(&env["CODEX_CONFIG"]).unwrap();
        assert_eq!(config, serde_json::json!({ "web_search": "disabled" }));
    }

    #[test]
    fn routed_model_env_forces_opencode_permission_ask_when_hitl_enabled() {
        let content = routed_model_env("registry/opencode:0.1.0", true);
        let config: serde_json::Value =
            serde_json::from_str(&content["OPENCODE_CONFIG_CONTENT"]).unwrap();
        // Only the permission flip — the model comes from the image's own config.
        assert!(
            config.get("model").is_none(),
            "model must be baked in the image, not injected"
        );
        // Defaults are "allow" (silent); HITL needs them forced to "ask".
        assert_eq!(config["permission"]["edit"], "ask");
        assert_eq!(config["permission"]["bash"], "ask");
        assert_eq!(config["permission"]["webfetch"], "ask");
        assert_eq!(config["permission"]["websearch"], "ask");
    }

    #[test]
    fn spec_is_portless_writable_and_valid() {
        let target = CodingAgentTarget {
            name: "my-coder".to_owned(),
            image: "registry/opencode:v1".to_owned(),
            owner_id: Uuid::nil(),
            writable_path: None,
            acp_command: derive_acp_command("registry/opencode:v1").unwrap(),
            hitl_enabled: false,
        };
        let spec = build_spec(Uuid::nil(), &target);

        assert_eq!(spec.workload_kind, WorkloadKind::AcpCodingAgent);
        assert!(
            spec.ports.is_empty(),
            "a coding agent exposes no inbound port"
        );
        assert!(
            spec.writable,
            "a coding agent always gets its workspace volume"
        );
        assert_eq!(spec.image, "registry/opencode:v1");
        // The portless spec must pass the runtime's own validation.
        assert!(
            spec.validate().is_ok(),
            "portless coding-agent spec must validate"
        );
    }
}
