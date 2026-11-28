//! `nasiko llm-config` — manage a per-user library of reusable LLM routing configs and attach
//! them to agents.
//!
//! Wraps `/api/llm-configs*` (the library CRUD + default) and
//! `GET`/`PATCH /api/agents/{id}/llm-config` (attach/detach + resolved view), plus
//! `GET /api/llm-router/providers` (the catalog of valid provider/model values).

use anyhow::{Result, bail};
use nasiko_utils::term;
use serde_json::{Value, json};

use crate::EmbeddingArgs;
use crate::api::{ApiFailure, Attempt, Client, unwrap_data};
use crate::commands::agents::resolve_agent_id;

/// The `code` the server returns when an embedding provider/model change needs the
/// caller's explicit acknowledgement. Must match `oss/server/src/embedding_change.rs`.
const EMBEDDING_CONFIRM_CODE: &str = "embedding_change_requires_confirmation";

/// The embedding side of `llm-config update`, grouped so the already-long parameter list
/// doesn't grow by three more positional booleans.
pub struct EmbeddingUpdate {
    pub args: EmbeddingArgs,
    /// `--clear-embedding-model`: unset the destination entirely.
    pub clear: bool,
    /// `--yes`: confirm a destructive embedding change without prompting.
    pub confirmed: bool,
}

/// Per-config tier → model overrides, named the way people talk about them. The API (and the
/// router) number tiers by strength: 1 = strongest, 3 = smallest, so HIGH is `tier1_model`.
/// The router only consults these when the config is not pinned.
#[derive(Default)]
pub struct TierModels {
    pub high: Option<String>,
    pub mid: Option<String>,
    pub low: Option<String>,
}

/// `(api field, label)` for each tier, strongest first.
const TIER_FIELDS: [(&str, &str); 3] = [
    ("tier1_model", "high"),
    ("tier2_model", "mid"),
    ("tier3_model", "low"),
];

impl TierModels {
    fn values(&self) -> [&Option<String>; 3] {
        [&self.high, &self.mid, &self.low]
    }
}

