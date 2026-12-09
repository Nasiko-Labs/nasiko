//! Generic-connector credential injection + per-user credential management.
//!
//! Builds the generic (non-Composio) [`MCPServerConfig`] backends for a user,
//! injecting per-`auth_type` credentials read from `mcp_user_connections`
//! (decrypted with `SecretsCrypto::for_user`). A connector with no required
//! credential for the user is silently skipped.

use std::collections::HashMap;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use nasiko_secrets::SecretsCrypto;
use serde_json::Value;
use uuid::Uuid;

use crate::error::{McpError, Result};
use crate::oauth;
use crate::provider::generic::LIST_TIMEOUT;
use crate::repo::{self, McpConnector, McpUserConnection};
use crate::state::McpState;
use crate::types::{ConnectorUnusable, MCPServerConfig, ServerType, UnusableConnector};

/// Result of resolving a user's generic (non-Composio) backends: the live
/// configs to fan out to, plus why every other accessible connector was
/// skipped this cycle — the latter is what lets `tools/call`'s routing
/// failure path (`router::unusable_reason_for_prefix`) distinguish
/// "needs re-authentication" from a genuinely unknown tool name.
#[derive(Debug, Clone, Default)]
pub struct GenericServers {
    pub configs: Vec<MCPServerConfig>,
    pub unusable: HashMap<Uuid, UnusableConnector>,
}

/// Build the ordered list of generic backends for `user_id`, credentials injected.
pub async fn build_generic_servers(state: &McpState, user_id: Uuid) -> Result<GenericServers> {
    let connectors = state
        .authorizer
        .list_accessible_mcp_connectors(&state.db, user_id)
        .await?;
    if connectors.is_empty() {
        return Ok(GenericServers::default());
    }

    let conns = repo::list_user_connections(&state.db, user_id, None).await?;
    let conn_by_connector: HashMap<Uuid, _> =
        conns.into_iter().map(|c| (c.connector_id, c)).collect();

    let crypto = SecretsCrypto::for_user(user_id);
    let mut configs = Vec::with_capacity(connectors.len());
    let mut unusable = HashMap::new();

    for connector in &connectors {
        let conn = conn_by_connector.get(&connector.id);
        match build_server_config(state, &crypto, user_id, connector, conn).await? {
            Ok(cfg) => configs.push(cfg),
            Err(reason) => {
                tracing::debug!(connector = %connector.name, ?reason, "connector unusable — skipping");
                unusable.insert(
                    connector.id,
                    UnusableConnector {
                        reason,
                        name: connector.name.clone(),
                    },
                );
            }
        }
    }

    Ok(GenericServers { configs, unusable })
}

