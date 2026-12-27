//! Service layer — thin wrappers over the `nasiko-mcp-gateway` crate.
//!
//! Each function forwards already-extracted identity + plain values into the
//! crate (where all logic and SQL live) and returns its result. Handlers do
//! axum extraction + ACL; the crate does the work; this is the seam between them
//! (and what `ee/` reuses).

use serde_json::{Value, json};
use uuid::Uuid;

use crate::state::AppState;
use nasiko_mcp_gateway::McpError;

type R<T> = Result<T, McpError>;

pub mod catalog {
    use super::*;
    pub use nasiko_mcp_gateway::catalog::ComposioMetadata;
    use nasiko_mcp_gateway::catalog::{self, CreateComposioInput};

    /// Owned form of a composio registration request.
    pub struct ComposioReg {
        pub toolkit: String,
        pub use_composio_managed: bool,
        pub client_id: Option<String>,
        pub client_secret: Option<String>,
        pub scopes: Option<Vec<String>>,
        pub display_name: Option<String>,
        pub description: Option<String>,
        pub logo_url: Option<String>,
    }

    pub async fn get_catalog(s: &AppState, user: Uuid) -> R<Value> {
        catalog::get_catalog_view(&s.mcp, user).await
    }
    pub async fn list_toolkits(s: &AppState, user: Uuid) -> R<Value> {
        catalog::list_toolkits_view(&s.mcp, user).await
    }
    pub async fn create_composio(s: &AppState, r: &ComposioReg) -> R<Value> {
        catalog::create_composio_connector(
            &s.mcp,
            CreateComposioInput {
                toolkit: &r.toolkit,
                use_composio_managed: r.use_composio_managed,
                client_id: r.client_id.as_deref(),
                client_secret: r.client_secret.as_deref(),
                scopes: r.scopes.as_deref(),
                display_name: r.display_name.as_deref(),
                description: r.description.as_deref(),
                logo_url: r.logo_url.as_deref(),
            },
        )
        .await
    }
    pub async fn list_composio(s: &AppState) -> R<Value> {
        catalog::list_composio_connectors_view(&s.mcp).await
    }
    pub async fn delete_composio(s: &AppState, id: Uuid) -> R<()> {
        catalog::delete_composio_connector(&s.mcp, id).await
    }
    pub async fn update_composio(s: &AppState, id: Uuid, meta: ComposioMetadata) -> R<Value> {
        catalog::update_composio_metadata(&s.mcp, id, meta).await
    }
}

pub mod connect {
    use super::*;
    use nasiko_mcp_gateway::connect;
    pub use nasiko_mcp_gateway::connect::{ConnectInput, ConnectOutcome, DisconnectOutcome};
    use nasiko_mcp_gateway::oauth::CallbackOutcome;

    pub async fn connect(s: &AppState, user: Uuid, input: ConnectInput) -> R<ConnectOutcome> {
        let outcome = connect::connect_service(&s.mcp, user, input).await?;
        // The connector list counts synced tools, so fill an empty catalog now rather than
        // leaving it at 0 until an agent first loads the connector.
        if let ConnectOutcome::Connected { connector_id, .. } = &outcome {
            tokio::spawn(nasiko_mcp_gateway::permissions::sync_catalog_if_empty(
                s.mcp.clone(),
                user,
                *connector_id,
            ));
        }
        Ok(outcome)
    }
    pub async fn list_connections(s: &AppState, user: Uuid) -> R<Value> {
        connect::list_connections_view(&s.mcp, user).await
    }
    pub async fn disconnect(s: &AppState, user: Uuid, connector_id: Uuid) -> R<DisconnectOutcome> {
        connect::disconnect(&s.mcp, user, connector_id).await
    }
    pub async fn composio_callback(
        s: &AppState,
        user: Option<Uuid>,
        connector_id: Option<Uuid>,
        success_url: Option<String>,
    ) -> CallbackOutcome {
        connect::handle_composio_callback(&s.mcp, user, connector_id, success_url).await
    }
}

