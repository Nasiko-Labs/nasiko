//! Live per-step progress of a MAF run, for callers that watch a run as it happens (the chat
//! router's `run_dynamic_workflow` tool). Optional: queued runs pass no sink.

use serde::{Deserialize, Serialize};

/// Where a step is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Started,
    /// Still running; the agent just called one of its own tools (`tool` names it).
    Working,
    Success,
    Failed,
    AwaitingHuman,
}

impl StepStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Working => "working",
            Self::Success => "success",
            Self::Failed => "failed",
            Self::AwaitingHuman => "awaiting_human",
        }
    }
}

/// One step starting or ending.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepEvent {
    pub step_index: usize,
    pub agent: String,
    pub status: StepStatus,
    /// Set on a finished event only.
    pub duration_ms: Option<u64>,
    /// The step's agent-call tokens (see `StepResult::input_tokens` — often zero on the
    /// execution path) and MAF's own orchestration tokens for the step.
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub tokens_used: i64,
    /// On a `Working` event: the tool the step's agent called.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
}

/// The sink a run reports step events to.
pub type StepProgress = tokio::sync::mpsc::UnboundedSender<StepEvent>;

/// The event for a step that just began.
pub fn started(step_index: usize, agent: &str) -> StepEvent {
    StepEvent {
        step_index,
        agent: agent.to_string(),
        status: StepStatus::Started,
        duration_ms: None,
        input_tokens: 0,
        output_tokens: 0,
        tokens_used: 0,
        tool: None,
    }
}

/// The event for a step whose agent just called `tool`.
pub fn working(step_index: usize, agent: &str, tool: &str) -> StepEvent {
    StepEvent {
        status: StepStatus::Working,
        tool: Some(tool.to_string()),
        ..started(step_index, agent)
    }
}

/// The tool name in an agent's streamed status data part, when it is a tool call
/// (`{"type":"tool_call","tool"|"agent"|"name": …}`). Pure, so it is unit-tested.
pub fn tool_of(data: &serde_json::Value) -> Option<String> {
    if data.get("type").and_then(|t| t.as_str()) != Some("tool_call") {
        return None;
    }
    ["tool", "name", "agent"]
        .iter()
        .find_map(|k| data.get(*k).and_then(|v| v.as_str()))
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
}

/// The sink + step a running agent call reports its tool calls to. Task-local, so the deep
/// agent-call code needs no extra parameters; unset (queued runs, tests) means no reporting.
#[derive(Clone)]
pub struct StepTap {
    pub sink: StepProgress,
    pub step_index: usize,
    pub agent: String,
}

tokio::task_local! {
    pub static STEP_TAP: StepTap;
}

/// Reports an agent status data part as a `Working` event when it names a tool call.
pub fn tap_status_data(data: &serde_json::Value) {
    let Some(tool) = tool_of(data) else { return };
    let _ = STEP_TAP.try_with(|tap| {
        let _ = tap.sink.send(working(tap.step_index, &tap.agent, &tool));
    });
}

/// The event for a step that just ended with `status`.
pub fn finished(
    step_index: usize,
    agent: &str,
    status: StepStatus,
    duration_ms: u64,
    input_tokens: i64,
    output_tokens: i64,
    tokens_used: i64,
) -> StepEvent {
    StepEvent {
        step_index,
        agent: agent.to_string(),
        status,
        duration_ms: Some(duration_ms),
        input_tokens,
        output_tokens,
        tokens_used,
        tool: None,
    }
}

/// Sends `event` if there is a sink; a gone receiver is not an error for the run.
pub fn emit(sink: Option<&StepProgress>, event: StepEvent) {
    if let Some(tx) = sink {
        let _ = tx.send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn started_has_no_duration_or_tokens() {
        let e = started(2, "a");
        assert_eq!(e.status, StepStatus::Started);
        assert_eq!(e.duration_ms, None);
        assert_eq!((e.input_tokens, e.output_tokens, e.tokens_used), (0, 0, 0));
    }

    #[test]
    fn finished_carries_status_duration_tokens() {
        let e = finished(1, "b", StepStatus::AwaitingHuman, 42, 3, 4, 7);
        assert_eq!(e.status.as_str(), "awaiting_human");
        assert_eq!(e.duration_ms, Some(42));
        assert_eq!(
            serde_json::to_value(&e).unwrap()["status"],
            "awaiting_human"
        );
    }

    #[test]
    fn tool_of_reads_tool_calls_only() {
        use serde_json::json;
        assert_eq!(
            tool_of(&json!({"type":"tool_call","tool":"web_search"})).as_deref(),
            Some("web_search")
        );
        assert_eq!(
            tool_of(&json!({"type":"tool_call","agent":"paper"})).as_deref(),
            Some("paper")
        );
        assert_eq!(tool_of(&json!({"type":"thinking","tool":"x"})), None);
        assert_eq!(tool_of(&json!({"type":"tool_call","tool":" "})), None);
    }

    #[tokio::test]
    async fn tap_reports_inside_scope_only() {
        tap_status_data(&serde_json::json!({"type":"tool_call","tool":"t"}));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let tap = StepTap {
            sink: tx,
            step_index: 2,
            agent: "a".into(),
        };
        STEP_TAP
            .scope(tap, async {
                tap_status_data(&serde_json::json!({"type":"tool_call","tool":"usda"}));
                tap_status_data(&serde_json::json!({"type":"text"}));
            })
            .await;
        let e = rx.recv().await.unwrap();
        assert_eq!(
            (e.step_index, e.status, e.tool.as_deref()),
            (2, StepStatus::Working, Some("usda"))
        );
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn emit_sends_and_tolerates_none_or_closed() {
        emit(None, started(0, "x"));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        emit(Some(&tx), started(0, "x"));
        assert_eq!(rx.recv().await.unwrap().agent, "x");
        drop(rx);
        emit(Some(&tx), started(1, "y"));
    }
}