/// `high=… mid=… low=…` for the tiers a config sets, or `None` when it sets none.
fn tier_summary(cfg: &Value) -> Option<String> {
    let parts: Vec<String> = TIER_FIELDS
        .iter()
        .filter_map(|(field, label)| {
            cfg.get(*field)
                .and_then(|v| v.as_str())
                .map(|m| format!("{label}={m}"))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Embedding fields as the API expects them, folded into a request body.
fn embedding_body_fields(args: &EmbeddingArgs) -> Vec<(&'static str, Value)> {
    vec![
        ("embedding_provider", json!(args.embedding_provider)),
        ("embedding_model", json!(args.embedding_model)),
        (
            "embedding_api_key_secret_name",
            json!(args.embedding_secret_name),
        ),
        ("embedding_secret_value", json!(args.embedding_secret_value)),
    ]
}

/// Send a request, and on the server's 428 show the exact transition and ask once.
///
/// The rule lives on the server (both write surfaces enforce it), so this function never
/// decides *whether* a change is dangerous — it only relays the server's answer and
/// retries with the flag. Any other failure is returned unchanged, so error messages are
/// identical to every other command's.
fn send_with_embedding_confirmation<F>(mut send: F, already_confirmed: bool) -> Result<Value>
where
    F: FnMut(bool) -> Result<Attempt<Value>>,
{
    match send(already_confirmed)? {
        Attempt::Ok(v) => Ok(v),
        Attempt::Rejected(failure) => {
            if already_confirmed || failure.code() != Some(EMBEDDING_CONFIRM_CODE) {
                return Err(failure.into_error());
            }
            if !confirm_embedding_change(&failure)? {
                anyhow::bail!("Cancelled; the embedding model was not changed.");
            }
            match send(true)? {
                Attempt::Ok(v) => Ok(v),
                Attempt::Rejected(f) => Err(f.into_error()),
            }
        }
    }
}

/// Show the server's `from` → `to` and ask. Without a TTY there is nobody to ask, so we
/// fail with the server's own wording rather than blocking forever — `--yes` is the
/// non-interactive path.
fn confirm_embedding_change(failure: &ApiFailure) -> Result<bool> {
    let side = |key: &str| -> String {
        let Some(v) = failure.details().and_then(|d| d.get(key)) else {
            return "none".to_string();
        };
        let field = |k: &str| v.get(k).and_then(|x| x.as_str());
        match (field("provider"), field("model")) {
            (Some(p), Some(m)) => format!("{p}/{m}"),
            (Some(p), None) => p.to_string(),
            (None, Some(m)) => m.to_string(),
            (None, None) => "none".to_string(),
        }
    };
    println!("{}", failure.message());
    println!("  from: {}", side("from"));
    println!("    to: {}", side("to"));
    if !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
        anyhow::bail!("Refusing to change the embedding model without confirmation; pass --yes.");
    }
    Ok(dialoguer::Confirm::new()
        .with_prompt("Change the embedding model anyway?")
        .default(false)
        .interact()?)
}

/// `nasiko llm-config create --name … --provider … --model …` — add a reusable config.
#[allow(clippy::too_many_arguments)]
pub fn create(
    name: &str,
    provider: &str,
    model: &str,
    fallback: Vec<String>,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    reasoning_effort: Option<String>,
    api_key_secret: Option<String>,
    secret_value: Option<String>,
    pin: bool,
    pinned_model: Option<String>,
    tiers: TierModels,
    default: bool,
    embedding: EmbeddingArgs,
) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let mut body = json!({
        "name": name,
        "provider": provider,
        "model": model,
        "fallback_models": fallback,
        "temperature": temperature,
        "max_tokens": max_tokens,
        "reasoning_effort": reasoning_effort,
        "api_key_secret_name": api_key_secret,
        "secret_value": secret_value,
        "pinned": pin,
        "pinned_model": pinned_model,
        "is_default": default,
        "embedding_model_override": embedding.embedding_model_override,
    });
    for (key, value) in embedding_body_fields(&embedding) {
        body[key] = value;
    }
    for ((field, _), value) in TIER_FIELDS.iter().zip(tiers.values()) {
        body[*field] = json!(value);
    }
    let _: Value = client.post_json("/llm-configs", &body)?;
    term::print_success(&format!("Created LLM config '{name}' → {provider}/{model}"));
    print_tier_note(&body);
    if let (Some(p), Some(m)) = (&embedding.embedding_provider, &embedding.embedding_model) {
        println!("  embeddings → {p}/{m}");
        if embedding.embedding_model_override {
            println!("  this embedding model overrides whatever the agent asks for");
        }
    }
    if default {
        println!("  marked as your default");
    }
    if pin {
        let pinned = pinned_model.as_deref().unwrap_or(model);
        println!("  pinned to {pinned} (smart router will not re-select)");
    }
    Ok(())
}

/// `nasiko llm-config list` — show the configs in your library.
pub fn list(json_out: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let configs: Vec<Value> = unwrap_data(client.get_json("/llm-configs")?)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&configs)?);
        return Ok(());
    }
    if configs.is_empty() {
        term::print_info(&format!(
            "No LLM configs in your library. Create one with `{}`.",
            term::cyan(&format!(
                "{} create",
                crate::commands::local_agents::llm_config_hint()
            ))
        ));
        return Ok(());
    }
    println!("Your LLM configs:");
    for c in &configs {
        let name = c.get("name").and_then(|v| v.as_str()).unwrap_or("?");
        let provider = c.get("provider").and_then(|v| v.as_str()).unwrap_or("?");
        let model = c.get("model").and_then(|v| v.as_str()).unwrap_or("?");
        let is_default = c
            .get("is_default")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let marker = if is_default {
            format!(" {}", term::green("(default)"))
        } else {
            String::new()
        };
        let embedding = match (
            c.get("embedding_provider").and_then(|v| v.as_str()),
            c.get("embedding_model").and_then(|v| v.as_str()),
        ) {
            (Some(p), Some(m)) => format!("  embeddings: {p}/{m}"),
            _ => String::new(),
        };
        let pinned = if c.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false) {
            format!(" {}", term::yellow("[pinned]"))
        } else {
            String::new()
        };
        let tiers = tier_summary(c)
            .map(|t| format!("  tiers: {t}"))
            .unwrap_or_default();
        println!("  {name:<24} {provider}/{model}{marker}{pinned}{tiers}{embedding}");
    }
    Ok(())
}

