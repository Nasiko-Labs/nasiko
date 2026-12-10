//! What a permission request will actually do, read from its `rawInput` in each harness's own
//! shape and normalized into one [`Operation`].
//!
//! The ACP `kind` on a permission request is the adapter's own label, and the three adapters Nasiko
//! runs use it differently (checked against their source at the versions the harness images pin):
//!
//! | Harness (adapter) | Request shape | `kind` |
//! |---|---|---|
//! | Claude Code (`claude-agent-acp` 0.115.1) | `rawInput` = the tool input: `Bash {command}`, `Write {file_path, content}`, `Edit {file_path, old_string, new_string, replace_all?}`, `WebFetch {url}` | none |
//! | Codex (`@agentclientprotocol/codex-acp` 2.13) | exec: `rawInput` = `{command: "<line>", cwd}`; patch: no `rawInput`, its files in `locations` and its diffs (where each ends up) as content (`action::hides_a_destination`) | `execute` for a command, `edit` for a patch |
//! | OpenCode (1.19.5) | `rawInput` = the permission's metadata: bash `{command, cwd}`, edit/write `{filepath, diff}`, apply_patch `{files: [{filePath, type, movePath?}]}`, webfetch `{url}`, websearch `{query}` | from the permission name |
//!
//! [`Operation::action`] is what the operation amounts to for a mode. The gate takes the stricter of
//! it and the ACP kind's reading, so a request's `rawInput` can only ever make a decision stricter:
//! a shell command is an `execute` whatever the adapter labels it, while an unusual `rawInput` can
//! never loosen what the kind already says.

use std::path::PathBuf;

use nasiko_types::session_mode::Action;
use serde_json::{Map, Value};

/// The `rawInput` keys a single file path comes under: Claude Code's `file_path`, OpenCode's
/// `filepath` / `filePath`, and the plain `path` some use.
pub(crate) const PATH_KEYS: [&str; 4] = ["file_path", "filepath", "filePath", "path"];

/// What a request does, whichever harness sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Operation {
    /// Run a shell command. `line` is the command line exactly as the person is shown it.
    Command { line: String },
    /// Replace a whole file's content (Claude Code's `Write`).
    WriteFile { path: PathBuf, content: String },
    /// Search and replace in a file (Claude Code's `Edit`).
    ReplaceInFile {
        path: PathBuf,
        old: String,
        new: String,
        all: bool,
    },
    /// Change one or more files by a patch the harness applies itself (Codex's patches, OpenCode's
    /// edit, write and apply_patch).
    ChangeFiles { changes: Vec<FileChange> },
    /// Reach the network: a URL to fetch or a query to search.
    Fetch { target: String },
}

/// One file a patch changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileChange {
    pub kind: ChangeKind,
    pub path: PathBuf,
    /// Where an update moves the file, when it moves it.
    pub move_to: Option<PathBuf>,
}

/// What a patch does to one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Add,
    Update,
    Delete,
}

impl Operation {
    /// What the operation amounts to for a mode.
    pub fn action(&self) -> Action {
        match self {
            Self::Command { .. } => Action::Execute,
            Self::WriteFile { .. } | Self::ReplaceInFile { .. } => Action::Edit,
            Self::ChangeFiles { changes } => {
                if changes.iter().any(|c| c.kind == ChangeKind::Delete) {
                    Action::Delete
                } else if changes.iter().any(|c| c.move_to.is_some()) {
                    Action::Move
                } else {
                    Action::Edit
                }
            }
            Self::Fetch { .. } => Action::Fetch,
        }
    }

    /// Every path the operation touches, a move's destination included.
    pub fn paths(&self) -> Vec<PathBuf> {
        match self {
            Self::Command { .. } | Self::Fetch { .. } => Vec::new(),
            Self::WriteFile { path, .. } | Self::ReplaceInFile { path, .. } => vec![path.clone()],
            Self::ChangeFiles { changes } => changes
                .iter()
                .flat_map(|c| std::iter::once(c.path.clone()).chain(c.move_to.clone()))
                .collect(),
        }
    }
}

/// The operation a permission request's `rawInput` describes, in whichever harness's shape it
/// comes; `None` when it describes nothing this module knows.
pub fn operation_of(raw: &Value) -> Option<Operation> {
    let object = raw.as_object()?;
    command(object)
        .or_else(|| codex_patch(object))
        .or_else(|| opencode_files(object))
        .or_else(|| replace_in_file(object))
        .or_else(|| write_file(object))
        .or_else(|| opencode_diff(object))
        .or_else(|| fetch(object))
}

fn text<'a>(object: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str()
}

fn single_path(object: &Map<String, Value>) -> Option<PathBuf> {
    PATH_KEYS
        .iter()
        .find_map(|key| text(object, key))
        .map(PathBuf::from)
}

