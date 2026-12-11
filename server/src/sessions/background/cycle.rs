//! What the agent does on the root session with no prompt (a Claude Code cycle of its own after a
//! background subagent ends, or anything else it sends unprompted), saved as an assistant message
//! of its own: its text, its calls and where each came in it, tagged
//! `metadata.coding_agent.background = {task_id, origin}` (`coding::turn::ReplyKind::Background`).
//!
//! A cycle opens on the first thing the root says or does (text, a thought, a plan, a call) and
//! closes when the harness says it is over (`end::RootNews`), or when the phase or the backlog read
//! ends. It is never part of a turn's reply.

use agent_client_protocol::v1::schema::SessionUpdate;
use chrono::{DateTime, Utc};
use nasiko_acp_client::{CapturePolicy, TurnTelemetry};

use crate::coding::reply::{ReplyText, is_work};
use crate::coding::turn::{CycleOrigin, CycleStart, ReplyKind, TurnReply, elapsed_ms};

/// What a cycle's tool calls are attributed to in their accumulator, which builds their metadata
/// only (nothing of it is exported).
const CYCLE_SOURCE: &str = "background";

/// The root's cycles of a background phase (or a backlog read), one open at a time.
pub(crate) struct Cycles {
    /// The background phase the cycles belong to, when it is known.
    task_id: Option<String>,
    open: Option<Cycle>,
}

struct Cycle {
    /// Its id on the background phase's stream (`metadata.background_cycle.cycle_id`).
    id: String,
    reply: ReplyText,
    calls: TurnTelemetry,
    started_at: DateTime<Utc>,
}

impl Cycles {
    pub(crate) fn new(task_id: Option<String>) -> Self {
        Self {
            task_id,
            open: None,
        }
    }

    /// Fold one root update; the first one that is the agent's own work opens a cycle, whose start
    /// is returned.
    pub(crate) fn observe(&mut self, update: &SessionUpdate) -> Option<CycleStart> {
        if self.open.is_none() && !is_work(update) {
            return None;
        }
        let now = Utc::now();
        let opened = self.open.is_none();
        let cycle = self.open.get_or_insert_with(|| Cycle {
            id: uuid::Uuid::new_v4().to_string(),
            reply: ReplyText::default(),
            calls: TurnTelemetry::new(
                CYCLE_SOURCE,
                CYCLE_SOURCE,
                CYCLE_SOURCE,
                CYCLE_SOURCE,
                String::new(),
                CapturePolicy::MetadataOnly,
                now,
            ),
            started_at: now,
        });
        cycle.reply.observe(update);
        cycle.calls.observe(update, now);
        opened.then(|| CycleStart {
            id: cycle.id.clone(),
            started_at: cycle.started_at,
        })
    }

    /// The id of the cycle open now, if one is.
    pub(crate) fn open_id(&self) -> Option<&str> {
        self.open.as_ref().map(|cycle| cycle.id.as_str())
    }

    /// Close the open cycle, started by `origin`: the message it is saved as, or `None` when no
    /// cycle is open.
    pub(crate) fn close(&mut self, origin: CycleOrigin) -> Option<TurnReply> {
        let Cycle {
            reply,
            calls,
            started_at,
            ..
        } = self.open.take()?;
        let now = Utc::now();
        let parts = reply.into_parts();
        let tool_calls = calls
            .finish(now)
            .map(|event| event.turn.tool_calls)
            .unwrap_or_default();
        Some(TurnReply {
            text: parts.text,
            tool_calls,
            places: parts.places,
            subagents: Vec::new(),
            tasks: Vec::new(),
            duration_ms: elapsed_ms(started_at, now),
            kind: ReplyKind::Background {
                task_id: self.task_id.clone(),
                origin,
            },
            turn_error: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::background::end::{RootNews, RootRule};
    use serde_json::{Value, json};

    fn update(value: Value) -> SessionUpdate {
        serde_json::from_value(value).expect("a valid session update")
    }

    #[test]
    fn the_root_frames_after_claudes_answer_make_one_cycle_closed_by_its_marker() {
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/adapter_captures/claude-code/subagents/background.json"
        ))
        .unwrap();
        let root = fixture["root_session_id"].as_str().unwrap();
        let mut cycles = Cycles::new(Some("bg-1".into()));
        let mut saved = Vec::new();
        let frames = fixture["frames"].as_array().unwrap();
        for frame in frames.iter().skip(8) {
            if frame["session_id"] != root {
                continue;
            }
            let Some(raw) = frame.get("update") else {
                continue;
            };
            let root_update = update(raw.clone());
            cycles.observe(&root_update);
            if let RootNews::CycleClosed(origin) = RootRule::CycleMarker.read(&root_update) {
                saved.extend(cycles.close(CycleOrigin::Harness(origin)));
            }
        }
        assert!(
            cycles.close(CycleOrigin::Unnamed).is_none(),
            "nothing left open"
        );
        assert_eq!(saved.len(), 1);
        let cycle = &saved[0];
        assert_eq!(cycle.text, "FOLLOWUP: the scout has reported.");
        let metadata = cycle.metadata().expect("a cycle always says what it is");
        assert_eq!(
            metadata["coding_agent"]["background"],
            json!({ "task_id": "bg-1", "origin": "task-notification" })
        );
    }

    #[test]
    fn a_cycle_says_it_started_once_under_the_id_it_keeps_until_it_closes() {
        let mut cycles = Cycles::new(Some("bg-1".into()));
        let notice = update(json!({ "sessionUpdate": "session_info_update", "title": "t" }));
        let chunk = update(json!({
            "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": "hi" }
        }));
        assert_eq!(cycles.observe(&notice), None);
        let started = cycles
            .observe(&chunk)
            .expect("the first work opens a cycle");
        assert_eq!(cycles.open_id(), Some(started.id.as_str()));
        assert_eq!(cycles.observe(&chunk), None, "the cycle was open already");
        assert!(cycles.close(CycleOrigin::Unnamed).is_some());
        assert_eq!(cycles.open_id(), None);
        let next = cycles.observe(&chunk).expect("a new cycle");
        assert_ne!(next.id, started.id);
    }

    #[test]
    fn a_notice_opens_no_cycle_and_a_call_alone_is_one() {
        let mut cycles = Cycles::new(None);
        cycles.observe(&update(json!({
            "sessionUpdate": "session_info_update", "title": "t"
        })));
        assert!(cycles.close(CycleOrigin::Unnamed).is_none());
        cycles.observe(&update(json!({
            "sessionUpdate": "tool_call", "toolCallId": "c1", "title": "Run ls", "kind": "execute"
        })));
        let cycle = cycles.close(CycleOrigin::Backlog).expect("a call is work");
        assert_eq!(cycle.text, "");
        assert_eq!(cycle.tool_calls.len(), 1);
        let metadata = cycle.metadata().unwrap();
        assert_eq!(
            metadata["coding_agent"]["background"],
            json!({ "task_id": null, "origin": "backlog" })
        );
        assert_eq!(
            metadata["coding_agent"]["reply_offsets"],
            json!({ "c1": 0 })
        );
    }
}
