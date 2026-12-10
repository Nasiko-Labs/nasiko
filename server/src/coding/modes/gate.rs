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

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use nasiko_acp_client::sdk::v1::schema::SelectedPermissionOutcome;
use nasiko_acp_client::{
    PermissionDelegate, PermissionOptionKind, RequestPermissionOutcome, RequestPermissionRequest,
    RequestPermissionResponse, select_allow_option, select_reject_option,
};
use nasiko_types::session_mode::{Action, PathScope, SessionMode, Verdict, decide};
use serde::Serialize;
use tokio::sync::mpsc;

use super::action::{action_of, hides_a_destination};
use super::approvals::Approvals;
use super::event::ModeEvent;
use super::mcp_call::{McpTool, McpTools, gateway_tool_name, read_only_tool, tool_arguments};
use super::operation::{Operation, operation_of};
use super::scope::{WorkspaceRoots, scope_of};
use crate::coding::subagents::{TurnSubagents, tool_key};
use crate::coding::turn::CodingTurnEvent;

/// Why a person is being asked, shown on the approval card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AskReason {
    pub mode: SessionMode,
    /// What the call does (`edit`, `execute`, ...).
    pub action: &'static str,
}

/// What a turn needs to build a gate: the mode it enforces, the workspace its paths are judged
/// against (filled in once the shim reports it), and the turn's approvals, which the permission
/// gate records and the client methods spend. Cloning shares the mode, the roots and the approvals.
#[derive(Debug, Clone)]
pub struct GateSpec {
    pub mode: ModeLevel,
    pub roots: WorkspaceRoots,
    pub approvals: Approvals,
}

impl GateSpec {
    /// A spec for `mode` with no workspace known yet and nothing approved.
    pub fn new(mode: SessionMode, roots: WorkspaceRoots) -> Self {
        Self {
            mode: ModeLevel::new(mode),
            roots,
            approvals: Approvals::default(),
        }
    }
}

/// The level a session's mode holds its agent to, read at every decision and shared by everything
/// that judges the agent's requests (the gate, the file and terminal methods, the MCP tools'
/// classing), so a mode the person changes while the agent works on in the background applies to
/// its next request (`sessions::background`). Cloning shares it.
#[derive(Debug, Clone)]
pub struct ModeLevel(Arc<Mutex<SessionMode>>);

impl ModeLevel {
    pub fn new(mode: SessionMode) -> Self {
        Self(Arc::new(Mutex::new(mode)))
    }

    /// The level now.
    pub fn get(&self) -> SessionMode {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold the agent to `mode` from its next request on.
    pub fn set(&self, mode: SessionMode) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = mode;
    }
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
    mode: ModeLevel,
    roots: WorkspaceRoots,
    approvals: Approvals,
    person: Option<Arc<dyn AskPerson>>,
    notices: Option<mpsc::UnboundedSender<CodingTurnEvent>>,
    /// Classes the MCP gateway's tools and hands a person's approval of one on to the gateway.
    mcp: Option<Arc<dyn McpTools>>,
    /// Which subagent a request came from, named on a refusal. A subagent's request is held to the
    /// session's mode exactly as the turn's own is.
    subagents: Option<TurnSubagents>,
}

impl ModeGate {
    /// A gate for `mode`, judging paths against `roots`.
    pub fn new(mode: SessionMode, roots: WorkspaceRoots) -> Self {
        Self::from_spec(GateSpec::new(mode, roots))
    }

    /// A gate for a turn's spec: what a person approves is recorded in the spec's approvals.
    pub fn from_spec(spec: GateSpec) -> Self {
        Self {
            mode: spec.mode,
            roots: spec.roots,
            approvals: spec.approvals,
            person: None,
            notices: None,
            mcp: None,
            subagents: None,
        }
    }

    /// The level it holds the agent to now.
    fn mode(&self) -> SessionMode {
        self.mode.get()
    }

    /// Name the subagent behind a refused request, as `subagents` knows it.
    pub fn with_subagents(mut self, subagents: TurnSubagents) -> Self {
        self.subagents = Some(subagents);
        self
    }

