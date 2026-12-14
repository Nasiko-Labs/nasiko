//! A harness session's background tasks: the work its agent leaves running past a reply (Claude
//! Code's background shells, Codex's background terminals), as the ACP client reads them from the
//! adapters' `asyncTasks` extension (`nasiko_acp_client::AsyncTaskUpdate`, offered to the harnesses
//! that send it: `client_methods::reports_async_tasks`).
//!
//! [`TaskLog`] folds the updates into one record per task ([`KeptTask`]): the stream sends each
//! record as a `task` event when it changes, and the reply whose turn started the task keeps them as
//! `coding_agent.tasks`, rewritten as they change while a background phase follows them, like its
//! subagents. A cycle the agent runs on its own is also reported as a task (`turn`): it is the
//! cycle, not work of its own, and is never kept. A running task keeps a background phase listening
//! (`sessions::background`), so what the agent says when it ends reaches the page; it is never
//! stopped from here.
//!
//! A harness not asked for its tasks (Codex: `client_methods::reports_async_tasks`) reports a
//! command it leaves running only as its call, open at the answer, and ended by the call's last
//! update (`codex/async_tasks/background_terminals_undeclared.json`): each such call stands for a
//! task of the same id ([`of_open_call`], [`call_end`]).

use agent_client_protocol::v1::schema::{ToolCallStatus, ToolCallUpdate};
use chrono::{DateTime, Utc};
use nasiko_acp_client::AsyncTaskUpdate;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::args;

/// Most tasks one reply keeps; one past it is neither reported nor kept.
const MAX_TASKS: usize = 50;
/// The kind of the task that marks a cycle of the agent's own.
const CYCLE_KIND: &str = "turn";
/// What a task whose harness process is gone is recorded as.
pub(crate) const LOST: &str = "lost";

/// One background task as the stream reports it and a reply keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptTask {
    pub id: String,
    /// The adapter's `taskType`: `shell`, `workflow`, `monitor`, ...
    pub kind: String,
    /// What it is called, masked as a tool's title is (a Codex terminal's name is its command).
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    /// `running`, `paused`, or how it ended: `completed`, `failed`, `stopped`, or `lost`.
    pub state: String,
    /// The tool call that started it.
    #[serde(default)]
    pub tool_call_id: Option<String>,
    /// The subagent it was started in (its session id); `None` for the root's own.
    #[serde(default)]
    pub parent_id: Option<String>,
    pub started_at: DateTime<Utc>,
    #[serde(default)]
    pub ended_at: Option<DateTime<Utc>>,
}

impl KeptTask {
    /// Whether it runs: work that holds a background phase open and keeps it from its idle cap. A
    /// `paused` task does neither, though it is still alive.
    pub(crate) fn is_running(&self) -> bool {
        self.state == RUNNING
    }

    /// Whether it is alive, running or paused: one ended gets no more news.
    pub(crate) fn is_alive(&self) -> bool {
        is_alive_state(&self.state)
    }
}

/// The state of a task at work.
const RUNNING: &str = "running";

/// Whether a task in `state` is alive (`running` or `paused`): its process still exists, so its
/// news is carried to the reply that started it, and it is written [`LOST`] when that process goes.
fn is_alive_state(state: &str) -> bool {
    matches!(state, RUNNING | "paused")
}

/// What is known of a reply's background tasks, in the order they started.
#[derive(Debug, Clone, Default)]
pub(crate) struct TaskLog {
    tasks: Vec<KeptTask>,
}

impl TaskLog {
    /// The tasks a reply kept (or an earlier stream knew), told again from there.
    pub(crate) fn seeded(known: Vec<KeptTask>) -> Self {
        Self { tasks: known }
    }