/// `nasiko llm-config update <name|id> [flags]` — edit fields of an existing config in place.
///
/// The server's `PATCH /llm-configs/{id}` is a *full replace* of the routing fields, so this
/// fetches the current config and overlays only the flags the caller passed — an unspecified
/// flag leaves that field untouched. `--pin`/`--no-pin` are a tri-state (neither ⇒ keep current);
/// `--fallback` (repeatable) replaces the list, `--clear-fallbacks` empties it, and
/// `--clear-pinned-model` resets the pinned model to null (pin falls back to the config's model).
#[allow(clippy::too_many_arguments)]
pub fn update(
    config: &str,
    name: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    fallback: Vec<String>,
    clear_fallbacks: bool,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    reasoning_effort: Option<String>,
    api_key_secret: Option<String>,
    secret_value: Option<String>,
    pin: bool,
    no_pin: bool,
    pinned_model: Option<String>,
    clear_pinned_model: bool,
    tiers: TierModels,
    embedding: EmbeddingUpdate,
) -> Result<()> {
    if pin && no_pin {
        anyhow::bail!("--pin and --no-pin are mutually exclusive");
    }
    if clear_pinned_model && pinned_model.is_some() {
        anyhow::bail!("--clear-pinned-model and --pinned-model are mutually exclusive");
    }
    if embedding.clear
        && (embedding.args.embedding_provider.is_some() || embedding.args.embedding_model.is_some())
    {
        anyhow::bail!(
            "--clear-embedding-model cannot be combined with --embedding-provider/--embedding-model"
        );
    }
    let client = Client::from_active_cluster()?;
    let existing = fetch_config_by_ref(&client, config)?;
    let id = existing
        .get("id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("config '{config}' is missing an id"))?
        .to_string();

    let pinned = if pin {
        true
    } else if no_pin {
        false
    } else {
        existing
            .get("pinned")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
    };
    let mut body = build_update_body(
        &existing,
        name,
        provider,
        model,
        fallback,
        clear_fallbacks,
        temperature,
        max_tokens,
        api_key_secret,
        secret_value,
        pinned,
        pinned_model,
        clear_pinned_model,
        &tiers,
    );
    for (key, value) in embedding_body_fields(&embedding.args) {
        body[key] = value;
    }
    body["clear_embedding_model"] = json!(embedding.clear);
    // The server COALESCEs it, so an omitted flag (null) keeps the current effort.
    body["reasoning_effort"] = json!(reasoning_effort);
    if embedding.args.embedding_model_override {
        body["embedding_model_override"] = json!(true);
    }
    // The server owns the rule; this only relays its 428 and retries once confirmed.
    send_with_embedding_confirmation(
        |confirmed| {
            let mut attempt_body = body.clone();
            attempt_body["confirm_embedding_change"] = json!(confirmed);
            client.patch_json_attempt(&format!("/llm-configs/{id}"), &attempt_body)
        },
        embedding.confirmed,
    )?;

    let p = body.get("provider").and_then(|v| v.as_str()).unwrap_or("?");
    let m = body.get("model").and_then(|v| v.as_str()).unwrap_or("?");
    term::print_success(&format!("Updated LLM config '{config}' → {p}/{m}"));
    print_tier_note(&body);
    if body
        .get("pinned")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        let pinned_to = body
            .get("pinned_model")
            .and_then(|v| v.as_str())
            .unwrap_or(m);
        println!("  pinned to {pinned_to} (smart router will not re-select)");
    }
    Ok(())
}

/// Echo the tiers a create/update body carries, and say plainly when a pin makes them inert.
fn print_tier_note(body: &Value) {
    let Some(tiers) = tier_summary(body) else {
        return;
    };
    println!("  tiers: {tiers}");
    if body
        .get("pinned")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        println!("  note: the config is pinned, so the router ignores these tiers (use --no-pin)");
    }
}

