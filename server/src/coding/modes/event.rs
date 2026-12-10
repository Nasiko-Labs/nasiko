//! What the client is told about modes.
//!
//! Streamed as `working` status updates tagged `metadata.kind = "mode"` (see `coding::sse`).
//! The vocabulary is additive: a client that does not know the kind ignores the update, and the
//! existing `tool_call` / `thought` / `plan` kinds are untouched.

use nasiko_types::session_mode::SessionMode;
use serde::Serialize;

/// Who caused a mode to change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModeActor {
    /// The user picked it.
    User,
    /// The agent changed its own mode mid-turn.
    Agent,
    /// Nasiko chose it: the `ask` default, or an administrator's ceiling.
    Nasiko,
}

/// One thing worth telling the client about a session's mode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum ModeEvent {
    /// The session's mode was applied as the turn started.
    Applied {
        canonical: SessionMode,
        /// The agent's own mode it was put in, when that is known.
        agent_mode_id: Option<String>,
        by: ModeActor,
        /// Why the result is not exactly what was asked for (held down by a ceiling, mapped to a
        /// stricter agent mode).
        #[serde(skip_serializing_if = "Option::is_none")]
        warning: Option<String>,
    },
    /// The agent changed its own mode during the turn.
    Switched {
        agent_mode_id: String,
        by: ModeActor,
    },
    /// The gate refused a tool call the mode does not allow.
    Denied {
        tool_call_id: String,
        /// The tool's ACP kind (`edit`, `execute`, ...), when it said.
        tool_kind: Option<String>,
        reason: String,
    },
}

impl ModeEvent {
    /// The JSON carried in the update's data part.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::to_value(self).unwrap_or(serde_json::Value::Null)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn an_applied_event_names_the_modes_and_who_chose_them() {
        let event = ModeEvent::Applied {
            canonical: SessionMode::AutoEdit,
            agent_mode_id: Some("default".to_owned()),
            by: ModeActor::User,
            warning: None,
        };
        assert_eq!(
            event.to_json(),
            json!({ "event": "applied", "canonical": "auto_edit", "agent_mode_id": "default", "by": "user" })
        );
    }

    #[test]
    fn a_warning_is_carried_only_when_there_is_one() {
        let event = ModeEvent::Applied {
            canonical: SessionMode::Ask,
            agent_mode_id: None,
            by: ModeActor::Nasiko,
            warning: Some("held down".to_owned()),
        };
        let json = event.to_json();
        assert_eq!(json["warning"], "held down");
        assert_eq!(json["agent_mode_id"], serde_json::Value::Null);
        assert_eq!(json["by"], "nasiko");
    }

    #[test]
    fn switched_and_denied_events_have_their_own_shapes() {
        let switched = ModeEvent::Switched {
            agent_mode_id: "plan".to_owned(),
            by: ModeActor::Agent,
        };
        assert_eq!(
            switched.to_json(),
            json!({ "event": "switched", "agent_mode_id": "plan", "by": "agent" })
        );
        let denied = ModeEvent::Denied {
            tool_call_id: "call_1".to_owned(),
            tool_kind: Some("edit".to_owned()),
            reason: "plan mode does not allow edit".to_owned(),
        };
        assert_eq!(
            denied.to_json(),
            json!({
                "event": "denied", "tool_call_id": "call_1", "tool_kind": "edit",
                "reason": "plan mode does not allow edit"
            })
        );
    }
}