pub mod connectors {
    use super::*;
    use nasiko_mcp_gateway::connectors;
    pub use nasiko_mcp_gateway::connectors::{
        NewConnectorInput, PrivateNetworkAccess, ShareRights, ShareTarget, UpdateConnectorInput,
    };

    pub async fn list(s: &AppState, user: Uuid) -> R<Value> {
        connectors::list_connectors_view(&s.mcp, user).await
    }
    pub async fn list_managed(s: &AppState, caller: Uuid, rights: ShareRights) -> R<Value> {
        connectors::list_managed_connectors_view(&s.mcp, caller, rights).await
    }
    pub async fn get(s: &AppState, user: Uuid, rights: ShareRights, id: Uuid) -> R<Value> {
        connectors::get_connector_view(&s.mcp, user, rights, id).await
    }
    pub async fn create(
        s: &AppState,
        owner: Uuid,
        access: PrivateNetworkAccess,
        input: NewConnectorInput,
    ) -> R<Value> {
        let c = connectors::register_connector(&s.mcp, owner, input, access).await?;
        Ok(connectors::connector_dto(&c))
    }
    pub async fn update(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
        input: UpdateConnectorInput,
        access: PrivateNetworkAccess,
    ) -> R<Value> {
        let c = connectors::update_connector(&s.mcp, caller, rights, id, input, access).await?;
        Ok(connectors::connector_dto(&c))
    }
    pub async fn probe(s: &AppState, url: &str, access: PrivateNetworkAccess) -> R<Value> {
        connectors::probe_connector_view(&s.mcp, url, access).await
    }
    /// Deletes the connector and returns its owner.
    pub async fn delete(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
    ) -> R<Option<Uuid>> {
        let connector = connectors::authorize_delete(&s.mcp, caller, rights, id).await?;
        if connector.source_kind == nasiko_mcp_gateway::repo::SourceKind::UploadedBuild {
            crate::mcp::build::destroy_uploaded_connector_container(&s.runtime, id).await;
        }
        connectors::delete_connector(&s.mcp, &connector).await?;
        Ok(connector.owner_id)
    }
    pub async fn share(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
        target: ShareTarget,
    ) -> R<Value> {
        connectors::share_connector(&s.mcp, caller, rights, id, target).await
    }
    pub async fn revoke(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
        target: ShareTarget,
    ) -> R<()> {
        connectors::revoke_share(&s.mcp, caller, rights, id, target).await
    }
    pub async fn list_shares(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        shows_emails: bool,
        id: Uuid,
    ) -> R<Value> {
        connectors::list_shares_view(&s.mcp, caller, rights, shows_emails, id).await
    }
    pub async fn search_share_targets(
        s: &AppState,
        claims: crate::auth::Claims,
        q: &str,
    ) -> R<Value> {
        // OSS: `org_visible_user_ids` defaults to `None` → unscoped. EE: members
        // are restricted to their own team/department, so the share picker can't
        // enumerate usernames across org boundaries (matches the platform's own
        // user directory). Non-uuid ids (shouldn't happen) are dropped.
        let identity: nasiko_auth::Identity = claims.into();
        let visible_ids = s.auth.org_visible_user_ids(&identity).await.map(|ids| {
            ids.iter()
                .filter_map(|s| Uuid::parse_str(s).ok())
                .collect::<Vec<_>>()
        });
        connectors::search_share_targets_view(&s.mcp, q, visible_ids).await
    }
    /// Exact username → user_id resolution for `share add`/`share remove`,
    /// scoped to the same org visibility as [`search_share_targets`]: a user
    /// outside it reads as no user at all. Where usernames are emails an
    /// unscoped lookup would confirm that an address has an account, and hand
    /// back its id, to a caller who may see nobody else. OSS
    /// (`org_visible_user_ids` = `None`) resolves anyone, as before. Exact
    /// match only, never a substring search.
    pub async fn resolve_share_target(
        s: &AppState,
        claims: crate::auth::Claims,
        username: &str,
    ) -> R<Value> {
        let not_found = || McpError::NotFound(format!("no user found with username '{username}'"));
        let user_id = nasiko_mcp_gateway::repo::resolve_username_to_user_id(&s.mcp.db, username)
            .await?
            .ok_or_else(not_found)?;
        let identity: nasiko_auth::Identity = claims.into();
        if let Some(visible) = s.auth.org_visible_user_ids(&identity).await
            && !visible.contains(&user_id.to_string())
        {
            return Err(not_found());
        }
        Ok(json!({ "user_id": user_id, "username": username }))
    }
    pub async fn list_consumers(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
    ) -> R<Value> {
        connectors::list_consumers_view(&s.mcp, caller, rights, id).await
    }
    /// Share a connector directly with a specific agent (grant_type="agent"),
    /// bypassing `ShareTarget` the same way EE's team/department grants do —
    /// generic `create_share_grant` needs only the raw grant_type/grantee_id.
    pub async fn grant_agent(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
        agent_id: Uuid,
    ) -> R<Value> {
        connectors::create_share_grant(&s.mcp, caller, rights, id, "agent", &agent_id.to_string())
            .await
    }
    pub async fn revoke_agent(
        s: &AppState,
        caller: Uuid,
        rights: ShareRights,
        id: Uuid,
        agent_id: Uuid,
    ) -> R<()> {
        connectors::revoke_share_grant(&s.mcp, caller, rights, id, "agent", &agent_id.to_string())
            .await
    }
    pub async fn pin(s: &AppState, user: Uuid, id: Uuid) -> R<()> {
        connectors::pin_connector_view(&s.mcp, user, id).await
    }
    pub async fn unpin(s: &AppState, user: Uuid, id: Uuid) -> R<()> {
        connectors::unpin_connector_view(&s.mcp, user, id).await
    }
    pub async fn list_pinned(s: &AppState, user: Uuid) -> R<Value> {
        connectors::list_pinned_view(&s.mcp, user).await
    }
    pub async fn list_recent(s: &AppState, user: Uuid) -> R<Value> {
        connectors::list_recent_view(&s.mcp, user).await
    }
}

