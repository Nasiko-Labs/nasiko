//! Custom MCP connector registration + probe.

use axum::extract::State;
use nasiko_mcp_gateway::connectors::PrivateNetworkAccess;
use nasiko_mcp_gateway::error::McpError;
use serde::{Deserialize, Deserializer};
use utoipa::ToSchema;
use uuid::Uuid;

use super::super::openapi::McpEnvelope;
use super::super::{
    ApiError, ApiResponse, AppJson, AppPath, AppQuery, audit_connector_change, connector_owner,
    ensure_workspace_admin, parse_user, service, share_rights,
};
use crate::auth::Claims;
use crate::state::AppState;

/// Whether the caller may add or change a connector on a private network the operator opened
/// (`MCP_PRIVATE_NETWORKS`): an admin may, meaning role `admin` or a superuser
/// (`AuthService::can_manage_users`, read from the database, so a demotion takes effect at once).
async fn private_network_access(state: &AppState, claims: &Claims) -> PrivateNetworkAccess {
    let identity = claims.clone().into();
    if state.auth.can_manage_users(&identity).await {
        PrivateNetworkAccess::Allowed
    } else {
        PrivateNetworkAccess::Denied
    }
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct CreateConnector {
    pub name: String,
    pub url: String,
    #[serde(default = "default_transport")]
    pub transport: String,
    #[serde(default = "default_auth_type")]
    pub auth_type: String,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub basic_username: Option<String>,
    pub basic_password: Option<String>,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    /// Explicit OAuth scope (space-separated), replacing automatic selection.
    pub oauth_scopes: Option<String>,
    /// Force (`true`) or suppress (`false`) the RFC 8707 `resource` parameter;
    /// omit to let discovery decide.
    pub oauth_send_resource: Option<bool>,
}

fn default_transport() -> String {
    "streamable_http".to_string()
}
fn default_auth_type() -> String {
    "none".to_string()
}

/// `POST /api/mcp/connectors` — register a custom MCP connector (owned by caller).
#[utoipa::path(
    post,
    path = "/api/mcp/connectors",
    tag = "mcp",
    request_body = CreateConnector,
    responses(
        (status = 201, description = "Connector created — `data` is the connector view", body = McpEnvelope),
        (status = 400, description = "Invalid request body", body = McpEnvelope),
        (status = 401, description = "Missing or invalid session"),
        (status = 403, description = "The URL is on a private network and the caller is not an admin", body = McpEnvelope),
    ),
)]
pub async fn create(
    State(state): State<AppState>,
    claims: Claims,
    AppJson(body): AppJson<CreateConnector>,
) -> Result<ApiResponse, ApiError> {
    let owner = parse_user(&claims)?;
    let access = private_network_access(&state, &claims).await;
    let view = service::connectors::create(
        &state,
        owner,
        access,
        service::connectors::NewConnectorInput {
            name: body.name,
            url: body.url,
            transport: body.transport,
            auth_type: body.auth_type,
            url_param_name: body.url_param_name,
            credential_header_name: body.credential_header_name,
            headers: body.headers,
            basic_username: body.basic_username,
            basic_password: body.basic_password,
            description: body.description,
            display_name: body.display_name,
            logo_url: body.logo_url,
            oauth_client_id: body.oauth_client_id,
            oauth_client_secret: body.oauth_client_secret,
            oauth_scopes: body.oauth_scopes,
            oauth_send_resource: body.oauth_send_resource,
        },
    )
    .await?;
    Ok(ApiResponse::created(view, "Connector created successfully"))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpdateConnector {
    pub name: Option<String>,
    pub url: Option<String>,
    pub transport: Option<String>,
    pub auth_type: Option<String>,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<std::collections::HashMap<String, String>>,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub is_active: Option<bool>,
    /// Explicit OAuth scope; an empty string returns to automatic selection.
    pub oauth_scopes: Option<String>,
    /// Omitted leaves it unchanged; explicit `null` returns to automatic (discovery decides).
    #[serde(default, deserialize_with = "present")]
    #[schema(value_type = Option<bool>)]
    pub oauth_send_resource: Option<Option<bool>>,
}

/// `PATCH /api/mcp/connectors/{id}` — update an owned connector.
#[utoipa::path(
    patch,
    path = "/api/mcp/connectors/{id}",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    request_body = UpdateConnector,
    responses(
        (status = 200, description = "Connector updated — `data` is the connector view", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
        (status = 404, description = "No such connector", body = McpEnvelope),
    ),
)]
pub async fn update(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
    AppJson(body): AppJson<UpdateConnector>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let input = service::connectors::UpdateConnectorInput {
        name: body.name,
        url: body.url,
        transport: body.transport,
        auth_type: body.auth_type,
        url_param_name: body.url_param_name,
        credential_header_name: body.credential_header_name,
        headers: body.headers,
        description: body.description,
        display_name: body.display_name,
        logo_url: body.logo_url,
        is_active: body.is_active,
        oauth_scopes: body.oauth_scopes,
        oauth_send_resource: body.oauth_send_resource,
    };
    let view = service::connectors::update(
        &state,
        caller,
        share_rights(&state, &claims).await,
        id,
        input,
        private_network_access(&state, &claims).await,
    )
    .await?;
    let owner = connector_owner(&state, id).await;
    audit_connector_change(&state, &claims, id, owner, "mcp_connector.update").await;
    Ok(ApiResponse::ok(view, "Connector updated successfully"))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    /// `managed`: every connector the caller manages, with its owner (workspace managers only).
    pub scope: Option<String>,
}

