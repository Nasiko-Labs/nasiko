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

/// The longest task id recorded. A task id is the agent's to choose; one longer than this is not
/// recorded (it would not fit the primary key's index), so only the agent's owner and a
/// superuser may ask after that task.
const MAX_TASK_ID_BYTES: usize = 512;

/// The task a request is about, as far as who may send it goes.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TaskRequest {
    /// A task method naming one task.
    Named(String),
    /// A task method naming no task (a listing of the agent's tasks, or a malformed one).
    Unnamed,
    /// A message send continuing an existing task (`params.message.taskId`).
    Continues(String),
    /// A request naming two different tasks in different fields. The agent picks one of them by
    /// its own rules, so it cannot be told which one to check.
    Conflicting,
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

/// The 1.0 task methods whose `params.id` is the task. Every pre-1.0 `tasks/...` method names
/// its task by `id` too; the 1.0 push-notification methods use `id` for the config instead and
/// name the task by `taskId`.
const ID_IS_TASK_METHODS: &[&str] = &["GetTask", "CancelTask", "SubscribeToTask"];

/// What `rpc` asks of an existing task, `None` for a request that names none (a new message, an
/// agent-card read, anything not JSON-RPC).
pub(crate) fn task_request(rpc: &Value, message_send_methods: &[&str]) -> Option<TaskRequest> {
    let method = rpc.get("method")?.as_str()?;
    let params = rpc.get("params");
    if message_send_methods.contains(&method) {
        let ids = ["/message/taskId", "/message/task_id"]
            .into_iter()
            .filter_map(|field| task_id(params?.pointer(field)));
        return match one_task(ids) {
            Named::None => None,
            Named::One(task) => Some(TaskRequest::Continues(task)),
            Named::Several => Some(TaskRequest::Conflicting),
        };
    }
    if !method.starts_with("tasks/") && !TASK_METHODS.contains(&method) {
        return None;
    }
    Some(match one_task(named_tasks(method, params)) {
        Named::None => TaskRequest::Unnamed,
        Named::One(task) => TaskRequest::Named(task),
        Named::Several => TaskRequest::Conflicting,
    })
}

/// Whether `rpc` is a message send that starts a task rather than continuing one: only such a
/// send records its caller as the starter of the task the agent answers with. A continuation
/// never does, or continuing a task with no recorded starter would hand it to whoever sent the
/// continuation.
pub(crate) fn starts_task(rpc: &Value, message_send_methods: &[&str]) -> bool {
    rpc.get("method")
        .and_then(Value::as_str)
        .is_some_and(|method| message_send_methods.contains(&method))
        && task_request(rpc, message_send_methods).is_none()
}

/// Every task id a task method's params name, in any field an agent may read it from: `taskId`
/// (and the snake_case `task_id` the SDKs also accept), `id` where it is the task, and the task of
/// a resource name (`name`, `parent`, and the same fields of a nested push-notification `config`).
fn named_tasks(method: &str, params: Option<&Value>) -> Vec<String> {
    let Some(params) = params else {
        return Vec::new();
    };
    let id_is_task = method.starts_with("tasks/") || ID_IS_TASK_METHODS.contains(&method);
    let mut ids = Vec::new();
    if id_is_task {
        ids.extend(task_id(params.get("id")));
    }
    for holder in [Some(params), params.get("config")].into_iter().flatten() {
        ids.extend(task_id(holder.get("taskId")));
        ids.extend(task_id(holder.get("task_id")));
        ids.extend(task_of_resource_name(holder.get("name")));
    }
    ids.extend(task_of_resource_name(params.get("parent")));
    ids
}

enum Named {
    None,
    One(String),
    Several,
}

fn one_task(ids: impl IntoIterator<Item = String>) -> Named {
    let mut named = Named::None;
    for id in ids {
        named = match named {
            Named::None => Named::One(id),
            Named::One(seen) if seen == id => Named::One(seen),
            _ => return Named::Several,
        };
    }
    named
}

