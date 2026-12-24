//! Maps orchestrator events to ACP session updates (pure, stateful only for call ids).

use std::collections::{HashMap, VecDeque};

use agent_client_protocol::schema::v1::{
    ContentChunk, SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
    ToolKind,
};
use nasiko_react_agent::OrchestratorEvent;

/// Result of mapping one event.
#[derive(Debug)]
pub enum AcpStep {
    Update(Box<SessionUpdate>),
    Done,
    Error(String),
    Skip,
}

/// Tool kind for a built-in tool name (either `_` or `-` separators).
pub fn tool_kind(name: &str) -> ToolKind {
    match name.replace('-', "_").as_str() {
        "read_file" => ToolKind::Read,
        "write_file" | "edit_file" => ToolKind::Edit,
        "glob" | "grep" => ToolKind::Search,
        "bash" => ToolKind::Execute,
        _ => ToolKind::Other,
    }
}

fn parse_json(s: &str) -> serde_json::Value {
    serde_json::from_str(s).unwrap_or_else(|_| serde_json::Value::String(s.to_string()))
}

/// Synthesizes tool call ids ("{turn}-{n}") and pairs results with calls by agent name.
#[derive(Default)]
pub struct AcpMapper {
    counter: usize,
    pending: HashMap<String, VecDeque<String>>,
}

impl AcpMapper {
    pub fn map(&mut self, ev: &OrchestratorEvent) -> AcpStep {
        match ev {
            OrchestratorEvent::Content { content } => AcpStep::Update(Box::new(
                SessionUpdate::AgentMessageChunk(ContentChunk::new(content.clone().into())),
            )),
            OrchestratorEvent::ToolCall {
                agent,
                message,
                turn,
                ..
            } => {
                self.counter += 1;
                let id = format!("{turn}-{}", self.counter);
                self.pending
                    .entry(agent.clone())
                    .or_default()
                    .push_back(id.clone());
                AcpStep::Update(Box::new(SessionUpdate::ToolCall(
                    ToolCall::new(id, agent.clone())
                        .kind(tool_kind(agent))
                        .status(ToolCallStatus::InProgress)
                        .raw_input(parse_json(message)),
                )))
            }
            OrchestratorEvent::ToolResult {
                agent,
                result,
                success,
                turn,
                ..
            } => {
                let id = self
                    .pending
                    .get_mut(agent)
                    .and_then(|q| q.pop_front())
                    .unwrap_or_else(|| {
                        self.counter += 1;
                        format!("{turn}-{}", self.counter)
                    });
                let status = if *success {
                    ToolCallStatus::Completed
                } else {
                    ToolCallStatus::Failed
                };
                AcpStep::Update(Box::new(SessionUpdate::ToolCallUpdate(
                    ToolCallUpdate::new(
                        id,
                        ToolCallUpdateFields::new()
                            .status(status)
                            .raw_output(serde_json::Value::String(result.clone())),
                    ),
                )))
            }
            OrchestratorEvent::Done { .. } => AcpStep::Done,
            OrchestratorEvent::Error { message } => AcpStep::Error(message.clone()),
            _ => AcpStep::Skip,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_call_and_result_share_id() {
        let mut m = AcpMapper::default();
        let c = m.map(&OrchestratorEvent::ToolCall {
            agent: "write-file".into(),
            message: r#"{"path":"a"}"#.into(),
            turn: 0,
            policy_score: None,
        });
        let AcpStep::Update(b) = c else {
            panic!("{c:?}")
        };
        let SessionUpdate::ToolCall(tc) = *b else {
            panic!()
        };
        assert_eq!(tc.tool_call_id.0.as_ref(), "0-1");
        assert_eq!(tc.kind, ToolKind::Edit);
        assert_eq!(tc.raw_input, Some(serde_json::json!({"path":"a"})));
        let r = m.map(&OrchestratorEvent::ToolResult {
            agent: "write-file".into(),
            result: "ok".into(),
            success: false,
            turn: 0,
            duration_ms: 1,
        });
        let AcpStep::Update(b) = r else {
            panic!("{r:?}")
        };
        let SessionUpdate::ToolCallUpdate(u) = *b else {
            panic!()
        };
        assert_eq!(u.tool_call_id.0.as_ref(), "0-1");
        assert_eq!(u.fields.status, Some(ToolCallStatus::Failed));
    }

    #[test]
    fn content_done_error() {
        let mut m = AcpMapper::default();
        assert!(matches!(
            m.map(&OrchestratorEvent::Content { content: "hi".into() }),
            AcpStep::Update(b) if matches!(*b, SessionUpdate::AgentMessageChunk(_))
        ));
        assert!(matches!(
            m.map(&OrchestratorEvent::Done {
                turns: 1,
                context_compacted: false
            }),
            AcpStep::Done
        ));
        assert!(matches!(
            m.map(&OrchestratorEvent::Error {
                message: "x".into()
            }),
            AcpStep::Error(_)
        ));
        assert!(matches!(
            m.map(&OrchestratorEvent::Thinking {
                content: "t".into()
            }),
            AcpStep::Skip
        ));
    }

    #[test]
    fn kinds() {
        assert_eq!(tool_kind("bash"), ToolKind::Execute);
        assert_eq!(tool_kind("read-file"), ToolKind::Read);
        assert_eq!(tool_kind("grep"), ToolKind::Search);
        assert_eq!(tool_kind("weather"), ToolKind::Other);
    }
}
