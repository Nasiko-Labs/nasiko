//! Per-agent connector access + tool rules. Gated by `ensure_can_manage_agent`.

use axum::extract::State;
use nasiko_mcp_gateway::McpError;
use serde::Deserialize;
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use super::super::openapi::McpEnvelope;
use super::super::{
    ApiError, ApiResponse, AppJson, AppPath, ensure_can_manage_agent,
    ensure_can_manage_agent_connector, parse_user, service,
};
use crate::auth::Claims;
use crate::state::AppState;

/// `GET /api/mcp/agents/{agent_id}/connectors` — connectors + per-agent status.
///
/// Same relaxed gate as `list_tool_rules` below (and `set_connector_access`/
/// `list_connector_tools`, already relaxed by `a9012ded`/`56e46b07`): a caller
/// who can't manage the whole agent still sees the connector(s) they
/// themselves can reach (narrowed, not blocked outright) — otherwise this
/// endpoint (the natural first call before `agent-tools enable`/`set-rule`)
/// would be the one sibling still hard-denying the exact caller those other
/// endpoints already permit, making them undiscoverable in practice. This
/// works with zero relationship to the agent itself, e.g. a connector owner
/// whose connector was granted to someone else's agent.
///
/// If that per-connector filter finds nothing at all (no connector the
/// caller can manage happens to be attached here), it used to hard-403
/// unconditionally — but an empty result is also the normal, legitimate
/// state for a caller who has ordinary access to the agent
/// ([`can_access_agent`] — owner, public, or a plain share) and simply
/// hasn't attached any connector of their own yet (e.g. they're about to
/// attach their first one). Only a caller with NEITHER a manageable
/// connector already here NOR any relationship to the agent at all still
/// gets the 403.
#[utoipa::path(
    get,
    path = "/api/mcp/agents/{agent_id}/connectors",
    tag = "mcp",
    params(("agent_id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "Connectors + per-agent status — `data.connectors` is a list", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage this agent, has no manageable connector already attached, and has no other relationship to it", body = McpEnvelope),
    ),
)]
pub async fn list_connectors(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(agent_id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    let mut data = service::permissions::list_connectors(&state, user_id, agent_id).await?;
    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        let mut allowed: std::collections::HashMap<Uuid, bool> = std::collections::HashMap::new();
        if let Some(connectors) = data.get_mut("connectors").and_then(|v| v.as_array_mut()) {
            let mut kept = Vec::with_capacity(connectors.len());
            for c in connectors.drain(..) {
                let Some(connector_id) = c
                    .get("connector_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<Uuid>().ok())
                else {
                    continue;
                };
                let ok = match allowed.get(&connector_id) {
                    Some(v) => *v,
                    None => {
                        let v = crate::acl::can_manage_agent_connector(
                            &state,
                            &claims,
                            agent_id,
                            connector_id,
                        )
                        .await;
                        allowed.insert(connector_id, v);
                        v
                    }
                };
                if ok {
                    kept.push(c);
                }
            }
            *connectors = kept;
        }
        if (allowed.is_empty() || allowed.values().all(|v| !v))
            && !crate::acl::can_access_agent(&state, &claims, agent_id).await
        {
            return Err(ApiError(McpError::Forbidden(
                "you do not have permission to manage this agent".into(),
            )));
        }
    }
    Ok(ApiResponse::ok(
        data,
        "Agent connectors retrieved successfully",
    ))
}

/// `GET /api/mcp/agents/{agent_id}/my-connections` — the connectors enabled on this agent,
/// each with where the *caller* stands (`ready`, `connected`, `needs_connection`,
/// `not_shared`). An agent's tools run on the chatting user's own connections, never its
/// owner's, so a user the agent is shared with reads this to see which they must connect.
/// Open to anyone who can use the agent; it reveals nothing about other users' connections.
#[utoipa::path(
    get,
    path = "/api/mcp/agents/{agent_id}/my-connections",
    tag = "mcp",
    params(("agent_id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "The agent's enabled connectors with the caller's own standing — `data.connectors` is a list", body = McpEnvelope),
        (status = 403, description = "Caller cannot use this agent", body = McpEnvelope),
    ),
)]
pub async fn list_caller_connections(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(agent_id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    if !crate::acl::can_access_agent(&state, &claims, agent_id).await {
        return Err(ApiError(McpError::Forbidden(
            "you do not have access to this agent".into(),
        )));
    }
    let data = service::permissions::list_caller_connections(&state, user_id, agent_id).await?;
    Ok(ApiResponse::ok(data, "Your connections for this agent"))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct SetConnectorAccess {
    pub enabled: bool,
}

/// `PUT /api/mcp/agents/{agent_id}/connectors/{connector_id}` — toggle a connector.
///
/// Allows either full agent management, or the connector's own owner acting on
/// their connector once it's been granted to this agent (see
/// `ensure_can_manage_agent_connector`) — a connector owner can enable/disable
/// their own connector on someone else's agent without managing the agent itself.
#[utoipa::path(
    put,
    path = "/api/mcp/agents/{agent_id}/connectors/{connector_id}",
    tag = "mcp",
    params(
        ("agent_id" = Uuid, Path, description = "Agent id"),
        ("connector_id" = Uuid, Path, description = "Connector id"),
    ),
    request_body = SetConnectorAccess,
    responses(
        (status = 200, description = "Connector access updated", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage this connector on this agent", body = McpEnvelope),
    ),
)]
pub async fn set_connector_access(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((agent_id, connector_id)): AppPath<(Uuid, Uuid)>,
    AppJson(body): AppJson<SetConnectorAccess>,
) -> Result<ApiResponse, ApiError> {
    ensure_can_manage_agent_connector(&state, &claims, agent_id, connector_id).await?;
    let user_id = parse_user(&claims)?;
    let data = service::permissions::set_connector_access(
        &state,
        user_id,
        agent_id,
        connector_id,
        body.enabled,
    )
    .await?;
    crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.mcp.connector_access").await;
    Ok(ApiResponse::ok(
        data,
        "Connector access updated successfully",
    ))
}

/// `GET /api/mcp/agents/{agent_id}/connectors/{connector_id}/tools` — tools + stances.
///
/// Same relaxed gate as `set_connector_access`: the connector's own owner can
/// view its tools/stances on this agent once it's been granted here.
#[utoipa::path(
    get,
    path = "/api/mcp/agents/{agent_id}/connectors/{connector_id}/tools",
    tag = "mcp",
    params(
        ("agent_id" = Uuid, Path, description = "Agent id"),
        ("connector_id" = Uuid, Path, description = "Connector id"),
    ),
    responses(
        (status = 200, description = "The connector's tools + effective stances for this agent", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage this connector on this agent", body = McpEnvelope),
    ),
)]
pub async fn list_connector_tools(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((agent_id, connector_id)): AppPath<(Uuid, Uuid)>,
) -> Result<ApiResponse, ApiError> {
    ensure_can_manage_agent_connector(&state, &claims, agent_id, connector_id).await?;
    let user_id = parse_user(&claims)?;
    Ok(ApiResponse::ok(
        service::permissions::list_connector_tools(&state, user_id, agent_id, connector_id).await?,
        "Connector tools retrieved successfully",
    ))
}

