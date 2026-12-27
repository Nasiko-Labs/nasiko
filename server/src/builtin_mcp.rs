//! Built-in MCP catalog: boot seeding, and the Settings routes that switch a server on or off.
//!
//! Each server in [`BUILTIN_MCP`] is a connector owned by the first superuser and shared
//! publicly, so every user sees it and connects with their own sign-in or key. Only a row in
//! `mcp_builtin_connectors` makes a connector a built-in, and that row holds the admin's switch:
//! a connector of the same name an admin made themselves is never taken over, shared or hidden.
//! Boot registers a server it has not seen, and shares again one that is on but lost its public
//! grant (a share that failed); one an admin switched off stays off. Boot never fails: a vendor
//! being down is logged and retried at the next boot, or when an admin switches the server on.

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
use nasiko_mcp_gateway::builtin_catalog::{self, BUILTIN_MCP, BuiltinMcp};
use nasiko_mcp_gateway::connectors::{self, NewConnectorInput, ShareTarget};
use nasiko_mcp_gateway::error::McpError;
use nasiko_mcp_gateway::repo::{self, McpConnector};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tracing::{info, warn};
use uuid::Uuid;

use crate::auth::rbac::require_workspace_admin;
use crate::seed_connectors::{first_superuser, sync_tools};
use crate::state::AppState;

/// Registrations in flight at once at boot.
const SEED_CONCURRENCY: usize = 4;
/// Upper bound of the random wait before boot seeding, so workspaces restarted together do not
/// all call a vendor in the same second.
const MAX_BOOT_JITTER_MS: u64 = 5_000;

pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/settings/mcp-catalog", get(list_catalog))
        .route("/settings/mcp-catalog/{slug}", put(update_server))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_workspace_admin,
        ))
}

/// One built-in as the Settings page shows it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct BuiltinState {
    pub slug: &'static str,
    pub display_name: &'static str,
    pub description: &'static str,
    pub logo_url: &'static str,
    pub auth_type: &'static str,
    /// Switched on and shared with everyone.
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
    slug: String,
    /// Switched on and still carrying the public grant.
    enabled: bool,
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
        enabled: row.is_some_and(|r| r.enabled),
        registered: row.is_some(),
        tool_count: row
            .map(|r| r.tool_count)
            .filter(|n| *n > 0)
            .unwrap_or(i64::from(b.tool_count)),
        agents_using: row.map_or(0, |r| r.agents_using),
    }
}

async fn load_rows(db: &PgPool) -> Result<Vec<ConnectorRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT b.slug, \
                b.enabled AND EXISTS (SELECT 1 FROM mcp_connector_grants g \
                        WHERE g.connector_id = c.id AND g.grant_type = 'public') AS enabled, \
                (SELECT count(*) FROM mcp_connector_tools t WHERE t.connector_id = c.id) AS tool_count, \
                (SELECT count(*) FROM mcp_agent_connector_access a \
                 WHERE a.connector_id = c.id AND a.enabled) AS agents_using \
         FROM mcp_builtin_connectors b JOIN mcp_connectors c ON c.id = b.connector_id",
    )
    .fetch_all(db)
    .await
}

/// A built-in's row in `mcp_builtin_connectors`: its connector and the admin's switch.
#[derive(Debug, sqlx::FromRow)]
struct Mark {
    connector_id: Uuid,
    enabled: bool,
}

async fn mark_of(db: &PgPool, slug: &str) -> Result<Option<Mark>, sqlx::Error> {
    sqlx::query_as("SELECT connector_id, enabled FROM mcp_builtin_connectors WHERE slug = $1")
        .bind(slug)
        .fetch_optional(db)
        .await
}

/// Record `connector_id` as the built-in `slug`, switched on.
async fn mark(db: &PgPool, slug: &str, connector_id: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO mcp_builtin_connectors (slug, connector_id) VALUES ($1, $2) \
         ON CONFLICT (slug) DO NOTHING",
    )
    .bind(slug)
    .bind(connector_id)
    .execute(db)
    .await
    .map(|_| ())
}

async fn set_enabled(db: &PgPool, slug: &str, enabled: bool) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE mcp_builtin_connectors SET enabled = $2, updated_at = now() WHERE slug = $1",
    )
    .bind(slug)
    .bind(enabled)
    .execute(db)
    .await
    .map(|_| ())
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

