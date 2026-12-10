//! Turning a tool call's raw input into a view: per-agent parsers for the agents Nasiko runs,
//! a guess from the input's shape, and the command, fetch, path and form views.
//!
//! Agents are told apart by their key names, not by which agent sent the call: Claude Code
//! (`claude-agent-acp` 0.115.1) uses `file_path`/`old_string`/`replace_all`, OpenCode 1.19.5
//! `filePath`/`oldString`/`replaceAll`, Codex (`codex-acp` 0.16.0) a `changes` map. OpenCode's
//! development branch names the file `path`; the gate reads that key too (see [`PATH_KEYS`]).

use std::collections::HashSet;

use serde_json::{Map, Value};

use super::diff::{self, line_hunks, written};
use super::mask::{self, is_secret_name, note};
use super::{
    ARG_CAP, Asked, CommandView, EnvChange, ExactReason, FetchView, FileDiff, FileOp, FormField,
    FormView, LIST_CAP, MASK, PREVIEW_CHARS, PathsOp, PathsView, RAW_CAP, Snippet, TEXT_CAP, cut,
};
use crate::coding::events::Location;

/// What a per-agent parser made of a call.
pub(super) enum Parsed {
    Diff(Vec<FileDiff>),
    /// A tool the parser knows has no better view, and why.
    Raw(&'static str),
    /// A call whose input says two things at once, and which one the tool does is not known.
    Ambiguous(&'static str),
}

/// Why a call is shown raw when its input carries both a replacement and whole content: the tool
/// is either an edit or a write, and the input does not say which.
const REPLACEMENT_AND_CONTENT: &str = "The call carries both a replacement (old and new text) and whole content, so no single diff is shown.";

/// The keys a call names a file under. They are exactly the keys the mode gate reads from a
/// request's input (`modes/action.rs` `RAW_INPUT_PATH_KEYS`, which contains `modes/operation.rs`
/// `PATH_KEYS`), and a test holds the lists equal: a card that reads fewer keys than the gate can
/// show one file for a call the gate judged on another, and one that reads more shows a file the
/// gate never saw.
pub(super) const PATH_KEYS: &[&str] = &[
    "file_path",
    "filepath",
    "filePath",
    "path",
    "notebook_path",
    "movePath",
];
/// Of those, the keys that name the file an edit or a write works on: not a notebook, and not
/// where a file moves to.
const FILE_KEYS: &[&str] = &["file_path", "filepath", "filePath", "path"];
/// Shells whose `-c` script is the real command.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "fish"];

fn text<'a>(obj: &'a Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
}

/// A known agent's edit tools.
pub(super) fn agent(kind: &str, input: &Value) -> Option<Parsed> {
    let obj = input.as_object()?;
    if kind == "read" || kind == "search" {
        return None;
    }
    if offers_replacement_and_content(obj) {
        return Some(Parsed::Ambiguous(REPLACEMENT_AND_CONTENT));
    }
    claude_code(obj, kind)
        .or_else(|| opencode(obj, kind))
        .or_else(|| codex(obj))
}

/// Whether an edit's old and new text come with whole content for a file that names its path. The
/// same input cannot be both a search-and-replace and a write; which the tool did decides what the
/// file ends up holding, so neither is shown as if it were it.
fn offers_replacement_and_content(obj: &Map<String, Value>) -> bool {
    let replacement =
        |old: &str, new: &str| text(obj, &[old]).is_some() && text(obj, &[new]).is_some();
    let both = replacement("old_string", "new_string") || replacement("oldString", "newString");
    both && text(obj, &["content"]).is_some() && !named_paths(obj).is_empty()
}

/// The file a known agent's tool names. An agent that tagged the call `edit` may name it under any
/// key the gate reads. For any other kind (every MCP tool is `other`) only that agent's own key
/// counts: `{path, content}` is also what a remote `write_file` takes, and is not a local edit.
fn file_of<'a>(obj: &'a Map<String, Value>, kind: &str, own: &[&str]) -> Option<&'a str> {
    text(obj, if kind == "edit" { FILE_KEYS } else { own })
}

