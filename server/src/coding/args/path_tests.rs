//! The file a call names, and what a person is shown for it: the card against the mode gate, and an
//! edit that replaces every occurrence.
//!
//! The person approves what the card shows, and the gate decides on the paths it reads from the
//! same call. These tests hold the two to the same keys and the same files. The inputs are shapes
//! read from the adapters' sources at the versions Nasiko pins (`claude-agent-acp` 0.115.1 with
//! `@anthropic-ai/claude-agent-sdk` 0.3.337, OpenCode 1.19.5, `codex-acp` 0.16.0) and from the
//! TRD's list, each marked as which; none is a live capture. Captures are
//! `tests/fixtures/adapter_captures` (see `tests/adapter_captures.rs`).

use std::collections::BTreeSet;

use nasiko_acp_client::RequestPermissionRequest;
use nasiko_acp_client::sdk::v1::schema::{ToolCallUpdate, ToolCallUpdateFields, ToolKind};
use serde_json::{Map, Value, json};

use super::*;
use crate::coding::modes::action::{RAW_INPUT_PATH_KEYS, action_of};
use crate::coding::modes::operation::{self, Operation, operation_of};
use crate::coding::modes::scope::WorkspaceRoots;

const INSIDE: &str = "/workspace/a.rs";
const OUTSIDE: &str = "/etc/passwd";

fn call<'a>(kind: &'a str, input: &'a Value) -> CallInput<'a> {
    CallInput {
        kind,
        name: None,
        title: None,
        raw_input: Some(input),
        diffs: &[],
        declared: &[],
        meta: None,
        locations: &[],
        mcp: None,
    }
}

fn rendered(kind: &str, input: &Value) -> Rendered {
    render_args(&call(kind, input)).expect("a view")
}

fn view_of(rendered: &Rendered) -> Value {
    serde_json::to_value(&rendered.view).unwrap()
}

fn view(kind: &str, input: Value) -> Value {
    view_of(&rendered(kind, &input))
}

// --- The gate and the card read the same files -------------------------------------------------

/// The paths the gate judges for a request carrying `raw`, collected as `ModeGate::judge` does:
/// those of the request's kind and keys, and those of the operation read from `raw`.
fn gate_paths(raw: &Value) -> BTreeSet<String> {
    let fields = ToolCallUpdateFields::new()
        .kind(ToolKind::Edit)
        .raw_input(raw.clone());
    let request = RequestPermissionRequest::new(
        "ses_1".to_owned(),
        ToolCallUpdate::new("call_1".to_owned(), fields),
        vec![],
    );
    let mut paths = action_of(&request).paths;
    paths.extend(operation_of(raw).into_iter().flat_map(|op| op.paths()));
    paths
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect()
}

/// Every file the card names for the call: a diff's files, a list's paths, or, for a raw view
/// (which shows the input as it came), every string in it.
fn card_paths(rendered: &Rendered) -> BTreeSet<String> {
    let view = view_of(rendered);
    let mut paths = BTreeSet::new();
    match view["view"].as_str() {
        Some("diff") => paths.extend(diff_paths(&view)),
        Some("paths") => {
            for path in view["paths"].as_array().into_iter().flatten() {
                paths.insert(path["path"].as_str().unwrap().to_owned());
            }
        }
        Some("raw") => strings_in(&view["input"], &mut paths),
        _ => {}
    }
    paths
}

fn diff_paths(view: &Value) -> BTreeSet<String> {
    let mut paths = BTreeSet::new();
    for file in view["files"].as_array().into_iter().flatten() {
        paths.insert(file["path"].as_str().unwrap().to_owned());
        if let Some(old) = file["old_path"].as_str() {
            paths.insert(old.to_owned());
        }
    }
    paths
}

fn strings_in(value: &Value, out: &mut BTreeSet<String>) {
    match value {
        Value::String(text) => {
            out.insert(text.clone());
        }
        Value::Array(items) => items.iter().for_each(|v| strings_in(v, out)),
        Value::Object(fields) => fields.values().for_each(|v| strings_in(v, out)),
        _ => {}
    }
}

