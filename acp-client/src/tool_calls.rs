//! What each tool call has streamed so far, for reading a permission request about it whole and
//! giving the call what only its permission request says.
//!
//! ACP sends a permission request's tool call as an update: a field it leaves out is the call's as
//! the agent last streamed it. An adapter that already showed a change's diff can therefore ask with
//! no content at all (`@agentclientprotocol/codex-acp` asks about a patch with only the files it
//! starts from, and streamed the diffs, which name where each file ends up, just before). So the
//! connection keeps each in-flight call's last diffs and hands the permission delegate the request
//! with them filled in, and whoever answers sees every file the call touches.
//!
//! The other way round, the files a call starts from may be named only in its permission request
//! (that adapter streams none), and a moved file's source nowhere else. The connection then gives
//! the call those `locations` as one more update of its own, so the stream knows them too.
//!
//! Only diffs and whether locations were streamed are kept, and only while the call is in flight: a
//! call that completes or fails is dropped, so what is held is bounded by the calls running at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use agent_client_protocol::v1::schema::{
    RequestPermissionRequest, SessionId, SessionNotification, SessionUpdate, ToolCallContent,
    ToolCallId, ToolCallStatus, ToolCallUpdate, ToolCallUpdateFields,
};

/// A tool call, by its session and its id.
type CallKey = (SessionId, ToolCallId);

/// What one in-flight call has streamed.
#[derive(Debug, Default)]
struct Streamed {
    /// Its last diffs.
    diffs: Vec<ToolCallContent>,
    /// Whether it has named the files it touches (`locations`).
    located: bool,
}

/// What every in-flight tool call has streamed. Cloning shares the record.
#[derive(Debug, Clone, Default)]
pub(crate) struct StreamedCalls(Arc<Mutex<HashMap<CallKey, Streamed>>>);

impl StreamedCalls {
    /// Fold one `session/update` into the record; updates that are not about a tool call pass.
    pub(crate) fn observe(&self, notification: &SessionNotification) {
        let (id, status, content, locations) = match &notification.update {
            SessionUpdate::ToolCall(call) => (
                &call.tool_call_id,
                Some(call.status),
                Some(&call.content),
                Some(&call.locations),
            ),
            SessionUpdate::ToolCallUpdate(update) => (
                &update.tool_call_id,
                update.fields.status,
                update.fields.content.as_ref(),
                update.fields.locations.as_ref(),
            ),
            _ => return,
        };
        let key = (notification.session_id.clone(), id.clone());
        let mut calls = self.lock();
        if matches!(
            status,
            Some(ToolCallStatus::Completed | ToolCallStatus::Failed)
        ) {
            calls.remove(&key);
            return;
        }
        let call = calls.entry(key).or_default();
        call.located |= locations.is_some_and(|locations| !locations.is_empty());
        // An update without content leaves the call's content as it was.
        if let Some(content) = content {
            call.diffs = content
                .iter()
                .filter(|item| matches!(item, ToolCallContent::Diff(_)))
                .cloned()
                .collect();
        }
    }

    /// `request` with its tool call's streamed diffs as its content, when it carries no content of
    /// its own.
    pub(crate) fn complete(
        &self,
        mut request: RequestPermissionRequest,
    ) -> RequestPermissionRequest {
        if request.tool_call.fields.content.is_some() {
            return request;
        }
        let calls = self.lock();
        if let Some(call) = calls.get(&key_of(&request)).filter(|c| !c.diffs.is_empty()) {
            request.tool_call.fields.content = Some(call.diffs.clone());
        }
        drop(calls);
        request
    }

