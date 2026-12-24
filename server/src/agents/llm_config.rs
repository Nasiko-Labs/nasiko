use axum::{
    Json, Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, patch, post},
};
use chrono::{Duration, Utc};
use nasiko_llm_router::{
    GatewayConfig, GrantOutlook,
    auth::{DEFAULT_TTL_SECONDS, mint_agent_token, parse_algorithm},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Claims;
use crate::mcp::ApiResponse;
use crate::state::AppState;

/// The inbound SDK formats the LLM router can parse — used to validate `inbound_format`.
const SUPPORTED_INBOUND_FORMATS: [&str; 3] = ["openai", "anthropic", "gemini"];
const LOCAL_ROUTING_TOKEN_TTL_SECONDS: u64 = 10 * 60;

/// The `llm_configs` columns the resolver reads, assembled by Postgres into one JSON object.
const CONFIG_JSON: &str = "json_build_object(\
     'id', id, 'name', name, 'provider', provider, 'model', model, \
     'fallback_models', fallback_models, 'temperature', temperature, \
     'max_tokens', max_tokens, 'api_key_secret_name', api_key_secret_name, \
     'pinned', pinned, 'pinned_model', pinned_model, \
     'tier1_model', tier1_model, 'tier2_model', tier2_model, 'tier3_model', tier3_model, \
     'embedding_provider', embedding_provider, 'embedding_model', embedding_model, \
     'embedding_api_key_secret_name', embedding_api_key_secret_name, \
     'embedding_model_override', embedding_model_override, \
     'is_default', is_default)";

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/llm-config", patch(batch_update_llm_config))
        .route(
            "/{id}/llm-config",
            get(get_llm_config)
                .patch(update_llm_config)
                .delete(delete_llm_config),
        )
        .route(
            "/{id}/my-llm-config",
            get(get_my_llm_config)
                .put(set_my_llm_config)
                .delete(delete_my_llm_config),
        )
        .route(
            "/{id}/llm-token",
            post(issue_llm_token).delete(revoke_llm_tokens),
        )
        .route(
            "/{id}/mcp-token",
            post(issue_mcp_token).delete(revoke_mcp_token),
        )
}

/// Resolve the agent's owner, admitting the owner or a caller who `may_manage` it, for
/// llm-config read/write and the token revokes. `Err` is a ready-to-return response
/// (404 unknown / 403 neither).
///
/// A lookup failure is a 500, not a 404: a DB blip must not tell the caller
/// "no such agent" when the real answer is "couldn't check".
async fn agent_owner_or_reject(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    user_id: Uuid,
    may_manage: bool,
) -> Result<Uuid, axum::response::Response> {
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1 AND deleted_at IS NULL")
            .bind(agent_id)
            .fetch_optional(db)
            .await
            .map_err(|error| {
                tracing::error!(%error, %agent_id, "agent owner lookup failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "failed to resolve agent owner",
                )
                    .into_response()
            })?;
    match owner {
        None => Err((StatusCode::NOT_FOUND, "agent not found").into_response()),
        Some(o) if o != user_id && !may_manage => {
            Err((StatusCode::FORBIDDEN, "not the agent owner").into_response())
        }
        Some(o) => Ok(o),
    }
}

/// Owner-only, no manager override: rejects every non-owner outright,
/// including a superuser or workspace manager, whom [`agent_owner_or_reject`]
/// would let through. Credential-issuing endpoints (LLM routing token, on-demand MCP
/// gateway token) need this: a superuser can administer the agent but must
/// not be able to mint a credential that impersonates it.
async fn require_owner(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    user_id: Uuid,
) -> Result<(), axum::response::Response> {
    agent_owner_or_reject(db, agent_id, user_id, false).await?;
    Ok(())
}

#[derive(Serialize, ToSchema)]
pub(crate) struct LlmTokenResponse {
    token: String,
    expires_at: chrono::DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct LlmTokenEnvelope {
    data: LlmTokenResponse,
    status_code: u16,
    message: String,
}

/// Issue an agent identity token for a local SDK process. The caller must own the agent;
/// the signing secret never leaves the control plane.
///
/// Short-lived (10 minutes) for coding agents, whose credential helper re-mints it on
/// demand. An A2A agent the CLI discovered (`discovered_on` set) reads its key once from its
/// environment at startup, so it gets the lifetime a deployed agent's key has
/// ([`DEFAULT_TTL_SECONDS`], one year).
#[utoipa::path(
    post,
    path = "/api/agents/{id}/llm-token",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "LLM routing token", body = LlmTokenEnvelope),
        (status = 403, description = "Caller is not the agent owner"),
        (status = 404, description = "No such agent"),
        (status = 503, description = "LLM router authentication is not configured"),
    ),
)]
pub(crate) async fn issue_llm_token(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if let Err(resp) = require_owner(&state.db, agent_id, user_id).await {
        return resp;
    }

    let cfg = GatewayConfig::from_env();
    if cfg.agent_jwt_secret.is_empty() {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "AGENT_JWT_SECRET is not configured",
        )
            .into_response();
    }
    let ttl_seconds = match is_discovered_agent(&state.db, agent_id).await {
        Ok(true) => DEFAULT_TTL_SECONDS,
        Ok(false) => LOCAL_ROUTING_TOKEN_TTL_SECONDS,
        Err(resp) => return resp,
    };
    let token = match mint_agent_token(
        &agent_id.to_string(),
        &user_id.to_string(),
        &cfg.agent_jwt_secret,
        ttl_seconds,
        parse_algorithm(&cfg.agent_jwt_algorithm),
    ) {
        Ok(token) => token,
        Err(error) => {
            tracing::error!(%error, %agent_id, "failed to mint local LLM routing token");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to issue LLM routing token",
            )
                .into_response();
        }
    };
    let expires_at = Utc::now() + Duration::seconds(ttl_seconds as i64);
    (
        [(header::CACHE_CONTROL, "no-store")],
        ApiResponse::ok(
            json!(LlmTokenResponse { token, expires_at }),
            "LLM routing token issued successfully",
        ),
    )
        .into_response()
}

