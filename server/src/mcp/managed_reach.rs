//! A workspace manager uses every custom connector they manage: each person still signs in
//! with their own credentials (`mcp_user_connections`), so reaching a connector shares no login.

use std::sync::Arc;

use async_trait::async_trait;
use nasiko_auth::{AuthService, Identity};
use nasiko_mcp_gateway::Result;
use nasiko_mcp_gateway::authorizer::ConnectorAuthorizer;
use nasiko_mcp_gateway::repo::{McpConnector, SWITCHED_OFF_BUILTIN};
use nasiko_mcp_gateway::types::{AccessReason, OrgGrantConsumer};
use sqlx::PgPool;
use uuid::Uuid;

/// Wraps an edition's authorizer: a user who manages every user's resources also reaches
/// every custom connector. Everyone else gets the inner answer unchanged.
pub struct ManagedConnectorAuthorizer {
    inner: Arc<dyn ConnectorAuthorizer>,
    auth: Arc<dyn AuthService>,
}

impl ManagedConnectorAuthorizer {
    pub fn wrap(
        inner: Arc<dyn ConnectorAuthorizer>,
        auth: Arc<dyn AuthService>,
    ) -> Arc<dyn ConnectorAuthorizer> {
        Arc::new(Self { inner, auth })
    }

    /// Read live, as `acl::manages_all` is; a failed lookup is a no.
    async fn manages_all(&self, db: &PgPool, user_id: Uuid) -> bool {
        let is_superuser =
            match sqlx::query_scalar::<_, bool>("SELECT is_superuser FROM users WHERE id = $1")
                .bind(user_id)
                .fetch_optional(db)
                .await
            {
                Ok(Some(su)) => su,
                Ok(None) => return false,
                Err(e) => {
                    tracing::warn!(%e, %user_id, "manager check for connector reach failed");
                    return false;
                }
            };
        if is_superuser {
            return true;
        }
        let identity = Identity {
            user_id: user_id.to_string(),
            username: String::new(),
            is_superuser,
        };
        self.auth.manages_all_resources(&identity).await
    }

    async fn custom_connectors(&self, db: &PgPool, active_only: bool) -> Result<Vec<McpConnector>> {
        let sql = format!(
            "SELECT * FROM mcp_connectors c WHERE c.provider_type = 'mcp_server' \
             AND (NOT $1 OR c.is_active = true) AND NOT {SWITCHED_OFF_BUILTIN} ORDER BY c.name"
        );
        Ok(sqlx::query_as::<_, McpConnector>(&sql)
            .bind(active_only)
            .fetch_all(db)
            .await?)
    }

    async fn with_managed(
        &self,
        db: &PgPool,
        user_id: Uuid,
        mut reached: Vec<McpConnector>,
        active_only: bool,
    ) -> Result<Vec<McpConnector>> {
        if !self.manages_all(db, user_id).await {
            return Ok(reached);
        }
        for c in self.custom_connectors(db, active_only).await? {
            if !reached.iter().any(|r| r.id == c.id) {
                reached.push(c);
            }
        }
        Ok(reached)
    }
}

#[async_trait]
impl ConnectorAuthorizer for ManagedConnectorAuthorizer {
    async fn can_access_connector(
        &self,
        db: &PgPool,
        user_id: Uuid,
        connector_id: Uuid,
    ) -> Result<bool> {
        if self
            .inner
            .can_access_connector(db, user_id, connector_id)
            .await?
        {
            return Ok(true);
        }
        if !self.manages_all(db, user_id).await {
            return Ok(false);
        }
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM mcp_connectors c WHERE c.id = $1 \
             AND c.provider_type = 'mcp_server' AND NOT {SWITCHED_OFF_BUILTIN})"
        );
        Ok(sqlx::query_scalar::<_, bool>(&sql)
            .bind(connector_id)
            .fetch_one(db)
            .await?)
    }

    async fn list_accessible_connectors(
        &self,
        db: &PgPool,
        user_id: Uuid,
    ) -> Result<Vec<McpConnector>> {
        let reached = self.inner.list_accessible_connectors(db, user_id).await?;
        self.with_managed(db, user_id, reached, false).await
    }

    async fn list_accessible_mcp_connectors(
        &self,
        db: &PgPool,
        user_id: Uuid,
    ) -> Result<Vec<McpConnector>> {
        let reached = self
            .inner
            .list_accessible_mcp_connectors(db, user_id)
            .await?;
        self.with_managed(db, user_id, reached, true).await
    }

    async fn list_access_reasons(
        &self,
        db: &PgPool,
        connector: &McpConnector,
    ) -> Result<Vec<AccessReason>> {
        self.inner.list_access_reasons(db, connector).await
    }

    async fn list_org_grant_consumers(
        &self,
        db: &PgPool,
        connector_id: Uuid,
    ) -> Result<(Vec<OrgGrantConsumer>, Vec<OrgGrantConsumer>)> {
        self.inner.list_org_grant_consumers(db, connector_id).await
    }
}
