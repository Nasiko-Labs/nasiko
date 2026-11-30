//! Turning a tool call's raw input into a view: per-agent parsers for the agents Nasiko runs,
//! a guess from the input's shape, and the command, fetch, path and form views.
//!
//! Agents are told apart by their key names, not by which agent sent the call: Claude Code
//! uses `file_path`/`old_string`, OpenCode `filePath`/`oldString`, Codex a `changes` map.

use serde_json::{Map, Value};

use super::diff::{self, line_hunks, written};
use super::mask::{self, is_secret_name, note};
use super::{
    ARG_CAP, Asked, CommandView, EnvChange, ExactReason, FetchView, FileDiff, FileOp, FormField,
    FormView, LIST_CAP, MASK, PREVIEW_CHARS, PathsOp, PathsView, TEXT_CAP, cut,
};
use crate::coding::events::Location;

/// What a per-agent parser made of a call.
pub(super) enum Parsed {
    Diff(Vec<FileDiff>),
    /// A tool the parser knows has no better view, and why.
    Raw(&'static str),
}

/// Keys that name the one file a call works on.
const PATH_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "path",
    "file",
    "filename",
    "target_file",
];
/// Shells whose `-c` script is the real command.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "fish"];

fn text<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

/// A known agent's edit tools.
pub(super) fn agent(kind: &str, input: &Value) -> Option<Parsed> {
    let obj = input.as_object()?;
    claude_code(obj)
        .or_else(|| opencode(obj))
        .or_else(|| codex(obj))
        .filter(|_| kind != "read" && kind != "search")
}

/// Claude Code: `Edit`, `MultiEdit`, `Write`, `NotebookEdit`.
fn claude_code(obj: &Map<String, Value>) -> Option<Parsed> {
    if obj.contains_key("notebook_path") && obj.contains_key("new_source") {
        return Some(Parsed::Raw("Notebook cell edit: no diff for notebooks."));
    }
    let path = text(obj, &["file_path"])?;
    if let Some(edits) = obj.get("edits").and_then(Value::as_array) {
        let hunks = edits
            .iter()
            .filter_map(|e| {
                let old = e.get("old_string")?.as_str()?;
                let new = e.get("new_string")?.as_str()?;
                Some(line_hunks(old, new, false))
            })
            .flatten()
            .collect();
        let file = FileDiff::new(FileOp::Modify, path)
            .with_hunks(hunks)
            .inexact(ExactReason::SnippetOnly);
        return Some(Parsed::Diff(vec![file]));
    }
    if let (Some(old), Some(new)) = (text(obj, &["old_string"]), text(obj, &["new_string"])) {
        return Some(Parsed::Diff(vec![snippet(path, old, new)]));
    }
    let content = text(obj, &["content"])?;
    Some(Parsed::Diff(vec![written(path, content)]))
}

/// OpenCode: `edit` (with `replaceAll`, and `movePath` for a move), `write`, `patch`.
fn opencode(obj: &Map<String, Value>) -> Option<Parsed> {
    if let Some(patch) =
        text(obj, &["patchText", "patch_text"]).filter(|p| diff::looks_apply_patch(p))
    {
        let files = diff::parse_apply_patch(patch);
        return (!files.is_empty()).then_some(Parsed::Diff(files));
    }
    if let (Some(old), Some(new)) = (text(obj, &["oldString"]), text(obj, &["newString"])) {
        let path = text(obj, &["filePath", "path"])?;
        let mut file = snippet(path, old, new);
        if let Some(to) = text(obj, &["movePath"]) {
            file.op = FileOp::Move;
            file.old_path = Some(std::mem::replace(&mut file.path, to.to_owned()));
        }
        return Some(Parsed::Diff(vec![file]));
    }
    let path = text(obj, &["filePath"])?;
    let content = text(obj, &["content"])?;
    Some(Parsed::Diff(vec![written(path, content)]))
}

/// Codex v1: a `changes` map of path to `add`, `delete` or `update`, tagged either way serde
/// writes an enum (`{"add": {…}}` or `{"type": "add", …}`). v2's `patch` is read before this.
fn codex(obj: &Map<String, Value>) -> Option<Parsed> {
    let changes = obj.get("changes")?.as_object()?;
    let files: Vec<FileDiff> = changes
        .iter()
        .filter_map(|(path, change)| codex_change(path, change))
        .collect();
    (!files.is_empty()).then_some(Parsed::Diff(files))
}

