//! The card against recordings of real adapters.
//!
//! `tests/fixtures/adapter_captures/<adapter>/<scenario>.json` hold the frames each pinned adapter
//! really sent for a file change (see that directory's README for what ran, where, and how to
//! record them again). Each is replayed here through the same [`EventStream`] the server uses, and
//! what a client is left with is checked, so a change in what an adapter sends fails here and not in
//! the UI. Nothing in this file runs Docker, an adapter or a model.

use std::path::Path;

use nasiko_acp_client::sdk::schema::v1::SessionUpdate;
use serde_json::Value;

use super::*;
use crate::coding::events::EventStream;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/adapter_captures"
);

/// What a stored capture must name about where it came from.
const PROVENANCE_FIELDS: [&str; 7] = [
    "adapter",
    "adapter_package",
    "recorded",
    "recorder",
    "rerecord",
    "model",
    "agent_info",
];

/// Strings a checked-in capture must never hold: the machine, its owner, a credential.
const FORBIDDEN: [&str; 9] = [
    "/Users/",
    "/home/",
    "hitika",
    "nasiko.com",
    "sk-",
    "Bearer ",
    "host.docker",
    "apiKey",
    "api_key",
];

struct Capture {
    adapter: String,
    scenario: String,
    text: String,
    doc: Value,
}

fn captures() -> Vec<Capture> {
    let mut found = Vec::new();
    for adapter in std::fs::read_dir(FIXTURES).expect("the fixtures directory") {
        let dir = adapter.unwrap().path();
        if !dir.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().is_some_and(|e| e == "json") {
                found.push(read(&path));
            }
        }
    }
    found.sort_by(|a, b| (&a.adapter, &a.scenario).cmp(&(&b.adapter, &b.scenario)));
    found
}

fn read(path: &Path) -> Capture {
    let text = std::fs::read_to_string(path).expect("a readable capture");
    Capture {
        adapter: dir_name(path.parent().unwrap()),
        scenario: path.file_stem().unwrap().to_string_lossy().into_owned(),
        doc: serde_json::from_str(&text).expect("a capture is JSON"),
        text,
    }
}

fn dir_name(path: &Path) -> String {
    path.file_name().unwrap().to_string_lossy().into_owned()
}

/// What a client is left holding for the capture's one tool call: the last `args` it was sent, and
/// the last `risk`, after every frame is replayed in the order the adapter wrote them.
fn replay(capture: &Capture) -> (Option<Value>, Option<Value>) {
    let mut stream = EventStream::new("sess".into(), "turn".into(), capture.adapter.clone());
    let (mut args, mut risk) = (None, None);
    for update in capture.doc["session_updates"].as_array().unwrap() {
        let update: SessionUpdate = serde_json::from_value(update.clone()).unwrap_or_else(|e| {
            panic!(
                "{}/{}: not an ACP update: {e}",
                capture.adapter, capture.scenario
            )
        });
        let event = match update {
            SessionUpdate::ToolCall(call) => Some(stream.tool_call(&call)),
            SessionUpdate::ToolCallUpdate(change) => stream.tool_update(&change),
            _ => None,
        };
        let Some(event) = event else { continue };
        let event = serde_json::to_value(event).unwrap();
        args = event.get("args").cloned().or(args);
        risk = event.get("risk").cloned().or(risk);
    }
    (args, risk)
}

/// One file of a card, as the checks below compare it: its operation, its file name, and why it is
/// not exact (`exact` when it is).
type Shown = (String, String, String);

fn files_of(args: &Value) -> Vec<Shown> {
    let mut files: Vec<Shown> = args["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|f| {
            (
                f["op"].as_str().unwrap().to_owned(),
                f["path"]
                    .as_str()
                    .unwrap()
                    .rsplit('/')
                    .next()
                    .unwrap()
                    .to_owned(),
                f["exact_reason"].as_str().unwrap_or("exact").to_owned(),
            )
        })
        .collect();
    files.sort();
    files
}

fn shown(op: &str, name: &str, reason: &str) -> Shown {
    (op.to_owned(), name.to_owned(), reason.to_owned())
}