    /// Fold `update`, sent on the session of the subagent `parent` (`None`: the root), at `now`:
    /// the task as it stands when this changed it, else `None` (a cycle's task, a state already
    /// known, a task never announced, or one past [`MAX_TASKS`]).
    pub(crate) fn observe(
        &mut self,
        parent: Option<&str>,
        update: &AsyncTaskUpdate,
        now: DateTime<Utc>,
    ) -> Option<KeptTask> {
        match update {
            AsyncTaskUpdate::Spawned {
                id,
                kind,
                name,
                description,
                tool_call_id,
            } => {
                if kind == CYCLE_KIND {
                    return None;
                }
                let fresh = KeptTask {
                    id: id.clone(),
                    kind: kind.clone(),
                    name: args::mask_title(name),
                    description: description.as_deref().map(args::mask_text),
                    state: RUNNING.to_owned(),
                    tool_call_id: tool_call_id.clone(),
                    parent_id: parent.map(str::to_owned),
                    started_at: now,
                    ended_at: None,
                };
                let room = self.tasks.len() < MAX_TASKS;
                match self.tasks.iter_mut().find(|task| task.id == *id) {
                    // Announced again: what it says now, over what was known where it says nothing.
                    Some(known) => {
                        let announced = KeptTask {
                            name: Some(fresh.name)
                                .filter(|name| !name.is_empty())
                                .unwrap_or_else(|| known.name.clone()),
                            description: fresh.description.or_else(|| known.description.clone()),
                            tool_call_id: fresh.tool_call_id.or_else(|| known.tool_call_id.clone()),
                            parent_id: fresh.parent_id.or_else(|| known.parent_id.clone()),
                            state: known.state.clone(),
                            started_at: known.started_at,
                            ended_at: known.ended_at,
                            ..fresh
                        };
                        changed(known, announced)
                    }
                    None if room => {
                        self.tasks.push(fresh.clone());
                        Some(fresh)
                    }
                    None => None,
                }
            }
            AsyncTaskUpdate::State {
                id,
                state,
                tool_call_id,
            } => {
                let known = self.tasks.iter_mut().find(|task| task.id == *id)?;
                let ended = !is_alive_state(state);
                let now_known = KeptTask {
                    state: state.clone(),
                    tool_call_id: tool_call_id.clone().or_else(|| known.tool_call_id.clone()),
                    ended_at: if ended {
                        known.ended_at.or(Some(now))
                    } else {
                        None
                    },
                    ..known.clone()
                };
                changed(known, now_known)
            }
        }
    }

    /// Know `task` as it is given, in place of what was known of it: what a stream that did not see
    /// it start is told. Whether that changed anything.
    pub(crate) fn know(&mut self, task: KeptTask) -> bool {
        let room = self.tasks.len() < MAX_TASKS;
        match self.tasks.iter_mut().find(|known| known.id == task.id) {
            Some(known) => changed(known, task).is_some(),
            None if room => {
                self.tasks.push(task);
                true
            }
            None => false,
        }
    }

    /// The task `id`, as known.
    pub(crate) fn get(&self, id: &str) -> Option<&KeptTask> {
        self.tasks.iter().find(|task| task.id == id)
    }

    /// Whether it knows the task `id`.
    pub(crate) fn knows(&self, id: &str) -> bool {
        self.tasks.iter().any(|task| task.id == id)
    }

    /// Whether one of them runs ([`KeptTask::is_running`]).
    pub(crate) fn any_running(&self) -> bool {
        self.tasks.iter().any(KeptTask::is_running)
    }

    /// Whether one of them is alive, running or paused.
    pub(crate) fn any_alive(&self) -> bool {
        self.tasks.iter().any(|task| is_alive_state(&task.state))
    }

    /// Them all, as a reply keeps them.
    pub(crate) fn kept(&self) -> Vec<KeptTask> {
        self.tasks.clone()
    }
}

/// Put `now` in `known`'s place: `now` when that changed it.
fn changed(known: &mut KeptTask, now: KeptTask) -> Option<KeptTask> {
    if *known == now {
        return None;
    }
    *known = now.clone();
    Some(now)
}

/// The task a call `id` left open at its turn's answer stands for, titled `title` (a Codex call's
/// title is its command).
pub(crate) fn of_open_call(id: &str, title: Option<&str>) -> AsyncTaskUpdate {
    AsyncTaskUpdate::Spawned {
        id: id.to_owned(),
        kind: "shell".to_owned(),
        name: title.unwrap_or(id).to_owned(),
        description: None,
        tool_call_id: Some(id.to_owned()),
    }
}

/// How the task a call stands for ended, when `change` ends the call: `failed` for a failed call
/// or a command that exited non-zero (`_meta.terminal_exit.exit_code`), else `completed`.
pub(crate) fn call_end(change: &ToolCallUpdate) -> Option<AsyncTaskUpdate> {
    let exit_code = change
        .meta
        .as_ref()
        .and_then(|meta| meta.get("terminal_exit"))
        .and_then(|exit| exit.get("exit_code"))
        .and_then(Value::as_i64);
    let state = match change.fields.status? {
        ToolCallStatus::Failed => "failed",
        ToolCallStatus::Completed if exit_code.is_some_and(|code| code != 0) => "failed",
        ToolCallStatus::Completed => "completed",
        _ => return None,
    };
    Some(AsyncTaskUpdate::State {
        id: change.tool_call_id.0.to_string(),
        state: state.to_owned(),
        tool_call_id: Some(change.tool_call_id.0.to_string()),
    })
}

