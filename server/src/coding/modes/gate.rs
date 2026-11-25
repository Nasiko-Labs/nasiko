//! The gate that holds an agent's permission requests to the session's mode.
//!
//! Every `session/request_permission` an agent sends is answered here by what the mode says about
//! it ([`nasiko_types::session_mode::decide`]): allowed without asking, refused outright, or put
//! to a person. The person is whoever the gate was given — in production the HITL delegate — so
//! approval, timeout, cancel and the pending-approval bookkeeping stay exactly where they are; the
//! gate only decides *whether* to ask. With no one to ask, an `Ask` is refused: nothing is ever
//! approved because nobody could be asked.
//!
//! This is a policy over what the agent says it is doing. An agent that never asks, or mislabels a
//! tool, is held by the sandbox, not by this.

use std::sync::Arc;

use async_trait::async_trait;
use nasiko_acp_client::{
    PermissionDelegate, RequestPermissionRequest, RequestPermissionResponse, select_allow_option,
    select_reject_option,
};
use nasiko_types::session_mode::{Action, SessionMode, Verdict, decide};
use serde::Serialize;
use tokio::sync::mpsc;

use super::action::action_of;
use super::event::ModeEvent;
use super::scope::{WorkspaceRoots, scope_of};
use crate::coding::turn::CodingTurnEvent;

/// Why a person is being asked, shown on the approval card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AskReason {
    pub mode: SessionMode,
    /// What the call does (`edit`, `execute`, ...).
    pub action: &'static str,
}

/// What a turn needs to build a gate: the mode it enforces, and the workspace its paths are judged
/// against (filled in once the shim reports it).
#[derive(Debug, Clone)]
pub struct GateSpec {
    pub mode: SessionMode,
    pub roots: WorkspaceRoots,
}

/// Where an `Ask` goes: a person, told why they are being asked.
#[async_trait]
pub trait AskPerson: Send + Sync {
    /// Put `request` to a person and answer the agent with their decision. Must fail closed.
    async fn ask(
        &self,
        request: &RequestPermissionRequest,
        why: &AskReason,
    ) -> RequestPermissionResponse;
}

/// Answers permission requests by the session's mode.
pub struct ModeGate {
    mode: SessionMode,
    roots: WorkspaceRoots,
    person: Option<Arc<dyn AskPerson>>,
    notices: Option<mpsc::UnboundedSender<CodingTurnEvent>>,
}

impl ModeGate {
    /// A gate for `mode`, judging paths against `roots`.
    pub fn new(mode: SessionMode, roots: WorkspaceRoots) -> Self {
        Self {
            mode,
            roots,
            person: None,
            notices: None,
        }
    }

    /// Put each `Ask` to `person`.
    pub fn with_person(mut self, person: Arc<dyn AskPerson>) -> Self {
        self.person = Some(person);
        self
    }

    /// Announce each refusal on the turn's stream.
    pub fn with_notices(mut self, notices: mpsc::UnboundedSender<CodingTurnEvent>) -> Self {
        self.notices = Some(notices);
        self
    }

    async fn ask_person(
        &self,
        request: &RequestPermissionRequest,
        action: Action,
    ) -> RequestPermissionResponse {
        let Some(person) = &self.person else {
            tracing::warn!(mode = %self.mode, %action, "no one to ask; refusing the request");
            return select_reject_option(request);
        };
        let why = AskReason {
            mode: self.mode,
            action: action.as_str(),
        };
        person.ask(request, &why).await
    }

    fn announce_denied(&self, request: &RequestPermissionRequest, action: Action) {
        let Some(notices) = &self.notices else {
            return;
        };
        // Best effort: a closed receiver means no one is watching the stream.
        let _ = notices.send(CodingTurnEvent::Mode(ModeEvent::Denied {
            tool_call_id: request.tool_call.tool_call_id.0.to_string(),
            tool_kind: tool_kind_name(request),
            reason: format!("{} mode does not allow {action}", self.mode),
        }));
    }
}

#[async_trait]
impl PermissionDelegate for ModeGate {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        let intent = action_of(request);
        let scope = scope_of(&intent.paths, &self.roots);
        match decide(self.mode, intent.action, scope) {
            Verdict::Allow => select_allow_option(request),
            Verdict::Deny => {
                self.announce_denied(request, intent.action);
                select_reject_option(request)
            }
            Verdict::Ask => self.ask_person(request, intent.action).await,
        }
    }
}

