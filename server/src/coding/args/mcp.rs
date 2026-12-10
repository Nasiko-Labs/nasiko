//! What Nasiko holds of the MCP tool a call goes to, for judging the call ([`risk`](super::risk))
//! and for showing it ([`McpInfo`], a tool event's `mcp`).
//!
//! The facts are the ingredients of the tool's class, not the class itself: the class is decided by
//! the same pure function the mode gate and the MCP gateway use
//! ([`classify`](nasiko_types::mcp_class::classify)), so what a person is shown is the class the
//! call is held to. Keeping the ingredients also keeps the reasons honest: whose word a reason rests
//! on (the server's own hints, an administrator's override, or Nasiko's default for a tool nobody
//! vouches for) is only known from them.

use nasiko_types::mcp_class::{McpClass, ToolClass, ToolHints, classify};
use serde::Serialize;

use super::risk::echo;

/// What Nasiko knows of one MCP connector tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpFacts {
    /// The connector's name as a person knows it. It is written by whoever registered the
    /// connector, so it is masked and capped wherever it is shown.
    pub server: String,
    /// Whether an administrator believes the server's own hints about its tools.
    pub trusted: bool,
    /// What the server said of the tool (`ToolAnnotations`); nothing when it said nothing.
    pub hints: ToolHints,
    /// The class an administrator set for this tool, which wins over everything else.
    pub class_override: Option<McpClass>,
}

impl McpFacts {
    /// The class the call is held to, and whether the tool may reach outside the platform.
    pub fn tool_class(&self) -> ToolClass {
        classify(&self.hints, self.trusted, self.class_override)
    }

    /// Whether someone answers for the tool's class: an administrator who set it, or a server an
    /// administrator trusts. A tool nobody vouches for is classed destructive by default.
    pub(super) fn vouched(&self) -> bool {
        self.trusted || self.class_override.is_some()
    }

    /// The facts as a tool event shows them, for the tool `tool` on this server.
    pub fn info(&self, tool: &str) -> McpInfo {
        let ToolClass { class, external } = self.tool_class();
        McpInfo {
            server: echo(&self.server),
            tool: echo(tool),
            class,
            external,
            trusted: self.trusted,
        }
    }
}

/// What a client draws for an MCP tool call beside its `risk`: the standing facts about the tool,
/// shown whether or not they raise a warning. The network badge is `external`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct McpInfo {
    /// The connector's name, masked and capped.
    pub server: String,
    /// The tool's own name on its server, masked and capped.
    pub tool: String,
    /// The class the call is held to (`read`, `write` or `destructive`): an administrator's override,
    /// else the server's hints when it is trusted, else destructive.
    pub class: McpClass,
    /// Whether the tool may reach external entities: true unless a trusted server said it does not.
    pub external: bool,
    /// Whether the server's hints are believed.
    pub trusted: bool,
}
