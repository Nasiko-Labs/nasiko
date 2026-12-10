//! Steering a running turn: `_session/steering`, an ACP extension Claude Code's and Codex's
//! adapters advertise at `initialize` (`_meta.steering.supported`). The agent folds the message
//! into the turn in flight, which still ends with the one answer to its prompt; a second
//! `session/prompt` instead ends the first one early (Claude Code) or runs as a turn of its own.

use agent_client_protocol::UntypedMessage;
use agent_client_protocol::v1::schema::{ContentBlock, SessionId, TextContent};
use serde_json::{Value, json};

use crate::error::AcpError;

const STEER_METHOD: &str = "_session/steering";

/// What the agent did with a steer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerOutcome {
    /// Folded into the running turn.
    Injected,
    /// No turn was running: the agent left the message alone, for the caller to send as a prompt.
    PromptRequired,
}

/// The request steering `session_id`'s running turn with `text`. It asks the agent never to start
/// a turn of its own with it (`idleBehavior: promptRequired`): a turn's prompt is the caller's.
pub(crate) fn steer_request(
    session_id: &SessionId,
    text: String,
) -> Result<UntypedMessage, AcpError> {
    let params = json!({
        "sessionId": session_id,
        "prompt": [ContentBlock::Text(TextContent::new(text))],
        "_meta": { "steering": { "idleBehavior": "promptRequired" } },
    });
    UntypedMessage::new(STEER_METHOD, params).map_err(AcpError::from)
}

/// The agent's answer, `{"outcome": ...}`. Any other outcome (Codex's `failed`) is an error.
pub(crate) fn outcome_of(answer: &Value) -> Result<SteerOutcome, AcpError> {
    match answer["outcome"].as_str() {
        Some("injected") => Ok(SteerOutcome::Injected),
        Some("promptRequired") => Ok(SteerOutcome::PromptRequired),
        _ => Err(AcpError::Protocol {
            code: i32::from(agent_client_protocol::ErrorCode::INTERNAL_ERROR),
            message: format!("unexpected steering answer: {answer}"),
        }),
    }
}