/// The tool's ACP kind as its wire name (`edit`, `execute`, ...), if it gave one.
fn tool_kind_name(request: &RequestPermissionRequest) -> Option<String> {
    let kind = serde_json::to_value(request.tool_call.fields.kind?).ok()?;
    kind.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_acp_client::sdk::schema::v1::{
        ToolCallLocation, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
    };
    use nasiko_acp_client::{PermissionOption, PermissionOptionKind, RequestPermissionOutcome};
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// A person who always gives the same answer and remembers what they were asked.
    struct Scripted {
        approve: bool,
        asked: Mutex<Vec<AskReason>>,
    }

    impl Scripted {
        fn new(approve: bool) -> Arc<Self> {
            Arc::new(Self {
                approve,
                asked: Mutex::new(Vec::new()),
            })
        }

        fn asked(&self) -> Vec<AskReason> {
            self.asked.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl AskPerson for Scripted {
        async fn ask(
            &self,
            request: &RequestPermissionRequest,
            why: &AskReason,
        ) -> RequestPermissionResponse {
            self.asked.lock().unwrap().push(why.clone());
            if self.approve {
                select_allow_option(request)
            } else {
                select_reject_option(request)
            }
        }
    }

    fn options() -> Vec<PermissionOption> {
        vec![
            PermissionOption::new(
                "allow".to_owned(),
                "Allow".to_owned(),
                PermissionOptionKind::AllowOnce,
            ),
            PermissionOption::new(
                "reject".to_owned(),
                "Reject".to_owned(),
                PermissionOptionKind::RejectOnce,
            ),
        ]
    }

    fn request(kind: Option<ToolKind>, paths: &[&str]) -> RequestPermissionRequest {
        let mut fields = ToolCallUpdateFields::new();
        if let Some(kind) = kind {
            fields = fields.kind(kind);
        }
        let locations: Vec<_> = paths
            .iter()
            .map(|p| ToolCallLocation::new(PathBuf::from(p)))
            .collect();
        if !locations.is_empty() {
            fields = fields.locations(locations);
        }
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            options(),
        )
    }

    fn selected(response: &RequestPermissionResponse) -> Option<String> {
        match &response.outcome {
            RequestPermissionOutcome::Selected(chosen) => Some(chosen.option_id.to_string()),
            _ => None,
        }
    }

    fn roots() -> WorkspaceRoots {
        let roots = WorkspaceRoots::default();
        roots.set(vec![PathBuf::from("/workspace")]);
        roots
    }

    fn gate(mode: SessionMode, person: &Arc<Scripted>) -> ModeGate {
        ModeGate::new(mode, roots()).with_person(person.clone())
    }

    async fn answer(gate: &ModeGate, request: &RequestPermissionRequest) -> Option<String> {
        selected(&gate.decide(request).await)
    }

    #[tokio::test]
    async fn plan_allows_reads_and_refuses_changes_without_asking_anyone() {
        let person = Scripted::new(true);
        let plan = gate(SessionMode::Plan, &person);
        assert_eq!(
            answer(&plan, &request(Some(ToolKind::Read), &["/workspace/a"]))
                .await
                .as_deref(),
            Some("allow")
        );
        assert_eq!(
            answer(&plan, &request(Some(ToolKind::Search), &[]))
                .await
                .as_deref(),
            Some("allow")
        );
        for kind in [
            ToolKind::Edit,
            ToolKind::Delete,
            ToolKind::Move,
            ToolKind::Execute,
        ] {
            let got = answer(&plan, &request(Some(kind), &["/workspace/a"])).await;
            assert_eq!(got.as_deref(), Some("reject"), "{kind:?}");
        }
        assert!(
            person.asked().is_empty(),
            "plan refuses; it never bothers a person"
        );
    }

    #[tokio::test]
    async fn plan_asks_about_what_no_rule_names() {
        let person = Scripted::new(false);
        let plan = gate(SessionMode::Plan, &person);
        let got = answer(&plan, &request(Some(ToolKind::SwitchMode), &[])).await;
        assert_eq!(got.as_deref(), Some("reject"));
        assert_eq!(
            person.asked(),
            vec![AskReason {
                mode: SessionMode::Plan,
                action: "switch_mode"
            }]
        );
    }

    #[tokio::test]
    async fn ask_puts_every_change_command_and_fetch_to_a_person() {
        let approving = Scripted::new(true);
        let ask = gate(SessionMode::Ask, &approving);
        for kind in [ToolKind::Edit, ToolKind::Execute, ToolKind::Fetch] {
            let got = answer(&ask, &request(Some(kind), &["/workspace/a"])).await;
            assert_eq!(
                got.as_deref(),
                Some("allow"),
                "{kind:?}: the person approved"
            );
        }
        assert_eq!(approving.asked().len(), 3);

        let rejecting = Scripted::new(false);
        let ask = gate(SessionMode::Ask, &rejecting);
        let got = answer(&ask, &request(Some(ToolKind::Edit), &["/workspace/a"])).await;
        assert_eq!(
            got.as_deref(),
            Some("reject"),
            "the person's refusal reaches the agent"
        );
    }

    #[tokio::test]
    async fn ask_still_lets_reads_through_unasked() {
        let person = Scripted::new(false);
        let ask = gate(SessionMode::Ask, &person);
        let got = answer(&ask, &request(Some(ToolKind::Read), &["/etc/hosts"])).await;
        assert_eq!(got.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());
    }

    #[tokio::test]
    async fn auto_edit_allows_changes_inside_the_workspace_and_asks_outside_it() {
        let person = Scripted::new(false);
        let auto_edit = gate(SessionMode::AutoEdit, &person);
        let inside = answer(
            &auto_edit,
            &request(Some(ToolKind::Edit), &["/workspace/src/a.rs"]),
        )
        .await;
        assert_eq!(inside.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());

        let outside = answer(&auto_edit, &request(Some(ToolKind::Edit), &["/etc/passwd"])).await;
        assert_eq!(
            outside.as_deref(),
            Some("reject"),
            "asked, and the person said no"
        );
        let escaped = answer(
            &auto_edit,
            &request(Some(ToolKind::Delete), &["/workspace/../etc/x"]),
        )
        .await;
        assert_eq!(escaped.as_deref(), Some("reject"), ".. cannot climb out");
        assert_eq!(person.asked().len(), 2);
    }

    #[tokio::test]
    async fn auto_edit_asks_about_a_change_that_names_no_path_and_about_every_command() {
        let person = Scripted::new(true);
        let auto_edit = gate(SessionMode::AutoEdit, &person);
        answer(&auto_edit, &request(Some(ToolKind::Edit), &[])).await;
        answer(
            &auto_edit,
            &request(Some(ToolKind::Execute), &["/workspace/a"]),
        )
        .await;
        answer(&auto_edit, &request(Some(ToolKind::Fetch), &[])).await;
        let actions: Vec<_> = person.asked().iter().map(|why| why.action).collect();
        assert_eq!(actions, ["edit", "execute", "fetch"]);
    }

    #[tokio::test]
    async fn a_change_is_asked_about_until_the_workspace_is_known() {
        let person = Scripted::new(false);
        let before_attach = ModeGate::new(SessionMode::AutoEdit, WorkspaceRoots::default())
            .with_person(person.clone());
        let got = answer(
            &before_attach,
            &request(Some(ToolKind::Edit), &["/workspace/a.rs"]),
        )
        .await;
        assert_eq!(got.as_deref(), Some("reject"));
        assert_eq!(person.asked().len(), 1);
    }

    #[tokio::test]
    async fn auto_allows_everything_without_asking() {
        let person = Scripted::new(false);
        let auto = gate(SessionMode::Auto, &person);
        for kind in [
            ToolKind::Edit,
            ToolKind::Execute,
            ToolKind::Fetch,
            ToolKind::SwitchMode,
            ToolKind::Other,
        ] {
            let got = answer(&auto, &request(Some(kind), &["/etc/x"])).await;
            assert_eq!(got.as_deref(), Some("allow"), "{kind:?}");
        }
        assert!(person.asked().is_empty());
    }

    #[tokio::test]
    async fn a_call_with_no_kind_is_never_allowed_below_auto() {
        let person = Scripted::new(false);
        let ask = gate(SessionMode::Ask, &person);
        let got = answer(&ask, &request(None, &["/workspace/a"])).await;
        assert_eq!(got.as_deref(), Some("reject"));
        assert_eq!(person.asked().len(), 1);
    }

    #[tokio::test]
    async fn with_no_one_to_ask_an_ask_is_refused() {
        let nobody = ModeGate::new(SessionMode::Ask, roots());
        let got = answer(&nobody, &request(Some(ToolKind::Edit), &["/workspace/a"])).await;
        assert_eq!(got.as_deref(), Some("reject"));
        // ...while what the mode allows still goes through.
        let read = answer(&nobody, &request(Some(ToolKind::Read), &[])).await;
        assert_eq!(read.as_deref(), Some("allow"));
    }

    #[tokio::test]
    async fn a_refusal_is_announced_on_the_stream_with_its_reason() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let plan = ModeGate::new(SessionMode::Plan, roots()).with_notices(tx);
        answer(&plan, &request(Some(ToolKind::Edit), &["/workspace/a"])).await;
        match rx.try_recv() {
            Ok(CodingTurnEvent::Mode(ModeEvent::Denied {
                tool_call_id,
                tool_kind,
                reason,
            })) => {
                assert_eq!(tool_call_id, "call_1");
                assert_eq!(tool_kind.as_deref(), Some("edit"));
                assert_eq!(reason, "plan mode does not allow edit");
            }
            _ => panic!("expected a denied notice"),
        }
        // Nothing is announced for what is allowed.
        answer(&plan, &request(Some(ToolKind::Read), &[])).await;
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn a_refusal_with_no_reject_option_cancels_the_turn_as_a_last_resort() {
        let person = Scripted::new(true);
        let plan = gate(SessionMode::Plan, &person);
        let only_allow = RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new(
                "call_1".to_owned(),
                ToolCallUpdateFields::new().kind(ToolKind::Edit),
            ),
            vec![PermissionOption::new(
                "allow".to_owned(),
                "Allow".to_owned(),
                PermissionOptionKind::AllowOnce,
            )],
        );
        assert!(matches!(
            plan.decide(&only_allow).await.outcome,
            RequestPermissionOutcome::Cancelled
        ));
    }
}
