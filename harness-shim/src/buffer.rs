//! The relay's outbound side: the bounded queue of frames no client has been given yet, and the
//! agent-to-client requests a client was given but has not answered.
//!
//! Frames are JSON-RPC lines. Notifications are expendable progress chatter; anything carrying
//! an `"id"` (an agent-to-client request such as a permission prompt, or a response) is not, so
//! eviction only ever drops the oldest notification.
//!
//! A request (`method` and `id`) leaves the queue when a client is given it but stays tracked in
//! [`Unanswered`] until an answer comes back: the adapter that sent it waits for that answer however
//! long it takes, so a client that goes away first leaves it to the next one. Being kept outside
//! the queue, a tracked request is never evicted.
//!
//! A frame's text is shared (`Arc<str>`): a request can carry a whole file, and tracking or
//! redelivering it copies a pointer, not the file.

use std::collections::VecDeque;
use std::sync::Arc;

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

/// What a [`FrameBuffer::push`] did, so the caller can log without the buffer owning logging.
#[derive(Debug, PartialEq, Eq)]
pub enum PushOutcome {
    /// Stored within the limit.
    Stored,
    /// Stored after dropping the oldest notification to stay within the limit.
    EvictedNotification,
    /// Stored past the limit because only id-bearing frames remain. `first` is true once.
    OverLimit { first: bool },
}

/// What a frame is, decided once when it is made.
enum Kind {
    /// A JSON-RPC notification (`method`, no `id`): the only kind eviction may drop.
    Notification,
    /// An agent-to-client request (`method` and `id`), with its id.
    Request(Value),
    /// A response, or a line that is not a JSON-RPC object (kept, never evicted).
    Other,
}

/// One JSON-RPC line, classified when it is made.
pub struct Frame {
    text: Arc<str>,
    kind: Kind,
}

impl Frame {
    /// Classifies `text`, reading only the members that tell frames apart.
    pub fn new(text: impl Into<Arc<str>>) -> Self {
        let text = text.into();
        let kind = classify(&text);
        Self { text, kind }
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    /// The text, and the id of an agent-to-client request (which the client's answer carries);
    /// the id is `None` for any other frame.
    pub fn into_parts(self) -> (Arc<str>, Option<Value>) {
        let request_id = match self.kind {
            Kind::Request(id) => Some(id),
            Kind::Notification | Kind::Other => None,
        };
        (self.text, request_id)
    }

    fn is_droppable(&self) -> bool {
        matches!(self.kind, Kind::Notification)
    }
}

/// The id of a JSON-RPC response (`id` with `result` or `error`, and no `method`): the id of the
/// request it answers.
pub fn response_id(line: &str) -> Option<Value> {
    let shape = Shape::of(line)?;
    let answers = shape.method.is_none() && (shape.result.is_some() || shape.error.is_some());
    if answers { shape.id } else { None }
}

fn classify(line: &str) -> Kind {
    let Some(shape) = Shape::of(line) else {
        return Kind::Other;
    };
    match (shape.method, shape.id) {
        (None, _) => Kind::Other,
        (Some(_), None) => Kind::Notification,
        (Some(_), Some(id)) => Kind::Request(id),
    }
}

/// The members that tell JSON-RPC frames apart. The rest of a frame is skipped without being
/// built, so classifying a large one (a prompt with embedded resources, a whole file being
/// written) allocates nothing for its body.
#[derive(Deserialize)]
struct Shape {
    #[serde(default, deserialize_with = "present")]
    id: Option<Value>,
    #[serde(default, deserialize_with = "present")]
    method: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    result: Option<IgnoredAny>,
    #[serde(default, deserialize_with = "present")]
    error: Option<IgnoredAny>,
}

impl Shape {
    /// `None` unless `line` is a JSON object. Checked up front because serde also reads a struct
    /// from an array, by position.
    fn of(line: &str) -> Option<Self> {
        if !line.trim_start().starts_with('{') {
            return None;
        }
        serde_json::from_str(line).ok()
    }
}

/// Reads a member that is present as `Some`, even when it is `null` (`"result": null` is still an
/// answer); `#[serde(default)]` leaves a missing one `None`. A plain `Option` reads `null` as
/// missing.
fn present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// FIFO of frames capped at `limit`, with the id-aware eviction rule.
pub struct FrameBuffer {
    frames: VecDeque<Frame>,
    limit: usize,
    warned: bool,
}

impl FrameBuffer {
    /// Creates an empty buffer holding up to `limit` frames before it starts evicting.
    pub fn new(limit: usize) -> Self {
        Self {
            frames: VecDeque::new(),
            limit,
            warned: false,
        }
    }

    /// Number of buffered frames.
    pub fn len(&self) -> usize {
        self.frames.len()
    }

    /// True when nothing is buffered.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.frames.is_empty()
    }

    /// Appends a frame, evicting the oldest notification first when the buffer is full.
    pub fn push(&mut self, frame: Frame) -> PushOutcome {
        let outcome = if self.frames.len() >= self.limit {
            self.make_room()
        } else {
            PushOutcome::Stored
        };
        self.frames.push_back(frame);
        outcome
    }