fn codex_change(path: &str, change: &Value) -> Option<FileDiff> {
    let (tag, body) = match change.get("type").and_then(Value::as_str) {
        Some(tag) => (tag, change),
        None => {
            let (tag, body) = change.as_object()?.iter().next()?;
            (tag.as_str(), body)
        }
    };
    let content = body.get("content").and_then(Value::as_str);
    match tag {
        "add" => {
            let content = content?;
            let mut file =
                FileDiff::new(FileOp::Add, path).with_hunks(line_hunks("", content, true));
            if content.len() <= TEXT_CAP {
                file.new_text = Some(content.to_owned());
            }
            Some(file)
        }
        "delete" => {
            let file = FileDiff::new(FileOp::Delete, path).with_hunks(line_hunks(
                content.unwrap_or_default(),
                "",
                true,
            ));
            Some(match content {
                Some(_) => file,
                None => file.inexact(ExactReason::BaseUnread),
            })
        }
        "update" => {
            let patch = body
                .get("unified_diff")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut file = diff::parse_unified(patch, Some(path))
                .pop()
                .unwrap_or_else(|| FileDiff::new(FileOp::Modify, path));
            if let Some(to) = body.get("move_path").and_then(Value::as_str) {
                file.op = FileOp::Move;
                file.old_path = Some(path.to_owned());
                to.clone_into(&mut file.path);
            }
            Some(file)
        }
        _ => None,
    }
}

/// An edit given only as the old and new snippet: real lines, unknown line numbers.
fn snippet(path: &str, old: &str, new: &str) -> FileDiff {
    FileDiff::new(FileOp::Modify, path)
        .with_hunks(line_hunks(old, new, false))
        .inexact(ExactReason::SnippetOnly)
}

/// A diff guessed from the input's shape: a patch in any string field, an `old*`/`new*` pair,
/// or (for an edit) a path and its new content. Never exact: the keys only suggest a diff.
///
/// Its detectors are loose (a `+++ ` line and a `@@ ` line anywhere in a string), so it is not
/// asked of a call that is a command: see `render_args`.
pub(super) fn shape_guess(kind: &str, input: &Value) -> Option<Vec<FileDiff>> {
    let obj = input.as_object()?;
    let guessed = |files: Vec<FileDiff>| {
        let files: Vec<FileDiff> = files
            .into_iter()
            .map(|f| f.inexact(ExactReason::InferredFromKeys))
            .collect();
        (!files.is_empty()).then_some(files)
    };
    for value in obj.values().filter_map(Value::as_str) {
        if diff::looks_apply_patch(value) {
            return guessed(diff::parse_apply_patch(value));
        }
        if diff::looks_unified(value) {
            return guessed(diff::parse_unified(value, None));
        }
    }
    let path = text(obj, PATH_KEYS);
    let pair = |prefix: &str| {
        obj.iter()
            .filter(|(k, _)| k.to_ascii_lowercase().starts_with(prefix))
            .find_map(|(_, v)| v.as_str())
    };
    if let (Some(path), Some(old), Some(new)) = (path, pair("old"), pair("new")) {
        return guessed(vec![snippet(path, old, new)]);
    }
    let content = text(obj, &["content", "contents", "new_content", "text"]);
    match (kind, path, content) {
        ("edit", Some(path), Some(content)) => guessed(vec![written(path, content)]),
        _ => None,
    }
}

/// A shell command: an `execute` call, or an `other` one (not an MCP tool) with a `command`. The
/// view is masked and cut to fit an event; what the call asks for is the whole command.
pub(super) fn command(kind: &str, input: &Value, is_mcp: bool) -> Option<(CommandView, Asked)> {
    if kind != "execute" && (kind != "other" || is_mcp) {
        return None;
    }
    let obj = input.as_object()?;
    let given = obj.get("command").or_else(|| obj.get("cmd"))?;
    let (cmd, argv, shell) = match given {
        Value::String(cmd) => (cmd.clone(), None, None),
        Value::Array(items) => {
            let argv: Vec<String> = items
                .iter()
                .map(|v| v.as_str().map(str::to_owned))
                .collect::<Option<_>>()?;
            let (cmd, shell) = shell_script(&argv).unwrap_or_else(|| (join(&argv), None));
            (cmd, Some(argv), shell)
        }
        _ => return None,
    };
    let mut redacted = Vec::new();
    let shown = mask::mask_command(&cmd, &mut redacted);
    let argv = argv.map(|argv| {
        mask::mask_argv(argv, &mut redacted)
            .into_iter()
            .map(|arg| cut(&arg, ARG_CAP))
            .collect()
    });
    let env_changes = obj
        .get("env")
        .and_then(Value::as_object)
        .map(|env| {
            env.iter()
                .map(|(key, value)| EnvChange {
                    key: key.clone(),
                    value: if is_secret_name(key) {
                        note(&mut redacted, key);
                        MASK.to_owned()
                    } else {
                        cut(value.as_str().map_or(&value.to_string(), |s| s), ARG_CAP)
                    },
                })
                .collect()
        })
        .unwrap_or_default();
    let cwd = text(
        obj,
        &["cwd", "workdir", "working_directory", "workingDirectory"],
    )
    .map(str::to_owned);
    let view = CommandView {
        cmd: cut(&shown, ARG_CAP),
        argv,
        cwd: cwd.clone(),
        shell: shell.or_else(|| text(obj, &["shell"]).map(str::to_owned)),
        env_changes,
        redacted,
    };
    Some((view, Asked::Command { cmd, shown, cwd }))
}