/// `GET /api/mcp/agents/{agent_id}/tools` — the agent's current tool rules.
///
/// Agent-wide (every connector's rules at once), so a non-agent-manager never
/// gets the unfiltered view: if they can't manage the whole agent, the result
/// is narrowed to only the connector(s) they themselves can manage
/// (`can_manage_agent_connector` — reachable, and either owned by the caller
/// and already granted to this agent, or the caller has at least ordinary
/// access to it), e.g. so
/// `agent-tools set-rule`'s read-modify-write can find that connector's
/// existing rules. This works with zero relationship to the agent itself,
/// e.g. a connector owner whose connector was granted to someone else's agent.
///
/// If that filter finds no manageable connector at all, an empty result is
/// still a normal 200 as long as the caller has at least ordinary access to
/// the agent ([`can_access_agent`] — owner, public, or a plain share): a
/// freshly shared agent with no rules configured yet is not a permission
/// failure. Only a caller with neither a manageable connector already here
/// nor any relationship to the agent at all gets the 403.
#[utoipa::path(
    get,
    path = "/api/mcp/agents/{agent_id}/tools",
    tag = "mcp",
    params(("agent_id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "The agent's tool rules — `data.rules` is a list", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage this agent, has no manageable connector already attached, and has no other relationship to it", body = McpEnvelope),
    ),
)]
pub async fn list_tool_rules(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(agent_id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    let mut data = service::permissions::list_tool_rules(&state, user_id, agent_id).await?;
    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        let mut allowed: std::collections::HashMap<Uuid, bool> = std::collections::HashMap::new();
        if let Some(rules) = data.get_mut("rules").and_then(|v| v.as_array_mut()) {
            let mut kept = Vec::with_capacity(rules.len());
            for rule in rules.drain(..) {
                let Some(connector_id) = rule
                    .get("connector_id")
                    .and_then(|v| v.as_str())
                    .and_then(|s| s.parse::<Uuid>().ok())
                else {
                    continue;
                };
                let ok = match allowed.get(&connector_id) {
                    Some(v) => *v,
                    None => {
                        let v = crate::acl::can_manage_agent_connector(
                            &state,
                            &claims,
                            agent_id,
                            connector_id,
                        )
                        .await;
                        allowed.insert(connector_id, v);
                        v
                    }
                };
                if ok {
                    kept.push(rule);
                }
            }
            *rules = kept;
        }
        if (allowed.is_empty() || allowed.values().all(|v| !v))
            && !crate::acl::can_access_agent(&state, &claims, agent_id).await
        {
            return Err(ApiError(McpError::Forbidden(
                "you do not have permission to manage this agent".into(),
            )));
        }
    }
    Ok(ApiResponse::ok(data, "Tool rules retrieved successfully"))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ToolRule {
    pub connector_id: Uuid,
    pub tool_pattern: String,
    pub stance: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct BulkToolUpdate {
    pub rules: Vec<ToolRule>,
}

/// `PUT /api/mcp/agents/{agent_id}/tools` — batch upsert tool rules.
///
/// Each rule names its own `connector_id`, so the gate is per-connector: full
/// agent management, or (for each distinct connector referenced) that
/// connector's own owner acting on a connector already granted to this agent —
/// same relaxed rule as `set_connector_access`. An empty batch still requires
/// full agent management, since there's no connector to scope a narrower
/// check to.
#[utoipa::path(
    put,
    path = "/api/mcp/agents/{agent_id}/tools",
    tag = "mcp",
    params(("agent_id" = Uuid, Path, description = "Agent id")),
    request_body = BulkToolUpdate,
    responses(
        (status = 200, description = "Tool rules replaced", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage a referenced connector on this agent", body = McpEnvelope),
    ),
)]
pub async fn bulk_update_tools(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(agent_id): AppPath<Uuid>,
    AppJson(body): AppJson<BulkToolUpdate>,
) -> Result<ApiResponse, ApiError> {
    let connector_ids: std::collections::HashSet<Uuid> =
        body.rules.iter().map(|r| r.connector_id).collect();
    if connector_ids.is_empty() {
        ensure_can_manage_agent(&state, &claims, agent_id).await?;
    } else {
        for connector_id in connector_ids {
            ensure_can_manage_agent_connector(&state, &claims, agent_id, connector_id).await?;
        }
    }
    let user_id = parse_user(&claims)?;
    let rules: Vec<service::permissions::ToolRuleInput> = body
        .rules
        .into_iter()
        .map(|r| service::permissions::ToolRuleInput {
            connector_id: r.connector_id,
            tool_pattern: r.tool_pattern,
            stance: r.stance,
        })
        .collect();
    let data = service::permissions::bulk_update_tools(&state, user_id, agent_id, &rules).await?;
    crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.mcp.tool_rules").await;
    Ok(ApiResponse::ok(data, "Tool rules updated successfully"))
}

/// `DELETE /api/mcp/agents/{agent_id}/permissions` — reset to all-allowed.
#[utoipa::path(
    delete,
    path = "/api/mcp/agents/{agent_id}/permissions",
    tag = "mcp",
    params(("agent_id" = Uuid, Path, description = "Agent id")),
    responses(
        (status = 200, description = "Permissions reset — `data` is `{rows_deleted}`", body = McpEnvelope),
        (status = 403, description = "Caller cannot manage this agent, or is restricted to a subset of tools", body = McpEnvelope),
    ),
)]
pub async fn reset(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(agent_id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    ensure_can_manage_agent(&state, &claims, agent_id).await?;
    let user_id = parse_user(&claims)?;
    tracing::info!(%agent_id, caller = %claims.sub, "resetting agent tool permissions");
    let deleted = service::permissions::reset(&state, user_id, agent_id).await?;
    crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.mcp.reset").await;
    Ok(ApiResponse::ok(
        json!({ "rows_deleted": deleted }),
        "Agent permissions reset successfully",
    ))
}