/// A task id field's value: a non-empty string as itself, any other present value (a number, an
/// object) as its JSON text, so a malformed one is still checked rather than skipped.
fn task_id(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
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
pub(crate) async fn record(db: &PgPool, agent_id: Uuid, task_id: &str, user_id: Uuid) {
    if task_id.len() > MAX_TASK_ID_BYTES {
        tracing::debug!(%agent_id, len = task_id.len(), "task owners: task id too long to record");
        return;
    }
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
async fn starter_of(db: &PgPool, agent_id: Uuid, task_id: &str) -> sqlx::Result<Option<Uuid>> {
    sqlx::query_scalar("SELECT user_id FROM agent_task_owners WHERE agent_id = $1 AND task_id = $2")
        .bind(agent_id)
        .bind(task_id)
        .fetch_optional(db)
        .await
}

/// Whether `user_id` may send `request` to `agent_id`, which they own when `owns_agent`.
/// A continuation of an unrecorded task passes, as it did before starters were recorded: whether
/// the message belongs to that task is the agent's to decide (from its contextId). It does not
/// make its sender the task's starter (`starts_task`), so it cannot take the task over.
pub(crate) async fn may_send(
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
        TaskRequest::Unnamed | TaskRequest::Conflicting => false,
        TaskRequest::Named(task) => starter_of(db, agent_id, task).await? == Some(user_id),
        TaskRequest::Continues(task) => starter_of(db, agent_id, task)
            .await?
            .is_none_or(|starter| starter == user_id),
    })
}

/// Delete records older than `max_age`; returns how many.
pub(crate) async fn prune(db: &PgPool, max_age: Duration) -> sqlx::Result<u64> {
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

    #[test]
    fn push_config_methods_check_the_task_not_the_config_id() {
        // 1.0: `id` is the push config, `taskId` the task. A starter's own request is about
        // their task, not about a task named like the config.
        for method in [
            "CreateTaskPushNotificationConfig",
            "GetTaskPushNotificationConfig",
            "DeleteTaskPushNotificationConfig",
        ] {
            assert_eq!(
                request(method, json!({"id": "cfg-1", "taskId": "t1"})),
                Some(TaskRequest::Named("t1".into())),
                "{method}"
            );
        }
        assert_eq!(
            request("ListTaskPushNotificationConfigs", json!({"task_id": "t1"})),
            Some(TaskRequest::Named("t1".into()))
        );
    }

    #[test]
    fn snake_case_task_ids_are_read_too() {
        assert_eq!(
            request("tasks/pushNotificationConfig/set", json!({"task_id": "t1"})),
            Some(TaskRequest::Named("t1".into()))
        );
        assert_eq!(
            request("message/send", json!({"message": {"task_id": "t1"}})),
            Some(TaskRequest::Continues("t1".into()))
        );
    }

    #[test]
    fn a_request_naming_two_different_tasks_conflicts() {
        let conflicting = Some(TaskRequest::Conflicting);
        // Pre-1.0 `id` is the task, so a different `task_id` beside it names a second task.
        assert_eq!(
            request(
                "tasks/pushNotificationConfig/set",
                json!({"id": "mine", "task_id": "victim"})
            ),
            conflicting
        );
        assert_eq!(
            request("tasks/get", json!({"id": "mine", "taskId": "victim"})),
            conflicting
        );
        assert_eq!(
            request(
                "GetTaskPushNotificationConfig",
                json!({"taskId": "mine", "name": "tasks/victim/pushNotificationConfigs/c"})
            ),
            conflicting
        );
        assert_eq!(
            request(
                "CreateTaskPushNotificationConfig",
                json!({"parent": "tasks/mine", "config": {"taskId": "victim"}})
            ),
            conflicting
        );
        assert_eq!(
            request(
                "message/send",
                json!({"message": {"taskId": "mine", "task_id": "victim"}})
            ),
            conflicting
        );
        // The same task named twice is still one task.
        assert_eq!(
            request("tasks/get", json!({"id": "t1", "taskId": "t1"})),
            Some(TaskRequest::Named("t1".into()))
        );
    }

    #[test]
    fn a_malformed_task_id_is_still_checked() {
        assert_eq!(
            request("tasks/get", json!({"id": 7})),
            Some(TaskRequest::Named("7".into()))
        );
    }

    #[test]
    fn only_a_send_naming_no_task_starts_one() {
        let rpc = |params: Value| json!({"jsonrpc": "2.0", "id": 1, "method": "message/send", "params": params});
        assert!(starts_task(&rpc(json!({"message": {"parts": []}})), SENDS));
        assert!(!starts_task(
            &rpc(json!({"message": {"taskId": "t1"}})),
            SENDS
        ));
        assert!(!starts_task(
            &rpc(json!({"message": {"task_id": "t1"}})),
            SENDS
        ));
        assert!(!starts_task(
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tasks/get", "params": {"id": "t1"}}),
            SENDS
        ));
    }
}