#[derive(Serialize, ToSchema)]
pub(crate) struct McpTokenResponse {
    /// The plaintext gateway credential, returned exactly once — store it,
    /// the control plane keeps only its hash.
    token: String,
    /// The platform's configured public gateway URL, or `null` when unset.
    gateway_url: Option<String>,
    /// `{gateway_url}/s/{token}` — the credential-bearing URL form for MCP
    /// clients that accept only a `url`, or `null` when `gateway_url` is
    /// unset. This URL is itself a secret: handle it exactly like `token`.
    connect_url: Option<String>,
}

#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct McpTokenEnvelope {
    data: McpTokenResponse,
    status_code: u16,
    message: String,
}

/// Mint (rotate) a local process's MCP gateway credential.
///
/// The same credential a deployed container receives as `MCP_GATEWAY_TOKEN`
/// at deploy time (`mcp::wiring::inject_agent_gateway_token`), minted here on
/// demand for a local coding agent (Claude Code / Codex / OpenCode, bound via
/// `nasiko connect`) or an A2A agent the CLI discovered on the user's machine
/// (`discovered_on` set), neither of which is ever deployed and so never
/// receives one automatically. Owner-only, and restricted to those rows
/// (`coding_agent_integration_id` set): minting for a deployed agent would
/// leave its running container(s) holding a token the row stops recognizing
/// once the rotation grace window lapses, with no way to hand them the new
/// one short of a redeploy. Rotation keeps that same grace window
/// (`nasiko_mcp_gateway::agent_tokens::ROTATION_GRACE_SECS`): the previous
/// token keeps authenticating for a while after a re-mint, so POST alone does
/// not immediately cut off a leaked credential — use `DELETE` for that.
#[utoipa::path(
    post,
    path = "/api/agents/{id}/mcp-token",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "MCP gateway credential (plaintext, shown once)", body = McpTokenEnvelope),
        (status = 403, description = "Caller is not the agent owner"),
        (status = 404, description = "No such agent"),
        (status = 409, description = "Neither a CLI-bound coding-agent row nor a discovered A2A agent — a deployed agent's credential rotates on redeploy instead"),
    ),
)]
pub(crate) async fn issue_mcp_token(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if let Err(resp) = require_owner(&state.db, agent_id, user_id).await {
        return resp;
    }

    let local = match is_coding_agent(&state.db, agent_id).await {
        Ok(true) => true,
        Ok(false) => match is_discovered_agent(&state.db, agent_id).await {
            Ok(discovered) => discovered,
            Err(resp) => return resp,
        },
        Err(resp) => return resp,
    };
    if !local {
        return (
            StatusCode::CONFLICT,
            "not a local coding agent or a discovered A2A agent: a deployed agent's credential rotates on redeploy",
        )
            .into_response();
    }

    let token = match nasiko_mcp_gateway::agent_tokens::mint(&state.db, agent_id).await {
        Ok(token) => token,
        Err(error) => {
            tracing::error!(%error, %agent_id, "failed to mint MCP gateway token");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to issue MCP gateway token",
            )
                .into_response();
        }
    };
    let gateway_url = state
        .config
        .mcp_gateway_public_url
        .as_deref()
        .map(|url| url.trim_end_matches('/').to_string());
    let connect_url = gateway_url
        .as_deref()
        .map(|url| nasiko_mcp_gateway::injector::connect_url(url, &token));
    (
        [(header::CACHE_CONTROL, "no-store")],
        ApiResponse::ok(
            json!(McpTokenResponse {
                token,
                gateway_url,
                connect_url,
            }),
            "MCP gateway token issued successfully",
        ),
    )
        .into_response()
}

/// `Ok(true)`/`Ok(false)` for whether the (already ownership-checked) agent
/// is a CLI-bound coding-agent row; `Err` is a ready-to-return 500 on a
/// lookup failure. Deliberately keyed on `coding_agent_integration_id IS NOT
/// NULL` — the same column `oss/llm-router/src/resolver/mod.rs` and the MCP
/// gateway's own rule 3b (`oss/server/src/mcp/handlers/gateway.rs`) read —
/// never agent metadata or name, so all three agree on which rows this
/// policy covers.
async fn is_coding_agent(
    db: &sqlx::PgPool,
    agent_id: Uuid,
) -> Result<bool, axum::response::Response> {
    sqlx::query_scalar::<_, bool>(
        "SELECT coding_agent_integration_id IS NOT NULL FROM agents WHERE id = $1",
    )
    .bind(agent_id)
    .fetch_one(db)
    .await
    .map_err(|error| {
        tracing::error!(%error, %agent_id, "coding-agent lookup failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "failed to check agent type",
        )
            .into_response()
    })
}

/// Whether the (already ownership-checked) agent is one the CLI discovered running on a
/// user's machine; `Err` is a ready-to-return 500 on a lookup failure.
async fn is_discovered_agent(
    db: &sqlx::PgPool,
    agent_id: Uuid,
) -> Result<bool, axum::response::Response> {
    sqlx::query_scalar::<_, bool>("SELECT discovered_on IS NOT NULL FROM agents WHERE id = $1")
        .bind(agent_id)
        .fetch_one(db)
        .await
        .map_err(|error| {
            tracing::error!(%error, %agent_id, "discovered-agent lookup failed");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to check agent type",
            )
                .into_response()
        })
}