/// Build one connector's `MCPServerConfig`, injecting whatever per-user
/// credential/OAuth token applies for its `auth_type` — `Err(reason)` means
/// "not currently usable" (no credential yet, decrypt failure, etc.), not an
/// error, but now distinguishes *why* instead of collapsing to a bare
/// `Option`. The single source of truth both `build_generic_servers` (the
/// live list for a user's session) and `verify_connector_live` (proving a
/// just-configured credential actually works) route through, so verification
/// can never drift from what a real tool call would actually send.
async fn build_server_config(
    state: &McpState,
    crypto: &SecretsCrypto,
    user_id: Uuid,
    connector: &McpConnector,
    conn: Option<&McpUserConnection>,
) -> Result<std::result::Result<MCPServerConfig, ConnectorUnusable>> {
    let Some(base_url) = connector.url.clone().filter(|u| !u.is_empty()) else {
        return Ok(Err(ConnectorUnusable::NotConfigured));
    };
    // `MCP_PRIVATE_NETWORKS` may have changed since the URL was saved, and the private
    // client's resolver sees neither its port nor an IP literal.
    if connector.private_network && !crate::net::private_url_still_open(&state.egress, &base_url) {
        tracing::warn!(
            connector = %connector.name,
            "private network connector's address or port is no longer in MCP_PRIVATE_NETWORKS — skipping"
        );
        return Ok(Err(ConnectorUnusable::NotConfigured));
    }
    let auth_type = connector.auth_type.as_deref().unwrap_or("none");
    let mut headers = parse_headers(&connector.headers);
    let mut url = base_url;

    match auth_type {
        "none" => {}

        "bearer" | "basic" => {
            if !static_headers_usable_by(connector, user_id) {
                headers.clear();
            }
            match conn.and_then(|c| c.encrypted_credential.as_deref()) {
                Some(enc) => {
                    let Some(value) = decrypt_or_skip(crypto, enc, connector) else {
                        return Ok(Err(ConnectorUnusable::AuthRequired));
                    };
                    headers.insert(credential_header(connector), value);
                }
                // No per-user credential: the owner relies on their static headers; anyone
                // else has to connect their own.
                None if headers.is_empty() => {
                    return Ok(Err(ConnectorUnusable::MissingCredential));
                }
                None => {}
            }
        }

        "url_param" => {
            let Some(param) = connector.url_param_name.as_deref() else {
                tracing::warn!(connector = %connector.name, "url_param connector missing url_param_name — skipping");
                return Ok(Err(ConnectorUnusable::NotConfigured));
            };
            let Some(enc) = conn.and_then(|c| c.encrypted_credential.as_deref()) else {
                return Ok(Err(ConnectorUnusable::MissingCredential));
            };
            let Some(value) = decrypt_or_skip(crypto, enc, connector) else {
                return Ok(Err(ConnectorUnusable::AuthRequired));
            };
            url = inject_url_param(&url, param, &value)?;
        }

        "oauth2" => {
            let Some(conn) = conn else {
                return Ok(Err(ConnectorUnusable::MissingCredential));
            };
            match oauth::access_token_for(state, crypto, user_id, connector, conn).await? {
                Ok(access) => {
                    headers.insert("Authorization".to_string(), format!("Bearer {access}"));
                }
                Err(reason) => return Ok(Err(reason)),
            }
        }

        other => {
            tracing::warn!(connector = %connector.name, auth_type = other, "unknown auth_type — skipping");
            return Ok(Err(ConnectorUnusable::NotConfigured));
        }
    }

    let system = connector.provider_type == "system";
    // A system backend's tool names must come from the synced catalog, never
    // a naming heuristic — `router::route_tool` matches a bare name against
    // this list exactly, since a bare name is otherwise ambiguous with a
    // Composio meta-tool or toolkit slug (e.g. `GMAIL_SEND_EMAIL`). One extra
    // query per system connector per request is fine (there is exactly one
    // such connector). A DB error here propagates like every sibling query
    // in `build_generic_servers` (`list_accessible_mcp_connectors`,
    // `list_user_connections`) — silently degrading to "owns nothing" would
    // let `aggregator::aggregate_tools` list zero of this backend's tools
    // while a stale cached manifest (or a retry) still routes calls to it,
    // which is worse than failing this session-build cycle outright.
    let tool_names = if system {
        repo::list_connector_tool_names(&state.db, connector.id).await?
    } else {
        Vec::new()
    };
    Ok(Ok(MCPServerConfig {
        connector_id: connector.id,
        kind: ServerType::Mcp,
        name: connector.name.clone(),
        url,
        headers,
        transport: connector
            .transport
            .clone()
            .unwrap_or_else(|| "streamable_http".to_string()),
        // The ONLY place `trusted`/`system` are ever computed — see
        // MCPServerConfig's doc comment. Read straight off the already-joined
        // connector row, no new query. Uploaded builds and system backends
        // both live inside the platform's own network, so both are trusted.
        trusted: connector.source_kind == repo::SourceKind::UploadedBuild || system,
        private_network: connector.private_network,
        system,
        tool_names,
        instructions: connector.instructions.clone(),
    }))
}