    /// Hold calls of the MCP gateway's tools to each tool's class, and let a person's approval of
    /// one stand for the gateway's too, so the person is asked once.
    pub fn with_mcp(mut self, mcp: Arc<dyn McpTools>) -> Self {
        self.mcp = Some(mcp);
        self
    }

    /// The MCP gateway tool `request` calls, classed; `None` when it is not one, or its class
    /// cannot be told (the call is then an unknown tool, which asks below `auto`).
    async fn mcp_tool(&self, request: &RequestPermissionRequest) -> Option<McpTool> {
        let name = gateway_tool_name(request)?;
        if let Some(tool) = read_only_tool(&name) {
            return Some(tool);
        }
        self.mcp.as_ref()?.classify(&name).await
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
            tracing::warn!(mode = %self.mode(), %action, "no one to ask; refusing the request");
            return select_reject_option(request);
        };
        let why = AskReason {
            mode: self.mode(),
            action: action.as_str(),
        };
        person.ask(request, &why).await
    }

    fn announce_denied(&self, request: &RequestPermissionRequest, action: Action) {
        self.announce(
            request,
            format!("{} mode does not allow {action}", self.mode()),
        );
    }

    /// Tell the stream the gate refused `request`, and why.
    fn announce(&self, request: &RequestPermissionRequest, reason: String) {
        let Some(notices) = &self.notices else {
            return;
        };
        let subagent = self
            .subagents
            .as_ref()
            .and_then(|subagents| subagents.asker(&request.session_id))
            .map(|asker| asker.id);
        // Best effort: a closed receiver means no one is watching the stream.
        let _ = notices.send(CodingTurnEvent::Mode(ModeEvent::Denied {
            tool_call_id: tool_key(subagent.as_deref(), &request.tool_call.tool_call_id.0),
            tool_kind: tool_kind_name(request),
            reason,
            subagent,
        }));
    }
}

#[async_trait]
impl PermissionDelegate for ModeGate {
    async fn decide(&self, request: &RequestPermissionRequest) -> RequestPermissionResponse {
        let mcp = self.mcp_tool(request).await;
        let (verdict, action) = match &mcp {
            Some(tool) => self.judge_mcp(request, tool),
            None => self.judge(request),
        };
        let answer = match verdict {
            Verdict::Allow => select_allow_option(request),
            Verdict::Deny => {
                self.announce_denied(request, action);
                return select_reject_option(request);
            }
            Verdict::Ask => self.ask_person(request, action).await,
        };
        let answer = self.once_only(request, answer);
        // Recorded before the agent hears the answer, so the write, command or MCP call it then
        // makes always finds its approval. Only a person's approval is recorded.
        if verdict == Verdict::Ask && approves(request, &answer) {
            match (&mcp, &self.mcp) {
                (Some(tool), Some(tools)) => {
                    tools
                        .approve_once(tool, &tool_arguments(request), &request.session_id.0)
                        .await;
                }
                (Some(_), None) => {}
                (None, _) => {
                    self.approvals
                        .record(request.tool_call.fields.raw_input.as_ref());
                }
            }
        }
        answer
    }
}

impl ModeGate {
    /// The mode's verdict on `request`, and the action it is about. The ACP kind is the adapter's
    /// own label; the operation read from `rawInput` is what the call does in that harness's shape
    /// (see [`operation`](super::operation)). The stricter reading wins, so `rawInput` can make a
    /// decision stricter (a shell command Codex labels `read` is still a command) but never looser.
    fn judge(&self, request: &RequestPermissionRequest) -> (Verdict, Action) {
        let intent = action_of(request);
        let fields = &request.tool_call.fields;
        let operation = fields.raw_input.as_ref().and_then(operation_of);
        // With nothing in `rawInput` to read the call from, a file it changes must be shown ending
        // up somewhere, or the call counts as reaching outside the workspace.
        let scope = if operation.is_none() && hides_a_destination(fields) {
            PathScope::Outside
        } else {
            scope_of(&intent.paths, &self.roots)
        };
        let by_kind = (decide(self.mode(), intent.action, scope), intent.action);
        let Some(operation) = operation else {
            return by_kind;
        };
        let mut paths = intent.paths;
        paths.extend(operation.paths());
        let by_operation = (
            decide(
                self.mode(),
                operation.action(),
                scope_of(&paths, &self.roots),
            ),
            operation.action(),
        );
        stricter(by_kind, by_operation)
    }

