//! `render_args` by source and parser. The inputs are the shapes each agent sends today
//! (Claude Code's tool inputs, OpenCode's, Codex's `changes` and `patch`); replace them with
//! recordings from live runs as those are captured, so a format change fails here first.

use serde_json::{Value, json};

use super::*;

fn call<'a>(kind: &'a str, input: &'a Value) -> CallInput<'a> {
    CallInput {
        kind,
        name: None,
        title: None,
        raw_input: Some(input),
        diffs: &[],
        meta: None,
        locations: &[],
        schema: None,
    }
}

fn render(call: &CallInput<'_>) -> Value {
    serde_json::to_value(render_args(call).expect("a view").view).unwrap()
}

fn view(kind: &str, input: Value) -> Value {
    render(&call(kind, &input))
}

fn lines(hunk: &Value) -> Vec<(String, String)> {
    hunk["lines"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| {
            (
                l["t"].as_str().unwrap().to_owned(),
                l["s"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

fn line(t: &str, s: &str) -> (String, String) {
    (t.to_owned(), s.to_owned())
}

// --- 1. ACP diff -------------------------------------------------------------------------------

#[test]
fn an_acp_diff_is_exact_with_line_numbers_and_both_texts() {
    let diffs = [AcpDiff {
        path: "src/a.rs".into(),
        old_text: Some("a\nb\nc\n".into()),
        new_text: "a\nB\nc\n".into(),
    }];
    let input = json!({"anything": 1});
    let mut c = call("edit", &input);
    c.diffs = &diffs;
    let v = render(&c);
    assert_eq!(v["view"], "diff");
    assert_eq!(v["diff_source"], "acp_diff");
    let f = &v["files"][0];
    assert_eq!(f["op"], "modify");
    assert_eq!(f["exact"], true);
    assert!(f.get("exact_reason").is_none());
    assert_eq!(
        (f["added"].as_u64(), f["removed"].as_u64()),
        (Some(1), Some(1))
    );
    assert_eq!(f["hunks"][0]["old_start"], 1);
    assert_eq!(f["hunks"][0]["new_start"], 1);
    assert_eq!(
        lines(&f["hunks"][0]),
        [
            line("ctx", "a"),
            line("del", "b"),
            line("add", "B"),
            line("ctx", "c")
        ]
    );
    assert_eq!(f["old_text"], "a\nb\nc\n");
    assert_eq!(f["new_text"], "a\nB\nc\n");
}

#[test]
fn an_acp_diff_without_old_text_adds_a_file() {
    let diffs = [AcpDiff {
        path: "new.rs".into(),
        old_text: None,
        new_text: "fn main() {}\n".into(),
    }];
    let mut c = call("edit", &Value::Null);
    c.raw_input = None;
    c.diffs = &diffs;
    let f = &render(&c)["files"][0];
    assert_eq!(f["op"], "add");
    assert!(f["hunks"][0]["old_start"].is_null());
    assert_eq!(f["hunks"][0]["new_start"], 1);
    assert!(f.get("old_text").is_none());
}

#[test]
fn large_texts_are_left_to_the_hunks() {
    let big = "x\n".repeat(TEXT_CAP);
    let diffs = [AcpDiff {
        path: "big.txt".into(),
        old_text: Some(big.clone()),
        new_text: format!("{big}y\n"),
    }];
    let mut c = call("edit", &Value::Null);
    c.diffs = &diffs;
    let f = &render(&c)["files"][0];
    assert!(f.get("old_text").is_none() && f.get("new_text").is_none());
    assert_eq!(f["added"], 1);
}

#[test]
fn distant_changes_are_separate_hunks_and_close_ones_merge() {
    let text = |changed: &[(usize, &str)]| -> String {
        (1..=30)
            .map(|i| {
                let line = changed
                    .iter()
                    .find(|(n, _)| *n == i)
                    .map_or(i.to_string(), |(_, s)| (*s).to_owned());
                format!("{line}\n")
            })
            .collect()
    };
    let old = text(&[]);
    let far = text(&[(2, "two"), (28, "twenty-eight")]);
    let near = text(&[(2, "two"), (6, "six")]);
    let hunks = |new: &str| diff::line_hunks(&old, new, true);
    let far = hunks(&far);
    assert_eq!(far.len(), 2);
    assert_eq!(far[1].old_start, Some(25));
    assert_eq!(hunks(&near).len(), 1);
}

// --- 2. Git patch ------------------------------------------------------------------------------

const GIT_PATCH: &str = "diff --git a/src/auth.rs b/src/auth.rs
index 1..2 100644
--- a/src/auth.rs
+++ b/src/auth.rs
@@ -10,3 +10,3 @@ fn verify()
 let claims = decode()?;
-let user = find().unwrap();
+let user = find()?;
 Ok(user)
diff --git a/src/errors.rs b/src/errors.rs
new file mode 100644
--- /dev/null
+++ b/src/errors.rs
@@ -0,0 +1,2 @@
+pub enum AuthError {}
+
diff --git a/src/legacy.rs b/src/legacy.rs
deleted file mode 100644
--- a/src/legacy.rs
+++ /dev/null
@@ -1,1 +0,0 @@
-old
diff --git a/src/old_name.rs b/src/new_name.rs
similarity index 100%
rename from src/old_name.rs
rename to src/new_name.rs
";

#[test]
fn a_codex_v2_patch_is_a_git_patch_with_every_file() {
    let v = view("edit", json!({"changes": {}, "patch": GIT_PATCH}));
    assert_eq!(v["diff_source"], "git_patch");
    let files = v["files"].as_array().unwrap();
    let ops: Vec<(&str, &str)> = files
        .iter()
        .map(|f| (f["op"].as_str().unwrap(), f["path"].as_str().unwrap()))
        .collect();
    assert_eq!(
        ops,
        [
            ("modify", "src/auth.rs"),
            ("add", "src/errors.rs"),
            ("delete", "src/legacy.rs"),
            ("move", "src/new_name.rs"),
        ]
    );
    assert_eq!(files[0]["hunks"][0]["old_start"], 10);
    assert_eq!(
        (files[0]["added"].as_u64(), files[0]["removed"].as_u64()),
        (Some(1), Some(1))
    );
    assert!(files[1]["hunks"][0]["old_start"].is_null());
    assert_eq!(files[1]["added"], 2);
    assert_eq!(files[2]["removed"], 1);
    assert_eq!(files[3]["old_path"], "src/old_name.rs");
    assert!(files.iter().all(|f| f["exact"] == true));
}

#[test]
fn a_patch_in_meta_is_used_when_the_input_has_none() {
    let input = json!({"cmd": "apply"});
    let meta = json!({"diff_git_patch": GIT_PATCH});
    let mut c = call("edit", &input);
    c.meta = Some(&meta);
    assert_eq!(render(&c)["diff_source"], "git_patch");
}

#[test]
fn an_acp_diff_wins_over_a_patch() {
    let diffs = [AcpDiff {
        path: "a".into(),
        old_text: Some("1".into()),
        new_text: "2".into(),
    }];
    let input = json!({"patch": GIT_PATCH});
    let mut c = call("edit", &input);
    c.diffs = &diffs;
    assert_eq!(render(&c)["diff_source"], "acp_diff");
}

// --- 3. Agent parsers --------------------------------------------------------------------------

#[test]
fn claude_code_edit_is_a_snippet_without_line_numbers() {
    let v = view(
        "edit",
        json!({"file_path": "/workspace/src/a.rs", "old_string": "let x = f();", "new_string": "let x = f()?;"}),
    );
    assert_eq!(v["diff_source"], "agent_parser");
    let f = &v["files"][0];
    assert_eq!(
        (f["op"].as_str(), f["path"].as_str()),
        (Some("modify"), Some("/workspace/src/a.rs"))
    );
    assert_eq!(f["exact"], false);
    assert_eq!(f["exact_reason"], "snippet_only");
    assert!(f["hunks"][0]["old_start"].is_null());
    assert_eq!(
        lines(&f["hunks"][0]),
        [line("del", "let x = f();"), line("add", "let x = f()?;")]
    );
}

#[test]
fn claude_code_multi_edit_is_one_file_with_a_hunk_per_edit() {
    let v = view(
        "edit",
        json!({"file_path": "a.rs", "edits": [
            {"old_string": "a", "new_string": "b"},
            {"old_string": "c", "new_string": "d"}
        ]}),
    );
    let f = &v["files"][0];
    assert_eq!(f["hunks"].as_array().unwrap().len(), 2);
    assert_eq!(
        (f["added"].as_u64(), f["removed"].as_u64()),
        (Some(2), Some(2))
    );
}

#[test]
fn claude_code_write_adds_the_file_until_it_is_read() {
    let v = view(
        "edit",
        json!({"file_path": "t.rs", "content": "#[test]\nfn t() {}\n"}),
    );
    let f = &v["files"][0];
    assert_eq!(v["diff_source"], "agent_parser");
    assert_eq!(f["op"], "add");
    assert_eq!(f["exact_reason"], "base_unread");
    assert_eq!(f["added"], 2);
    assert_eq!(f["new_text"], "#[test]\nfn t() {}\n");
}

#[test]
fn claude_code_notebook_edit_is_raw_with_a_reason() {
    let v = view(
        "edit",
        json!({"notebook_path": "a.ipynb", "cell_id": "c-1", "new_source": "print(1)"}),
    );
    assert_eq!(v["view"], "raw");
    assert_eq!(v["note"], "Notebook cell edit: no diff for notebooks.");
}

#[test]
fn opencode_edit_write_and_move() {
    let v = view(
        "edit",
        json!({"filePath": "a.ts", "oldString": "x", "newString": "y", "replaceAll": true}),
    );
    assert_eq!(v["files"][0]["exact_reason"], "snippet_only");

    let v = view(
        "edit",
        json!({"path": "a.ts", "oldString": "x", "newString": "y", "movePath": "b.ts"}),
    );
    let f = &v["files"][0];
    assert_eq!(
        (f["op"].as_str(), f["path"].as_str(), f["old_path"].as_str()),
        (Some("move"), Some("b.ts"), Some("a.ts"))
    );

    let v = view(
        "edit",
        json!({"filePath": "n.ts", "content": "export {}\n"}),
    );
    assert_eq!(v["files"][0]["op"], "add");
}

#[test]
fn opencode_patch_has_every_file_of_the_patch() {
    let patch = "*** Begin Patch
*** Add File: docs/new.md
+# New
+text
*** Update File: src/a.ts
*** Move to: src/b.ts
@@ function f()
 keep
-old
+new
*** Delete File: src/gone.ts
*** End Patch";
    let v = view("edit", json!({"patchText": patch}));
    assert_eq!(v["diff_source"], "agent_parser");
    let files = v["files"].as_array().unwrap();
    assert_eq!(files.len(), 3);
    assert_eq!(
        (
            files[0]["op"].as_str(),
            files[0]["added"].as_u64(),
            files[0]["exact"].as_bool()
        ),
        (Some("add"), Some(2), Some(true))
    );
    assert_eq!(files[0]["hunks"][0]["new_start"], 1);
    assert_eq!(
        (
            files[1]["op"].as_str(),
            files[1]["old_path"].as_str(),
            files[1]["path"].as_str()
        ),
        (Some("move"), Some("src/a.ts"), Some("src/b.ts"))
    );
    assert_eq!(files[1]["exact_reason"], "snippet_only");
    assert_eq!(
        lines(&files[1]["hunks"][0]),
        [line("ctx", "keep"), line("del", "old"), line("add", "new")]
    );
    assert_eq!(
        (files[2]["op"].as_str(), files[2]["exact_reason"].as_str()),
        (Some("delete"), Some("base_unread"))
    );
}

#[test]
fn codex_v1_changes_in_either_tagging() {
    let v = view(
        "edit",
        json!({"changes": {
            "a.rs": {"add": {"content": "fn a() {}\n"}},
            "b.rs": {"type": "delete", "content": "x\ny\n"},
            "c.rs": {"update": {"unified_diff": "@@ -3,1 +3,1 @@\n-old\n+new\n", "move_path": "d.rs"}}
        }}),
    );
    assert_eq!(v["diff_source"], "agent_parser");
    let files = v["files"].as_array().unwrap();
    let by_path = |p: &str| files.iter().find(|f| f["path"] == p).unwrap().clone();
    assert_eq!(by_path("a.rs")["op"], "add");
    let deleted = by_path("b.rs");
    assert_eq!(
        (deleted["op"].as_str(), deleted["removed"].as_u64()),
        (Some("delete"), Some(2))
    );
    let moved = by_path("d.rs");
    assert_eq!(
        (moved["op"].as_str(), moved["old_path"].as_str()),
        (Some("move"), Some("c.rs"))
    );
    assert_eq!(moved["hunks"][0]["old_start"], 3);
    assert_eq!(moved["exact"], true);
}

// --- 4. Shape guess ----------------------------------------------------------------------------

#[test]
fn old_and_new_keys_are_a_guessed_diff() {
    let v = view(
        "other",
        json!({"file": "x.rs", "old_text": "a", "new_text": "b"}),
    );
    assert_eq!(v["diff_source"], "shape_guess");
    assert_eq!(v["files"][0]["exact_reason"], "inferred_from_keys");
    assert_eq!(v["files"][0]["path"], "x.rs");
}

#[test]
fn a_patch_in_any_field_is_a_guessed_diff() {
    let v = view(
        "other",
        json!({"input": "--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+b\n"}),
    );
    assert_eq!(v["diff_source"], "shape_guess");
    assert_eq!(v["files"][0]["path"], "x");
    assert_eq!(v["files"][0]["exact"], false);
}

#[test]
fn path_and_content_is_a_write_only_for_an_edit() {
    let input = json!({"path": "x.rs", "content": "fn main() {}"});
    assert_eq!(view("edit", input.clone())["diff_source"], "shape_guess");
    assert_eq!(view("other", input)["view"], "raw");
}

#[test]
fn a_parsed_diff_reclassifies_a_loosely_tagged_call() {
    let input = json!({"file_path": "a", "old_string": "x", "new_string": "y"});
    let r = render_args(&call("other", &input)).unwrap();
    assert_eq!(r.kind, Some("edit"));
    assert_eq!(render_args(&call("edit", &input)).unwrap().kind, None);
}

// --- 5. Command, fetch, paths, form ------------------------------------------------------------

#[test]
fn a_command_string_keeps_its_cwd_and_masks_secrets() {
    let v = view(
        "execute",
        json!({"command": "deploy --token abc", "cwd": "/workspace", "env": {"API_KEY": "k", "RUST_BACKTRACE": "1"}}),
    );
    assert_eq!(v["view"], "command");
    assert_eq!(v["cmd"], "deploy --token ••••");
    assert_eq!(v["cwd"], "/workspace");
    assert_eq!(
        v["env_changes"],
        json!([{"key": "API_KEY", "value": "••••"}, {"key": "RUST_BACKTRACE", "value": "1"}])
    );
    let mut redacted: Vec<&str> = v["redacted"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    redacted.sort_unstable();
    assert_eq!(redacted, ["API_KEY", "token"]);
}

#[test]
fn a_shell_argv_shows_its_script_and_keeps_the_list() {
    let v = view(
        "execute",
        json!({"command": ["/bin/bash", "-lc", "cargo test"], "workdir": "/workspace"}),
    );
    assert_eq!(v["cmd"], "cargo test");
    assert_eq!(v["shell"], "bash");
    assert_eq!(v["argv"], json!(["/bin/bash", "-lc", "cargo test"]));
    assert_eq!(v["cwd"], "/workspace");

    let v = view(
        "execute",
        json!({"command": ["git", "commit", "-m", "it's done"]}),
    );
    assert_eq!(v["cmd"], r"git commit -m 'it'\''s done'");
    assert_eq!(v["argv"][3], "it's done");
}

#[test]
fn a_command_tagged_other_is_reclassified_but_not_for_an_mcp_tool() {
    let input = json!({"command": "ls"});
    let r = render_args(&call("other", &input)).unwrap();
    assert!(matches!(r.view, ArgsView::Command(_)));
    assert_eq!(r.kind, Some("execute"));

    let schema = json!({"properties": {"command": {"type": "string"}}});
    let mut c = call("other", &input);
    c.schema = Some(&schema);
    let r = render_args(&c).unwrap();
    assert!(matches!(r.view, ArgsView::Form(_)), "{:?}", r.view);
    assert_eq!(r.kind, None);
}

#[test]
fn a_fetch_names_its_domain_and_masks_credentials() {
    let v = view(
        "fetch",
        json!({"url": "https://user:pw@API.example.com:8443/v1?q=1&api_key=abc", "method": "post", "body": {"name": "x", "password": "p"}}),
    );
    assert_eq!(v["view"], "fetch");
    assert_eq!(v["method"], "POST");
    assert_eq!(v["domain"], "api.example.com");
    assert_eq!(
        v["url"],
        "https://••••@API.example.com:8443/v1?q=1&api_key=••••"
    );
    assert!(v["body_preview"].as_str().unwrap().contains("••••"));
    assert!(!v["body_preview"].as_str().unwrap().contains("\"p\""));
}

#[test]
fn reads_and_searches_are_one_path_list() {
    let v = view("read", json!({"file_path": "src/a.rs", "offset": 120}));
    assert_eq!(
        v,
        json!({"view": "paths", "op": "read", "paths": [{"path": "src/a.rs", "line": 120}], "count": 1})
    );

    let v = view("search", json!({"pattern": "find_user", "path": "src"}));
    assert_eq!(
        (v["op"].as_str(), v["query"].as_str()),
        (Some("search"), Some("find_user"))
    );

    let many: Vec<String> = (0..57).map(|i| format!("f{i}.rs")).collect();
    let v = view("read", json!({"paths": many}));
    assert_eq!(v["count"], 57);
    assert_eq!(v["paths"].as_array().unwrap().len(), LIST_CAP);
}

#[test]
fn locations_are_the_paths_when_the_agent_sends_them() {
    let locations = [Location {
        path: ".env".into(),
        line: None,
    }];
    let input = json!({});
    let mut c = call("delete", &input);
    c.locations = &locations;
    let v = render(&c);
    assert_eq!(
        (v["op"].as_str(), v["paths"][0]["path"].as_str()),
        (Some("delete"), Some(".env"))
    );
}

fn linear_schema() -> Value {
    json!({
        "type": "object",
        "required": ["project", "summary"],
        "properties": {
            "project": {"type": "string", "enum": ["NAS", "ENG"], "title": "Project"},
            "summary": {"type": "string"},
            "priority": {"type": ["string", "null"], "default": "P3"},
            "api_token": {"type": "string"}
        }
    })
}

#[test]
fn an_mcp_call_is_a_form_from_its_schema() {
    let schema = linear_schema();
    let input = json!({"project": "NAS", "summary": "panic", "priority": "P2", "api_token": "t"});
    let mut c = call("other", &input);
    c.schema = Some(&schema);
    let v = render(&c);
    assert_eq!(v["view"], "form");
    let names: Vec<&str> = v["fields"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["name"].as_str().unwrap())
        .collect();
    assert_eq!(&names[..2], ["project", "summary"], "required fields first");
    let field = |n: &str| {
        v["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["name"] == n)
            .unwrap()
            .clone()
    };
    assert_eq!(field("project")["type"], "enum");
    assert_eq!(field("project")["options"], json!(["NAS", "ENG"]));
    assert_eq!(field("project")["required"], true);
    assert_eq!(field("summary")["label"], "Summary");
    assert_eq!(field("priority")["type"], "string");
    assert_eq!(field("priority")["default"], "P3");
    assert!(field("priority").get("required").is_none());
    assert_eq!(field("api_token")["value"], "••••");
    assert_eq!(v["redacted"], json!(["api_token"]));
    assert!(v.get("raw_fallback").is_none(), "every key fits the form");
}

#[test]
fn raw_fallback_only_when_the_form_cant_hold_the_input() {
    let schema = linear_schema();
    let extra = json!({"project": "NAS", "summary": "s", "hard_delete": false});
    let mut c = call("other", &extra);
    c.schema = Some(&schema);
    assert_eq!(render(&c)["raw_fallback"], extra);

    let nested = json!({"project": "NAS", "summary": {"text": "s"}});
    let mut c = call("other", &nested);
    c.schema = Some(&schema);
    assert_eq!(render(&c)["raw_fallback"], nested);
}

#[test]
fn a_form_with_no_fields_is_raw() {
    let schema = json!({"properties": {"a": {"type": "string"}}});
    let input = json!({"b": 1});
    let mut c = call("other", &input);
    c.schema = Some(&schema);
    assert_eq!(render(&c)["view"], "raw");
}

// --- 6. Raw ------------------------------------------------------------------------------------

#[test]
fn raw_input_is_masked_and_says_why() {
    let v = view("other", json!({"target": "staging", "token": "abc"}));
    assert_eq!(
        v,
        json!({"view": "raw", "input": {"target": "staging", "token": "••••"}, "note": "No parser matched.", "redacted": ["token"]})
    );
    assert!(
        view("think", json!({"thought": "hmm"}))
            .get("note")
            .is_none()
    );
}

#[test]
fn raw_input_over_the_cap_is_cut() {
    let v = view("other", json!({"blob": "x".repeat(RAW_CAP * 2)}));
    assert_eq!(v["truncated"], true);
    assert!(v["input"].as_str().unwrap().len() <= RAW_CAP + "…".len());
}

#[test]
fn binary_input_is_its_size_and_type() {
    let v = view(
        "other",
        json!({"file": "t.parquet", "data": "AAAA".repeat(256), "mimeType": "application/vnd.apache.parquet"}),
    );
    assert_eq!(
        v["binary"],
        json!({"size_bytes": 768, "mime": "application/vnd.apache.parquet"})
    );
    assert!(v["input"].get("data").is_none());
}

#[test]
fn a_call_with_no_input_and_no_diff_has_no_view() {
    let mut c = call("edit", &Value::Null);
    c.raw_input = None;
    assert!(render_args(&c).is_none());
}