/// Pure: whether `user_id` may send a `bearer`/`basic` connector's static headers. Only its owner
/// may. On these auth types the static headers are the owner's own key (a `basic` connector's
/// registration-time username and password land there), so sending them for anyone else — a
/// user the connector or an agent using it was shared with — would run that user's calls on the
/// owner's account. A key meant for everyone belongs on an `auth_type = "none"` connector.
fn static_headers_usable_by(connector: &McpConnector, user_id: Uuid) -> bool {
    connector.owner_id == Some(user_id)
}

/// Outcome of actually calling the connector, not just submitting config for it.
pub struct VerifyOutcome {
    pub verified: bool,
    pub error: Option<String>,
}

/// Prove a connector's currently-configured auth actually works: a real,
/// authenticated `tools/list` against the real server — the actual
/// correctness gate, not another local guess. `user_id`'s own credential/OAuth
/// token is used, same as any real tool call would use.
pub async fn verify_connector_live(
    state: &McpState,
    user_id: Uuid,
    connector: &McpConnector,
) -> VerifyOutcome {
    let crypto = SecretsCrypto::for_user(user_id);
    let conn = match repo::get_user_connection(&state.db, user_id, connector.id).await {
        Ok(c) => c,
        Err(e) => {
            return VerifyOutcome {
                verified: false,
                error: Some(format!("failed to load credential: {e}")),
            };
        }
    };

    let cfg = match build_server_config(state, &crypto, user_id, connector, conn.as_ref()).await {
        Ok(Ok(cfg)) => cfg,
        Ok(Err(_reason)) => {
            return VerifyOutcome {
                verified: false,
                error: Some(
                    "no usable credential is configured for this connector yet".to_string(),
                ),
            };
        }
        Err(e) => {
            return VerifyOutcome {
                verified: false,
                error: Some(format!("failed to prepare request: {e}")),
            };
        }
    };

    // The same clients a real call uses: guarded for a member's URL, and for an uploaded
    // server, one that follows no redirect off its own origin.
    match state
        .providers
        .mcp
        .list_tools(&cfg, LIST_TIMEOUT, None)
        .await
    {
        Ok(_) => VerifyOutcome {
            verified: true,
            error: None,
        },
        Err(e) => VerifyOutcome {
            verified: false,
            error: Some(e.to_string()),
        },
    }
}

/// The header a bearer/basic credential is injected into (default `Authorization`).
fn credential_header(connector: &McpConnector) -> String {
    connector
        .credential_header_name
        .clone()
        .unwrap_or_else(|| "Authorization".to_string())
}

fn decrypt_or_skip(
    crypto: &SecretsCrypto,
    encrypted: &str,
    connector: &McpConnector,
) -> Option<String> {
    match crypto.decrypt(encrypted) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(connector = %connector.name, error = %e, "failed to decrypt credential — skipping");
            None
        }
    }
}

fn parse_headers(raw: &Option<Value>) -> HashMap<String, String> {
    raw.as_ref()
        .and_then(|v| v.as_object())
        .map(|obj| {
            obj.iter()
                .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                .collect()
        })
        .unwrap_or_default()
}

/// Append `?{param}={value}` to a URL, percent-encoding correctly.
fn inject_url_param(raw: &str, param: &str, value: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(raw)
        .map_err(|e| McpError::BadRequest(format!("invalid connector url '{raw}': {e}")))?;
    url.query_pairs_mut().append_pair(param, value);
    Ok(url.to_string())
}

// ─── Management (CRUD) ──────────────────────────────────────────────────────

/// Load a connector and confirm `user_id` may reach it (owner / grant / composio).
pub async fn authorize_connector(
    state: &McpState,
    user_id: Uuid,
    connector_id: Uuid,
) -> Result<McpConnector> {
    let connector = repo::get_connector_by_id(&state.db, connector_id)
        .await?
        .ok_or_else(|| McpError::NotFound(format!("connector '{connector_id}' not found")))?;
    if !state
        .authorizer
        .can_access_connector(&state.db, user_id, connector_id)
        .await?
    {
        return Err(McpError::Forbidden(
            "you do not have access to this connector".into(),
        ));
    }
    Ok(connector)
}