/// A built-in's connector, and whether an admin has it on.
struct Builtin {
    connector: McpConnector,
    enabled: bool,
    registered_now: bool,
}

#[derive(Debug, thiserror::Error)]
enum RegisterError {
    /// The owner has a connector of the built-in's name that is not the built-in; it is never taken over.
    #[error("a connector named '{0}' that is not the built-in already exists")]
    NameTaken(&'static str),
    #[error(transparent)]
    Mcp(#[from] McpError),
}

impl From<sqlx::Error> for RegisterError {
    fn from(e: sqlx::Error) -> Self {
        Self::Mcp(e.into())
    }
}

/// Whether an owner's connector named for `b` may become the built-in: a server at the catalog's URL
/// that is already shared with everyone (a `SEED_CONNECTORS` entry, or a built-in seeded before
/// built-ins were recorded). A private one is the admin's own and is left alone.
fn adoptable(c: &McpConnector, b: &BuiltinMcp, shared_with_everyone: bool) -> bool {
    shared_with_everyone && is_server_at(&c.provider_type, c.url.as_deref(), b)
}

/// An `mcp_server` at `b`'s catalog URL (ignoring case and a trailing slash).
fn is_server_at(provider_type: &str, url: Option<&str>, b: &BuiltinMcp) -> bool {
    provider_type == "mcp_server"
        && url
            .and_then(builtin_catalog::for_url)
            .is_some_and(|found| found.slug == b.slug)
}

/// The built-in's connector: the recorded one, else an adoptable one of its name, else a new
/// registration.
async fn ensure_registered(
    state: &AppState,
    owner_id: Uuid,
    b: &'static BuiltinMcp,
) -> Result<Builtin, RegisterError> {
    if let Some(m) = mark_of(&state.db, b.slug).await?
        && let Some(connector) = repo::get_connector_by_id(&state.db, m.connector_id).await?
    {
        return Ok(Builtin {
            connector,
            enabled: m.enabled,
            registered_now: false,
        });
    }
    if let Some(existing) = repo::get_owned_connector_by_name(&state.db, owner_id, b.slug).await? {
        let shared = repo::is_public_connector(&state.db, existing.id).await?;
        if !adoptable(&existing, b, shared) {
            return Err(RegisterError::NameTaken(b.slug));
        }
        mark(&state.db, b.slug, existing.id).await?;
        return Ok(Builtin {
            connector: existing,
            enabled: true,
            registered_now: false,
        });
    }
    let created = connectors::register_connector(
        &state.mcp,
        owner_id,
        register_input(b),
        // The built-in catalog is code, and every entry is a public https URL.
        connectors::PrivateNetworkAccess::Allowed,
    )
    .await?;
    mark(&state.db, b.slug, created.id).await?;
    Ok(Builtin {
        connector: created,
        enabled: true,
        registered_now: true,
    })
}

async fn share_publicly(
    state: &AppState,
    owner_id: Uuid,
    connector_id: Uuid,
) -> Result<(), McpError> {
    connectors::share_connector(
        &state.mcp,
        owner_id,
        connectors::ShareRights::all(true),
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

/// Bring an existing built-in's connector up to the catalog: its logo and scopes.
async fn refresh_existing(state: &AppState, connector_id: Uuid, b: &BuiltinMcp) {
    if let Err(e) = refresh_logo(&state.db, connector_id, b.logo).await {
        warn!(connector = b.slug, %e, "built-in MCP server logo not stored");
    }
    if let Some(scopes) = b.oauth_scopes
        && let Err(e) = fill_missing_scopes(&state.db, connector_id, scopes).await
    {
        warn!(connector = b.slug, %e, "built-in MCP server scopes not stored");
    }
}

/// Share a switched-on built-in that has no public grant: a new registration, or one whose share
/// failed at an earlier boot.
async fn share_if_missing(state: &AppState, owner_id: Uuid, connector_id: Uuid, b: &BuiltinMcp) {
    match repo::is_public_connector(&state.db, connector_id).await {
        Ok(true) => {}
        Ok(false) => match share_publicly(state, owner_id, connector_id).await {
            Ok(()) => info!(connector = b.slug, "built-in MCP server shared"),
            Err(e) => {
                warn!(connector = b.slug, %e, "built-in MCP server not shared, retrying next boot")
            }
        },
        Err(e) => warn!(connector = b.slug, %e, "built-in MCP server share not checked"),
    }
}

async fn seed_one(state: &AppState, owner_id: Uuid, b: &'static BuiltinMcp) {
    match ensure_registered(state, owner_id, b).await {
        Ok(builtin) => {
            if builtin.registered_now {
                info!(connector = b.slug, "built-in MCP server registered");
            } else {
                refresh_existing(state, builtin.connector.id, b).await;
            }
            if builtin.enabled {
                share_if_missing(state, owner_id, builtin.connector.id, b).await;
            }
            sync_if_open(state, owner_id, &builtin.connector, b).await;
        }
        Err(e @ RegisterError::NameTaken(_)) => {
            warn!(connector = b.slug, %e, "built-in MCP server not registered, leaving the existing connector alone")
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
    let rows = match load_rows(&state.db).await {
        Ok(rows) => rows,
        Err(e) => return internal("list built-in MCP servers", e),
    };
    let servers: Vec<BuiltinState> = BUILTIN_MCP
        .iter()
        .map(|b| state_of(b, rows.iter().find(|r| r.slug == b.slug)))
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
    match load_rows(&state.db).await {
        Ok(rows) => Json(state_of(b, rows.iter().find(|r| r.slug == b.slug))).into_response(),
        Err(e) => internal("reload built-in MCP server", e),
    }
}

async fn switch_on(
    state: &AppState,
    owner_id: Uuid,
    b: &'static BuiltinMcp,
) -> Result<(), Response> {
    let builtin = ensure_registered(state, owner_id, b)
        .await
        .map_err(|e| match e {
            RegisterError::NameTaken(_) => failure(
                StatusCode::CONFLICT,
                "name_taken",
                format!("{e}; rename or delete it to use the built-in"),
            ),
            RegisterError::Mcp(e) => failure(StatusCode::BAD_GATEWAY, "register_failed", e),
        })?;
    set_enabled(&state.db, b.slug, true)
        .await
        .map_err(|e| internal("switch on built-in MCP server", e))?;
    share_publicly(state, owner_id, builtin.connector.id)
        .await
        .map_err(|e| internal("share built-in MCP server", e))?;
    sync_if_open(state, owner_id, &builtin.connector, b).await;
    Ok(())
}

/// Record the switch as off, which takes the server out of everyone's reach, then remove the
/// public grant. Users' own connections and agents' access rows are kept, so switching the server
/// back on loses nothing.
async fn switch_off(state: &AppState, owner_id: Uuid, b: &BuiltinMcp) -> Result<(), Response> {
    let Some(m) = mark_of(&state.db, b.slug)
        .await
        .map_err(|e| internal("look up built-in MCP server", e))?
    else {
        return Ok(());
    };
    set_enabled(&state.db, b.slug, false)
        .await
        .map_err(|e| internal("switch off built-in MCP server", e))?;
    match connectors::revoke_share(
        &state.mcp,
        owner_id,
        connectors::ShareRights::all(true),
        m.connector_id,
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
    fn a_registered_server_shows_its_switch() {
        let mut row = ConnectorRow {
            slug: "linear".into(),
            enabled: true,
            tool_count: 90,
            agents_using: 2,
        };
        let on = state_of(linear(), Some(&row));
        assert!(on.enabled && on.registered);
        assert_eq!(on.tool_count, 90);
        assert_eq!(on.agents_using, 2);
        row.enabled = false;
        let off = state_of(linear(), Some(&row));
        assert!(!off.enabled && off.registered);
    }

    #[test]
    fn the_catalog_count_stands_in_until_a_sync_has_found_tools() {
        let unsynced = ConnectorRow {
            slug: "linear".into(),
            enabled: true,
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

    #[test]
    fn only_a_server_at_the_catalog_url_can_stand_for_a_built_in() {
        assert!(is_server_at(
            "mcp_server",
            Some("https://MCP.linear.app/mcp/"),
            linear()
        ));
        assert!(!is_server_at(
            "mcp_server",
            Some("https://linear.internal/mcp"),
            linear()
        ));
        assert!(
            !is_server_at("mcp_server", None, linear()),
            "an upload still building"
        );
        assert!(!is_server_at(
            "composio",
            Some("https://mcp.linear.app/mcp"),
            linear()
        ));
        assert!(!is_server_at(
            "mcp_server",
            Some("https://mcp.notion.com/mcp"),
            linear()
        ));
    }
}
