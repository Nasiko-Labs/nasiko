//! What a tool call will do, as one view a client can draw without knowing the agent: a diff, a
//! command, a list of paths, a fetch, a form or the raw input. Carried as the tool event's
//! `args`. The view is cut and masked to fit an event, so [`risk`] does not judge it: it judges
//! the [`Asked`] built beside it from the whole input.
//!
//! A view comes from the first source that recognizes the call:
//! 1. the agent's ACP diff (`acp_diff`),
//! 2. a git patch in the call's input or `_meta` (`patch_in_input`, `patch_in_meta`),
//! 3. a parser for a known agent's tool input (`agent_parser`),
//! 4. a guess from the input's shape (`shape_guess`),
//! 5. the command, path and fetch views, by the call's kind and keys,
//! 6. the raw input, secrets masked.
//!
//! No adapter Nasiko pins sends source 2; it is for a newer adapter's `patch` text, and costs nothing
//! while none does. Codex (`@agentclientprotocol/codex-acp` 2.13) sends a patch as ACP diffs with
//! its own kind of each in the diff's `_meta` ([`DeclaredChange`]), and the files it starts from
//! only in its permission request, which the client folds into the call's `locations`.
//!
//! The person approves what the view shows, so a diff view is never built for a call that names a
//! file the diff leaves out (two path keys that differ, or a path beside a patch for another
//! file): it is shown raw, with every path it names judged for risk. The keys that name a file are
//! the ones the mode gate reads (`parsers::PATH_KEYS`), held equal to the gate's by a test.
//!
//! A call to one of the MCP gateway's tools ([`CallInput::mcp`]) is none of 2 to 5: its arguments
//! are the tool's own, run on its server and not in the sandbox, so they are a form from the
//! tool's schema when that is known, else the raw input, and the call asks for nothing
//! [`risk`] could judge from them (`mcp_view`).
//!
//! A call that is a command (an `execute` call, or an `other` one with a `command`) is never
//! read as a patch from its text: the loose detectors of 2 and 4 find patch-looking lines in any
//! string, and a command that carries a heredoc, a `.diff` it writes or an `apply_patch` block
//! would show as a diff of that patch with the command itself gone. It is shown as the command.
//!
//! Secrets are masked before a view is built, and every view names the fields it masked. Masking
//! is by field name and by value ([`mask`]); a diff view is the exception, masked on the way out of
//! the event stream so the server keeps the real text it compares and hashes.

mod bound;
#[cfg(test)]
mod capture_tests;
mod diff;
mod exact;
mod mask;
mod mcp;
mod parsers;
#[cfg(test)]
mod path_tests;
mod risk;
mod shell;
#[cfg(test)]
mod tests;

use serde::Serialize;
use serde_json::Value;

use super::events::Location;

pub(crate) use bound::{DiffLink, bounded};
pub use exact::{FileRead, base_hash, upgrade};
pub(crate) use mask::{mask_files, mask_json, mask_text, mask_title};
pub use mcp::{McpFacts, McpInfo};
use risk::Touch;
pub use risk::{Asked, Risk, risk};

/// What replaces a masked value.
pub const MASK: &str = "••••";
/// Longest string a view carries in a command, form value or preview, in bytes.
const ARG_CAP: usize = 4 * 1024;
/// Most items a list in a view carries; the view's `count` keeps the total.
const LIST_CAP: usize = 20;
/// Largest raw input sent, serialized, in bytes.
const RAW_CAP: usize = 8 * 1024;
/// A diff file carries the whole old and new text only when each fits under this, in bytes.
const TEXT_CAP: usize = 64 * 1024;
/// Longest fetch body preview, in characters.
const PREVIEW_CHARS: usize = 500;

/// One tool call's input, as the event stream knows it.
pub struct CallInput<'a> {
    /// The agent's ACP kind (`edit`, `execute`, `other`, …).
    pub kind: &'a str,
    pub name: Option<&'a str>,
    pub title: Option<&'a str>,
    pub raw_input: Option<&'a Value>,
    /// The diffs the agent sent as ACP content.
    pub diffs: &'a [AcpDiff],
    /// What the agent declares each of those diffs is, where it does.
    pub declared: &'a [DeclaredChange],
    /// The call's ACP `_meta`.
    pub meta: Option<&'a Value>,
    pub locations: &'a [Location],
    /// Set when the call is to one of the MCP gateway's tools. Whether the tool's schema is known
    /// is a separate matter, and a call is an MCP call either way.
    pub mcp: Option<McpInput<'a>>,
}