/// What each recording must come out as: the diff's source, and its files. A file one adapter
/// proposes as a snippet or a write is `snippet_only` or `base_unread` until the workspace is read.
fn expected(adapter: &str, scenario: &str) -> (&'static str, Vec<Shown>) {
    let acp = "acp_diff";
    let parsed = "agent_parser";
    match (adapter, scenario) {
        (
            "claude-code",
            "edit" | "edit_replace_all" | "builtin_edit" | "builtin_edit_replace_all",
        ) => {
            let name = match scenario {
                "edit" => "edit.txt",
                "edit_replace_all" => "edit_all.txt",
                "builtin_edit" => "builtin_edit.txt",
                _ => "builtin_edit_all.txt",
            };
            (acp, vec![shown("modify", name, "snippet_only")])
        }
        // The adapter reports every `Write` as a new file (`oldText: null`), over an existing one too.
        ("claude-code", "write_new") => (acp, vec![shown("add", "write_new.txt", "base_unread")]),
        ("claude-code", "write_over_existing") => {
            (acp, vec![shown("add", "write_over.txt", "base_unread")])
        }
        ("claude-code", "builtin_write_new") => (
            acp,
            vec![shown("add", "builtin_write_new.txt", "base_unread")],
        ),
        ("codex", "apply_patch_add") => {
            (parsed, vec![shown("add", "codex_patch_add.txt", "exact")])
        }
        ("codex", "apply_patch_delete") => (
            parsed,
            vec![shown("delete", "codex_patch_delete.txt", "exact")],
        ),
        ("codex", "apply_patch_update") => (
            parsed,
            vec![shown("modify", "codex_patch_update.txt", "exact")],
        ),
        ("codex", "apply_patch_update_move") => {
            (parsed, vec![shown("move", "codex_patch_to.txt", "exact")])
        }
        ("codex", "apply_patch_multi_file") => (
            parsed,
            vec![
                shown("add", "codex_multi_new.txt", "exact"),
                shown("delete", "codex_multi_gone.txt", "exact"),
                shown("modify", "codex_multi_old.txt", "exact"),
            ],
        ),
        ("opencode", "edit") => (
            parsed,
            vec![shown("modify", "capture_edit.txt", "snippet_only")],
        ),
        ("opencode", "edit_replace_all") => (
            parsed,
            vec![shown("modify", "capture_edit_all.txt", "snippet_only")],
        ),
        ("opencode", "write_new") => (
            parsed,
            vec![shown("add", "capture_write_new.txt", "base_unread")],
        ),
        ("opencode", "write_over_existing") => (
            parsed,
            vec![shown("add", "capture_write_over.txt", "base_unread")],
        ),
        ("opencode", "apply_patch_add") => {
            (parsed, vec![shown("add", "capture_patch_add.txt", "exact")])
        }
        ("opencode", "apply_patch_delete") => (
            parsed,
            vec![shown("delete", "capture_patch_delete.txt", "base_unread")],
        ),
        ("opencode", "apply_patch_update") => (
            parsed,
            vec![shown("modify", "capture_patch_update.txt", "snippet_only")],
        ),
        ("opencode", "apply_patch_update_move") => (
            parsed,
            vec![shown("move", "capture_patch_to.txt", "snippet_only")],
        ),
        ("opencode", "apply_patch_multi_file") => (
            parsed,
            vec![
                shown("add", "capture_multi_new.txt", "exact"),
                shown("delete", "capture_multi_gone.txt", "base_unread"),
                shown("modify", "capture_multi_old.txt", "snippet_only"),
            ],
        ),
        other => panic!("{other:?} is a capture with no expectation: say what its card must be"),
    }
}

#[test]
fn every_capture_says_what_recorded_it() {
    for capture in captures() {
        let provenance = &capture.doc["provenance"];
        for field in PROVENANCE_FIELDS {
            assert!(
                !provenance[field].is_null(),
                "{}/{}: provenance has no {field}",
                capture.adapter,
                capture.scenario
            );
        }
        let ran_in_an_image = provenance["image_id"]
            .as_str()
            .is_some_and(|id| id.starts_with("sha256:"));
        assert!(
            ran_in_an_image || provenance["host_install"].is_string(),
            "{}/{}: a capture names its image digest, or says it ran on the recording machine",
            capture.adapter,
            capture.scenario
        );
        assert!(
            provenance["recorded"]
                .as_str()
                .is_some_and(|d| d.len() == 10),
            "recorded is a date"
        );
    }
}

#[test]
fn no_capture_holds_what_names_a_machine_or_a_secret() {
    for capture in captures() {
        for forbidden in FORBIDDEN {
            assert!(
                !capture.text.contains(forbidden),
                "{}/{} holds {forbidden:?}",
                capture.adapter,
                capture.scenario
            );
        }
    }
}

