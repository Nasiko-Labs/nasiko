//! The `/` commands a coding session's agent accepts (ACP `available_commands_update`), in the one
//! shape the session row stores, the session API answers and the turn's `commands` event carries:
//! `{"name", "description", "hint"}`.
//!
//! The agent lists them when a session opens or loads and whenever they change; some agents send
//! the list only once (Claude Code's adapter, after `session/new`). So the turn driver keeps the
//! latest list a turn saw on the row ([`record`]), and a client can show it between turns.

use nasiko_acp_client::AgentCommand;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

use super::lifecycle::TurnLease;

/// One command, as a person would type it after `/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCommand {
    pub name: String,
    pub description: String,
    /// What to type after the name; `null` when the command takes no input.
    pub hint: Option<String>,
}

impl From<AgentCommand> for SessionCommand {
    fn from(command: AgentCommand) -> Self {
        Self {
            name: command.name,
            description: command.description,
            hint: command.hint,
        }
    }
}

/// The agent's list in the stored shape.
pub fn from_agent(commands: Vec<AgentCommand>) -> Vec<SessionCommand> {
    commands.into_iter().map(SessionCommand::from).collect()
}

/// The commands stored on a session row (`chat_sessions.available_commands`): none when the agent
/// never listed any, or when the stored value cannot be read, which is logged.
pub fn stored(value: Option<&serde_json::Value>) -> Vec<SessionCommand> {
    let Some(value) = value else {
        return Vec::new();
    };
    serde_json::from_value(value.clone()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "chat_sessions.available_commands is unreadable; shown as none");
        Vec::new()
    })
}

/// Keep `commands` as the session's list, on behalf of the turn holding `lease`, and only when it
/// differs from the stored one, so a list an agent repeats every turn writes nothing. Fenced like
/// the turn's other writes: a turn that lost the session writes nothing. Best effort: a failure is
/// logged and the turn goes on, since the list also reached the turn's stream.
pub async fn record(db: &PgPool, lease: &TurnLease, commands: &[SessionCommand]) {
    let list = match serde_json::to_value(commands) {
        Ok(list) => list,
        Err(e) => {
            tracing::warn!(error = %e, "could not encode the agent's commands");
            return;
        }
    };
    let written = sqlx::query(
        "UPDATE chat_sessions SET available_commands = $2 \
         WHERE session_id = $1 AND turn_fence = $3 AND turn_owner = $4 \
           AND runtime_state <> 'stopping' AND deleted_at IS NULL \
           AND available_commands IS DISTINCT FROM $2",
    )
    .bind(&lease.session_id)
    .bind(&list)
    .bind(lease.fence)
    .bind(&lease.owner)
    .execute(db)
    .await;
    if let Err(e) = written {
        tracing::warn!(error = %e, session_id = %lease.session_id, "could not record the agent's commands");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_command_is_stored_and_read_back_with_a_null_hint_when_it_takes_no_input() {
        let commands = from_agent(vec![
            AgentCommand {
                name: "init".into(),
                description: "Create AGENTS.md".into(),
                hint: None,
            },
            AgentCommand {
                name: "review".into(),
                description: "Review changes".into(),
                hint: Some("branch".into()),
            },
        ]);
        let json = serde_json::to_value(&commands).unwrap();
        assert_eq!(
            json,
            serde_json::json!([
                { "name": "init", "description": "Create AGENTS.md", "hint": null },
                { "name": "review", "description": "Review changes", "hint": "branch" }
            ])
        );
        assert_eq!(stored(Some(&json)), commands);
    }

    #[test]
    fn no_list_or_an_unreadable_one_reads_as_none() {
        assert!(stored(None).is_empty());
        assert!(stored(Some(&serde_json::json!({ "not": "a list" }))).is_empty());
    }
}
