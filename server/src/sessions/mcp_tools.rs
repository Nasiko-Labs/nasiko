//! The MCP gateway's tools as a harness turn's permission gate sees them (TECH-2026-019 §6): each
//! classed the way the gateway classes it, and a person's approval of one handed to the gateway, so
//! a tool the session's mode asks about is approved once, in the agent's own permission request,
//! not again when the call reaches the gateway.

use async_trait::async_trait;
use nasiko_mcp_gateway::tool_class::load_call_limits;
use nasiko_types::session_mode::Action;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::coding::modes::mcp_call::{McpTool, McpTools, connector_tool};
use crate::coding::questions::TurnQuestions;

/// One turn's view of the gateway's tools.
pub(crate) struct GatewayMcpTools {
    pub db: PgPool,
    pub agent_id: Uuid,
    pub user_id: Uuid,
    /// The mode the session runs in, which the gateway holds its calls to as well; shared with the
    /// turn's gate, so a mode changed during a background phase classes the next call by it.
    pub mode: crate::coding::modes::gate::ModeLevel,
    /// The turn's flow: the gateway keys an approval by the session this flow belongs to.
    pub flow_id: String,
    pub ttl_days: i64,
    /// Where the approvals handed to the gateway are noted, so the turn retires unused ones.
    pub questions: TurnQuestions,
}

#[async_trait]
impl McpTools for GatewayMcpTools {
    async fn classify(&self, name: &str) -> Option<McpTool> {
        let (prefix, tool) = connector_tool(name)?;
        let connector_id = match enabled_connector(&self.db, self.agent_id, prefix).await {
            Ok(found) => found?,
            Err(e) => {
                tracing::warn!(error = %e, tool = %name, "could not find the MCP tool's connector; asking as for an unknown tool");
                return None;
            }
        };
        let limits = match load_call_limits(
            &self.db,
            self.mode.get(),
            &[connector_id],
            &[tool.to_owned()],
        )
        .await
        {
            Ok(limits) => limits,
            Err(e) => {
                tracing::warn!(error = %e, tool = %name, "could not load the MCP tool's class; asking as for an unknown tool");
                return None;
            }
        };
        Some(McpTool {
            connector_id: Some(connector_id),
            tool: tool.to_owned(),
            action: Action::from(limits.class_of(connector_id, tool).class),
        })
    }

    async fn approve_once(&self, tool: &McpTool, arguments: &Value, asked_on: &str) {
        let Some(connector_id) = tool.connector_id else {
            return;
        };
        let context_id = gateway_context(&self.db, &self.flow_id).await;
        let request = nasiko_hitl::NewToolApproval {
            agent_id: self.agent_id,
            owner_user_id: self.user_id,
            connector_id,
            tool_name: tool.tool.clone(),
            context_id,
            question: json!({
                "connector_id": connector_id,
                "tool_name": tool.tool,
                "message": format!("Tool '{}' was approved in the agent's permission request.", tool.tool),
            }),
        };
        // The grant is for the arguments the person saw, not for the tool in general.
        let arguments_hash = nasiko_hitl::canonical::arguments_hash(arguments);
        match nasiko_hitl::repo::grant_tool_approval_once(
            &self.db,
            request,
            self.user_id,
            &arguments_hash,
            self.ttl_days,
        )
        .await
        {
            Ok(id) => self.questions.record(id, asked_on),
            Err(e) => {
                tracing::warn!(error = %e, tool = %tool.tool, "could not hand the approval to the MCP gateway; it will ask again");
            }
        }
    }
}

/// The connector enabled for `agent_id` whose id starts with `prefix` (the gateway's namespacing
/// of its tools); `None` when there is none, or more than one could be meant.
pub(super) async fn enabled_connector(
    db: &PgPool,
    agent_id: Uuid,
    prefix: &str,
) -> sqlx::Result<Option<Uuid>> {
    let found: Vec<Uuid> = sqlx::query_scalar(
        "SELECT connector_id FROM mcp_agent_connector_access \
         WHERE agent_id = $1 AND enabled \
           AND left(replace(connector_id::text, '-', ''), 16) = lower($2)",
    )
    .bind(agent_id)
    .bind(prefix)
    .fetch_all(db)
    .await?;
    Ok(match found.as_slice() {
        [one] => Some(*one),
        _ => None,
    })
}

/// The context the gateway keys an approval by for a call in `flow_id`: the flow's session, else
/// the flow itself (`nasiko_mcp_gateway::session::resolve_context_id`).
async fn gateway_context(db: &PgPool, flow_id: &str) -> String {
    let session: Option<String> =
        sqlx::query_scalar("SELECT session_id FROM flows WHERE flow_id = $1")
            .bind(flow_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    session.unwrap_or_else(|| flow_id.to_owned())
}