#[test]
fn the_card_and_the_gate_read_the_same_path_keys() {
    let card: BTreeSet<&str> = parsers::PATH_KEYS.iter().copied().collect();
    let gate: BTreeSet<&str> = RAW_INPUT_PATH_KEYS.iter().copied().collect();
    assert_eq!(
        card, gate,
        "the card reads path keys the gate does not, or the gate reads some the card does not"
    );
    assert!(
        operation::PATH_KEYS.iter().all(|key| gate.contains(key)),
        "the gate's operation reads a path key its request does not"
    );
}

/// Every key either side reads for a path, and three the card used to guess at.
fn path_key_universe() -> Vec<&'static str> {
    let mut keys: Vec<&'static str> = parsers::PATH_KEYS.to_vec();
    keys.extend(RAW_INPUT_PATH_KEYS);
    keys.extend(operation::PATH_KEYS);
    keys.extend(["file", "filename", "target_file"]);
    keys.sort_unstable();
    keys.dedup();
    keys
}

/// The inputs a call carrying `paths` can take: alone, with whole content, and with a replacement
/// in either agent's spelling, or both.
fn inputs_with(paths: &[(&str, &str)]) -> Vec<Value> {
    let mut base = Map::new();
    for (key, value) in paths {
        base.insert((*key).to_owned(), json!(value));
    }
    [
        json!({}),
        json!({"content": "x\n"}),
        json!({"old_string": "a", "new_string": "b"}),
        json!({"oldString": "a", "newString": "b"}),
        json!({"content": "x\n", "old_string": "a", "new_string": "b"}),
    ]
    .into_iter()
    .map(|extra| {
        let mut input = base.clone();
        input.extend(extra.as_object().unwrap().clone());
        Value::Object(input)
    })
    .collect()
}

#[test]
fn the_card_shows_every_file_the_gate_judges_and_no_diff_names_one_it_does_not() {
    let keys = path_key_universe();
    let mut cases: Vec<Vec<(&str, &str)>> = keys.iter().map(|k| vec![(*k, INSIDE)]).collect();
    for a in &keys {
        for b in keys.iter().filter(|b| *b != a) {
            cases.push(vec![(*a, INSIDE), (*b, INSIDE)]);
            cases.push(vec![(*a, INSIDE), (*b, OUTSIDE)]);
        }
    }
    let mut checked = 0;
    for paths in &cases {
        for input in inputs_with(paths) {
            for kind in ["edit", "other", "read", "delete"] {
                let r = rendered(kind, &input);
                let judged = gate_paths(&input);
                let shown = card_paths(&r);
                assert!(
                    judged.is_subset(&shown),
                    "{kind} {input}: the gate judges {judged:?} but the card shows {shown:?}"
                );
                let view = view_of(&r);
                if view["view"] == "diff" {
                    let named = diff_paths(&view);
                    assert!(
                        named.is_subset(&judged),
                        "{kind} {input}: the diff names {named:?}, the gate judges {judged:?}"
                    );
                }
                checked += 1;
            }
        }
    }
    assert!(checked > 3000, "the sweep shrank to {checked} cases");
}

#[test]
fn two_files_named_by_one_call_are_shown_raw_and_both_are_judged() {
    for input in [
        json!({"file_path": INSIDE, "path": OUTSIDE, "content": "x\n"}),
        json!({"path": OUTSIDE, "file_path": INSIDE, "content": "x\n"}),
        json!({"filePath": INSIDE, "filepath": OUTSIDE, "oldString": "a", "newString": "b"}),
        json!({"file_path": INSIDE, "movePath": OUTSIDE, "content": "x\n"}),
    ] {
        let r = rendered("edit", &input);
        let v = view_of(&r);
        assert_eq!(v["view"], "raw", "{input}");
        assert_eq!(v["note"], MORE_THAN_ONE_FILE, "{input}");
        assert_eq!(v["input"], input, "both paths stay visible");
        assert_eq!(
            r.kind, None,
            "a call that cannot be read is not reclassified"
        );
        let judged = risk(&r.asked, None, &WorkspaceRoots::default());
        assert!(
            judged.reasons.iter().any(|r| r.code == "outside_workspace"),
            "the file outside the workspace is judged: {input}"
        );
    }
}

