//! Session modes on the server: what an agent's tool call is asking to do, where its paths sit,
//! how a Nasiko mode maps onto the agent's own modes, and the gate that holds an agent to a mode.
//!
//! What each mode permits is one pure function in `nasiko_types::session_mode` (shared with the MCP
//! gateway). The modules here adapt ACP's vocabulary to it: [`action`] reads a permission request,
//! [`scope`] places its paths against the session's workspace, [`mapping`] picks the agent-side mode
//! that stands for a Nasiko mode, [`gate`] answers permission requests by the mode, [`apply`] puts
//! the agent in its mapped mode, and [`event`] is what the client is told.

pub mod action;
pub mod apply;
pub mod event;
pub mod gate;
pub mod mapping;
pub mod scope;
