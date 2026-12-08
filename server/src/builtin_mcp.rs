//! Built-in MCP catalog: boot seeding, and the Settings routes that switch a server on or off.
//!
//! Each server in [`BUILTIN_MCP`] is a connector owned by the first superuser and shared
//! publicly, so every user sees it and connects with their own sign-in or key. A server is "on"
//! when its connector exists and carries the public grant, so no state of its own is stored.
//! Boot registers and shares only a server it has not seen; one it finds is left alone, which is
//! what keeps an admin's "off" through a restart. Boot never fails: a vendor being down is
//! logged and retried at the next boot, or when an admin switches the server on.

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    middleware,
    response::{IntoResponse, Response},
    routing::{get, put},
};
use futures::StreamExt;
use nasiko_mcp_gateway::builtin_catalog::{BUILTIN_MCP, BuiltinMcp};
use nasiko_mcp_gateway::connectors::{self, NewConnectorInput, ShareTarget};
use nasiko_mcp_gateway::error::McpError;
use nasiko_mcp_gateway::repo::{self, McpConnector};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::auth::rbac::require_superuser;
use crate::seed_connectors::{first_superuser, sync_tools};
use crate::state::AppState;

/// Registrations in flight at once at boot.
const SEED_CONCURRENCY: usize = 4;
/// Upper bound of the random wait before boot seeding, so workspaces restarted together do not
/// all call a vendor in the same second.
const MAX_BOOT_JITTER_MS: u64 = 5_000;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/settings/mcp-catalog", get(list_catalog))
        .route("/settings/mcp-catalog/{slug}", put(update_server))
        .layer(middleware::from_fn(require_superuser))
}

/// One built-in as the Settings page shows it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BuiltinState {
    pub slug: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub logo_url: &'static str,
    pub auth_type: &'static str,
    /// Registered and shared with everyone.
    pub enabled: bool,
    pub registered: bool,
    pub tool_count: i64,
    /// Agents with this server switched on: what switching it off takes away from them.
    pub agents_using: i64,
}

#[derive(Debug, Deserialize)]
pub struct UpdateBody {
    pub enabled: bool,
}

/// What the database holds for one built-in's connector.
#[derive(Debug, sqlx::FromRow)]
struct ConnectorRow {
    name: String,
    shared: bool,
    tool_count: i64,
    agents_using: i64,
}

fn state_of(b: &'static BuiltinMcp, row: Option<&ConnectorRow>) -> BuiltinState {
    BuiltinState {
        slug: b.slug,
        display_name: b.display_name,
        description: b.description,
        logo_url: b.logo,
        auth_type: b.auth_type,
        enabled: row.is_some_and(|r| r.shared),
        registered: row.is_some(),
        tool_count: row
            .map(|r| r.tool_count)
            .filter(|n| *n > 0)
            .unwrap_or(i64::from(b.tool_count)),
        agents_using: row.map_or(0, |r| r.agents_using),
    }
}

async fn load_rows(db: &PgPool, owner_id: Uuid) -> Result<Vec<ConnectorRow>, sqlx::Error> {
    let names: Vec<&str> = BUILTIN_MCP.iter().map(|b| b.slug).collect();
    sqlx::query_as(
        "SELECT c.name, \
                EXISTS (SELECT 1 FROM mcp_connector_grants g \
                        WHERE g.connector_id = c.id AND g.grant_type = 'public') AS shared, \
                (SELECT count(*) FROM mcp_connector_tools t WHERE t.connector_id = c.id) AS tool_count, \
                (SELECT count(*) FROM mcp_agent_connector_access a \
                 WHERE a.connector_id = c.id AND a.enabled) AS agents_using \
         FROM mcp_connectors c WHERE c.owner_id = $1 AND c.name = ANY($2)",
    )
    .bind(owner_id)
    .bind(&names)
    .fetch_all(db)
    .await
}

fn register_input(b: &BuiltinMcp) -> NewConnectorInput {
    NewConnectorInput {
        name: b.slug.to_string(),
        url: b.url.to_string(),
        transport: "streamable_http".to_string(),
        auth_type: b.auth_type.to_string(),
        url_param_name: None,
        credential_header_name: None,
        headers: None,
        basic_username: None,
        basic_password: None,
        description: Some(b.description.to_string()),
        display_name: Some(b.display_name.to_string()),
        logo_url: Some(b.logo.to_string()),
        oauth_client_id: None,
        oauth_client_secret: None,
        oauth_scopes: b.oauth_scopes.map(str::to_string),
        oauth_send_resource: None,
    }
}

