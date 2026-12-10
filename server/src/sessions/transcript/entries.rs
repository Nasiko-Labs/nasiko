//! The one shape every harness's transcript is read into: who spoke, what they said, and the tool
//! calls the assistant made with what came back, in order. Everything that goes in is masked
//! ([`args::mask_text`], [`args::mask_json`]) and cut; past the response's budget nothing more is
//! taken and the transcript says it is `truncated`.

use std::collections::HashMap;

use serde::Serialize;
use serde_json::Value;

use crate::coding::args;

/// Most text one transcript carries, in bytes, its tool calls' summaries included.
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Most entries one transcript carries.
const MAX_ENTRIES: usize = 1000;
/// Most tool calls one transcript carries.
const MAX_TOOL_CALLS: usize = 2000;
/// Most bytes of one message's text; the rest is cut, with an ellipsis.
const MAX_MESSAGE_BYTES: usize = 32 * 1024;
/// Most bytes of a tool call's input, as compact JSON.
const MAX_INPUT_BYTES: usize = 2 * 1024;
/// Most bytes of what a tool call answered.
const MAX_OUTPUT_BYTES: usize = 4 * 1024;

/// Who an entry is from: the subagent's model, or what was sent to it (its task, and any later
/// message).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Role {
    User,
    Assistant,
}

/// One message of the transcript.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Entry {
    pub(crate) role: Role,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) text: Option<String>,
    /// The calls the assistant made in this message, in order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) tool_calls: Vec<ToolCall>,
}

/// One tool call: its input and what it answered, each cut to a summary.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct ToolCall {
    pub(crate) name: String,
    pub(crate) input_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) output_summary: Option<String>,
    pub(crate) status: ToolStatus,
}

/// Where a call stood when the transcript was read: answered, answered with an error, or not
/// answered yet (still running, or never answered).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolStatus {
    Completed,
    Failed,
    Pending,
}

/// A tool call as a transcript names it.
pub(crate) struct CallMade<'a> {
    /// The id its answer names it by.
    pub(crate) id: &'a str,
    pub(crate) name: &'a str,
    pub(crate) input: Value,
}

/// A tool call's answer.
pub(crate) struct CallAnswered<'a> {
    pub(crate) id: &'a str,
    pub(crate) output: String,
    pub(crate) failed: bool,
}

/// Builds a transcript's entries from its records, in order, within the budget.
#[derive(Default)]
pub(crate) struct TranscriptBuilder {
    entries: Vec<Entry>,
    /// What groups the last entry's parts: an assistant message's parts carry the same key.
    last_key: Option<String>,
    /// Where each call is, by the id its answer names.
    calls: HashMap<String, (usize, usize)>,
    call_count: usize,
    text_bytes: usize,
    full: bool,
}

impl TranscriptBuilder {
    /// Whether the budget is spent: nothing more is taken.
    pub(crate) fn is_full(&self) -> bool {
        self.full
    }

    /// A message sent to the subagent.
    pub(crate) fn user_text(&mut self, text: &str) {
        let Some(text) = self.spend_text(text, MAX_MESSAGE_BYTES) else {
            return;
        };
        if self.entries.len() >= MAX_ENTRIES {
            self.full = true;
            return;
        }
        self.last_key = None;
        self.entries.push(Entry {
            role: Role::User,
            text: Some(text),
            tool_calls: Vec::new(),
        });
    }

    /// Text of the assistant's message `key`: added to that message when it is the last entry,
    /// else a new entry.
    pub(crate) fn assistant_text(&mut self, key: &str, text: &str) {
        let Some(text) = self.spend_text(text, MAX_MESSAGE_BYTES) else {
            return;
        };
        let Some(entry) = self.assistant_entry(key) else {
            return;
        };
        match &mut entry.text {
            Some(earlier) => {
                earlier.push_str("\n\n");
                earlier.push_str(&text);
            }
            None => entry.text = Some(text),
        }
    }