    /// Evicts the oldest notification, or reports the over-limit state when none exists.
    fn make_room(&mut self) -> PushOutcome {
        if let Some(pos) = self.frames.iter().position(Frame::is_droppable) {
            self.frames.remove(pos);
            return PushOutcome::EvictedNotification;
        }
        let first = !self.warned;
        self.warned = true;
        PushOutcome::OverLimit { first }
    }

    /// Removes and returns the oldest frame (the next to deliver), re-arming the over-limit warning
    /// once the buffer is back under its limit.
    pub fn pop_front(&mut self) -> Option<Frame> {
        let frame = self.frames.pop_front();
        if self.frames.len() < self.limit {
            self.warned = false;
        }
        frame
    }

    /// Puts back a frame that was popped but not delivered, ahead of everything else.
    /// Never evicts: the frame was already inside the limit when it was popped.
    pub fn push_front(&mut self, frame: Frame) {
        self.frames.push_front(frame);
    }
}

/// Agent-to-client requests a client was given and has not answered, oldest first.
///
/// Each is held by the client it was last given to. When that client goes away its requests are
/// released, and the next client is given every released request before anything buffered.
#[derive(Default)]
pub struct Unanswered {
    requests: Vec<GivenRequest>,
}

struct GivenRequest {
    id: Value,
    text: Arc<str>,
    /// The client it was last given to; `None` once that client is gone.
    holder: Option<u64>,
}

impl Unanswered {
    /// Starts tracking the request `text`, whose id is `id`, just given to `client`.
    pub fn track(&mut self, client: u64, id: Value, text: Arc<str>) {
        self.requests.push(GivenRequest {
            id,
            text,
            holder: Some(client),
        });
    }

    /// The oldest released request, to give to `client` again: `client` holds it from now on.
    pub fn redeliver_to(&mut self, client: u64) -> Option<Arc<str>> {
        let request = self.requests.iter_mut().find(|r| r.holder.is_none())?;
        request.holder = Some(client);
        Some(request.text.clone())
    }

    /// Stops tracking the request an answer with `id` settles, whichever client holds it. Ids are
    /// compared as JSON values, so `2` and `"2"` are different requests.
    pub fn answer(&mut self, id: &Value) {
        if let Some(pos) = self.requests.iter().position(|r| &r.id == id) {
            self.requests.remove(pos);
        }
    }

    /// Releases every request `client` holds, for the next client.
    pub fn release(&mut self, client: u64) {
        for request in self
            .requests
            .iter_mut()
            .filter(|r| r.holder == Some(client))
        {
            request.holder = None;
        }
    }

    /// Number of requests waiting for an answer, held or released.
    pub fn len(&self) -> usize {
        self.requests.len()
    }