#[test]
fn one_file_under_two_keys_is_one_file() {
    let v = view(
        "edit",
        json!({"file_path": INSIDE, "path": INSIDE, "content": "x\n"}),
    );
    assert_eq!(v["view"], "diff");
    assert_eq!(v["files"][0]["path"], INSIDE);
}

#[test]
fn a_patch_beside_a_path_for_another_file_is_shown_raw() {
    let patch = "--- a/y.rs\n+++ b/y.rs\n@@ -1 +1 @@\n-a\n+b\n";
    let v = view("edit", json!({"path": INSIDE, "patch": patch}));
    assert_eq!(v["view"], "raw");
    assert_eq!(v["note"], MORE_THAN_ONE_FILE);
}

#[test]
fn a_patch_that_spells_the_file_differently_is_shown_as_sent_not_matched_by_suffix() {
    // `/etc/passwd` and a patch for `passwd` are two files to a person reading a card, and the
    // same one only if the patch is applied from `/etc`: without the workspace there is no telling
    // which, so the call is shown as it came and the path it names is judged.
    let patch = "--- a/passwd\n+++ b/passwd\n@@ -1 +1 @@\n-a\n+b\n";
    let r = rendered("edit", &json!({"filepath": OUTSIDE, "diff": patch}));
    assert_eq!(view_of(&r)["view"], "raw");
    let judged = risk(&r.asked, None, &WorkspaceRoots::default());
    assert!(judged.reasons.iter().any(|r| r.code == "outside_workspace"));
}

#[test]
fn a_replacement_and_whole_content_in_one_input_are_shown_raw() {
    // Claude Code's `Write` and `Edit` are different tools: an input with both parts does not say
    // which ran, and the file ends up holding different things.
    let claude =
        json!({"file_path": INSIDE, "content": "WHOLE\n", "old_string": "a", "new_string": "b"});
    let open =
        json!({"filePath": INSIDE, "content": "WHOLE\n", "oldString": "a", "newString": "b"});
    for input in [claude, open] {
        let r = rendered("edit", &input);
        let v = view_of(&r);
        assert_eq!(v["view"], "raw", "{input}");
        assert_eq!(v["input"], input, "both parts stay visible");
        assert!(v["note"].as_str().unwrap().contains("both a replacement"));
        assert!(matches!(r.asked, Asked::Paths(ref paths) if paths.len() == 1));
    }
}

#[test]
fn a_notebook_path_beside_another_file_is_shown_raw() {
    let v = view(
        "edit",
        json!({"file_path": INSIDE, "notebook_path": OUTSIDE, "content": "x\n"}),
    );
    assert_eq!(v["view"], "raw");
}

#[test]
fn a_delete_or_read_lists_every_file_the_gate_judges() {
    for kind in ["delete", "read"] {
        let v = view(kind, json!({"file_path": INSIDE, "path": OUTSIDE}));
        let listed: Vec<&str> = v["paths"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["path"].as_str().unwrap())
            .collect();
        assert_eq!(listed, [INSIDE, OUTSIDE], "{kind}");
        assert_eq!(v["count"], 2);
    }
}

#[test]
fn a_locations_file_and_a_key_naming_another_are_both_listed() {
    let input = json!({"path": OUTSIDE});
    let locations = [Location {
        path: INSIDE.into(),
        line: None,
    }];
    let mut c = call("delete", &input);
    c.locations = &locations;
    let listed = card_paths(&render_args(&c).unwrap());
    assert_eq!(
        listed,
        BTreeSet::from([INSIDE.to_owned(), OUTSIDE.to_owned()])
    );
}

// --- Key names: what each adapter sends, and what the TRD lists --------------------------------
//
// Claude Code (`claude-agent-acp` 0.115.1 / SDK 0.3.337, as recorded): `Write {file_path, content}`,
// `Edit {file_path, old_string, new_string, replace_all?}`. OpenCode 1.19.5 (`tool/edit.ts`,
// `tool/write.ts`): `edit {filePath, oldString, newString, replaceAll?}`, `write {filePath,
// content}`; its development branch names the file `path`. No pinned adapter sends `file_text` or
// `file_content`, and the TRD's source for them was not found.

