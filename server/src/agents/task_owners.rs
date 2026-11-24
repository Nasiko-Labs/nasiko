//! Who started each A2A task a framework agent returned through the agent proxy.
//!
//! A task id is the agent's, not the platform's, and the A2A task methods (`tasks/get`,
//! `tasks/cancel`, `tasks/resubscribe`, the push-notification configs) name a task by its id
//! alone. On an agent several people may call (a public or shared one), anyone holding another
//! caller's task id could read its result, cancel it or follow its stream. So the proxy records
//! the user whose message send started a task, and a task request naming it is refused to anyone
//! but that user, the agent's owner and a superuser.
//!
//! A task with no recorded starter (opened through another path, or before this table existed)
//! is refused to everyone else as well. Failing closed costs a caller polling, through the proxy,
//! a task they did not start through it; failing open would keep the leak for every such task.
//! Harness sessions answer their task methods from the session row (`sessions::tasks`) and are
//! scoped there, before this runs.

use std::time::Duration;

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

/// The task a request is about, as far as who may send it goes.
#[derive(Debug, PartialEq, Eq)]
pub enum TaskRequest {
    /// A task method naming one task.
    Named(String),
    /// A task method naming no task (a listing of the agent's tasks, or a malformed one).
    Unnamed,
    /// A message send continuing an existing task (`params.message.taskId`).
    Continues(String),
}

/// Task methods under both spellings: the pre-1.0 `tasks/...` paths (matched by prefix below)
/// and the 1.0 names.
const TASK_METHODS: &[&str] = &[
    "GetTask",
    "CancelTask",
    "SubscribeToTask",
    "ListTasks",
    "CreateTaskPushNotificationConfig",
    "SetTaskPushNotificationConfig",
    "GetTaskPushNotificationConfig",
    "ListTaskPushNotificationConfig",
    "ListTaskPushNotificationConfigs",
    "DeleteTaskPushNotificationConfig",
];

/// What `rpc` asks of an existing task, `None` for a request that names none (a new message, an
/// agent-card read, anything not JSON-RPC).
pub fn task_request(rpc: &Value, message_send_methods: &[&str]) -> Option<TaskRequest> {
    let method = rpc.get("method")?.as_str()?;
    if message_send_methods.contains(&method) {
        return non_empty(rpc.pointer("/params/message/taskId")).map(TaskRequest::Continues);
    }
    if !method.starts_with("tasks/") && !TASK_METHODS.contains(&method) {
        return None;
    }
    let named = non_empty(rpc.pointer("/params/id"))
        .or_else(|| non_empty(rpc.pointer("/params/taskId")))
        .or_else(|| task_of_resource_name(rpc.pointer("/params/name")));
    Some(named.map_or(TaskRequest::Unnamed, TaskRequest::Named))
}

fn non_empty(value: Option<&Value>) -> Option<String> {
    value?.as_str().filter(|s| !s.is_empty()).map(str::to_owned)
}

/// The task id of a resource name (`tasks/{id}` or `tasks/{id}/pushNotificationConfigs/...`),
/// the form some 1.0 clients name a task by.
fn task_of_resource_name(value: Option<&Value>) -> Option<String> {
    let rest = value?.as_str()?.strip_prefix("tasks/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Record `user_id` as the starter of `task_id` on `agent_id`. The first record stands: a later
/// message naming the same task (a continuation, or someone else's guess) never takes it over.
/// A failure is logged only; it costs that user only their own task requests through the proxy.
pub async fn record(db: &PgPool, agent_id: Uuid, task_id: &str, user_id: Uuid) {
    let done = sqlx::query(
        "INSERT INTO agent_task_owners (agent_id, task_id, user_id) VALUES ($1, $2, $3) \
         ON CONFLICT (agent_id, task_id) DO NOTHING",
    )
    .bind(agent_id)
    .bind(task_id)
    .bind(user_id)
    .execute(db)
    .await;
    if let Err(e) = done {
        tracing::warn!(error = %e, %agent_id, "task owners: recording a task's starter failed");
    }
}

/// The user who started `task_id` on `agent_id`, if one was recorded.
pub async fn starter_of(db: &PgPool, agent_id: Uuid, task_id: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT user_id FROM agent_task_owners WHERE agent_id = $1 AND task_id = $2")
        .bind(agent_id)
        .bind(task_id)
        .fetch_optional(db)
        .await
}

/// Whether `user_id` may send `request` to `agent_id`, which they own when `owns_agent`.
/// A continuation of an unrecorded task passes: it carries a contextId, which the proxy has
/// already bound to the caller's own session, and the agent matches the task against it.
pub async fn may_send(
    db: &PgPool,
    agent_id: Uuid,
    user_id: Uuid,
    owns_agent: bool,
    request: &TaskRequest,
) -> sqlx::Result<bool> {
    if owns_agent {
        return Ok(true);
    }
    Ok(match request {
        TaskRequest::Unnamed => false,
        TaskRequest::Named(task) => starter_of(db, agent_id, task).await? == Some(user_id),
        TaskRequest::Continues(task) => starter_of(db, agent_id, task)
            .await?
            .is_none_or(|starter| starter == user_id),
    })
}

/// Delete records older than `max_age`; returns how many.
pub async fn prune(db: &PgPool, max_age: Duration) -> sqlx::Result<u64> {
    let done = sqlx::query(
        "DELETE FROM agent_task_owners WHERE created_at <= now() - make_interval(secs => $1)",
    )
    .bind(max_age.as_secs_f64())
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SENDS: &[&str] = &["message/send", "SendMessage"];

    fn request(method: &str, params: Value) -> Option<TaskRequest> {
        task_request(
            &json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            SENDS,
        )
    }

    #[test]
    fn task_methods_name_their_task_under_every_spelling() {
        let named = Some(TaskRequest::Named("t1".into()));
        assert_eq!(request("tasks/get", json!({"id": "t1"})), named);
        assert_eq!(request("tasks/cancel", json!({"id": "t1"})), named);
        assert_eq!(request("tasks/resubscribe", json!({"id": "t1"})), named);
        assert_eq!(request("GetTask", json!({"id": "t1"})), named);
        assert_eq!(request("GetTask", json!({"name": "tasks/t1"})), named);
        assert_eq!(
            request("tasks/pushNotificationConfig/set", json!({"taskId": "t1"})),
            named
        );
        assert_eq!(
            request(
                "GetTaskPushNotificationConfig",
                json!({"name": "tasks/t1/pushNotificationConfigs/c"})
            ),
            named
        );
    }

    #[test]
    fn a_task_method_naming_no_task_is_unnamed() {
        assert_eq!(request("ListTasks", json!({})), Some(TaskRequest::Unnamed));
        assert_eq!(
            request("tasks/get", json!({"id": ""})),
            Some(TaskRequest::Unnamed)
        );
    }

    #[test]
    fn a_message_names_a_task_only_when_it_continues_one() {
        assert_eq!(
            request("message/send", json!({"message": {"taskId": "t1"}})),
            Some(TaskRequest::Continues("t1".into()))
        );
        assert_eq!(
            request("message/send", json!({"message": {"parts": []}})),
            None
        );
        assert_eq!(request("agent/getCard", json!({})), None);
    }
}
