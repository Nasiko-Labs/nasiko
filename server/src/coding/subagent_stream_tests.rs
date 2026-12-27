//! A turn's subagents on its stream (ACP `subagents`): each one's activity is reported as the
//! turn's own is, tagged with it, never as the turn's reply; what is known of it is a `subagent`
//! event; and a call it makes is keyed with it, so no two sessions' calls share a `tool_id`. Also
//! the two stopgaps for harnesses without subagent sessions or without git: OpenCode's `task`
//! delegation tag, and a "Changes" panel built from the calls' own diffs.

use agent_client_protocol::v1::schema::{
    ContentChunk, Diff, SessionUpdate, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::approval_guard::ApprovalGuard;
use super::events::{ApprovalSettled, ApprovalStatus, EventStream, FileWork};
use super::files::GitDiff;
use super::sse::StreamIds;
use super::stream_workspace_tests::{Sent, at_once, finished, run_with_ids, text, update};
use super::turn::CodingTurnEvent;

fn ids() -> StreamIds {
    StreamIds {
        task_id: "t1".into(),
        context_id: "c1".into(),
        agent: "claude-code".into(),
        files: None,
        roots: Default::default(),
        approvals: Some(ApprovalGuard::new()),
        mcp: None,
    }
}

fn session_update(value: Value) -> SessionUpdate {
    serde_json::from_value(value).expect("a valid session update")
}

/// `update`, on the subagent `child`'s session.
fn of(child: &str, update: SessionUpdate) -> CodingTurnEvent {
    CodingTurnEvent::Subagent {
        session_id: child.to_owned(),
        update: Box::new(update),
    }
}

/// The announcement of `child`, as Claude Code's adapter sends it on the parent.
fn announce(child: &str) -> SessionUpdate {
    session_update(json!({
        "sessionUpdate": "subagent_update", "sessionId": child,
        "title": "Find the router", "description": "Explore",
        "capabilities": { "cancel": {} }, "state": { "state": "running" }
    }))
}

fn chunk(text: &str) -> SessionUpdate {
    SessionUpdate::AgentMessageChunk(ContentChunk::new(text.into()))
}

fn read_call(id: &str) -> SessionUpdate {
    SessionUpdate::ToolCall(
        ToolCall::new(id.to_owned(), "Read src/router.rs")
            .kind(ToolKind::Read)
            .status(ToolCallStatus::Pending),
    )
}

fn completed(id: &str) -> SessionUpdate {
    let mut fields = ToolCallUpdateFields::default();
    fields.status = Some(ToolCallStatus::Completed);
    SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_owned(), fields))
}

async fn run(events: Vec<CodingTurnEvent>) -> Vec<Sent> {
    run_with_ids(at_once(events), ids()).await
}

fn events_named<'a>(sent: &'a [Sent], name: &str) -> Vec<&'a Sent> {
    sent.iter().filter(|s| s.event() == Some(name)).collect()
}

#[tokio::test(start_paused = true)]
async fn an_announced_subagent_is_a_subagent_event_of_the_turns_own() {
    let sent = run(vec![update(announce("agent-1")), finished()]).await;
    let subagents = events_named(&sent, "subagent");
    assert_eq!(subagents.len(), 1);
    let event = &subagents[0].data;
    assert_eq!(subagents[0].kind.as_deref(), Some("subagent"));
    assert_eq!(event["id"], "agent-1");
    assert_eq!(event["parent_id"], Value::Null);
    assert_eq!(event["title"], "Find the router");
    assert_eq!(event["role"], "Explore");
    assert_eq!(event["state"], "running");
    assert_eq!(event["tool_calls"], 0);
    assert!(event.get("subagent").is_none(), "it is the parent's news");
}

