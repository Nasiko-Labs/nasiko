//! A call to an MCP gateway tool never holds the stream up, and its approval card waits for the
//! tool's facts only a moment (TECH-2026-019 §6, §8).
//!
//! A [`McpCatalog`] double that answers late, never, or with nothing stands for a slow, hung or
//! failing database. Time is paused, so a delay is a clock the test moves and nothing waits for
//! real.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use agent_client_protocol::v1::schema::SessionUpdate;
use async_trait::async_trait;
use nasiko_types::mcp_class::ToolHints;
use serde_json::json;
use uuid::Uuid;

use super::args::McpFacts;
use super::events::{ApprovalSettled, ApprovalStatus};
use super::facts_pool::LOOKUP_BUDGET;
use super::mcp_facts::{McpCatalog, ToolFacts};
use super::mcp_render_tests::claude_call;
use super::sse::StreamIds;
use super::stream_workspace_tests::{Sent, Step, at_once, finished, run_with_ids, text, update};
use super::turn::CodingTurnEvent;

/// How a double answers every lookup.
#[derive(Clone, Copy)]
enum Reply {
    /// Never: a database that does not answer.
    Never,
    /// After this long, with the tool's facts.
    Found(Duration),
    /// After this long, with nothing: no such tool, or the lookup failed.
    NothingAfter(Duration),
}

/// A catalog that counts what is asked of it.
struct Catalog {
    reply: Reply,
    asked: AtomicUsize,
    in_flight: AtomicUsize,
    most_in_flight: AtomicUsize,
    /// How many lookups were dropped before they answered.
    abandoned: AtomicUsize,
}

impl Catalog {
    fn new(reply: Reply) -> Arc<Self> {
        Arc::new(Self {
            reply,
            asked: AtomicUsize::new(0),
            in_flight: AtomicUsize::new(0),
            most_in_flight: AtomicUsize::new(0),
            abandoned: AtomicUsize::new(0),
        })
    }
}

/// Counts a lookup while it runs, and an abandoned one if it is dropped first.
struct Running<'a>(&'a Catalog, bool);

impl<'a> Running<'a> {
    fn enter(catalog: &'a Catalog) -> Self {
        let now = catalog.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        catalog.most_in_flight.fetch_max(now, Ordering::SeqCst);
        Self(catalog, false)
    }

    fn finish(mut self) {
        self.1 = true;
    }
}

impl Drop for Running<'_> {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
        if !self.1 {
            self.0.abandoned.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[async_trait]
impl McpCatalog for Catalog {
    async fn describe(&self, _name: &str) -> Option<ToolFacts> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        let running = Running::enter(self);
        let facts = match self.reply {
            Reply::Never => std::future::pending::<Option<ToolFacts>>().await,
            Reply::Found(delay) => {
                tokio::time::sleep(delay).await;
                Some(linear_tool())
            }
            Reply::NothingAfter(delay) => {
                tokio::time::sleep(delay).await;
                None
            }
        };
        running.finish();
        facts
    }
}

/// A tool of a server an administrator trusts, which says it only adds.
fn linear_tool() -> ToolFacts {
    ToolFacts {
        facts: McpFacts {
            server: "linear".to_owned(),
            trusted: true,
            hints: ToolHints {
                read_only: Some(false),
                destructive: Some(false),
                open_world: Some(false),
            },
            class_override: None,
        },
        schema: None,
    }
}

fn ids(catalog: Option<&Arc<Catalog>>) -> StreamIds {
    StreamIds {
        task_id: "t1".into(),
        context_id: "c1".into(),
        agent: "claude-code".into(),
        files: None,
        roots: Default::default(),
        approvals: None,
        mcp: catalog.cloned().map(|c| c as Arc<dyn McpCatalog>),
    }
}

async fn run(steps: Vec<Step>, catalog: Option<&Arc<Catalog>>) -> Vec<Sent> {
    run_with_ids(steps, ids(catalog)).await
}