/// Revoke the agent's MCP gateway credential.
///
/// Kills every gateway credential of the agent — the live one and any
/// grace-window predecessor (`nasiko_mcp_gateway::agent_tokens::revoke`) —
/// immediately, with none of POST's rotation grace. A superuser may call this
/// on any agent: revoking grants nothing, so unlike minting it cannot
/// impersonate the agent. Idempotent: revoking an agent with no live
/// credential still answers 204. For a deployed agent this leaves it 401ing
/// at `/api/mcp` until its next redeploy re-mints a credential — the
/// documented recovery.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}/mcp-token",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 204, description = "Credential revoked"),
        (status = 403, description = "Caller is neither the agent owner nor a superuser"),
        (status = 404, description = "No such agent"),
    ),
)]
pub(crate) async fn revoke_mcp_token(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if let Err(resp) = agent_owner_or_reject(
        &state.db,
        agent_id,
        user_id,
        crate::acl::can_manage_agent(&state, &claims, agent_id).await,
    )
    .await
    {
        return resp;
    }

    match nasiko_mcp_gateway::agent_tokens::revoke(&state.db, agent_id).await {
        Ok(()) => {
            crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.mcp_token.revoke")
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::error!(%error, %agent_id, "failed to revoke MCP gateway token");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to revoke MCP gateway token",
            )
                .into_response()
        }
    }
}

/// Revoke every LLM routing token issued for the agent so far. `nasiko disconnect <coding-agent>`
/// calls this so a session still holding a cached token stops spending through the router at
/// once instead of when its token expires: the router refuses agent tokens issued before
/// `agents.llm_tokens_revoked_at`. Tokens issued afterwards work, so reconnecting needs nothing
/// more. Owner or superuser, like the MCP-token DELETE; idempotent. The time comes from this
/// process's clock, the clock that stamps a token's `iat`, not the database's. For a deployed
/// agent this also refuses its deploy-time token until its next redeploy re-mints one.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}/llm-token",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 204, description = "LLM routing tokens revoked"),
        (status = 403, description = "Caller is neither the agent owner nor a superuser"),
        (status = 404, description = "No such agent"),
    ),
)]
pub(crate) async fn revoke_llm_tokens(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if let Err(resp) = agent_owner_or_reject(
        &state.db,
        agent_id,
        user_id,
        crate::acl::can_manage_agent(&state, &claims, agent_id).await,
    )
    .await
    {
        return resp;
    }

    let revoked = sqlx::query(
        "UPDATE agents SET llm_tokens_revoked_at = $2 WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .bind(Utc::now())
    .execute(&state.db)
    .await;
    match revoked {
        Ok(_) => {
            crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.llm_token.revoke")
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(error) => {
            tracing::error!(%error, %agent_id, "failed to revoke LLM routing tokens");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to revoke LLM routing tokens",
            )
                .into_response()
        }
    }
}

/// Resolve the config an agent routes through: attached (`agents.llm_config_id`) → the owner's
/// default (`llm_configs.is_default`) → none. Mirrors `nasiko_llm_router`'s resolver so the API
/// shows exactly what the router will use. Returns the config JSON and its source label.
async fn resolve_agent_config(
    db: &sqlx::PgPool,
    attached: Option<Uuid>,
    owner: Uuid,
) -> (Option<Value>, &'static str) {
    if let Some(cid) = attached {
        let cfg: Option<Value> = sqlx::query_scalar::<_, Value>(&format!(
            "SELECT {CONFIG_JSON} FROM llm_configs WHERE id = $1 AND deleted_at IS NULL"
        ))
        .bind(cid)
        .fetch_optional(db)
        .await
        .ok()
        .flatten();
        if let Some(cfg) = cfg {
            return (Some(cfg), "attached");
        }
    }
    let default: Option<Value> = sqlx::query_scalar::<_, Value>(&format!(
        "SELECT {CONFIG_JSON} FROM llm_configs \
         WHERE created_by = $1 AND is_default AND deleted_at IS NULL"
    ))
    .bind(owner)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();
    match default {
        Some(cfg) => (Some(cfg), "owner-default"),
        None => (None, "none"),
    }
}

/// What the router will use for an agent: a config, or a key grant that replaces every config.
struct AgentRouting {
    config: Option<Value>,
    source: &'static str,
    /// `{provider, model}` of the grant that covers the agent, if one does.
    granted: Option<Value>,
}

impl AgentRouting {
    /// Adds `granted` to a response body only when there is one, so a body with no grant is
    /// exactly what it was before grants existed.
    fn add_granted(&self, body: &mut Value) {
        if let Some(granted) = &self.granted {
            body["granted"] = granted.clone();
        }
    }
}

/// What the key-grant seam says about the agent, which the router asks first too: the grant's
/// `{provider, model}` when one covers the agent, `None` when none does. A grant that refuses
/// the agent is the answer: the router will refuse every call, so this is a `403` in the
/// server's own error shape. For a coding agent the billed person is its owner.
async fn granted_key_for(
    state: &AppState,
    agent_id: Uuid,
    owner: Uuid,
) -> Result<Option<Value>, axum::response::Response> {
    match state.key_grants.outlook_for(agent_id, owner, None).await {
        Ok(GrantOutlook::Granted(grant)) => Ok(Some(
            json!({"provider": grant.provider, "model": grant.model}),
        )),
        Ok(GrantOutlook::Refused(refusal)) => Err((
            StatusCode::FORBIDDEN,
            Json(json!({"error": refusal.message, "code": refusal.code, "on": refusal.on})),
        )
            .into_response()),
        Ok(GrantOutlook::NotGranted) => Ok(None),
        Err(error) => Err(error.into_response()),
    }
}

/// [`resolve_agent_config`] behind a grant from [`granted_key_for`]: a grant that covers the
/// agent runs instead of any config, so the config is reported as not in use.
async fn routing_behind(
    db: &sqlx::PgPool,
    granted: Option<Value>,
    attached: Option<Uuid>,
    owner: Uuid,
) -> AgentRouting {
    if granted.is_some() {
        return AgentRouting {
            config: None,
            source: "none",
            granted,
        };
    }
    let (config, source) = resolve_agent_config(db, attached, owner).await;
    AgentRouting {
        config,
        source,
        granted: None,
    }
}

// ─── GET /{id}/llm-config ─────────────────────────────────────────────────────

/// Response envelope for `GET /{id}/llm-config` — documents the shape of the
/// ad hoc `serde_json::json!` object the handler returns.
#[derive(Serialize, ToSchema)]
pub(crate) struct LlmConfigResponse {
    agent_id: Uuid,
    /// Which config is attached; `null` ⇒ owner default / none.
    llm_config_id: Option<Uuid>,
    /// The resolved config the router will actually use, or `null`.
    llm_config: Option<Value>,
    /// `"attached"` | `"owner-default"` | `"none"`.
    source: String,
    inbound_format: String,
    /// Agent-level model pin, overriding the config's own `pinned_model`, or `null`.
    pinned_model: Option<String>,
}

/// `crate::mcp::ApiResponse` envelope around [`LlmConfigResponse`].
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct LlmConfigEnvelope {
    data: LlmConfigResponse,
    status_code: u16,
    message: String,
}

/// The agent's **resolved** routing config (attached → owner default →
/// none), which config is attached, its source, and the inbound format. Owner-or-superuser only.
#[utoipa::path(
    get,
    path = "/api/agents/{id}/llm-config",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    responses(
        (status = 200, description = "Resolved LLM routing config", body = LlmConfigEnvelope),
        (status = 403, description = "Caller is not the agent owner"),
        (status = 404, description = "No such agent"),
    ),
)]
pub(crate) async fn get_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let owner = match agent_owner_or_reject(
        &state.db,
        agent_id,
        user_id,
        crate::acl::can_manage_agent(&state, &claims, agent_id).await,
    )
    .await
    {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };

    let row: Option<(Option<Uuid>, String, Option<String>)> = sqlx::query_as(
        "SELECT llm_config_id, inbound_format, pinned_model FROM agents WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();

    let Some((attached, inbound_format, agent_pin)) = row else {
        return (StatusCode::NOT_FOUND, "agent not found").into_response();
    };
    let granted = match granted_key_for(&state, agent_id, owner).await {
        Ok(granted) => granted,
        Err(response) => return response,
    };
    let routing = routing_behind(&state.db, granted, attached, owner).await;
    let mut body = json!({
        "agent_id": agent_id,
        "llm_config_id": attached,
        "llm_config": routing.config,
        "source": routing.source,
        "inbound_format": inbound_format,
        "pinned_model": agent_pin,
    });
    routing.add_granted(&mut body);
    ApiResponse::ok(body, "Agent LLM config retrieved successfully").into_response()
}