/// A reply's stored `coding_agent.tasks`, as kept; one this build cannot read is left out.
pub(crate) fn read_stored(stored: &[Value]) -> Vec<KeptTask> {
    stored
        .iter()
        .filter_map(|task| serde_json::from_value(task.clone()).ok())
        .collect()
}

/// Whether a stored task was last recorded running: at work.
pub(crate) fn stored_running(task: &Value) -> bool {
    task["state"] == RUNNING
}

/// Whether a stored task was last recorded alive, running or paused.
pub(crate) fn stored_alive(task: &Value) -> bool {
    task["state"].as_str().is_some_and(is_alive_state)
}

/// `stored` with every task recorded alive written ended at `at`: [`LOST`], its harness process
/// gone with it.
pub(crate) fn mark_lost(stored: &[Value], at: DateTime<Utc>) -> Vec<Value> {
    let mut marked = stored.to_vec();
    for task in marked.iter_mut().filter(|task| stored_alive(task)) {
        if let Some(fields) = task.as_object_mut() {
            fields.insert("state".to_owned(), LOST.into());
            fields.insert("ended_at".to_owned(), serde_json::json!(at));
        }
    }
    marked
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spawned(id: &str, kind: &str) -> AsyncTaskUpdate {
        AsyncTaskUpdate::Spawned {
            id: id.into(),
            kind: kind.into(),
            name: "cargo build".into(),
            description: None,
            tool_call_id: Some("call-1".into()),
        }
    }

    fn state(id: &str, state: &str) -> AsyncTaskUpdate {
        AsyncTaskUpdate::State {
            id: id.into(),
            state: state.into(),
            tool_call_id: None,
        }
    }

    #[test]
    fn a_task_runs_until_it_ends_and_a_cycles_task_is_not_kept() {
        let mut log = TaskLog::default();
        let now = Utc::now();
        let started = log.observe(Some("child"), &spawned("t1", "shell"), now);
        assert_eq!(started.as_ref().map(|t| t.state.as_str()), Some("running"));
        assert_eq!(started.unwrap().parent_id.as_deref(), Some("child"));
        assert!(log.any_running());
        assert_eq!(log.observe(None, &spawned("cycle", CYCLE_KIND), now), None);
        assert_eq!(log.observe(None, &state("cycle", "completed"), now), None);
        assert_eq!(
            log.observe(None, &state("t1", "running"), now),
            None,
            "no news"
        );
        let ended = log.observe(None, &state("t1", "completed"), now).unwrap();
        assert_eq!(ended.ended_at, Some(now));
        assert_eq!(ended.tool_call_id.as_deref(), Some("call-1"), "kept");
        assert!(!log.any_running());
        assert_eq!(log.kept().len(), 1);
    }

    #[test]
    fn running_tasks_of_a_gone_process_are_written_lost() {
        let at = Utc::now();
        let marked = mark_lost(
            &[
                json!({ "id": "a", "state": "running" }),
                json!({ "id": "b", "state": "completed" }),
            ],
            at,
        );
        assert_eq!(marked[0]["state"], LOST);
        assert!(marked[0]["ended_at"].is_string());
        assert_eq!(marked[1]["state"], "completed");
        assert!(stored_alive(&json!({ "state": "paused" })));
        assert!(!stored_running(&json!({ "state": "paused" })));
    }

    #[test]
    fn a_paused_task_is_shown_and_alive_but_no_work_and_an_announcement_again_merges() {
        let mut log = TaskLog::default();
        let now = Utc::now();
        log.observe(Some("child"), &spawned("t1", "shell"), now);
        let paused = log.observe(None, &state("t1", "paused"), now).unwrap();
        assert_eq!((paused.state.as_str(), paused.ended_at), ("paused", None));
        assert!(!log.any_running() && log.any_alive());
        let bare = AsyncTaskUpdate::Spawned {
            id: "t1".into(),
            kind: "shell".into(),
            name: String::new(),
            description: None,
            tool_call_id: None,
        };
        assert_eq!(log.observe(None, &bare, now), None, "it said nothing new");
        let kept = &log.kept()[0];
        assert_eq!(kept.name, "cargo build");
        assert_eq!(kept.tool_call_id.as_deref(), Some("call-1"));
        assert_eq!(kept.parent_id.as_deref(), Some("child"));
    }
}