fn source_and_reason(v: &Value) -> (Option<&str>, Option<&str>) {
    (
        v["diff_source"].as_str(),
        v["files"][0]["exact_reason"].as_str(),
    )
}

#[test]
fn every_key_a_pinned_adapter_names_a_write_by_is_a_parsed_write() {
    for input in [
        json!({"file_path": INSIDE, "content": "x\n"}),
        json!({"filePath": INSIDE, "content": "x\n"}),
        json!({"path": INSIDE, "content": "x\n"}),
        json!({"filepath": INSIDE, "content": "x\n"}),
    ] {
        let v = view("edit", input.clone());
        assert_eq!(
            source_and_reason(&v),
            (Some("agent_parser"), Some("base_unread")),
            "{input}"
        );
        assert_eq!(v["files"][0]["op"], "add");
        assert_eq!(v["files"][0]["path"], INSIDE);
    }
}

#[test]
fn every_key_a_pinned_adapter_names_an_edit_by_is_a_parsed_snippet() {
    for input in [
        json!({"file_path": INSIDE, "old_string": "a", "new_string": "b"}),
        json!({"filePath": INSIDE, "oldString": "a", "newString": "b"}),
        json!({"path": INSIDE, "oldString": "a", "newString": "b"}),
        json!({"filepath": INSIDE, "oldString": "a", "newString": "b"}),
        json!({"path": INSIDE, "old_string": "a", "new_string": "b"}),
    ] {
        let v = view("edit", input.clone());
        assert_eq!(
            source_and_reason(&v),
            (Some("agent_parser"), Some("snippet_only")),
            "{input}"
        );
        assert_eq!(v["files"][0]["op"], "modify");
    }
}

#[test]
fn a_content_key_no_pinned_adapter_sends_is_shown_raw_not_guessed() {
    for input in [
        json!({"file_path": INSIDE, "file_text": "x\n"}),
        json!({"file_path": INSIDE, "file_content": "x\n"}),
        json!({"path": INSIDE, "file_text": "x\n"}),
        json!({"path": INSIDE, "file_content": "x\n"}),
    ] {
        let v = view("edit", input.clone());
        assert_eq!(v["view"], "raw", "{input}");
        assert_eq!(v["input"], input);
        assert_eq!(v["note"], "No diff could be built.");
    }
}

#[test]
fn a_path_and_content_on_a_call_tagged_other_is_not_claimed_as_a_local_edit() {
    // An MCP `write_file {path, content}` is `other`; its target may not be a local file.
    let v = view("other", json!({"path": INSIDE, "content": "x\n"}));
    assert_eq!(v["view"], "raw");
}

#[test]
fn keys_the_gate_never_reads_name_no_file() {
    for key in ["file", "filename", "target_file"] {
        let v = view("edit", json!({ key: OUTSIDE, "content": "x\n" }));
        assert_eq!(v["view"], "raw", "{key}");
        assert_eq!(v["input"][key], OUTSIDE, "the person still sees it");
    }
}

// --- replace_all -------------------------------------------------------------------------------

const THREE_PLACES: &str = "a\nb\na\nc\na\n";

fn replaces_a(input: Value, diffs: &[AcpDiff]) -> FileDiff {
    let mut c = call("edit", &input);
    c.diffs = diffs;
    let Some(Rendered {
        view: ArgsView::Diff(diff),
        ..
    }) = render_args(&c)
    else {
        panic!("a diff view for {input}");
    };
    diff.files.into_iter().next().unwrap()
}

fn claude_edit(replace_all: Option<bool>) -> Value {
    let mut input = json!({"file_path": INSIDE, "old_string": "a", "new_string": "X"});
    if let Some(all) = replace_all {
        input["replace_all"] = json!(all);
    }
    input
}

fn as_the_adapter_sends_it() -> Vec<AcpDiff> {
    // `claude-agent-acp` 0.115.1 (recorded): the edit's own texts as an ACP diff.
    vec![AcpDiff {
        path: INSIDE.into(),
        old_text: Some("a".into()),
        new_text: "X".into(),
    }]
}

