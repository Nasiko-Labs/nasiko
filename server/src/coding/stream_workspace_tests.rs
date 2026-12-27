//! The stream's reads of the session's workspace never hold the stream up (TECH-2026-019 §7, §8).
//!
//! A [`SessionFiles`] double that never answers, or answers late, stands for a slow or hung
//! sandbox shim. Time is paused, so a timeout is a clock the test moves and nothing waits for real.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use agent_client_protocol::v1::schema::{
    SessionUpdate, ToolCall, ToolCallLocation, ToolCallStatus, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
};
use futures::StreamExt;
use futures::future::BoxFuture;
use nasiko_acp_client::TurnEvent;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::args::FileRead;
use super::files::{GitDiff, SessionFiles};
use super::sse::{StreamIds, frames};
use super::turn::CodingTurnEvent;

/// How a double answers each kind of request.
#[derive(Clone, Copy)]
enum Answer {
    /// Never: a hung shim.
    Never,
    /// After this long, with the file `text` (a read) or `patch` (a diff).
    After(Duration),
}

/// A workspace that counts what is asked of it.
struct Workspace {
    read: Answer,
    diff: Answer,
    /// What a read of any file finds.
    text: String,
    /// What each diff finds, in the order asked: a patch by call.
    patches: Mutex<Vec<(Answer, String)>>,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    reads_started: AtomicUsize,
    /// How many read futures were dropped before they finished.
    abandoned: AtomicUsize,
}

impl Workspace {
    fn new(read: Answer, diff: Answer) -> Arc<Self> {
        Arc::new(Self {
            read,
            diff,
            text: "fn verify() {\n    let user = find().unwrap();\n}\n".to_owned(),
            patches: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
            reads_started: AtomicUsize::new(0),
            abandoned: AtomicUsize::new(0),
        })
    }

    fn with_patches(self: Arc<Self>, patches: Vec<(Answer, String)>) -> Arc<Self> {
        *self.patches.lock().unwrap() = patches;
        self
    }
}

/// Counts a read while it is in flight, and an abandoned one if it is dropped first.
struct InFlight<'a>(&'a Workspace, bool);

impl<'a> InFlight<'a> {
    fn enter(workspace: &'a Workspace) -> Self {
        let now = workspace.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        workspace.most_in_flight.fetch_max(now, Ordering::SeqCst);
        Self(workspace, false)
    }

    fn finish(mut self) {
        self.1 = true;
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
        if !self.1 {
            self.0.abandoned.fetch_add(1, Ordering::SeqCst);
        }
    }
}

async fn answer_after(answer: Answer) {
    match answer {
        Answer::Never => std::future::pending().await,
        Answer::After(delay) => tokio::time::sleep(delay).await,
    }
}

impl SessionFiles for Workspace {
    fn read<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, FileRead> {
        Box::pin(async move {
            self.reads_started.fetch_add(1, Ordering::SeqCst);
            let busy = InFlight::enter(self);
            answer_after(self.read).await;
            busy.finish();
            FileRead::Text(self.text.clone())
        })
    }

    fn git_diff<'a>(&'a self, _paths: &'a [String]) -> BoxFuture<'a, GitDiff> {
        Box::pin(async move {
            let (answer, patch) = {
                let mut patches = self.patches.lock().unwrap();
                if patches.is_empty() {
                    (self.diff, String::new())
                } else {
                    patches.remove(0)
                }
            };
            answer_after(answer).await;
            GitDiff::Patch {
                patch,
                truncated: false,
            }
        })
    }
}

fn ids(files: Option<Arc<dyn SessionFiles>>) -> StreamIds {
    StreamIds {
        task_id: "t1".into(),
        context_id: "c1".into(),
        agent: "claude-code".into(),
        files,
        roots: Default::default(),
        approvals: None,
        mcp: None,
    }
}

pub(super) fn update(u: SessionUpdate) -> CodingTurnEvent {
    CodingTurnEvent::Turn(TurnEvent::Update(Box::new(u)))
}

/// A Claude Code edit by snippet: the stream asks to read the file to make it exact.
fn snippet_edit(id: &str, path: &str) -> CodingTurnEvent {
    update(SessionUpdate::ToolCall(
        ToolCall::new(id.to_owned(), "Edit")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::Pending)
            .raw_input(serde_json::json!({
                "file_path": path, "old_string": "find().unwrap()", "new_string": "find()?"
            })),
    ))
}