/// Build the `PATCH /llm-configs/{id}` body by overlaying the caller's flags over the existing
/// config. Pure (no I/O) so the merge semantics — "unspecified flag keeps the current value" —
/// are unit-tested. `pinned` arrives already resolved from the `--pin`/`--no-pin` tri-state.
#[allow(clippy::too_many_arguments)]
fn build_update_body(
    existing: &Value,
    name: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    fallback: Vec<String>,
    clear_fallbacks: bool,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    api_key_secret: Option<String>,
    secret_value: Option<String>,
    pinned: bool,
    pinned_model: Option<String>,
    clear_pinned_model: bool,
    tiers: &TierModels,
) -> Value {
    let keep_str = |field: &str| {
        existing
            .get(field)
            .and_then(|v| v.as_str())
            .map(String::from)
    };
    // Explicit clear wins; otherwise a provided value, else keep the current one.
    let pinned_model = if clear_pinned_model {
        None
    } else {
        pinned_model.or_else(|| keep_str("pinned_model"))
    };
    let fallbacks: Vec<String> = if clear_fallbacks {
        Vec::new()
    } else if !fallback.is_empty() {
        fallback
    } else {
        existing
            .get("fallback_models")
            .and_then(|v| v.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut body = json!({
        // Server COALESCEs a null name to the current one, so an omitted --name is a no-op rename.
        "name": name,
        "provider": provider.or_else(|| keep_str("provider")),
        "model": model.or_else(|| keep_str("model")),
        "fallback_models": fallbacks,
        "temperature": temperature.or_else(|| existing.get("temperature").and_then(|v| v.as_f64())),
        "max_tokens": max_tokens.or_else(|| existing.get("max_tokens").and_then(|v| v.as_i64())),
        "api_key_secret_name": api_key_secret.or_else(|| keep_str("api_key_secret_name")),
        "secret_value": secret_value,
        "pinned": pinned,
        "pinned_model": pinned_model,
    });
    // A tier flag sets that tier; an omitted one keeps the current model. The server
    // COALESCEs tiers, so a tier can be changed here but not cleared.
    for ((field, _), value) in TIER_FIELDS.iter().zip(tiers.values()) {
        body[*field] = json!(value.clone().or_else(|| keep_str(field)));
    }
    body
}

/// `nasiko llm-config delete <name|id>` — soft-delete a config from your library. The server
/// refuses (409) if it's still attached to any agent, so detach it there first.
pub fn delete(config: &str, force: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let id = resolve_config_id(&client, config)?;
    if !force {
        let confirm = dialoguer::Confirm::new()
            .with_prompt(format!("Delete LLM config '{config}'?"))
            .default(false)
            .interact()?;
        if !confirm {
            println!("Cancelled.");
            return Ok(());
        }
    }
    client.delete(&format!("/llm-configs/{id}"))?;
    term::print_success(&format!("Deleted LLM config '{config}'"));
    Ok(())
}

/// `nasiko llm-config set-default <name|id>` — mark one of your configs as your default.
pub fn set_default(config: &str) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let id = resolve_config_id(&client, config)?;
    client.post_void(&format!("/llm-configs/{id}/default"))?;
    term::print_success(&format!("'{config}' is now your default LLM config"));
    Ok(())
}

/// Said when an LLM config is attached to a coding agent the LLM router can't route.
pub(crate) const ROUTING_UNSUPPORTED: &str = "Sorry, the LLM router doesn't support Cursor. \
     You can try Claude Code, Codex or OpenCode instead (nasiko connect claude|codex|opencode).";

/// Why `agent` (its `GET /agents/{id}` record) can't take an LLM config, if it can't: Cursor's model
/// calls never pass through the LLM router (it reports sessions only), so a config attached to its
/// agent would be saved and never used.
fn routing_refusal(agent: &Value) -> Option<&'static str> {
    // The server's own field first (catalog `coding_agent_integration_id`), then the registration's metadata.
    let integration = agent
        .get("coding_agent_integration_id")
        .and_then(Value::as_str)
        .or_else(|| {
            agent
                .get("metadata")
                .and_then(|m| m.get("integration_id"))
                .and_then(Value::as_str)
        });
    (integration == Some("cursor")).then_some(ROUTING_UNSUPPORTED)
}

