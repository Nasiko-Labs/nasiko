//! A permission request for one of the MCP gateway's tools: which tool it is, so the gate can hold
//! it to that tool's class (TECH-2026-019 §6) instead of treating it as an unknown tool, and so a
//! person's approval of it also lets the gateway run it without asking a second time.
//!
//! An agent reaches the gateway as the MCP server Nasiko gives it, `nasiko-gateway`, and each
//! harness names that server's tools its own way when it asks permission:
//! - Claude Code: `mcp__nasiko-gateway__<tool>`, in the call's `_meta.claudeCode.toolName` and as
//!   its title;
//! - OpenCode: `nasiko-gateway_<tool>` as its title.
//!
//! Codex's naming has not been checked against a live adapter, so a Codex MCP call is not
//! recognised and stays an unknown tool, which asks below `auto` as before. A tool reached through
//! the gateway's `nasiko_call_tool` is the tool its `name` argument names.

use async_trait::async_trait;
use nasiko_acp_client::RequestPermissionRequest;
use nasiko_types::session_mode::Action;
use serde_json::Value;
use uuid::Uuid;

/// The name Nasiko gives the gateway in the session's MCP servers (`coding::turn`).
pub const GATEWAY_SERVER: &str = "nasiko-gateway";

/// How each harness prefixes the gateway's tools: Claude Code's `mcp__<server>__`, OpenCode's
/// `<server>_`.
const TOOL_PREFIXES: [&str; 2] = ["mcp__nasiko-gateway__", "nasiko-gateway_"];

/// The gateway tool that runs the tool its `name` argument names.
const CALL_TOOL: &str = "nasiko_call_tool";

/// The gateway's own tools that only read: looking tools up, and reading back a result it
/// shortened.
const READ_ONLY_TOOLS: [&str; 2] = ["nasiko_search_tools", "recover_compressed"];

/// A gateway tool a permission request is for, classed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpTool {
    /// The connector it belongs to; `None` for the gateway's own read-only tools.
    pub connector_id: Option<Uuid>,
    /// The tool's own name on its server (what the gateway decides on).
    pub tool: String,
    /// The action its class stands for: `McpRead`, `McpWrite` or `McpDestructive`.
    pub action: Action,
}

/// Looks the gateway's tools up for one turn, and hands a person's approval on to the gateway.
#[async_trait]
pub trait McpTools: Send + Sync {
    /// The tool the agent calls `name` (as the gateway lists it), classed; `None` when it cannot
    /// be told which connector's tool it is, which leaves the call an unknown tool.
    async fn classify(&self, name: &str) -> Option<McpTool>;

    /// A person approved one call of `tool`: let the gateway run that one call without asking
    /// again. Best effort: failing leaves the gateway to ask as it would have.
    async fn approve_once(&self, tool: &McpTool);
}

/// The gateway's own read-only tools, classed without a lookup.
pub fn read_only_tool(name: &str) -> Option<McpTool> {
    READ_ONLY_TOOLS.contains(&name).then(|| McpTool {
        connector_id: None,
        tool: name.to_owned(),
        action: Action::McpRead,
    })
}

/// The gateway tool `request` asks to call, as the gateway lists it; `None` when it is not a
/// gateway tool (or the harness's naming is not one this recognises).
pub fn gateway_tool_name(request: &RequestPermissionRequest) -> Option<String> {
    let fields = &request.tool_call.fields;
    let claude = request
        .tool_call
        .meta
        .as_ref()
        .and_then(|meta| meta.get("claudeCode")?.get("toolName")?.as_str());
    let named = claude
        .into_iter()
        .chain(fields.title.as_deref())
        .find_map(strip_gateway_prefix)?;
    if named == CALL_TOOL {
        return called_through(fields.raw_input.as_ref());
    }
    Some(named.to_owned())
}

/// `name` without the harness's prefix for the gateway's tools.
fn strip_gateway_prefix(name: &str) -> Option<&str> {
    TOOL_PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .filter(|tool| !tool.is_empty())
}