/// `GET /api/mcp/connectors` — custom connectors visible to the caller.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors",
    tag = "mcp",
    responses(
        (status = 200, description = "Connectors visible to the caller — `data` is a list of connector views", body = McpEnvelope),
        (status = 400, description = "Unknown `scope`", body = McpEnvelope),
        (status = 401, description = "Missing or invalid session"),
        (status = 403, description = "`scope=managed` from a caller who manages only their own", body = McpEnvelope),
    ),
)]
pub async fn list(
    State(state): State<AppState>,
    claims: Claims,
    AppQuery(q): AppQuery<ListQuery>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    let data = match q.scope.as_deref() {
        None => service::connectors::list(&state, user_id).await?,
        Some("managed") => {
            let rights = share_rights(&state, &claims).await;
            service::connectors::list_managed(&state, user_id, rights).await?
        }
        Some(other) => {
            return Err(ApiError(McpError::BadRequest(format!(
                "unknown scope '{other}'"
            ))));
        }
    };
    Ok(ApiResponse::ok(data, "Connectors retrieved successfully"))
}

/// `GET /api/mcp/connectors/{id}` — a single connector, 404 if not reachable.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors/{id}",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Connector view", body = McpEnvelope),
        (status = 404, description = "No such connector (or not visible to the caller)", body = McpEnvelope),
    ),
)]
pub async fn get(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    Ok(ApiResponse::ok(
        service::connectors::get(&state, user_id, share_rights(&state, &claims).await, id).await?,
        "Connector retrieved successfully",
    ))
}

/// `DELETE /api/mcp/connectors/{id}` — delete a connector the caller manages.
#[utoipa::path(
    delete,
    path = "/api/mcp/connectors/{id}",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Connector deleted", body = McpEnvelope),
        (status = 403, description = "Not the connector's owner", body = McpEnvelope),
        (status = 404, description = "No such connector", body = McpEnvelope),
    ),
)]
pub async fn delete(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let caller = parse_user(&claims)?;
    let rights = share_rights(&state, &claims).await;
    let owner = service::connectors::delete(&state, caller, rights, id).await?;
    audit_connector_change(&state, &claims, id, owner, "mcp_connector.delete").await;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "Connector deleted successfully",
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ProbeRequest {
    pub url: String,
}

/// `POST /api/mcp/connectors/probe` — detect a server's auth type.
#[utoipa::path(
    post,
    path = "/api/mcp/connectors/probe",
    tag = "mcp",
    request_body = ProbeRequest,
    responses(
        (status = 200, description = "Probe result — `data` describes the detected transport/auth type", body = McpEnvelope),
        (status = 400, description = "Unreachable or invalid MCP server URL", body = McpEnvelope),
        (status = 403, description = "The URL is on a private network and the caller is not an admin", body = McpEnvelope),
    ),
)]
pub async fn probe(
    State(state): State<AppState>,
    claims: Claims,
    AppJson(body): AppJson<ProbeRequest>,
) -> Result<ApiResponse, ApiError> {
    let access = private_network_access(&state, &claims).await;
    Ok(ApiResponse::ok(
        service::connectors::probe(&state, &body.url, access).await?,
        "Connector probed successfully",
    ))
}

/// `POST /api/mcp/connectors/{id}/pin` — pin for quick access.
#[utoipa::path(
    post,
    path = "/api/mcp/connectors/{id}/pin",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Connector pinned", body = McpEnvelope),
        (status = 404, description = "No such connector", body = McpEnvelope),
    ),
)]
pub async fn pin(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    service::connectors::pin(&state, user_id, id).await?;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "Connector pinned successfully",
    ))
}

/// `DELETE /api/mcp/connectors/{id}/pin` — unpin.
#[utoipa::path(
    delete,
    path = "/api/mcp/connectors/{id}/pin",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    responses(
        (status = 200, description = "Connector unpinned", body = McpEnvelope),
        (status = 404, description = "No such connector", body = McpEnvelope),
    ),
)]
pub async fn unpin(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    service::connectors::unpin(&state, user_id, id).await?;
    Ok(ApiResponse::ok(
        serde_json::Value::Null,
        "Connector unpinned successfully",
    ))
}

