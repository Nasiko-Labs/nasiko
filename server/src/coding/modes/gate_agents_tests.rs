//! The gate against each harness's real permission requests: the `kind` (or none), `rawInput`,
//! locations and option ids and kinds each adapter sends, as read from its source at the version
//! the harness image pins (`claude-agent-acp` 0.115.1, checked against its recorded requests in
//! `tests/fixtures/adapter_captures/claude-code`; `@agentclientprotocol/codex-acp` 2.13 with Codex
//! 0.172, checked against its recorded requests in `tests/fixtures/adapter_captures/codex`; OpenCode
//! 1.19.5). The same guarantees are checked for every harness: what each mode allows,
//! refuses or puts to a person; that a person is asked before anything is allowed under `Ask`; that
//! the agent is only ever answered "this once"; and that rejection, cancellation and a missing
//! person fail closed.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nasiko_acp_client::sdk::v1::schema::{
    Diff, SelectedPermissionOutcome, ToolCallContent, ToolCallLocation, ToolCallUpdate,
    ToolCallUpdateFields, ToolKind,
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

// Claude Code: `canUseTool` sends `{toolCallId, kind, rawInput: toolInput, title, locations}`
// (`execute` for `Bash`, `edit` for `Write`/`Edit`, `fetch` for `WebFetch`), with options
// allow_once "allow-once", allow_always "allow-with-updates" (for an edit: "allow all edits
// during this session"), reject_once "reject".
fn claude_options() -> Vec<PermissionOption> {
    vec![
        option("allow-once", PermissionOptionKind::AllowOnce),
        option("allow-with-updates", PermissionOptionKind::AllowAlways),
        option("reject", PermissionOptionKind::RejectOnce),
    ]
}

fn claude_bash(line: &str) -> RequestPermissionRequest {
    request(
        Some(ToolKind::Execute),
        json!({ "command": line, "description": "run it" }),
        &[],
        claude_options(),
    )
}

fn claude_write() -> RequestPermissionRequest {
    request(
        Some(ToolKind::Edit),
        json!({ "file_path": "/workspace/src/a.rs", "content": "fn a() {}" }),
        &["/workspace/src/a.rs"],
        claude_options(),
    )
}

fn claude_fetch() -> RequestPermissionRequest {
    request(
        Some(ToolKind::Fetch),
        json!({ "url": "https://example.com", "prompt": "read it" }),
        &[],
        claude_options(),
    )
}

// Codex (`@agentclientprotocol/codex-acp` 2.13): a command asks with kind execute, its line and
// cwd as rawInput, and options allow_once "allow_once", allow_always "accept_execpolicy_amendment",
// reject_once "cancel". A patch asks with kind edit, title "Edit files", the files it starts from as
// locations and no rawInput; the diffs it streamed just before, which name where each file ends up,
// are its content once the client completes the request. Options allow_once "allow_once",
// allow_always "allow_for_session", reject_once "cancel" (Codex's only refusal, which ends its turn).
fn codex_exec(line: &str) -> RequestPermissionRequest {
    request(
        Some(ToolKind::Execute),
        json!({ "command": line, "cwd": "/workspace" }),
        &[],
        vec![
            option("allow_once", PermissionOptionKind::AllowOnce),
            option(
                "accept_execpolicy_amendment",
                PermissionOptionKind::AllowAlways,
            ),
            option("cancel", PermissionOptionKind::RejectOnce),
        ],
    )
}