pub mod credentials {
    use super::*;
    use nasiko_mcp_gateway::credentials;

    pub async fn register(s: &AppState, user: Uuid, connector_id: Uuid, value: &str) -> R<Value> {
        let c = credentials::authorize_connector(&s.mcp, user, connector_id).await?;
        let outcome = credentials::register_credential(&s.mcp, user, &c, value).await?;
        Ok(json!({
            "connector_id": c.id,
            "name": c.name,
            "connected": outcome.verified,
            "error": outcome.error,
        }))
    }
    pub async fn status(s: &AppState, user: Uuid, connector_id: Uuid) -> R<Value> {
        let c = credentials::authorize_connector(&s.mcp, user, connector_id).await?;
        let auth = credentials::credential_status(&s.mcp, connector_id, user).await?;
        Ok(
            json!({ "connector_id": c.id, "name": c.name, "connected": auth.is_some(), "auth_type": auth }),
        )
    }
    pub async fn delete(s: &AppState, user: Uuid, connector_id: Uuid) -> R<()> {
        let c = credentials::authorize_connector(&s.mcp, user, connector_id).await?;
        credentials::delete_credential(&s.mcp, &c, user).await
    }
}

pub mod oauth {
    use super::*;
    pub use nasiko_mcp_gateway::oauth::CallbackOutcome;
    use nasiko_mcp_gateway::{oauth, repo, session};