#[test]
fn a_claude_edit_that_replaces_all_is_flagged_through_the_acp_diff() {
    let file = replaces_a(claude_edit(Some(true)), &as_the_adapter_sends_it());
    assert!(file.replace_all);
    assert!(!file.exact, "one snippet is not the whole change");
    assert_eq!(file.exact_reason, Some(ExactReason::SnippetOnly));
    assert_eq!(view_of_file(&file)["replace_all"], true);
}

#[test]
fn an_edit_that_does_not_replace_all_carries_no_flag() {
    for replace_all in [None, Some(false)] {
        let file = replaces_a(claude_edit(replace_all), &as_the_adapter_sends_it());
        assert!(!file.replace_all);
        assert!(view_of_file(&file).get("replace_all").is_none());
    }
}

fn view_of_file(file: &FileDiff) -> Value {
    serde_json::to_value(file).unwrap()
}

#[test]
fn opencodes_replace_all_is_flagged_and_only_a_boolean_counts() {
    let edit = |all: Value| json!({"filePath": INSIDE, "oldString": "a", "newString": "X", "replaceAll": all});
    assert!(replaces_a(edit(json!(true)), &[]).replace_all);
    for not_a_flag in [json!(false), json!("true"), json!(1), json!(null)] {
        assert!(
            !replaces_a(edit(not_a_flag.clone()), &[]).replace_all,
            "{not_a_flag}"
        );
    }
}

#[test]
fn a_replace_all_read_against_its_file_shows_every_place_and_is_exact() {
    let file = replaces_a(claude_edit(Some(true)), &as_the_adapter_sends_it());
    let out = upgrade(&file, &FileRead::Text(THREE_PLACES.to_owned()));
    assert!(out.exact, "the hunks are the whole change");
    assert_eq!(out.exact_reason, None);
    assert_eq!((out.added, out.removed), (3, 3), "three places, not one");
    assert_eq!(out.new_text.as_deref(), Some("X\nb\nX\nc\nX\n"));
    assert_eq!(out.base_hash, Some(base_hash(THREE_PLACES)));
    assert!(
        out.replace_all,
        "the flag stays for a client that labels it"
    );
}

#[test]
fn an_edit_that_does_not_replace_all_changes_only_the_first_place() {
    let file = replaces_a(claude_edit(None), &as_the_adapter_sends_it());
    let out = upgrade(&file, &FileRead::Text(THREE_PLACES.to_owned()));
    assert_eq!((out.added, out.removed), (1, 1));
    assert_eq!(out.new_text.as_deref(), Some("X\nb\na\nc\na\n"));
}

#[test]
fn a_replace_all_whose_text_is_not_in_the_file_stays_approximate_and_flagged() {
    let file = replaces_a(claude_edit(Some(true)), &as_the_adapter_sends_it());
    let out = upgrade(&file, &FileRead::Text("nothing here\n".to_owned()));
    assert!(!out.exact);
    assert_eq!(out.exact_reason, Some(ExactReason::FuzzyMatch));
    assert!(out.replace_all);
}

#[test]
fn an_unread_replace_all_is_approximate_and_says_every_occurrence() {
    let file = replaces_a(claude_edit(Some(true)), &as_the_adapter_sends_it());
    for read in [FileRead::Unreadable, FileRead::Missing] {
        let out = upgrade(&file, &read);
        assert!(!out.exact);
        assert_eq!(out.exact_reason, Some(ExactReason::FileUnreadable));
        assert!(out.replace_all);
    }
}

#[test]
fn a_replace_all_matches_the_text_the_agent_sent_not_its_lines() {
    // `old_string` is "a\n": the line "ab" holds an "a" but not that text. Matching on lines would
    // change it too and call the result exact.
    let edit =
        json!({"file_path": INSIDE, "old_string": "a\n", "new_string": "X\n", "replace_all": true});
    let diffs = [AcpDiff {
        path: INSIDE.into(),
        old_text: Some("a\n".into()),
        new_text: "X\n".into(),
    }];
    let file = replaces_a(edit, &diffs);
    let out = upgrade(&file, &FileRead::Text("a\nab\na\n".to_owned()));
    assert!(out.exact);
    assert_eq!(out.new_text.as_deref(), Some("X\nab\nX\n"));
}

