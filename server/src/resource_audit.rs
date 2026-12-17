//! Recording a change someone made to a resource they do not own.
//!
//! Handlers call [`crate::acl::audit_change`] after such a change succeeds. The
//! open-source wiring is [`NoResourceAudit`], which records nothing; a
//! distribution with an audit trail replaces it on [`crate::state::AppState`] at
//! its composition root.

use async_trait::async_trait;
use uuid::Uuid;

/// The kind of resource that was changed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceKind {
    Agent,
    McpConnector,
    CustomProvider,
    InfraCluster,
}

impl ResourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::McpConnector => "mcp_connector",
            Self::CustomProvider => "custom_provider",
            Self::InfraCluster => "infra_cluster",
        }
    }
}

/// One change by someone other than the resource's owner.
#[derive(Debug, Clone)]
pub struct ResourceChange {
    pub actor: Uuid,
    pub kind: ResourceKind,
    pub resource_id: Uuid,
    /// `None` when the resource has no recorded owner.
    pub owner_id: Option<Uuid>,
    /// What was done, such as `agent.update` or `agent.delete`.
    pub action: &'static str,
}

#[async_trait]
pub trait ResourceAudit: Send + Sync {
    /// Best effort: the change has already happened, so a failure is logged,
    /// never returned.
    async fn changed(&self, change: ResourceChange);
}

/// The open-source wiring: nothing is recorded.
pub struct NoResourceAudit;

#[async_trait]
impl ResourceAudit for NoResourceAudit {
    async fn changed(&self, _change: ResourceChange) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_have_stable_names() {
        assert_eq!(ResourceKind::Agent.as_str(), "agent");
        assert_eq!(ResourceKind::McpConnector.as_str(), "mcp_connector");
        assert_eq!(ResourceKind::CustomProvider.as_str(), "custom_provider");
        assert_eq!(ResourceKind::InfraCluster.as_str(), "infra_cluster");
    }
}