/// The owner's connector for `b`, registered first when there is none. The flag says it was
/// registered now.
async fn ensure_registered(
    state: &AppState,
    owner_id: Uuid,
    b: &BuiltinMcp,
) -> Result<(McpConnector, bool), McpError> {
    if let Some(existing) = repo::get_owned_connector_by_name(&state.db, owner_id, b.slug).await? {
        return Ok((existing, false));
    }
    let created = connectors::register_connector(&state.mcp, owner_id, register_input(b)).await?;
    Ok((created, true))
}

async fn share_publicly(
    state: &AppState,
    owner_id: Uuid,
    connector_id: Uuid,
) -> Result<(), McpError> {
    connectors::share_connector(
        &state.mcp,
        owner_id,
        true,
        connector_id,
        ShareTarget::Public,
    )
    .await
    .map(|_| ())
}

/// A server that needs no credential has a tool catalog to read before anyone connects.
async fn sync_if_open(state: &AppState, owner_id: Uuid, connector: &McpConnector, b: &BuiltinMcp) {
    if b.auth_type == "none" {
        sync_tools(state, owner_id, connector.id, b.slug).await;
    }
}

/// Give a built-in's connector the catalog's current logo when it has none or holds an inline image
/// (a catalog logo from an earlier release). A logo an admin set to a link stays.
pub async fn refresh_logo(db: &PgPool, connector_id: Uuid, logo: &str) -> Result<u64, sqlx::Error> {
    sqlx::query(
        "UPDATE mcp_connectors SET logo_url = $1 WHERE id = $2 \
         AND (logo_url IS NULL OR (logo_url LIKE 'data:image/%' AND logo_url <> $1))",
    )
    .bind(logo)
    .bind(connector_id)
    .execute(db)
    .await
    .map(|done| done.rows_affected())
}

/// A row that has no scope override of its own takes the catalog's.
async fn fill_missing_scopes(
    db: &PgPool,
    connector_id: Uuid,
    scopes: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE mcp_connectors SET oauth_scopes = $1 WHERE id = $2 AND oauth_scopes IS NULL",
    )
    .bind(scopes)
    .bind(connector_id)
    .execute(db)
    .await
    .map(|_| ())
}

async fn seed_one(state: &AppState, owner_id: Uuid, b: &'static BuiltinMcp) {
    match ensure_registered(state, owner_id, b).await {
        Ok((connector, true)) => {
            match share_publicly(state, owner_id, connector.id).await {
                Ok(()) => info!(
                    connector = b.slug,
                    "built-in MCP server registered and shared"
                ),
                Err(e) => {
                    warn!(connector = b.slug, %e, "built-in MCP server registered but not shared")
                }
            }
            sync_if_open(state, owner_id, &connector, b).await;
        }
        Ok((connector, false)) => {
            if let Err(e) = refresh_logo(&state.db, connector.id, b.logo).await {
                warn!(connector = b.slug, %e, "built-in MCP server logo not stored");
            }
            if let Some(scopes) = b.oauth_scopes
                && let Err(e) = fill_missing_scopes(&state.db, connector.id, scopes).await
            {
                warn!(connector = b.slug, %e, "built-in MCP server scopes not stored");
            }
            sync_if_open(state, owner_id, &connector, b).await;
        }
        Err(e) => {
            warn!(connector = b.slug, %e, "built-in MCP server not registered, retrying next boot")
        }
    }
}

/// Register and share the built-in servers a fresh install or a newer release does not have yet.
/// Runs as a background task: it never blocks startup.
pub async fn seed_builtin_connectors(state: &AppState) {
    if !state.config.builtin_mcp_catalog {
        info!("BUILTIN_MCP_CATALOG is off, skipping built-in MCP servers");
        return;
    }
    let Some(owner_id) = first_superuser(state).await else {
        warn!("no admin user found, cannot seed built-in MCP servers (run bootstrap first)");
        return;
    };
    tokio::time::sleep(Duration::from_millis(
        rand::random::<u64>() % MAX_BOOT_JITTER_MS,
    ))
    .await;
    futures::stream::iter(BUILTIN_MCP)
        .for_each_concurrent(SEED_CONCURRENCY, |b| seed_one(state, owner_id, b))
        .await;
}

fn failure(status: StatusCode, code: &str, message: impl std::fmt::Display) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": message.to_string(), "code": code })),
    )
        .into_response()
}