/// What is known of the MCP tool a call goes to, for drawing its arguments.
#[derive(Debug, Clone, Copy, Default)]
pub struct McpInput<'a> {
    /// The tool's `inputSchema`; `None` while it is not known (or was too large to keep).
    pub schema: Option<&'a Value>,
}

/// An ACP `diff` content item as an agent sent it: the text before (absent for a new file) and
/// after. The ACP schema says whole files; the adapters send snippets (see `diff::from_acp_diffs`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpDiff {
    pub path: String,
    pub old_text: Option<String>,
    pub new_text: String,
}

/// What an agent declares one of its ACP diffs is, beside the diff: Codex puts `add`, `delete` or
/// `update` in the diff's `_meta.kind`. Without it a delete reads as an edit that empties the file,
/// and an update that moves the file names only where it ends up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeclaredChange {
    pub path: String,
    pub op: FileOp,
}

impl DeclaredChange {
    /// What the `_meta` of a diff at `path` declares, if it declares a kind this knows.
    pub fn of(path: &str, meta: Option<&serde_json::Map<String, Value>>) -> Option<Self> {
        let op = match meta?.get("kind")?.as_str()? {
            "add" => FileOp::Add,
            "delete" => FileOp::Delete,
            "update" => FileOp::Modify,
            _ => return None,
        };
        Some(Self {
            path: path.to_owned(),
            op,
        })
    }
}

/// A rendered call: its view, and Nasiko's kind for it when that differs from what the agent said.
#[derive(Debug)]
pub struct Rendered {
    pub view: ArgsView,
    /// Set only when the agent tagged the call `other` and a parser knows better.
    pub kind: Option<&'static str>,
    /// What the call asks for, whole: what [`risk`] judges. `view` is its shortened copy.
    pub asked: Asked,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "view", rename_all = "snake_case")]
pub enum ArgsView {
    Diff(DiffView),
    Command(CommandView),
    Paths(PathsView),
    Fetch(FetchView),
    Form(FormView),
    Raw(RawView),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiffView {
    pub diff_source: DiffSource,
    pub files: Vec<FileDiff>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

/// Which source a diff was built from, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DiffSource {
    AcpDiff,
    GitPatch,
    AgentParser,
    ShapeGuess,
}

/// One file's change. One patch can change several files.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FileDiff {
    pub op: FileOp,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_path: Option<String>,
    pub added: usize,
    pub removed: usize,
    /// Whether the hunks are the whole change the file will undergo, at real line numbers: for an
    /// edit that replaces every occurrence, every place it lands.
    pub exact: bool,
    /// Why not, whenever `exact` is false.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_reason: Option<ExactReason>,
    /// What the hunks were rebuilt from when the file was read to make them exact: `snippet`,
    /// `write` or `delete`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_upgraded_from: Option<String>,
    /// The hash of the content the hunks apply to (`sha256:<hex>`), when it is known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_hash: Option<String>,
    pub hunks: Vec<Hunk>,
    /// The edit replaces every occurrence of its old text in the file, not only the first (Claude
    /// Code's `replace_all`, OpenCode's `replaceAll`). Until the file is read the hunks show the
    /// old and new text once and `exact` is false; read, they show every place.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub replace_all: bool,
    /// The whole old text, only when the source carried it and both texts fit the cap.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_text: Option<String>,
    /// Set when the hunks were cut to keep the event small (R4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// Where the whole diff can be fetched when it was cut (R4).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub full_url: Option<String>,
    /// A snippet edit's old and new text exactly as the agent sent them, which the hunks (one line
    /// at a time) do not keep: where the edit lands in the file has to match where the agent's own
    /// tool matches it. Never sent.
    #[serde(skip)]
    snippets: Vec<Snippet>,
}