/// `["bash", "-lc", "script"]` is `script` run by bash.
fn shell_script(argv: &[String]) -> Option<(String, Option<String>)> {
    let [shell, flag, script] = argv else {
        return None;
    };
    let name = shell.rsplit('/').next().unwrap_or(shell);
    let runs_script = matches!(flag.as_str(), "-c" | "-lc" | "-ic");
    (SHELLS.contains(&name) && runs_script).then(|| (script.clone(), Some(name.to_owned())))
}

/// An argument list as one shell line, quoting what needs it.
fn join(argv: &[String]) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./=:,@%+".contains(c);
    argv.iter()
        .map(|a| {
            if !a.is_empty() && a.chars().all(plain) {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A web request: a `fetch` call, or an `other` one (not an MCP tool) with an http(s) `url`.
pub(super) fn fetch(kind: &str, input: &Value, is_mcp: bool) -> Option<(FetchView, Asked)> {
    if kind != "fetch" && (kind != "other" || is_mcp) {
        return None;
    }
    let obj = input.as_object()?;
    let url = text(obj, &["url", "uri", "href"])
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))?;
    let mut redacted = Vec::new();
    let url = mask_url(url, &mut redacted);
    let body_preview = ["body", "data", "json"]
        .iter()
        .find_map(|k| obj.get(*k))
        .filter(|b| !b.is_null())
        .map(|body| {
            let mut body = body.clone();
            mask::mask_json(&mut body, &mut redacted);
            let body = body
                .as_str()
                .map_or_else(|| body.to_string(), str::to_owned);
            body.chars().take(PREVIEW_CHARS).collect()
        });
    let domain = domain(&url);
    let view = FetchView {
        method: text(obj, &["method"]).unwrap_or("GET").to_ascii_uppercase(),
        domain: domain.clone(),
        url: cut(&url, ARG_CAP),
        body_preview,
        redacted,
    };
    Some((view, Asked::Fetch { domain }))
}

/// `url` with a `user:password@` part and secret query values masked.
fn mask_url(url: &str, redacted: &mut Vec<String>) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("", url));
    let (authority, tail) = rest
        .find(['/', '?', '#'])
        .map_or((rest, ""), |i| rest.split_at(i));
    let authority = match authority.rsplit_once('@') {
        Some((_, host)) => {
            note(redacted, "userinfo");
            format!("{MASK}@{host}")
        }
        None => authority.to_owned(),
    };
    let tail = match tail.split_once('?') {
        Some((path, query)) => {
            let (query, fragment) = query
                .split_once('#')
                .map_or((query, None), |(q, f)| (q, Some(f)));
            let query: Vec<String> = query
                .split('&')
                .map(|pair| match pair.split_once('=') {
                    Some((name, value)) if is_secret_name(name) && !value.is_empty() => {
                        note(redacted, name);
                        format!("{name}={MASK}")
                    }
                    _ => pair.to_owned(),
                })
                .collect();
            let fragment = fragment.map(|f| format!("#{f}")).unwrap_or_default();
            format!("{path}?{}{fragment}", query.join("&"))
        }
        None => tail.to_owned(),
    };
    format!("{scheme}://{authority}{tail}")
}

