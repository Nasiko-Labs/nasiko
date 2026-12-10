//! A harness turn's reply as the turn builds it: the agent's text chunks joined in order, and where
//! in that text each tool call came. The stream's terminal `completed` frame carries this text and
//! the turn's saved `chat_messages` row holds it, so both say the same.
//!
//! The agent's messages are separate pieces of text, but ACP sends them as one run of chunks with
//! no boundary between them. Joined as they come, "…the router locally." and "I'll route by model…"
//! read as one sentence. So the text after a call or a thought starts a new paragraph. That is the
//! same rule the chat page uses to join the chunks it streams (`codingEvents.ts`).
//!
//! Each call's place lets a page show the turn in order after a reload: text, then the calls the
//! agent made, then more text, as it happened. A subagent the turn's session announces is placed
//! the same way, and breaks the text as a call does: it stands for the call that launched it,
//! which an agent that offers subagents may not show. A place is counted in UTF-16 code units,
//! because a browser indexes a string in those.

use std::collections::HashMap;

use agent_client_protocol::v1::schema::SessionUpdate;

/// What goes between two pieces of text that a call or a thought came between.
const PARAGRAPH: &str = "\n\n";

/// Whether `update` is the agent's own work on the root, as a reply holds it: not a notice (its
/// usage, title, modes, commands) and not news of a subagent.
pub(crate) fn is_work(update: &SessionUpdate) -> bool {
    matches!(
        update,
        SessionUpdate::AgentMessageChunk(_)
            | SessionUpdate::AgentThoughtChunk(_)
            | SessionUpdate::Plan(_)
            | SessionUpdate::ToolCall(_)
            | SessionUpdate::ToolCallUpdate(_)
    )
}

#[derive(Debug, Default)]
pub(crate) struct ReplyText {
    text: String,
    /// `text`'s length in UTF-16 code units.
    utf16_len: usize,
    /// A call or a thought came since the last text, so the next text starts a new paragraph.
    broken: bool,
    /// Where each call came: the UTF-16 length of `text` when the call was first seen, by its id.
    places: HashMap<String, usize>,
    /// Where each subagent came, the same way, by its session id.
    subagent_places: HashMap<String, usize>,
}

/// A finished reply: its text, and where each call and each subagent came in it.
#[derive(Debug, Default)]
pub(crate) struct ReplyParts {
    pub text: String,
    /// By call id.
    pub places: HashMap<String, usize>,
    /// By subagent session id.
    pub subagent_places: HashMap<String, usize>,
}

