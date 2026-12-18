//! Owner-controlled connector sharing — path-based grant/revoke.

use axum::extract::State;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use nasiko_mcp_gateway::McpError;

use super::super::openapi::McpEnvelope;
use super::super::{
    ApiError, ApiResponse, AppPath, AppQuery, audit_connector_change, connector_owner, parse_user,
    service, share_rights,
};
use crate::auth::Claims;
use crate::state::AppState;

/// `201 Created` + `created_msg` for a genuinely new grant, `200 OK` +
/// `existing_msg` for a repeat of one that already existed — distinguishes
/// the two instead of always reporting "granted" regardless of which
/// happened. `view` is the JSON `create_share_grant` returns, which always
/// carries a `was_new` boolean.
pub fn grant_response(
    view: Value,
    created_msg: &'static str,
    existing_msg: &'static str,
) -> ApiResponse {
    let was_new = view.get("was_new").and_then(Value::as_bool).unwrap_or(true);
    if was_new {
        ApiResponse::created(view, created_msg)
    } else {
        ApiResponse::ok(view, existing_msg)
    }
}

/// `GET /api/mcp/connectors/{id}/grants` — list a connector's grants. The people who can reach
/// it come with their email addresses only for a caller who can manage users.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors/{id}/grants",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "The connector's share grants", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn list(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let shows_emails = state.auth.can_manage_users(&claims.clone().into()).await;
    Ok(ApiResponse::ok(
        service::connectors::list_shares(
            &state,
            caller,
            share_rights(&state, &claims).await,
            shows_emails,
            id,
        )
        .await?,
        "Connector grants retrieved successfully",
    ))
}

/// `POST /api/mcp/connectors/{id}/grants/public` — make connector public.
#[utoipa::path(
    post,
    path = "/api/mcp/connectors/{id}/grants/public",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 201, description = "Connector made public", body = McpEnvelope),
        (status = 200, description = "Connector was already public", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn grant_public(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let view = service::connectors::share(
        &state,
        caller,
        share_rights(&state, &claims).await,
        id,
        service::connectors::ShareTarget::Public,
    )
    .await?;
    audit(&state, &claims, id, "mcp_connector.share.public").await;
    Ok(grant_response(
        view,
        "Connector made public",
        "Connector is already public",
    ))
}

/// `DELETE /api/mcp/connectors/{id}/grants/public` — revoke public access.
#[utoipa::path(
    delete,
    path = "/api/mcp/connectors/{id}/grants/public",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Public access revoked", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn revoke_public(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    service::connectors::revoke(
        &state,
        caller,
        share_rights(&state, &claims).await,
        id,
        service::connectors::ShareTarget::Public,
    )
    .await?;
    audit(&state, &claims, id, "mcp_connector.unshare.public").await;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "Public access revoked",
    ))
}

/// `POST /api/mcp/connectors/{id}/grants/users/{user_id}` — grant to a user.
#[utoipa::path(
    post,
    path = "/api/mcp/connectors/{id}/grants/users/{user_id}",
    tag = "mcp",
    params(
        ("id" = Uuid, Path, description = "Connector id"),
        ("user_id" = Uuid, Path, description = "Grantee user id"),
    ),
    responses(
        (status = 201, description = "Connector shared with user", body = McpEnvelope),
        (status = 200, description = "Connector was already shared with this user", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn grant_user(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((id, user_id)): AppPath<(Uuid, Uuid)>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let view = service::connectors::share(
        &state,
        caller,
        share_rights(&state, &claims).await,
        id,
        service::connectors::ShareTarget::User(user_id),
    )
    .await?;
    audit(&state, &claims, id, "mcp_connector.share.user").await;
    Ok(grant_response(
        view,
        "Connector shared with user",
        "Connector is already shared with this user",
    ))
}

/// `DELETE /api/mcp/connectors/{id}/grants/users/{user_id}` — revoke from a user.
#[utoipa::path(
    delete,
    path = "/api/mcp/connectors/{id}/grants/users/{user_id}",
    tag = "mcp",
    params(
        ("id" = Uuid, Path, description = "Connector id"),
        ("user_id" = Uuid, Path, description = "Grantee user id"),
    ),
    responses(
        (status = 200, description = "User access revoked", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn revoke_user(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((id, user_id)): AppPath<(Uuid, Uuid)>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    service::connectors::revoke(
        &state,
        caller,
        share_rights(&state, &claims).await,
        id,
        service::connectors::ShareTarget::User(user_id),
    )
    .await?;
    audit(&state, &claims, id, "mcp_connector.unshare.user").await;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "User access revoked",
    ))
}

/// `POST /api/mcp/connectors/{id}/grants/agents/{agent_id}` — grant to an agent.
#[utoipa::path(
    post,
    path = "/api/mcp/connectors/{id}/grants/agents/{agent_id}",
    tag = "mcp",
    params(
        ("id" = Uuid, Path, description = "Connector id"),
        ("agent_id" = Uuid, Path, description = "Grantee agent id"),
    ),
    responses(
        (status = 201, description = "Connector granted to agent", body = McpEnvelope),
        (status = 200, description = "Connector was already granted to this agent", body = McpEnvelope),
        (status = 404, description = "No such agent", body = McpEnvelope),
    ),
)]
pub async fn grant_agent(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((id, agent_id)): AppPath<(Uuid, Uuid)>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    if !agent_exists(&state, agent_id).await? {
        return Err(ApiError(McpError::NotFound(format!(
            "agent '{agent_id}' not found"
        ))));
    }
    let rights = share_rights(&state, &claims).await;
    let view = service::connectors::grant_agent(&state, caller, rights, id, agent_id).await?;
    audit(&state, &claims, id, "mcp_connector.share.agent").await;
    Ok(grant_response(
        view,
        "Connector granted to agent",
        "Connector is already granted to this agent",
    ))
}