/// A Codex patch starting from `starts`, whose streamed diffs name `ends`.
fn codex_patch_of(starts: &[&str], ends: &[&str]) -> RequestPermissionRequest {
    let fields = ToolCallUpdateFields::new()
        .kind(ToolKind::Edit)
        .title("Edit files".to_owned())
        .locations(
            starts
                .iter()
                .map(|p| ToolCallLocation::new(PathBuf::from(p)))
                .collect::<Vec<_>>(),
        )
        .content(
            ends.iter()
                .map(|p| ToolCallContent::Diff(Diff::new(PathBuf::from(p), "new")))
                .collect::<Vec<_>>(),
        );
    RequestPermissionRequest::new(
        "ses_1".to_owned(),
        ToolCallUpdate::new("call_1".to_owned(), fields),
        vec![
            option("allow_once", PermissionOptionKind::AllowOnce),
            option("allow_for_session", PermissionOptionKind::AllowAlways),
            option("cancel", PermissionOptionKind::RejectOnce),
        ],
    )
}

fn codex_patch() -> RequestPermissionRequest {
    codex_patch_of(&["/workspace/src/a.rs"], &["/workspace/src/a.rs"])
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
            once: "allow-once",
            always: "allow-with-updates",
            reject: "reject",
            command: claude_bash,
            edit_in_workspace: claude_write,
            fetch: Some(claude_fetch),
        },
        Harness {
            name: "codex",
            once: "allow_once",
            always: "accept_execpolicy_amendment",
            reject: "cancel",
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
async fn a_command_labelled_a_read_is_still_held_as_a_command() {
    // An adapter may label a command by what it reads (Codex's earlier adapter sent `kind: read`
    // for `cat …`); the gate reads the command from rawInput.
    let mut labelled_read = codex_exec("cat a.txt > /etc/hosts");
    labelled_read.tool_call.fields.kind = Some(ToolKind::Read);
    let person = Person::new(Answer::Picks("allow_once"));
    let auto_edit = gate(SessionMode::AutoEdit, Some(person.clone()));
    assert_eq!(
        chosen(&auto_edit, &labelled_read).await.as_deref(),
        Some("allow_once")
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
    // Every harness labels its edit `edit` with a workspace path, which auto_edit allows unasked.
    for (edit, once) in [
        (claude_write(), "allow-once"),
        (codex_patch(), "allow_once"),
        (opencode_edit(), "once"),
    ] {
        let person = Person::new(Answer::Picks(once));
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
        json!({ "filepath": "/workspace/src/a.ts", "diff": "@@" }),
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

#[tokio::test]
async fn a_codex_patch_that_moves_a_file_out_of_the_workspace_asks_in_auto_edit() {
    // The request names only where the file starts; its diff names where it ends up.
    let cases = [
        (
            "moved out",
            codex_patch_of(&["/workspace/a.txt"], &["/etc/a.txt"]),
        ),
        (
            "destination unseen",
            codex_patch_of(&["/workspace/a.txt"], &[]),
        ),
        (
            "one of two destinations unseen",
            codex_patch_of(
                &["/workspace/a.txt", "/workspace/b.txt"],
                &["/workspace/c.txt"],
            ),
        ),
    ];
    for (case, request) in cases {
        let person = Person::new(Answer::Picks("allow_once"));
        chosen(&gate(SessionMode::AutoEdit, Some(person.clone())), &request).await;
        assert_eq!(person.times_asked(), 1, "{case}");
        let plan = gate(SessionMode::Plan, Some(person.clone()));
        assert_eq!(
            chosen(&plan, &request).await.as_deref(),
            Some("cancel"),
            "{case}"
        );
        assert_eq!(person.times_asked(), 1, "{case}: plan asks nobody");
    }
    // Moved within the workspace, every end shown: allowed unasked.
    let person = Person::new(Answer::Picks("cancel"));
    let within = codex_patch_of(&["/workspace/a.txt"], &["/workspace/b/a.txt"]);
    assert_eq!(
        chosen(&gate(SessionMode::AutoEdit, Some(person.clone())), &within)
            .await
            .as_deref(),
        Some("allow_once")
    );
    assert_eq!(person.times_asked(), 0);
}

/// The gate as a harness session builds it: the workspace and its scratch area are the agent's,
/// the harness's `HOME` and the repository's `.git` inside the workspace are not
/// (`sessions::turn::kept_from_agent`).
fn session_gate(mode: SessionMode, person: Arc<Person>) -> ModeGate {
    let roots = WorkspaceRoots::default();
    roots.set_excluding(
        vec![PathBuf::from("/workspace"), PathBuf::from("/scratch/s-1")],
        vec![
            PathBuf::from("/workspace/home"),
            PathBuf::from("/workspace/.git"),
        ],
    );
    ModeGate::from_spec(GateSpec::new(mode, roots)).with_person(person)
}

/// Each harness's write of `path`, with its one-time and refusal option ids.
fn writes_of(
    path: &'static str,
) -> [(
    &'static str,
    RequestPermissionRequest,
    &'static str,
    &'static str,
); 3] {
    [
        (
            "claude-code",
            request(
                Some(ToolKind::Edit),
                json!({ "file_path": path, "content": "x" }),
                &[path],
                claude_options(),
            ),
            "allow-once",
            "reject",
        ),
        (
            "opencode",
            request(
                Some(ToolKind::Edit),
                json!({ "filepath": path, "diff": "@@" }),
                &[path],
                opencode_options(),
            ),
            "once",
            "reject",
        ),
        (
            "codex",
            codex_patch_of(&[path], &[path]),
            "allow_once",
            "cancel",
        ),
    ]
}

/// Every harness's write of each of `paths` asks in `auto_edit` and is refused in `plan`.
async fn every_harness_is_asked_before_writing(paths: &[&'static str]) {
    for path in paths {
        for (name, write, once, reject) in writes_of(path) {
            let person = Person::new(Answer::Picks(once));
            let auto_edit = session_gate(SessionMode::AutoEdit, person.clone());
            assert_eq!(
                chosen(&auto_edit, &write).await.as_deref(),
                Some(once),
                "{name} {path}"
            );
            assert_eq!(person.times_asked(), 1, "{name} {path}: auto_edit asks");
            let plan = session_gate(SessionMode::Plan, person.clone());
            assert_eq!(
                chosen(&plan, &write).await.as_deref(),
                Some(reject),
                "{name} {path}"
            );
            assert_eq!(
                person.times_asked(),
                1,
                "{name} {path}: plan refuses unasked"
            );
        }
    }
}

#[tokio::test]
async fn a_write_into_the_harness_home_asks_in_auto_edit_and_is_refused_in_plan() {
    // Each harness's own settings, which decide what it asks about.
    every_harness_is_asked_before_writing(&[
        "/workspace/home/.claude/settings.json",
        "/workspace/home/.config/opencode/opencode.json",
        "/workspace/home/.codex/rules/default.rules",
    ])
    .await;
    // The rest of the workspace is still the agent's.
    let person = Person::new(Answer::Picks("reject"));
    let auto_edit = session_gate(SessionMode::AutoEdit, person.clone());
    assert_eq!(
        chosen(&auto_edit, &claude_write()).await.as_deref(),
        Some("allow-once")
    );
    assert_eq!(person.times_asked(), 0);
}

#[tokio::test]
async fn a_write_into_the_repositorys_git_asks_in_auto_edit_and_is_refused_in_plan() {
    // Its config and hooks name programs git runs, `git status` included.
    every_harness_is_asked_before_writing(&[
        "/workspace/.git/config",
        "/workspace/.git/hooks/pre-commit",
        "/workspace/src/../.git/info/attributes",
    ])
    .await;
    // A `.git` that is only part of a name is the workspace's.
    let person = Person::new(Answer::Picks("reject"));
    let auto_edit = session_gate(SessionMode::AutoEdit, person.clone());
    for (_, write, once, _) in writes_of("/workspace/.github/workflows/ci.yml") {
        assert_eq!(chosen(&auto_edit, &write).await.as_deref(), Some(once));
    }
    assert_eq!(person.times_asked(), 0);
}