/// One search-and-replace: the text an agent replaces and the text it puts in its place.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Snippet {
    old: String,
    new: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOp {
    Add,
    Modify,
    Delete,
    Move,
}

/// Why a diff isn't exact. Reading the file can fix `snippet_only` and `base_unread`;
/// `inferred_from_keys` and `fuzzy_match` stay as they are, and `file_unreadable` may clear on a
/// later read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExactReason {
    /// The agent sent only the changed snippet, so line numbers are unknown.
    SnippetOnly,
    /// The diff was guessed from the input's key names.
    InferredFromKeys,
    /// The file's current content wasn't read, so whether it exists, or what it held, is unknown.
    BaseUnread,
    /// The snippet isn't in the file as written; the agent matches loosely, so where it lands is
    /// the agent's guess.
    FuzzyMatch,
    /// The file couldn't be read: missing, binary, too large, or the sandbox didn't answer.
    FileUnreadable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hunk {
    /// 1-based; `null` when the line numbers are unknown.
    pub old_start: Option<usize>,
    pub new_start: Option<usize>,
    pub lines: Vec<HunkLine>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HunkLine {
    pub t: LineKind,
    pub s: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LineKind {
    Ctx,
    Add,
    Del,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CommandView {
    /// The command as a shell would read it.
    pub cmd: String,
    /// The argument list exactly as the agent sent it, when it sent a list: joining one into
    /// `cmd` can't keep every quote.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub env_changes: Vec<EnvChange>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EnvChange {
    pub key: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PathsView {
    pub op: PathsOp,
    /// At most [`LIST_CAP`] paths; `count` is the total.
    pub paths: Vec<Location>,
    pub count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PathsOp {
    Read,
    Search,
    Delete,
    Move,
}

impl PathsOp {
    /// The ACP kind a call with this view has.
    fn kind(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::Delete => "delete",
            Self::Move => "move",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FetchView {
    pub method: String,
    pub url: String,
    pub domain: Option<String>,
    pub body_preview: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FormView {
    pub fields: Vec<FormField>,
    /// The exact input, masked, only when the fields can't hold all of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw_fallback: Option<Value>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
    /// Set when the form was cut to keep the event small: fields left out (it lists at most
    /// [`LIST_CAP`]), or a value, title, choice or `raw_fallback` shortened. A cut `raw_fallback`
    /// is then the cut JSON text, as a raw view's input is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FormField {
    pub name: String,
    pub label: String,
    /// The schema type, or `enum` when the schema lists the allowed values.
    #[serde(rename = "type")]
    pub field_type: String,
    pub value: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub required: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RawView {
    pub input: Value,
    /// Why there's no better view.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Set when the input was cut to [`RAW_CAP`]; `input` is then the cut JSON text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
    /// What a binary value was, in place of its bytes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary: Option<Binary>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub redacted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Binary {
    pub size_bytes: u64,
    pub mime: String,
}

/// The view for a call, or `None` when it carries nothing to show (no input and no diff).
pub fn render_args(call: &CallInput<'_>) -> Option<Rendered> {
    if !call.diffs.is_empty() {
        // Codex's own `changes` first: it carries what its ACP diffs leave out (see the parser).
        if let Some(files) = call.raw_input.and_then(parsers::codex_changes) {
            return Some(diff_view(call, DiffSource::AgentParser, files));
        }
        let files = diff::from_declared_diffs(call.diffs, call.kind, call.declared, call.locations);
        return Some(diff_view(call, DiffSource::AcpDiff, files));
    }
    let input = call.raw_input?;
    if let Some(mcp) = &call.mcp {
        return Some(mcp_view(mcp, input));
    }
    // Read once, before the sources that scan text for a patch: a command is not one. An `execute`
    // call counts as a command whatever its keys: the agent said it runs something.
    let command = parsers::command(call.kind, input);
    let scans_text = command.is_none() && call.kind != "execute";
    let input_patch = patch_in_input(call).filter(|_| scans_text);
    if let Some(files) = input_patch
        .or_else(|| patch_in_meta(call))
        .map(|p| diff::parse_unified(p, None))
        && !files.is_empty()
    {
        return Some(diff_view(call, DiffSource::GitPatch, files));
    }
    match parsers::agent(call.kind, input) {
        Some(parsers::Parsed::Diff(files)) => {
            return Some(diff_view(call, DiffSource::AgentParser, files));
        }
        Some(parsers::Parsed::Raw(note)) => return Some(plain(raw(input, Some(note)))),
        Some(parsers::Parsed::Ambiguous(note)) => return Some(ambiguous(input, note)),
        None => {}
    }
    if scans_text && let Some(files) = parsers::shape_guess(call.kind, input) {
        return Some(diff_view(call, DiffSource::ShapeGuess, files));
    }
    if let Some((view, asked)) = command {
        return Some(reclassified(
            call,
            ArgsView::Command(view),
            asked,
            "execute",
        ));
    }
    if let Some((view, asked)) = parsers::fetch(call.kind, input) {
        return Some(reclassified(call, ArgsView::Fetch(view), asked, "fetch"));
    }
    if let Some((view, asked)) = parsers::paths(call.kind, input, call.locations) {
        let kind = view.op.kind();
        return Some(reclassified(call, ArgsView::Paths(view), asked, kind));
    }
    Some(plain(raw(input, raw_note(call.kind))))
}

/// An MCP tool's arguments, drawn as the tool's own: a form when its schema is known, else the raw
/// input. They are not a harness operation (the tool runs on its server, not in the sandbox), so
/// none of the sources that read a patch, a command, a URL or a path out of an input is asked,
/// and the call asks for nothing [`risk`] could judge from them: only what Nasiko holds of the
/// tool's server counts ([`McpFacts`]).
fn mcp_view(mcp: &McpInput<'_>, input: &Value) -> Rendered {
    let form = mcp.schema.and_then(|schema| parsers::form(schema, input));
    plain(form.map_or_else(|| raw(input, None), ArgsView::Form))
}

/// The files of a call's ACP diffs, none taken for a whole file (see [`diff::from_acp_diffs`]).
pub fn acp_files(diffs: &[AcpDiff], call_kind: &str) -> Vec<FileDiff> {
    diff::from_acp_diffs(diffs, call_kind)
}

/// An ACP diff as the whole file the ACP schema says it is, for tests of what is built on one.
#[cfg(test)]
pub(crate) fn whole_file(diff: &AcpDiff) -> FileDiff {
    diff::whole_file(diff)
}

/// The files of a unified or git patch, as git's own diff gives them.
pub fn parse_patch(patch: &str) -> Vec<FileDiff> {
    diff::parse_unified(patch, None)
}

/// A `patch` text in the call's input, taken for a patch when it reads like one. No adapter Nasiko
/// pins sends it. A newer Codex adapter's patch is an object on an ACP v2 diff
/// (`patch: {format, text}`), which this protocol-v1 client never receives, so only a string is read.
fn patch_in_input<'a>(call: &CallInput<'a>) -> Option<&'a str> {
    call.raw_input
        .and_then(|input| input.get("patch"))
        .and_then(Value::as_str)
        .filter(|patch| diff::looks_unified(patch))
}

/// The call's own `_meta.diff_git_patch`, the agent's structured claim about what it changes. No
/// adapter Nasiko pins sends it: Codex 2.x puts that key on the `_meta` of a diff content item
/// (which [`AcpDiff`] does not carry), not on the tool call.
fn patch_in_meta<'a>(call: &CallInput<'a>) -> Option<&'a str> {
    call.meta
        .and_then(|meta| meta.get("diff_git_patch"))
        .and_then(Value::as_str)
}

/// Why a call is shown raw when its input names a file the diff would leave out.
const MORE_THAN_ONE_FILE: &str = "The call names more than one file, so no single diff is shown.";

fn diff_view(call: &CallInput<'_>, source: DiffSource, mut files: Vec<FileDiff>) -> Rendered {
    if let Some(input) = call.raw_input {
        if parsers::names_a_path_the_diff_leaves_out(input, &files) {
            return ambiguous(input, MORE_THAN_ONE_FILE);
        }
        mark_replace_all(&mut files, input);
    }
    let asked = Asked::diff(&files);
    let view = ArgsView::Diff(DiffView {
        diff_source: source,
        files,
        redacted: Vec::new(),
    });
    reclassified(call, view, asked, "edit")
}

/// Flag the edit of `files` as replacing every occurrence, when the call's input says so. Only a
/// single search-and-replace is flagged: what a flag would mean for several is not known.
fn mark_replace_all(files: &mut [FileDiff], input: &Value) {
    if !parsers::replaces_all(input) {
        return;
    }
    if let [file] = files
        && file.op == FileOp::Modify
        && file.exact_reason == Some(ExactReason::SnippetOnly)
        && file.snippets.len() <= 1
    {
        file.replace_all = true;
    }
}

/// The raw view of a call whose input cannot be read one way, with every file it names still
/// judged for risk.
fn ambiguous(input: &Value, note: &'static str) -> Rendered {
    let named = parsers::named_paths_of(input);
    let asked = if named.is_empty() {
        Asked::Nothing
    } else {
        Asked::Paths(named.into_iter().map(|p| (p, Touch::Write)).collect())
    };
    Rendered {
        view: raw(input, Some(note)),
        kind: None,
        asked,
    }
}

/// `view`, with Nasiko's `kind` for it when the agent tagged the call only `other`.
fn reclassified(
    call: &CallInput<'_>,
    view: ArgsView,
    asked: Asked,
    kind: &'static str,
) -> Rendered {
    Rendered {
        view,
        kind: (call.kind == "other" && call.mcp.is_none()).then_some(kind),
        asked,
    }
}

/// A view that says nothing of risk: a form or raw input.
fn plain(view: ArgsView) -> Rendered {
    Rendered {
        view,
        kind: None,
        asked: Asked::Nothing,
    }
}

/// Why a call shows as raw input: said only where a better view was expected.
fn raw_note(kind: &str) -> Option<&'static str> {
    match kind {
        "edit" => Some("No diff could be built."),
        "other" => Some("No parser matched."),
        _ => None,
    }
}

/// The raw view of `input`: secrets masked, a binary value replaced by its size and type, and
/// cut to [`RAW_CAP`].
fn raw(input: &Value, note: Option<&str>) -> ArgsView {
    let mut input = input.clone();
    let mut redacted = Vec::new();
    mask::mask_json(&mut input, &mut redacted);
    let binary = take_binary(&mut input);
    let text = input.to_string();
    let truncated = text.len() > RAW_CAP;
    if truncated {
        input = Value::String(cut(&text, RAW_CAP));
    }
    ArgsView::Raw(RawView {
        input,
        note: note.map(str::to_owned),
        truncated: truncated.then_some(true),
        binary,
        redacted,
    })
}

/// Field names that hold a binary payload, and those that name its type.
const DATA_KEYS: &[&str] = &["data", "blob", "bytes", "base64"];
const MIME_KEYS: &[&str] = &[
    "mimeType",
    "mime_type",
    "mime",
    "contentType",
    "content_type",
];

/// Replace a top-level base64 payload with its size and type. Text payloads stay.
fn take_binary(input: &mut Value) -> Option<Binary> {
    let obj = input.as_object_mut()?;
    let mime = MIME_KEYS
        .iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str))
        .filter(|m| !m.starts_with("text/") && !m.ends_with("json"))?
        .to_owned();
    let key = DATA_KEYS
        .iter()
        .find(|k| obj.get(**k).is_some_and(Value::is_string))?;
    let data = obj.remove(*key)?;
    let len = data.as_str().map_or(0, str::len) as u64;
    Some(Binary {
        // Base64 holds three bytes in every four characters.
        size_bytes: len / 4 * 3,
        mime,
    })
}

/// `value` with every string longer than a diff's whole text may be ([`TEXT_CAP`]) cut, as
/// [`cut`] does. Call it after masking: a secret the cut runs through is then already hidden.
pub(crate) fn cut_long_strings(value: &mut Value) {
    match value {
        Value::String(text) if text.len() > TEXT_CAP => *text = cut(text, TEXT_CAP),
        Value::Array(items) => items.iter_mut().for_each(cut_long_strings),
        Value::Object(fields) => fields.values_mut().for_each(cut_long_strings),
        _ => {}
    }
}

/// `text` cut to at most `max` bytes on a character boundary, with an ellipsis when cut.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}