/// The host of an http(s) URL, without user info or port.
fn domain(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = host.split(':').next()?;
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// The files a read, search, delete or move works on, from the call's locations or its input.
/// The view lists the first [`LIST_CAP`]; what the call asks for is all of them.
pub(super) fn paths(
    kind: &str,
    input: &Value,
    locations: &[Location],
) -> Option<(PathsView, Asked)> {
    let op = match kind {
        "read" => PathsOp::Read,
        "search" => PathsOp::Search,
        "delete" => PathsOp::Delete,
        "move" => PathsOp::Move,
        _ => return None,
    };
    let obj = input.as_object();
    let mut list: Vec<Location> = if locations.is_empty() {
        obj.map(|o| paths_in(o, op)).unwrap_or_default()
    } else {
        locations.to_vec()
    };
    let query = obj
        .filter(|_| op == PathsOp::Search)
        .and_then(|o| text(o, &["pattern", "query", "regex", "glob", "q"]))
        .map(|q| cut(q, ARG_CAP));
    if list.is_empty() && query.is_none() {
        return None;
    }
    let count = list.len();
    let asked = Asked::paths(op, list.iter().map(|l| l.path.as_str()));
    list.truncate(LIST_CAP);
    let view = PathsView {
        op,
        paths: list,
        count,
        query,
        matches: None,
        redacted: Vec::new(),
    };
    Some((view, asked))
}

fn paths_in(obj: &Map<String, Value>, op: PathsOp) -> Vec<Location> {
    let at = |path: &str| Location {
        path: path.to_owned(),
        line: None,
    };
    if op == PathsOp::Move {
        let from = text(obj, &["source", "from", "old_path", "oldPath", "src"]);
        let to = text(obj, &["destination", "to", "new_path", "newPath", "dest"]);
        return from.into_iter().chain(to).map(at).collect();
    }
    if let Some(list) = ["paths", "files", "file_paths"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_array))
    {
        return list.iter().filter_map(Value::as_str).map(at).collect();
    }
    let Some(path) = text(obj, PATH_KEYS).or_else(|| text(obj, &["notebook_path"])) else {
        return Vec::new();
    };
    let line = ["offset", "line", "start_line"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_u64))
        .and_then(|l| u32::try_from(l).ok())
        .filter(|_| op == PathsOp::Read);
    vec![Location {
        path: path.to_owned(),
        line,
    }]
}

/// An MCP tool's input as a form built from its `inputSchema`: required fields first, then the
/// rest given. `raw_fallback` keeps the exact input when the form can't hold it all (a key the
/// schema doesn't list, or a nested object). `None` when no field can be built.
pub(super) fn form(schema: &Value, input: &Value) -> Option<FormView> {
    let props = schema.get("properties")?.as_object()?;
    let obj = input.as_object()?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut names: Vec<&str> = required
        .iter()
        .copied()
        .filter(|n| props.contains_key(*n))
        .collect();
    names.extend(
        obj.keys()
            .map(String::as_str)
            .filter(|n| props.contains_key(*n) && !required.contains(n)),
    );

    let mut redacted = Vec::new();
    let mut fits = obj.keys().all(|k| props.contains_key(k));
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let prop = &props[name];
        let mut value = obj.get(name).cloned().unwrap_or(Value::Null);
        if nested(&value) {
            fits = false;
        }
        if is_secret_name(name) && !value.is_null() {
            note(&mut redacted, name);
            value = Value::String(MASK.to_owned());
        } else {
            mask::mask_json(&mut value, &mut redacted);
            if let Value::String(s) = &value {
                value = Value::String(cut(s, ARG_CAP));
            }
        }
        let options = prop.get("enum").and_then(Value::as_array).cloned();
        let field_type = if options.is_some() {
            "enum".to_owned()
        } else {
            schema_type(prop)
        };
        fields.push(FormField {
            name: name.to_owned(),
            label: prop
                .get("title")
                .and_then(Value::as_str)
                .map_or_else(|| label(name), str::to_owned),
            field_type,
            value,
            options,
            default: prop.get("default").cloned(),
            required: required.contains(&name),
        });
    }
    if fields.is_empty() {
        return None;
    }
    let raw_fallback = (!fits).then(|| {
        let mut exact = input.clone();
        mask::mask_json(&mut exact, &mut redacted);
        exact
    });
    Some(FormView {
        fields,
        raw_fallback,
        redacted,
    })
}

/// Whether a form field can't show `value` (an object, or a list of objects).
fn nested(value: &Value) -> bool {
    match value {
        Value::Object(_) => true,
        Value::Array(items) => items.iter().any(|v| v.is_object() || v.is_array()),
        _ => false,
    }
}

/// A property's JSON Schema type; the first non-null one of a list.
fn schema_type(prop: &Value) -> String {
    match prop.get("type") {
        Some(Value::String(t)) => t.clone(),
        Some(Value::Array(types)) => types
            .iter()
            .filter_map(Value::as_str)
            .find(|t| *t != "null")
            .unwrap_or("string")
            .to_owned(),
        _ => "string".to_owned(),
    }
}

/// `issue_key` → `Issue key`.
fn label(name: &str) -> String {
    let words = mask::words(name).join(" ");
    let mut chars = words.chars();
    chars
        .next()
        .map(|c| c.to_ascii_uppercase().to_string() + chars.as_str())
        .unwrap_or_default()
}
