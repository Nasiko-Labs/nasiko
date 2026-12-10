//! The commands an agent says it accepts (ACP `available_commands_update`), as the rest of Nasiko
//! sees them: what a person types after `/`, what it does, and the hint for its input.
//!
//! An agent sends its list when a session opens or loads and again whenever it changes, and each
//! list replaces the one before. It can arrive between turns, when no turn's stream is open to
//! carry it, so the connection keeps the latest one it drained and reports it at the start of the
//! next turn (see `connection::run_turn`).
//!
//! Callers get [`AgentCommand`], never SDK types, so a protocol revision touches this file alone.

use agent_client_protocol::v1::schema::{AvailableCommand, AvailableCommandInput, SessionUpdate};

/// One command an agent accepts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentCommand {
    /// What follows the `/`, e.g. `init` for `/init`.
    pub name: String,
    pub description: String,
    /// What to type after the name, shown while it is still missing; `None` when the command
    /// takes no input.
    pub hint: Option<String>,
}

/// The whole list of commands an update carries, when it is an `available_commands_update`.
pub(crate) fn commands_in(update: &SessionUpdate) -> Option<Vec<AgentCommand>> {
    match update {
        SessionUpdate::AvailableCommandsUpdate(update) => Some(
            update
                .available_commands
                .iter()
                .map(agent_command)
                .collect(),
        ),
        _ => None,
    }
}

fn agent_command(command: &AvailableCommand) -> AgentCommand {
    AgentCommand {
        name: command.name.clone(),
        description: command.description.clone(),
        hint: command.input.as_ref().and_then(input_hint),
    }
}

/// The hint of a command's input. ACP has one kind of input today, free text after the name; a
/// kind added later has no hint Nasiko knows how to show.
fn input_hint(input: &AvailableCommandInput) -> Option<String> {
    match input {
        AvailableCommandInput::Unstructured(unstructured) => Some(unstructured.hint.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(json: serde_json::Value) -> SessionUpdate {
        serde_json::from_value(json).expect("a valid session update")
    }

    #[test]
    fn a_command_list_is_flattened_with_the_hint_of_its_input() {
        let commands = commands_in(&update(serde_json::json!({
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "init", "description": "Create AGENTS.md" },
                { "name": "review", "description": "Review changes", "input": { "hint": "branch" } }
            ]
        })));
        assert_eq!(
            commands,
            Some(vec![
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
            ])
        );
    }

    #[test]
    fn an_empty_list_is_a_list_and_other_updates_are_not() {
        let empty = update(serde_json::json!({
            "sessionUpdate": "available_commands_update", "availableCommands": []
        }));
        assert_eq!(commands_in(&empty), Some(Vec::new()));
        let mode = update(serde_json::json!({
            "sessionUpdate": "current_mode_update", "currentModeId": "plan"
        }));
        assert_eq!(commands_in(&mode), None);
    }
}
