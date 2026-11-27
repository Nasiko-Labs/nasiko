//! Translate a coding-agent turn's events into the standard A2A `message/stream`
//! SSE a caller already understands — so a coding agent looks identical to every
//! other agent on the wire, and the chat UI needs no changes to render it.
//!
//! The events are built with the same `nasiko_types::a2a` constructors the
//! orchestrator's own streaming path uses, so the bytes on the wire match what
//! the client already consumes from an ordinary agent.
//!
//! Each frame also carries the turn's normalized event ([`super::events`]) as a data part,
//! tagged `metadata.kind`. Reply and thought text keep their text part, so a client that reads
//! only text sees the same stream as before.

use std::convert::Infallible;

use agent_client_protocol::schema::v1::{ContentBlock, SessionUpdate};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use nasiko_acp_client::TurnEvent;
use nasiko_types::a2a::{
    AwaitingHumanKind, Part, agent_message, awaiting_human, completed, data_part, failed,
    status_event, text_part, to_sse_data, working_with_message,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::args::{self, FileRead};
use super::events::{self, ApprovalWarning, EventStream, FileWork, PlanEntry};
use super::files::SessionFiles;
use super::modes::event::{ModeActor, ModeEvent};
use super::turn::CodingTurnEvent;

/// Which turn a stream belongs to, and which agent runs it.
pub struct StreamIds {
    pub task_id: String,
    pub context_id: String,
    /// The agent's name, reported as each tool call's `source.agent`.
    pub agent: String,
    /// The session's workspace, read to make diffs exact and to diff an edit that came without
    /// one. `None` keeps diffs as the agent sent them.
    pub files: Option<std::sync::Arc<dyn SessionFiles>>,
}

/// Stream a running turn's events back as A2A `message/stream` SSE.
pub fn turn_to_sse(events: mpsc::UnboundedReceiver<CodingTurnEvent>, ids: StreamIds) -> Response {
    let frames = frames(events, ids);
    let stream = async_stream::stream! {
        for await frame in frames {
            yield Ok::<Event, Infallible>(Event::default().data(frame));
        }
    };
    Sse::new(stream).into_response()
}

/// Translate a turn's events into the frames of an A2A stream: the `data` of each SSE event, in
/// order, ending with one terminal frame.
///
/// Each chunk of the agent's reply becomes a `working` status-update carrying the
/// text; the turn's end becomes a terminal `completed` (or `failed`, or `canceled`) status
/// update — which is how an A2A stream signals it's done (there is no separate
/// "final" flag on the event). The client can't tell this apart from an ordinary
/// agent's stream. Separate from [`turn_to_sse`] so a harness turn can publish the same frames
/// to every subscriber (`message/stream` and `tasks/resubscribe`).
pub fn frames(
    mut events: mpsc::UnboundedReceiver<CodingTurnEvent>,
    ids: StreamIds,
) -> impl futures::Stream<Item = String> + Send {
    let StreamIds {
        task_id,
        context_id,
        agent,
        files,
    } = ids;
    async_stream::stream! {
        let mut stream = EventStream::new(context_id.clone(), task_id.clone(), agent);
        let mut saw_terminal = false;
        // Accumulate the reply so the terminal COMPLETED can carry the full text.
        // The streamed chunks ride `working` status-updates, which a consuming UI
        // treats as live *activity*, not the reply; only text on the terminal
        // COMPLETED is read back as the reply (its `outcomeOf`/`replyText`). Without
        // it the turn settles as "no reply" and the UI warns the turn may still be
        // running on the next send, even though it completed.
        let mut reply = String::new();
        while let Some(event) = events.recv().await {
            match event {
                CodingTurnEvent::Turn(TurnEvent::Update(update)) => {
                    if let Some(text) = agent_text(&update) {
                        reply.push_str(&text);
                    }
                    for frame in update_frames(&mut stream, &task_id, &context_id, &update) {
                        yield frame;
                    }
                    for e in file_events(&mut stream, files.as_deref()).await {
                        yield event_sse(&task_id, &context_id, &e, None);
                    }
                }
                CodingTurnEvent::Turn(TurnEvent::Finished(_)) => {
                    saw_terminal = true;
                    if let Some(last) = stream.final_message() {
                        yield event_sse(&task_id, &context_id, &last, None);
                    }
                    yield completed_sse(&task_id, &context_id, &reply);
                    break;
                }
                CodingTurnEvent::Turn(TurnEvent::Failed(err)) => {
                    saw_terminal = true;
                    let (code, retryable) = events::error_code(&err);
                    let message = err.to_string();
                    let error = stream.error(code, &message, retryable);
                    yield event_sse(&task_id, &context_id, &error, None);
                    yield failed_sse(&task_id, &context_id, &message);
                    break;
                }
                // The caller cancelled the task (`tasks/cancel`).
                CodingTurnEvent::Canceled => {
                    saw_terminal = true;
                    yield canceled_sse(&task_id, &context_id);
                    break;
                }
                // Non-terminal: a tool call is paused for human approval. Emit the
                // `hitl` data frame so the chat UI renders the inline approve/reject
                // card live, then keep streaming — the turn resumes on its own once
                // the delegate is answered.
                CodingTurnEvent::AwaitingApproval { hitl_id, question, expires_at } => {
                    let warnings = approval_warnings(&stream, files.as_deref(), &question).await;
                    for e in stream.approval_pending(hitl_id, &question, expires_at, warnings) {
                        yield event_sse(&task_id, &context_id, &e, None);
                    }
                    yield hitl_frame_sse(&task_id, &context_id, hitl_id, &question);
                }
                CodingTurnEvent::ApprovalSettled(settled) => {
                    for e in stream.approval_settled(settled) {
                        yield event_sse(&task_id, &context_id, &e, None);
                    }
                }
                // Non-terminal: the session's mode was applied, or the gate refused a tool call.
                // Nasiko ran a command or decided a write for the agent: shown on its tool call.
                CodingTurnEvent::Terminal { block, authorization } => {
                    if let Some(e) = stream.terminal(block, authorization) {
                        yield event_sse(&task_id, &context_id, &e, None);
                    }
                }
                CodingTurnEvent::FileDecided { path, authorization } => {
                    if let Some(e) = stream.enforced(&path, authorization) {
                        yield event_sse(&task_id, &context_id, &e, None);
                    }
                }
                CodingTurnEvent::Mode(event) => {
                    yield mode_sse(&task_id, &context_id, &event);
                }
                // The agent changed its own mode (Claude leaving plan mode, say): worth showing,
                // since it can mean the agent now asks for less than the session's mode expects.
                CodingTurnEvent::Turn(TurnEvent::ModeChanged { mode_id }) => {
                    let switched = ModeEvent::Switched {
                        agent_mode_id: mode_id,
                        by: ModeActor::Agent,
                    };
                    yield mode_sse(&task_id, &context_id, &switched);
                }
            }
        }
        // The engine dropped the stream without a terminal event (e.g. the turn's
        // connection was lost mid-flight). Close with a `failed` so the client
        // isn't left waiting on a stream that will never complete.
        if !saw_terminal {
            let message = "coding-agent turn ended without completing";
            let error = stream.error("turn_incomplete", message, true);
            yield event_sse(&task_id, &context_id, &error, None);
            yield failed_sse(&task_id, &context_id, message);
        }
    }
}

/// Do the workspace reads the stream asked for, and return what they let it say: an exact diff,
/// or git's diff of an edit that came without one. Without a workspace the reads are dropped.
async fn file_events(
    stream: &mut EventStream,
    files: Option<&dyn SessionFiles>,
) -> Vec<events::Event> {
    let work = stream.take_work();
    let Some(files) = files else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in work {
        match item {
            FileWork::Read { tool_id, paths } => {
                let mut reads = std::collections::HashMap::new();
                for path in paths {
                    let read = files.read(&path).await;
                    reads.insert(path, read);
                }
                out.extend(stream.upgraded(&tool_id, &reads));
            }
            FileWork::GitDiff { tool_id, paths } => {
                let diff = files.git_diff(&paths).await;
                out.extend(stream.git_diffed(&tool_id, &paths, diff));
            }
        }
    }
    out
}

/// A warning for each file an approval's diff was made from that no longer holds what it did at
/// the preview. A file that can't be read is not reported as changed.
async fn approval_warnings(
    stream: &EventStream,
    files: Option<&dyn SessionFiles>,
    question: &serde_json::Value,
) -> Vec<ApprovalWarning> {
    let Some(files) = files else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    for (path, hash) in stream.preview_hashes(events::approval_tool_id(question)) {
        let changed = match files.read(&path).await {
            FileRead::Text(text) => args::base_hash(&text) != hash,
            FileRead::Missing => true,
            FileRead::Unreadable => false,
        };
        if changed {
            warnings.push(ApprovalWarning::changed_since_preview(&path));
        }
    }
    warnings
}

/// The frames one agent update produces: its normalized event, and for a tool call the
/// `tool_call` frame earlier clients read (kept for one release).
fn update_frames(
    stream: &mut EventStream,
    task_id: &str,
    context_id: &str,
    update: &SessionUpdate,
) -> Vec<String> {
    let mut frames = Vec::with_capacity(2);
    let event = match update {
        SessionUpdate::AgentMessageChunk(_) => agent_text(update).map(|text| {
            let event = stream.message(&text);
            (event, Some(text_part(text)))
        }),
        SessionUpdate::AgentThoughtChunk(chunk) => match &chunk.content {
            ContentBlock::Text(t) if !t.text.is_empty() => {
                Some((stream.thought(&t.text), Some(text_part(t.text.clone()))))
            }
            _ => None,
        },
        SessionUpdate::Plan(plan) => {
            let entries = plan
                .entries
                .iter()
                .map(|e| PlanEntry {
                    content: e.content.clone(),
                    priority: e.priority.clone(),
                    status: e.status.clone(),
                })
                .collect();
            Some((stream.plan(entries), None))
        }
        SessionUpdate::ToolCall(call) => {
            frames.push(legacy_tool_call_sse(task_id, context_id, update));
            Some((stream.tool_call(call), None))
        }
        SessionUpdate::ToolCallUpdate(change) => {
            frames.push(legacy_tool_call_sse(task_id, context_id, update));
            stream.tool_update(change).map(|e| (e, None))
        }
        // A mode change is shown from the `TurnEvent::ModeChanged` that follows this update.
        _ => None,
    };
    if let Some((event, text)) = event {
        frames.push(event_sse(task_id, context_id, &event, text));
    }
    frames
}

/// A terminal `canceled` status-update.
fn canceled_sse(task_id: &str, context_id: &str) -> String {
    to_sse_data(&status_event(nasiko_types::a2a::canceled(
        task_id, context_id,
    )))
}

/// The visible reply text in an agent message chunk, if this update carries one.
/// Thoughts, tool calls, plans and other update kinds aren't part of the
/// user-visible reply, so they're skipped (v1 streams the agent's answer text).
/// `pub(crate)` so the turn driver can reuse it to accumulate the reply for
/// persistence (see `coding::turn::drive_turn`).
pub(crate) fn agent_text(update: &SessionUpdate) -> Option<String> {
    match update {
        SessionUpdate::AgentMessageChunk(chunk) => match &chunk.content {
            ContentBlock::Text(t) if !t.text.is_empty() => Some(t.text.clone()),
            _ => None,
        },
        _ => None,
    }
}

/// The `tool_call` frame clients read before the `tool` event existed: identity and status
/// only. Kept for one release so they keep working while they move to `tool`.
fn legacy_tool_call_sse(task_id: &str, context_id: &str, update: &SessionUpdate) -> String {
    let part = match update {
        SessionUpdate::ToolCall(call) => data_part(serde_json::json!({
            "id": call.tool_call_id.0,
            "title": args::mask_title(&call.title),
            "tool_kind": call.kind,
            "status": call.status,
        })),
        SessionUpdate::ToolCallUpdate(update) => data_part(serde_json::json!({
            "id": update.tool_call_id.0,
            "title": update.fields.title.as_deref().map(args::mask_title),
            "tool_kind": update.fields.kind,
            "status": update.fields.status,
        })),
        _ => data_part(serde_json::Value::Null),
    };
    working_sse_tagged(task_id, context_id, vec![part], "tool_call")
}

/// A `working` status-update carrying one normalized event, tagged `metadata.kind` with its
/// name. `text` goes first, so a client that reads only text parts sees the reply or thought.
fn event_sse(task_id: &str, context_id: &str, event: &events::Event, text: Option<Part>) -> String {
    let data = serde_json::to_value(event).unwrap_or(serde_json::Value::Null);
    let parts = text.into_iter().chain([data_part(data)]).collect();
    working_sse_tagged(task_id, context_id, parts, event.body.kind())
}

/// A `working` status-update announcing a fact about the session's mode (see [`ModeEvent`]),
/// tagged `metadata.kind = "mode"`.
fn mode_sse(task_id: &str, context_id: &str, event: &ModeEvent) -> String {
    working_sse_tagged(
        task_id,
        context_id,
        vec![data_part(event.to_json())],
        "mode",
    )
}

/// A `working` status-update with `parts`, tagged `metadata.kind = kind`.
fn working_sse_tagged(task_id: &str, context_id: &str, parts: Vec<Part>, kind: &str) -> String {
    let mut message = agent_message(context_id, task_id, data_part(serde_json::Value::Null));
    message.parts = parts;
    let mut event = working_with_message(task_id, context_id, message);
    event.metadata = Some(std::collections::HashMap::from_iter([(
        "kind".to_owned(),
        serde_json::Value::from(kind),
    )]));
    to_sse_data(&status_event(event))
}

/// The terminal `completed` status-update that ends the stream, carrying the full
/// reply text. A consumer reads this text as the turn's reply (its streamed
/// `working` chunks are treated as activity only), so without it the turn settles
/// as "no reply." Empty when the agent produced no visible text.
fn completed_sse(task_id: &str, context_id: &str, reply: &str) -> String {
    let mut event = completed(task_id, context_id);
    if !reply.trim().is_empty() {
        event.status.message = Some(agent_message(context_id, task_id, text_part(reply)));
    }
    to_sse_data(&status_event(event))
}

/// A terminal `failed` status-update carrying the error text.
fn failed_sse(task_id: &str, context_id: &str, error: &str) -> String {
    // (see `canceled_sse` for the user-cancel counterpart)
    to_sse_data(&status_event(failed(task_id, context_id, error)))
}

/// A non-terminal `input-required` status carrying the `hitl` data frame for a
/// pending tool approval. The frame (`{type:"hitl", id, kind, context_id,
/// question}`) is what the chat UI reads to render the inline approve/reject card
/// and to resolve it via `POST /api/hitl/{id}/resolve` — the same shape the
/// orchestrator's `build_hitl_stream_data` emits. `question` carries the ACP
/// tool-call and the offered options.
fn hitl_frame_sse(
    task_id: &str,
    context_id: &str,
    hitl_id: Uuid,
    question: &serde_json::Value,
) -> String {
    let payload = serde_json::json!({
        "type": "hitl",
        "id": hitl_id.to_string(),
        "kind": "tool_approval",
        "task_id": task_id,
        "context_id": context_id,
        "question": question,
    });
    let message = agent_message(context_id, task_id, data_part(payload));
    to_sse_data(&status_event(awaiting_human(
        task_id,
        context_id,
        AwaitingHumanKind::InputRequired,
        message,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::schema::v1::ContentChunk;
    use nasiko_types::a2a::{completed, failed, status_event, to_sse_data};

    /// Run `events` through [`frames`] and parse every frame.
    fn run(events: Vec<CodingTurnEvent>) -> Vec<serde_json::Value> {
        run_with(events, None)
    }

    /// [`run`], with a workspace to read.
    fn run_with(
        events: Vec<CodingTurnEvent>,
        files: Option<std::sync::Arc<dyn SessionFiles>>,
    ) -> Vec<serde_json::Value> {
        let (tx, rx) = mpsc::unbounded_channel();
        for e in events {
            tx.send(e).unwrap();
        }
        drop(tx);
        let ids = StreamIds {
            task_id: "t1".into(),
            context_id: "c1".into(),
            agent: "opencode".into(),
            files,
        };
        let frames: Vec<String> =
            futures::executor::block_on(futures::StreamExt::collect(frames(rx, ids)));
        frames
            .iter()
            .map(|f| serde_json::from_str(f).unwrap())
            .collect()
    }

    fn update(u: SessionUpdate) -> CodingTurnEvent {
        CodingTurnEvent::Turn(TurnEvent::Update(Box::new(u)))
    }

    /// The frame's `metadata.kind` and its normalized event (the data part), if any.
    fn tagged(frame: &serde_json::Value) -> (Option<&str>, Option<&serde_json::Value>) {
        let update = frame
            .get("statusUpdate")
            .or_else(|| frame.pointer("/result/statusUpdate"))
            .or_else(|| frame.get("result"))
            .unwrap_or(frame);
        let kind = update.pointer("/metadata/kind").and_then(|k| k.as_str());
        let data = update
            .pointer("/status/message/parts")
            .and_then(|p| p.as_array())
            .and_then(|parts| parts.iter().find_map(|p| p.get("data")));
        (kind, data)
    }

    #[test]
    fn reply_and_thought_keep_their_text_and_carry_the_event() {
        let frames = run(vec![
            update(SessionUpdate::AgentThoughtChunk(ContentChunk::new(
                "hmm".into(),
            ))),
            update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
                "hi".into(),
            ))),
            CodingTurnEvent::Turn(TurnEvent::Finished(nasiko_acp_client::StopReason::EndTurn)),
        ]);
        let thought = frames[0].to_string();
        assert!(thought.contains("TASK_STATE_WORKING"), "{thought}");
        assert!(
            thought.contains("\"text\":\"hmm\""),
            "the text part stays: {thought}"
        );
        let (kind, data) = tagged(&frames[0]);
        assert_eq!(kind, Some("thought"));
        assert_eq!(data.unwrap()["event"], "thought");

        let (kind, data) = tagged(&frames[1]);
        assert_eq!(kind, Some("message"));
        assert_eq!(data.unwrap()["text"], "hi");
        assert_eq!(data.unwrap()["seq"], 2);

        // The closing answer, then the terminal frame with the whole reply.
        let (kind, data) = tagged(&frames[2]);
        assert_eq!(kind, Some("message"));
        assert_eq!(data.unwrap()["final"], true);
        assert!(frames[3].to_string().contains("TASK_STATE_COMPLETED"));
        assert_eq!(frames.len(), 4);
    }

    #[test]
    fn a_tool_call_sends_the_legacy_frame_and_the_tool_event() {
        use agent_client_protocol::schema::v1::{
            Diff, ToolCall, ToolCallContent, ToolCallStatus, ToolKind,
        };
        let call = ToolCall::new("call_1", "Edit a.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .content(vec![ToolCallContent::Diff(Diff::new("/w/a.rs", "new"))]);
        let frames = run(vec![update(SessionUpdate::ToolCall(call))]);
        let (kind, legacy) = tagged(&frames[0]);
        assert_eq!(kind, Some("tool_call"));
        assert_eq!(legacy.unwrap()["id"], "call_1");
        let (kind, tool) = tagged(&frames[1]);
        assert_eq!(kind, Some("tool"));
        let tool = tool.unwrap();
        assert_eq!(tool["tool_id"], "call_1");
        assert_eq!(tool["source"]["agent"], "opencode");
        assert_eq!(tool["args"]["view"], "diff");
        assert_eq!(tool["args"]["diff_source"], "acp_diff");
        assert_eq!(tool["risk"]["reasons"][0]["code"], "outside_workspace");
        assert!(
            tool.get("blocks").is_none(),
            "the proposed diff is the args"
        );
    }

    #[test]
    fn an_approval_links_its_tool_then_the_hitl_frame_follows() {
        use agent_client_protocol::schema::v1::ToolCall;
        let hitl_id = Uuid::from_u128(9);
        let question = serde_json::json!({
            "tool_call": {"toolCallId": "call_1"},
            "options": [{"optionId": "once", "name": "Allow", "kind": "allow_once"}],
        });
        let frames = run(vec![
            update(SessionUpdate::ToolCall(ToolCall::new(
                "call_1",
                "Edit a.rs",
            ))),
            CodingTurnEvent::AwaitingApproval {
                hitl_id,
                question,
                expires_at: None,
            },
            CodingTurnEvent::ApprovalSettled(events::ApprovalSettled {
                hitl_id,
                tool_id: "call_1".into(),
                status: events::ApprovalStatus::Approved,
                scope: Some("once".into()),
                note: None,
            }),
        ]);
        let kinds: Vec<_> = frames.iter().map(|f| tagged(f).0).collect();
        assert_eq!(
            kinds,
            [
                Some("tool_call"),
                Some("tool"),
                Some("tool"),
                Some("approval"),
                None, // the hitl frame the chat UI renders its card from
                Some("approval"),
                Some("tool"),
                Some("error"), // the stream ended without a terminal event
                None,          // and closes with `failed`
            ]
        );
        assert_eq!(tagged(&frames[2]).1.unwrap()["status"], "awaiting_approval");
        assert_eq!(tagged(&frames[3]).1.unwrap()["tool_id"], "call_1");
        assert!(frames[4].to_string().contains("\"type\":\"hitl\""));
        assert_eq!(tagged(&frames[5]).1.unwrap()["chosen"], "allow");
        assert_eq!(tagged(&frames[6]).1.unwrap()["status"], "approved");
    }

    #[test]
    fn an_agent_changing_its_own_mode_is_a_mode_event_by_the_agent() {
        let legacy: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "current_mode_update", "currentModeId": "acceptEdits"
        }))
        .unwrap();
        // The client sends the update, then the ModeChanged it carried.
        let frames = run(vec![
            update(legacy),
            CodingTurnEvent::Turn(TurnEvent::ModeChanged {
                mode_id: "acceptEdits".to_owned(),
            }),
        ]);
        let modes: Vec<_> = frames
            .iter()
            .map(tagged)
            .filter(|(kind, _)| *kind == Some("mode"))
            .collect();
        assert_eq!(modes.len(), 1, "one notice per switch, not one per event");
        let data = modes[0].1.unwrap();
        assert_eq!(data["event"], "switched");
        assert_eq!(data["agent_mode_id"], "acceptEdits");
        assert_eq!(data["by"], "agent");
    }

    #[test]
    fn a_config_update_that_does_not_name_a_mode_is_not_a_mode_event() {
        let model_only: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "config_option_update",
            "configOptions": [{
                "id": "model", "name": "Model", "category": "model", "type": "select",
                "currentValue": "m1", "options": [{ "value": "m1", "name": "M1" }]
            }]
        }))
        .unwrap();
        let frames = run(vec![update(model_only)]);
        assert!(frames.iter().all(|f| tagged(f).0 != Some("mode")));
    }

    #[test]
    fn a_mode_event_is_streamed_as_a_working_update_tagged_mode() {
        let frames = run(vec![CodingTurnEvent::Mode(ModeEvent::Applied {
            canonical: nasiko_types::session_mode::SessionMode::Plan,
            agent_mode_id: Some("plan".to_owned()),
            by: ModeActor::User,
            warning: None,
        })]);
        // The mode frame comes first; the stream then closes with a failure for want of a terminal.
        assert!(frames[0].to_string().contains("TASK_STATE_WORKING"));
        let (kind, data) = tagged(&frames[0]);
        assert_eq!(kind, Some("mode"));
        let data = data.unwrap();
        assert_eq!(data["event"], "applied");
        assert_eq!(data["canonical"], "plan");
    }

    #[test]
    fn a_failed_turn_sends_an_error_event_before_the_failed_frame() {
        let frames = run(vec![CodingTurnEvent::Turn(TurnEvent::Failed(
            nasiko_acp_client::AcpError::ConnectionClosed,
        ))]);
        let (kind, error) = tagged(&frames[0]);
        assert_eq!(kind, Some("error"));
        assert_eq!(error.unwrap()["code"], "connection_lost");
        assert_eq!(error.unwrap()["retryable"], true);
        assert!(frames[1].to_string().contains("TASK_STATE_FAILED"));
    }

    #[test]
    fn a_stream_that_just_stops_reports_an_incomplete_turn() {
        let frames = run(vec![]);
        assert_eq!(tagged(&frames[0]).1.unwrap()["code"], "turn_incomplete");
        assert!(frames[1].to_string().contains("TASK_STATE_FAILED"));
    }

    #[test]
    fn agent_message_text_is_extracted() {
        let update = SessionUpdate::AgentMessageChunk(ContentChunk::new("hello".into()));
        assert_eq!(agent_text(&update).as_deref(), Some("hello"));
    }

    #[test]
    fn non_reply_updates_are_skipped() {
        // Agent thoughts are internal reasoning, not the visible reply.
        let thought = SessionUpdate::AgentThoughtChunk(ContentChunk::new("thinking".into()));
        assert_eq!(agent_text(&thought), None);
        // An empty chunk carries nothing to show.
        let empty = SessionUpdate::AgentMessageChunk(ContentChunk::new("".into()));
        assert_eq!(agent_text(&empty), None);
    }

    #[test]
    fn awaiting_approval_emits_a_hitl_frame_the_ui_can_render() {
        // The pause is a non-terminal input-required status whose message carries
        // the `hitl` data frame: id + kind + question, which the chat UI reads to
        // render the inline approve/reject card and to call the resolve API.
        let id = uuid::Uuid::from_u128(0x1234_5678);
        let question = serde_json::json!({
            "kind": "acp_tool_permission",
            "tool_call": { "title": "Edit /etc/hosts" },
            "options": [{ "optionId": "once", "kind": "allow_once" }],
        });
        let data = to_sse_data(&status_event(nasiko_types::a2a::awaiting_human(
            "t1",
            "c1",
            nasiko_types::a2a::AwaitingHumanKind::InputRequired,
            nasiko_types::a2a::agent_message(
                "c1",
                "t1",
                nasiko_types::a2a::data_part(serde_json::json!({
                    "type": "hitl",
                    "id": id.to_string(),
                    "kind": "tool_approval",
                    "context_id": "c1",
                    "question": question,
                })),
            ),
        )));
        assert!(data.contains("TASK_STATE_INPUT_REQUIRED"), "got: {data}");
        assert!(
            data.contains("\"type\":\"hitl\""),
            "must carry a hitl frame: {data}"
        );
        assert!(
            data.contains("tool_approval"),
            "frame kind must be tool_approval"
        );
        assert!(data.contains(&id.to_string()), "must carry the hitl id");
        assert!(
            data.contains("Edit /etc/hosts"),
            "must carry the tool-call question"
        );
    }

    #[test]
    fn completed_carries_the_reply_so_the_turn_settles_as_a_reply() {
        // The reply rides the terminal COMPLETED (mirrors `completed_sse`); a
        // consumer reads the streamed `working` chunks as activity, so only this
        // text settles the turn as a reply rather than "no reply".
        let mut event = completed("t1", "c1");
        event.status.message = Some(agent_message("c1", "t1", text_part("the answer")));
        let data = to_sse_data(&status_event(event));
        assert!(data.contains("TASK_STATE_COMPLETED"), "got: {data}");
        assert!(
            data.contains("the answer"),
            "reply text must ride the completed event: {data}"
        );
    }

    #[test]
    fn terminal_events_serialize_with_the_right_a2a_state() {
        // completed → the stream's "done, ok" signal.
        let done = to_sse_data(&status_event(completed("t1", "c1")));
        assert!(done.contains("TASK_STATE_COMPLETED"), "got: {done}");
        assert!(done.contains("c1") && done.contains("t1"));

        // failed → carries the error text so the client can show it.
        let err = to_sse_data(&status_event(failed("t1", "c1", "boom")));
        assert!(err.contains("TASK_STATE_FAILED"), "got: {err}");
        assert!(
            err.contains("boom"),
            "error text must ride the event: {err}"
        );
    }

    /// A workspace whose files hold what the test says, read once each in order: the second
    /// read of a file gets its second content, so a test can change a file between reads.
    struct FakeFiles {
        reads: std::sync::Mutex<std::collections::HashMap<String, Vec<FileRead>>>,
        diff: crate::coding::files::GitDiff,
    }

    impl FakeFiles {
        fn workspace(
            files: &[(&str, &[&str])],
            diff: crate::coding::files::GitDiff,
        ) -> std::sync::Arc<dyn SessionFiles> {
            let reads = files
                .iter()
                .map(|(path, texts)| {
                    let texts = texts
                        .iter()
                        .rev()
                        .map(|t| FileRead::Text((*t).to_owned()))
                        .collect();
                    ((*path).to_owned(), texts)
                })
                .collect();
            std::sync::Arc::new(Self {
                reads: std::sync::Mutex::new(reads),
                diff,
            })
        }
    }

    impl SessionFiles for FakeFiles {
        fn read<'a>(&'a self, path: &'a str) -> futures::future::BoxFuture<'a, FileRead> {
            let mut reads = self.reads.lock().unwrap();
            let read = match reads.get_mut(path) {
                None => FileRead::Missing,
                Some(texts) if texts.len() > 1 => texts.pop().unwrap(),
                Some(texts) => texts.first().cloned().unwrap_or(FileRead::Missing),
            };
            Box::pin(async move { read })
        }

        fn git_diff<'a>(
            &'a self,
            _paths: &'a [String],
        ) -> futures::future::BoxFuture<'a, crate::coding::files::GitDiff> {
            let diff = self.diff.clone();
            Box::pin(async move { diff })
        }
    }

    const AUTH_RS: &str = "fn verify() {\n    let user = find().unwrap();\n    Ok(user)\n}\n";

    fn claude_edit() -> agent_client_protocol::schema::v1::ToolCall {
        use agent_client_protocol::schema::v1::{ToolCall, ToolCallStatus, ToolKind};
        ToolCall::new("t_edit", "Edit auth.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .raw_input(serde_json::json!({
                "file_path": "/workspace/auth.rs",
                "old_string": "find().unwrap()",
                "new_string": "find()?"
            }))
    }

    /// Every normalized `tool` event's data, in order.
    fn tool_events(frames: &[serde_json::Value]) -> Vec<serde_json::Value> {
        frames
            .iter()
            .filter_map(|f| match tagged(f) {
                (Some("tool"), Some(data)) => Some(data.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_snippet_edit_is_made_exact_from_the_workspace() {
        let files = FakeFiles::workspace(
            &[("/workspace/auth.rs", &[AUTH_RS])],
            crate::coding::files::GitDiff::Unavailable,
        );
        let frames = run_with(
            vec![update(SessionUpdate::ToolCall(claude_edit()))],
            Some(files),
        );
        let tools = tool_events(&frames);
        assert_eq!(tools[0]["args"]["files"][0]["exact_reason"], "snippet_only");
        let exact = &tools[1]["args"]["files"][0];
        assert_eq!(exact["exact"], true, "{exact}");
        assert_eq!(exact["exact_upgraded_from"], "snippet");
        assert_eq!(exact["hunks"][0]["old_start"], 1);
        assert_eq!(exact["base_hash"], crate::coding::args::base_hash(AUTH_RS));
        assert_eq!(tools[1]["tool_id"], "t_edit");
        assert!(tools[1].get("status").is_none(), "only the view changed");
    }

    #[test]
    fn without_a_workspace_the_snippet_stays_as_sent() {
        let frames = run(vec![update(SessionUpdate::ToolCall(claude_edit()))]);
        assert_eq!(tool_events(&frames).len(), 1);
    }

    #[test]
    fn an_approval_warns_when_the_file_changed_since_the_preview() {
        let question = serde_json::json!({
            "tool_call": {"toolCallId": "t_edit"},
            "options": [{"optionId": "a", "name": "Allow", "kind": "allow_once"}]
        });
        let changed = AUTH_RS.replace("verify", "verify_v2");
        let files = FakeFiles::workspace(
            &[("/workspace/auth.rs", &[AUTH_RS, &changed])],
            crate::coding::files::GitDiff::Unavailable,
        );
        let frames = run_with(
            vec![
                update(SessionUpdate::ToolCall(claude_edit())),
                CodingTurnEvent::AwaitingApproval {
                    hitl_id: Uuid::from_u128(1),
                    question,
                    expires_at: None,
                },
            ],
            Some(files),
        );
        let approval = frames
            .iter()
            .find_map(|f| match tagged(f) {
                (Some("approval"), Some(data)) => Some(data.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            approval["warnings"][0]["code"], "file_changed_since_preview",
            "{approval}"
        );
        assert_eq!(approval["warnings"][0]["path"], "/workspace/auth.rs");
    }

    #[test]
    fn an_unchanged_file_raises_no_warning() {
        let question = serde_json::json!({"tool_call": {"toolCallId": "t_edit"}, "options": []});
        let files = FakeFiles::workspace(
            &[("/workspace/auth.rs", &[AUTH_RS])],
            crate::coding::files::GitDiff::Unavailable,
        );
        let frames = run_with(
            vec![
                update(SessionUpdate::ToolCall(claude_edit())),
                CodingTurnEvent::AwaitingApproval {
                    hitl_id: Uuid::from_u128(1),
                    question,
                    expires_at: None,
                },
            ],
            Some(files),
        );
        let approval = frames
            .iter()
            .find_map(|f| match tagged(f) {
                (Some("approval"), Some(data)) => Some(data.clone()),
                _ => None,
            })
            .unwrap();
        assert!(approval.get("warnings").is_none(), "{approval}");
    }

    #[test]
    fn the_legacy_tool_call_frame_and_the_tool_event_mask_the_title() {
        use agent_client_protocol::schema::v1::{
            ToolCall, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
        };
        let call = ToolCall::new("t_run", "curl -u admin:hunter2 https://x.test")
            .kind(ToolKind::Execute)
            .status(ToolCallStatus::Pending);
        let mut renamed = ToolCallUpdateFields::default();
        renamed.title = Some("export API_KEY=sk-proj-AbCdEfGhIjKlMnOpQrStUvWx".to_owned());
        let frames = run(vec![
            update(SessionUpdate::ToolCall(call)),
            update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "t_run".to_owned(),
                renamed,
            ))),
        ]);

        let legacy: Vec<&serde_json::Value> = frames
            .iter()
            .filter_map(|f| match tagged(f) {
                (Some("tool_call"), Some(data)) => Some(data),
                _ => None,
            })
            .collect();
        assert_eq!(legacy.len(), 2);
        assert_eq!(legacy[0]["title"], "curl -u admin:•••• https://x.test");
        assert_eq!(legacy[1]["title"], "export API_KEY=••••");
        let tools = tool_events(&frames);
        assert_eq!(tools[0]["title"], "curl -u admin:•••• https://x.test");
        assert_eq!(tools[1]["title"], "export API_KEY=••••");
        let everything = serde_json::to_string(&frames).unwrap();
        assert!(
            !everything.contains("hunter2") && !everything.contains("AbCdEfGh"),
            "{everything}"
        );
    }

    /// An edit the agent describes only by title and location, as a loosely-typed adapter does.
    fn edit_without_a_diff() -> Vec<CodingTurnEvent> {
        use agent_client_protocol::schema::v1::{
            ToolCall, ToolCallLocation, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
            ToolKind,
        };
        let call = ToolCall::new("t_w", "Write handler.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::InProgress)
            .locations(vec![ToolCallLocation::new("/workspace/src/handler.rs")]);
        let mut done = ToolCallUpdateFields::default();
        done.status = Some(ToolCallStatus::Completed);
        vec![
            update(SessionUpdate::ToolCall(call)),
            update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                "t_w".to_owned(),
                done,
            ))),
        ]
    }

    #[test]
    fn an_edit_sent_without_a_diff_gets_git_diff_hunks() {
        let patch = "diff --git a/src/handler.rs b/src/handler.rs\n--- a/src/handler.rs\n+++ b/src/handler.rs\n@@ -4,1 +4,1 @@\n-let x = compute();\n+let x = compute()?;\n";
        let files = FakeFiles::workspace(
            &[],
            crate::coding::files::GitDiff::Patch {
                patch: patch.into(),
                truncated: false,
            },
        );
        let frames = run_with(edit_without_a_diff(), Some(files));
        let tools = tool_events(&frames);
        let git = tools.last().unwrap();
        let file = &git["blocks"][0]["files"][0];
        assert_eq!(git["blocks"][0]["type"], "diff");
        assert_eq!(file["path"], "src/handler.rs");
        assert_eq!(file["hunks"][0]["old_start"], 4);
        assert_eq!(
            file["hunks"][0]["lines"],
            serde_json::json!([
                {"t": "del", "s": "let x = compute();"},
                {"t": "add", "s": "let x = compute()?;"}
            ])
        );
    }

    #[test]
    fn with_no_git_repo_the_edit_says_why_there_is_no_diff() {
        let files = FakeFiles::workspace(&[], crate::coding::files::GitDiff::NoRepo);
        let frames = run_with(edit_without_a_diff(), Some(files));
        let last = tool_events(&frames).pop().unwrap();
        assert_eq!(
            last["blocks"][0],
            serde_json::json!({"type": "raw", "note": "No git repo, so no diff could be built."})
        );
    }
}