#[test]
fn the_captures_are_the_ones_the_readme_lists() {
    let count = |adapter: &str| captures().iter().filter(|c| c.adapter == adapter).count();
    assert_eq!(
        (count("opencode"), count("claude-code"), count("codex")),
        (9, 8, 5),
        "a capture was added or removed: update the README table and `expected`"
    );
}

#[test]
fn every_capture_is_the_card_its_adapters_shape_gets() {
    for capture in captures() {
        let (args, _) = replay(&capture);
        let args =
            args.unwrap_or_else(|| panic!("{}/{}: no card", capture.adapter, capture.scenario));
        let name = format!("{}/{}", capture.adapter, capture.scenario);
        if capture.scenario == "builtin_notebook_edit" {
            // Claude Code's `NotebookEdit` sends a cell's text, not a diff.
            assert_eq!(args["view"], "raw", "{name}");
            assert_eq!(
                args["note"], "Notebook cell edit: no diff for notebooks.",
                "{name}"
            );
            continue;
        }
        let (source, files) = expected(&capture.adapter, &capture.scenario);
        assert_eq!(args["view"], "diff", "{name}: {args}");
        assert_eq!(args["diff_source"], source, "{name}");
        assert_eq!(files_of(&args), files, "{name}");
    }
}

#[test]
fn a_move_shows_the_file_it_moves_from() {
    // The ACP diff Codex sends names only the new path; the card must still say what is removed.
    for capture in captures()
        .iter()
        .filter(|c| c.scenario == "apply_patch_update_move")
    {
        let (args, risk) = replay(capture);
        let file = &args.unwrap()["files"][0];
        assert_eq!(file["op"], "move", "{}", capture.adapter);
        assert!(
            file["old_path"]
                .as_str()
                .is_some_and(|p| p.ends_with("_from.txt")),
            "{}: {file}",
            capture.adapter
        );
        assert!(risk.is_some(), "{}: the call is judged", capture.adapter);
    }
}

#[test]
fn a_replace_all_is_flagged_in_every_adapters_capture_and_only_there() {
    for capture in captures() {
        let (args, _) = replay(&capture);
        let Some(args) = args.filter(|a| a["view"] == "diff") else {
            continue;
        };
        let flagged = args["files"][0].get("replace_all") == Some(&Value::Bool(true));
        assert_eq!(
            flagged,
            capture.scenario.ends_with("replace_all"),
            "{}/{}",
            capture.adapter,
            capture.scenario
        );
    }
}

/// The last `rawInput` a capture's updates sent for its call: the first frame's is `{}`.
fn final_raw_input(capture: &Capture) -> Value {
    capture.doc["session_updates"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|u| u.get("rawInput"))
        .filter(|raw| raw.as_object().is_some_and(|o| !o.is_empty()))
        .next_back()
        .cloned()
        .expect("a call with an input")
}

#[test]
fn reading_the_file_gives_the_diff_opencode_computed_for_a_replace_all() {
    // OpenCode's permission request carries the change it will make, computed by the tool: the
    // file before and after, all three places. The card's own upgrade, from the input alone and
    // the file as read, must arrive at the same file.
    let capture = captures()
        .into_iter()
        .find(|c| (c.adapter.as_str(), c.scenario.as_str()) == ("opencode", "edit_replace_all"))
        .expect("the capture");
    let whole = &capture.doc["permission_requests"][0]["toolCall"]["content"][0];
    let (before, after) = (
        whole["oldText"].as_str().unwrap(),
        whole["newText"].as_str().unwrap(),
    );
    let input = final_raw_input(&capture);
    let call = CallInput {
        kind: "edit",
        name: None,
        title: None,
        raw_input: Some(&input),
        diffs: &[],
        meta: None,
        locations: &[],
        schema: None,
    };
    let Some(Rendered {
        view: ArgsView::Diff(diff),
        ..
    }) = render_args(&call)
    else {
        panic!("a diff");
    };
    let proposed = &diff.files[0];
    assert!(proposed.replace_all && !proposed.exact);
    let made_exact = upgrade(proposed, &FileRead::Text(before.to_owned()));
    assert!(made_exact.exact, "{made_exact:?}");
    assert_eq!(made_exact.new_text.as_deref(), Some(after));
    assert_eq!((made_exact.added, made_exact.removed), (3, 3));
}
