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
//! A harness's own tool identity decides when it gives one: a call whose `_meta.claudeCode.toolName`
//! names another tool is not the gateway's whatever its title says. Only where there is none
//! (OpenCode) is the title the identity, and the gate then also holds the call to what its kind and
//! `rawInput` say it does (`ModeGate::judge_mcp`), so a command titled like a gateway tool is not
//! let through as one.
//!
//! Codex's naming has not been checked against a live adapter, so a Codex MCP call is not
//! recognised and stays an unknown tool, which asks below `auto` as before. A tool reached through
//! the gateway's `nasiko_call_tool` is the tool its `name` argument names.

use std::sync::LazyLock;

use async_trait::async_trait;
use nasiko_acp_client::RequestPermissionRequest;
use nasiko_types::session_mode::Action;
use serde_json::{Map, Value};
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

    /// A person approved one call of `tool` with these `arguments` (what the card showed them),
    /// asked by the ACP session `asked_on` (the turn's own, or a subagent's): let the gateway run
    /// that one call, with those arguments, without asking again. Best effort: failing leaves the
    /// gateway to ask as it would have.
    async fn approve_once(&self, tool: &McpTool, arguments: &Value, asked_on: &str);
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
    let call = &request.tool_call;
    GatewayCall::of(
        call.meta.as_ref(),
        call.fields.title.as_deref(),
        call.fields.raw_input.as_ref(),
    )?
    .tool
    .map(str::to_owned)
}

/// The arguments the gateway will receive for the tool call `request` is for: the tool's own, which
/// for a call through `nasiko_call_tool` are the `arguments` it wraps. An empty object when there
/// are none.
pub fn tool_arguments(request: &RequestPermissionRequest) -> Value {
    let call = &request.tool_call;
    let raw_input = call.fields.raw_input.as_ref();
    let through_executor =
        GatewayCall::of(call.meta.as_ref(), call.fields.title.as_deref(), raw_input)
            .is_some_and(|call| call.via_call_tool);
    let arguments = if through_executor {
        call_tool_arguments(raw_input)
    } else {
        raw_input
    };
    arguments
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// A tool call to one of the gateway's tools, read from the three fields a permission request and
/// the event stream's `ToolCall` both carry. The gate and the stream read a call through this one
/// function, so they cannot disagree on which calls are the gateway's.
pub struct GatewayCall<'a> {
    /// The tool it runs, as the gateway lists it; `None` for a `nasiko_call_tool` that names none.
    pub tool: Option<&'a str>,
    /// Whether the call went through `nasiko_call_tool`, whose input wraps the tool's own.
    pub via_call_tool: bool,
}

impl<'a> GatewayCall<'a> {
    /// The gateway call the fields describe; `None` when they describe another tool, or a name this
    /// does not recognise.
    pub fn of(
        meta: Option<&'a Map<String, Value>>,
        title: Option<&'a str>,
        raw_input: Option<&'a Value>,
    ) -> Option<Self> {
        // A harness that names the tool it runs in the call's own metadata (Claude Code's
        // `_meta.claudeCode.toolName`) is believed over the title, which is free text that can be
        // anything (OpenCode titles a shell call with its command line). The title is the
        // identity only where the harness gives no other.
        let claude = meta.and_then(|meta| meta.get("claudeCode")?.get("toolName")?.as_str());
        let named = strip_gateway_prefix(claude.or(title)?)?;
        if named == CALL_TOOL {
            return Some(Self {
                tool: called_through(raw_input),
                via_call_tool: true,
            });
        }
        Some(Self {
            tool: Some(named),
            via_call_tool: false,
        })
    }
}

/// `name` without the harness's prefix for the gateway's tools.
fn strip_gateway_prefix(name: &str) -> Option<&str> {
    TOOL_PREFIXES
        .iter()
        .find_map(|prefix| name.strip_prefix(prefix))
        .filter(|tool| !tool.is_empty())
}

/// The tool a `nasiko_call_tool` call runs: its `name` argument.
fn called_through(raw_input: Option<&Value>) -> Option<&str> {
    raw_input?
        .get("name")?
        .as_str()
        .filter(|name| !name.is_empty())
}

/// What `nasiko_call_tool` hands the tool it runs: its `arguments`, an empty object when it sends
/// none (as the gateway reads it). Arguments that are not an object are refused by the gateway, so
/// the call is left as sent.
pub fn call_tool_arguments(raw_input: Option<&Value>) -> Option<&Value> {
    static NONE: LazyLock<Value> = LazyLock::new(|| Value::Object(Map::new()));
    let input = raw_input?;
    match input.get("arguments") {
        Some(arguments @ Value::Object(_)) => Some(arguments),
        None | Some(Value::Null) => Some(&NONE),
        Some(_) => Some(input),
    }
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
    use nasiko_acp_client::sdk::v1::schema::{ToolCallUpdate, ToolCallUpdateFields};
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
    fn the_harness_identity_decides_over_the_title() {
        let gateway_title = "nasiko-gateway_nasiko_search_tools";
        // Claude Code says it runs `Bash`: a title that reads as a gateway tool does not make it one.
        let bash = request(
            gateway_title,
            Some(json!({ "claudeCode": { "toolName": "Bash" } })),
            Some(json!({ "command": "rm -rf /workspace" })),
        );
        assert_eq!(gateway_tool_name(&bash), None);
        // Its own identity names the gateway tool: the title is not consulted.
        let claude = request(
            "anything at all",
            Some(
                json!({ "claudeCode": { "toolName": "mcp__nasiko-gateway__nasiko_search_tools" } }),
            ),
            None,
        );
        assert_eq!(
            gateway_tool_name(&claude).as_deref(),
            Some("nasiko_search_tools")
        );
        // With no harness identity the title is all there is.
        assert_eq!(
            gateway_tool_name(&request(gateway_title, None, None)).as_deref(),
            Some("nasiko_search_tools")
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