// ─── PATCH /{id}/llm-config ───────────────────────────────────────────────────

/// Deserialize any *present* value (including `null`) into `Some`, so an absent field stays
/// `None`. This is what makes the double-option below distinguish "field omitted" from
/// "field set to null" — plain `#[serde(default)]` collapses both to `None`.
fn deserialize_present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: serde::Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// Attach/detach a reusable LLM config to an agent, and optionally change the inbound format.
/// A config can only be attached if it belongs to the agent owner (per-user ownership keeps the
/// referenced secret in the owner's store). Owner-only (or superuser).
#[derive(Debug, Deserialize, ToSchema)]
pub struct AttachLlmConfigRequest {
    /// Double-option distinguishes the three cases: absent ⇒ leave unchanged; `null` ⇒ detach
    /// (fall back to the owner's default); a UUID ⇒ attach that config.
    #[serde(default, deserialize_with = "deserialize_present")]
    #[schema(value_type = Option<Uuid>)]
    pub llm_config_id: Option<Option<Uuid>>,
    /// Optionally change which SDK the agent's code speaks (drives deploy injection).
    #[serde(default)]
    pub inbound_format: Option<String>,
    /// Agent-level model pin. Overrides the config's `pinned_model`. Double-option:
    /// absent ⇒ leave unchanged; `null` ⇒ clear pin; string ⇒ set pin.
    #[serde(default, deserialize_with = "deserialize_present")]
    pub pinned_model: Option<Option<String>>,
}

/// Response envelope for `PATCH /{id}/llm-config` — documents the shape of
/// the ad hoc `serde_json::json!` object the handler returns.
#[derive(Serialize, ToSchema)]
pub(crate) struct LlmConfigUpdateResponse {
    agent_id: Uuid,
    llm_config_id: Option<Uuid>,
    llm_config: Option<Value>,
    source: String,
    /// Agent-level model pin after applying this update, or `null`.
    pinned_model: Option<String>,
}

/// `crate::mcp::ApiResponse` envelope around [`LlmConfigUpdateResponse`].
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct LlmConfigUpdateEnvelope {
    data: LlmConfigUpdateResponse,
    status_code: u16,
    message: String,
}