    /// A call the assistant's message `key` made.
    pub(crate) fn tool_call(&mut self, key: &str, call: CallMade<'_>) {
        if self.call_count >= MAX_TOOL_CALLS {
            self.full = true;
            return;
        }
        let Some(input_summary) = self.spend_text(&input_summary(call.input), MAX_INPUT_BYTES)
        else {
            return;
        };
        let name = args::cut(call.name, MAX_INPUT_BYTES);
        let Some(entry) = self.assistant_entry(key) else {
            return;
        };
        entry.tool_calls.push(ToolCall {
            name,
            input_summary,
            output_summary: None,
            status: ToolStatus::Pending,
        });
        let place = (self.entries.len() - 1, entry_calls(&self.entries) - 1);
        self.calls.insert(call.id.to_owned(), place);
        self.call_count += 1;
    }

    /// The answer to a call made earlier; one to a call never seen is dropped.
    pub(crate) fn tool_answer(&mut self, answer: CallAnswered<'_>) {
        let Some(&(entry, index)) = self.calls.get(answer.id) else {
            return;
        };
        let Some(output) = self.spend_text(&answer.output, MAX_OUTPUT_BYTES) else {
            return;
        };
        let call = &mut self.entries[entry].tool_calls[index];
        call.output_summary = Some(output);
        call.status = if answer.failed {
            ToolStatus::Failed
        } else {
            ToolStatus::Completed
        };
    }

    /// The entries, and whether any were left out.
    pub(crate) fn finish(self) -> (Vec<Entry>, bool) {
        (self.entries, self.full)
    }

    /// The last entry when it is the assistant's message `key`, else a new one for it. `None`
    /// once the entries are at their cap.
    fn assistant_entry(&mut self, key: &str) -> Option<&mut Entry> {
        let continues = self.last_key.as_deref() == Some(key)
            && self
                .entries
                .last()
                .is_some_and(|e| e.role == Role::Assistant);
        if !continues {
            if self.entries.len() >= MAX_ENTRIES {
                self.full = true;
                return None;
            }
            self.entries.push(Entry {
                role: Role::Assistant,
                text: None,
                tool_calls: Vec::new(),
            });
            self.last_key = Some(key.to_owned());
        }
        self.entries.last_mut()
    }

    /// `text` masked and cut to `max`, its bytes taken from the budget; `None` (and the
    /// transcript full) when the budget cannot hold it.
    fn spend_text(&mut self, text: &str, max: usize) -> Option<String> {
        if self.full {
            return None;
        }
        let shown = args::cut(&args::mask_text(text), max);
        if self.text_bytes + shown.len() > MAX_TEXT_BYTES {
            self.full = true;
            return None;
        }
        self.text_bytes += shown.len();
        Some(shown)
    }
}

/// How many calls the last entry holds.
fn entry_calls(entries: &[Entry]) -> usize {
    entries.last().map_or(0, |entry| entry.tool_calls.len())
}

/// A call's input as compact JSON, its secrets masked: a string as it is.
fn input_summary(mut input: Value) -> String {
    args::mask_json(&mut input, &mut Vec::new());
    match input {
        Value::String(text) => text,
        other => other.to_string(),
    }
}