/// `nasiko llm-config attach <agent> <name|id>` — attach one of your configs to your agent.
pub fn attach(agent: &str, config: &str, inbound_format: Option<String>) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let agent_id = resolve_agent_id(agent)?;
    let record: Value = unwrap_data(client.get_json(&format!("/agents/{agent_id}"))?)?;
    if let Some(reason) = routing_refusal(&record) {
        bail!(reason);
    }
    let id = resolve_config_id(&client, config)?;
    let body = json!({ "llm_config_id": id, "inbound_format": inbound_format });
    let _: Value = client.patch_json(&format!("/agents/{agent_id}/llm-config"), &body)?;
    term::print_success(&format!("Attached config '{config}' to agent '{agent}'"));
    Ok(())
}

/// `nasiko llm-config detach <agent>` — detach the config (falls back to your default).
pub fn detach(agent: &str) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let agent_id = resolve_agent_id(agent)?;
    // Explicit JSON null ⇒ detach (vs. an absent field, which leaves it unchanged).
    let body = json!({ "llm_config_id": Value::Null });
    let _: Value = client.patch_json(&format!("/agents/{agent_id}/llm-config"), &body)?;
    term::print_success(&format!(
        "Detached the config from agent '{agent}' (now uses your default, if any)"
    ));
    Ok(())
}

/// `nasiko llm-config get <agent>` — show the agent's resolved routing config.
pub fn get(agent: &str, json_out: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let agent_id = resolve_agent_id(agent)?;
    let resp: Value = unwrap_data(client.get_json(&format!("/agents/{agent_id}/llm-config"))?)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        return Ok(());
    }

    let inbound = resp
        .get("inbound_format")
        .and_then(|v| v.as_str())
        .unwrap_or("openai");
    let source = resp
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("none");
    println!("LLM config for '{agent}' (source: {source}):");
    match resp.get("llm_config") {
        Some(cfg) if cfg.is_object() => {
            print_field("name", cfg.get("name"));
            print_field("provider", cfg.get("provider"));
            print_field("model", cfg.get("model"));
            let fallbacks = cfg
                .get("fallback_models")
                .and_then(|v| v.as_array())
                .filter(|a| !a.is_empty());
            match fallbacks {
                Some(a) => println!(
                    "  fallback_models    {}",
                    a.iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
                None => println!("  fallback_models    (none)"),
            }
            print_field("temperature", cfg.get("temperature"));
            print_field("max_tokens", cfg.get("max_tokens"));
            print_field("reasoning_effort", cfg.get("reasoning_effort"));
            print_field("api_key_secret_name", cfg.get("api_key_secret_name"));
            print_field("pinned", cfg.get("pinned"));
            print_field("pinned_model", cfg.get("pinned_model"));
            for (field, label) in TIER_FIELDS {
                print_field(&format!("{label} ({field})"), cfg.get(field));
            }
        }
        // llm_config is null ⇒ no attached config and no owner default (platform defaults apply).
        _ => println!("  (none — using platform default routing)"),
    }
    println!("  inbound_format     {inbound}");
    Ok(())
}

/// `nasiko llm-config providers` — list the provider/model catalog (valid values for `create`).
pub fn providers(json_out: bool) -> Result<()> {
    let client = Client::from_active_cluster()?;
    let resp: Vec<Value> = unwrap_data(client.get_json("/llm-router/providers")?)?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&resp)?);
        return Ok(());
    }

    if resp.is_empty() {
        println!("No models configured in the catalog.");
        return Ok(());
    }

    println!("Available providers and models (prices in USD per 1M tokens):");
    for provider in &resp {
        let name = provider
            .get("provider")
            .and_then(|v| v.as_str())
            .unwrap_or("?");
        println!("\n{name}");
        let empty = Vec::new();
        let models = provider
            .get("models")
            .and_then(|v| v.as_array())
            .unwrap_or(&empty);
        for m in models {
            let id = m.get("model").and_then(|v| v.as_str()).unwrap_or("?");
            let input = m
                .get("input_price_per_1m")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let output = m
                .get("output_price_per_1m")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            println!("  {id:<34}  in ${input:<7} out ${output}");
        }
    }
    Ok(())
}