/// Attach/detach a reusable LLM config to an agent, and optionally change the
/// inbound SDK format. A config can only be attached if it belongs to the
/// agent owner. Owner-or-superuser only.
#[utoipa::path(
    patch,
    path = "/api/agents/{id}/llm-config",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    request_body = AttachLlmConfigRequest,
    responses(
        (status = 200, description = "Updated, with the freshly resolved config", body = LlmConfigUpdateEnvelope),
        (status = 400, description = "Config not found/not owned, or unsupported inbound_format"),
        (status = 403, description = "Caller is not the agent owner"),
        (status = 404, description = "No such agent"),
    ),
)]
pub(crate) async fn update_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
    Json(req): Json<AttachLlmConfigRequest>,
) -> impl IntoResponse {
    let response = apply_llm_config_update(&state, claims, agent_id, req).await;
    state.agent_llm_config_changed(agent_id);
    response
}

async fn apply_llm_config_update(
    state: &AppState,
    claims: Claims,
    agent_id: Uuid,
    req: AttachLlmConfigRequest,
) -> axum::response::Response {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    // Owner-only mutation (superuser may override). Read access is NOT enough to change routing.
    let owner = match agent_owner_or_reject(
        &state.db,
        agent_id,
        user_id,
        crate::acl::can_manage_agent(state, &claims, agent_id).await,
    )
    .await
    {
        Ok(owner) => owner,
        Err(resp) => return resp,
    };

    // Asked before any write: a grant that refuses (or a seam that cannot answer) must leave the
    // agent exactly as it was, not answer 403 or 500 over a change that was already committed.
    let granted = match granted_key_for(state, agent_id, owner).await {
        Ok(granted) => granted,
        Err(response) => return response,
    };

    // Attach / detach. A config must be owned by the AGENT owner (not the caller) so its secret
    // resolves from the same store the router reads.
    match req.llm_config_id {
        Some(Some(config_id)) => {
            let ok: bool = sqlx::query_scalar::<_, bool>(
                "SELECT EXISTS(SELECT 1 FROM llm_configs \
                 WHERE id = $1 AND created_by = $2 AND deleted_at IS NULL)",
            )
            .bind(config_id)
            .bind(owner)
            .fetch_one(&state.db)
            .await
            .unwrap_or(false);
            if !ok {
                return (
                    StatusCode::BAD_REQUEST,
                    "llm config not found or not owned by the agent owner",
                )
                    .into_response();
            }
            // Config change clears the agent-level pin (it was set in the old config's context).
            if let Err(e) = sqlx::query(
                "UPDATE agents SET llm_config_id = $2, pinned_model = NULL, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(config_id)
            .execute(&state.db)
            .await
            {
                return db_error("attach", e);
            }
        }
        Some(None) => {
            // Detach clears the agent-level pin too.
            if let Err(e) = sqlx::query(
                "UPDATE agents SET llm_config_id = NULL, pinned_model = NULL, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .execute(&state.db)
            .await
            {
                return db_error("detach", e);
            }
        }
        None => {}
    }

    // Agent-level pin: absent ⇒ leave unchanged; null ⇒ clear; string ⇒ set.
    // Only applied when the config was NOT just changed (config change already clears it).
    if req.llm_config_id.is_none() {
        match &req.pinned_model {
            Some(Some(model)) => {
                if model.trim().is_empty() {
                    return (StatusCode::BAD_REQUEST, "pinned_model must not be empty")
                        .into_response();
                }
                if let Err(e) = sqlx::query(
                    "UPDATE agents SET pinned_model = $2, updated_at = now() WHERE id = $1",
                )
                .bind(agent_id)
                .bind(model)
                .execute(&state.db)
                .await
                {
                    return db_error("set pinned_model", e);
                }
            }
            Some(None) => {
                if let Err(e) = sqlx::query(
                    "UPDATE agents SET pinned_model = NULL, updated_at = now() WHERE id = $1",
                )
                .bind(agent_id)
                .execute(&state.db)
                .await
                {
                    return db_error("clear pinned_model", e);
                }
            }
            None => {}
        }
    }

    if let Some(fmt) = req.inbound_format.as_deref() {
        if !SUPPORTED_INBOUND_FORMATS.contains(&fmt) {
            return (
                StatusCode::BAD_REQUEST,
                format!(
                    "unsupported inbound_format '{fmt}' (expected one of: {})",
                    SUPPORTED_INBOUND_FORMATS.join(", ")
                ),
            )
                .into_response();
        }
        if let Err(e) =
            sqlx::query("UPDATE agents SET inbound_format = $2, updated_at = now() WHERE id = $1")
                .bind(agent_id)
                .bind(fmt)
                .execute(&state.db)
                .await
        {
            return db_error("set inbound_format", e);
        }
    }

    crate::acl::audit_change(
        state,
        &claims,
        crate::resource_audit::ResourceKind::Agent,
        agent_id,
        Some(owner),
        "agent.llm_config.update",
    )
    .await;

    // Return the freshly resolved config so the caller sees the effect immediately.
    let row: Option<(Option<Uuid>, Option<String>)> =
        sqlx::query_as("SELECT llm_config_id, pinned_model FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
    let (attached, agent_pin) = row.unwrap_or((None, None));
    let routing = routing_behind(&state.db, granted, attached, owner).await;
    let mut body = json!({
        "agent_id": agent_id,
        "llm_config_id": attached,
        "llm_config": routing.config,
        "source": routing.source,
        "pinned_model": agent_pin,
    });
    routing.add_granted(&mut body);
    ApiResponse::ok(body, "Agent LLM config updated successfully").into_response()
}

// ─── PATCH /llm-config (several agents) ───────────────────────────────────────

/// Most agents one batch may name.
const BATCH_MAX_AGENTS: usize = 200;

/// One config for several agents, or none for all of them.
#[derive(Debug, Deserialize, ToSchema)]
pub struct BatchAttachLlmConfigRequest {
    /// The agents to change: 1 to 200, each the caller's own or one they may use.
    pub agent_ids: Vec<Uuid>,
    /// One of the caller's configs, or `null` to clear: an agent of theirs then follows their
    /// default, and their choice for a shared agent is dropped.
    /// Required: an omitted field must never read as "clear".
    #[serde(default, deserialize_with = "deserialize_present")]
    #[schema(value_type = Option<Uuid>)]
    pub llm_config_id: Option<Option<Uuid>>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct BatchLlmConfigUpdateResponse {
    /// Every agent changed, deduplicated.
    agent_ids: Vec<Uuid>,
    /// Those of `agent_ids` the caller does not own: the change is their own choice for each.
    shared_agent_ids: Vec<Uuid>,
    llm_config_id: Option<Uuid>,
}

/// `crate::mcp::ApiResponse` envelope around [`BatchLlmConfigUpdateResponse`].
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct BatchLlmConfigUpdateEnvelope {
    data: BatchLlmConfigUpdateResponse,
    status_code: u16,
    message: String,
}

/// How a batch ended inside its transaction.
enum BatchWrite {
    Done,
    /// The config is not a live config of the caller.
    NoSuchConfig,
    /// An agent was deleted or changed owner after it was checked; nothing was written.
    AgentsMoved,
}

/// The named agents split by what the change means for each.
struct BatchTargets {
    /// The caller's own: the config is attached to the agent.
    owned: Vec<Uuid>,
    /// Someone else's that the caller may use: the config is the caller's choice for it.
    shared: Vec<Uuid>,
}

/// Give several agents one of the caller's configs in one write: every agent changes or none
/// does. An agent the caller owns gets the config attached, as `PATCH /{id}/llm-config` does
/// (its model pin is cleared); an agent someone shared with them gets it as the caller's own
/// choice, as `PUT /{id}/my-llm-config` does. `null` detaches the first and drops the second.
/// Ownership decides which, for a superuser too: another owner's agent takes the superuser's
/// own choice here, and its own config through the single-agent route.
#[utoipa::path(
    patch,
    path = "/api/agents/llm-config",
    tag = "agents",
    request_body = BatchAttachLlmConfigRequest,
    responses(
        (status = 200, description = "Every named agent updated", body = BatchLlmConfigUpdateEnvelope),
        (status = 400, description = "No agents, too many, `llm_config_id` omitted, or a config that is not a live config of the caller"),
        (status = 404, description = "An agent does not exist, or the caller may not use it"),
        (status = 409, description = "An agent was deleted or changed owner meanwhile; nothing changed"),
    ),
)]
pub(crate) async fn batch_update_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Json(req): Json<BatchAttachLlmConfigRequest>,
) -> axum::response::Response {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    let Some(config_id) = req.llm_config_id else {
        return (
            StatusCode::BAD_REQUEST,
            "llm_config_id is required: a config id, or null to clear",
        )
            .into_response();
    };
    let mut agent_ids = req.agent_ids;
    agent_ids.sort_unstable();
    agent_ids.dedup();
    if agent_ids.is_empty() || agent_ids.len() > BATCH_MAX_AGENTS {
        return (
            StatusCode::BAD_REQUEST,
            format!("agent_ids must name 1 to {BATCH_MAX_AGENTS} agents"),
        )
            .into_response();
    }
    let targets = match batch_targets(&state, &claims, user_id, &agent_ids).await {
        Ok(targets) => targets,
        Err(resp) => return resp,
    };
    match write_batch(&state.db, user_id, &targets, config_id).await {
        Ok(BatchWrite::Done) => {}
        Ok(BatchWrite::NoSuchConfig) => {
            return (StatusCode::BAD_REQUEST, "llm config not found").into_response();
        }
        Ok(BatchWrite::AgentsMoved) => {
            return (
                StatusCode::CONFLICT,
                "an agent was deleted or changed owner meanwhile; nothing changed",
            )
                .into_response();
        }
        Err(e) => return db_error("batch update", e),
    }
    // A caller's choice for a shared agent is read per call, like the single route's: only an
    // agent's own config is cached.
    for agent_id in &targets.owned {
        state.agent_llm_config_changed(*agent_id);
    }
    ApiResponse::ok(
        json!({
            "agent_ids": agent_ids,
            "shared_agent_ids": targets.shared,
            "llm_config_id": config_id,
        }),
        "Agent LLM configs updated successfully",
    )
    .into_response()
}

/// Split the named agents into the caller's own and the ones shared with them. `Err` is a
/// ready-to-return 404 when one does not exist or is not theirs to use, as the single routes
/// answer, decided before any write.
async fn batch_targets(
    state: &AppState,
    claims: &Claims,
    user_id: Uuid,
    agent_ids: &[Uuid],
) -> Result<BatchTargets, axum::response::Response> {
    let not_found = || (StatusCode::NOT_FOUND, "agent not found").into_response();
    let owners: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT id, owner_id FROM agents WHERE id = ANY($1) AND deleted_at IS NULL")
            .bind(agent_ids)
            .fetch_all(&state.db)
            .await
            .map_err(|e| db_error("batch owner lookup", e))?;
    if owners.len() != agent_ids.len() {
        return Err(not_found());
    }
    let (owned, shared): (Vec<_>, Vec<_>) =
        owners.into_iter().partition(|(_, owner)| *owner == user_id);
    let owned: Vec<Uuid> = owned.into_iter().map(|(id, _)| id).collect();
    let shared: Vec<Uuid> = shared.into_iter().map(|(id, _)| id).collect();
    if !shared.is_empty() {
        // One read for the whole list, by the running edition's access rule.
        let identity: nasiko_auth::Identity = claims.clone().into();
        let usable = state.auth.accessible_agents(&identity, &shared).await;
        if usable.len() != shared.len() {
            return Err(not_found());
        }
    }
    Ok(BatchTargets { owned, shared })
}

/// The batch's writes in one transaction. Each statement re-checks what [`batch_targets`] read
/// (the agent is live, and still the caller's or still someone else's), so an agent deleted or
/// transferred since then ends the batch with nothing written; the config is held against a
/// concurrent delete until the commit.
async fn write_batch(
    db: &sqlx::PgPool,
    user_id: Uuid,
    targets: &BatchTargets,
    config_id: Option<Uuid>,
) -> Result<BatchWrite, sqlx::Error> {
    let mut tx = db.begin().await?;
    if let Some(config_id) = config_id {
        let live: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM llm_configs \
             WHERE id = $1 AND created_by = $2 AND deleted_at IS NULL FOR SHARE",
        )
        .bind(config_id)
        .bind(user_id)
        .fetch_optional(&mut *tx)
        .await?;
        if live.is_none() {
            return Ok(BatchWrite::NoSuchConfig);
        }
    }
    // A config change clears the agent's pin: it was set in the old config's context.
    let attached = sqlx::query(
        "UPDATE agents SET llm_config_id = $2, pinned_model = NULL, updated_at = now() \
         WHERE id = ANY($1) AND owner_id = $3 AND deleted_at IS NULL",
    )
    .bind(&targets.owned)
    .bind(config_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if attached != targets.owned.len() as u64 {
        return Ok(BatchWrite::AgentsMoved);
    }
    match config_id {
        Some(config_id) => {
            let chosen = sqlx::query(
                "INSERT INTO agent_user_llm_configs (user_id, agent_id, llm_config_id) \
                 SELECT $1, id, $3 FROM agents \
                 WHERE id = ANY($2) AND owner_id <> $1 AND deleted_at IS NULL \
                 ON CONFLICT (user_id, agent_id) \
                 DO UPDATE SET llm_config_id = EXCLUDED.llm_config_id, updated_at = now()",
            )
            .bind(user_id)
            .bind(&targets.shared)
            .bind(config_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if chosen != targets.shared.len() as u64 {
                return Ok(BatchWrite::AgentsMoved);
            }
        }
        // Succeeds when nothing was set, as the single route's DELETE does.
        None => {
            sqlx::query(
                "DELETE FROM agent_user_llm_configs WHERE user_id = $1 AND agent_id = ANY($2)",
            )
            .bind(user_id)
            .bind(&targets.shared)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    Ok(BatchWrite::Done)
}

// ─── DELETE /{id}/llm-config ──────────────────────────────────────────────────

/// Detach the config and clear the agent-level pin in one call. Owner-or-superuser only.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}/llm-config",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    responses(
        (status = 200, description = "Config detached and pin cleared", body = crate::openapi::EmptyEnvelope),
        (status = 403, description = "Caller is not the agent owner"),
        (status = 404, description = "No such agent"),
    ),
)]
pub(crate) async fn delete_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };
    if let Err(resp) = agent_owner_or_reject(
        &state.db,
        agent_id,
        user_id,
        crate::acl::can_manage_agent(&state, &claims, agent_id).await,
    )
    .await
    {
        return resp;
    }
    if let Err(e) = sqlx::query(
        "UPDATE agents SET llm_config_id = NULL, pinned_model = NULL, updated_at = now() \
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .execute(&state.db)
    .await
    {
        return db_error("delete", e);
    }
    state.agent_llm_config_changed(agent_id);
    crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.llm_config.delete").await;
    ApiResponse::ok(json!(null), "Agent LLM config removed successfully").into_response()
}