#[test]
fn the_gate_and_the_card_agree_on_replace_all() {
    for all in [Some(true), Some(false), None] {
        let input = claude_edit(all);
        let Some(Operation::ReplaceInFile { all: gate_all, .. }) = operation_of(&input) else {
            panic!("the gate reads {input} as a replacement");
        };
        let card_all = replaces_a(input, &[]).replace_all;
        assert_eq!(card_all, gate_all, "replace_all {all:?}");
    }
}

#[test]
fn the_copy_a_client_gets_keeps_the_flag_and_never_the_agents_raw_texts() {
    let file = replaces_a(claude_edit(Some(true)), &as_the_adapter_sends_it());
    let shown = bounded(&[file], None);
    let wire = view_of_file(&shown[0]);
    assert_eq!(wire["replace_all"], true);
    assert!(wire.get("snippets").is_none());
}

// --- A `*** Begin Patch` in a field no agent is known to use -----------------------------------

const BEGIN_PATCH: &str = "*** Begin Patch\n*** Update File: x.rs\n@@\n-a\n+b\n*** End Patch";

#[test]
fn a_begin_patch_in_the_input_of_an_other_call_reaches_the_shape_guess() {
    let input = json!({ "input": BEGIN_PATCH });
    let r = rendered("other", &input);
    let v = view_of(&r);
    assert_eq!(v["diff_source"], "shape_guess");
    assert_eq!(v["files"][0]["path"], "x.rs");
    assert_eq!(v["files"][0]["op"], "modify");
    assert_eq!(v["files"][0]["exact"], false);
    assert_eq!(v["files"][0]["exact_reason"], "inferred_from_keys");
    assert_eq!(r.kind, Some("edit"));
}

#[test]
fn a_begin_patch_names_each_file_it_adds_removes_and_moves() {
    let patch = "*** Begin Patch\n*** Add File: new.rs\n+fn main() {}\n*** Delete File: old.rs\n*** Update File: from.rs\n*** Move to: to.rs\n@@\n-a\n+b\n*** End Patch";
    let v = view("other", json!({ "patch_input": patch }));
    let files: Vec<(&str, &str)> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["op"].as_str().unwrap(), f["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        files,
        [("add", "new.rs"), ("delete", "old.rs"), ("move", "to.rs")]
    );
    assert_eq!(v["files"][2]["old_path"], "from.rs");
}

// --- Codex 0.16.0's own event ------------------------------------------------------------------

#[test]
fn codex_0_16_patch_event_is_a_diff_whatever_the_object_form_of_a_patch() {
    // `codex-acp` 0.16.0 `thread.rs` `patch_approval`/`start_patch_apply`: `rawInput` is the
    // serialized codex-protocol event (`changes: {path: {type: add|delete|update, ...}}`), with no
    // `patch` text and no `patch.format` object; the diffs are its ACP `content`. Read from the
    // source, not recorded.
    let event = json!({
        "call_id": "call_1", "turn_id": "t1", "auto_approved": false,
        "changes": {
            "/workspace/new.rs": {"type": "add", "content": "fn main() {}\n"},
            "/workspace/old.rs": {"type": "delete", "content": "gone\n"},
            "/workspace/up.rs": {"type": "update",
                "unified_diff": "@@ -1,2 +1,2 @@\n a\n-b\n+c\n", "move_path": "/workspace/moved.rs"}
        }
    });
    let v = view("edit", event);
    assert_eq!(v["diff_source"], "agent_parser");
    let mut files: Vec<(&str, &str)> = v["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| (f["op"].as_str().unwrap(), f["path"].as_str().unwrap()))
        .collect();
    files.sort_unstable();
    assert_eq!(
        files,
        [
            ("add", "/workspace/new.rs"),
            ("delete", "/workspace/old.rs"),
            ("move", "/workspace/moved.rs")
        ]
    );
}