/// Fetch one config (full JSON) by name or UUID from the caller's library.
pub(crate) fn fetch_config_by_ref(client: &Client, config: &str) -> Result<Value> {
    let configs: Vec<Value> = unwrap_data(client.get_json("/llm-configs")?)?;
    for c in &configs {
        let id = c.get("id").and_then(|v| v.as_str());
        let name = c.get("name").and_then(|v| v.as_str());
        if let Some(id) = id
            && (Some(config) == name || Some(config) == Some(id))
        {
            return Ok(c.clone());
        }
    }
    anyhow::bail!("no LLM config named '{config}' in your library")
}

/// Resolve a config reference (name or UUID) to its id by matching against the caller's library.
fn resolve_config_id(client: &Client, config: &str) -> Result<String> {
    let cfg = fetch_config_by_ref(client, config)?;
    cfg.get("id")
        .and_then(|v| v.as_str())
        .map(String::from)
        .ok_or_else(|| anyhow::anyhow!("config '{config}' is missing an id"))
}

/// Print `  <label>  <value>`, showing `-` for null/missing so the layout stays stable.
fn print_field(label: &str, value: Option<&Value>) {
    let rendered = match value {
        None | Some(Value::Null) => "-".to_string(),
        Some(Value::String(s)) => s.clone(),
        Some(v) => v.to_string(),
    };
    println!("  {label:<18} {rendered}");
}

#[cfg(test)]
mod tests {

    #[test]
    fn cursor_agents_cannot_take_an_llm_config() {
        let field = json!({"coding_agent_integration_id": "cursor", "metadata": {}});
        let metadata =
            json!({"metadata": {"source": "nasiko-cli-integration", "integration_id": "cursor"}});
        for agent in [field, metadata] {
            let reason = routing_refusal(&agent).expect("Cursor is refused");
            assert!(reason.contains("doesn't support Cursor"), "{reason}");
            assert!(
                reason.contains("Claude Code, Codex or OpenCode"),
                "{reason}"
            );
        }
    }

    #[test]
    fn routable_agents_take_an_llm_config() {
        for id in ["claude", "codex", "opencode"] {
            assert_eq!(
                routing_refusal(&json!({"coding_agent_integration_id": id})),
                None
            );
        }
        // An ordinary agent: no integration at all.
        assert_eq!(routing_refusal(&json!({"metadata": {}})), None);
        assert_eq!(routing_refusal(&json!({})), None);
    }
    use super::*;

    fn sample() -> Value {
        json!({
            "id": "cfg-1",
            "name": "openai-default",
            "provider": "openai",
            "model": "gpt-4o",
            "fallback_models": ["gpt-4o-mini"],
            "temperature": 0.7,
            "max_tokens": 4096,
            "api_key_secret_name": "MY_KEY",
            "pinned": false,
            "pinned_model": null,
        })
    }

    /// Thin wrapper so each test names only the flags it exercises. Order mirrors
    /// `build_update_body`; unnamed params default to "no change".
    #[allow(clippy::too_many_arguments)]
    fn build(
        existing: &Value,
        name: Option<&str>,
        provider: Option<&str>,
        model: Option<&str>,
        fallback: Vec<String>,
        clear_fallbacks: bool,
        pinned: bool,
        pinned_model: Option<&str>,
        clear_pinned_model: bool,
    ) -> Value {
        build_update_body(
            existing,
            name.map(String::from),
            provider.map(String::from),
            model.map(String::from),
            fallback,
            clear_fallbacks,
            None,
            None,
            None,
            None,
            pinned,
            pinned_model.map(String::from),
            clear_pinned_model,
            &TierModels::default(),
        )
    }