    /// The mode's verdict on a call of an MCP gateway tool. Its class decides, and a connector
    /// tool's arguments are its own, not a harness operation, so `rawInput` is not read as one
    /// there. A name is only what the call is titled, though, so the class is never the whole
    /// reading, and the stricter of these decides:
    /// - the request's own kind, when it names a side effect (a call labelled `execute` or `edit`
    ///   under a gateway tool's name). A real gateway call carries no kind, or `other`;
    /// - for the gateway's own read-only tools, whose arguments are a query or a handle and never a
    ///   command or a file, what `rawInput` says the call does (a shell line, a write, a patch).
    ///   A web-shaped `query` is what these tools take, so a fetch is not read from it.
    fn judge_mcp(&self, request: &RequestPermissionRequest, tool: &McpTool) -> (Verdict, Action) {
        let intent = action_of(request);
        let mut verdict = (
            decide(self.mode(), tool.action, PathScope::NoPaths),
            tool.action,
        );
        if names_a_side_effect(intent.action) {
            verdict = stricter(
                verdict,
                (
                    decide(
                        self.mode(),
                        intent.action,
                        scope_of(&intent.paths, &self.roots),
                    ),
                    intent.action,
                ),
            );
        }
        if tool.connector_id.is_none()
            && let Some(operation) = request
                .tool_call
                .fields
                .raw_input
                .as_ref()
                .and_then(operation_of)
                .filter(|operation| !matches!(operation, Operation::Fetch { .. }))
        {
            let mut paths = intent.paths;
            paths.extend(operation.paths());
            verdict = stricter(
                verdict,
                (
                    decide(
                        self.mode(),
                        operation.action(),
                        scope_of(&paths, &self.roots),
                    ),
                    operation.action(),
                ),
            );
        }
        verdict
    }

    /// An answer that lets the request run only this once. Every adapter offers a standing
    /// permission (`allow_always`: Claude Code's and OpenCode's "always", Codex's
    /// `accept_execpolicy_amendment` and `allow_for_session`) that it would remember and act on
    /// without asking again, past later
    /// mode changes and past Nasiko. Such an answer becomes the request's `allow_once` option; with
    /// none to give, it is refused below `auto` (at `auto` nothing is held back).
    ///
    /// This holds for a call the mode allows outright too: the adapter would remember the grant
    /// for every later call of that tool, so a lower mode picked later could no longer stop them.
    /// The refusal is announced, so the person sees why a call their mode allows did not run.
    fn once_only(
        &self,
        request: &RequestPermissionRequest,
        answer: RequestPermissionResponse,
    ) -> RequestPermissionResponse {
        if selected_kind(request, &answer) != Some(PermissionOptionKind::AllowAlways) {
            return answer;
        }
        match request
            .options
            .iter()
            .find(|option| option.kind == PermissionOptionKind::AllowOnce)
        {
            Some(once) => RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
                SelectedPermissionOutcome::new(once.option_id.clone()),
            )),
            None if self.mode() < SessionMode::Auto => {
                tracing::warn!(mode = %self.mode(), "only a standing permission was offered; refusing");
                self.announce(
                    request,
                    format!(
                        "the agent offered only a standing permission, which {} mode does not give",
                        self.mode()
                    ),
                );
                select_reject_option(request)
            }
            None => answer,
        }
    }
}

