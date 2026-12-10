//! Codex's subagent transcripts.
//!
//! Codex 0.172 runs a spawned subagent as a thread of its own and keeps every thread's rollout in
//! `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-<time>-<thread id>.jsonl`, the folder being the day the
//! thread started; `CODEX_HOME` is `~/.codex` in a session (`sessions::profile`). codex-acp 2.13
//! names the child ACP session `<root session>:subagent:<thread id>`. Thread ids are UUIDv7, which
//! carry when they were made, so the day folder comes from the id: that day in UTC, or the one
//! either side of it for a sandbox whose clock keeps another time zone.
//!
//! Each line is `{timestamp, type, payload}`. The conversation is the `response_item`s: `message`
//! (roles `user` and `assistant`; `developer` is Codex's own instructions), `function_call` and
//! `custom_tool_call`, and their `*_output`. The items of a user message that Codex added itself
//! (its environment context, its skills: `content_item_metadata[].provenance.type` `harness` or
//! `skills`) are left out. The `event_msg`s repeat the conversation for clients and are skipped.

use chrono::{DateTime, Days, NaiveDate};
use serde_json::Value;
use uuid::Uuid;

use super::entries::{CallAnswered, CallMade, TranscriptBuilder, blocks_text};
use super::{TranscriptError, open_file};
use crate::sessions::files::{BrowseError, Listing, ShimFiles};

/// Where Codex keeps its rollouts, in the workspace (`HOME` is `<workspace>/home`).
const SESSIONS: &str = "home/.codex/sessions";
/// What codex-acp puts between the root session and the thread in a child session's id.
const SUBAGENT: &str = ":subagent:";
/// Who added a user message's item, when it was Codex rather than the one sending the task.
const CODEX_PROVENANCE: [&str; 2] = ["harness", "skills"];
/// How the output of a command Codex ran says how it exited.
const EXIT_LINE: &str = "Process exited with code ";

/// The thread a Codex child session id names: `<root>:subagent:<thread uuid>`.
pub(super) fn thread(subagent_id: &str) -> Option<Uuid> {
    let (root, thread) = subagent_id.rsplit_once(SUBAGENT)?;
    if root.is_empty() {
        return None;
    }
    Uuid::try_parse(thread).ok()
}

/// The day folders (`YYYY/MM/DD`) the rollout of `thread` may be in, likeliest first. None for an
/// id that is not a UUIDv7, which says nothing of when it was made.
pub(super) fn day_folders(thread: Uuid) -> Vec<String> {
    if thread.get_version() != Some(uuid::Version::SortRand) {
        return Vec::new();
    }
    let Some((secs, _)) = thread.get_timestamp().map(|t| t.to_unix()) else {
        return Vec::new();
    };
    let Some(day) = i64::try_from(secs)
        .ok()
        .and_then(|secs| DateTime::from_timestamp(secs, 0))
        .map(|at| at.date_naive())
    else {
        return Vec::new();
    };
    let neighbours = [
        day.checked_sub_days(Days::new(1)),
        day.checked_add_days(Days::new(1)),
    ];
    std::iter::once(day)
        .chain(neighbours.into_iter().flatten())
        .map(|day: NaiveDate| day.format("%Y/%m/%d").to_string())
        .collect()
}

/// The name of `thread`'s rollout among a day folder's entries.
pub(super) fn rollout_in(listing: &Listing, thread: Uuid) -> Option<&str> {
    let suffix = format!("-{}.jsonl", thread.hyphenated());
    listing
        .entries
        .iter()
        .find(|entry| {
            entry.kind == "file"
                && entry.name.starts_with("rollout-")
                && entry.name.ends_with(&suffix)
        })
        .map(|entry| entry.name.as_str())
}