fn call(id: &str) -> CodingTurnEvent {
    update(SessionUpdate::ToolCall(claude_call(
        id,
        "create_issue",
        json!({"summary": "x"}),
    )))
}

fn card(id: &str) -> CodingTurnEvent {
    CodingTurnEvent::AwaitingApproval {
        hitl_id: Uuid::from_u128(1),
        question: json!({
            "tool_call": {"toolCallId": id},
            "options": [{"optionId": "a", "name": "Allow", "kind": "allow_once"}]
        }),
        expires_at: None,
    }
}

fn is_facts(sent: &Sent) -> bool {
    sent.event() == Some("tool") && sent.data.get("mcp").is_some()
}

fn is_unknown(sent: &Sent) -> bool {
    sent.event() == Some("tool") && sent.data["risk"]["reasons"][0]["code"] == "unknown_mcp_tool"
}

fn is_card(sent: &Sent) -> bool {
    sent.event() == Some("approval") && sent.data["status"] == "pending"
}

fn is_hitl_frame(sent: &Sent) -> bool {
    sent.kind.is_none() && sent.data["type"] == "hitl"
}

fn position(sent: &[Sent], what: impl Fn(&Sent) -> bool, name: &str) -> usize {
    sent.iter()
        .position(what)
        .unwrap_or_else(|| panic!("no {name} was sent"))
}

fn assert_seq_counts_up(sent: &[Sent]) {
    let seqs: Vec<u64> = sent.iter().filter_map(Sent::seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "seq counts up in sending order: {seqs:?}"
    );
}

const PROMPT: Duration = Duration::from_secs(1);
const SECOND: Duration = Duration::from_secs(1);

#[tokio::test(start_paused = true)]
async fn a_lookup_that_never_answers_does_not_delay_the_reply_text() {
    let catalog = Catalog::new(Reply::Never);
    let sent = run(
        at_once(vec![call("t1"), text("later text"), finished()]),
        Some(&catalog),
    )
    .await;
    let reply = sent
        .iter()
        .find(|s| s.data["text"] == "later text")
        .expect("the reply text was sent");
    assert!(reply.at < PROMPT, "sent after {:?}", reply.at);
}

#[tokio::test(start_paused = true)]
async fn facts_are_folded_in_after_their_call_and_the_text_between_does_not_wait_for_them() {
    let catalog = Catalog::new(Reply::Found(SECOND));
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Event(Box::new(text("between"))),
            Step::Wait(Duration::from_secs(5)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let own = position(&sent, |s| s.event() == Some("tool"), "tool event");
    let between = position(&sent, |s| s.data["text"] == "between", "text");
    let facts = position(&sent, is_facts, "facts event");
    assert!(own < between && between < facts, "{own} {between} {facts}");
    assert!(sent[between].at < PROMPT, "the text did not wait");
    assert!(
        sent[facts].at >= SECOND,
        "the facts came when the lookup did"
    );
    assert_eq!(sent[facts].data["mcp"]["server"], "linear");
    assert_seq_counts_up(&sent);
}

#[tokio::test(start_paused = true)]
async fn a_lookup_slower_than_its_budget_is_given_up_and_the_call_shown_as_unknown() {
    let catalog = Catalog::new(Reply::Found(Duration::from_secs(5)));
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Wait(Duration::from_secs(10)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let unknown = position(&sent, is_unknown, "unknown-tool risk");
    assert!(
        sent[unknown].at >= LOOKUP_BUDGET && sent[unknown].at < LOOKUP_BUDGET + SECOND,
        "given up at the budget, not before and not long after: {:?}",
        sent[unknown].at
    );
    assert!(
        sent.iter().all(|s| !is_facts(s)),
        "a late answer is not folded in"
    );
    assert_eq!(catalog.abandoned.load(Ordering::SeqCst), 1);
}

#[tokio::test(start_paused = true)]
async fn a_failed_or_empty_lookup_shows_the_call_as_unknown_at_once() {
    let catalog = Catalog::new(Reply::NothingAfter(Duration::from_millis(10)));
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Wait(SECOND),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let unknown = position(&sent, is_unknown, "unknown-tool risk");
    assert!(sent[unknown].at < PROMPT);
    assert_eq!(sent[unknown].data["risk"]["severity"], "medium");
}

#[tokio::test(start_paused = true)]
async fn with_no_catalog_every_mcp_call_is_unknown_without_waiting() {
    // The turn stays open a second: the answer ("could not be looked up") is ready at once, and a
    // turn that ended in the same instant would drop it with the other lookups.
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Event(Box::new(card("t1"))),
            Step::Wait(SECOND),
            Step::Event(Box::new(finished())),
        ],
        None,
    )
    .await;
    let unknown = position(&sent, is_unknown, "unknown-tool risk");
    let shown = position(&sent, is_card, "card");
    assert!(sent[unknown].at < PROMPT && sent[shown].at < PROMPT);
    assert!(unknown < shown, "the card follows the answer");
}