#[tokio::test(start_paused = true)]
async fn a_subagents_text_and_calls_are_tagged_and_never_the_reply() {
    let sent = run(vec![
        update(announce("agent-1")),
        text("Looking."),
        of("agent-1", chunk("child text")),
        of("agent-1", read_call("toolu_1")),
        of("agent-1", completed("toolu_1")),
        finished(),
    ])
    .await;
    let child_text = sent
        .iter()
        .find(|s| s.data["text"] == "child text")
        .expect("the child's text is streamed");
    assert_eq!(child_text.data["subagent"], "agent-1");
    assert!(child_text.data.get("final").is_none());
    let tools = events_named(&sent, "tool");
    assert!(!tools.is_empty());
    for tool in &tools {
        assert_eq!(tool.data["subagent"], "agent-1");
        assert_eq!(
            tool.data["tool_id"], "agent-1:toolu_1",
            "keyed with its session"
        );
    }
    assert!(
        sent.iter().all(|s| s.kind.as_deref() != Some("tool_call")),
        "no legacy frame: an old client would draw it as the turn's own call"
    );
    let counts: Vec<_> = events_named(&sent, "subagent")
        .iter()
        .map(|s| s.data["tool_calls"].clone())
        .collect();
    assert_eq!(counts.last(), Some(&json!(1)));
    // The turn's own text before the child's call is still its closing answer.
    let closing = sent
        .iter()
        .find(|s| s.data["final"] == true)
        .expect("the turn's closing answer");
    assert_eq!(closing.data["text"], "Looking.");
    let terminal = sent.last().unwrap();
    assert!(
        !terminal.data.to_string().contains("child text"),
        "the reply carries none of the child's text"
    );
}

