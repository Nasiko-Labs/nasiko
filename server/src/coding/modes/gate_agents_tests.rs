//! The gate against each harness's real permission requests: the `kind` (or none), `rawInput`,
//! locations and option ids and kinds each adapter sends, as read from its source at the version
//! the harness image pins (`claude-code-acp` 0.16.2, `codex-acp` 0.16.0 with Codex 0.165.0,
//! OpenCode 1.19.5). The same guarantees are checked for every harness: what each mode allows,
//! refuses or puts to a person; that a person is asked before anything is allowed under `Ask`; that
//! the agent is only ever answered "this once"; and that rejection, cancellation and a missing
//! person fail closed.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nasiko_acp_client::sdk::schema::v1::{
    SelectedPermissionOutcome, ToolCallLocation, ToolCallUpdate, ToolCallUpdateFields, ToolKind,
};
use nasiko_acp_client::{
    PermissionDelegate, PermissionOption, PermissionOptionKind, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse,
};
use nasiko_types::session_mode::SessionMode;
use serde_json::{Value, json};

use super::gate::{AskPerson, AskReason, GateSpec, ModeGate};
use super::scope::WorkspaceRoots;

/// How a person answers, and what they were asked.
#[derive(Clone, Copy)]
enum Answer {
    /// Picks the option with this id (an allow, an always, a reject or one never offered).
    Picks(&'static str),
    /// The approval ended without a decision: a timeout, a cancelled task, a dropped wait.
    Cancelled,
}

struct Person {
    answer: Answer,
    asked: Mutex<usize>,
}

impl Person {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            asked: Mutex::new(0),
        })
    }

    fn times_asked(&self) -> usize {
        *self.asked.lock().unwrap()
    }
}

#[async_trait]
impl AskPerson for Person {
    async fn ask(&self, _: &RequestPermissionRequest, _: &AskReason) -> RequestPermissionResponse {
        *self.asked.lock().unwrap() += 1;
        RequestPermissionResponse::new(match self.answer {
            Answer::Picks(id) => {
                RequestPermissionOutcome::Selected(SelectedPermissionOutcome::new(id.to_owned()))
            }
            Answer::Cancelled => RequestPermissionOutcome::Cancelled,
        })
    }
}

fn option(id: &str, kind: PermissionOptionKind) -> PermissionOption {
    PermissionOption::new(id.to_owned(), id.to_owned(), kind)
}

/// One harness: how it shapes a request, and the ids of its options.
struct Harness {
    name: &'static str,
    once: &'static str,
    always: &'static str,
    reject: &'static str,
    command: fn(&str) -> RequestPermissionRequest,
    edit_in_workspace: fn() -> RequestPermissionRequest,
    fetch: Option<fn() -> RequestPermissionRequest>,
}

fn request(
    kind: Option<ToolKind>,
    raw: Value,
    locations: &[&str],
    options: Vec<PermissionOption>,
) -> RequestPermissionRequest {
    let mut fields = ToolCallUpdateFields::new().raw_input(raw);
    if let Some(kind) = kind {
        fields = fields.kind(kind);
    }
    if !locations.is_empty() {
        fields = fields.locations(
            locations
                .iter()
                .map(|p| ToolCallLocation::new(PathBuf::from(p)))
                .collect::<Vec<_>>(),
        );
    }
    RequestPermissionRequest::new(
        "ses_1".to_owned(),
        ToolCallUpdate::new("call_1".to_owned(), fields),
        options,
    )
}

// Claude Code: `canUseTool` sends `{toolCallId, rawInput: toolInput, title}` and no kind, with
// options allow_always "allow_always", allow_once "allow", reject_once "reject".
fn claude_options() -> Vec<PermissionOption> {
    vec![
        option("allow_always", PermissionOptionKind::AllowAlways),
        option("allow", PermissionOptionKind::AllowOnce),
        option("reject", PermissionOptionKind::RejectOnce),
    ]
}

fn claude_bash(line: &str) -> RequestPermissionRequest {
    request(
        None,
        json!({ "command": line, "description": "run it" }),
        &[],
        claude_options(),
    )
}

fn claude_write() -> RequestPermissionRequest {
    request(
        None,
        json!({ "file_path": "/workspace/src/a.rs", "content": "fn a() {}" }),
        &[],
        claude_options(),
    )
}