// ─── GET / PUT / DELETE /{id}/my-llm-config ───────────────────────────────────

const OWNER_SETS_MODEL_ON_AGENT: &str =
    "you own this agent: set its model with PATCH /api/agents/{id}/llm-config";

/// The caller's own config choice for an agent they use but do not own.
#[derive(Serialize, ToSchema)]
pub(crate) struct MyLlmConfigResponse {
    agent_id: Uuid,
    /// The config the caller chose; `null` when unset or when the chosen config was deleted.
    llm_config_id: Option<Uuid>,
    llm_config: Option<Value>,
}

/// `crate::mcp::ApiResponse` envelope around [`MyLlmConfigResponse`].
#[derive(Serialize, ToSchema)]
pub(crate) struct MyLlmConfigEnvelope {
    data: MyLlmConfigResponse,
    status_code: u16,
    message: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct SetMyLlmConfigRequest {
    /// One of the caller's own configs.
    llm_config_id: Uuid,
}

/// The caller of a `my-llm-config` route: someone who may use the agent but does not own it. `Err` is a
/// ready-to-return 404 (no such agent, or not theirs to use) or 400 (an owner sets the model on the agent
/// itself), decided before any write.
async fn shared_agent_caller(
    state: &AppState,
    claims: &Claims,
    agent_id: Uuid,
) -> Result<Uuid, axum::response::Response> {
    let user_id = claims.user_uuid().map_err(IntoResponse::into_response)?;
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1 AND deleted_at IS NULL")
            .bind(agent_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| db_error("check access for", e))?;
    // A superuser passes `can_access_agent` for any id, so the lookup above is what rules out a deleted agent.
    let owner = match owner {
        Some(owner) if crate::acl::can_access_agent(state, claims, agent_id).await => owner,
        _ => return Err((StatusCode::NOT_FOUND, "agent not found").into_response()),
    };
    if owner == user_id {
        return Err((StatusCode::BAD_REQUEST, OWNER_SETS_MODEL_ON_AGENT).into_response());
    }
    Ok(user_id)
}

/// The caller's choice for `agent_id` as the response. A choice whose config was soft-deleted reads as
/// unset, as it does for the router.
async fn my_llm_config_response(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    user_id: Uuid,
    message: &'static str,
) -> axum::response::Response {
    let chosen: Result<Option<(Uuid, Value)>, _> = sqlx::query_as(&format!(
        "SELECT id, {CONFIG_JSON} FROM llm_configs \
         WHERE created_by = $1 AND deleted_at IS NULL AND id = \
             (SELECT llm_config_id FROM agent_user_llm_configs WHERE user_id = $1 AND agent_id = $2)"
    ))
    .bind(user_id)
    .bind(agent_id)
    .fetch_optional(db)
    .await;
    match chosen {
        Ok(chosen) => {
            let (llm_config_id, llm_config) = chosen.unzip();
            ApiResponse::ok(
                json!({
                    "agent_id": agent_id,
                    "llm_config_id": llm_config_id,
                    "llm_config": llm_config,
                }),
                message,
            )
            .into_response()
        }
        Err(e) => db_error("read my", e),
    }
}

/// The config the caller chose for this agent, used for the caller's own calls through it. Anyone who may
/// use the agent and does not own it.
#[utoipa::path(
    get,
    path = "/api/agents/{id}/my-llm-config",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "The caller's chosen config, or nulls when unset", body = MyLlmConfigEnvelope),
        (status = 400, description = "The caller owns the agent"),
        (status = 404, description = "No such agent, or the caller may not use it"),
    ),
)]
pub(crate) async fn get_my_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match shared_agent_caller(&state, &claims, agent_id).await {
        Ok(user_id) => user_id,
        Err(resp) => return resp,
    };
    my_llm_config_response(
        &state.db,
        agent_id,
        user_id,
        "Your LLM config for this agent retrieved successfully",
    )
    .await
}