/// The tool a `nasiko_call_tool` call runs: its `name` argument.
fn called_through(raw_input: Option<&Value>) -> Option<String> {
    raw_input?
        .get("name")?
        .as_str()
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

/// The connector prefix and the tool of a gateway tool name, `{prefix}__{tool}` (the gateway's
/// namespacing of a connector's tools: the first 16 hex digits of the connector's id).
pub fn connector_tool(name: &str) -> Option<(&str, &str)> {
    let (prefix, tool) = name.split_once("__")?;
    let is_prefix = prefix.len() == 16 && prefix.bytes().all(|b| b.is_ascii_hexdigit());
    (is_prefix && !tool.is_empty()).then_some((prefix, tool))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_acp_client::sdk::schema::v1::{ToolCallUpdate, ToolCallUpdateFields};
    use serde_json::json;

    fn request(title: &str, meta: Option<Value>, raw: Option<Value>) -> RequestPermissionRequest {
        let mut fields = ToolCallUpdateFields::new().title(title.to_owned());
        if let Some(raw) = raw {
            fields = fields.raw_input(raw);
        }
        let mut call = ToolCallUpdate::new("call_1".to_owned(), fields);
        if let Some(Value::Object(meta)) = meta {
            call = call.meta(meta);
        }
        RequestPermissionRequest::new("ses_1".to_owned(), call, vec![])
    }

    #[test]
    fn each_harness_naming_of_a_gateway_tool_is_recognised() {
        let claude = request(
            "mcp__nasiko-gateway__0123456789abcdef__delete_row",
            Some(
                json!({ "claudeCode": { "toolName": "mcp__nasiko-gateway__0123456789abcdef__delete_row" } }),
            ),
            Some(json!({ "id": 7 })),
        );
        assert_eq!(
            gateway_tool_name(&claude).as_deref(),
            Some("0123456789abcdef__delete_row")
        );
        let opencode = request("nasiko-gateway_0123456789abcdef__delete_row", None, None);
        assert_eq!(
            gateway_tool_name(&opencode).as_deref(),
            Some("0123456789abcdef__delete_row")
        );
    }

    #[test]
    fn a_call_through_nasiko_call_tool_is_the_tool_it_names() {
        let call = request(
            "mcp__nasiko-gateway__nasiko_call_tool",
            None,
            Some(json!({ "name": "0123456789abcdef__delete_row", "arguments": {} })),
        );
        assert_eq!(
            gateway_tool_name(&call).as_deref(),
            Some("0123456789abcdef__delete_row")
        );
        let unnamed = request("mcp__nasiko-gateway__nasiko_call_tool", None, None);
        assert_eq!(gateway_tool_name(&unnamed), None);
    }

    #[test]
    fn a_tool_of_another_server_or_a_harness_tool_is_not_the_gateways() {
        for title in [
            "mcp__other-server__delete_row",
            "Edit /workspace/a.rs",
            "mcp__nasiko-gateway__",
            "nasiko-gatewayX_tool",
        ] {
            assert_eq!(
                gateway_tool_name(&request(title, None, None)),
                None,
                "{title}"
            );
        }
    }

    #[test]
    fn a_connector_tool_name_splits_into_its_prefix_and_tool() {
        assert_eq!(
            connector_tool("0123456789abcdef__delete_row"),
            Some(("0123456789abcdef", "delete_row"))
        );
        // A bare name (a Composio or system tool), or a prefix that is not a connector's.
        assert_eq!(connector_tool("GMAIL_SEND_EMAIL"), None);
        assert_eq!(connector_tool("short__tool"), None);
        assert_eq!(connector_tool("0123456789abcdef__"), None);
    }

    #[test]
    fn the_gateways_own_lookup_tools_are_read_only() {
        assert_eq!(
            read_only_tool("nasiko_search_tools").map(|t| t.action),
            Some(Action::McpRead)
        );
        assert_eq!(read_only_tool("nasiko_connect_toolkit"), None);
        assert_eq!(read_only_tool("nasiko_call_tool"), None);
    }
}
