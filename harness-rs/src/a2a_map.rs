//! Maps orchestrator events to A2A stream frames and accumulates the final task.

use nasiko_react_agent::OrchestratorEvent;
use nasiko_types::a2a::{
    self as a, Artifact, StreamResponse, Task, TaskState, TaskStatus, agent_message, text_part,
};

/// Tracks one task's progress across events.
pub struct A2aMapper {
    pub task_id: String,
    pub context_id: String,
    pub artifact_id: String,
    pub text: String,
    pub error: Option<String>,
    pub done: bool,
    pub canceled: bool,
    chunks: usize,
}

impl A2aMapper {
    pub fn new(task_id: String, context_id: String) -> Self {
        Self {
            task_id,
            context_id,
            artifact_id: a::new_artifact_id(),
            text: String::new(),
            error: None,
            done: false,
            canceled: false,
            chunks: 0,
        }
    }

    /// Mark the task canceled; returns the terminal frame.
    pub fn cancel(&mut self) -> Vec<StreamResponse> {
        self.done = true;
        self.canceled = true;
        vec![StreamResponse::StatusUpdate(a::canceled(
            &self.task_id,
            &self.context_id,
        ))]
    }

    /// Event stream ended; fails the task unless it already finished.
    pub fn close(&mut self) -> Vec<StreamResponse> {
        if self.done {
            return Vec::new();
        }
        self.map(&OrchestratorEvent::Error {
            message: "run ended without a result".into(),
        })
    }

    /// Stream frames for one event (may be empty).
    pub fn map(&mut self, ev: &OrchestratorEvent) -> Vec<StreamResponse> {
        let (t, c) = (self.task_id.clone(), self.context_id.clone());
        match ev {
            OrchestratorEvent::Content { content } => {
                self.text.push_str(content);
                let append = self.chunks > 0;
                self.chunks += 1;
                vec![StreamResponse::ArtifactUpdate(a::text_chunk(
                    &t,
                    &c,
                    &self.artifact_id,
                    content,
                    append,
                    false,
                ))]
            }
            OrchestratorEvent::ToolCall { agent, message, .. } => {
                vec![StreamResponse::StatusUpdate(a::working_with_message(
                    &t,
                    &c,
                    agent_message(&c, &t, text_part(format!("tool {agent}: {message}"))),
                ))]
            }
            OrchestratorEvent::ToolResult { agent, success, .. } => {
                vec![StreamResponse::StatusUpdate(a::working_with_message(
                    &t,
                    &c,
                    agent_message(
                        &c,
                        &t,
                        text_part(format!(
                            "tool {agent} {}",
                            if *success { "ok" } else { "failed" }
                        )),
                    ),
                ))]
            }
            OrchestratorEvent::Done { .. } => {
                self.done = true;
                vec![StreamResponse::StatusUpdate(a::completed(&t, &c))]
            }
            OrchestratorEvent::Error { message } => {
                self.done = true;
                self.error = Some(message.clone());
                vec![StreamResponse::StatusUpdate(a::failed(&t, &c, message))]
            }
            _ => Vec::new(),
        }
    }

    /// Final task snapshot (completed with text artifact, or failed).
    pub fn final_task(&self) -> Task {
        let (state, message) = match &self.error {
            _ if self.canceled => (TaskState::Canceled, None),
            Some(e) => (
                TaskState::Failed,
                Some(agent_message(
                    &self.context_id,
                    &self.task_id,
                    text_part(e.clone()),
                )),
            ),
            None => (
                TaskState::Completed,
                Some(agent_message(
                    &self.context_id,
                    &self.task_id,
                    text_part(self.text.clone()),
                )),
            ),
        };
        let artifacts = (!self.text.is_empty()).then(|| {
            vec![Artifact {
                artifact_id: self.artifact_id.clone(),
                name: Some("response".into()),
                description: None,
                parts: vec![text_part(self.text.clone())],
                metadata: None,
                extensions: None,
            }]
        });
        Task {
            id: self.task_id.clone(),
            context_id: self.context_id.clone(),
            status: TaskStatus {
                state,
                message,
                timestamp: Some(chrono_now()),
            },
            artifacts,
            history: None,
            metadata: None,
        }
    }
}

fn chrono_now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_then_done() {
        let mut m = A2aMapper::new("t".into(), "c".into());
        let f = m.map(&OrchestratorEvent::Content {
            content: "he".into(),
        });
        assert!(matches!(&f[0], StreamResponse::ArtifactUpdate(u) if u.append == Some(false)));
        let f = m.map(&OrchestratorEvent::Content {
            content: "llo".into(),
        });
        assert!(matches!(&f[0], StreamResponse::ArtifactUpdate(u) if u.append == Some(true)));
        let f = m.map(&OrchestratorEvent::Done {
            turns: 1,
            context_compacted: false,
        });
        assert!(
            matches!(&f[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Completed)
        );
        assert!(m.done);
        let t = m.final_task();
        assert_eq!(t.status.state, TaskState::Completed);
        assert_eq!(t.artifacts.unwrap()[0].parts.len(), 1);
        assert_eq!(m.text, "hello");
    }

    #[test]
    fn error_fails_task() {
        let mut m = A2aMapper::new("t".into(), "c".into());
        let f = m.map(&OrchestratorEvent::Error {
            message: "boom".into(),
        });
        assert!(
            matches!(&f[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Failed)
        );
        assert_eq!(m.final_task().status.state, TaskState::Failed);
        assert!(
            m.map(&OrchestratorEvent::Thinking {
                content: "x".into()
            })
            .is_empty()
        );
    }

    #[test]
    fn cancel_and_close_are_terminal() {
        let mut m = A2aMapper::new("t".into(), "c".into());
        let f = m.cancel();
        assert!(
            matches!(&f[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Canceled)
        );
        assert!(m.close().is_empty());
        assert_eq!(m.final_task().status.state, TaskState::Canceled);
        let mut m = A2aMapper::new("t".into(), "c".into());
        let f = m.close();
        assert!(
            matches!(&f[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Failed)
        );
        assert!(m.done);
    }

    #[test]
    fn tool_events_are_working() {
        let mut m = A2aMapper::new("t".into(), "c".into());
        let f = m.map(&OrchestratorEvent::ToolCall {
            agent: "bash".into(),
            message: "{}".into(),
            turn: 0,
            policy_score: None,
        });
        assert!(
            matches!(&f[0], StreamResponse::StatusUpdate(s) if s.status.state == TaskState::Working)
        );
    }
}