/// The text of a tool's answer given as content blocks (`[{type: "text", text}, ...]`, or a plain
/// string): each text block in order, any other block by its type.
pub(crate) fn blocks_text(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .map(|block| match block["text"].as_str() {
                Some(text) => text.to_owned(),
                None => format!("[{}]", block["type"].as_str().unwrap_or("content")),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn call<'a>(id: &'a str, name: &'a str) -> CallMade<'a> {
        CallMade {
            id,
            name,
            input: json!({ "command": "ls" }),
        }
    }

    #[test]
    fn an_assistant_messages_parts_are_one_entry_and_a_new_key_starts_another() {
        let mut builder = TranscriptBuilder::default();
        builder.user_text("do it");
        builder.assistant_text("m1", "looking");
        builder.tool_call("m1", call("t1", "Bash"));
        builder.assistant_text("m2", "done");
        let (entries, truncated) = builder.finish();
        assert!(!truncated);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[1].text.as_deref(), Some("looking"));
        assert_eq!(entries[1].tool_calls.len(), 1);
        assert_eq!(entries[2].text.as_deref(), Some("done"));
    }

    #[test]
    fn a_call_is_pending_until_answered_and_an_error_fails_it() {
        let mut builder = TranscriptBuilder::default();
        builder.tool_call("m1", call("ok", "Bash"));
        builder.tool_call("m1", call("bad", "Bash"));
        builder.tool_call("m1", call("open", "Bash"));
        builder.tool_answer(CallAnswered {
            id: "ok",
            output: "fine".into(),
            failed: false,
        });
        builder.tool_answer(CallAnswered {
            id: "bad",
            output: "boom".into(),
            failed: true,
        });
        builder.tool_answer(CallAnswered {
            id: "never-made",
            output: "x".into(),
            failed: false,
        });
        let (entries, _) = builder.finish();
        let statuses: Vec<_> = entries[0].tool_calls.iter().map(|c| c.status).collect();
        assert_eq!(
            statuses,
            [
                ToolStatus::Completed,
                ToolStatus::Failed,
                ToolStatus::Pending
            ]
        );
        assert_eq!(
            entries[0].tool_calls[0].output_summary.as_deref(),
            Some("fine")
        );
        assert_eq!(entries[0].tool_calls[2].output_summary, None);
    }

    #[test]
    fn secrets_are_masked_in_text_input_and_output() {
        let mut builder = TranscriptBuilder::default();
        let key = "sk-proj-abcdefghijklmnopqrstuvwxyz0123456789";
        builder.user_text(&format!("use {key} please"));
        builder.tool_call(
            "m1",
            CallMade {
                id: "t1",
                name: "Bash",
                input: json!({ "command": format!("curl -H 'Authorization: Bearer {key}' x") }),
            },
        );
        builder.tool_answer(CallAnswered {
            id: "t1",
            output: format!("OPENAI_API_KEY={key}"),
            failed: false,
        });
        let shown = serde_json::to_string(&builder.finish().0).unwrap();
        assert!(!shown.contains(key), "{shown}");
        assert!(shown.contains(args::MASK));
    }

    #[test]
    fn a_long_message_is_cut_and_the_budget_stops_the_transcript() {
        let mut builder = TranscriptBuilder::default();
        builder.user_text(&"x".repeat(MAX_MESSAGE_BYTES * 2));
        let (entries, truncated) = builder.finish();
        let text = entries[0].text.as_deref().unwrap();
        assert!(text.ends_with('…') && text.len() <= MAX_MESSAGE_BYTES + '…'.len_utf8());
        assert!(
            !truncated,
            "a cut message is marked by its ellipsis, not as truncated"
        );

        let mut builder = TranscriptBuilder::default();
        let line = "y".repeat(MAX_MESSAGE_BYTES);
        while !builder.is_full() {
            builder.user_text(&line);
        }
        let (entries, truncated) = builder.finish();
        assert!(truncated);
        assert_eq!(entries.len(), MAX_TEXT_BYTES / MAX_MESSAGE_BYTES);
    }

    #[test]
    fn entries_past_the_cap_are_left_out() {
        let mut builder = TranscriptBuilder::default();
        for i in 0..=MAX_ENTRIES {
            builder.assistant_text(&i.to_string(), "ok");
        }
        let (entries, truncated) = builder.finish();
        assert!(truncated);
        assert_eq!(entries.len(), MAX_ENTRIES);
    }

    #[test]
    fn an_answer_in_blocks_reads_as_its_text() {
        assert_eq!(
            blocks_text(&json!([{"type": "text", "text": "a"}, {"type": "image"}])),
            "a\n[image]"
        );
        assert_eq!(blocks_text(&json!("plain")), "plain");
        assert_eq!(blocks_text(&Value::Null), "");
    }
}