    pub async fn authorize(
        s: &AppState,
        user: Uuid,
        connector_id: Uuid,
        client_id: Option<String>,
        redirect_url: Option<String>,
    ) -> R<Value> {
        let c = oauth::load_accessible_oauth_connector(&s.mcp, user, connector_id).await?;
        let (id, name) = (c.id, c.name.clone());
        let url = oauth::begin_authorization(&s.mcp, user, c, redirect_url, client_id).await?;
        Ok(json!({ "connector_id": id, "name": name, "authorization_url": url }))
    }
    pub async fn status(s: &AppState, user: Uuid, connector_id: Uuid) -> R<Value> {
        let c = oauth::load_accessible_oauth_connector(&s.mcp, user, connector_id).await?;
        let conn = repo::get_user_connection(&s.mcp.db, user, connector_id).await?;
        let authorized = conn
            .as_ref()
            .and_then(|x| x.encrypted_credential.as_ref())
            .is_some();
        Ok(json!({
            "connector_id": c.id,
            "name": c.name,
            "authorized": authorized,
            "expires_at": conn.as_ref().and_then(|x| x.token_expires_at),
            "scope": conn.and_then(|x| x.scope),
        }))
    }
    pub async fn revoke(s: &AppState, user: Uuid, connector_id: Uuid) -> R<()> {
        oauth::load_accessible_oauth_connector(&s.mcp, user, connector_id).await?;
        if !repo::delete_user_connection(&s.mcp.db, user, connector_id).await? {
            return Err(McpError::NotFound("no token to revoke".into()));
        }
        session::invalidate_session_cache(&s.mcp, user).await;
        Ok(())
    }
    pub async fn callback(
        s: &AppState,
        code: Option<String>,
        state: Option<String>,
        error: Option<String>,
        error_description: Option<String>,
    ) -> CallbackOutcome {
        oauth::handle_callback(&s.mcp, code, state, error, error_description).await
    }
}

pub mod permissions {
    use super::*;
    pub use nasiko_mcp_gateway::permissions::ToolRuleInput;
    use nasiko_mcp_gateway::{UserEntitlement, entitlements, permissions};

    /// The caller's tool entitlement; `Unrestricted` unless an edition restricts it.
    pub async fn entitlement(s: &AppState, user: Uuid) -> R<UserEntitlement> {
        entitlements::load_user_entitlement(&s.mcp, user).await
    }
    pub async fn list_connectors(s: &AppState, user: Uuid, agent: Uuid) -> R<Value> {
        let ent = entitlement(s, user).await?;
        permissions::list_connectors_view(&s.mcp, user, agent, &ent).await
    }
    pub async fn list_caller_connections(s: &AppState, user: Uuid, agent: Uuid) -> R<Value> {
        permissions::list_caller_connections_view(&s.mcp, user, agent).await
    }
    pub async fn set_connector_access(
        s: &AppState,
        user: Uuid,
        agent: Uuid,
        connector: Uuid,
        enabled: bool,
    ) -> R<Value> {
        let ent = entitlement(s, user).await?;
        permissions::set_connector_access_view(&s.mcp, user, agent, connector, enabled, &ent).await
    }
    pub async fn list_connector_tools(
        s: &AppState,
        user: Uuid,
        agent: Uuid,
        connector: Uuid,
    ) -> R<Value> {
        let ent = entitlement(s, user).await?;
        permissions::list_connector_tools_view(&s.mcp, user, agent, connector, &ent).await
    }
    pub async fn list_tool_rules(s: &AppState, user: Uuid, agent: Uuid) -> R<Value> {
        let ent = entitlement(s, user).await?;
        permissions::list_tool_rules_view(&s.mcp, agent, &ent).await
    }
    pub async fn bulk_update_tools(
        s: &AppState,
        user: Uuid,
        agent: Uuid,
        rules: &[ToolRuleInput],
    ) -> R<Value> {
        let ent = entitlement(s, user).await?;
        permissions::bulk_update_tools(&s.mcp, user, agent, rules, &ent).await
    }
    pub async fn reset(s: &AppState, user: Uuid, agent: Uuid) -> R<u64> {
        // A restricted caller cannot see every rule, so a reset would wipe rules
        // for tools they cannot see.
        if entitlement(s, user).await?.is_restricted() {
            return Err(McpError::Forbidden(
                "a tool-restricted user cannot reset an agent's permissions".into(),
            ));
        }
        permissions::reset(&s.mcp, agent).await
    }
}

pub mod webhooks {
    use super::*;
    use nasiko_mcp_gateway::webhooks;
    pub use nasiko_mcp_gateway::webhooks::WebhookOutcome;

    pub fn verify_signature(id: &str, ts: &str, body: &str, sig: &str, secret: &str) -> bool {
        webhooks::verify_signature(id, ts, body, sig, secret)
    }
    pub async fn process(s: &AppState, payload: &Value) -> R<WebhookOutcome> {
        webhooks::process_event(&s.mcp, payload).await
    }
}