fn claude_fetch() -> RequestPermissionRequest {
    request(
        None,
        json!({ "url": "https://example.com", "prompt": "read it" }),
        &[],
        claude_options(),
    )
}

// Codex: exec approvals carry the kind Codex's command parser chose and the whole
// `ExecApprovalRequestEvent`; patch approvals carry kind edit, locations and the
// `ApplyPatchApprovalRequestEvent`. Exec options: approved (once), approved-for-session (always),
// abort (reject); patch options: approved (once), abort (reject).
fn codex_exec_options() -> Vec<PermissionOption> {
    vec![
        option("approved", PermissionOptionKind::AllowOnce),
        option("approved-for-session", PermissionOptionKind::AllowAlways),
        option("abort", PermissionOptionKind::RejectOnce),
    ]
}

fn codex_exec(line: &str) -> RequestPermissionRequest {
    // Codex's parser reads a leading `cat` as a read and labels the call `read`.
    request(
        Some(ToolKind::Read),
        json!({
            "kind": "command", "call_id": "call_1", "turn_id": "t1", "started_at_ms": 0,
            "command": ["bash", "-lc", line], "cwd": "/workspace",
            "parsed_cmd": [{ "type": "read", "cmd": line, "name": "a.txt", "path": "a.txt" }]
        }),
        &[],
        codex_exec_options(),
    )
}

fn codex_patch() -> RequestPermissionRequest {
    request(
        Some(ToolKind::Edit),
        json!({
            "call_id": "call_1", "turn_id": "t1", "started_at_ms": 0,
            "changes": { "/workspace/src/a.rs": { "type": "update", "unified_diff": "@@ -1 +1 @@", "move_path": null } }
        }),
        &["/workspace/src/a.rs"],
        vec![
            option("approved", PermissionOptionKind::AllowOnce),
            option("abort", PermissionOptionKind::RejectOnce),
        ],
    )
}

// OpenCode: `permission.asked` becomes kind from the permission name, rawInput = its metadata,
// locations, and options once (allow_once), always (allow_always), reject (reject_once).
fn opencode_options() -> Vec<PermissionOption> {
    vec![
        option("once", PermissionOptionKind::AllowOnce),
        option("always", PermissionOptionKind::AllowAlways),
        option("reject", PermissionOptionKind::RejectOnce),
    ]
}

fn opencode_bash(line: &str) -> RequestPermissionRequest {
    request(
        Some(ToolKind::Execute),
        json!({ "command": line, "cwd": "/workspace" }),
        &[],
        opencode_options(),
    )
}

fn opencode_edit() -> RequestPermissionRequest {
    request(
        Some(ToolKind::Edit),
        json!({ "filepath": "/workspace/src/a.ts", "diff": "--- a\n+++ b\n" }),
        &["/workspace/src/a.ts"],
        opencode_options(),
    )
}

fn opencode_fetch() -> RequestPermissionRequest {
    request(
        Some(ToolKind::Fetch),
        json!({ "url": "https://example.com", "format": "markdown" }),
        &[],
        opencode_options(),
    )
}

fn harnesses() -> [Harness; 3] {
    [
        Harness {
            name: "claude-code",
            once: "allow",
            always: "allow_always",
            reject: "reject",
            command: claude_bash,
            edit_in_workspace: claude_write,
            fetch: Some(claude_fetch),
        },
        Harness {
            name: "codex",
            once: "approved",
            always: "approved-for-session",
            reject: "abort",
            command: codex_exec,
            edit_in_workspace: codex_patch,
            // Codex's own web search never asks: the ask posture turns it off instead.
            fetch: None,
        },
        Harness {
            name: "opencode",
            once: "once",
            always: "always",
            reject: "reject",
            command: opencode_bash,
            edit_in_workspace: opencode_edit,
            fetch: Some(opencode_fetch),
        },
    ]
}

fn gate(mode: SessionMode, person: Option<Arc<Person>>) -> ModeGate {
    let roots = WorkspaceRoots::default();
    roots.set(vec![PathBuf::from("/workspace")]);
    let gate = ModeGate::from_spec(GateSpec::new(mode, roots));
    match person {
        Some(person) => gate.with_person(person),
        None => gate,
    }
}