/// Claude Code's and OpenCode's `{command: "<shell line>"}`, or Codex's `{command: [argv]}`.
fn command(object: &Map<String, Value>) -> Option<Operation> {
    let line = match object.get("command")? {
        Value::String(line) => line.clone(),
        Value::Array(argv) => {
            let argv: Option<Vec<&str>> = argv.iter().map(Value::as_str).collect();
            shell_join(&argv?)
        }
        _ => return None,
    };
    Some(Operation::Command { line })
}

/// Codex's patch approval: `changes` keyed by path, each `{type: add|update|delete, move_path?}`.
fn codex_patch(object: &Map<String, Value>) -> Option<Operation> {
    let changes = object.get("changes")?.as_object()?;
    let changes = changes
        .iter()
        .map(|(path, change)| {
            let kind = match change.get("type")?.as_str()? {
                "add" => ChangeKind::Add,
                "delete" => ChangeKind::Delete,
                _ => ChangeKind::Update,
            };
            Some(FileChange {
                kind,
                path: PathBuf::from(path),
                move_to: change
                    .get("move_path")
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
            })
        })
        .collect::<Option<Vec<_>>>()?;
    (!changes.is_empty()).then_some(Operation::ChangeFiles { changes })
}

/// OpenCode's apply_patch: `files: [{filePath, type, movePath?}]`.
fn opencode_files(object: &Map<String, Value>) -> Option<Operation> {
    let files = object.get("files")?.as_array()?;
    let changes: Vec<FileChange> = files
        .iter()
        .filter_map(|file| {
            let path = file.get("filePath")?.as_str()?;
            let kind = match file.get("type").and_then(Value::as_str) {
                Some("add") => ChangeKind::Add,
                Some("delete") => ChangeKind::Delete,
                _ => ChangeKind::Update,
            };
            Some(FileChange {
                kind,
                path: PathBuf::from(path),
                move_to: file
                    .get("movePath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
            })
        })
        .collect();
    (!changes.is_empty()).then_some(Operation::ChangeFiles { changes })
}

/// Claude Code's `Edit`: `{file_path, old_string, new_string, replace_all?}`.
fn replace_in_file(object: &Map<String, Value>) -> Option<Operation> {
    let (old, new) = (text(object, "old_string")?, text(object, "new_string")?);
    Some(Operation::ReplaceInFile {
        path: single_path(object)?,
        old: old.to_owned(),
        new: new.to_owned(),
        all: object
            .get("replace_all")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

/// Claude Code's `Write`: `{file_path, content}`.
fn write_file(object: &Map<String, Value>) -> Option<Operation> {
    Some(Operation::WriteFile {
        path: single_path(object)?,
        content: text(object, "content")?.to_owned(),
    })
}

/// OpenCode's edit and write: `{filepath, diff}`.
fn opencode_diff(object: &Map<String, Value>) -> Option<Operation> {
    text(object, "diff")?;
    Some(Operation::ChangeFiles {
        changes: vec![FileChange {
            kind: ChangeKind::Update,
            path: single_path(object)?,
            move_to: None,
        }],
    })
}

/// A fetch (`{url}`) or a web search (`{query}`).
fn fetch(object: &Map<String, Value>) -> Option<Operation> {
    let target = text(object, "url").or_else(|| text(object, "query"))?;
    Some(Operation::Fetch {
        target: target.to_owned(),
    })
}

/// `argv` as one shell line, each argument quoted only when it needs it, so two different argument
/// lists never read the same.
pub fn shell_join(argv: &[&str]) -> String {
    argv.iter()
        .map(|part| {
            if !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,@%+".contains(c))
            {
                (*part).to_owned()
            } else {
                format!("'{}'", part.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn op(raw: Value) -> Operation {
        operation_of(&raw).unwrap_or_else(|| panic!("no operation in {raw}"))
    }

    // Claude Code (`claude-agent-acp` 0.115.1): rawInput is the tool input.

    #[test]
    fn claude_bash_is_a_command_line() {
        let bash = op(json!({ "command": "cargo test", "description": "Run tests" }));
        assert_eq!(
            bash,
            Operation::Command {
                line: "cargo test".into()
            }
        );
        assert_eq!(bash.action(), Action::Execute);
    }

    #[test]
    fn claude_write_and_edit_are_file_operations_on_their_path() {
        let write = op(json!({ "file_path": "/workspace/a.rs", "content": "x" }));
        assert_eq!(write.action(), Action::Edit);
        assert_eq!(write.paths(), [PathBuf::from("/workspace/a.rs")]);
        let edit = op(json!({
            "file_path": "/workspace/a.rs", "old_string": "a", "new_string": "b", "replace_all": true
        }));
        assert_eq!(
            edit,
            Operation::ReplaceInFile {
                path: "/workspace/a.rs".into(),
                old: "a".into(),
                new: "b".into(),
                all: true
            }
        );
    }

    #[test]
    fn claude_web_fetch_is_a_fetch() {
        let fetch = op(json!({ "url": "https://example.com", "prompt": "summarise" }));
        assert_eq!(fetch.action(), Action::Fetch);
    }

    // Codex's own approval event, as its earlier adapter (`@zed-industries/codex-acp` 0.16) sent it
    // as rawInput: still read, so a request in that shape is held to what it does.

    fn codex_exec(argv: Value, parsed: Value) -> Value {
        json!({
            "kind": "command", "call_id": "call_1", "turn_id": "t1", "started_at_ms": 0,
            "command": argv, "cwd": "/workspace", "parsed_cmd": parsed,
            "available_decisions": ["approved", "approved_for_session", "abort"]
        })
    }

    #[test]
    fn a_codex_exec_is_a_command_whatever_codex_parsed_it_as() {
        // Codex labels this `read` (its parser saw `cat`), but it is still a command.
        let exec = op(codex_exec(
            json!(["bash", "-lc", "cat a.txt > /etc/hosts"]),
            json!([{ "type": "read", "cmd": "cat a.txt", "name": "a.txt", "path": "a.txt" }]),
        ));
        assert_eq!(
            exec,
            Operation::Command {
                line: "bash -lc 'cat a.txt > /etc/hosts'".into()
            }
        );
        assert_eq!(exec.action(), Action::Execute);
    }

    #[test]
    fn a_codex_patch_names_every_file_and_its_change() {
        let patch = op(json!({
            "call_id": "p1", "turn_id": "t1", "started_at_ms": 0,
            "changes": {
                "/workspace/new.rs": { "type": "add", "content": "fn main() {}" },
                "/workspace/old.rs": { "type": "update", "unified_diff": "@@", "move_path": "/workspace/moved.rs" }
            }
        }));
        assert_eq!(patch.action(), Action::Move);
        let mut paths = patch.paths();
        paths.sort();
        assert_eq!(
            paths,
            [
                PathBuf::from("/workspace/moved.rs"),
                "/workspace/new.rs".into(),
                "/workspace/old.rs".into()
            ]
        );
        let delete = op(json!({
            "call_id": "p2", "changes": { "/workspace/a.rs": { "type": "delete", "content": "x" } }
        }));
        assert_eq!(delete.action(), Action::Delete);
    }

    // OpenCode (1.19.5): rawInput is the permission's metadata.

    #[test]
    fn opencode_bash_is_a_command_line() {
        let bash = op(json!({ "command": "npm test", "cwd": "/workspace" }));
        assert_eq!(bash.action(), Action::Execute);
    }

    #[test]
    fn opencode_edit_and_write_change_their_filepath() {
        let edit = op(json!({ "filepath": "/workspace/a.ts", "diff": "--- a\n+++ b\n" }));
        assert_eq!(edit.action(), Action::Edit);
        assert_eq!(edit.paths(), [PathBuf::from("/workspace/a.ts")]);
    }

    #[test]
    fn opencode_apply_patch_names_each_file_and_any_move_or_delete() {
        let patch = op(json!({
            "filepath": "a.ts, b.ts", "diff": "...",
            "files": [
                { "filePath": "/workspace/a.ts", "relativePath": "a.ts", "type": "update", "patch": "" },
                { "filePath": "/workspace/b.ts", "relativePath": "c.ts", "type": "move", "movePath": "/workspace/c.ts" }
            ]
        }));
        assert_eq!(patch.action(), Action::Move);
        assert_eq!(patch.paths().len(), 3);
        let gone = op(json!({ "files": [{ "filePath": "/workspace/a.ts", "type": "delete" }] }));
        assert_eq!(gone.action(), Action::Delete);
    }

    #[test]
    fn opencode_webfetch_and_websearch_are_fetches() {
        assert_eq!(
            op(json!({ "url": "https://x.example" })).action(),
            Action::Fetch
        );
        assert_eq!(op(json!({ "query": "rust" })).action(), Action::Fetch);
    }

    #[test]
    fn what_no_harness_sends_is_no_operation() {
        for raw in [
            json!(null),
            json!("text"),
            json!({ "description": "x" }),
            json!({ "filepath": "/x", "parentDir": "/" }),
            json!({ "command": 3 }),
            json!({ "command": ["ok", 3] }),
            json!({ "changes": {} }),
        ] {
            assert_eq!(operation_of(&raw), None, "{raw}");
        }
    }

    #[test]
    fn argv_is_quoted_so_different_lists_never_read_the_same() {
        assert_eq!(shell_join(&["echo", "a b"]), "echo 'a b'");
        assert_ne!(
            shell_join(&["echo", "a b"]),
            shell_join(&["echo", "a", "b"])
        );
        assert_eq!(shell_join(&["echo", "it's"]), r"echo 'it'\''s'");
    }
}
