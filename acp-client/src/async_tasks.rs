//! Background tasks an agent reports: the work it leaves running past a reply (Claude Code's
//! background shells, Codex's background terminals), as the `@agentclientprotocol` adapters'
//! `asyncTasks` extension describes it to a client that declares it
//! ([`AcpConnectConfig::async_tasks`](crate::AcpConnectConfig::async_tasks)).
//!
//! The extension adds three `session/update`s the SDK has no type for, so its typed parse would
//! drop them: `async_task_spawned` (a task started), `async_task_progress` (what it writes to, which
//! nothing here reads) and `async_task_state_update` (it changed state, or ended). The connection
//! reads them from the raw notification instead ([`async_task_update`]) and hands the first and last
//! to its readers as [`SessionEvent::AsyncTask`](crate::SessionEvent::AsyncTask), in order with the
//! session's other updates. Recorded in the server's
//! `tests/fixtures/adapter_captures/{claude-code,codex}/async_tasks/`.

use agent_client_protocol::v1::schema::SessionId;
use serde_json::Value;

/// The `sessionUpdate` of a task that started.
const SPAWNED: &str = "async_task_spawned";
/// The `sessionUpdate` of a task's progress: the file its output goes to.
const PROGRESS: &str = "async_task_progress";
/// The `sessionUpdate` of a task whose state changed.
const STATE: &str = "async_task_state_update";

/// A background task update and the session it came on: the root session, or a subagent's when the
/// task was started inside one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AsyncTaskNotification {
    pub session_id: SessionId,
    pub update: AsyncTaskUpdate,
}

/// What an agent said of one of its background tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AsyncTaskUpdate {
    /// The task `id` started: `kind` is the adapter's `taskType` (`shell`, `workflow`, `monitor`,
    /// and `turn` for a cycle the agent runs on its own), `name` what it is called (a Codex
    /// terminal's is its command), `tool_call_id` the call that started it, when one did.
    Spawned {
        id: String,
        kind: String,
        name: String,
        description: Option<String>,
        tool_call_id: Option<String>,
    },
    /// The task `id` is in `state` now: `running` or `paused`, or an end (`completed`, `failed`,
    /// `stopped`).
    State {
        id: String,
        state: String,
        tool_call_id: Option<String>,
    },
}

/// Whether a `session/update`'s `update` is one of the extension's three.
pub(crate) fn is_async_task_update(update: &Value) -> bool {
    matches!(
        update["sessionUpdate"].as_str(),
        Some(SPAWNED | PROGRESS | STATE)
    )
}

/// The task update a `session/update`'s `update` object carries: `None` for any other update, for
/// a progress report (its output path is never read), and for one that names no task.
pub fn async_task_update(update: &Value) -> Option<AsyncTaskUpdate> {
    let id = text(update, "asyncTaskId")?;
    let tool_call_id = text(update, "toolCallId");
    match update["sessionUpdate"].as_str()? {
        SPAWNED => Some(AsyncTaskUpdate::Spawned {
            kind: text(update, "taskType").unwrap_or_else(|| "task".to_owned()),
            name: text(update, "name").unwrap_or_default(),
            description: text(update, "description"),
            tool_call_id,
            id,
        }),
        STATE => Some(AsyncTaskUpdate::State {
            state: text(update, "state")?,
            tool_call_id,
            id,
        }),
        _ => None,
    }
}

/// The task notification a `session/update`'s `params` carry, if they carry one.
pub(crate) fn notification_of(params: &Value) -> Option<AsyncTaskNotification> {
    Some(AsyncTaskNotification {
        session_id: SessionId::new(params["sessionId"].as_str()?),
        update: async_task_update(&params["update"])?,
    })
}

/// The non-blank string at `field`.
fn text(update: &Value, field: &str) -> Option<String> {
    update[field]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_adapters_spawn_and_state_read_alike_and_progress_is_claimed_but_not_read() {
        let claude = json!({
            "sessionUpdate": "async_task_spawned", "asyncTaskId": "b0denx6a0", "name": "Build",
            "taskType": "shell", "description": "Build", "showInTranscript": false,
            "canStop": true, "toolCallId": "toolu_1"
        });
        assert_eq!(
            async_task_update(&claude),
            Some(AsyncTaskUpdate::Spawned {
                id: "b0denx6a0".into(),
                kind: "shell".into(),
                name: "Build".into(),
                description: Some("Build".into()),
                tool_call_id: Some("toolu_1".into()),
            })
        );
        let codex = json!({
            "sessionUpdate": "async_task_state_update", "asyncTaskId": "call_1",
            "state": "completed", "toolCallId": "call_1"
        });
        assert_eq!(
            async_task_update(&codex),
            Some(AsyncTaskUpdate::State {
                id: "call_1".into(),
                state: "completed".into(),
                tool_call_id: Some("call_1".into()),
            })
        );
        let progress = json!({
            "sessionUpdate": "async_task_progress", "asyncTaskId": "b0denx6a0",
            "outputFilePath": "/tmp/claude-1000/tasks/b0denx6a0.output"
        });
        assert!(is_async_task_update(&progress));
        assert_eq!(async_task_update(&progress), None);
        let chunk = json!({ "sessionUpdate": "agent_message_chunk" });
        assert!(!is_async_task_update(&chunk));
    }

    #[test]
    fn a_notification_names_the_session_it_came_on() {
        let params = json!({
            "sessionId": "child",
            "update": { "sessionUpdate": "async_task_state_update", "asyncTaskId": "t", "state": "stopped" }
        });
        let read = notification_of(&params).expect("a task update");
        assert_eq!(read.session_id, SessionId::new("child"));
        assert!(notification_of(&json!({ "update": params["update"] })).is_none());
    }
}