    /// True when no request is waiting for an answer.
    pub fn is_empty(&self) -> bool {
        self.requests.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn drain(buf: &mut FrameBuffer) -> Vec<String> {
        std::iter::from_fn(|| buf.pop_front().map(|frame| frame.text().to_owned())).collect()
    }

    fn push(buf: &mut FrameBuffer, text: &str) -> PushOutcome {
        buf.push(Frame::new(text))
    }

    const NOTE: &str = r#"{"jsonrpc":"2.0","method":"session/update","params":{}}"#;
    const REQUEST: &str = r#"{"jsonrpc":"2.0","id":"p1","method":"session/request_permission"}"#;
    const RESPONSE: &str = r#"{"jsonrpc":"2.0","id":3,"result":{}}"#;

    fn note(n: usize) -> String {
        format!(r#"{{"jsonrpc":"2.0","method":"n{n}"}}"#)
    }

    fn text(s: &str) -> Arc<str> {
        s.into()
    }

    #[test]
    fn drains_in_fifo_order() {
        let mut buf = FrameBuffer::new(10);
        for n in 0..3 {
            push(&mut buf, &note(n));
        }
        assert_eq!(drain(&mut buf), vec![note(0), note(1), note(2)]);
        assert!(buf.is_empty());
    }

    #[test]
    fn push_front_restores_head_order() {
        let mut buf = FrameBuffer::new(10);
        push(&mut buf, &note(1));
        push(&mut buf, &note(2));
        let head = buf.pop_front().unwrap();
        buf.push_front(head);
        assert_eq!(drain(&mut buf), vec![note(1), note(2)]);
    }

    #[test]
    fn evicts_oldest_notification_first() {
        let mut buf = FrameBuffer::new(3);
        push(&mut buf, REQUEST);
        push(&mut buf, &note(1));
        push(&mut buf, &note(2));
        assert_eq!(push(&mut buf, &note(3)), PushOutcome::EvictedNotification);
        assert_eq!(drain(&mut buf), vec![REQUEST.to_string(), note(2), note(3)]);
    }

    #[test]
    fn never_drops_id_bearing_frames() {
        let mut buf = FrameBuffer::new(2);
        push(&mut buf, REQUEST);
        push(&mut buf, RESPONSE);
        push(&mut buf, NOTE);
        push(&mut buf, &note(9));
        let frames = drain(&mut buf);
        assert!(frames.contains(&REQUEST.to_string()));
        assert!(frames.contains(&RESPONSE.to_string()));
    }

    #[test]
    fn a_request_with_a_null_id_is_not_a_notification() {
        let mut buf = FrameBuffer::new(1);
        push(&mut buf, r#"{"jsonrpc":"2.0","id":null,"method":"x"}"#);
        assert_eq!(push(&mut buf, NOTE), PushOutcome::OverLimit { first: true });
    }

    #[test]
    fn grows_past_limit_and_warns_once() {
        let mut buf = FrameBuffer::new(2);
        push(&mut buf, REQUEST);
        push(&mut buf, RESPONSE);
        assert_eq!(
            push(&mut buf, REQUEST),
            PushOutcome::OverLimit { first: true }
        );
        assert_eq!(
            push(&mut buf, RESPONSE),
            PushOutcome::OverLimit { first: false }
        );
        assert_eq!(buf.len(), 4);
    }

    #[test]
    fn unparseable_lines_are_kept() {
        let mut buf = FrameBuffer::new(1);
        push(&mut buf, "not json");
        assert_eq!(push(&mut buf, NOTE), PushOutcome::OverLimit { first: true });
    }

    #[test]
    fn only_requests_carry_their_id() {
        let lines = [
            REQUEST,
            NOTE,
            RESPONSE,
            "not json",
            // An array is not a frame, even one serde could read a struct from by position.
            r#"[1,"session/request_permission"]"#,
        ];
        let ids: Vec<_> = lines
            .into_iter()
            .map(|line| Frame::new(line).into_parts().1)
            .collect();
        assert_eq!(ids, vec![Some(json!("p1")), None, None, None, None]);
    }

    #[test]
    fn a_response_is_an_id_with_a_result_or_an_error_and_no_method() {
        assert_eq!(response_id(RESPONSE), Some(json!(3)));
        assert_eq!(
            response_id(r#"{"jsonrpc":"2.0","id":"p1","error":{"code":-1}}"#),
            Some(json!("p1"))
        );
        assert_eq!(
            response_id(r#"{"jsonrpc":"2.0","id":4,"result":null}"#),
            Some(json!(4)),
            "a null result still answers"
        );
        assert_eq!(response_id(REQUEST), None);
        assert_eq!(response_id(NOTE), None);
        assert_eq!(response_id(r#"{"jsonrpc":"2.0","id":5}"#), None);
        assert_eq!(response_id(r#"[5,null,{}]"#), None);
        assert_eq!(response_id("not json"), None);
    }

    #[test]
    fn released_requests_are_redelivered_oldest_first() {
        let mut unanswered = Unanswered::default();
        unanswered.track(1, json!("a"), text("a"));
        unanswered.track(1, json!(2), text("b"));
        assert_eq!(unanswered.redeliver_to(2), None, "both still held");
        unanswered.release(1);
        assert_eq!(unanswered.redeliver_to(2).as_deref(), Some("a"));
        assert_eq!(unanswered.redeliver_to(2).as_deref(), Some("b"));
        assert_eq!(
            unanswered.redeliver_to(2),
            None,
            "both held by client 2 now"
        );
        assert_eq!(unanswered.len(), 2);
    }

    #[test]
    fn release_frees_only_that_clients_requests() {
        let mut unanswered = Unanswered::default();
        unanswered.track(1, json!("a"), text("a"));
        unanswered.track(2, json!("b"), text("b"));
        unanswered.release(1);
        assert_eq!(unanswered.redeliver_to(3).as_deref(), Some("a"));
        assert_eq!(unanswered.redeliver_to(3), None);
    }

    #[test]
    fn an_answer_settles_the_request_with_the_same_json_id() {
        let mut unanswered = Unanswered::default();
        unanswered.track(1, json!(2), text("numeric"));
        unanswered.track(1, json!("p1"), text("string"));
        unanswered.answer(&json!("2"));
        assert_eq!(unanswered.len(), 2, "\"2\" is not 2");
        unanswered.answer(&json!(2));
        unanswered.answer(&json!("p1"));
        assert!(unanswered.is_empty());
    }

    #[test]
    fn a_released_request_that_is_answered_is_not_redelivered() {
        let mut unanswered = Unanswered::default();
        unanswered.track(1, json!("p1"), text("p1"));
        unanswered.release(1);
        unanswered.answer(&json!("p1"));
        assert_eq!(unanswered.redeliver_to(2), None);
    }

    #[test]
    fn redelivery_shares_the_tracked_text() {
        let mut unanswered = Unanswered::default();
        let tracked = text("a whole file");
        unanswered.track(1, json!(1), tracked.clone());
        unanswered.release(1);
        let again = unanswered.redeliver_to(2).unwrap();
        assert!(Arc::ptr_eq(&tracked, &again));
    }
}
