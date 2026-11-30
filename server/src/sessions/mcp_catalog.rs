//! The MCP gateway's connector tools as the event stream shows them (TECH-2026-019 §6, §8): which
//! connector and tool a call is to, what its server says of it, how an administrator classed it,
//! and its input schema, for drawing the call's arguments and judging its risk.
//!
//! It reads the catalog rows the permission gate classes a tool from ([`super::mcp_tools`]), through
//! the gate's own connector lookup and the one reading of a row both share
//! ([`tool_inputs`](nasiko_mcp_gateway::tool_class::tool_inputs)), so what a card shows is the class
//! the gate held the call to. Nothing here decides anything: a lookup that fails shows the call as
//! one that could not be looked up, and approving a call never depends on it.

use async_trait::async_trait;
use nasiko_mcp_gateway::tool_class::tool_inputs;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::mcp_tools::enabled_connector;
use crate::coding::args::McpFacts;
use crate::coding::mcp_facts::{McpCatalog, ToolFacts};
use crate::coding::modes::mcp_call::connector_tool;

/// Largest input schema kept, as the text it is stored as, in bytes. A server can store any
/// schema; a larger one is read as none, so a turn never loads or draws one that big.
pub const SCHEMA_CAP: i64 = 64 * 1024;

/// One turn's catalog: the tools of the connectors enabled for its agent.
pub struct GatewayCatalog {
    pub db: PgPool,
    pub agent_id: Uuid,
}

#[async_trait]
impl McpCatalog for GatewayCatalog {
    async fn describe(&self, name: &str) -> Option<ToolFacts> {
        let (prefix, tool) = connector_tool(name)?;
        let connector_id = match enabled_connector(&self.db, self.agent_id, prefix).await {
            Ok(found) => found?,
            Err(e) => {
                tracing::warn!(error = %e, tool = %name, "could not find the MCP tool's connector; showing the call as unknown");
                return None;
            }
        };
        match tool_row(&self.db, connector_id, tool).await {
            Ok(row) => row.map(ToolRow::into_facts),
            Err(e) => {
                tracing::warn!(error = %e, tool = %name, "could not read the MCP tool's catalog row; showing the call as unknown");
                None
            }
        }
    }
}

/// What one tool is described from. The tool's own columns are `NULL` when the connector has no
/// row for it (a tool its server never listed).
#[derive(sqlx::FromRow)]
struct ToolRow {
    server: String,
    hints_trusted: bool,
    annotations: Option<Value>,
    class_override: Option<String>,
    input_schema: Option<Value>,
}

impl ToolRow {
    fn into_facts(self) -> ToolFacts {
        let (hints, class_override) =
            tool_inputs(self.annotations.as_ref(), self.class_override.as_deref());
        ToolFacts {
            facts: McpFacts {
                server: self.server,
                trusted: self.hints_trusted,
                hints,
                class_override,
            },
            schema: self.input_schema,
        }
    }
}

/// The connector's name and trust, and the tool's row when it has one: one query. A schema over
/// [`SCHEMA_CAP`] is not read out.
async fn tool_row(db: &PgPool, connector_id: Uuid, tool: &str) -> sqlx::Result<Option<ToolRow>> {
    sqlx::query_as(
        "SELECT COALESCE(NULLIF(c.display_name, ''), c.name) AS server, c.hints_trusted, \
                t.annotations, t.class_override, \
                CASE WHEN octet_length(t.input_schema::text) <= $3 THEN t.input_schema END \
                    AS input_schema \
         FROM mcp_connectors c \
         LEFT JOIN mcp_connector_tools t ON t.connector_id = c.id AND t.tool_name = $2 \
         WHERE c.id = $1",
    )
    .bind(connector_id)
    .bind(tool)
    .bind(SCHEMA_CAP)
    .fetch_optional(db)
    .await
}
