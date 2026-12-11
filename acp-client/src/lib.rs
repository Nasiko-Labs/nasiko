//! ACP (Agent Client Protocol) client.
//!
//! Speaks JSON-RPC over stdio to a coding agent (e.g. `opencode acp`), drives
//! one turn at a time, and streams the agent's `session/update`s back to the
//! caller. The transport is abstracted: a spawned child process (local) or a
//! byte stream from a container attach (Issue 2) both plug into
//! [`AcpConnection::connect`].
//!
//! Pinned to the ACP v1 schema. The `unstable_*` SDK features are deliberately
//! off; capability negotiation ([`capability`]) rejects agents that can't speak
//! v1 so the caller can fall back to the legacy hook transport (TRD §6).
//!
//! # Shape
//!
//! ```ignore
//! use nasiko_acp_client::{connect_local, AcpConnectConfig, NewSessionParams,
//!     PermissionPolicy, TurnEvent};
//!
//! let config = AcpConnectConfig { permission_policy: PermissionPolicy::ApproveAll, ..Default::default() };
//! let conn = connect_local("opencode acp", config).await?;
//! let session = conn.new_session(NewSessionParams::new(std::env::current_dir()?)).await?.id;
//! let mut turn = conn.prompt(session, "list the files here")?;
//! while let Some(event) = turn.recv().await {
//!     match event {
//!         TurnEvent::Update(update) => { /* map to CodingAgentEventV1 / SSE */ }
//!         TurnEvent::ModeChanged { mode_id } => { /* the agent switched its own mode */ }
//!         TurnEvent::CommandsAvailable { commands } => { /* the `/` commands it accepts now */ }
//!         TurnEvent::Finished(stop) => { println!("done: {stop:?}"); break; }
//!         TurnEvent::Failed(err)    => { eprintln!("turn failed: {err}"); break; }
//!     }
//! }
//! ```
//!
//! With [`AcpConnectConfig::subagents`] on, the agent may open subagent sessions under the turn's
//! session; [`TurnStream::recv_with_subagents`] reads their updates too, each tagged with its
//! session ([`SessionEvent::Subagent`]), while `recv` keeps to the turn's own session.
//!
//! An agent can go on working after it answered a prompt (a background subagent, or the agent
//! acting on its own). Nothing it sends is dropped: [`AcpConnection::listen`] reads a session's
//! activity with no prompt in flight, until a prompt takes the connection over
//! ([`ListenEvent::Yielded`]); whatever arrives while no one reads waits for the next reader,
//! which can tell it apart from its own activity ([`Arrival::Held`], through `recv_with_arrival`).
//! The subagents learned on a connection are read by every later turn and listen on it, and a
//! connection that takes a session over learns the old one's with
//! [`AcpConnection::adopt_subagents`]. [`AcpConnection::cancel_session`] stops one session's work
//! (a subagent's) at any time, and [`AcpConnection::steer`] adds a message to a running turn.
//!
//! NAS-836 · see `docs/TECH-2026-004-acp-coding-agent.md` §3.1/§3.4.

mod async_tasks;
mod capability;
mod client_methods;
mod commands;
mod connection;
mod error;
mod inbox;
mod listen;
mod modes;
mod permission;
mod reader;
mod replay;
mod skill;
mod steering;
mod subagents;
mod telemetry;
mod tool_calls;
mod transport;
mod turn;

pub use async_tasks::{AsyncTaskNotification, AsyncTaskUpdate, async_task_update};
pub use capability::{NegotiatedCapabilities, RequiredCapabilities};
pub use client_methods::{ClientMethods, ClientOffer};
pub use commands::AgentCommand;
pub use connection::{AcpConnectConfig, AcpConnection, TlsConfig, connect_local};
pub use error::{AcpError, ConnectFailure};
pub use listen::{ListenEvent, ListenStream};
pub use modes::{AgentMode, ModeSurface, SessionModes, SetModeOutcome, current_mode_in};
pub use permission::{
    PermissionDelegate, PermissionPolicy, select_allow_option, select_reject_option,
};
pub use skill::{SKILL_KIND, skill_loaded};
pub use steering::SteerOutcome;
pub use telemetry::{TelemetryError, TurnTelemetry};
pub use transport::connect_ws;
pub use turn::{Arrival, NewSessionParams, SessionEvent, SessionInfo, TurnEvent, TurnStream};

// Re-exported so callers can set the capture policy and consume the built event
// without a separate `nasiko-types` import.
pub use nasiko_types::{CapturePolicy, CodingAgentEventV1};

// Re-export the SDK types that appear in this crate's public API, so callers
// don't need a direct dependency on `agent-client-protocol` to use them.
pub use agent_client_protocol::schema::ProtocolVersion;
pub use agent_client_protocol::v1::schema::{
    McpServer, PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SelectedPermissionOutcome, SessionId,
    SessionUpdate, StopReason,
};

/// The underlying SDK, re-exported for callers that build a custom transport
/// (e.g. `ByteStreams` over a container attach) to pass to
/// [`AcpConnection::connect`].
pub use agent_client_protocol as sdk;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_safe() {
        let config = AcpConnectConfig::default();
        assert_eq!(config.permission_policy, PermissionPolicy::RejectAll);
        assert_eq!(config.required.protocol_version, ProtocolVersion::V1);
    }

    #[test]
    fn incompatible_error_is_flagged() {
        let err = AcpError::Incompatible("wrong version".into());
        assert!(err.is_incompatible());
        assert!(!AcpError::ConnectionClosed.is_incompatible());
    }

    // A spawn failure (agent binary missing) must surface as `Transport` with the
    // underlying cause, not a bare `ConnectionClosed`. Needs no real agent.
    #[tokio::test]
    async fn missing_agent_binary_is_transport_error() {
        // Matched by arm (not `expect_err`) so we never need `AcpConnection: Debug`.
        match connect_local(
            "nasiko-acp-no-such-binary-xyzzy",
            AcpConnectConfig::default(),
        )
        .await
        {
            Err(AcpError::Transport(_)) => {}
            Err(other) => panic!("expected Transport, got {other:?}"),
            Ok(_) => panic!("expected a transport failure, got a live connection"),
        }
    }
}
