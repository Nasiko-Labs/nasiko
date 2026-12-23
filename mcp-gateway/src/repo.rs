//! Data layer — every `sqlx` query against the v2 `mcp_*` tables.
//!
//! Functions take a `&PgPool`, return typed rows or `Result`, and never
//! encrypt/decrypt, call HTTP, or touch Redis. Credential columns are opaque
//! strings (already encrypted by the caller). Row structs deliberately do NOT
//! derive `Serialize`, so a route can never accidentally serialize a secret.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::Result;
use crate::types::PUBLIC_GRANTEE;

// ─── Row types ──────────────────────────────────────────────────────────────

/// Where a `mcp_server`-provider connector's `url` came from. Backed by the
/// Postgres enum `mcp_connector_source_kind` (038_mcp_connector_uploads.sql) —
/// a real enum type, unlike `provider_type`/`auth_type` (plain TEXT + CHECK),
/// so it needs `sqlx::Type` for `SELECT *` to decode it automatically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, sqlx::Type)]
#[sqlx(type_name = "mcp_connector_source_kind", rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum SourceKind {
    /// A user typed in the URL of a server already running somewhere else.
    /// The default for every pre-existing row and every Composio row.
    #[default]
    ExternalUrl,
    /// The platform built this connector's container from uploaded source; its
    /// `url` was resolved via `ContainerRuntime::endpoint()`, never user-typed.
    UploadedBuild,
    /// A platform-owned backend served by the control plane itself (loopback),
    /// `provider_type = 'system'`. Exempt from the SSRF guard, tools are
    /// exposed un-prefixed (`credentials::build_server_config`,
    /// `router::route_tool`), never user-deletable.
    System,
}

/// One connector — either a Composio toolkit or a custom MCP server.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpConnector {
    pub id: Uuid,
    pub provider_type: String,
    pub owner_id: Option<Uuid>,
    pub name: String,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub description: Option<String>,
    /// The backend's own `initialize.instructions`, harvested at probe time
    /// (`connectors::probe_initialize`) and forwarded verbatim by the
    /// gateway's own `initialize` (`protocol::handle_initialize`). Distinct
    /// from `description` — see `0054_workspace.sql`'s doc comment.
    pub instructions: Option<String>,
    // composio-only
    pub auth_config_id: Option<String>,
    pub auth_scheme: Option<String>,
    pub use_composio_managed: Option<bool>,
    // mcp_server-only
    pub url: Option<String>,
    pub transport: Option<String>,
    pub auth_type: Option<String>,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<Value>,
    pub is_active: Option<bool>,
    pub oauth_authorization_endpoint: Option<String>,
    pub oauth_token_endpoint: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    /// Explicit scope that replaces discovery's scope selection when set.
    pub oauth_scopes: Option<String>,
    /// `None`: discovery decides whether to send RFC 8707 `resource`;
    /// `Some(true)` always sends the connector URL, `Some(false)` never does.
    pub oauth_send_resource: Option<bool>,
    pub source_kind: SourceKind,
    /// A `provider_type = 'system'` connector with this true is enabled for every
    /// agent by default — unioned into each agent's enabled set at the gateway's
    /// sole [`crate::permissions::PermissionContext`] builder
    /// (`load_permission_context`), unless the agent has an `mcp_agent_connector_access`
    /// row switching it off. Non-system rows carry it as `false` and it has no effect on them.
    pub auto_enable: bool,
    // uploaded_build-only
    pub build_status: Option<String>,
    pub container_image_tag: Option<String>,
    // mcp_server-only — connector-level setup progress for the URL-connect
    // flow (`None` for composio, and for mcp_server rows created before this
    // column existed).
    pub setup_status: Option<String>,
    pub setup_error: Option<String>,
    /// The URL is on a private network the operator opened (`MCP_PRIVATE_NETWORKS`):
    /// reached through the private client, and only an admin may set or change it
    /// (`0138_mcp_connector_private_network.sql`).
    pub private_network: bool,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl McpConnector {
    pub fn is_composio(&self) -> bool {
        self.provider_type == "composio"
    }
    pub fn is_mcp_server(&self) -> bool {
        self.provider_type == "mcp_server"
    }
    /// NULL is_active (composio rows) is treated as active.
    pub fn active(&self) -> bool {
        self.is_active.unwrap_or(true)
    }
    /// True once OAuth endpoints are discovered and a client is registered.
    pub fn oauth_configured(&self) -> bool {
        self.oauth_authorization_endpoint.is_some()
            && self.oauth_token_endpoint.is_some()
            && self.oauth_client_id.is_some()
    }
    /// True only for a platform-built-and-deployed MCP server — see
    /// `SourceKind::UploadedBuild`'s doc comment. One of the SSRF-guard
    /// `trusted` split's two inputs (`credentials::build_server_config`
    /// ORs this with `provider_type == "system"` — a platform-owned
    /// loopback backend is trusted for the same "url was never
    /// user-supplied" reason, just via a different column) and the
    /// delete/destroy-container fix.
    pub fn is_uploaded_build(&self) -> bool {
        self.source_kind == SourceKind::UploadedBuild
    }
}

