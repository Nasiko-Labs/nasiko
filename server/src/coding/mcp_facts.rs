//! What the event stream knows of the MCP gateway tool a call goes to (TECH-2026-019 §6, §8).
//!
//! A call to one of the gateway's tools is recognised from its title, its `_meta` and its input,
//! through the same function the permission gate uses ([`GatewayCall::of`]), so the two always
//! agree on which calls are the gateway's.

use async_trait::async_trait;
use serde_json::Value;

use super::args::{McpFacts, McpInfo, McpInput};
use super::modes::mcp_call::{GatewayCall, call_tool_arguments, connector_tool};

/// Where the stream looks an MCP connector tool up: what Nasiko holds of the tool and its server.
/// Implemented over the database for a harness turn; the stream holds only this seam.
#[async_trait]
pub trait McpCatalog: Send + Sync {
    /// The tool the agent calls `name` (as the gateway lists it) described, or `None` when it
    /// cannot be: no connector of that name is enabled for the agent, more than one could be
    /// meant, or the lookup failed (which is logged). Not told apart, because the call is shown
    /// the same way whichever it was.
    async fn describe(&self, name: &str) -> Option<ToolFacts>;
}

/// What the catalog knows of one connector tool.
#[derive(Debug, Clone, PartialEq)]
pub struct ToolFacts {
    pub facts: McpFacts,
    /// The tool's `inputSchema`; `None` when none is stored, or it is too large to keep.
    pub schema: Option<Value>,
}

/// A lookup the stream wants made ([`EventStream::take_lookups`](super::events::EventStream)):
/// the tool a call goes to, by the name the gateway lists it under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLookup {
    pub tool_id: String,
    pub name: String,
}

/// The gateway tool a tool call is, once something in the call has said so. A call's title,
/// `_meta` and input arrive over several updates, and a later one may no longer say it, so what
/// one said stays.
#[derive(Debug)]
pub struct McpCall {
    which: Which,
    standing: Standing,
}

/// Which gateway tool a call is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Which {
    /// The tool it runs, as the gateway lists it; `None` for a `nasiko_call_tool` naming none yet.
    tool: Option<String>,
    /// Whether the call's input wraps the tool's own (`nasiko_call_tool`'s `name` and `arguments`).
    via_call_tool: bool,
}

/// What the stream has found of the call's tool.
#[derive(Debug)]
enum Standing {
    /// Not asked: the call names no connector tool (the gateway's own tools, a Composio tool), or
    /// the lookup has not been wanted yet.
    Unasked,
    /// Asked for this name, no answer yet.
    Pending(String),
    /// Answered.
    Found(Box<ToolFacts>),
    /// Asked for and not answered: no such tool, or the lookup failed.
    Unresolved,
}

impl McpCall {
    /// Fold in what a call's fields say of it now: `known` becomes the call they describe, if they
    /// describe a gateway call. A different tool than before starts again with nothing found.
    /// Whether that changed what is known.
    pub(super) fn read(
        known: &mut Option<Self>,
        meta: Option<&Value>,
        title: Option<&str>,
        raw_input: Option<&Value>,
    ) -> bool {
        let Some(call) = GatewayCall::of(meta.and_then(Value::as_object), title, raw_input) else {
            return false;
        };
        let seen = Which {
            tool: call.tool.map(str::to_owned),
            via_call_tool: call.via_call_tool,
        };
        if known.as_ref().is_some_and(|k| k.which == seen) {
            return false;
        }
        *known = Some(Self {
            which: seen,
            standing: Standing::Unasked,
        });
        true
    }

    /// What the tool is given, from the call's raw input: for `nasiko_call_tool`, the tool's own
    /// arguments rather than the `name` and `arguments` that wrap them.
    pub(super) fn arguments<'a>(&self, raw_input: Option<&'a Value>) -> Option<&'a Value> {
        if self.which.via_call_tool {
            call_tool_arguments(raw_input)
        } else {
            raw_input
        }
    }

    /// The name to look up, once, when the call is to a connector's tool: and from then on it is
    /// pending.
    pub(super) fn lookup_wanted(&mut self) -> Option<String> {
        let name = self.which.tool.as_deref()?;
        if !matches!(self.standing, Standing::Unasked) || connector_tool(name).is_none() {
            return None;
        }
        let name = name.to_owned();
        self.standing = Standing::Pending(name.clone());
        Some(name)
    }

    /// Whether the lookup is asked for and not answered.
    pub(super) fn is_pending(&self) -> bool {
        matches!(self.standing, Standing::Pending(_))
    }

    /// Whether the tool was looked for and not found.
    pub(super) fn is_unresolved(&self) -> bool {
        matches!(self.standing, Standing::Unresolved)
    }

    /// Take in the answer to the lookup for `name`. `false` when no lookup for that name is pending
    /// (an answer that comes late, for a tool the call no longer is).
    pub(super) fn answer(&mut self, name: &str, found: Option<ToolFacts>) -> bool {
        if !matches!(&self.standing, Standing::Pending(asked) if asked == name) {
            return false;
        }
        self.standing = found.map_or(Standing::Unresolved, |found| {
            Standing::Found(Box::new(found))
        });
        true
    }

    /// What is known of the tool and its server, when it was found.
    pub(super) fn found(&self) -> Option<&ToolFacts> {
        match &self.standing {
            Standing::Found(found) => Some(found),
            _ => None,
        }
    }

    /// How to draw the tool's arguments: with its schema once that is known.
    pub(super) fn input(&self) -> McpInput<'_> {
        McpInput {
            schema: self.found().and_then(|found| found.schema.as_ref()),
        }
    }

    /// The facts a tool event carries for the tool, once found.
    pub(super) fn info(&self) -> Option<McpInfo> {
        let found = self.found()?;
        let (_, tool) = connector_tool(self.which.tool.as_deref()?)?;
        Some(found.facts.info(tool))
    }
}
