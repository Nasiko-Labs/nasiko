//! Session modes on the server: what an agent's tool call is asking to do, where its paths sit,
//! how a Nasiko mode maps onto the agent's own modes, and the gate that holds an agent to a mode.
//!
//! What each mode permits is one pure function in `nasiko_types::session_mode` (shared with the MCP
//! gateway). The modules here adapt ACP's vocabulary to it: [`action`] reads a permission request's
//! ACP kind, [`operation`] what its `rawInput` will do in each harness's own shape, [`scope`] places its paths against the session's workspace, [`harness_modes`] is each
//! harness's own modes and the Nasiko level each counts as, [`mapping`] picks the agent-side mode
//! that stands for a Nasiko mode, [`gate`] answers permission requests by the mode, [`apply`] puts
//! the agent in its mapped mode, [`approvals`] lets a write or a command the agent hands Nasiko
//! run only after a person approved it, [`mcp_call`] recognises a call of one of the MCP gateway's
//! tools so it is held to that tool's class, and [`event`] is what the client is told.

pub mod action;
pub mod apply;
pub mod approvals;
pub mod event;
pub mod gate;
#[cfg(test)]
mod gate_agents_tests;
pub mod harness_modes;
pub mod mapping;
pub mod mcp_call;
pub mod operation;
pub mod scope;