fn internal(context: &str, e: impl std::fmt::Display) -> Response {
    tracing::error!(%e, "{context}");
    (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
}

async fn list_catalog(State(state): State<AppState>) -> Response {
    if !state.config.builtin_mcp_catalog {
        return Json(Vec::<BuiltinState>::new()).into_response();
    }
    let rows = match first_superuser(&state).await {
        Some(owner_id) => match load_rows(&state.db, owner_id).await {
            Ok(rows) => rows,
            Err(e) => return internal("list built-in MCP servers", e),
        },
        None => Vec::new(),
    };
    let servers: Vec<BuiltinState> = BUILTIN_MCP
        .iter()
        .map(|b| state_of(b, rows.iter().find(|r| r.name == b.slug)))
        .collect();
    Json(servers).into_response()
}

async fn update_server(
    State(state): State<AppState>,
    Path(slug): Path<String>,
    Json(body): Json<UpdateBody>,
) -> Response {
    if !state.config.builtin_mcp_catalog {
        return failure(
            StatusCode::CONFLICT,
            "builtin_catalog_off",
            "the built-in catalog is switched off (BUILTIN_MCP_CATALOG)",
        );
    }
    let Some(b) = BUILTIN_MCP.iter().find(|b| b.slug == slug) else {
        return failure(
            StatusCode::NOT_FOUND,
            "unknown_server",
            "no such built-in server",
        );
    };
    let Some(owner_id) = first_superuser(&state).await else {
        return failure(StatusCode::CONFLICT, "no_admin", "no admin user exists yet");
    };
    let outcome = if body.enabled {
        switch_on(&state, owner_id, b).await
    } else {
        switch_off(&state, owner_id, b).await
    };
    if let Err(response) = outcome {
        return response;
    }
    match load_rows(&state.db, owner_id).await {
        Ok(rows) => Json(state_of(b, rows.iter().find(|r| r.name == b.slug))).into_response(),
        Err(e) => internal("reload built-in MCP server", e),
    }
}

async fn switch_on(state: &AppState, owner_id: Uuid, b: &BuiltinMcp) -> Result<(), Response> {
    let (connector, _) = ensure_registered(state, owner_id, b)
        .await
        .map_err(|e| failure(StatusCode::BAD_GATEWAY, "register_failed", e))?;
    share_publicly(state, owner_id, connector.id)
        .await
        .map_err(|e| internal("share built-in MCP server", e))?;
    sync_if_open(state, owner_id, &connector, b).await;
    Ok(())
}

/// Remove the public grant. Users' own connections and agents' access rows are kept, so
/// switching the server back on loses nothing.
async fn switch_off(state: &AppState, owner_id: Uuid, b: &BuiltinMcp) -> Result<(), Response> {
    let Some(connector) = repo::get_owned_connector_by_name(&state.db, owner_id, b.slug)
        .await
        .map_err(|e| internal("look up built-in MCP server", e))?
    else {
        return Ok(());
    };
    match connectors::revoke_share(
        &state.mcp,
        owner_id,
        true,
        connector.id,
        ShareTarget::Public,
    )
    .await
    {
        Ok(()) | Err(McpError::NotFound(_)) => Ok(()),
        Err(e) => Err(internal("unshare built-in MCP server", e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn linear() -> &'static BuiltinMcp {
        BUILTIN_MCP.iter().find(|b| b.slug == "linear").unwrap()
    }

    #[test]
    fn an_unregistered_server_is_off_and_empty() {
        let s = state_of(linear(), None);
        assert!(!s.enabled && !s.registered);
        assert_eq!(s.tool_count, i64::from(linear().tool_count));
        assert_eq!(s.logo_url, linear().logo);
    }

    #[test]
    fn a_registered_server_is_on_only_while_shared() {
        let mut row = ConnectorRow {
            name: "linear".into(),
            shared: true,
            tool_count: 90,
            agents_using: 2,
        };
        let on = state_of(linear(), Some(&row));
        assert!(on.enabled && on.registered);
        assert_eq!(on.tool_count, 90);
        assert_eq!(on.agents_using, 2);
        row.shared = false;
        let off = state_of(linear(), Some(&row));
        assert!(!off.enabled && off.registered);
    }

    #[test]
    fn the_catalog_count_stands_in_until_a_sync_has_found_tools() {
        let unsynced = ConnectorRow {
            name: "linear".into(),
            shared: true,
            tool_count: 0,
            agents_using: 0,
        };
        let s = state_of(linear(), Some(&unsynced));
        assert_eq!(s.tool_count, i64::from(linear().tool_count));
    }

    #[test]
    fn register_input_carries_no_credential_and_the_catalog_logo() {
        for b in BUILTIN_MCP {
            let input = register_input(b);
            assert!(
                input.headers.is_none(),
                "{} must carry no static header",
                b.slug
            );
            assert!(input.basic_username.is_none() && input.basic_password.is_none());
            assert_eq!(
                input.logo_url.as_deref(),
                Some(b.logo),
                "{} takes its logo from the catalog",
                b.slug
            );
            assert_eq!(input.auth_type, b.auth_type);
            assert_eq!(input.oauth_scopes.as_deref(), b.oauth_scopes);
        }
    }
}