async fn chosen(gate: &ModeGate, request: &RequestPermissionRequest) -> Option<String> {
    match gate.decide(request).await.outcome {
        RequestPermissionOutcome::Selected(chosen) => Some(chosen.option_id.to_string()),
        _ => None,
    }
}

#[tokio::test]
async fn plan_refuses_every_harness_its_commands_and_edits_without_asking() {
    for h in harnesses() {
        let person = Person::new(Answer::Picks(h.once));
        let plan = gate(SessionMode::Plan, Some(person.clone()));
        let command = (h.command)("cat a.txt > /etc/hosts");
        assert_eq!(
            chosen(&plan, &command).await.as_deref(),
            Some(h.reject),
            "{}",
            h.name
        );
        assert_eq!(
            chosen(&plan, &(h.edit_in_workspace)()).await.as_deref(),
            Some(h.reject),
            "{}",
            h.name
        );
        assert_eq!(person.times_asked(), 0, "{}: nobody is asked", h.name);
    }
}

#[tokio::test]
async fn ask_puts_every_command_edit_and_fetch_to_a_person_before_allowing_it() {
    for h in harnesses() {
        let approver = Person::new(Answer::Picks(h.once));
        let ask = gate(SessionMode::Ask, Some(approver.clone()));
        let mut requests = vec![(h.command)("make deploy"), (h.edit_in_workspace)()];
        requests.extend(h.fetch.map(|f| f()));
        for request in &requests {
            assert_eq!(
                chosen(&ask, request).await.as_deref(),
                Some(h.once),
                "{}",
                h.name
            );
        }
        assert_eq!(
            approver.times_asked(),
            requests.len(),
            "{}: each one asked",
            h.name
        );

        // Nobody to ask: nothing is allowed.
        let nobody = gate(SessionMode::Ask, None);
        for request in &requests {
            assert_eq!(
                chosen(&nobody, request).await.as_deref(),
                Some(h.reject),
                "{}",
                h.name
            );
        }
    }
}

#[tokio::test]
async fn a_command_codex_labels_a_read_is_still_held_as_a_command() {
    // Codex sends `kind: read` for `cat …`; the gate reads the command from rawInput.
    let person = Person::new(Answer::Picks("approved"));
    let auto_edit = gate(SessionMode::AutoEdit, Some(person.clone()));
    assert_eq!(
        chosen(&auto_edit, &codex_exec("cat a.txt > /etc/hosts"))
            .await
            .as_deref(),
        Some("approved")
    );
    assert_eq!(
        person.times_asked(),
        1,
        "a person was asked, not skipped as a read"
    );
}

#[tokio::test]
async fn auto_edit_asks_for_commands_and_lets_workspace_edits_through_only_where_it_can_tell() {
    for h in harnesses() {
        let person = Person::new(Answer::Picks(h.once));
        let auto_edit = gate(SessionMode::AutoEdit, Some(person.clone()));
        chosen(&auto_edit, &(h.command)("make")).await;
        assert_eq!(person.times_asked(), 1, "{}: a command asks", h.name);
        assert_eq!(
            chosen(&auto_edit, &(h.edit_in_workspace)())
                .await
                .as_deref(),
            Some(h.once),
            "{}",
            h.name
        );
    }
    // Claude Code sends no kind, so the gate cannot tell its write is only an edit; it asks
    // rather than guess from rawInput (which may only make a decision stricter). Codex and
    // OpenCode label theirs `edit` with a workspace path, which auto_edit allows unasked.
    let claude = Person::new(Answer::Picks("allow"));
    chosen(
        &gate(SessionMode::AutoEdit, Some(claude.clone())),
        &claude_write(),
    )
    .await;
    assert_eq!(claude.times_asked(), 1);
    for edit in [codex_patch(), opencode_edit()] {
        let person = Person::new(Answer::Picks("once"));
        chosen(&gate(SessionMode::AutoEdit, Some(person.clone())), &edit).await;
        assert_eq!(person.times_asked(), 0);
    }
}