/// Choose one of the caller's own configs for this agent: the caller's calls through it then run on that
/// config and the caller's key. Replaces an earlier choice.
#[utoipa::path(
    put,
    path = "/api/agents/{id}/my-llm-config",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    request_body = SetMyLlmConfigRequest,
    responses(
        (status = 200, description = "Chosen", body = MyLlmConfigEnvelope),
        (status = 400, description = "The caller owns the agent"),
        (status = 404, description = "No such agent, the caller may not use it, or the config is not a live config of the caller"),
    ),
)]
pub(crate) async fn set_my_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
    Json(req): Json<SetMyLlmConfigRequest>,
) -> impl IntoResponse {
    let user_id = match shared_agent_caller(&state, &claims, agent_id).await {
        Ok(user_id) => user_id,
        Err(resp) => return resp,
    };
    // One statement, so the config is checked and written together: a config the caller does not own would
    // fail to decrypt its key for them, and a deleted one is not a choice.
    match sqlx::query(
        "INSERT INTO agent_user_llm_configs (user_id, agent_id, llm_config_id) \
         SELECT $1, $2, id FROM llm_configs \
         WHERE id = $3 AND created_by = $1 AND deleted_at IS NULL \
         ON CONFLICT (user_id, agent_id) \
         DO UPDATE SET llm_config_id = EXCLUDED.llm_config_id, updated_at = now()",
    )
    .bind(user_id)
    .bind(agent_id)
    .bind(req.llm_config_id)
    .execute(&state.db)
    .await
    {
        Ok(done) if done.rows_affected() == 0 => {
            return (StatusCode::NOT_FOUND, "llm config not found").into_response();
        }
        Ok(_) => {}
        Err(e) => return db_error("set my", e),
    }
    my_llm_config_response(
        &state.db,
        agent_id,
        user_id,
        "Your LLM config for this agent updated successfully",
    )
    .await
}

