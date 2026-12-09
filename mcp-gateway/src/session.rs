//! Session resolver — the collapsed, Redis-cached backend resolution.
//!
//! Resolves, per user, the ordered backend list `[composio, generic_1, …]`. The
//! Composio Tool Router session (a network call) is Redis-cached at
//! `mcp:session:{user}`; generic servers are rebuilt from the DB each call
//! (cheap: batch queries + in-process decrypt), so a credential change takes
//! effect immediately and no plaintext secret is cached beyond the request.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cache;
use crate::credentials;
use crate::error::Result;
use crate::provider::{ComposioSession, ConnectedAccounts, ToolProvider};
use crate::repo;
use crate::state::McpState;
use crate::types::{MCPServerConfig, ServerType, UnusableConnector};

/// The resolved backend set for a user, plus the Composio toolkit fingerprint
/// and the toolkit→connector map used to resolve Composio tool permissions.
#[derive(Debug, Clone)]
pub struct ResolvedSession {
    pub servers: Vec<MCPServerConfig>,
    pub connected_toolkits: Vec<String>,
    /// Composio toolkit slug → its connector id (for per-toolkit permission checks).
    pub toolkit_to_connector: HashMap<String, Uuid>,
    /// Generic connectors this user can reach but that produced no usable
    /// backend this cycle, keyed by connector id — never contains an entry
    /// also present in `servers`. Consulted only when `router::route_tool`
    /// fails to route a `{prefix}__tool` name, to tell "this connector needs
    /// re-authentication" apart from a genuinely unknown/hallucinated prefix.
    pub unusable_connectors: HashMap<Uuid, UnusableConnector>,
}

/// Carries the Composio master API key; never written to Redis.
const COMPOSIO_API_KEY_HEADER: &str = "x-api-key";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedComposioSession {
    session_id: String,
    mcp_url: String,
    mcp_headers: HashMap<String, String>,
    toolkits: Vec<String>,
    /// [`key_fingerprint`] of the key the session was made under. A session from another
    /// key belongs to another Composio project, and replicas switch keys at slightly
    /// different times, so a mismatch is a miss rather than trusting the cache clear.
    #[serde(default)]
    key_fingerprint: String,
}

/// A short, non-reversible tag for a Composio key, safe to store beside a cached session.
fn key_fingerprint(api_key: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(api_key.unwrap_or_default().as_bytes());
    hex::encode(&digest[..8])
}

const SESSION_CACHE_PREFIX: &str = "mcp:session:";

fn session_cache_key(user_id: Uuid) -> String {
    format!("{SESSION_CACHE_PREFIX}{user_id}")
}

/// Drop every user's cached Composio session. A new key belongs to a different Composio
/// project, so a session cached under the old one would keep being served until its TTL.
pub async fn clear_session_cache(redis: &redis::Client) {
    cache::delete_prefix(redis, SESSION_CACHE_PREFIX).await;
}