/// Auto-prefix `Bearer `/`Basic `, base64-encode basic `user:pass`, leave the rest raw.
pub fn normalize_for(connector: &McpConnector, raw: &str) -> String {
    let header = connector
        .credential_header_name
        .as_deref()
        .unwrap_or("Authorization");
    let auth_type = connector.auth_type.as_deref().unwrap_or("none");
    let lower = raw.to_ascii_lowercase();
    match auth_type {
        "bearer"
            if header.eq_ignore_ascii_case("Authorization") && !lower.starts_with("bearer ") =>
        {
            format!("Bearer {raw}")
        }
        "basic" if !lower.starts_with("basic ") => {
            if raw.contains(':') {
                format!("Basic {}", B64.encode(raw))
            } else {
                format!("Basic {raw}")
            }
        }
        _ => raw.to_string(),
    }
}

/// Store the caller's credential for `connector` (bearer/basic/url_param), then
/// prove it actually works with a real call before marking it `active` — a
/// submitted value is not the same as a working one (see `verify_connector_live`).
/// The credential is kept either way: a wrong value is something the user can
/// see and fix via this same endpoint, not something that should force a
/// delete-and-restart.
pub async fn register_credential(
    state: &McpState,
    user_id: Uuid,
    connector: &McpConnector,
    credential_value: &str,
) -> Result<VerifyOutcome> {
    let auth_type = connector.auth_type.as_deref().unwrap_or("none");
    if !matches!(auth_type, "bearer" | "basic" | "url_param") {
        return Err(McpError::BadRequest(format!(
            "credential registration is only for bearer/basic/url_param connectors, not '{auth_type}'"
        )));
    }
    let value = normalize_for(connector, credential_value);
    let encrypted = SecretsCrypto::for_user(user_id).encrypt(&value);
    repo::upsert_connection_credential(&state.db, user_id, connector.id, &encrypted).await?;

    let outcome = verify_connector_live(state, user_id, connector).await;
    let (status, error) = if outcome.verified {
        ("active", None)
    } else {
        ("failed", outcome.error.as_deref())
    };
    repo::set_connector_setup_status(&state.db, connector.id, status, error).await?;

    if outcome.verified {
        // Same auto-resolve hook as the generic OAuth2 callback
        // (`oauth.rs::handle_callback`) and the Composio callback
        // (`connect.rs::handle_composio_callback`) — re-entering a working
        // bearer/basic credential is just as much "the credential now
        // works" as either of those, and this connector type has no OAuth
        // callback at all to have caught it instead.
        match nasiko_hitl::repo::resolve_pending_auth_required_for_connector(
            &state.db,
            user_id,
            connector.id,
        )
        .await
        {
            Ok(resolved) if !resolved.is_empty() => {
                tracing::info!(
                    connector = %connector.name, %user_id, resolved_count = resolved.len(),
                    "auto-resolved pending auth_required hitl requests after credential registration"
                );
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(
                    error = %e, connector = %connector.name, %user_id,
                    "failed to auto-resolve pending auth_required hitl requests"
                );
            }
        }
    }

    crate::session::invalidate_session_cache(state, user_id).await;
    tracing::info!(connector = %connector.name, %user_id, verified = outcome.verified, "registered user credential");
    Ok(outcome)
}

/// The caller's credential status for `connector` (never the value): the auth
/// type when a credential is stored, else `None`.
pub async fn credential_status(
    state: &McpState,
    connector_id: Uuid,
    user_id: Uuid,
) -> Result<Option<String>> {
    let conn = repo::get_user_connection(&state.db, user_id, connector_id).await?;
    let has_cred = conn
        .as_ref()
        .and_then(|c| c.encrypted_credential.as_ref())
        .is_some();
    if !has_cred {
        return Ok(None);
    }
    let connector = repo::get_connector_by_id(&state.db, connector_id).await?;
    Ok(connector.and_then(|c| c.auth_type))
}