/// `DELETE /api/mcp/connectors/{id}/grants/agents/{agent_id}` — revoke from an agent.
#[utoipa::path(
    delete,
    path = "/api/mcp/connectors/{id}/grants/agents/{agent_id}",
    tag = "mcp",
    params(
        ("id" = Uuid, Path, description = "Connector id"),
        ("agent_id" = Uuid, Path, description = "Grantee agent id"),
    ),
    responses(
        (status = 200, description = "Agent access revoked", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn revoke_agent(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((id, agent_id)): AppPath<(Uuid, Uuid)>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let rights = share_rights(&state, &claims).await;
    service::connectors::revoke_agent(&state, caller, rights, id, agent_id).await?;
    audit(&state, &claims, id, "mcp_connector.unshare.agent").await;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "Agent access revoked",
    ))
}

#[derive(Debug, Deserialize)]
pub struct SearchShareTargetsQuery {
    pub q: String,
}

/// `GET /api/mcp/share-targets?q=` — search users to share a connector with.
#[utoipa::path(
    get,
    path = "/api/mcp/share-targets",
    tag = "mcp",
    params(("q" = String, Query, description = "Username search fragment")),
    responses(
        (status = 200, description = "Matching share targets", body = McpEnvelope),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub async fn search_targets(
    State(state): State<AppState>,
    claims: Claims,
    AppQuery(query): AppQuery<SearchShareTargetsQuery>,
) -> Result<ApiResponse, ApiError> {
    Ok(ApiResponse::ok(
        service::connectors::search_share_targets(&state, claims, &query.q).await?,
        "Share targets retrieved successfully",
    ))
}

#[derive(Debug, Deserialize)]
pub struct ResolveShareTargetQuery {
    pub username: String,
}

/// `GET /api/mcp/share-targets/resolve?username=` — exact username → user_id,
/// for `share add`/`share remove`, within the caller's org-visibility scope like
/// `search_targets` above (see `service::connectors::resolve_share_target`).
#[utoipa::path(
    get,
    path = "/api/mcp/share-targets/resolve",
    tag = "mcp",
    params(("username" = String, Query, description = "Exact username to resolve")),
    responses(
        (status = 200, description = "Resolved — `data` is `{user_id, username}`", body = McpEnvelope),
        (status = 404, description = "No user with this username", body = McpEnvelope),
    ),
)]
pub async fn resolve_target(
    State(state): State<AppState>,
    claims: Claims,
    AppQuery(query): AppQuery<ResolveShareTargetQuery>,
) -> Result<ApiResponse, ApiError> {
    Ok(ApiResponse::ok(
        service::connectors::resolve_share_target(&state, claims, &query.username).await?,
        "Share target resolved successfully",
    ))
}

/// `GET /api/mcp/connectors/{id}/consumers` — agents that have this connector configured.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors/{id}/consumers",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Agents that have this connector configured", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
    ),
)]
pub async fn consumers(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    Ok(ApiResponse::ok(
        service::connectors::list_consumers(
            &state,
            caller,
            share_rights(&state, &claims).await,
            id,
        )
        .await?,
        "Connector consumers retrieved successfully",
    ))
}

async fn audit(state: &AppState, claims: &Claims, id: Uuid, action: &'static str) {
    let owner = connector_owner(state, id).await;
    audit_connector_change(state, claims, id, owner, action).await;
}

async fn agent_exists(state: &AppState, agent_id: Uuid) -> nasiko_mcp_gateway::Result<bool> {
    let ok = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(agent_id)
    .fetch_one(&state.db)
    .await?;
    Ok(ok)
}