#[tokio::test(start_paused = true)]
async fn an_approval_card_waits_for_the_facts_of_its_call() {
    let catalog = Catalog::new(Reply::Found(SECOND));
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Event(Box::new(card("t1"))),
            Step::Wait(Duration::from_secs(5)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let facts = position(&sent, is_facts, "facts event");
    let shown = position(&sent, is_card, "card");
    let hitl = position(&sent, is_hitl_frame, "hitl frame");
    assert!(facts < shown && shown < hitl, "{facts} {shown} {hitl}");
    assert!(sent[shown].at >= SECOND, "held until the facts came");
    assert!(sent[hitl].at >= SECOND);
    assert_seq_counts_up(&sent);
}

#[tokio::test(start_paused = true)]
async fn an_approval_card_is_held_at_most_the_budget_when_the_facts_never_come() {
    let catalog = Catalog::new(Reply::Never);
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Event(Box::new(card("t1"))),
            Step::Wait(Duration::from_secs(10)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let unknown = position(&sent, is_unknown, "unknown-tool risk");
    let shown = position(&sent, is_card, "card");
    assert!(
        unknown < shown,
        "the card carries what was found, that nothing was"
    );
    assert!(
        sent[shown].at >= LOOKUP_BUDGET && sent[shown].at < LOOKUP_BUDGET + SECOND,
        "{:?}",
        sent[shown].at
    );
    assert_seq_counts_up(&sent);
}

#[tokio::test(start_paused = true)]
async fn an_approval_card_whose_facts_are_already_in_is_not_held() {
    let catalog = Catalog::new(Reply::Found(Duration::ZERO));
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Wait(SECOND),
            Step::Event(Box::new(card("t1"))),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let shown = position(&sent, is_card, "card");
    assert!(
        sent[shown].at < SECOND + Duration::from_millis(100),
        "sent as it arrived: {:?}",
        sent[shown].at
    );
}

#[tokio::test(start_paused = true)]
async fn a_card_for_a_call_that_is_not_an_mcp_tool_is_never_held_by_the_catalog() {
    let catalog = Catalog::new(Reply::Never);
    let ordinary = update(SessionUpdate::ToolCall(
        agent_client_protocol::v1::schema::ToolCall::new("t1", "Bash")
            .raw_input(json!({"command": "ls"})),
    ));
    let sent = run(
        at_once(vec![ordinary, card("t1"), finished()]),
        Some(&catalog),
    )
    .await;
    let shown = position(&sent, is_card, "card");
    assert!(sent[shown].at < PROMPT, "{:?}", sent[shown].at);
    assert_eq!(
        catalog.asked.load(Ordering::SeqCst),
        0,
        "nothing was looked up"
    );
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_settles_a_held_card_follows_the_card() {
    let catalog = Catalog::new(Reply::Never);
    let settled = ApprovalSettled {
        hitl_id: Uuid::from_u128(1),
        tool_id: "t1".to_owned(),
        status: ApprovalStatus::Approved,
        scope: Some("once".to_owned()),
        note: None,
        warnings: Vec::new(),
    };
    let sent = run(
        at_once(vec![
            call("t1"),
            card("t1"),
            CodingTurnEvent::ApprovalSettled(settled),
            finished(),
        ]),
        Some(&catalog),
    )
    .await;
    let pending = position(&sent, is_card, "pending card");
    let answered = position(
        &sent,
        |s| s.event() == Some("approval") && s.data["status"] == "approved",
        "settled approval",
    );
    assert!(pending < answered, "{pending} {answered}");
    assert!(
        sent[answered].at < PROMPT,
        "an answer is not held for facts"
    );
    assert_seq_counts_up(&sent);
}

#[tokio::test(start_paused = true)]
async fn an_answer_releases_only_the_card_it_answers() {
    let catalog = Catalog::new(Reply::Never);
    let second_card = CodingTurnEvent::AwaitingApproval {
        hitl_id: Uuid::from_u128(2),
        question: json!({
            "tool_call": {"toolCallId": "t2"},
            "options": [{"optionId": "a", "name": "Allow", "kind": "allow_once"}]
        }),
        expires_at: None,
    };
    let settled = ApprovalSettled {
        hitl_id: Uuid::from_u128(1),
        tool_id: "t1".to_owned(),
        status: ApprovalStatus::Approved,
        scope: Some("once".to_owned()),
        note: None,
        warnings: Vec::new(),
    };
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Event(Box::new(call("t2"))),
            Step::Event(Box::new(card("t1"))),
            Step::Event(Box::new(second_card)),
            Step::Event(Box::new(CodingTurnEvent::ApprovalSettled(settled))),
            Step::Wait(Duration::from_secs(10)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let card_of = |tool: &'static str| move |s: &Sent| is_card(s) && s.data["tool_id"] == tool;
    let first = position(&sent, card_of("t1"), "the answered call's card");
    let second = position(&sent, card_of("t2"), "the other call's card");
    assert!(sent[first].at < PROMPT, "{:?}", sent[first].at);
    assert!(
        sent[second].at >= LOOKUP_BUDGET,
        "the other call's card still waits for its own facts: {:?}",
        sent[second].at
    );
    assert_seq_counts_up(&sent);
}

#[tokio::test(start_paused = true)]
async fn lookups_run_four_at_a_time_however_many_calls_ask_and_every_call_is_settled() {
    let catalog = Catalog::new(Reply::Found(Duration::from_millis(500)));
    let mut steps: Vec<Step> = (0..20)
        .map(|i| Step::Event(Box::new(call(&format!("t{i}")))))
        .collect();
    steps.extend([
        Step::Wait(Duration::from_secs(30)),
        Step::Event(Box::new(finished())),
    ]);
    let sent = run(steps, Some(&catalog)).await;
    assert_eq!(catalog.most_in_flight.load(Ordering::SeqCst), 4);
    let settled = sent
        .iter()
        .filter(|s| is_facts(s) || is_unknown(s))
        .map(|s| s.data["tool_id"].as_str().unwrap().to_owned())
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        settled.len(),
        20,
        "each call got an answer, or was given up on"
    );
}

#[tokio::test(start_paused = true)]
async fn lookups_still_running_when_the_turn_ends_are_dropped_and_do_not_hold_it_open() {
    let catalog = Catalog::new(Reply::Never);
    // A moment between the call and the end of the turn, so the lookup is running when it ends.
    let sent = run(
        vec![
            Step::Event(Box::new(call("t1"))),
            Step::Wait(Duration::from_millis(10)),
            Step::Event(Box::new(finished())),
        ],
        Some(&catalog),
    )
    .await;
    let end = sent.last().expect("the turn ended");
    assert!(end.at < PROMPT, "{:?}", end.at);
    assert_eq!(catalog.asked.load(Ordering::SeqCst), 1);
    assert_eq!(catalog.abandoned.load(Ordering::SeqCst), 1);
}