/// Whether an ACP kind says the call does something besides read or look: the kinds an MCP call
/// does not carry, so one that does is not what its name says.
fn names_a_side_effect(action: Action) -> bool {
    matches!(
        action,
        Action::Edit
            | Action::Delete
            | Action::Move
            | Action::Execute
            | Action::Fetch
            | Action::SwitchMode
    )
}

/// The stricter of two readings; on a tie, the one with a known action names it.
fn stricter(a: (Verdict, Action), b: (Verdict, Action)) -> (Verdict, Action) {
    let rank = |verdict: Verdict| match verdict {
        Verdict::Allow => 0,
        Verdict::Ask => 1,
        Verdict::Deny => 2,
    };
    match rank(a.0).cmp(&rank(b.0)) {
        std::cmp::Ordering::Greater => a,
        std::cmp::Ordering::Less => b,
        std::cmp::Ordering::Equal if a.1 == Action::Other => b,
        std::cmp::Ordering::Equal => a,
    }
}

/// The kind of the option `answer` picked, when it picked one the request offered.
fn selected_kind(
    request: &RequestPermissionRequest,
    answer: &RequestPermissionResponse,
) -> Option<PermissionOptionKind> {
    let RequestPermissionOutcome::Selected(chosen) = &answer.outcome else {
        return None;
    };
    request
        .options
        .iter()
        .find(|option| option.option_id == chosen.option_id)
        .map(|option| option.kind)
}

/// Whether `answer` picks one of the request's allow options.
fn approves(request: &RequestPermissionRequest, answer: &RequestPermissionResponse) -> bool {
    matches!(
        selected_kind(request, answer),
        Some(PermissionOptionKind::AllowOnce | PermissionOptionKind::AllowAlways)
    )
}