/// A tool call that came without a diff of its own, then finished: git is asked about its file.
fn finished_edit(id: &str, path: &str) -> Vec<CodingTurnEvent> {
    let mut done = ToolCallUpdateFields::default();
    done.status = Some(ToolCallStatus::Completed);
    vec![
        update(SessionUpdate::ToolCall(
            ToolCall::new(id.to_owned(), "Write")
                .kind(ToolKind::Edit)
                .status(ToolCallStatus::InProgress)
                .locations(vec![ToolCallLocation::new(path)]),
        )),
        update(SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
            id.to_owned(),
            done,
        ))),
    ]
}

pub(super) fn text(chunk: &str) -> CodingTurnEvent {
    use agent_client_protocol::v1::schema::ContentChunk;
    update(SessionUpdate::AgentMessageChunk(ContentChunk::new(
        chunk.into(),
    )))
}

pub(super) fn finished() -> CodingTurnEvent {
    CodingTurnEvent::Turn(TurnEvent::Finished(nasiko_acp_client::StopReason::EndTurn))
}

/// One frame as the stream sent it, and when (time since the test began, on the paused clock).
pub(super) struct Sent {
    pub(super) at: Duration,
    pub(super) kind: Option<String>,
    pub(super) data: Value,
}

impl Sent {
    pub(super) fn event(&self) -> Option<&str> {
        self.data.get("event").and_then(Value::as_str)
    }

    pub(super) fn seq(&self) -> Option<u64> {
        self.data.get("seq").and_then(Value::as_u64)
    }
}

pub(super) fn parse(frame: &str, at: Duration) -> Sent {
    let frame: Value = serde_json::from_str(frame).unwrap();
    let update = frame
        .get("statusUpdate")
        .or_else(|| frame.pointer("/result/statusUpdate"))
        .or_else(|| frame.get("result"))
        .unwrap_or(&frame);
    let data = update
        .pointer("/status/message/parts")
        .and_then(Value::as_array)
        .and_then(|parts| parts.iter().find_map(|p| p.get("data")))
        .cloned()
        .unwrap_or(Value::Null);
    Sent {
        at,
        kind: update
            .pointer("/metadata/kind")
            .and_then(Value::as_str)
            .map(str::to_owned),
        data,
    }
}

/// What the turn does, and when: an event, or a pause before the next one.
pub(super) enum Step {
    Event(Box<CodingTurnEvent>),
    Wait(Duration),
}

pub(super) fn at_once(events: Vec<CodingTurnEvent>) -> Vec<Step> {
    events
        .into_iter()
        .map(|e| Step::Event(Box::new(e)))
        .collect()
}

/// Feed `steps` to the stream and collect every frame with its time. A stream that is still
/// waiting after ten minutes of paused time is a failure.
async fn run(steps: Vec<Step>, files: Arc<Workspace>) -> Vec<Sent> {
    let files: Arc<dyn SessionFiles> = files;
    run_with_ids(steps, ids(Some(files))).await
}

/// [`run`] over `ids`, whatever it holds.
pub(super) async fn run_with_ids(steps: Vec<Step>, ids: StreamIds) -> Vec<Sent> {
    let (tx, rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        for step in steps {
            match step {
                Step::Event(event) => {
                    let _ = tx.send(*event);
                }
                Step::Wait(pause) => tokio::time::sleep(pause).await,
            }
        }
    });
    let started = Instant::now();
    let collect = async {
        let mut sent = Vec::new();
        let mut stream = Box::pin(frames(rx, ids));
        while let Some(frame) = stream.next().await {
            sent.push(parse(&frame, started.elapsed()));
        }
        sent
    };
    tokio::time::timeout(Duration::from_secs(600), collect)
        .await
        .expect("the stream ended")
}

const PROMPT: Duration = Duration::from_secs(1);

fn is_exact_diff(sent: &Sent) -> bool {
    sent.event() == Some("tool") && sent.data["args"]["files"][0]["exact"] == true
}

#[tokio::test(start_paused = true)]
async fn a_workspace_that_never_answers_does_not_delay_the_reply_text() {
    let sent = run(
        at_once(vec![
            snippet_edit("t_edit", "/workspace/auth.rs"),
            text("later text"),
            finished(),
        ]),
        Workspace::new(Answer::Never, Answer::Never),
    )
    .await;
    let reply = sent
        .iter()
        .find(|s| s.data["text"] == "later text")
        .expect("the reply text was sent");
    assert!(reply.at < PROMPT, "sent after {:?}", reply.at);
}

