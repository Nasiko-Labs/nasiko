//! Bounded in-memory A2A state: per-context conversation history and task snapshots (pure).

use std::collections::{HashMap, VecDeque};

use nasiko_types::a2a::Task;
use tokio_util::sync::CancellationToken;

/// Max contexts kept; the least recently used is evicted beyond this.
pub const MAX_CONTEXTS: usize = 256;
/// Max (user, agent) turns kept per context.
pub const MAX_TURNS_PER_CONTEXT: usize = 20;
/// Max tasks kept for `tasks/get`.
pub const MAX_TASKS: usize = 1024;

/// One exchange in a conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Turn {
    pub user: String,
    pub agent: String,
}

/// Prompt text with prior turns of the conversation prepended as a transcript.
pub fn prompt_with_history(history: &[Turn], prompt: &str) -> String {
    if history.is_empty() {
        return prompt.to_string();
    }
    let mut s = String::from("Previous conversation:\n");
    for t in history {
        s.push_str(&format!("User: {}\nAssistant: {}\n", t.user, t.agent));
    }
    s.push_str("\nCurrent request:\n");
    s.push_str(prompt);
    s
}

/// A stored task and the token that cancels its run while it is live.
pub struct TaskEntry {
    pub task: Task,
    pub cancel: CancellationToken,
}

/// Bounded LRU-ish stores keyed by context id and task id.
#[derive(Default)]
pub struct A2aStore {
    contexts: HashMap<String, VecDeque<Turn>>,
    context_order: VecDeque<String>,
    tasks: HashMap<String, TaskEntry>,
    task_order: VecDeque<String>,
}

impl A2aStore {
    pub fn history(&self, context_id: &str) -> Vec<Turn> {
        self.contexts
            .get(context_id)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn push_turn(&mut self, context_id: &str, turn: Turn) {
        self.context_order.retain(|c| c != context_id);
        self.context_order.push_back(context_id.to_string());
        let q = self.contexts.entry(context_id.to_string()).or_default();
        q.push_back(turn);
        while q.len() > MAX_TURNS_PER_CONTEXT {
            q.pop_front();
        }
        while self.context_order.len() > MAX_CONTEXTS {
            if let Some(old) = self.context_order.pop_front() {
                self.contexts.remove(&old);
            }
        }
    }

    pub fn put_task(&mut self, task: Task, cancel: CancellationToken) {
        let id = task.id.clone();
        if self
            .tasks
            .insert(id.clone(), TaskEntry { task, cancel })
            .is_none()
        {
            self.task_order.push_back(id);
        }
        while self.task_order.len() > MAX_TASKS {
            if let Some(old) = self.task_order.pop_front() {
                self.tasks.remove(&old);
            }
        }
    }

    /// Replace a task snapshot, keeping its cancel token.
    pub fn update_task(&mut self, task: Task) {
        if let Some(e) = self.tasks.get_mut(&task.id) {
            e.task = task;
        }
    }

    pub fn task(&self, id: &str) -> Option<&TaskEntry> {
        self.tasks.get(id)
    }

    pub fn task_mut(&mut self, id: &str) -> Option<&mut TaskEntry> {
        self.tasks.get_mut(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_types::a2a::{TaskState, TaskStatus};

    fn turn(n: usize) -> Turn {
        Turn {
            user: format!("u{n}"),
            agent: format!("a{n}"),
        }
    }

    fn task(id: &str) -> Task {
        Task {
            id: id.into(),
            context_id: "c".into(),
            status: TaskStatus {
                state: TaskState::Working,
                message: None,
                timestamp: None,
            },
            artifacts: None,
            history: None,
            metadata: None,
        }
    }

    #[test]
    fn history_is_per_context_and_bounded() {
        let mut s = A2aStore::default();
        for n in 0..MAX_TURNS_PER_CONTEXT + 3 {
            s.push_turn("c1", turn(n));
        }
        s.push_turn("c2", turn(99));
        let h = s.history("c1");
        assert_eq!(h.len(), MAX_TURNS_PER_CONTEXT);
        assert_eq!(h[0], turn(3));
        assert_eq!(s.history("c2"), vec![turn(99)]);
        assert!(s.history("none").is_empty());
    }

    #[test]
    fn contexts_evict_least_recent() {
        let mut s = A2aStore::default();
        for n in 0..=MAX_CONTEXTS {
            s.push_turn(&format!("c{n}"), turn(n));
        }
        assert!(s.history("c0").is_empty());
        assert_eq!(s.history(&format!("c{MAX_CONTEXTS}")).len(), 1);
    }

    #[test]
    fn tasks_bounded_and_updatable() {
        let mut s = A2aStore::default();
        for n in 0..=MAX_TASKS {
            s.put_task(task(&format!("t{n}")), CancellationToken::new());
        }
        assert!(s.task("t0").is_none());
        let mut t = task("t1");
        t.status.state = TaskState::Completed;
        s.update_task(t);
        assert_eq!(
            s.task("t1").unwrap().task.status.state,
            TaskState::Completed
        );
    }

    #[test]
    fn prompt_includes_transcript() {
        assert_eq!(prompt_with_history(&[], "hi"), "hi");
        let p = prompt_with_history(&[turn(1)], "next");
        assert!(
            p.contains("User: u1\nAssistant: a1") && p.ends_with("next"),
            "{p}"
        );
    }
}