/// `thread`'s rollout, opened.
pub(super) async fn open(
    shim: &ShimFiles,
    thread: Uuid,
) -> Result<reqwest::Response, TranscriptError> {
    for day in day_folders(thread) {
        let folder = format!("{SESSIONS}/{day}");
        let listing = match shim.list(&folder).await {
            Ok(listing) => listing,
            Err(BrowseError::NotFound | BrowseError::NotADirectory | BrowseError::BadPath) => {
                continue;
            }
            Err(e) => return Err(TranscriptError::Sandbox(e)),
        };
        let Some(name) = rollout_in(&listing, thread) else {
            continue;
        };
        if let Some(file) = open_file(shim, &format!("{folder}/{name}")).await? {
            return Ok(file);
        }
    }
    Err(TranscriptError::NotFound)
}

/// Read a rollout's conversation into `out`, in order, until its budget is spent.
pub(super) fn read_into(text: &str, out: &mut TranscriptBuilder) {
    let mut responses = Responses::default();
    for line in text.lines() {
        if out.is_full() {
            return;
        }
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if record["type"] == "response_item" {
            responses.item(&record["payload"], out);
        }
    }
}

/// Which assistant entry the next call joins: the one its last message (or call) opened, until a
/// message comes between.
#[derive(Default)]
struct Responses {
    count: usize,
}

impl Responses {
    fn current(&self) -> String {
        self.count.to_string()
    }

    fn next(&mut self) -> String {
        self.count += 1;
        self.current()
    }

    fn item(&mut self, item: &Value, out: &mut TranscriptBuilder) {
        match item["type"].as_str() {
            Some("message") => match item["role"].as_str() {
                Some("user") => {
                    self.next();
                    let text = sent_text(item);
                    if !text.trim().is_empty() {
                        out.user_text(&text);
                    }
                }
                Some("assistant") => {
                    let text = blocks_text(&item["content"]);
                    if !text.trim().is_empty() {
                        out.assistant_text(&self.next(), &text);
                    }
                }
                _ => {}
            },
            Some("function_call" | "custom_tool_call") => {
                let (Some(id), Some(name)) = (item["call_id"].as_str(), item["name"].as_str())
                else {
                    return;
                };
                let input = item.get("arguments").or_else(|| item.get("input"));
                out.tool_call(
                    &self.current(),
                    CallMade {
                        id,
                        name,
                        input: input.map(json_or_text).unwrap_or_default(),
                    },
                );
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                let Some(id) = item["call_id"].as_str() else {
                    return;
                };
                let (output, failed) = call_output(&item["output"]);
                out.tool_answer(CallAnswered { id, output, failed });
            }
            _ => {}
        }
    }
}

/// The text of a user message's items, less those Codex added itself.
fn sent_text(message: &Value) -> String {
    let provenance =
        &message["internal_chat_message_metadata_passthrough"]["content_item_metadata"];
    message["content"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter(|(index, _)| {
            let by = provenance[*index]["provenance"]["type"].as_str();
            !by.is_some_and(|by| CODEX_PROVENANCE.contains(&by))
        })
        .filter_map(|(_, part)| part["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// A call's output as text, and whether it failed: a command that exited non-zero, or an output
/// that says it did not succeed.
fn call_output(output: &Value) -> (String, bool) {
    match output {
        Value::Object(fields) if fields.contains_key("content") => {
            (blocks_text(&output["content"]), output["success"] == false)
        }
        other => {
            let text = blocks_text(other);
            let failed = exited_non_zero(&text);
            (text, failed)
        }
    }
}

/// Whether a command's output header says it exited with a code other than 0.
fn exited_non_zero(output: &str) -> bool {
    output
        .lines()
        .take_while(|line| *line != "Output:")
        .find_map(|line| line.strip_prefix(EXIT_LINE))
        .is_some_and(|code| code.trim() != "0")
}

/// A string that holds JSON (Codex's call arguments) parsed; anything else as it is.
fn json_or_text(value: &Value) -> Value {
    value
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_else(|| value.clone())
}