    #[test]
    fn update_with_no_flags_preserves_all_routing_fields() {
        let body = build(
            &sample(),
            None,
            None,
            None,
            vec![],
            false,
            false,
            None,
            false,
        );
        assert_eq!(body["provider"], "openai");
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(body["fallback_models"], json!(["gpt-4o-mini"]));
        assert_eq!(body["temperature"], 0.7);
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["api_key_secret_name"], "MY_KEY");
        assert_eq!(body["pinned"], false);
        // Omitted --name serializes to null so the server COALESCEs the current name.
        assert!(body["name"].is_null());
    }

    #[test]
    fn update_overrides_only_provided_fields() {
        let body = build(
            &sample(),
            Some("renamed"),
            None,
            Some("gpt-4o-mini"),
            vec![],
            false,
            false,
            None,
            false,
        );
        assert_eq!(body["name"], "renamed");
        assert_eq!(body["model"], "gpt-4o-mini");
        // Untouched fields keep their existing values.
        assert_eq!(body["provider"], "openai");
        assert_eq!(body["fallback_models"], json!(["gpt-4o-mini"]));
        assert_eq!(body["temperature"], 0.7);
    }

    #[test]
    fn update_pin_sets_pinned_true_keeping_other_fields() {
        let body = build(
            &sample(),
            None,
            None,
            None,
            vec![],
            false,
            true,
            None,
            false,
        );
        assert_eq!(body["pinned"], true);
        assert_eq!(body["model"], "gpt-4o");
    }

    #[test]
    fn update_replaces_and_clears_fallbacks() {
        let replaced = build(
            &sample(),
            None,
            None,
            None,
            vec!["gpt-4o".into(), "gpt-4o-mini".into()],
            false,
            false,
            None,
            false,
        );
        assert_eq!(
            replaced["fallback_models"],
            json!(["gpt-4o", "gpt-4o-mini"])
        );

        let cleared = build(
            &sample(),
            None,
            None,
            None,
            vec![],
            true,
            false,
            None,
            false,
        );
        assert_eq!(cleared["fallback_models"], json!([]));
    }

    #[test]
    fn update_pinned_model_set_kept_and_cleared() {
        // A config already pinned to an explicit model.
        let mut existing = sample();
        existing["pinned"] = json!(true);
        existing["pinned_model"] = json!("gpt-4o");

        // Set a new pinned model.
        let set = build(
            &existing,
            None,
            None,
            None,
            vec![],
            false,
            true,
            Some("gpt-4o-mini"),
            false,
        );
        assert_eq!(set["pinned_model"], "gpt-4o-mini");

        // No flag ⇒ keep the current pinned model.
        let kept = build(
            &existing,
            None,
            None,
            None,
            vec![],
            false,
            true,
            None,
            false,
        );
        assert_eq!(kept["pinned_model"], "gpt-4o");

        // --clear-pinned-model ⇒ null (pin falls back to the config's model server-side).
        let cleared = build(&existing, None, None, None, vec![], false, true, None, true);
        assert!(cleared["pinned_model"].is_null());
        assert_eq!(cleared["pinned"], true);
    }

    #[test]
    fn update_sets_given_tiers_and_keeps_the_rest() {
        let mut existing = sample();
        existing["tier1_model"] = json!("gpt-5.4");
        existing["tier3_model"] = json!("gpt-4.1-nano");
        let tiers = TierModels {
            mid: Some("gpt-4.1".into()),
            low: Some("gpt-4o-mini".into()),
            ..TierModels::default()
        };
        let body = build_update_body(
            &existing,
            None,
            None,
            None,
            vec![],
            false,
            None,
            None,
            None,
            None,
            false,
            None,
            false,
            &tiers,
        );
        assert_eq!(body["tier1_model"], "gpt-5.4");
        assert_eq!(body["tier2_model"], "gpt-4.1");
        assert_eq!(body["tier3_model"], "gpt-4o-mini");
    }

    #[test]
    fn tier_summary_lists_set_tiers_strongest_first() {
        let cfg =
            json!({"tier1_model": "gpt-5.4", "tier2_model": null, "tier3_model": "gpt-4.1-nano"});
        assert_eq!(
            tier_summary(&cfg).as_deref(),
            Some("high=gpt-5.4 low=gpt-4.1-nano")
        );
        assert_eq!(tier_summary(&sample()), None);
    }
}
