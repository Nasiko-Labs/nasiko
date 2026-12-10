//! Every place a diff leaves the stream is bounded (TECH-2026-019 §7): a call's `args` view, the
//! applied-change block, the block built from git, and the "Changes" panel; and `GET
//! /api/sessions/{id}/tools/{tool_id}/diff` is the one place that may carry more.
//!
//! Each test builds one surface through [`EventStream`]'s public API and measures what would be
//! sent. A diff under the caps is covered in `args::bound`.

use agent_client_protocol::schema::v1::{
    Diff, ToolCall, ToolCallContent, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use serde_json::Value;

use super::events::{Event, EventStream};
use super::files::GitDiff;

const SESSION: &str = "sess_1";
/// What one event may weigh, in bytes of JSON, whatever it carries: the diff caps plus the cost
/// of framing every line.
const MOST_AN_EVENT_WEIGHS: usize = 900 * 1024;

fn stream() -> EventStream {
    EventStream::new(SESSION.into(), "turn_1".into(), "claude-code".into())
}

fn json(event: &Event) -> Value {
    serde_json::to_value(event).unwrap()
}

fn weight(event: &Event) -> usize {
    serde_json::to_string(event).unwrap().len()
}

/// `n` lines of `width` bytes (newline included).
fn lines(n: usize, width: usize) -> String {
    format!("{}\n", "z".repeat(width - 1)).repeat(n)
}

fn big_write(status: ToolCallStatus) -> ToolCall {
    ToolCall::new("t_big", "Write big.txt")
        .kind(ToolKind::Edit)
        .status(status)
        .content(vec![ToolCallContent::Diff(Diff::new(
            "/workspace/big.txt",
            lines(200_000, 100),
        ))])
}

fn update(id: &str, f: impl FnOnce(&mut ToolCallUpdateFields)) -> ToolCallUpdate {
    let mut fields = ToolCallUpdateFields::default();
    f(&mut fields);
    ToolCallUpdate::new(id.to_owned(), fields)
}

/// A git patch of `files` new files of `lines_each` lines.
fn patch(files: usize, lines_each: usize) -> String {
    let mut out = String::new();
    for i in 0..files {
        out.push_str(&format!(
            "diff --git a/g{i}.txt b/g{i}.txt\nnew file mode 100644\n--- /dev/null\n+++ b/g{i}.txt\n@@ -0,0 +1,{lines_each} @@\n"
        ));
        for _ in 0..lines_each {
            out.push_str(&format!("+{}\n", "q".repeat(99)));
        }
    }
    out
}

#[test]
fn a_calls_args_view_is_bounded_and_says_what_it_cut() {
    let mut s = stream();
    let event = s.tool_call(&big_write(ToolCallStatus::Pending));
    assert!(weight(&event) < MOST_AN_EVENT_WEIGHS, "{}", weight(&event));
    let file = &json(&event)["args"]["files"][0];
    assert_eq!(file["truncated"], true);
    assert_eq!(file["added"], 200_000, "the count is the whole change's");
    // A write over a file that may exist: what it replaces is unread, and the cut does not say otherwise.
    assert_eq!(file["exact"], false);
    assert_eq!(file["exact_reason"], "base_unread");
    assert!(
        file.get("full_url").is_none(),
        "a proposal not yet applied is not in the workspace to fetch: {file}"
    );
}

#[test]
fn a_finished_calls_cut_diff_links_to_the_whole() {
    let mut s = stream();
    let event = s.tool_call(&big_write(ToolCallStatus::Completed));
    let file = &json(&event)["args"]["files"][0];
    assert_eq!(file["truncated"], true);
    assert_eq!(
        file["full_url"],
        "/api/sessions/sess_1/tools/t_big/diff?path=/workspace/big.txt"
    );
}

#[test]
fn an_applied_diff_block_is_bounded_and_linked() {
    let mut s = stream();
    let small = ToolCallContent::Diff(Diff::new("/workspace/big.txt", "a\n"));
    s.tool_call(
        &ToolCall::new("t_big", "Write big.txt")
            .kind(ToolKind::Edit)
            .content(vec![small]),
    );
    let applied = ToolCallContent::Diff(Diff::new("/workspace/big.txt", lines(200_000, 100)));
    let event = s
        .tool_update(&update("t_big", |f| {
            f.status = Some(ToolCallStatus::InProgress);
            f.content = Some(vec![applied]);
        }))
        .unwrap();
    assert!(weight(&event) < MOST_AN_EVENT_WEIGHS, "{}", weight(&event));
    let file = &json(&event)["blocks"][0]["files"][0];
    assert_eq!(file["truncated"], true);
    assert_eq!(file["added"], 200_000);
    assert!(
        file["full_url"]
            .as_str()
            .unwrap()
            .contains("/tools/t_big/diff")
    );
}

/// A call that came without a diff, finished, with git's answer for its file.
fn git_answer(s: &mut EventStream, diff: GitDiff) -> Vec<Event> {
    use agent_client_protocol::schema::v1::ToolCallLocation;
    s.tool_call(
        &ToolCall::new("t_w", "Write handler.rs")
            .kind(ToolKind::Edit)
            .status(ToolCallStatus::InProgress)
            .locations(vec![ToolCallLocation::new("/workspace/g0.txt")]),
    );
    s.tool_update(&update("t_w", |f| {
        f.status = Some(ToolCallStatus::Completed)
    }));
    s.take_work();
    s.git_diffed("t_w", &["/workspace/g0.txt".to_owned()], diff)
}

#[test]
fn the_changes_panel_and_git_block_are_bounded_and_linked() {
    let mut s = stream();
    let events = git_answer(
        &mut s,
        GitDiff::Patch {
            patch: patch(3, 5_000),
            truncated: false,
        },
    );
    assert_eq!(events.len(), 2, "the panel, then the call's block");
    for event in &events {
        assert!(weight(event) < MOST_AN_EVENT_WEIGHS, "{}", weight(event));
    }
    let changes = json(&events[0]);
    assert_eq!(changes["event"], "changes");
    let file = &changes["files"][0];
    assert_eq!(file["truncated"], true);
    assert_eq!(file["added"], 5_000);
    assert_eq!(
        file["full_url"],
        "/api/sessions/sess_1/tools/t_w/diff?path=g0.txt"
    );
    let block = &json(&events[1])["blocks"][0]["files"][0];
    assert_eq!(block["truncated"], true);
    assert!(block["full_url"].is_string());
}

#[test]
fn a_file_git_cut_at_its_own_limit_links_to_the_whole() {
    let mut s = stream();
    let events = git_answer(
        &mut s,
        GitDiff::Patch {
            patch: patch(1, 10),
            truncated: true,
        },
    );
    let file = &json(&events[0])["files"][0];
    assert_eq!(file["truncated"], true);
    assert!(file["full_url"].is_string(), "{file}");
}

#[test]
fn what_the_call_asks_for_is_still_judged_whole() {
    // The danger is in a file the event no longer names.
    let mut diffs: Vec<ToolCallContent> = (0..300)
        .map(|i| ToolCallContent::Diff(Diff::new(format!("/workspace/f{i}.txt"), "a\n")))
        .collect();
    diffs.push(ToolCallContent::Diff(Diff::new(
        "/home/me/.ssh/authorized_keys",
        "ssh-ed25519 AAAA\n",
    )));
    let mut s = stream();
    let event = s.tool_call(
        &ToolCall::new("t_many", "Write 301 files")
            .kind(ToolKind::Edit)
            .content(diffs),
    );
    let sent = json(&event);
    assert!(sent["args"]["files"].as_array().unwrap().len() < 301);
    let codes: Vec<&str> = sent["risk"]["reasons"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["code"].as_str())
        .collect();
    assert!(codes.contains(&"outside_workspace"), "{sent}");
}

#[test]
fn a_cut_diff_is_still_masked() {
    let secret = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";
    let text = format!("API_KEY={secret}\n{}", lines(5_000, 100));
    let mut s = stream();
    let event = s.tool_call(
        &ToolCall::new("t_env", "Write .env")
            .kind(ToolKind::Edit)
            .content(vec![ToolCallContent::Diff(Diff::new(
                "/workspace/.env",
                text,
            ))]),
    );
    let sent = serde_json::to_string(&event).unwrap();
    assert!(!sent.contains("AbCdEf"), "masked after the cut");
    assert!(sent.contains("••••"), "the line is there, masked");
}