    /// The update that gives `request`'s tool call the files the request names, when the call has
    /// streamed none; the call counts as named from then on.
    pub(crate) fn locations_of(
        &self,
        request: &RequestPermissionRequest,
    ) -> Option<SessionNotification> {
        let locations = request
            .tool_call
            .fields
            .locations
            .clone()
            .filter(|locations| !locations.is_empty())?;
        let mut calls = self.lock();
        let call = calls.entry(key_of(request)).or_default();
        if call.located {
            return None;
        }
        call.located = true;
        Some(SessionNotification::new(
            request.session_id.clone(),
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(
                request.tool_call.tool_call_id.clone(),
                ToolCallUpdateFields::new().locations(locations),
            )),
        ))
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<CallKey, Streamed>> {
        // A panic while holding the lock leaves the map whole; keep using it.
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

fn key_of(request: &RequestPermissionRequest) -> CallKey {
    (
        request.session_id.clone(),
        request.tool_call.tool_call_id.clone(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        Diff, ToolCall, ToolCallLocation, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    };

    fn diff(path: &str) -> ToolCallContent {
        ToolCallContent::Diff(Diff::new(path, "new"))
    }

    fn notify(session: &str, update: SessionUpdate) -> SessionNotification {
        SessionNotification::new(session.to_owned(), update)
    }

    fn started(session: &str, id: &str, content: Vec<ToolCallContent>) -> SessionNotification {
        notify(
            session,
            SessionUpdate::ToolCall(
                ToolCall::new(id.to_owned(), "Editing files")
                    .kind(ToolKind::Edit)
                    .content(content),
            ),
        )
    }

    fn updated(session: &str, id: &str, fields: ToolCallUpdateFields) -> SessionNotification {
        notify(
            session,
            SessionUpdate::ToolCallUpdate(ToolCallUpdate::new(id.to_owned(), fields)),
        )
    }

    /// A permission request about call `id` in `session` naming only where it starts, as
    /// codex-acp asks about a patch.
    fn asking(session: &str, id: &str) -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            session.to_owned(),
            ToolCallUpdate::new(
                id.to_owned(),
                ToolCallUpdateFields::new()
                    .kind(ToolKind::Edit)
                    .locations(vec![ToolCallLocation::new("/w/a.txt")]),
            ),
            vec![],
        )
    }

    fn content_of(request: &RequestPermissionRequest) -> Option<Vec<ToolCallContent>> {
        request.tool_call.fields.content.clone()
    }

    #[test]
    fn a_request_without_content_gets_the_diffs_its_call_streamed() {
        let streamed = StreamedCalls::default();
        streamed.observe(&started("s1", "call_1", vec![diff("/etc/a.txt")]));
        let request = streamed.complete(asking("s1", "call_1"));
        assert_eq!(content_of(&request), Some(vec![diff("/etc/a.txt")]));
    }

    #[test]
    fn a_request_with_content_of_its_own_keeps_it() {
        let streamed = StreamedCalls::default();
        streamed.observe(&started("s1", "call_1", vec![diff("/w/streamed.txt")]));
        let mut own = asking("s1", "call_1");
        own.tool_call.fields.content = Some(vec![diff("/w/own.txt")]);
        assert_eq!(
            content_of(&streamed.complete(own)),
            Some(vec![diff("/w/own.txt")])
        );
    }

    #[test]
    fn only_the_same_call_in_the_same_session_counts() {
        let streamed = StreamedCalls::default();
        streamed.observe(&started("s1", "call_1", vec![diff("/w/a.txt")]));
        assert_eq!(content_of(&streamed.complete(asking("s1", "call_2"))), None);
        assert_eq!(content_of(&streamed.complete(asking("s2", "call_1"))), None);
    }

    #[test]
    fn an_update_replaces_the_diffs_and_one_without_content_keeps_them() {
        let streamed = StreamedCalls::default();
        streamed.observe(&started("s1", "call_1", vec![diff("/w/a.txt")]));
        streamed.observe(&updated(
            "s1",
            "call_1",
            ToolCallUpdateFields::new().content(vec![diff("/w/b.txt")]),
        ));
        streamed.observe(&updated(
            "s1",
            "call_1",
            ToolCallUpdateFields::new().status(ToolCallStatus::InProgress),
        ));
        assert_eq!(
            content_of(&streamed.complete(asking("s1", "call_1"))),
            Some(vec![diff("/w/b.txt")])
        );
    }

    #[test]
    fn only_diffs_are_kept() {
        let streamed = StreamedCalls::default();
        let text = ToolCallContent::from("output");
        streamed.observe(&started("s1", "call_1", vec![text.clone()]));
        assert_eq!(content_of(&streamed.complete(asking("s1", "call_1"))), None);
        streamed.observe(&started("s1", "call_2", vec![text, diff("/w/a.txt")]));
        assert_eq!(
            content_of(&streamed.complete(asking("s1", "call_2"))),
            Some(vec![diff("/w/a.txt")])
        );
    }

    #[test]
    fn a_finished_call_is_forgotten() {
        for status in [ToolCallStatus::Completed, ToolCallStatus::Failed] {
            let streamed = StreamedCalls::default();
            streamed.observe(&started("s1", "call_1", vec![diff("/w/a.txt")]));
            streamed.observe(&updated(
                "s1",
                "call_1",
                ToolCallUpdateFields::new().status(status),
            ));
            assert_eq!(
                content_of(&streamed.complete(asking("s1", "call_1"))),
                None,
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_request_names_its_calls_locations_once_when_the_call_streamed_none() {
        let streamed = StreamedCalls::default();
        streamed.observe(&started("s1", "call_1", vec![diff("/w/b.txt")]));
        let update = streamed
            .locations_of(&asking("s1", "call_1"))
            .expect("the call streamed no locations");
        assert_eq!(update.session_id.0.as_ref(), "s1");
        match update.update {
            SessionUpdate::ToolCallUpdate(update) => {
                assert_eq!(update.tool_call_id.0.as_ref(), "call_1");
                assert_eq!(
                    update.fields.locations,
                    Some(vec![ToolCallLocation::new("/w/a.txt")])
                );
                assert_eq!(update.fields.status, None, "nothing else changes");
                assert_eq!(update.fields.title, None);
            }
            other => panic!("a tool call update, got {other:?}"),
        }
        assert!(
            streamed.locations_of(&asking("s1", "call_1")).is_none(),
            "once"
        );
    }

    #[test]
    fn a_call_that_streamed_its_locations_gets_none_from_its_request() {
        let streamed = StreamedCalls::default();
        streamed.observe(&updated(
            "s1",
            "call_1",
            ToolCallUpdateFields::new().locations(vec![ToolCallLocation::new("/w/a.txt")]),
        ));
        assert!(streamed.locations_of(&asking("s1", "call_1")).is_none());
        let mut unlocated = asking("s1", "call_2");
        unlocated.tool_call.fields.locations = None;
        assert!(streamed.locations_of(&unlocated).is_none());
    }
}