/// Claude Code: `Edit`, `MultiEdit`, `Write`, `NotebookEdit`.
fn claude_code(obj: &Map<String, Value>, kind: &str) -> Option<Parsed> {
    if obj.contains_key("notebook_path") && obj.contains_key("new_source") {
        return Some(Parsed::Raw("Notebook cell edit: no diff for notebooks."));
    }
    let path = file_of(obj, kind, &["file_path"])?;
    if let Some(edits) = obj.get("edits").and_then(Value::as_array) {
        let snippets: Vec<Snippet> = edits
            .iter()
            .filter_map(|e| {
                Some(Snippet {
                    old: e.get("old_string")?.as_str()?.to_owned(),
                    new: e.get("new_string")?.as_str()?.to_owned(),
                })
            })
            .collect();
        let hunks = snippets
            .iter()
            .flat_map(|s| line_hunks(&s.old, &s.new, false))
            .collect();
        let file = FileDiff::new(FileOp::Modify, path)
            .with_hunks(hunks)
            .with_snippets(snippets)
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
fn opencode(obj: &Map<String, Value>, kind: &str) -> Option<Parsed> {
    if let Some(patch) =
        text(obj, &["patchText", "patch_text"]).filter(|p| diff::looks_apply_patch(p))
    {
        let files = diff::parse_apply_patch(patch);
        return (!files.is_empty()).then_some(Parsed::Diff(files));
    }
    if let (Some(old), Some(new)) = (text(obj, &["oldString"]), text(obj, &["newString"])) {
        let path = file_of(obj, kind, &["filePath", "path"])?;
        let mut file = snippet(path, old, new);
        if let Some(to) = text(obj, &["movePath"]) {
            file.op = FileOp::Move;
            file.old_path = Some(std::mem::replace(&mut file.path, to.to_owned()));
        }
        return Some(Parsed::Diff(vec![file]));
    }
    let path = file_of(obj, kind, &["filePath"])?;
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

/// The files of a Codex patch call's own `changes` map. It holds what the ACP diffs Codex sends
/// beside it leave out: every hunk of an update with its line numbers (the diffs are one snippet
/// per hunk), and the move an update makes (a diff is only the file's new path).
pub(super) fn codex_changes(input: &Value) -> Option<Vec<FileDiff>> {
    match codex(input.as_object()?)? {
        Parsed::Diff(files) => Some(files),
        Parsed::Raw(_) | Parsed::Ambiguous(_) => None,
    }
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
        .with_snippets(vec![Snippet {
            old: old.to_owned(),
            new: new.to_owned(),
        }])
        .inexact(ExactReason::SnippetOnly)
}

/// The distinct non-empty files a call's input names, under any of the [`PATH_KEYS`], in key order.
fn named_paths(obj: &Map<String, Value>) -> Vec<&str> {
    let mut named: Vec<&str> = Vec::new();
    for value in PATH_KEYS.iter().filter_map(|k| obj.get(*k)?.as_str()) {
        if !value.is_empty() && !named.contains(&value) {
            named.push(value);
        }
    }
    named
}

/// [`named_paths`] of a call's input, owned.
pub(super) fn named_paths_of(input: &Value) -> Vec<String> {
    input.as_object().map_or_else(Vec::new, |obj| {
        named_paths(obj).into_iter().map(str::to_owned).collect()
    })
}

/// Whether the call's input names a file that none of `files` is (or moves from): a second path
/// key with another value, or a path beside a patch for a different file. A diff built from such
/// a call would show one file while the call touches another.
pub(super) fn names_a_path_the_diff_leaves_out(input: &Value, files: &[FileDiff]) -> bool {
    let Some(obj) = input.as_object() else {
        return false;
    };
    named_paths(obj).into_iter().any(|named| {
        !files
            .iter()
            .any(|f| f.path == named || f.old_path.as_deref() == Some(named))
    })
}

/// Whether the call's input says its edit replaces every occurrence of the old text: Claude
/// Code's `replace_all` or OpenCode's `replaceAll`, as a JSON `true` (the gate reads no other).
pub(super) fn replaces_all(input: &Value) -> bool {
    ["replace_all", "replaceAll"]
        .iter()
        .any(|key| input.get(*key) == Some(&Value::Bool(true)))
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
    let path = text(obj, FILE_KEYS);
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

/// A shell command: an `execute` call, or an `other` one with a `command`. The view is masked and
/// cut to fit an event; what the call asks for is the whole command. (An MCP tool's arguments are
/// never read as one: `render_args` does not ask.)
pub(super) fn command(kind: &str, input: &Value) -> Option<(CommandView, Asked)> {
    if kind != "execute" && kind != "other" {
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

/// A web request: a `fetch` call, or an `other` one with an http(s) `url`. (An MCP tool's
/// arguments are never read as one: `render_args` does not ask.)
pub(super) fn fetch(kind: &str, input: &Value) -> Option<(FetchView, Asked)> {
    if kind != "fetch" && kind != "other" {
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
    // Every file the gate judges is listed: the agent's locations, then any more the input names.
    let mut list: Vec<Location> = locations.to_vec();
    for named in obj.map(|o| paths_in(o, op)).unwrap_or_default() {
        if !list.iter().any(|l| l.path == named.path) {
            list.push(named);
        }
    }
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
    let mut found: Vec<Location> = Vec::new();
    if op == PathsOp::Move {
        let from = text(obj, &["source", "from", "old_path", "oldPath", "src"]);
        let to = text(obj, &["destination", "to", "new_path", "newPath", "dest"]);
        found.extend(from.into_iter().chain(to).map(at));
    } else if let Some(list) = ["paths", "files", "file_paths"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_array))
    {
        found.extend(list.iter().filter_map(Value::as_str).map(at));
    }
    // The keys the gate reads too: a call can name a file there beside, or instead of, a list.
    let named = named_paths(obj);
    let line = ["offset", "line", "start_line"]
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_u64))
        .and_then(|l| u32::try_from(l).ok())
        .filter(|_| op == PathsOp::Read && found.is_empty() && named.len() == 1);
    found.extend(named.into_iter().map(|path| Location {
        path: path.to_owned(),
        line,
    }));
    found
}

/// Most fields a form lists (TECH-2026-019 §8 caps a list at 20); [`FormView::truncated`] says
/// when it left some out.
const FORM_FIELDS: usize = LIST_CAP;
/// Longest text the schema itself supplies (a title, a type, an `enum` value, a default), in
/// bytes. It is written by an MCP server, possibly an untrusted one, so it is held far below the
/// cap on what the agent sent.
const SCHEMA_TEXT_CAP: usize = 256;

/// An MCP tool's input as a form built from its `inputSchema`: required fields first, then the
/// rest given, at most [`FORM_FIELDS`] of them. The schema is server-supplied text, so what a form
/// copies out of it (names, titles, `enum` values, defaults) is masked and bounded as the agent's
/// own values are; a form that was cut says so. `raw_fallback` keeps the exact input, masked and
/// cut like a raw view, when the form can't hold all of it (a key the schema doesn't list, a
/// nested object, a field left out). `None` when no field can be built.
pub(super) fn form(schema: &Value, input: &Value) -> Option<FormView> {
    let props = schema.get("properties")?.as_object()?;
    let given = input.as_object()?;
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let (names, left_out) = field_names(props, &required, given);

    let required_names: HashSet<&str> = required.iter().copied().collect();
    let mut notes = Notes {
        trimmed: left_out,
        ..Notes::default()
    };
    let mut fits = !left_out && given.keys().all(|k| props.contains_key(k));
    let mut fields = Vec::with_capacity(names.len());
    for name in names {
        let value = given.get(name);
        fits &= !value.is_some_and(nested);
        let required = required_names.contains(name);
        fields.push(FormField::of(
            name,
            &props[name],
            value,
            required,
            &mut notes,
        ));
    }
    if fields.is_empty() {
        return None;
    }
    let raw_fallback = (!fits).then(|| {
        let mut exact = input.clone();
        mask::mask_json(&mut exact, &mut notes.redacted);
        limit_json(exact, RAW_CAP, &mut notes)
    });
    Some(FormView {
        fields,
        raw_fallback,
        redacted: notes.redacted,
        truncated: notes.trimmed.then_some(true),
    })
}

/// What a form says of itself while it is built: the names it masked, and whether it was cut.
#[derive(Default)]
struct Notes {
    redacted: Vec<String>,
    trimmed: bool,
}

/// The fields a form lists: those the schema requires, then those the call gives, each once, at
/// most [`FORM_FIELDS`]; and whether others were left out.
fn field_names<'a>(
    props: &Map<String, Value>,
    required: &[&'a str],
    given: &'a Map<String, Value>,
) -> (Vec<&'a str>, bool) {
    let is_required = |name: &str| required.contains(&name);
    let listed = required
        .iter()
        .copied()
        .filter(|name| props.contains_key(*name))
        .chain(
            given
                .keys()
                .map(String::as_str)
                .filter(|name| props.contains_key(*name) && !is_required(name)),
        );
    let mut names: Vec<&str> = Vec::with_capacity(FORM_FIELDS);
    for name in listed {
        if names.contains(&name) {
            continue;
        }
        if names.len() == FORM_FIELDS {
            return (names, true);
        }
        names.push(name);
    }
    (names, false)
}

impl FormField {
    /// The field `name` of a form: the schema's `prop` for it, and the `value` the call gave.
    /// A secret-named field shows no value, no default and no choices, only that it was masked.
    fn of(
        name: &str,
        prop: &Value,
        value: Option<&Value>,
        required: bool,
        notes: &mut Notes,
    ) -> Self {
        let shown_name = schema_text(name, notes);
        let secret = is_secret_name(name);
        let value = match value.cloned() {
            Some(given) if secret && !given.is_null() => {
                note(&mut notes.redacted, &shown_name);
                Value::String(MASK.to_owned())
            }
            Some(mut given) => {
                mask::mask_json(&mut given, &mut notes.redacted);
                limit_json(given, ARG_CAP, notes)
            }
            None => Value::Null,
        };
        let (options, default) = if secret {
            let masked_default = prop.get("default").map(|_| {
                note(&mut notes.redacted, &shown_name);
                Value::String(MASK.to_owned())
            });
            (None, masked_default)
        } else {
            (
                enum_options(prop, notes),
                schema_value(prop.get("default"), notes),
            )
        };
        let field_type = if options.is_some() {
            "enum".to_owned()
        } else {
            schema_text(&schema_type(prop), notes)
        };
        let title = prop.get("title").and_then(Value::as_str);
        Self {
            label: schema_text(&title.map_or_else(|| label(name), str::to_owned), notes),
            name: shown_name,
            field_type,
            value,
            options,
            default,
            required,
        }
    }
}

/// A property's `enum`: its first [`LIST_CAP`] values, each masked and bounded.
fn enum_options(prop: &Value, notes: &mut Notes) -> Option<Vec<Value>> {
    let items = prop.get("enum").and_then(Value::as_array)?;
    notes.trimmed |= items.len() > LIST_CAP;
    Some(
        items
            .iter()
            .take(LIST_CAP)
            .filter_map(|item| schema_value(Some(item), notes))
            .collect(),
    )
}

/// A value the schema supplies, masked and bounded to [`SCHEMA_TEXT_CAP`].
fn schema_value(value: Option<&Value>, notes: &mut Notes) -> Option<Value> {
    let mut value = value?.clone();
    mask::mask_json(&mut value, &mut notes.redacted);
    Some(limit_json(value, SCHEMA_TEXT_CAP, notes))
}

/// Text the schema supplies, masked by value and cut to [`SCHEMA_TEXT_CAP`] (masking first, so a
/// secret the cut would run through is already hidden).
fn schema_text(text: &str, notes: &mut Notes) -> String {
    let masked = mask::mask_text(text);
    notes.trimmed |= masked.len() > SCHEMA_TEXT_CAP;
    cut(&masked, SCHEMA_TEXT_CAP)
}

/// `value` as it may be sent: a string, or a structure, longer than `cap` bytes becomes its text
/// cut to `cap` (as a raw view's cut input is), and the form is noted as cut. Mask first.
fn limit_json(value: Value, cap: usize, notes: &mut Notes) -> Value {
    let text = match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => return value,
        Value::String(text) if text.len() <= cap => return Value::String(text),
        Value::String(text) => text,
        other => {
            let text = other.to_string();
            if text.len() <= cap {
                return other;
            }
            text
        }
    };
    notes.trimmed = true;
    Value::String(cut(&text, cap))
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