#[tokio::test(start_paused = true)]
async fn a_grandchild_names_its_parent_and_its_calls_are_its_own() {
    let sent = run(vec![
        update(announce("child")),
        of("child", announce("grandchild")),
        of("grandchild", read_call("toolu_1")),
        of("child", read_call("toolu_1")),
        finished(),
    ])
    .await;
    let grandchild = events_named(&sent, "subagent")
        .into_iter()
        .find(|s| s.data["id"] == "grandchild")
        .expect("the grandchild is a subagent");
    assert_eq!(grandchild.data["parent_id"], "child");
    let tool_ids: Vec<_> = events_named(&sent, "tool")
        .iter()
        .map(|s| (s.data["subagent"].clone(), s.data["tool_id"].clone()))
        .collect();
    assert!(tool_ids.contains(&(json!("grandchild"), json!("grandchild:toolu_1"))));
    assert!(
        tool_ids.contains(&(json!("child"), json!("child:toolu_1"))),
        "one call id in two sessions is two calls: {tool_ids:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn the_model_task_and_report_reach_the_subagent_event() {
    let model = session_update(json!({
        "sessionUpdate": "config_option_update",
        "configOptions": [{
            "id": "model", "name": "Model", "category": "model", "type": "select",
            "currentValue": "claude-haiku-4-5", "options": [{ "value": "claude-haiku-4-5", "name": "Haiku 4.5" }]
        }]
    }));
    let task = session_update(json!({
        "sessionUpdate": "session_message", "messageId": "toolu_agent",
        "senderSessionId": "root", "recipientSessionId": "agent-1",
        "content": [{ "type": "text", "text": "Find where requests are routed." }]
    }));
    let report = session_update(json!({
        "sessionUpdate": "session_message", "messageId": "toolu_agent:reply",
        "senderSessionId": "agent-1", "recipientSessionId": "root",
        "content": [{ "type": "text", "text": "In src/router.rs." }]
    }));
    let done = session_update(json!({
        "sessionUpdate": "subagent_update", "sessionId": "agent-1",
        "state": { "state": "idle", "stopReason": "end_turn" }
    }));
    let sent = run(vec![
        update(announce("agent-1")),
        of("agent-1", task),
        of("agent-1", model),
        update(report),
        update(done),
        finished(),
    ])
    .await;
    let subagents = events_named(&sent, "subagent");
    let with = |field: &str| -> Vec<Value> {
        subagents
            .iter()
            .filter_map(|s| s.data.get(field).cloned())
            .collect()
    };
    assert_eq!(with("prompt"), [json!("Find where requests are routed.")]);
    assert_eq!(with("report"), [json!("In src/router.rs.")]);
    let last = &subagents.last().unwrap().data;
    assert_eq!(
        last["model"],
        json!({ "id": "claude-haiku-4-5", "name": "Haiku 4.5" })
    );
    assert_eq!(last["parent_tool_id"], "toolu_agent");
    assert_eq!(last["state"], "idle");
    assert_eq!(last["stop_reason"], "end_turn");
    assert!(last["ended_at"].is_string());
    assert!(last.get("prompt").is_none(), "sent once, when it changed");
}

#[tokio::test(start_paused = true)]
async fn a_subagents_approval_is_tagged_names_it_and_settles_its_own_call() {
    let hitl_id = Uuid::from_u128(4);
    let question = json!({
        "tool_call": { "toolCallId": "toolu_edit" },
        "options": [{ "optionId": "once", "name": "Allow", "kind": "allow_once" }],
        "subagent": { "id": "agent-1", "title": "Find the router" },
    });
    let sent = run(vec![
        update(announce("agent-1")),
        of(
            "agent-1",
            SessionUpdate::ToolCall(ToolCall::new("toolu_edit", "Edit a.rs").kind(ToolKind::Edit)),
        ),
        CodingTurnEvent::AwaitingApproval {
            hitl_id,
            question,
            expires_at: None,
        },
        CodingTurnEvent::ApprovalSettled(ApprovalSettled {
            hitl_id,
            tool_id: "agent-1:toolu_edit".into(),
            status: ApprovalStatus::Approved,
            scope: Some("once".into()),
            note: None,
            warnings: Vec::new(),
        }),
        finished(),
    ])
    .await;
    let approvals = events_named(&sent, "approval");
    assert_eq!(approvals.len(), 2, "pending, then settled");
    for approval in &approvals {
        assert_eq!(approval.data["subagent"], "agent-1");
        assert_eq!(approval.data["tool_id"], "agent-1:toolu_edit");
        assert_eq!(
            approval.data["asked_by"],
            json!({ "id": "agent-1", "title": "Find the router" })
        );
    }
    let statuses: Vec<_> = events_named(&sent, "tool")
        .iter()
        .filter_map(|s| s.data.get("status").cloned())
        .collect();
    assert_eq!(
        statuses,
        [
            json!("pending"),
            json!("awaiting_approval"),
            json!("approved")
        ],
        "every status lands on the subagent's call"
    );
    let card = sent
        .iter()
        .find(|s| s.data["type"] == "hitl")
        .expect("the card's frame");
    assert_eq!(card.data["question"]["subagent"]["id"], "agent-1");
}

#[tokio::test(start_paused = true)]
async fn a_turn_without_subagents_streams_as_before() {
    let sent = run(vec![text("hi"), finished()]).await;
    assert!(events_named(&sent, "subagent").is_empty());
    assert!(sent.iter().all(|s| s.data.get("subagent").is_none()));
}

/// OpenCode's `task` tool, as its ACP agent reports it: title the tool's name, kind `think`, the
/// input it delegates with once the call runs.
fn opencode_task(stream: &mut EventStream) -> Vec<Value> {
    let mut started = ToolCallUpdateFields::default();
    started.status = Some(ToolCallStatus::InProgress);
    started.raw_input = Some(json!({
        "description": "Find the router",
        "prompt": "Find where requests are routed and report the file.",
        "subagent_type": "explore"
    }));
    let call = ToolCall::new("call_task", "task")
        .kind(ToolKind::Think)
        .status(ToolCallStatus::Pending)
        .raw_input(json!({}));
    [
        Some(stream.tool_call(&call)),
        stream.tool_update(&ToolCallUpdate::new("call_task", started)),
    ]
    .into_iter()
    .flatten()
    .map(|event| serde_json::to_value(event).unwrap())
    .collect()
}

#[test]
fn an_opencode_task_call_is_tagged_as_a_delegation_once() {
    let mut stream = EventStream::new("c1".into(), "t1".into(), "opencode".into());
    let events = opencode_task(&mut stream);
    assert!(events[0].get("delegation").is_none(), "nothing to say yet");
    assert_eq!(
        events[1]["delegation"],
        json!({ "description": "Find the router", "agent": "explore" })
    );
    let mut again = ToolCallUpdateFields::default();
    again.status = Some(ToolCallStatus::Completed);
    let done = stream
        .tool_update(&ToolCallUpdate::new("call_task", again))
        .map(|e| serde_json::to_value(e).unwrap())
        .unwrap();
    assert!(done.get("delegation").is_none(), "sent once");
}

#[test]
fn an_input_without_an_agent_type_is_no_delegation() {
    let mut stream = EventStream::new("c1".into(), "t1".into(), "opencode".into());
    let call = ToolCall::new("c", "bash")
        .kind(ToolKind::Execute)
        .raw_input(json!({ "command": "ls", "description": "List files" }));
    let event = serde_json::to_value(stream.tool_call(&call)).unwrap();
    assert!(event.get("delegation").is_none());
}

/// An edit that came with its own diff, finished: git is asked about it.
fn finished_edit_with_diff(stream: &mut EventStream) -> Vec<String> {
    let proposed =
        ToolCallContent::Diff(Diff::new("/workspace/a.rs", "new\n").old_text("old\n".to_owned()));
    stream.tool_call(
        &ToolCall::new("t1", "Edit a.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .content(vec![proposed]),
    );
    let mut done = ToolCallUpdateFields::default();
    done.status = Some(ToolCallStatus::Completed);
    stream.tool_update(&ToolCallUpdate::new("t1", done));
    stream
        .take_work()
        .into_iter()
        .find_map(|work| match work {
            FileWork::GitDiff { paths, .. } => Some(paths),
            FileWork::Read { .. } | FileWork::Check { .. } => None,
        })
        .expect("git is asked after every edit")
}

#[test]
fn without_a_repository_the_changes_panel_takes_the_calls_own_diff() {
    let mut stream = EventStream::new("c1".into(), "t1".into(), "claude-code".into());
    let paths = finished_edit_with_diff(&mut stream);
    let events: Vec<Value> = stream
        .git_diffed("t1", &paths, GitDiff::NoRepo)
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    let changes = events
        .iter()
        .find(|e| e["event"] == "changes")
        .expect("the panel is not left empty");
    assert_eq!(changes["source"], "agent");
    assert_eq!(changes["files"][0]["path"], "/workspace/a.rs");
    assert_eq!(changes["files"][0]["added"], 1);
    assert_eq!(changes["files"][0]["removed"], 1);
    assert!(events.iter().all(|e| e["event"] != "warning"), "{events:?}");
}

#[test]
fn a_call_with_no_diff_of_its_own_still_says_why_there_is_none() {
    let mut stream = EventStream::new("c1".into(), "t1".into(), "claude-code".into());
    stream.tool_call(
        &ToolCall::new("t1", "Write a.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::InProgress)
            .locations(vec![
                agent_client_protocol::v1::schema::ToolCallLocation::new("/workspace/a.rs"),
            ]),
    );
    let events: Vec<Value> = stream
        .git_diffed("t1", &["/workspace/a.rs".to_owned()], GitDiff::NoRepo)
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    assert!(events.iter().all(|e| e["event"] != "changes"));
    assert_eq!(
        events[0]["blocks"][0]["note"],
        "No git repo, so no diff could be built."
    );
}

#[test]
fn a_repositorys_changes_say_they_are_gits() {
    let mut stream = EventStream::new("c1".into(), "t1".into(), "claude-code".into());
    let paths = finished_edit_with_diff(&mut stream);
    let patch = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n";
    let events: Vec<Value> = stream
        .git_diffed(
            "t1",
            &paths,
            GitDiff::Patch {
                patch: patch.to_owned(),
                truncated: false,
            },
        )
        .iter()
        .map(|e| serde_json::to_value(e).unwrap())
        .collect();
    assert_eq!(events[0]["event"], "changes");
    assert_eq!(events[0]["source"], "git");
}

/// Claude Code's adapter (`@agentclientprotocol/claude-agent-acp` 0.115.1) running a foreground
/// subagent that reads a file, asks to, and reports; recorded from the harness image
/// (`tests/fixtures/adapter_captures/claude-code/subagents/foreground.json`, by
/// `real_adapter_captures.rs`).
const CLAUDE_SUBAGENT: &str =
    include_str!("../../tests/fixtures/adapter_captures/claude-code/subagents/foreground.json");

/// The recording: the turn's own session, its subagent's, and every frame in the order written.
struct Recorded {
    root: String,
    child: String,
    frames: Vec<Value>,
}

fn recorded() -> Recorded {
    let fixture: Value = serde_json::from_str(CLAUDE_SUBAGENT).expect("the fixture is JSON");
    let frames = fixture["frames"].as_array().cloned().unwrap_or_default();
    let child = frames
        .iter()
        .find_map(|f| {
            (f["update"]["sessionUpdate"] == "subagent_update")
                .then(|| f["update"]["sessionId"].as_str().map(str::to_owned))
                .flatten()
        })
        .expect("the recording announces a subagent");
    Recorded {
        root: fixture["root_session_id"].as_str().unwrap().to_owned(),
        child,
        frames,
    }
}

impl Recorded {
    /// The recorded updates with the session each came on (`None`: the turn's own).
    fn updates(&self) -> Vec<(Option<String>, SessionUpdate)> {
        self.frames
            .iter()
            .filter(|f| f.get("update").is_some())
            .map(|f| {
                let on = (f["session_id"] != self.root.as_str())
                    .then(|| f["session_id"].as_str().unwrap().to_owned());
                (on, session_update(f["update"].clone()))
            })
            .collect()
    }

    /// The frames as the turn's driver hands them to the stream: the turn's own updates, its
    /// subagent's, the approval its request was put to (approved, as the recording's was), and the
    /// turn's end.
    fn replay(&self) -> Vec<CodingTurnEvent> {
        let mut events = Vec::new();
        for frame in &self.frames {
            if let Some(update) = frame.get("update") {
                let update = session_update(update.clone());
                events.push(if frame["session_id"] == self.root.as_str() {
                    super::stream_workspace_tests::update(update)
                } else {
                    of(&self.child, update)
                });
            } else if let Some(request) = frame.get("permission_request") {
                events.extend(self.approved(request));
            } else if frame.get("turn_end").is_some() {
                events.push(finished());
            }
        }
        events
    }

    /// The card the delegate shows for the subagent's `request`, and a person's yes.
    fn approved(&self, request: &Value) -> [CodingTurnEvent; 2] {
        let hitl_id = Uuid::from_u128(11);
        let call = request["toolCall"]["toolCallId"].as_str().unwrap();
        let question = json!({
            "kind": "acp_tool_permission",
            "tool_call": request["toolCall"],
            "options": request["options"],
            "subagent": { "id": self.child, "title": "Scout the host" },
        });
        [
            CodingTurnEvent::AwaitingApproval {
                hitl_id,
                question,
                expires_at: None,
            },
            CodingTurnEvent::ApprovalSettled(ApprovalSettled {
                hitl_id,
                tool_id: format!("{}:{call}", self.child),
                status: ApprovalStatus::Approved,
                scope: Some("once".into()),
                note: None,
                warnings: Vec::new(),
            }),
        ]
    }
}

#[tokio::test(start_paused = true)]
async fn claudes_recorded_subagent_streams_as_one_subagent_with_its_own_log() {
    let recorded = recorded();
    let child = recorded.child.as_str();
    let sent = run(recorded.replay()).await;

    let subagents = events_named(&sent, "subagent");
    assert!(subagents.iter().all(|s| s.data["id"] == child));
    let last = &subagents.last().expect("subagent events").data;
    assert_eq!(last["parent_id"], Value::Null);
    assert_eq!(
        last["parent_tool_id"], "toolu_launch",
        "the Agent call's id"
    );
    assert_eq!(last["title"], "Scout the host");
    assert_eq!(last["role"], "general-purpose");
    assert_eq!(
        last["model"],
        json!({ "id": "claude-test", "name": "claude-test" })
    );
    assert_eq!(last["state"], "idle");
    assert_eq!(last["stop_reason"], "end_turn");
    assert!(last["ended_at"].is_string());
    assert_eq!(last["tool_calls"], 1);
    let field = |name: &str| -> Vec<Value> {
        subagents
            .iter()
            .filter_map(|s| s.data.get(name).cloned())
            .collect()
    };
    assert_eq!(
        field("prompt"),
        [json!(
            "SCOUT-TASK: read /etc/hostname and report what it says."
        )],
        "the task, once, though both transcripts carry it"
    );
    assert_eq!(
        field("report"),
        [json!("SCOUT-REPORT: the hostname file was read.")]
    );
    let states: Vec<Value> = field("state");
    assert!(states.contains(&json!("requires_action")), "{states:?}");

    let child_tool = format!("{child}:toolu_scout_read");
    let tools = events_named(&sent, "tool");
    assert!(!tools.is_empty());
    for tool in &tools {
        assert_eq!(tool.data["subagent"], child);
        assert_eq!(tool.data["tool_id"], child_tool.as_str());
    }
    assert!(
        tools.iter().any(|t| t.data["status"] == "completed"),
        "the subagent's call runs to its end"
    );
    let approvals = events_named(&sent, "approval");
    assert_eq!(approvals.len(), 2);
    for approval in &approvals {
        assert_eq!(approval.data["subagent"], child);
        assert_eq!(approval.data["asked_by"]["title"], "Scout the host");
    }

    let child_text = sent
        .iter()
        .find(|s| s.data["text"] == "SCOUT-REPORT: the hostname file was read.")
        .expect("the subagent's own text is in its log");
    assert_eq!(child_text.data["subagent"], child);
    let closing = sent
        .iter()
        .find(|s| s.data["final"] == true)
        .expect("the turn's closing answer");
    assert_eq!(closing.data["text"], "done");
    assert!(closing.data.get("subagent").is_none());
}

#[test]
fn claudes_recorded_subagent_is_kept_on_the_reply_row() {
    use super::reply::ReplyText;
    use super::subagents::{SubagentRecorder, TurnSubagents};
    let recorded = recorded();
    let directory = TurnSubagents::default();
    directory.set_root(&agent_client_protocol::v1::schema::SessionId::new(
        recorded.root.as_str(),
    ));
    let mut recorder = SubagentRecorder::new(directory.clone());
    let mut reply = ReplyText::default();
    for (on, update) in recorded.updates() {
        if on.is_none() {
            reply.observe(&update);
        }
        recorder.observe(on.as_deref(), &update);
    }
    let asker = directory
        .asker(&agent_client_protocol::v1::schema::SessionId::new(
            recorded.child.as_str(),
        ))
        .expect("the subagent's requests are its own");
    assert_eq!(asker.title.as_deref(), Some("Scout the host"));

    let parts = reply.into_parts();
    assert_eq!(parts.text, "done");
    let kept = recorder.snapshot(&parts.subagent_places);
    assert_eq!(kept.len(), 1);
    let kept = serde_json::to_value(&kept[0]).unwrap();
    assert_eq!(kept["id"], recorded.child.as_str());
    assert_eq!(kept["parent_tool_id"], "toolu_launch");
    assert_eq!(kept["model"]["id"], "claude-test");
    assert_eq!(kept["state"], "idle");
    assert_eq!(
        kept["prompt"],
        "SCOUT-TASK: read /etc/hostname and report what it says."
    );
    assert_eq!(kept["report"], "SCOUT-REPORT: the hostname file was read.");
    assert_eq!(kept["reply_offset"], 0);
    assert_eq!(kept["tool_call_count"], 1);
    let call = &kept["tool_calls"][0];
    assert_eq!(call["id"], "toolu_scout_read");
    assert_eq!(call["kind"], "read");
    assert_eq!(call["status"], "succeeded");
    assert!(call.get("arguments").is_none() && call.get("output").is_none());
}