/// Remove the Composio API-key header (case-insensitively) before caching.
fn strip_cached_secret(headers: &HashMap<String, String>) -> HashMap<String, String> {
    headers
        .iter()
        .filter(|(k, _)| !k.eq_ignore_ascii_case(COMPOSIO_API_KEY_HEADER))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Resolve all backends for a user: Composio (if any active connections) first,
/// then credential-injected generic servers.
pub async fn resolve_session(state: &McpState, user_id: Uuid) -> Result<ResolvedSession> {
    let mut servers = Vec::new();
    let mut connected_toolkits = Vec::new();

    let (accounts, toolkits, toolkit_to_connector) =
        current_connected_accounts(state, user_id).await?;

    if let Some(composio) = resolve_composio_backend(state, user_id, &accounts, &toolkits).await? {
        servers.push(composio);
        connected_toolkits = toolkits;
    }

    let generic = credentials::build_generic_servers(state, user_id).await?;
    servers.extend(generic.configs);

    Ok(ResolvedSession {
        servers,
        connected_toolkits,
        toolkit_to_connector,
        unusable_connectors: generic.unusable,
    })
}

/// Invalidate the cached Composio session for a user.
pub async fn invalidate_session_cache(state: &McpState, user_id: Uuid) {
    cache::delete(&state.redis, &session_cache_key(user_id)).await;
}

/// Resolve the conversation id a paused `auth_required`/`tool_approval` HITL
/// request should be recorded against — the closest thing MCP has to an A2A
/// `contextId`, via `flows.session_id` (a flow's `flow_id` is its trace id, and
/// every flow-creating path writes a NOT NULL `session_id`). Falls back
/// to the raw `trace_id` when no such flow row exists yet (e.g. a call made
/// before the flow insert lands, or in a test harness) — still a
/// stable, per-conversation value a future resume dispatcher can push
/// against, just not yet resolved to the human-facing chat session. `None`
/// only when there is no verified flow at all, i.e. nothing to correlate
/// against.
///
/// Takes `verified_flow_id` — the route layer's already-parsed, already-proven
/// trace id (`oss/server/src/mcp/handlers/gateway.rs::flow_user`) — never a
/// raw `traceparent` re-parse. A raw header is not proof of anything: a
/// coding-agent row's owner-fallback call can carry a well-formed traceparent
/// naming a flow it isn't a participant of, and seeding a `context_id` from
/// that would let a human approving the resulting HITL row re-open and join
/// that OTHER flow (`oss/hitl/src/notifier.rs`'s resume path treats a 32-hex
/// context as a flow id) — acting as that flow's user from then on. See
/// `oss/mcp-gateway/src/protocol.rs`'s `create_tool_approval_id`/
/// `resolve_tool_approval_retry`/`handle_auth_required` doc comments for the
/// three call sites this matters for.
pub async fn resolve_context_id(
    state: &McpState,
    verified_flow_id: Option<&str>,
) -> Option<String> {
    let trace_id = verified_flow_id?;
    let session_id: Option<String> =
        sqlx::query_scalar("SELECT session_id FROM flows WHERE flow_id = $1")
            .bind(trace_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    Some(session_id.unwrap_or_else(|| trace_id.to_string()))
}

/// Resolve the Composio Tool Router backend. `None` when Composio is disabled or
/// the user has no active Composio connections; failures degrade to `None`.
async fn resolve_composio_backend(
    state: &McpState,
    user_id: Uuid,
    accounts: &ConnectedAccounts,
    toolkits: &[String],
) -> Result<Option<MCPServerConfig>> {
    let Some(backend) = state.providers.composio.backend() else {
        return Ok(None);
    };
    if accounts.is_empty() {
        return Ok(None);
    }
    let fingerprint = key_fingerprint(backend.api_key.as_deref());

    // Fast path: cached session with matching toolkits, made under the current key,
    // no Composio call.
    let key = session_cache_key(user_id);
    if let Some(cached) = cache::get_json::<CachedComposioSession>(&state.redis, &key).await
        && cached.toolkits == toolkits
        && cached.key_fingerprint == fingerprint
    {
        return Ok(Some(composio_config(
            cached.mcp_url,
            cached.mcp_headers,
            &backend.api_key,
        )));
    }

    // Slow/cold path: reuse / patch / create the upstream session.
    let session = match resolve_upstream(state, &backend.provider, user_id, accounts).await {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!(%user_id, error = %e, "composio session resolution failed — omitting composio backend this cycle");
            return Ok(None);
        }
    };

    cache::set_json_ex(
        &state.redis,
        &key,
        &CachedComposioSession {
            session_id: session.session_id.clone(),
            mcp_url: session.mcp_url.clone(),
            mcp_headers: strip_cached_secret(&session.mcp_headers),
            toolkits: toolkits.to_vec(),
            key_fingerprint: fingerprint,
        },
        state.config.session_ttl_seconds,
    )
    .await;

    Ok(Some(composio_config(
        session.mcp_url,
        session.mcp_headers,
        &backend.api_key,
    )))
}

/// Reuse the stored session (patching connected accounts), or create a fresh one.
async fn resolve_upstream(
    state: &McpState,
    provider: &std::sync::Arc<dyn ToolProvider>,
    user_id: Uuid,
    accounts: &ConnectedAccounts,
) -> Result<ComposioSession> {
    if let Some(row) = repo::get_composio_session(&state.db, user_id).await?
        && let Some(session) = provider.reuse_session(&row.composio_session_id).await?
    {
        // Session alive — ensure connected accounts are current (idempotent).
        if provider
            .patch_session(&row.composio_session_id, accounts)
            .await?
        {
            return Ok(session);
        }
        // Session died during patch → recreate.
    }
    create_and_store(state, provider, user_id, accounts).await
}

async fn create_and_store(
    state: &McpState,
    provider: &std::sync::Arc<dyn ToolProvider>,
    user_id: Uuid,
    accounts: &ConnectedAccounts,
) -> Result<ComposioSession> {
    let session = provider
        .create_session(&user_id.to_string(), accounts)
        .await?;
    repo::upsert_composio_session(&state.db, user_id, &session.session_id).await?;
    tracing::info!(%user_id, session_id = %session.session_id, "created composio tool router session");
    Ok(session)
}

/// Build `{toolkit: [account_id]}`, the sorted toolkit list, and the
/// toolkit→connector map from the user's ACTIVE Composio connections.
async fn current_connected_accounts(
    state: &McpState,
    user_id: Uuid,
) -> Result<(ConnectedAccounts, Vec<String>, HashMap<String, Uuid>)> {
    let active = repo::list_active_composio_connections(&state.db, user_id).await?;
    let mut accounts: ConnectedAccounts = HashMap::new();
    let mut toolkit_to_connector = HashMap::new();
    for conn in active {
        accounts
            .entry(conn.toolkit.clone())
            .or_default()
            .push(conn.connected_account_id);
        toolkit_to_connector.insert(conn.toolkit.to_ascii_lowercase(), conn.connector_id);
    }
    let mut toolkits: Vec<String> = accounts.keys().cloned().collect();
    toolkits.sort();
    Ok((accounts, toolkits, toolkit_to_connector))
}

/// Build the Composio backend config, (re-)injecting the master key from config.
fn composio_config(
    url: String,
    mut headers: HashMap<String, String>,
    api_key: &Option<String>,
) -> MCPServerConfig {
    if let Some(key) = api_key {
        headers.insert(COMPOSIO_API_KEY_HEADER.to_string(), key.clone());
    }
    MCPServerConfig {
        connector_id: Uuid::nil(),
        kind: ServerType::Composio,
        name: "composio".to_string(),
        url,
        headers,
        transport: "streamable_http".to_string(),
        trusted: false,
        private_network: false,
        system: false,
        tool_names: vec![],
        instructions: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_is_stripped_before_caching() {
        let mut headers = HashMap::new();
        headers.insert("x-api-key".to_string(), "ak_master_secret".to_string());
        headers.insert("x-other".to_string(), "keep-me".to_string());
        let stripped = strip_cached_secret(&headers);
        assert!(!stripped.contains_key("x-api-key"));
        assert_eq!(stripped.get("x-other").map(String::as_str), Some("keep-me"));
    }

    #[test]
    fn strip_is_case_insensitive() {
        let mut headers = HashMap::new();
        headers.insert("X-API-Key".to_string(), "ak_master_secret".to_string());
        assert!(strip_cached_secret(&headers).is_empty());
    }

    #[test]
    fn config_reinjects_key_from_config_not_cache() {
        let cfg = composio_config(
            "https://mcp/x".into(),
            HashMap::new(),
            &Some("ak_from_config".to_string()),
        );
        assert_eq!(
            cfg.headers.get("x-api-key").map(String::as_str),
            Some("ak_from_config")
        );
        assert_eq!(cfg.kind, ServerType::Composio);
        assert_eq!(cfg.connector_id, Uuid::nil());
    }

    #[test]
    fn session_cache_key_is_unique_per_user_no_cross_user_collision() {
        // Cross-user leakage of a cached (stripped) session can only happen if
        // two users' cache keys collide. They're namespaced by user_id, so
        // distinct users always get distinct keys — this is the actual
        // mechanism that prevents user A's cached session from ever being
        // returned on a `get_json` lookup keyed by user B's id.
        let u1 = Uuid::new_v4();
        let u2 = Uuid::new_v4();
        assert_ne!(session_cache_key(u1), session_cache_key(u2));
    }

    #[test]
    fn session_cache_key_is_deterministic_for_the_same_user() {
        let u = Uuid::new_v4();
        assert_eq!(session_cache_key(u), session_cache_key(u));
    }

    #[test]
    fn composio_config_overwrites_any_stale_cached_header_with_fresh_config_key() {
        // Even if `headers` (as read back from a stale/prior cache entry)
        // already carries an old `x-api-key` value, `composio_config` always
        // overwrites it with the current config key — stale credential data
        // from a previous state can never leak through into the live config.
        let mut stale_headers = HashMap::new();
        stale_headers.insert(
            "x-api-key".to_string(),
            "ak_STALE_from_before_rotation".to_string(),
        );
        stale_headers.insert("x-other".to_string(), "unrelated".to_string());

        let cfg = composio_config(
            "https://mcp/x".into(),
            stale_headers,
            &Some("ak_FRESH_current".to_string()),
        );
        assert_eq!(
            cfg.headers.get("x-api-key").map(String::as_str),
            Some("ak_FRESH_current")
        );
        assert_eq!(
            cfg.headers.get("x-other").map(String::as_str),
            Some("unrelated")
        );
    }

    #[test]
    fn composio_config_with_no_configured_key_leaves_headers_untouched() {
        let mut headers = HashMap::new();
        headers.insert("x-other".to_string(), "keep".to_string());
        let cfg = composio_config("https://mcp/x".into(), headers, &None);
        assert!(!cfg.headers.contains_key("x-api-key"));
        assert_eq!(cfg.headers.get("x-other").map(String::as_str), Some("keep"));
    }

    #[test]
    fn a_session_cached_under_another_key_is_not_reused() {
        let old = key_fingerprint(Some("ak_old_project"));
        assert_ne!(old, key_fingerprint(Some("ak_new_project")));
        assert_eq!(old, key_fingerprint(Some("ak_old_project")));
        assert!(!old.contains("ak_old_project"));

        // An entry written before the fingerprint existed matches no key.
        let legacy: CachedComposioSession = serde_json::from_str(
            r#"{"session_id":"s","mcp_url":"u","mcp_headers":{},"toolkits":[]}"#,
        )
        .unwrap();
        assert_ne!(legacy.key_fingerprint, old);
    }

    #[test]
    fn cached_composio_session_round_trip_never_reintroduces_the_secret() {
        // Simulates exactly what `cache::set_json_ex` / `get_json` do (JSON
        // serialize, store, deserialize) for the struct that's actually
        // written to Redis — proving the stripped state survives a full
        // round-trip without the secret reappearing, regardless of which
        // user's key it's read back under.
        let mut headers = HashMap::new();
        headers.insert("x-api-key".to_string(), "ak_master_secret".to_string());
        headers.insert("mcp-session-id".to_string(), "sess-abc".to_string());
        let stripped = strip_cached_secret(&headers);

        let cached = CachedComposioSession {
            session_id: "s1".to_string(),
            mcp_url: "https://mcp.composio/x".to_string(),
            mcp_headers: stripped,
            toolkits: vec!["gmail".to_string()],
            key_fingerprint: key_fingerprint(Some("ak_master_secret")),
        };
        let json = serde_json::to_string(&cached).unwrap();
        assert!(
            !json.contains("ak_master_secret"),
            "serialized cache payload must never contain the secret"
        );

        let round_tripped: CachedComposioSession = serde_json::from_str(&json).unwrap();
        assert!(!round_tripped.mcp_headers.contains_key("x-api-key"));
        assert_eq!(
            round_tripped
                .mcp_headers
                .get("mcp-session-id")
                .map(String::as_str),
            Some("sess-abc")
        );
    }
}