/// Drop the caller's choice for this agent. Succeeds when nothing was set.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}/my-llm-config",
    tag = "agents",
    params(("id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "Choice removed", body = crate::openapi::EmptyEnvelope),
        (status = 400, description = "The caller owns the agent"),
        (status = 404, description = "No such agent, or the caller may not use it"),
    ),
)]
pub(crate) async fn delete_my_llm_config(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match shared_agent_caller(&state, &claims, agent_id).await {
        Ok(user_id) => user_id,
        Err(resp) => return resp,
    };
    if let Err(e) =
        sqlx::query("DELETE FROM agent_user_llm_configs WHERE user_id = $1 AND agent_id = $2")
            .bind(user_id)
            .bind(agent_id)
            .execute(&state.db)
            .await
    {
        return db_error("clear my", e);
    }
    ApiResponse::ok(
        json!(null),
        "Your LLM config for this agent removed successfully",
    )
    .into_response()
}

fn db_error(op: &str, e: sqlx::Error) -> axum::response::Response {
    tracing::error!(%e, op, "agent llm-config: db error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("failed to {op} llm config"),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_request_distinguishes_absent_null_and_value() {
        // absent field ⇒ leave unchanged
        let absent: AttachLlmConfigRequest = serde_json::from_str("{}").unwrap();
        assert!(absent.llm_config_id.is_none());
        // explicit null ⇒ detach
        let null: AttachLlmConfigRequest =
            serde_json::from_str(r#"{"llm_config_id": null}"#).unwrap();
        assert!(matches!(null.llm_config_id, Some(None)));
        // a UUID ⇒ attach
        let val: AttachLlmConfigRequest =
            serde_json::from_str(r#"{"llm_config_id": "11111111-1111-1111-1111-111111111111"}"#)
                .unwrap();
        assert!(matches!(val.llm_config_id, Some(Some(_))));
    }

    #[test]
    fn inbound_format_allowlist() {
        assert!(SUPPORTED_INBOUND_FORMATS.contains(&"openai"));
        assert!(!SUPPORTED_INBOUND_FORMATS.contains(&"crewai"));
    }
}