/// Insert input for [`create_connector`].
#[derive(Debug, Clone, Default)]
pub struct NewConnector {
    pub provider_type: String,
    pub owner_id: Option<Uuid>,
    pub name: String,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub description: Option<String>,
    /// See [`McpConnector::instructions`]'s doc comment.
    pub instructions: Option<String>,
    pub auth_config_id: Option<String>,
    pub auth_scheme: Option<String>,
    pub use_composio_managed: Option<bool>,
    pub url: Option<String>,
    pub transport: Option<String>,
    pub auth_type: Option<String>,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<Value>,
    pub is_active: Option<bool>,
    /// Defaults to `ExternalUrl` (matches the column's own DB default) — every
    /// pre-existing caller (`register_connector`) sets this explicitly rather
    /// than relying on the derived `Default`, so it's never ambiguous at a
    /// call site which kind of row is being created.
    pub source_kind: SourceKind,
    /// See [`McpConnector::auto_enable`]. Defaults to `false` (matches the
    /// column's own DB default); only a `provider_type = 'system'` registration
    /// that wants default-on-for-every-agent behaviour sets it true.
    pub auto_enable: bool,
    /// `Some("pending")` for a freshly queued `uploaded_build` connector;
    /// `None` for every `external_url`/composio row (column is nullable).
    pub build_status: Option<String>,
    /// See [`McpConnector::oauth_scopes`]; already trimmed, empty is `None`.
    pub oauth_scopes: Option<String>,
    /// See [`McpConnector::oauth_send_resource`].
    pub oauth_send_resource: Option<bool>,
    /// See [`McpConnector::private_network`].
    pub private_network: bool,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpConnectorGrant {
    pub id: Uuid,
    pub connector_id: Uuid,
    pub grant_type: String,
    pub grantee_id: String,
    pub granted_by: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpConnectorTool {
    pub id: Uuid,
    pub connector_id: Uuid,
    pub tool_name: String,
    pub description: Option<String>,
    pub input_schema: Option<Value>,
    pub default_stance: String,
    pub last_synced_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpUserConnection {
    pub id: Uuid,
    pub user_id: Uuid,
    pub connector_id: Uuid,
    pub status: String,
    pub connected_account_id: Option<String>,
    pub redirect_url: Option<String>,
    pub oauth_url: Option<String>,
    pub encrypted_credential: Option<String>,
    pub encrypted_refresh_token: Option<String>,
    pub token_expires_at: Option<DateTime<Utc>>,
    pub scope: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpComposioSession {
    pub id: Uuid,
    pub user_id: Uuid,
    pub composio_session_id: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct McpAgentConnectorAccess {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub connector_id: Uuid,
    pub enabled: bool,
    pub tool_rules: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// An active Composio connection joined to its toolkit name (connector name).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ComposioActiveConn {
    pub connector_id: Uuid,
    pub toolkit: String,
    pub connected_account_id: String,
}

// ─── Connectors ───────────────────────────────────────────────────────────────

pub async fn create_connector(db: &PgPool, c: &NewConnector) -> Result<McpConnector> {
    let row = sqlx::query_as::<_, McpConnector>(
        r#"INSERT INTO mcp_connectors
             (provider_type, owner_id, name, display_name, logo_url, description,
              instructions, auth_config_id, auth_scheme, use_composio_managed,
              url, transport, auth_type, url_param_name, credential_header_name,
              headers, is_active, source_kind, auto_enable, build_status,
              oauth_scopes, oauth_send_resource, private_network)
           VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,
                   $21,$22,$23)
           RETURNING *"#,
    )
    .bind(&c.provider_type)
    .bind(c.owner_id)
    .bind(&c.name)
    .bind(&c.display_name)
    .bind(&c.logo_url)
    .bind(&c.description)
    .bind(&c.instructions)
    .bind(&c.auth_config_id)
    .bind(&c.auth_scheme)
    .bind(c.use_composio_managed)
    .bind(&c.url)
    .bind(&c.transport)
    .bind(&c.auth_type)
    .bind(&c.url_param_name)
    .bind(&c.credential_header_name)
    .bind(&c.headers)
    .bind(c.is_active)
    .bind(c.source_kind)
    .bind(c.auto_enable)
    .bind(&c.build_status)
    .bind(&c.oauth_scopes)
    .bind(c.oauth_send_resource)
    .bind(c.private_network)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Whether the connector is shared with everyone (an admin's public grant).
pub async fn is_public_connector(db: &PgPool, id: Uuid) -> Result<bool> {
    let public = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS(
               SELECT 1 FROM mcp_connector_grants
               WHERE connector_id = $1 AND grant_type = 'public' AND grantee_id = '*'
           )"#,
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(public)
}

pub async fn get_connector_by_id(db: &PgPool, id: Uuid) -> Result<Option<McpConnector>> {
    let row = sqlx::query_as::<_, McpConnector>("SELECT * FROM mcp_connectors WHERE id = $1")
        .bind(id)
        .fetch_optional(db)
        .await?;
    Ok(row)
}

/// A Composio connector by toolkit slug (its `name`).
pub async fn get_composio_connector_by_name(
    db: &PgPool,
    name: &str,
) -> Result<Option<McpConnector>> {
    let row = sqlx::query_as::<_, McpConnector>(
        "SELECT * FROM mcp_connectors WHERE provider_type = 'composio' AND name = $1",
    )
    .bind(name)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn list_composio_connectors(db: &PgPool) -> Result<Vec<McpConnector>> {
    let rows = sqlx::query_as::<_, McpConnector>(
        "SELECT * FROM mcp_connectors WHERE provider_type = 'composio' ORDER BY name",
    )
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Show or hide a platform Composio toolkit. The row stays, so connected accounts and
/// permission rules survive a hide; a hidden toolkit just stops being offered or served.
pub async fn set_composio_active(db: &PgPool, id: Uuid, active: bool) -> Result<()> {
    sqlx::query(
        "UPDATE mcp_connectors SET is_active = $2 WHERE id = $1 AND provider_type = 'composio'",
    )
    .bind(id)
    .bind(active)
    .execute(db)
    .await?;
    Ok(())
}

/// The toolkit slugs (lowercase) of the platform Composio toolkits switched off in
/// Settings. A user's account on a hidden toolkit stays connected on Composio's side, so
/// every Composio call path has to refuse these explicitly.
pub async fn list_hidden_composio_toolkits(db: &PgPool) -> Result<HashSet<String>> {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT lower(name) FROM mcp_connectors \
         WHERE provider_type = 'composio' AND is_active = false",
    )
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Point a platform Composio toolkit at a new auth config (one in the project a newly
/// saved key belongs to) and expire its users' connections, whose accounts live in the
/// old project, so each user reconnects against the new one.
pub async fn rebind_composio_connector(db: &PgPool, id: Uuid, auth_config_id: &str) -> Result<()> {
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE mcp_connectors SET auth_config_id = $2 WHERE id = $1 AND provider_type = 'composio'",
    )
    .bind(id)
    .bind(auth_config_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("UPDATE mcp_user_connections SET status = 'EXPIRED' WHERE connector_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// A user-owned connector by name (used for collision checks / auto-register).
pub async fn get_owned_connector_by_name(
    db: &PgPool,
    owner_id: Uuid,
    name: &str,
) -> Result<Option<McpConnector>> {
    let row = sqlx::query_as::<_, McpConnector>(
        "SELECT * FROM mcp_connectors WHERE owner_id = $1 AND name = $2",
    )
    .bind(owner_id)
    .bind(name)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

/// A user-owned connector already pointing at `url` (ignoring a trailing
/// slash) — lets `connect --url` reuse an existing registration instead of
/// always minting a duplicate connector at the same address. If more than one
/// already exists at this URL (e.g. from earlier auth-type testing), picks
/// the oldest deterministically rather than an arbitrary DB-ordered row.
pub async fn get_owned_connector_by_url(
    db: &PgPool,
    owner_id: Uuid,
    url: &str,
) -> Result<Option<McpConnector>> {
    let row = sqlx::query_as::<_, McpConnector>(
        "SELECT * FROM mcp_connectors WHERE owner_id = $1 AND rtrim(url, '/') = rtrim($2, '/') \
         ORDER BY created_at ASC LIMIT 1",
    )
    .bind(owner_id)
    .bind(url)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

/// SQL for "the row `c` is a built-in server an admin switched off" (`mcp_builtin_connectors`). Such a
/// row is out of reach of everyone, its owner and anyone holding another grant included. Only the
/// marker row makes a connector a built-in, so an admin's own connector of the same name or URL is
/// never matched.
pub const SWITCHED_OFF_BUILTIN: &str = "EXISTS (SELECT 1 FROM mcp_builtin_connectors off_b \
     WHERE off_b.connector_id = c.id AND NOT off_b.enabled)";

/// The connectors among `ids` that are the platform's copy of a built-in server.
pub async fn builtin_connector_ids(db: &PgPool, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
    let rows: Vec<Uuid> = sqlx::query_scalar(
        "SELECT connector_id FROM mcp_builtin_connectors WHERE connector_id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

/// Every connector the user can reach (Layer 1): composio ∪ owned ∪ granted.
pub async fn list_accessible_connectors(db: &PgPool, user_id: Uuid) -> Result<Vec<McpConnector>> {
    let sql = format!(
        r#"SELECT * FROM mcp_connectors c
           WHERE ( (c.provider_type = 'composio' AND COALESCE(c.is_active, true))
              OR c.owner_id = $1
              OR EXISTS (
                   SELECT 1 FROM mcp_connector_grants g
                   WHERE g.connector_id = c.id
                     AND ( (g.grant_type = 'user'   AND g.grantee_id = $1::text)
                        OR (g.grant_type = 'public' AND g.grantee_id = '*') )
                 ) )
             AND NOT {SWITCHED_OFF_BUILTIN}
           ORDER BY c.provider_type, c.name"#,
    );
    let rows = sqlx::query_as::<_, McpConnector>(&sql)
        .bind(user_id)
        .fetch_all(db)
        .await?;
    Ok(rows)
}

/// Accessible custom (mcp_server) and system connectors — for building generic
/// backends. `system` rows are included alongside `mcp_server` rows: a system
/// connector is inserted (by a later task) with a public grant, so it reaches
/// every user through the exact same grant-based visibility path a shared
/// `mcp_server` connector does — never a special case here.
pub async fn list_accessible_mcp_connectors(
    db: &PgPool,
    user_id: Uuid,
) -> Result<Vec<McpConnector>> {
    let sql = format!(
        r#"SELECT * FROM mcp_connectors c
           WHERE c.provider_type IN ('mcp_server', 'system') AND c.is_active = true
             AND ( c.owner_id = $1
                OR EXISTS (
                     SELECT 1 FROM mcp_connector_grants g
                     WHERE g.connector_id = c.id
                       AND ( (g.grant_type = 'user'   AND g.grantee_id = $1::text)
                          OR (g.grant_type = 'public' AND g.grantee_id = '*') )
                   ) )
             AND NOT {SWITCHED_OFF_BUILTIN}
           ORDER BY c.name"#,
    );
    let rows = sqlx::query_as::<_, McpConnector>(&sql)
        .bind(user_id)
        .fetch_all(db)
        .await?;
    Ok(rows)
}

/// Ids of the `system` connectors with `auto_enable = true` that `agent_id`'s
/// `PUBLIC`-granted `system` connectors — the default-on set the gateway unions
/// into this agent's enabled connectors at
/// [`crate::permissions::load_permission_context`].
///
/// Keyed on `agent_id` (not a request user id) on purpose: the permission
/// context is cached per agent (`mcp:perm:{agent_id}`), so its inputs must be a
/// pure function of the agent, independent of who is calling through it.
///
/// Default-on therefore requires a **public** grant specifically — not the
/// broader owner/user reachability [`list_accessible_mcp_connectors`] uses — so
/// "default-on for every agent" is true for every *user* too, matching the
/// intended model (a `system` connector that should instead be opt-in per agent
/// ships `auto_enable = false` and rides the normal `mcp_agent_connector_access`
/// path). This keeps the agent-keyed enabled set a pure membership flag that
/// never diverges from per-user reachability. It is not the sole guard against
/// cross-user exposure: the tools an agent actually sees come from the
/// request-user-scoped server list ([`list_accessible_mcp_connectors`] via
/// `build_generic_servers`) and a `user_id`-keyed manifest cache, so a connector
/// a caller cannot reach yields no server config and nothing to route regardless
/// of this flag. Requiring a public grant here is enforced intent plus
/// defense-in-depth. The agent-liveness join drops a deleted/absent agent to the
/// empty set; `is_active = false` rows are excluded, matching the live-server build.
pub async fn list_auto_enabled_system_connector_ids(
    db: &PgPool,
    agent_id: Uuid,
) -> Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        r#"SELECT c.id
           FROM mcp_connectors c
           JOIN agents a ON a.id = $1 AND a.deleted_at IS NULL
           WHERE c.provider_type = 'system'
             AND c.auto_enable = true
             AND c.is_active = true
             AND EXISTS (
                   SELECT 1 FROM mcp_connector_grants g
                   WHERE g.connector_id = c.id
                     AND g.grant_type = 'public'
                     AND g.grantee_id = '*'
                 )"#,
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

/// True when `user_id` owns `agent_id` or holds a direct `user` grant on it.
/// Public-only access does not count: such agents need approval to read the
/// user's workspace (see `protocol::workspace_read_needs_approval`).
pub async fn agent_owned_or_granted(db: &PgPool, agent_id: Uuid, user_id: Uuid) -> Result<bool> {
    let ok = sqlx::query_scalar::<_, bool>(
        r#"SELECT EXISTS (
             SELECT 1 FROM agents a
             WHERE a.id = $1 AND a.deleted_at IS NULL
               AND (a.owner_id = $2
                    OR EXISTS (SELECT 1 FROM agent_grants g
                               WHERE g.agent_id = a.id
                                 AND g.grant_type = 'user'
                                 AND g.grantee_id = $2::text)))"#,
    )
    .bind(agent_id)
    .bind(user_id)
    .fetch_one(db)
    .await?;
    Ok(ok)
}

pub async fn list_coding_agent_owner_toolkit_ids(db: &PgPool, agent_id: Uuid) -> Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        r#"SELECT uc.connector_id
           FROM agents a
           JOIN mcp_user_connections uc ON uc.user_id = a.owner_id
           JOIN mcp_connectors c ON c.id = uc.connector_id
           WHERE a.id = $1
             AND a.deleted_at IS NULL
             AND a.coding_agent_integration_id IS NOT NULL
             AND c.provider_type = 'composio'
             AND COALESCE(c.is_active, true)
             AND uc.status = 'ACTIVE'
             AND uc.connected_account_id IS NOT NULL"#,
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

/// Connectors owned by the user (custom servers they registered).
pub async fn list_owned_connectors(db: &PgPool, owner_id: Uuid) -> Result<Vec<McpConnector>> {
    let rows = sqlx::query_as::<_, McpConnector>(
        "SELECT * FROM mcp_connectors WHERE owner_id = $1 ORDER BY name",
    )
    .bind(owner_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Layer 1 check for a single connector.
pub async fn can_access_connector(db: &PgPool, user_id: Uuid, connector_id: Uuid) -> Result<bool> {
    let sql = format!(
        r#"SELECT EXISTS (
             SELECT 1 FROM mcp_connectors c
             WHERE c.id = $2 AND (
                 (c.provider_type = 'composio' AND COALESCE(c.is_active, true))
                 OR c.owner_id = $1
                 OR EXISTS (
                      SELECT 1 FROM mcp_connector_grants g
                      WHERE g.connector_id = c.id
                        AND ( (g.grant_type = 'user'   AND g.grantee_id = $1::text)
                           OR (g.grant_type = 'public' AND g.grantee_id = '*') )
                    )
             ) AND NOT {SWITCHED_OFF_BUILTIN}
           )"#,
    );
    let ok = sqlx::query_scalar::<_, bool>(&sql)
        .bind(user_id)
        .bind(connector_id)
        .fetch_one(db)
        .await?;
    Ok(ok)
}

/// Partial-update input for [`update_connector`]. `None` fields are left unchanged.
#[derive(Debug, Clone, Default)]
pub struct UpdateConnector {
    pub name: Option<String>,
    pub url: Option<String>,
    pub transport: Option<String>,
    pub auth_type: Option<String>,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<Value>,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub is_active: Option<bool>,
    /// An empty string clears the override (see [`update_connector`]).
    pub oauth_scopes: Option<String>,
    /// `None` leaves it unchanged; `Some(None)` resets to NULL (discovery decides).
    pub oauth_send_resource: Option<Option<bool>>,
    /// Set whenever `url` is: what the new URL was classified as.
    pub private_network: Option<bool>,
}

/// Partial-update a connector. Uses COALESCE so omitted (`None`) fields keep
/// their current value.
pub async fn update_connector<'e>(
    db: impl sqlx::PgExecutor<'e>,
    id: Uuid,
    u: &UpdateConnector,
) -> Result<McpConnector> {
    let row = sqlx::query_as::<_, McpConnector>(
        r#"UPDATE mcp_connectors SET
             name = COALESCE($2, name),
             url = COALESCE($3, url),
             transport = COALESCE($4, transport),
             auth_type = COALESCE($5, auth_type),
             url_param_name = COALESCE($6, url_param_name),
             credential_header_name = COALESCE($7, credential_header_name),
             headers = COALESCE($8, headers),
             description = COALESCE($9, description),
             display_name = COALESCE($10, display_name),
             logo_url = COALESCE($11, logo_url),
             is_active = COALESCE($12, is_active),
             oauth_scopes = CASE WHEN $13::text IS NULL THEN oauth_scopes
                                 ELSE NULLIF(BTRIM($13::text), '') END,
             oauth_send_resource = CASE WHEN $15 THEN $14 ELSE oauth_send_resource END,
             private_network = COALESCE($16, private_network)
           WHERE id = $1
           RETURNING *"#,
    )
    .bind(id)
    .bind(&u.name)
    .bind(&u.url)
    .bind(&u.transport)
    .bind(&u.auth_type)
    .bind(&u.url_param_name)
    .bind(&u.credential_header_name)
    .bind(&u.headers)
    .bind(&u.description)
    .bind(&u.display_name)
    .bind(&u.logo_url)
    .bind(u.is_active)
    .bind(&u.oauth_scopes)
    .bind(u.oauth_send_resource.flatten())
    .bind(u.oauth_send_resource.is_some())
    .bind(u.private_network)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Set a connector's setup progress for the URL-connect flow (`register_connector`
/// on creation, `credentials::register_credential`/`oauth::handle_callback` on
/// completion or failure). Never touches `build_status` — that's the separate
/// upload-flow column.
pub async fn set_connector_setup_status(
    db: &PgPool,
    connector_id: Uuid,
    status: &str,
    error: Option<&str>,
) -> Result<()> {
    sqlx::query("UPDATE mcp_connectors SET setup_status = $2, setup_error = $3 WHERE id = $1")
        .bind(connector_id)
        .bind(status)
        .bind(error)
        .execute(db)
        .await?;
    Ok(())
}

/// Drops every user's saved connection to a connector and the credentials stored on it
/// (static headers, OAuth client and endpoints), so none reaches a URL its owner did not set.
/// Everyone reconnects; `setup_status` goes back to `pending` (`active` for `auth_type = none`).
/// Runs on the caller's transaction, so it lands only with the change that called for it.
pub async fn forget_connector_credentials(
    tx: &mut sqlx::PgConnection,
    id: Uuid,
    auth_type: &str,
) -> Result<()> {
    sqlx::query("DELETE FROM mcp_user_connections WHERE connector_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        r#"UPDATE mcp_connectors
           SET headers = NULL, oauth_authorization_endpoint = NULL, oauth_token_endpoint = NULL,
               oauth_client_id = NULL, oauth_client_secret = NULL,
               setup_status = $2, setup_error = NULL
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(if auth_type == "none" {
        "active"
    } else {
        "pending"
    })
    .execute(&mut *tx)
    .await?;
    Ok(())
}

pub async fn update_connector_oauth_config(
    db: &PgPool,
    id: Uuid,
    authorization_endpoint: &str,
    token_endpoint: &str,
    client_id: Option<&str>,
    client_secret: Option<&str>,
) -> Result<()> {
    sqlx::query(
        r#"UPDATE mcp_connectors
           SET oauth_authorization_endpoint = $2, oauth_token_endpoint = $3,
               oauth_client_id = $4, oauth_client_secret = $5
           WHERE id = $1"#,
    )
    .bind(id)
    .bind(authorization_endpoint)
    .bind(token_endpoint)
    .bind(client_id)
    .bind(client_secret)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn delete_connector(db: &PgPool, id: Uuid) -> Result<bool> {
    let res = sqlx::query("DELETE FROM mcp_connectors WHERE id = $1")
        .bind(id)
        .execute(db)
        .await?;
    Ok(res.rows_affected() > 0)
}

// ─── Grants ─────────────────────────────────────────────────────────────────

/// Upserts a grant, returning it alongside whether this was a genuinely new
/// row rather than a repeat of an existing one — Postgres's `xmax = 0` idiom:
/// a row's `xmax` is always 0 immediately after a fresh INSERT, and non-zero
/// once touched by an UPDATE (including the one `ON CONFLICT DO UPDATE`
/// performs here). Callers use this to tell an actual new grant (201) apart
/// from a harmless repeat of one that already existed (200) instead of
/// reporting "granted" every time regardless of which happened.
pub async fn create_grant(
    db: &PgPool,
    connector_id: Uuid,
    grant_type: &str,
    grantee_id: &str,
    granted_by: Uuid,
) -> Result<(McpConnectorGrant, bool)> {
    let row: (Uuid, Uuid, String, String, Option<Uuid>, DateTime<Utc>, bool) = sqlx::query_as(
        r#"INSERT INTO mcp_connector_grants (connector_id, grant_type, grantee_id, granted_by)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (connector_id, grant_type, grantee_id) DO UPDATE SET granted_by = EXCLUDED.granted_by
           RETURNING id, connector_id, grant_type, grantee_id, granted_by, created_at, (xmax = 0) AS was_new"#,
    )
    .bind(connector_id)
    .bind(grant_type)
    .bind(grantee_id)
    .bind(granted_by)
    .fetch_one(db)
    .await?;
    let grant = McpConnectorGrant {
        id: row.0,
        connector_id: row.1,
        grant_type: row.2,
        grantee_id: row.3,
        granted_by: row.4,
        created_at: row.5,
    };
    Ok((grant, row.6))
}

pub async fn list_grants_for_connector(
    db: &PgPool,
    connector_id: Uuid,
) -> Result<Vec<McpConnectorGrant>> {
    let rows = sqlx::query_as::<_, McpConnectorGrant>(
        "SELECT * FROM mcp_connector_grants WHERE connector_id = $1 ORDER BY created_at",
    )
    .bind(connector_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

pub async fn resolve_username_to_user_id(db: &PgPool, username: &str) -> Result<Option<Uuid>> {
    let id = sqlx::query_scalar::<_, Uuid>(
        "SELECT id FROM users WHERE username = $1 AND deleted_at IS NULL",
    )
    .bind(username)
    .fetch_optional(db)
    .await?;
    Ok(id)
}

/// Batched `(username, display_name)` lookup for a set of user ids — so a
/// "who has access" view doesn't need one follow-up query per grantee.
pub async fn resolve_user_labels(
    db: &PgPool,
    ids: &[Uuid],
) -> Result<HashMap<Uuid, (String, Option<String>)>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(Uuid, String, Option<String>)> =
        sqlx::query_as("SELECT id, username, display_name FROM users WHERE id = ANY($1)")
            .bind(ids)
            .fetch_all(db)
            .await?;
    Ok(rows
        .into_iter()
        .map(|(id, username, display_name)| (id, (username, display_name)))
        .collect())
}

/// One `users` row's worth of what [`resolve_user_details`] resolves.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserDetail {
    pub id: Uuid,
    pub username: String,
    pub display_name: Option<String>,
    pub email: Option<String>,
    pub role: Option<String>,
}

/// Like [`resolve_user_labels`], plus `email`/`role` — what `list_access_reasons`
/// needs to render an agent-detail-page-style USER/EMAIL/ROLE/GRANT table.
/// Kept separate rather than widening `resolve_user_labels` itself: that
/// function's other caller (`list_consumers_view`'s user rows and
/// `granted_by` labels) has no use for either column, and every existing
/// call site would have to unpack two fields it throws away.
pub async fn resolve_user_details(db: &PgPool, ids: &[Uuid]) -> Result<HashMap<Uuid, UserDetail>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<UserDetail> = sqlx::query_as(
        "SELECT id, username, display_name, email, role::text FROM users WHERE id = ANY($1)",
    )
    .bind(ids)
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().map(|u| (u.id, u)).collect())
}

/// Search users by username substring, for the "who do I share this with"
/// picker. Username only (never email) — intentionally open to any
/// authenticated caller, not just admins, so it must never leak more than a
/// public-facing identity. `visible_ids` is the optional org-visibility
/// allowlist (`None` = unscoped; `Some(ids)` = restrict to those users;
/// `Some(empty)` = no one). Query wildcards in `q` are escaped so a `%`/`_`
/// can't widen the match.
pub async fn search_users_for_share(
    db: &PgPool,
    q: &str,
    limit: i64,
    visible_ids: Option<&[Uuid]>,
) -> Result<Vec<(Uuid, String, Option<String>)>> {
    let escaped = q
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    match visible_ids {
        Some([]) => Ok(Vec::new()),
        Some(ids) => {
            let rows = sqlx::query_as::<_, (Uuid, String, Option<String>)>(
                r#"SELECT id, username, display_name FROM users
                   WHERE deleted_at IS NULL AND id = ANY($3)
                     AND username ILIKE '%' || $1 || '%' ESCAPE '\'
                   ORDER BY username
                   LIMIT $2"#,
            )
            .bind(&escaped)
            .bind(limit)
            .bind(ids)
            .fetch_all(db)
            .await?;
            Ok(rows)
        }
        None => {
            let rows = sqlx::query_as::<_, (Uuid, String, Option<String>)>(
                r#"SELECT id, username, display_name FROM users
                   WHERE deleted_at IS NULL
                     AND username ILIKE '%' || $1 || '%' ESCAPE '\'
                   ORDER BY username
                   LIMIT $2"#,
            )
            .bind(&escaped)
            .bind(limit)
            .fetch_all(db)
            .await?;
            Ok(rows)
        }
    }
}

/// Revoke a grant AND delete the grantee's connection row for the connector, in
/// one transaction (audited fix #2). Returns true if a grant row was removed.
pub async fn revoke_grant_and_connection(
    db: &PgPool,
    connector_id: Uuid,
    grant_type: &str,
    grantee_id: &str,
) -> Result<bool> {
    let mut tx = db.begin().await?;
    let res = sqlx::query(
        "DELETE FROM mcp_connector_grants WHERE connector_id = $1 AND grant_type = $2 AND grantee_id = $3",
    )
    .bind(connector_id)
    .bind(grant_type)
    .bind(grantee_id)
    .execute(&mut *tx)
    .await?;

    // Only a specific user's connection is removed; a public revoke leaves other
    // users' own connections intact.
    if grant_type == "user"
        && grantee_id != PUBLIC_GRANTEE
        && let Ok(uid) = Uuid::parse_str(grantee_id)
    {
        sqlx::query("DELETE FROM mcp_user_connections WHERE user_id = $1 AND connector_id = $2")
            .bind(uid)
            .bind(connector_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(res.rows_affected() > 0)
}

// ─── User connections ─────────────────────────────────────────────────────────

pub async fn get_user_connection(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
) -> Result<Option<McpUserConnection>> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        "SELECT * FROM mcp_user_connections WHERE user_id = $1 AND connector_id = $2",
    )
    .bind(user_id)
    .bind(connector_id)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn list_user_connections(
    db: &PgPool,
    user_id: Uuid,
    status: Option<&str>,
) -> Result<Vec<McpUserConnection>> {
    let rows = sqlx::query_as::<_, McpUserConnection>(
        r#"SELECT * FROM mcp_user_connections
           WHERE user_id = $1 AND ($2::text IS NULL OR status = $2)
           ORDER BY created_at DESC"#,
    )
    .bind(user_id)
    .bind(status)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Active Composio connections joined to their toolkit (connector name).
pub async fn list_active_composio_connections(
    db: &PgPool,
    user_id: Uuid,
) -> Result<Vec<ComposioActiveConn>> {
    let rows = sqlx::query_as::<_, ComposioActiveConn>(
        r#"SELECT uc.connector_id, c.name AS toolkit, uc.connected_account_id
           FROM mcp_user_connections uc
           JOIN mcp_connectors c ON c.id = uc.connector_id
           WHERE uc.user_id = $1 AND c.provider_type = 'composio'
             AND COALESCE(c.is_active, true)
             AND uc.status = 'ACTIVE' AND uc.connected_account_id IS NOT NULL"#,
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// One agent that has an explicit per-agent override row for a connector — an
/// agent someone has actively configured this connector for. `enabled`/
/// `tool_rules` come straight from the (always-present) override row.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AgentConsumer {
    pub agent_id: Uuid,
    pub agent_name: String,
    pub agent_display_name: Option<String>,
    pub agent_owner_id: Uuid,
    pub owner_username: Option<String>,
    pub enabled: bool,
    pub tool_rules: Value,
}

/// Agents with an explicit `mcp_agent_connector_access` row for this connector.
/// This table is the single source of truth: a row is written when someone enables the
/// connector for the agent and removed on explicit revoke. Querying only this table
/// ensures that an explicitly removed agent stays removed even if its owner
/// still has an active connection.
pub async fn list_configured_agent_consumers(
    db: &PgPool,
    connector_id: Uuid,
) -> Result<Vec<AgentConsumer>> {
    let rows = sqlx::query_as::<_, AgentConsumer>(
        r#"SELECT a.id AS agent_id,
                  a.name AS agent_name,
                  a.display_name AS agent_display_name,
                  a.owner_id AS agent_owner_id,
                  u.username AS owner_username,
                  acc.enabled,
                  acc.tool_rules
           FROM mcp_agent_connector_access acc
           JOIN agents a ON a.id = acc.agent_id AND a.deleted_at IS NULL
           JOIN users u ON u.id = a.owner_id
           WHERE acc.connector_id = $1
           ORDER BY a.name"#,
    )
    .bind(connector_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Store a bearer/basic/url_param credential (status → ACTIVE).
pub async fn upsert_connection_credential(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
    encrypted_credential: &str,
) -> Result<McpUserConnection> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        r#"INSERT INTO mcp_user_connections (user_id, connector_id, status, encrypted_credential)
           VALUES ($1, $2, 'ACTIVE', $3)
           ON CONFLICT (user_id, connector_id) DO UPDATE SET
             status = 'ACTIVE', encrypted_credential = EXCLUDED.encrypted_credential
           RETURNING *"#,
    )
    .bind(user_id)
    .bind(connector_id)
    .bind(encrypted_credential)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Store an OAuth2 token set (status → ACTIVE).
pub async fn upsert_connection_oauth_token(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
    encrypted_access: &str,
    encrypted_refresh: Option<&str>,
    expires_at: Option<DateTime<Utc>>,
    scope: Option<&str>,
) -> Result<McpUserConnection> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        r#"INSERT INTO mcp_user_connections
             (user_id, connector_id, status, encrypted_credential, encrypted_refresh_token, token_expires_at, scope)
           VALUES ($1, $2, 'ACTIVE', $3, $4, $5, $6)
           ON CONFLICT (user_id, connector_id) DO UPDATE SET
             status = 'ACTIVE',
             encrypted_credential = EXCLUDED.encrypted_credential,
             encrypted_refresh_token = EXCLUDED.encrypted_refresh_token,
             token_expires_at = EXCLUDED.token_expires_at,
             scope = EXCLUDED.scope
           RETURNING *"#,
    )
    .bind(user_id)
    .bind(connector_id)
    .bind(encrypted_access)
    .bind(encrypted_refresh)
    .bind(expires_at)
    .bind(scope)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Create/refresh a Composio connection row (status INITIATED, with oauth url).
pub async fn upsert_composio_connection(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
    oauth_url: Option<&str>,
    redirect_url: Option<&str>,
) -> Result<McpUserConnection> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        r#"INSERT INTO mcp_user_connections
             (user_id, connector_id, status, oauth_url, redirect_url)
           VALUES ($1, $2, 'INITIATED', $3, $4)
           ON CONFLICT (user_id, connector_id) DO UPDATE SET
             status = 'INITIATED', oauth_url = EXCLUDED.oauth_url, redirect_url = EXCLUDED.redirect_url
           RETURNING *"#,
    )
    .bind(user_id)
    .bind(connector_id)
    .bind(oauth_url)
    .bind(redirect_url)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Create or update a connection with just a status (no credentials).
/// Used for `auth_type=none` connectors (uploaded MCP servers).
pub async fn upsert_connection(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
    status: &str,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO mcp_user_connections (user_id, connector_id, status)
           VALUES ($1, $2, $3)
           ON CONFLICT (user_id, connector_id) DO UPDATE SET status = EXCLUDED.status"#,
    )
    .bind(user_id)
    .bind(connector_id)
    .bind(status)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn get_connection_by_account_id(
    db: &PgPool,
    account_id: &str,
) -> Result<Option<McpUserConnection>> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        "SELECT * FROM mcp_user_connections WHERE connected_account_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(account_id)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn update_connection_status(
    db: &PgPool,
    id: Uuid,
    status: &str,
) -> Result<Option<McpUserConnection>> {
    let row = sqlx::query_as::<_, McpUserConnection>(
        "UPDATE mcp_user_connections SET status = $2 WHERE id = $1 RETURNING *",
    )
    .bind(id)
    .bind(status)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn update_connection_account_id(db: &PgPool, id: Uuid, account_id: &str) -> Result<()> {
    sqlx::query("UPDATE mcp_user_connections SET connected_account_id = $2 WHERE id = $1")
        .bind(id)
        .bind(account_id)
        .execute(db)
        .await?;
    Ok(())
}

pub async fn delete_user_connection(
    db: &PgPool,
    user_id: Uuid,
    connector_id: Uuid,
) -> Result<bool> {
    let res =
        sqlx::query("DELETE FROM mcp_user_connections WHERE user_id = $1 AND connector_id = $2")
            .bind(user_id)
            .bind(connector_id)
            .execute(db)
            .await?;
    Ok(res.rows_affected() > 0)
}

// ─── Pins ───────────────────────────────────────────────────────────────────

/// Pin a connector for a user (idempotent — pinning an already-pinned
/// connector is a no-op, not an error).
pub async fn pin_connector(db: &PgPool, user_id: Uuid, connector_id: Uuid) -> Result<()> {
    sqlx::query(
        "INSERT INTO mcp_connector_pins (user_id, connector_id) VALUES ($1, $2)
         ON CONFLICT (user_id, connector_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(connector_id)
    .execute(db)
    .await?;
    Ok(())
}

/// Unpin. Returns `false` if it wasn't pinned.
pub async fn unpin_connector(db: &PgPool, user_id: Uuid, connector_id: Uuid) -> Result<bool> {
    let res =
        sqlx::query("DELETE FROM mcp_connector_pins WHERE user_id = $1 AND connector_id = $2")
            .bind(user_id)
            .bind(connector_id)
            .execute(db)
            .await?;
    Ok(res.rows_affected() > 0)
}

/// A user's pinned connector ids, most recently pinned first.
pub async fn list_pinned_connector_ids(db: &PgPool, user_id: Uuid) -> Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        "SELECT connector_id FROM mcp_connector_pins WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

/// "Recent" connector ids for a user, derived from real connect/reconnect
/// activity (`mcp_user_connections.updated_at`) rather than a separate
/// page-view tracking table.
pub async fn list_recent_connector_ids(
    db: &PgPool,
    user_id: Uuid,
    limit: i64,
) -> Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        "SELECT connector_id FROM mcp_user_connections WHERE user_id = $1 ORDER BY updated_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

// ─── Tool catalog ─────────────────────────────────────────────────────────────

/// Replace a connector's synced tool catalog with `tools` (name, description, input_schema).
pub async fn upsert_connector_tools(
    db: &PgPool,
    connector_id: Uuid,
    tools: &[(String, Option<String>, Option<Value>)],
) -> Result<()> {
    let mut tx = db.begin().await?;
    for (name, desc, schema) in tools {
        sqlx::query(
            r#"INSERT INTO mcp_connector_tools (connector_id, tool_name, description, input_schema, last_synced_at)
               VALUES ($1, $2, $3, $4, now())
               ON CONFLICT (connector_id, tool_name) DO UPDATE SET
                 description = EXCLUDED.description,
                 input_schema = EXCLUDED.input_schema,
                 last_synced_at = now()"#,
        )
        .bind(connector_id)
        .bind(name)
        .bind(desc)
        .bind(schema)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

pub async fn list_connector_tools(
    db: &PgPool,
    connector_id: Uuid,
) -> Result<Vec<McpConnectorTool>> {
    let rows = sqlx::query_as::<_, McpConnectorTool>(
        "SELECT * FROM mcp_connector_tools WHERE connector_id = $1 ORDER BY tool_name",
    )
    .bind(connector_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Just the synced tool names for a connector — lean alternative to
/// [`list_connector_tools`] for [`MCPServerConfig::tool_names`]'s exact
/// bare-name-ownership check (`credentials::build_server_config`), which
/// needs nothing else off the row.
///
/// [`MCPServerConfig::tool_names`]: crate::types::MCPServerConfig::tool_names
pub async fn list_connector_tool_names(db: &PgPool, connector_id: Uuid) -> Result<Vec<String>> {
    let rows = sqlx::query_scalar::<_, String>(
        "SELECT tool_name FROM mcp_connector_tools WHERE connector_id = $1 ORDER BY tool_name",
    )
    .bind(connector_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

// ─── Composio sessions ──────────────────────────────────────────────────────

pub async fn get_composio_session(
    db: &PgPool,
    user_id: Uuid,
) -> Result<Option<McpComposioSession>> {
    let row = sqlx::query_as::<_, McpComposioSession>(
        "SELECT * FROM mcp_composio_sessions WHERE user_id = $1",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn upsert_composio_session(
    db: &PgPool,
    user_id: Uuid,
    session_id: &str,
) -> Result<McpComposioSession> {
    let row = sqlx::query_as::<_, McpComposioSession>(
        r#"INSERT INTO mcp_composio_sessions (user_id, composio_session_id)
           VALUES ($1, $2)
           ON CONFLICT (user_id) DO UPDATE SET composio_session_id = EXCLUDED.composio_session_id
           RETURNING *"#,
    )
    .bind(user_id)
    .bind(session_id)
    .fetch_one(db)
    .await?;
    Ok(row)
}

pub async fn delete_composio_session(db: &PgPool, user_id: Uuid) -> Result<bool> {
    let res = sqlx::query("DELETE FROM mcp_composio_sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(db)
        .await?;
    Ok(res.rows_affected() > 0)
}

// ─── Per-agent connector access ─────────────────────────────────────────────

pub async fn get_agent_connector_access(
    db: &PgPool,
    agent_id: Uuid,
) -> Result<Vec<McpAgentConnectorAccess>> {
    let rows = sqlx::query_as::<_, McpAgentConnectorAccess>(
        "SELECT * FROM mcp_agent_connector_access WHERE agent_id = $1",
    )
    .bind(agent_id)
    .fetch_all(db)
    .await?;
    Ok(rows)
}

pub async fn get_agent_connector_access_row(
    db: &PgPool,
    agent_id: Uuid,
    connector_id: Uuid,
) -> Result<Option<McpAgentConnectorAccess>> {
    let row = sqlx::query_as::<_, McpAgentConnectorAccess>(
        "SELECT * FROM mcp_agent_connector_access WHERE agent_id = $1 AND connector_id = $2",
    )
    .bind(agent_id)
    .bind(connector_id)
    .fetch_optional(db)
    .await?;
    Ok(row)
}

pub async fn insert_agent_connector_access_if_absent(
    db: &PgPool,
    agent_id: Uuid,
    connector_id: Uuid,
    enabled: bool,
) -> Result<()> {
    sqlx::query(
        r#"INSERT INTO mcp_agent_connector_access (agent_id, connector_id, enabled, tool_rules)
           VALUES ($1, $2, $3, '[]'::jsonb)
           ON CONFLICT (agent_id, connector_id) DO NOTHING"#,
    )
    .bind(agent_id)
    .bind(connector_id)
    .bind(enabled)
    .execute(db)
    .await?;
    Ok(())
}

pub async fn upsert_agent_connector_access(
    db: &PgPool,
    agent_id: Uuid,
    connector_id: Uuid,
    enabled: bool,
    tool_rules: &Value,
) -> Result<McpAgentConnectorAccess> {
    let row = sqlx::query_as::<_, McpAgentConnectorAccess>(
        r#"INSERT INTO mcp_agent_connector_access (agent_id, connector_id, enabled, tool_rules)
           VALUES ($1, $2, $3, $4)
           ON CONFLICT (agent_id, connector_id) DO UPDATE SET
             enabled = EXCLUDED.enabled, tool_rules = EXCLUDED.tool_rules
           RETURNING *"#,
    )
    .bind(agent_id)
    .bind(connector_id)
    .bind(enabled)
    .bind(tool_rules)
    .fetch_one(db)
    .await?;
    Ok(row)
}

/// Reset an agent to default (all-allowed) — delete all its access rows.
pub async fn delete_all_agent_access(db: &PgPool, agent_id: Uuid) -> Result<u64> {
    let res = sqlx::query("DELETE FROM mcp_agent_connector_access WHERE agent_id = $1")
        .bind(agent_id)
        .execute(db)
        .await?;
    Ok(res.rows_affected())
}

/// Remove a single agent's access to a specific connector.
pub async fn delete_agent_connector_access(
    db: &PgPool,
    agent_id: Uuid,
    connector_id: Uuid,
) -> Result<bool> {
    let res = sqlx::query(
        "DELETE FROM mcp_agent_connector_access WHERE agent_id = $1 AND connector_id = $2",
    )
    .bind(agent_id)
    .bind(connector_id)
    .execute(db)
    .await?;
    Ok(res.rows_affected() > 0)
}

/// Agent ids with an access row for a connector — used to invalidate
/// permission caches before the connector is deleted or a grant revoked.
pub async fn get_agents_for_connector(db: &PgPool, connector_id: Uuid) -> Result<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(
        "SELECT agent_id FROM mcp_agent_connector_access WHERE connector_id = $1",
    )
    .bind(connector_id)
    .fetch_all(db)
    .await?;
    Ok(ids)
}

/// Connectors granted directly to `agent_id` (`grant_type = 'agent'`),
/// independent of who owns that agent — lets an agent use a connector its
/// owner might not otherwise be able to reach. Feeds `list_connectors_view` so
/// the owner can see and enable it for this specific agent.
pub async fn list_agent_granted_connectors(
    db: &PgPool,
    agent_id: Uuid,
) -> Result<Vec<McpConnector>> {
    let rows = sqlx::query_as::<_, McpConnector>(
        r#"SELECT c.* FROM mcp_connectors c
           JOIN mcp_connector_grants g ON g.connector_id = c.id
           WHERE g.grant_type = 'agent' AND g.grantee_id = $1"#,
    )
    .bind(agent_id.to_string())
    .fetch_all(db)
    .await?;
    Ok(rows)
}

/// Does `agent_id` have a direct grant on `connector_id`? Lets whoever manages
/// that agent configure it via `set_connector_access_view` even without their
/// own personal reachability to the connector.
pub async fn agent_has_connector_grant(
    db: &PgPool,
    agent_id: Uuid,
    connector_id: Uuid,
) -> Result<bool> {
    let ok = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM mcp_connector_grants WHERE connector_id = $1 AND grant_type = 'agent' AND grantee_id = $2)",
    )
    .bind(connector_id)
    .bind(agent_id.to_string())
    .fetch_one(db)
    .await?;
    Ok(ok)
}