#[tokio::test(start_paused = true)]
async fn an_approval_card_is_not_held_up_by_a_workspace_that_never_answers() {
    let question = serde_json::json!({
        "tool_call": {"toolCallId": "t_edit"},
        "options": [{"optionId": "a", "name": "Allow", "kind": "allow_once"}]
    });
    let sent = run(
        at_once(vec![
            snippet_edit("t_edit", "/workspace/auth.rs"),
            CodingTurnEvent::AwaitingApproval {
                hitl_id: uuid::Uuid::from_u128(1),
                question,
                expires_at: None,
            },
            finished(),
        ]),
        Workspace::new(Answer::Never, Answer::Never),
    )
    .await;
    let card = sent
        .iter()
        .find(|s| s.event() == Some("approval"))
        .expect("the card was sent");
    assert!(card.at < PROMPT, "sent after {:?}", card.at);
    let hitl = sent
        .iter()
        .find(|s| s.kind.is_none() && s.data["type"] == "hitl")
        .expect("the hitl frame was sent");
    assert!(hitl.at < PROMPT, "sent after {:?}", hitl.at);
}

#[tokio::test(start_paused = true)]
async fn a_slow_read_is_folded_in_after_its_call_and_the_text_between_does_not_wait_for_it() {
    let sent = run(
        vec![
            Step::Event(Box::new(snippet_edit("t_edit", "/workspace/auth.rs"))),
            Step::Event(Box::new(text("between"))),
            Step::Wait(Duration::from_secs(5)),
            Step::Event(Box::new(finished())),
        ],
        Workspace::new(Answer::After(Duration::from_secs(3)), Answer::Never),
    )
    .await;
    let call = sent
        .iter()
        .position(|s| s.event() == Some("tool") && s.data["tool_id"] == "t_edit")
        .expect("the call's own event");
    let between = sent
        .iter()
        .position(|s| s.data["text"] == "between")
        .unwrap();
    let exact = sent
        .iter()
        .position(is_exact_diff)
        .expect("the read made the diff exact");
    assert!(
        call < between && between < exact,
        "{call} {between} {exact}"
    );
    assert!(sent[between].at < PROMPT, "the text did not wait");
    assert!(
        sent[exact].at >= Duration::from_secs(3),
        "the diff came when the read did"
    );
    let seqs: Vec<u64> = sent.iter().filter_map(Sent::seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "seq counts up in sending order: {seqs:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn reads_are_four_at_a_time_however_many_calls_ask() {
    let workspace = Workspace::new(Answer::After(Duration::from_secs(1)), Answer::Never);
    let mut steps: Vec<Step> = (0..20)
        .map(|i| {
            Step::Event(Box::new(snippet_edit(
                &format!("t{i}"),
                &format!("/workspace/f{i}.rs"),
            )))
        })
        .collect();
    steps.extend([
        Step::Wait(Duration::from_secs(30)),
        Step::Event(Box::new(finished())),
    ]);
    let sent = run(steps, workspace.clone()).await;
    assert_eq!(
        sent.iter().filter(|s| is_exact_diff(s)).count(),
        20,
        "every call was read"
    );
    assert_eq!(workspace.most_in_flight.load(Ordering::SeqCst), 4);
}

fn patch_for(path: &str, line: &str) -> String {
    format!(
        "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -1,1 +1,1 @@\n-old\n+{line}\n"
    )
}

#[tokio::test(start_paused = true)]
async fn git_diffs_are_applied_in_the_order_they_were_asked_whatever_order_they_finish_in() {
    // The first edit's diff is slow and the second's fast; the panel must end on the second's.
    let workspace = Workspace::new(Answer::Never, Answer::Never).with_patches(vec![
        (
            Answer::After(Duration::from_secs(3)),
            patch_for("a.rs", "first"),
        ),
        (
            Answer::After(Duration::from_secs(1)),
            patch_for("a.rs", "second"),
        ),
    ]);
    let mut events = finished_edit("t1", "/workspace/a.rs");
    events.extend(finished_edit("t2", "/workspace/a.rs"));
    events.push(finished());
    let sent = run(at_once(events), workspace).await;
    let panel: Vec<&str> = sent
        .iter()
        .filter(|s| s.event() == Some("changes"))
        .map(|s| {
            s.data["files"][0]["hunks"][0]["lines"][1]["s"]
                .as_str()
                .unwrap()
        })
        .collect();
    assert_eq!(panel, ["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_finishes_with_diffs_pending_waits_for_them_so_the_panel_is_final() {
    let workspace = Workspace::new(Answer::Never, Answer::Never).with_patches(vec![(
        Answer::After(Duration::from_secs(2)),
        patch_for("a.rs", "done"),
    )]);
    let mut events = finished_edit("t1", "/workspace/a.rs");
    events.push(finished());
    let sent = run(at_once(events), workspace).await;
    let panel = sent
        .iter()
        .position(|s| s.event() == Some("changes"))
        .expect("the panel");
    assert!(
        panel < sent.len() - 1,
        "the panel's last state came before the turn's end frame"
    );
    assert!(sent.iter().all(|s| s.data["code"] != "changes_incomplete"));
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_with_a_hung_workspace_still_ends_and_says_the_panel_may_be_out_of_date() {
    let mut events = finished_edit("t1", "/workspace/a.rs");
    events.push(finished());
    let sent = run(
        at_once(events),
        Workspace::new(Answer::Never, Answer::Never),
    )
    .await;
    let warning = sent
        .iter()
        .find(|s| s.event() == Some("warning") && s.data["code"] == "changes_incomplete")
        .expect("the turn says its panel may be incomplete");
    assert!(
        warning.at <= Duration::from_secs(15),
        "a bounded wait: {:?}",
        warning.at
    );
    assert!(sent.last().unwrap().at >= warning.at);
}

#[tokio::test(start_paused = true)]
async fn a_failed_or_cancelled_turn_ends_at_once_and_drops_its_pending_reads() {
    for end in [
        CodingTurnEvent::Canceled,
        CodingTurnEvent::Turn(TurnEvent::Failed(
            nasiko_acp_client::AcpError::ConnectionClosed,
        )),
    ] {
        let workspace = Workspace::new(Answer::Never, Answer::Never);
        let sent = run(
            vec![
                Step::Event(Box::new(snippet_edit("t_edit", "/workspace/a.rs"))),
                Step::Wait(Duration::from_millis(10)),
                Step::Event(Box::new(end)),
            ],
            workspace.clone(),
        )
        .await;
        let last = sent.last().unwrap();
        assert!(last.at < PROMPT, "ended after {:?}", last.at);
        assert_eq!(
            workspace.reads_started.load(Ordering::SeqCst),
            1,
            "the read had started"
        );
        assert_eq!(
            workspace.in_flight.load(Ordering::SeqCst),
            0,
            "and was dropped"
        );
        assert_eq!(workspace.abandoned.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test(start_paused = true)]
async fn dropping_the_stream_stops_the_reads_it_had_started() {
    let workspace = Workspace::new(Answer::Never, Answer::Never);
    let (tx, rx) = mpsc::unbounded_channel();
    tx.send(snippet_edit("t_edit", "/workspace/a.rs")).unwrap();
    let files: Arc<dyn SessionFiles> = workspace.clone();
    let mut stream = Box::pin(frames(rx, ids(Some(files))));
    // The call's own frames come out; the read behind it never answers.
    for _ in 0..2 {
        stream.next().await.expect("a frame");
    }
    let waited = tokio::time::timeout(Duration::from_millis(50), stream.next()).await;
    assert!(waited.is_err(), "nothing more to send yet");
    assert_eq!(
        workspace.in_flight.load(Ordering::SeqCst),
        1,
        "a read is in flight"
    );
    drop(stream);
    assert_eq!(
        workspace.in_flight.load(Ordering::SeqCst),
        0,
        "the read was cancelled"
    );
    drop(tx);
}

#[tokio::test(start_paused = true)]
async fn without_a_workspace_nothing_is_asked_and_nothing_waits() {
    let (tx, rx) = mpsc::unbounded_channel();
    for e in [snippet_edit("t", "/w/a.rs"), text("hi"), finished()] {
        tx.send(e).unwrap();
    }
    drop(tx);
    let all: Vec<String> = frames(rx, ids(None)).collect().await;
    assert!(all.iter().any(|f| f.contains("TASK_STATE_COMPLETED")));
}