/// `GET /api/mcp/connectors/pinned` — the caller's pinned connectors.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors/pinned",
    tag = "mcp",
    responses(
        (status = 200, description = "Pinned connectors — `data` is a list of connector views", body = McpEnvelope),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub async fn pinned(
    State(state): State<AppState>,
    claims: Claims,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    Ok(ApiResponse::ok(
        service::connectors::list_pinned(&state, user_id).await?,
        "Pinned connectors retrieved successfully",
    ))
}

/// `GET /api/mcp/connectors/recent` — the caller's recently-used connectors.
#[utoipa::path(
    get,
    path = "/api/mcp/connectors/recent",
    tag = "mcp",
    responses(
        (status = 200, description = "Recently-used connectors — `data` is a list of connector views", body = McpEnvelope),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub async fn recent(
    State(state): State<AppState>,
    claims: Claims,
) -> Result<ApiResponse, ApiError> {
    let user_id = parse_user(&claims)?;
    Ok(ApiResponse::ok(
        service::connectors::list_recent(&state, user_id).await?,
        "Recent connectors retrieved successfully",
    ))
}

/// Tells a field sent as `null` (reset it) from a field not sent at all (leave it): serde maps both
/// to `None` on a plain `Option`.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct HintsTrust {
    /// Whether the connector's tool hints (`readOnlyHint`, `destructiveHint`, `openWorldHint`) are
    /// believed when its tools are classed. An untrusted server's tools are all destructive.
    pub trusted: bool,
}

/// `PUT /api/mcp/connectors/{id}/hints-trust` — trust (or stop trusting) a server's tool hints
/// (TECH-2026-019 §6). Workspace admins only: a class decides what a session's mode lets every user's
/// agents do without asking.
#[utoipa::path(
    put,
    path = "/api/mcp/connectors/{id}/hints-trust",
    tag = "mcp",
    params(("id" = Uuid, Path, description = "Connector id")),
    request_body = HintsTrust,
    responses(
        (status = 200, description = "Trust recorded", body = McpEnvelope),
        (status = 403, description = "Not a workspace admin", body = McpEnvelope),
        (status = 404, description = "No such connector", body = McpEnvelope),
    ),
)]
pub async fn set_hints_trust(
    State(state): State<AppState>,
    claims: Claims,
    AppPath(id): AppPath<Uuid>,
    AppJson(body): AppJson<HintsTrust>,
) -> Result<ApiResponse, ApiError> {
    ensure_workspace_admin(&state, &claims).await?;
    if !nasiko_mcp_gateway::tool_class::set_hints_trusted(&state.db, id, body.trusted).await? {
        return Err(McpError::NotFound(format!("connector '{id}' not found")).into());
    }
    Ok(ApiResponse::ok(
        serde_json::json!({ "connector_id": id, "hints_trusted": body.trusted }),
        "Connector hint trust updated",
    ))
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct ToolClassOverride {
    /// `read`, `write` or `destructive`; `null` clears the override.
    pub class: Option<String>,
}

/// `PUT /api/mcp/connectors/{id}/tools/{tool}/class` — an administrator's class for one tool,
/// which wins over whatever the server says (TECH-2026-019 §6). Workspace admins only.
#[utoipa::path(
    put,
    path = "/api/mcp/connectors/{id}/tools/{tool}/class",
    tag = "mcp",
    params(
        ("id" = Uuid, Path, description = "Connector id"),
        ("tool" = String, Path, description = "Tool name, as in the connector's catalog"),
    ),
    request_body = ToolClassOverride,
    responses(
        (status = 200, description = "Override recorded", body = McpEnvelope),
        (status = 400, description = "Not a known class", body = McpEnvelope),
        (status = 403, description = "Not a workspace admin", body = McpEnvelope),
        (status = 404, description = "No such tool on the connector", body = McpEnvelope),
    ),
)]
pub async fn set_tool_class(
    State(state): State<AppState>,
    claims: Claims,
    AppPath((id, tool)): AppPath<(Uuid, String)>,
    AppJson(body): AppJson<ToolClassOverride>,
) -> Result<ApiResponse, ApiError> {
    ensure_workspace_admin(&state, &claims).await?;
    let class = match body.class.as_deref() {
        None => None,
        Some(name) => Some(
            name.parse::<nasiko_types::mcp_class::McpClass>()
                .map_err(|_| McpError::BadRequest(format!("unknown tool class '{name}'")))?,
        ),
    };
    if !nasiko_mcp_gateway::tool_class::set_class_override(&state.db, id, &tool, class).await? {
        return Err(
            McpError::NotFound(format!("tool '{tool}' not found on connector '{id}'")).into(),
        );
    }
    Ok(ApiResponse::ok(
        serde_json::json!({ "connector_id": id, "tool": tool, "class_override": body.class }),
        "Tool class updated",
    ))
}