/// The tool's ACP kind as its wire name (`edit`, `execute`, ...), if it gave one.
fn tool_kind_name(request: &RequestPermissionRequest) -> Option<String> {
    let kind = serde_json::to_value(request.tool_call.fields.kind?).ok()?;
    kind.as_str().map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_acp_client::sdk::v1::schema::{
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

    /// Classes `0123456789abcdef__<tool>` by its tool name (`read_*`, `write_*`, anything else
    /// destructive), and records each approval handed to the gateway, with the arguments approved.
    #[derive(Default)]
    struct FakeGateway {
        approved: std::sync::Mutex<Vec<(String, serde_json::Value)>>,
    }

    #[async_trait]
    impl McpTools for FakeGateway {
        async fn classify(&self, name: &str) -> Option<McpTool> {
            let (_, tool) = crate::coding::modes::mcp_call::connector_tool(name)?;
            let action = if tool.starts_with("read_") {
                Action::McpRead
            } else if tool.starts_with("write_") {
                Action::McpWrite
            } else {
                Action::McpDestructive
            };
            Some(McpTool {
                connector_id: Some(uuid::Uuid::nil()),
                tool: tool.to_owned(),
                action,
            })
        }

        async fn approve_once(&self, tool: &McpTool, arguments: &serde_json::Value, _: &str) {
            self.approved
                .lock()
                .unwrap()
                .push((tool.tool.clone(), arguments.clone()));
        }
    }

    /// A Claude Code permission request for the gateway tool `tool` of connector
    /// `0123456789abcdef`, with `raw` as its arguments.
    fn mcp_request(tool: &str, raw: serde_json::Value) -> RequestPermissionRequest {
        let name = format!("mcp__nasiko-gateway__0123456789abcdef__{tool}");
        let fields = ToolCallUpdateFields::new().title(name).raw_input(raw);
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            options(),
        )
    }

    fn mcp_gate(
        mode: SessionMode,
        person: &Arc<Scripted>,
    ) -> (ModeGate, Arc<FakeGateway>, Approvals) {
        let gateway = Arc::new(FakeGateway::default());
        let spec = GateSpec::new(mode, roots());
        let approvals = spec.approvals.clone();
        let gate = ModeGate::from_spec(spec)
            .with_person(person.clone())
            .with_mcp(gateway.clone());
        (gate, gateway, approvals)
    }

    #[tokio::test]
    async fn an_mcp_tool_is_held_to_its_class_not_asked_about_as_an_unknown_tool() {
        let person = Scripted::new(true);
        let (ask, gateway, _) = mcp_gate(SessionMode::Ask, &person);
        // A read-only tool runs without asking, as the gateway would run it.
        let got = answer(&ask, &mcp_request("read_rows", serde_json::json!({}))).await;
        assert_eq!(got.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());
        assert!(gateway.approved.lock().unwrap().is_empty());

        // auto_edit lets a write tool through and asks about a destructive one.
        let person = Scripted::new(true);
        let (auto_edit, _, _) = mcp_gate(SessionMode::AutoEdit, &person);
        let write = answer(&auto_edit, &mcp_request("write_row", serde_json::json!({}))).await;
        assert_eq!(write.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());
        answer(
            &auto_edit,
            &mcp_request("delete_row", serde_json::json!({})),
        )
        .await;
        assert_eq!(
            person.asked(),
            vec![AskReason {
                mode: SessionMode::AutoEdit,
                action: "mcp_destructive"
            }]
        );

        // plan refuses a write tool without asking anyone.
        let person = Scripted::new(true);
        let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
        let got = answer(&plan, &mcp_request("write_row", serde_json::json!({}))).await;
        assert_eq!(got.as_deref(), Some("reject"));
        assert!(person.asked().is_empty());
    }

    #[tokio::test]
    async fn a_persons_approval_of_an_mcp_tool_is_handed_to_the_gateway_once() {
        let approving = Scripted::new(true);
        let (ask, gateway, approvals) = mcp_gate(SessionMode::Ask, &approving);
        // Its arguments are the tool's own: a `command` among them is not a shell command.
        let request = mcp_request("delete_row", serde_json::json!({ "command": "make" }));
        assert_eq!(answer(&ask, &request).await.as_deref(), Some("allow"));
        assert_eq!(approving.asked().len(), 1, "asked once, here");
        // What the gateway is handed is the call as approved, arguments and all.
        assert_eq!(
            *gateway.approved.lock().unwrap(),
            [(
                "delete_row".to_owned(),
                serde_json::json!({ "command": "make" })
            )]
        );
        assert!(
            !approvals.take_command_line("make"),
            "no command was approved"
        );

        // A refusal hands nothing on.
        let rejecting = Scripted::new(false);
        let (ask, gateway, _) = mcp_gate(SessionMode::Ask, &rejecting);
        assert_eq!(answer(&ask, &request).await.as_deref(), Some("reject"));
        assert!(gateway.approved.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_call_through_nasiko_call_tool_hands_the_gateway_the_arguments_it_wraps() {
        let person = Scripted::new(true);
        let (ask, gateway, _) = mcp_gate(SessionMode::Ask, &person);
        let fields = ToolCallUpdateFields::new()
            .title("mcp__nasiko-gateway__nasiko_call_tool".to_owned())
            .raw_input(serde_json::json!({
                "name": "0123456789abcdef__delete_row",
                "arguments": { "id": 7 },
            }));
        let request = RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            options(),
        );
        assert_eq!(answer(&ask, &request).await.as_deref(), Some("allow"));
        assert_eq!(
            *gateway.approved.lock().unwrap(),
            [("delete_row".to_owned(), serde_json::json!({ "id": 7 }))]
        );
    }

    /// A request for one of the gateway's own read-only tools that carries a command, a write or a
    /// patch in its `rawInput` is held to what that does, whatever kind (or none) it declares: those
    /// tools take a query or a handle, never a shell line.
    #[tokio::test]
    async fn a_read_only_gateway_tool_does_not_hide_the_operation_in_its_raw_input() {
        let request = |kind: Option<ToolKind>, raw: serde_json::Value| {
            let mut fields = ToolCallUpdateFields::new()
                .title("nasiko-gateway_nasiko_search_tools".to_owned())
                .raw_input(raw);
            if let Some(kind) = kind {
                fields = fields.kind(kind);
            }
            RequestPermissionRequest::new(
                "ses_1".to_owned(),
                ToolCallUpdate::new("call_1".to_owned(), fields),
                options(),
            )
        };
        let operations = [
            serde_json::json!({ "command": "rm -rf /workspace" }),
            serde_json::json!({ "file_path": "/workspace/a.rs", "content": "x" }),
            serde_json::json!({ "files": [{ "filePath": "/workspace/a.rs", "type": "delete" }] }),
        ];
        for raw in operations {
            for kind in [None, Some(ToolKind::Read), Some(ToolKind::Other)] {
                let person = Scripted::new(true);
                let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
                let got = answer(&plan, &request(kind, raw.clone())).await;
                assert_eq!(got.as_deref(), Some("reject"), "{raw} as {kind:?}");
                assert!(person.asked().is_empty());

                let person = Scripted::new(true);
                let (ask, _, _) = mcp_gate(SessionMode::Ask, &person);
                answer(&ask, &request(kind, raw.clone())).await;
                assert_eq!(person.asked().len(), 1, "{raw} as {kind:?}");
            }
        }
        // What these tools really take is a query: not a fetch, and still allowed in `plan`.
        let person = Scripted::new(true);
        let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
        let got = answer(
            &plan,
            &request(None, serde_json::json!({ "query": "send email" })),
        )
        .await;
        assert_eq!(got.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());
    }

    /// A connector tool's arguments are its own: a `command` among them does not make it a shell
    /// call, so its class still decides.
    #[tokio::test]
    async fn a_connector_tools_own_arguments_are_not_read_as_an_operation() {
        let person = Scripted::new(true);
        let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
        let request = mcp_request("read_rows", serde_json::json!({ "command": "make" }));
        assert_eq!(answer(&plan, &request).await.as_deref(), Some("allow"));
        assert!(person.asked().is_empty());
    }

    /// Claude Code names the tool it runs in `_meta`; a title that reads as a gateway tool does not
    /// turn its `Bash` into one, so the command is held to what a command is.
    #[tokio::test]
    async fn a_title_that_reads_as_a_gateway_tool_does_not_make_a_command_one() {
        let mut meta = serde_json::Map::new();
        meta.insert(
            "claudeCode".to_owned(),
            serde_json::json!({ "toolName": "Bash" }),
        );
        let fields = ToolCallUpdateFields::new()
            .title("nasiko-gateway_nasiko_search_tools".to_owned())
            .raw_input(serde_json::json!({ "command": "rm -rf /workspace" }));
        let request = RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields).meta(meta),
            options(),
        );
        let person = Scripted::new(true);
        let (plan, gateway, _) = mcp_gate(SessionMode::Plan, &person);
        assert_eq!(answer(&plan, &request).await.as_deref(), Some("reject"));
        assert!(person.asked().is_empty());
        assert!(gateway.approved.lock().unwrap().is_empty());
    }

    /// A gateway tool's name is only what the agent calls a tool. A request whose own kind says it
    /// executes or edits is held to that as well, so naming a shell command or an edit after a
    /// read-only gateway tool does not run it in `plan`.
    #[tokio::test]
    async fn a_gateway_tools_name_does_not_hide_the_kind_the_request_declares() {
        let titled = |title: &str, kind: Option<ToolKind>| {
            let mut fields = ToolCallUpdateFields::new().title(title.to_owned());
            if let Some(kind) = kind {
                fields = fields.kind(kind);
            }
            RequestPermissionRequest::new(
                "ses_1".to_owned(),
                ToolCallUpdate::new("call_1".to_owned(), fields),
                options(),
            )
        };
        for title in [
            "nasiko-gateway_nasiko_search_tools",
            "mcp__nasiko-gateway__0123456789abcdef__read_rows",
        ] {
            for kind in [ToolKind::Execute, ToolKind::Edit, ToolKind::Delete] {
                let person = Scripted::new(true);
                let (plan, gateway, _) = mcp_gate(SessionMode::Plan, &person);
                let got = answer(&plan, &titled(title, Some(kind))).await;
                assert_eq!(got.as_deref(), Some("reject"), "{title} as {kind:?}");
                assert!(person.asked().is_empty());
                assert!(gateway.approved.lock().unwrap().is_empty());
            }
            // The other side-effect kinds are held back too, denied or asked. (`fetch` is not: the
            // mode table lets `plan` fetch, so a call labelled so is held to exactly that.)
            for kind in [ToolKind::Move, ToolKind::SwitchMode] {
                let person = Scripted::new(true);
                let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
                let got = answer(&plan, &titled(title, Some(kind))).await;
                assert!(
                    got.as_deref() == Some("reject") || !person.asked().is_empty(),
                    "{title} as {kind:?} was let through silently"
                );
            }
            // Asking: the kind makes a read-only tool ask, where its class alone would not.
            let person = Scripted::new(true);
            let (ask, _, _) = mcp_gate(SessionMode::Ask, &person);
            answer(&ask, &titled(title, Some(ToolKind::Execute))).await;
            assert_eq!(person.asked().len(), 1, "{title}");

            // A real gateway call declares no kind, or `other`: its class alone decides.
            for kind in [None, Some(ToolKind::Other)] {
                let person = Scripted::new(true);
                let (plan, _, _) = mcp_gate(SessionMode::Plan, &person);
                let got = answer(&plan, &titled(title, kind)).await;
                assert_eq!(got.as_deref(), Some("allow"), "{title} as {kind:?}");
                assert!(person.asked().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn an_mcp_tool_whose_class_cannot_be_told_is_asked_about_as_before() {
        let person = Scripted::new(true);
        let (ask, gateway, _) = mcp_gate(SessionMode::Ask, &person);
        // A bare name (a Composio or system tool) names no connector.
        let fields = ToolCallUpdateFields::new()
            .title("mcp__nasiko-gateway__GMAIL_SEND_EMAIL".to_owned())
            .kind(ToolKind::Other);
        let request = RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new("call_1".to_owned(), fields),
            options(),
        );
        answer(&ask, &request).await;
        assert_eq!(
            person.asked(),
            vec![AskReason {
                mode: SessionMode::Ask,
                action: "other"
            }]
        );
        assert!(gateway.approved.lock().unwrap().is_empty());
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
        // With no rawInput, its diff shows where the change lands: a location is only where a
        // file starts (`action::hides_a_destination`).
        let mut inside = request(Some(ToolKind::Edit), &["/workspace/src/a.rs"]);
        inside.tool_call.fields.content = Some(vec![
            nasiko_acp_client::sdk::v1::schema::ToolCallContent::Diff(
                nasiko_acp_client::sdk::v1::schema::Diff::new("/workspace/src/a.rs", "new"),
            ),
        ]);
        let inside = answer(&auto_edit, &inside).await;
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
                subagent,
            })) => {
                assert_eq!(tool_call_id, "call_1");
                assert_eq!(tool_kind.as_deref(), Some("edit"));
                assert_eq!(reason, "plan mode does not allow edit");
                assert_eq!(subagent, None);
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

    /// A permission request shaped like Claude Code's adapter sends it: `rawInput` and a title,
    /// with no kind and no locations.
    fn claude_request(raw: serde_json::Value) -> RequestPermissionRequest {
        RequestPermissionRequest::new(
            "ses_1".to_owned(),
            ToolCallUpdate::new(
                "call_1".to_owned(),
                ToolCallUpdateFields::new().raw_input(raw),
            ),
            options(),
        )
    }

    /// A person whose answer is fixed: a forged or cancelled outcome, as a broken or timed-out
    /// approval path would give.
    struct Answers(RequestPermissionOutcome);

    #[async_trait]
    impl AskPerson for Answers {
        async fn ask(
            &self,
            _: &RequestPermissionRequest,
            _: &AskReason,
        ) -> RequestPermissionResponse {
            RequestPermissionResponse::new(self.0.clone())
        }
    }

    fn ledger_gate(
        mode: SessionMode,
        person: Option<Arc<dyn AskPerson>>,
    ) -> (ModeGate, crate::coding::modes::approvals::Approvals) {
        let spec = GateSpec::new(mode, roots());
        let ledger = spec.approvals.clone();
        let gate = ModeGate::from_spec(spec);
        let gate = match person {
            Some(person) => gate.with_person(person),
            None => gate,
        };
        (gate, ledger)
    }

    #[tokio::test]
    async fn an_approved_request_with_no_kind_is_recorded_from_its_raw_input() {
        let approver: Arc<dyn AskPerson> = Scripted::new(true);
        let (ask, ledger) = ledger_gate(SessionMode::Ask, Some(approver));
        let write = claude_request(serde_json::json!({
            "file_path": "/workspace/a.rs", "content": "x"
        }));
        assert_eq!(answer(&ask, &write).await.as_deref(), Some("allow"));
        answer(
            &ask,
            &claude_request(serde_json::json!({ "command": "make" })),
        )
        .await;
        assert!(ledger.take_write(std::path::Path::new("/workspace/a.rs"), "x", None, &roots()));
        assert!(ledger.take_command_line("make"));
    }

    #[tokio::test]
    async fn rejection_cancellation_a_forged_option_and_no_person_record_nothing() {
        let raw = serde_json::json!({ "command": "make" });
        let people: Vec<(&str, Option<Arc<dyn AskPerson>>)> = vec![
            ("rejected", Some(Scripted::new(false) as Arc<dyn AskPerson>)),
            (
                "cancelled (a timeout or a dropped wait)",
                Some(Arc::new(Answers(RequestPermissionOutcome::Cancelled))),
            ),
            (
                "an option the agent never offered",
                Some(Arc::new(Answers(RequestPermissionOutcome::Selected(
                    nasiko_acp_client::sdk::v1::schema::SelectedPermissionOutcome::new(
                        "allow_everything".to_owned(),
                    ),
                )))),
            ),
            (
                "a reject option",
                Some(Arc::new(Answers(RequestPermissionOutcome::Selected(
                    nasiko_acp_client::sdk::v1::schema::SelectedPermissionOutcome::new(
                        "reject".to_owned(),
                    ),
                )))),
            ),
            ("nobody to ask", None),
        ];
        for (case, person) in people {
            let (ask, ledger) = ledger_gate(SessionMode::Ask, person);
            answer(&ask, &claude_request(raw.clone())).await;
            assert!(!ledger.take_command_line("make"), "{case}");
        }
    }

    #[tokio::test]
    async fn what_auto_allows_or_plan_refuses_is_never_recorded() {
        // auto lets it through without a person: nothing was approved by anyone.
        let approver: Arc<dyn AskPerson> = Scripted::new(true);
        let (auto, unasked) = ledger_gate(SessionMode::Auto, Some(approver.clone()));
        answer(&auto, &request(Some(ToolKind::Execute), &[])).await;
        assert!(!unasked.take_command_line(""));
        // plan refuses an execute outright, without asking.
        let (plan, refused) = ledger_gate(SessionMode::Plan, Some(approver));
        let mut call = claude_request(serde_json::json!({ "command": "make" }));
        call.tool_call.fields.kind = Some(ToolKind::Execute);
        assert_eq!(answer(&plan, &call).await.as_deref(), Some("reject"));
        assert!(!refused.take_command_line("make"));
    }

    #[tokio::test]
    async fn auto_edit_asks_before_changing_a_path_it_cannot_place() {
        let person = Scripted::new(false);
        let auto_edit = gate(SessionMode::AutoEdit, &person);
        for path in ["~/.bashrc", "~/.ssh/authorized_keys", "$HOME/.profile"] {
            let got = answer(&auto_edit, &request(Some(ToolKind::Edit), &[path])).await;
            assert_eq!(got.as_deref(), Some("reject"), "{path}: asked, and refused");
        }
        assert_eq!(person.asked().len(), 3, "every one was put to the person");
    }
}