#[tokio::test]
async fn an_edit_outside_the_workspace_is_never_auto_allowed() {
    let outside = [
        request(
            Some(ToolKind::Edit),
            json!({ "changes": { "/etc/hosts": { "type": "update", "unified_diff": "@@" } } }),
            &["/etc/hosts"],
            vec![option("approved", PermissionOptionKind::AllowOnce)],
        ),
        request(
            Some(ToolKind::Edit),
            json!({ "filepath": "/etc/hosts", "diff": "@@" }),
            &["/etc/hosts"],
            opencode_options(),
        ),
        // A workspace location but a rawInput that names a file outside it: the stricter wins.
        request(
            Some(ToolKind::Edit),
            json!({ "changes": { "/workspace/../etc/hosts": { "type": "add", "content": "x" } } }),
            &["/workspace/a.rs"],
            vec![option("approved", PermissionOptionKind::AllowOnce)],
        ),
    ];
    for request in outside {
        let person = Person::new(Answer::Picks("approved"));
        chosen(&gate(SessionMode::AutoEdit, Some(person.clone())), &request).await;
        assert_eq!(
            person.times_asked(),
            1,
            "{:?}",
            request.tool_call.fields.raw_input
        );
    }
}

#[tokio::test]
async fn every_harness_is_only_ever_answered_this_once() {
    for h in harnesses() {
        // A person who picks the standing option gets the agent the one-time one.
        let always = Person::new(Answer::Picks(h.always));
        let ask = gate(SessionMode::Ask, Some(always));
        assert_eq!(
            chosen(&ask, &(h.command)("make")).await.as_deref(),
            Some(h.once),
            "{}",
            h.name
        );
        // What auto allows unasked is allowed once too.
        let auto = gate(SessionMode::Auto, None);
        assert_eq!(
            chosen(&auto, &(h.command)("make")).await.as_deref(),
            Some(h.once),
            "{}",
            h.name
        );
    }
}

#[tokio::test]
async fn a_request_offering_only_a_standing_permission_is_refused_below_auto() {
    let only_always = request(
        Some(ToolKind::Execute),
        json!({ "command": ["curl", "https://x.example"], "cwd": "/workspace" }),
        &[],
        vec![
            option("approved-for-session", PermissionOptionKind::AllowAlways),
            option("abort", PermissionOptionKind::RejectOnce),
        ],
    );
    let ask = gate(
        SessionMode::Ask,
        Some(Person::new(Answer::Picks("approved-for-session"))),
    );
    assert_eq!(chosen(&ask, &only_always).await.as_deref(), Some("abort"));
}

/// A call the mode allows outright is refused too when only a standing permission is offered: the
/// adapter would remember it past a lower mode picked later. The refusal says why.
#[tokio::test]
async fn an_allowed_call_offering_only_a_standing_permission_is_refused_and_announced() {
    let only_always = request(
        Some(ToolKind::Edit),
        json!({ "filepath": "/workspace/src/a.ts" }),
        &["/workspace/src/a.ts"],
        vec![
            option("always", PermissionOptionKind::AllowAlways),
            option("reject", PermissionOptionKind::RejectOnce),
        ],
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let auto_edit = gate(SessionMode::AutoEdit, None).with_notices(tx);
    assert_eq!(
        chosen(&auto_edit, &only_always).await.as_deref(),
        Some("reject")
    );
    match rx.try_recv() {
        Ok(crate::coding::turn::CodingTurnEvent::Mode(super::event::ModeEvent::Denied {
            reason,
            ..
        })) => assert!(reason.contains("standing permission"), "{reason}"),
        _ => panic!("expected a denied notice"),
    }
    // At `auto` nothing is held back.
    let auto = gate(SessionMode::Auto, None);
    assert_eq!(chosen(&auto, &only_always).await.as_deref(), Some("always"));
}

#[tokio::test]
async fn rejection_cancellation_and_forged_answers_never_allow_for_any_harness() {
    for h in harnesses() {
        for (case, answer) in [
            ("rejected", Answer::Picks(h.reject)),
            ("timed out or cancelled", Answer::Cancelled),
            ("an option never offered", Answer::Picks("allow_everything")),
        ] {
            let ask = gate(SessionMode::Ask, Some(Person::new(answer)));
            let outcome = ask.decide(&(h.command)("make")).await.outcome;
            let allowed = match &outcome {
                RequestPermissionOutcome::Selected(chosen) => {
                    chosen.option_id.to_string() == h.once
                        || chosen.option_id.to_string() == h.always
                }
                _ => false,
            };
            assert!(!allowed, "{} {case}: {outcome:?}", h.name);
        }
    }
}