/// Remove the caller's credential/connection for `connector`.
pub async fn delete_credential(
    state: &McpState,
    connector: &McpConnector,
    user_id: Uuid,
) -> Result<()> {
    if !repo::delete_user_connection(&state.db, user_id, connector.id).await? {
        return Err(McpError::NotFound("no credential to delete".into()));
    }
    crate::session::invalidate_session_cache(state, user_id).await;
    tracing::info!(connector = %connector.name, %user_id, "deleted user credential");
    Ok(())
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use chrono::Utc;
    use nasiko_secrets::SecretsCrypto;
    use std::sync::Arc;
    use uuid::Uuid;

    use super::{B64, ConnectorUnusable, McpState, build_server_config, normalize_for};
    use crate::config::{McpConfig, ToolSearchMode};
    use crate::provider::{GenericMcpProvider, Providers};
    use crate::repo::{McpConnector, McpUserConnection};

    fn connector(auth_type: &str, credential_header_name: Option<&str>) -> McpConnector {
        McpConnector {
            id: Uuid::new_v4(),
            provider_type: "mcp_server".into(),
            owner_id: Some(Uuid::new_v4()),
            name: "test".into(),
            display_name: None,
            logo_url: None,
            description: None,
            instructions: None,
            auth_config_id: None,
            auth_scheme: None,
            use_composio_managed: None,
            url: Some("https://example.com".into()),
            transport: Some("streamable_http".into()),
            auth_type: Some(auth_type.into()),
            url_param_name: None,
            credential_header_name: credential_header_name.map(str::to_string),
            headers: None,
            is_active: Some(true),
            oauth_authorization_endpoint: None,
            oauth_token_endpoint: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_scopes: None,
            oauth_send_resource: None,
            source_kind: crate::repo::SourceKind::ExternalUrl,
            auto_enable: false,
            build_status: None,
            container_image_tag: None,
            setup_status: None,
            setup_error: None,
            private_network: false,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn normalize_bearer_adds_and_preserves_prefix() {
        let c = connector("bearer", None);
        assert_eq!(normalize_for(&c, "abc123"), "Bearer abc123");
        assert_eq!(normalize_for(&c, "Bearer abc123"), "Bearer abc123");
    }

    #[test]
    fn normalize_bearer_custom_header_is_raw() {
        let c = connector("bearer", Some("X-Api-Key"));
        assert_eq!(normalize_for(&c, "abc123"), "abc123");
    }

    #[test]
    fn normalize_basic_variants() {
        let c = connector("basic", None);
        assert_eq!(
            normalize_for(&c, "user:pass"),
            format!("Basic {}", B64.encode("user:pass"))
        );
        let enc = B64.encode("user:pass");
        assert_eq!(normalize_for(&c, &enc), format!("Basic {enc}"));
        assert_eq!(normalize_for(&c, "Basic xyz"), "Basic xyz");
    }

    #[test]
    fn normalize_url_param_and_none_are_raw() {
        assert_eq!(normalize_for(&connector("url_param", None), "abc"), "abc");
        assert_eq!(normalize_for(&connector("none", None), "abc"), "abc");
    }

    // ─── build_server_config: distinguishable `ConnectorUnusable` reasons ──────

    /// Install a valid `SECRETS_ENCRYPTION_KEY` so `SecretsCrypto::for_user`
    /// doesn't panic — mirrors `oss/secrets/tests/crypto.rs`'s `install_valid_key`.
    fn install_valid_encryption_key() {
        use base64::engine::general_purpose::STANDARD as B64Std;
        let key = B64Std.encode([0x24u8; 32]);
        // SAFETY: all callers in this module install the same value, so a
        // concurrent set from another test is not observably different.
        unsafe { std::env::set_var("SECRETS_ENCRYPTION_KEY", &key) };
    }

    fn test_state() -> McpState {
        let db = sqlx::PgPool::connect_lazy("postgres://user:pass@127.0.0.1:1/db")
            .expect("lazy pool construction must not touch the network");
        let redis = nasiko_redis::SharedRedis::new(
            redis::Client::open("redis://127.0.0.1:1/").expect("lazy redis client"),
        );
        McpState {
            db,
            redis,
            http_client: reqwest::Client::new(),
            guarded_http_client: reqwest::Client::new(),
            egress: Default::default(),
            config: McpConfig {
                composio_api_key: None,
                composio_base_url: "http://localhost".to_string(),
                composio_webhook_secret: None,
                gateway_public_url: None,
                oauth_redirect_base_url: None,
                composio_callback_base_url: None,
                session_ttl_seconds: 60,
                perm_cache_ttl_seconds: 60,
                manifest_ttl_seconds: 60,
                toolcount_ttl_seconds: 3600,
                oauth_state_signing_key: "test".to_string(),
                description_model: "gpt-4o-mini".to_string(),
                hitl_request_ttl_days: 7,
                tool_search_mode: ToolSearchMode::Semantic,
                tool_search_tool_limit: 0,
                tool_search_meta_limit: 0,
                embedding_model: "".to_string(),
                gateway_instructions: String::new(),
                identity_signing_key: b"test-identity-signing-key".to_vec(),
                capture_content: false,
            },
            providers: Providers {
                composio: Default::default(),
                mcp: GenericMcpProvider::new(reqwest::Client::new(), reqwest::Client::new()),
            },
            authorizer: std::sync::Arc::new(crate::authorizer::OssConnectorAuthorizer),
            entitlements: std::sync::Arc::new(crate::entitlements::OssToolEntitlements),
            endpoint_refresher: std::sync::Arc::new(crate::endpoint_refresh::NoopEndpointRefresher),
            llm: nasiko_orchestrator::providers::LLMProvider::from_env(reqwest::Client::new()),
            search_index: Arc::new(crate::search::NoopSearchIndex),
        }
    }

    #[tokio::test]
    async fn build_server_config_flags_not_configured_when_url_missing() {
        install_valid_encryption_key();
        let state = test_state();
        let crypto = SecretsCrypto::for_user(Uuid::new_v4());
        let mut c = connector("bearer", None);
        c.url = None;
        let result = build_server_config(&state, &crypto, Uuid::new_v4(), &c, None)
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), ConnectorUnusable::NotConfigured);
    }

    #[tokio::test]
    async fn build_server_config_flags_not_configured_for_unknown_auth_type() {
        install_valid_encryption_key();
        let state = test_state();
        let crypto = SecretsCrypto::for_user(Uuid::new_v4());
        let c = connector("carrier-pigeon", None);
        let result = build_server_config(&state, &crypto, Uuid::new_v4(), &c, None)
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), ConnectorUnusable::NotConfigured);
    }

    #[tokio::test]
    async fn build_server_config_flags_missing_credential_for_bearer_without_credential() {
        install_valid_encryption_key();
        let state = test_state();
        let crypto = SecretsCrypto::for_user(Uuid::new_v4());
        let c = connector("bearer", None);
        let result = build_server_config(&state, &crypto, Uuid::new_v4(), &c, None)
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), ConnectorUnusable::MissingCredential);
    }

    #[tokio::test]
    async fn build_server_config_flags_missing_credential_for_oauth2_without_connection() {
        install_valid_encryption_key();
        let state = test_state();
        let crypto = SecretsCrypto::for_user(Uuid::new_v4());
        let c = connector("oauth2", None);
        let result = build_server_config(&state, &crypto, Uuid::new_v4(), &c, None)
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), ConnectorUnusable::MissingCredential);
    }

    #[tokio::test]
    async fn build_server_config_flags_auth_required_on_bearer_decrypt_failure() {
        install_valid_encryption_key();
        let state = test_state();
        let crypto = SecretsCrypto::for_user(Uuid::new_v4());
        let c = connector("bearer", None);
        let conn = crate::repo::McpUserConnection {
            id: Uuid::new_v4(),
            user_id: Uuid::new_v4(),
            connector_id: c.id,
            status: "active".into(),
            connected_account_id: None,
            redirect_url: None,
            oauth_url: None,
            // Not valid ciphertext for this crypto instance — decrypt must fail.
            encrypted_credential: Some("not-real-ciphertext".into()),
            encrypted_refresh_token: None,
            token_expires_at: None,
            scope: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let result = build_server_config(&state, &crypto, Uuid::new_v4(), &c, Some(&conn))
            .await
            .unwrap();
        assert_eq!(result.unwrap_err(), ConnectorUnusable::AuthRequired);
    }

    /// A `basic` connector registered with the owner's username and password, which land in
    /// its static headers.
    fn connector_with_owner_key(auth_type: &str) -> McpConnector {
        let mut c = connector(auth_type, None);
        c.headers = Some(serde_json::json!({ "Authorization": "Basic b3duZXI6c2VjcmV0" }));
        c
    }

    fn own_credential(crypto: &SecretsCrypto, c: &McpConnector, user: Uuid) -> McpUserConnection {
        crate::repo::McpUserConnection {
            id: Uuid::new_v4(),
            user_id: user,
            connector_id: c.id,
            status: "ACTIVE".into(),
            connected_account_id: None,
            redirect_url: None,
            oauth_url: None,
            encrypted_credential: Some(crypto.encrypt("Bearer caller-own-key")),
            encrypted_refresh_token: None,
            token_expires_at: None,
            scope: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[tokio::test]
    async fn the_owner_without_a_credential_runs_on_their_static_headers() {
        install_valid_encryption_key();
        let state = test_state();
        let c = connector_with_owner_key("basic");
        let owner = c.owner_id.unwrap();
        let crypto = SecretsCrypto::for_user(owner);
        let cfg = build_server_config(&state, &crypto, owner, &c, None)
            .await
            .unwrap()
            .expect("the owner's own static key is usable by the owner");
        assert_eq!(cfg.headers["Authorization"], "Basic b3duZXI6c2VjcmV0");
    }

    #[tokio::test]
    async fn a_non_owner_without_a_credential_never_gets_the_owners_static_headers() {
        install_valid_encryption_key();
        let state = test_state();
        let shared_user = Uuid::new_v4();
        let crypto = SecretsCrypto::for_user(shared_user);
        for auth_type in ["bearer", "basic"] {
            let c = connector_with_owner_key(auth_type);
            let result = build_server_config(&state, &crypto, shared_user, &c, None)
                .await
                .unwrap();
            assert_eq!(result.unwrap_err(), ConnectorUnusable::MissingCredential);
        }
    }

    #[tokio::test]
    async fn a_non_owner_with_their_own_credential_sends_only_theirs() {
        install_valid_encryption_key();
        let state = test_state();
        let shared_user = Uuid::new_v4();
        let crypto = SecretsCrypto::for_user(shared_user);
        let mut c = connector_with_owner_key("bearer");
        c.credential_header_name = Some("X-Api-Key".into());
        let conn = own_credential(&crypto, &c, shared_user);
        let cfg = build_server_config(&state, &crypto, shared_user, &c, Some(&conn))
            .await
            .unwrap()
            .expect("the caller's own credential is usable");
        assert_eq!(cfg.headers["X-Api-Key"], "Bearer caller-own-key");
        assert!(!cfg.headers.contains_key("Authorization"));
    }

    #[test]
    fn connector_unusable_reasons_are_all_distinguishable() {
        // The DoD for M1: missing-credential, disabled/never-configured, and
        // auth-required (decrypt/refresh failure) must be three distinct values,
        // not collapsed back into a single "unusable" bucket.
        assert_ne!(
            ConnectorUnusable::NotConfigured,
            ConnectorUnusable::MissingCredential
        );
        assert_ne!(
            ConnectorUnusable::MissingCredential,
            ConnectorUnusable::AuthRequired
        );
        assert_ne!(
            ConnectorUnusable::NotConfigured,
            ConnectorUnusable::AuthRequired
        );
    }
}