impl ReplyText {
    /// Fold one update of the agent's into the reply.
    pub(crate) fn observe(&mut self, update: &SessionUpdate) {
        if let Some(text) = super::sse::agent_text(update) {
            self.push_text(&text);
            return;
        }
        match update {
            SessionUpdate::ToolCall(call) => self.call_seen(&call.tool_call_id.0),
            SessionUpdate::ToolCallUpdate(update) => self.call_seen(&update.tool_call_id.0),
            SessionUpdate::SubagentUpdate(announced) => {
                self.subagent_seen(&announced.session_id.0);
            }
            SessionUpdate::AgentThoughtChunk(_) | SessionUpdate::Plan(_) => self.broken = true,
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if self.broken && !self.text.is_empty() {
            self.append(PARAGRAPH);
        }
        self.broken = false;
        self.append(text);
    }

    fn append(&mut self, text: &str) {
        self.text.push_str(text);
        self.utf16_len += text.encode_utf16().count();
    }

    /// A call's first sighting breaks the text and records its place; a later update of it does neither.
    fn call_seen(&mut self, id: &str) {
        if self.places.contains_key(id) {
            return;
        }
        self.places.insert(id.to_owned(), self.utf16_len);
        self.broken = true;
    }

    /// A subagent's first announcement breaks the text and records its place, as a call's does.
    fn subagent_seen(&mut self, id: &str) {
        if self.subagent_places.contains_key(id) {
            return;
        }
        self.subagent_places.insert(id.to_owned(), self.utf16_len);
        self.broken = true;
    }

    pub(crate) fn text(&self) -> &str {
        &self.text
    }

    /// The text, and each call's and each subagent's place in it.
    pub(crate) fn into_parts(self) -> ReplyParts {
        ReplyParts {
            text: self.text,
            places: self.places,
            subagent_places: self.subagent_places,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ReplyText;
    use agent_client_protocol::v1::schema::{
        ContentChunk, Plan, SessionUpdate, ToolCall, ToolCallStatus, ToolCallUpdate,
        ToolCallUpdateFields,
    };

    fn text(t: &str) -> SessionUpdate {
        SessionUpdate::AgentMessageChunk(ContentChunk::new(t.into()))
    }
    fn thought(t: &str) -> SessionUpdate {
        SessionUpdate::AgentThoughtChunk(ContentChunk::new(t.into()))
    }
    fn call(id: &str) -> SessionUpdate {
        SessionUpdate::ToolCall(ToolCall::new(id.to_owned(), "Run ls"))
    }
    fn call_update(id: &str) -> SessionUpdate {
        let mut fields = ToolCallUpdateFields::default();
        fields.status = Some(ToolCallStatus::Completed);
        SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_owned(), fields))
    }
    fn reply(updates: &[SessionUpdate]) -> ReplyText {
        let mut reply = ReplyText::default();
        for update in updates {
            reply.observe(update);
        }
        reply
    }

    #[test]
    fn chunks_of_one_message_join_as_they_came() {
        let r = reply(&[text("I'll check "), text("the workspace.")]);
        assert_eq!(r.text(), "I'll check the workspace.");
    }

    #[test]
    fn text_after_a_call_or_a_thought_or_a_plan_starts_a_new_paragraph() {
        let r = reply(&[
            text("locally."),
            call("c1"),
            text("I'll route."),
            thought("hmm"),
            text("Built."),
            SessionUpdate::Plan(Plan::new(vec![])),
            text("Done."),
        ]);
        assert_eq!(r.text(), "locally.\n\nI'll route.\n\nBuilt.\n\nDone.");
    }

    #[test]
    fn a_call_before_any_text_adds_no_break() {
        let r = reply(&[thought("plan"), call("c1"), text("Done.")]);
        assert_eq!(r.text(), "Done.");
    }

    #[test]
    fn a_later_update_of_a_call_neither_breaks_the_text_nor_moves_its_place() {
        let r = reply(&[call("c1"), text("Running "), call_update("c1"), text("it.")]);
        let parts = r.into_parts();
        assert_eq!(parts.text, "Running it.");
        assert_eq!(parts.places.get("c1"), Some(&0));
    }

    #[test]
    fn a_calls_place_is_counted_in_utf16_code_units_before_the_break() {
        // "é" is one code unit and "😀" two, so the text before the call is 4 long (not 6 bytes).
        let r = reply(&[text("é😀!"), call("c1"), call("c2"), text("next")]);
        let parts = r.into_parts();
        assert_eq!(parts.text, "é😀!\n\nnext");
        assert_eq!(parts.places.get("c1"), Some(&4));
        assert_eq!(parts.places.get("c2"), Some(&4));
    }

    #[test]
    fn a_call_first_seen_as_an_update_is_placed_too() {
        let r = reply(&[text("a"), call_update("c9"), text("b")]);
        let parts = r.into_parts();
        assert_eq!(parts.text, "a\n\nb");
        assert_eq!(parts.places.get("c9"), Some(&1));
    }

    #[test]
    fn a_subagent_is_placed_where_its_parent_announced_it_and_breaks_the_text() {
        let announce = |id: &str| -> SessionUpdate {
            serde_json::from_value(serde_json::json!({
                "sessionUpdate": "subagent_update", "sessionId": id
            }))
            .unwrap()
        };
        let r = reply(&[
            text("Looking."),
            announce("a1"),
            announce("a1"),
            text("Found."),
        ]);
        let parts = r.into_parts();
        assert_eq!(parts.text, "Looking.\n\nFound.");
        assert_eq!(parts.subagent_places.get("a1"), Some(&8));
        assert!(parts.places.is_empty(), "a subagent is not a call");
    }
}
