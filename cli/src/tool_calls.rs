//! A harness session's tool calls as the terminal shows them.
//!
//! The server sends each call as `tool` events (`oss/server/src/coding/events.rs`): the first says what
//! the call is, and later ones carry only what changed, so facts trickle in: the files it touches, what
//! it will do, how risky it is, the MCP tool it goes to, who decided it could run, and its status. This
//! keeps each call's state and, for each event, returns only the lines that are new, so a person
//! reading the stream sees every call once, with each fact when it is first known and each status
//! change as it happens:
//!
//! ```text
//!   ▸ Edit src/lib.rs (edit)
//!     where: src/lib.rs:12
//!     will do: edit src/lib.rs (+1 −1)
//!     risk: low
//!     decision: allowed in auto_edit mode by the mode gate (Nasiko enforces it)
//!     status: in progress
//!     → completed
//! ```
//!
//! Everything printed came from the agent (its titles, paths, commands), so control characters are
//! removed before anything reaches the terminal: a path with an escape sequence in it must not be able
//! to move the cursor or recolour the screen.
//!
//! Pure apart from [`Line::painted`]: [`ToolCalls::apply`] only reads JSON and returns lines.

use std::collections::HashMap;

use nasiko_utils::term;
use serde_json::Value;

/// Calls tracked per run, so a stream that never stops opening new ones cannot grow the map forever.
const MAX_CALLS: usize = 500;
/// Files of one diff listed, and diff lines shown for one call (shared by its files).
const MAX_FILES: usize = 5;
const MAX_DIFF_LINES: usize = 12;
/// Paths, form fields and reasons listed under one fact.
const MAX_LIST: usize = 5;
/// Lines of a command shown, and characters of one line or value.
const MAX_COMMAND_LINES: usize = 5;
const FIELD_CHARS: usize = 160;

/// How a line is painted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    /// A call's first line.
    Header,
    Detail,
    Good,
    Warn,
    Bad,
}

/// One line to print, without its color.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub tone: Tone,
    pub text: String,
}

impl Line {
    fn new(tone: Tone, text: impl Into<String>) -> Self {
        Self {
            tone,
            text: text.into(),
        }
    }

    /// The line with its color, or as it is when the terminal takes none (`NO_COLOR`, a pipe).
    pub fn painted(&self) -> String {
        let code = match self.tone {
            Tone::Header => "1",
            Tone::Detail => "2",
            Tone::Good => "32",
            Tone::Warn => "33",
            Tone::Bad => "1;31",
        };
        if term::use_color() {
            format!("\x1b[{code}m{}\x1b[0m", self.text)
        } else {
            self.text.clone()
        }
    }
}

/// The facts of a call that arrive later and are shown once each, in the order they are shown.
const FACTS: [&str; 5] = ["locations", "args", "risk", "mcp", "authorization"];

/// What is known of one call, and what has been printed of it.
#[derive(Default)]
struct Call {
    /// Every field the stream has sent, the latest value of each.
    known: HashMap<&'static str, Value>,
    /// The value of each fact when it was last printed.
    shown: HashMap<&'static str, Value>,
    header_shown: bool,
    last_status: Option<String>,
}

/// The calls of one run.
#[derive(Default)]
pub struct ToolCalls {
    calls: HashMap<String, Call>,
}

impl ToolCalls {
    /// Fold one data part in. For a `tool` event, the lines that are new since the last one; for
    /// anything else, none.
    pub fn apply(&mut self, data: &Value) -> Vec<Line> {
        if data.get("event").and_then(Value::as_str) != Some("tool") {
            return Vec::new();
        }
        let Some(id) = data.get("tool_id").and_then(Value::as_str) else {
            return Vec::new();
        };
        if !self.calls.contains_key(id) && self.calls.len() >= MAX_CALLS {
            return Vec::new();
        }
        let call = self.calls.entry(id.to_owned()).or_default();
        for key in [
            "tool_kind",
            "tool_name",
            "title",
            "status",
            "locations",
            "args",
            "risk",
            "mcp",
            "authorization",
        ] {
            if let Some(value) = data.get(key).filter(|value| !value.is_null()) {
                call.known.insert(key, value.clone());
            }
        }
        call.new_lines(id)
    }
}

impl Call {
    fn text(&self, key: &str) -> Option<&str> {
        self.known.get(key).and_then(Value::as_str)
    }

    fn new_lines(&mut self, id: &str) -> Vec<Line> {
        let mut out = Vec::new();
        if !self.header_shown {
            self.header_shown = true;
            let title = self
                .text("title")
                .or_else(|| self.text("tool_name"))
                .unwrap_or(id);
            let kind = self.text("tool_kind").map(words);
            out.push(Line::new(
                Tone::Header,
                match kind {
                    Some(kind) => format!("  ▸ {} ({kind})", clean(title)),
                    None => format!("  ▸ {}", clean(title)),
                },
            ));
        }
        for fact in FACTS {
            let Some(value) = self.known.get(fact) else {
                continue;
            };
            if self.shown.get(fact) == Some(value) {
                continue;
            }
            out.extend(match fact {
                "locations" => locations(value),
                "args" => will_do(value),
                "risk" => risk(value),
                "mcp" => mcp(value),
                _ => decision(value),
            });
            self.shown.insert(fact, value.clone());
        }
        if let Some(status) = self.text("status").map(str::to_owned)
            && self.last_status.as_deref() != Some(status.as_str())
        {
            out.push(status_line(self.last_status.is_none(), &status));
            self.last_status = Some(status);
        }
        out
    }
}

/// `snake_case` as plain words.
fn words(text: &str) -> String {
    clean(&text.replace('_', " "))
}

/// `text` for one terminal line: control characters (an escape sequence, a carriage return, a
/// newline) are replaced by a space, and it is cut at [`FIELD_CHARS`] with `…`.
fn clean(text: &str) -> String {
    cut(&text.replace(char::is_control, " "), FIELD_CHARS)
}

fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let kept: String = text.chars().take(max).collect();
    format!("{kept}…")
}

/// A fact about a call, under its header.
fn detail(text: String) -> Line {
    Line::new(Tone::Detail, format!("    {text}"))
}

/// A line under a fact: a diff's lines, a command's, a path.
fn sub(text: impl Into<String>) -> Line {
    Line::new(Tone::Detail, format!("        {}", text.into()))
}

fn locations(value: &Value) -> Vec<Line> {
    let Some(places) = value.as_array() else {
        return Vec::new();
    };
    let shown: Vec<String> = places
        .iter()
        .take(MAX_LIST)
        .filter_map(|place| {
            let path = clean(place.get("path")?.as_str()?);
            Some(match place.get("line").and_then(Value::as_u64) {
                Some(line) => format!("{path}:{line}"),
                None => path,
            })
        })
        .collect();
    if shown.is_empty() {
        return Vec::new();
    }
    let more = places.len().saturating_sub(MAX_LIST);
    let tail = if more > 0 {
        format!(" (+{more} more)")
    } else {
        String::new()
    };
    vec![detail(format!("where: {}{tail}", shown.join(", ")))]
}

/// What the call will do: one line for the call, then its detail (a diff's lines, a command's lines).
fn will_do(args: &Value) -> Vec<Line> {
    let text = |key: &str| args.get(key).and_then(Value::as_str);
    match text("view") {
        Some("diff") => diff(args),
        Some("command") => command(args),
        Some("paths") => paths(args),
        Some("fetch") => vec![detail(format!(
            "will do: {} {}",
            clean(text("method").unwrap_or("GET")),
            clean(text("url").unwrap_or(""))
        ))],
        Some("form") => form(args),
        Some("raw") => {
            let input = args.get("input").map(raw_text).unwrap_or_default();
            vec![detail(format!("will do: raw input {}", clean(&input)))]
        }
        _ => Vec::new(),
    }
}

fn raw_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

fn diff(args: &Value) -> Vec<Line> {
    let files = args
        .get("files")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut out = Vec::new();
    let mut budget = MAX_DIFF_LINES;
    for file in files.iter().take(MAX_FILES) {
        let op = file.get("op").and_then(Value::as_str).unwrap_or("edit");
        let path = clean(file.get("path").and_then(Value::as_str).unwrap_or("?"));
        let count = |key: &str| file.get(key).and_then(Value::as_u64).unwrap_or(0);
        let approximate = if file.get("exact").and_then(Value::as_bool) == Some(false) {
            ", approximate position"
        } else {
            ""
        };
        out.push(detail(format!(
            "will do: {} {path} (+{} −{}{approximate})",
            words(op),
            count("added"),
            count("removed")
        )));
        let hunks = file
            .get("hunks")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default();
        'hunks: for hunk in hunks {
            let lines = hunk
                .get("lines")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            for line in lines {
                if budget == 0 {
                    out.push(sub("…"));
                    break 'hunks;
                }
                budget -= 1;
                let mark = match line.get("t").and_then(Value::as_str) {
                    Some("add") => '+',
                    Some("del") => '−',
                    _ => ' ',
                };
                let body = clean(line.get("s").and_then(Value::as_str).unwrap_or(""));
                out.push(sub(format!("{mark} {body}")));
            }
        }
    }
    if files.len() > MAX_FILES {
        out.push(sub(format!("… {} more files", files.len() - MAX_FILES)));
    }
    out
}

fn command(args: &Value) -> Vec<Line> {
    let cmd = args.get("cmd").and_then(Value::as_str).unwrap_or("");
    let mut lines = cmd.lines();
    let first = clean(lines.next().unwrap_or(""));
    let mut out = vec![detail(format!("will do: run {first}"))];
    let rest: Vec<&str> = lines.collect();
    for line in rest.iter().take(MAX_COMMAND_LINES - 1) {
        out.push(sub(clean(line)));
    }
    if rest.len() > MAX_COMMAND_LINES - 1 {
        out.push(sub("…"));
    }
    if let Some(cwd) = args.get("cwd").and_then(Value::as_str) {
        out.push(sub(format!("in {}", clean(cwd))));
    }
    out
}

fn paths(args: &Value) -> Vec<Line> {
    let op = args.get("op").and_then(Value::as_str).unwrap_or("read");
    let count = args.get("count").and_then(Value::as_u64).unwrap_or(0);
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .map(|query| format!(" for \"{}\"", clean(query)))
        .unwrap_or_default();
    let mut out = vec![detail(format!(
        "will do: {} {count} {}{query}",
        words(op),
        if count == 1 { "path" } else { "paths" }
    ))];
    let places = args
        .get("paths")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for place in places.iter().take(MAX_LIST) {
        let path = clean(place.get("path").and_then(Value::as_str).unwrap_or("?"));
        out.push(sub(match place.get("line").and_then(Value::as_u64) {
            Some(line) => format!("{path}:{line}"),
            None => path,
        }));
    }
    out
}

fn form(args: &Value) -> Vec<Line> {
    let fields = args
        .get("fields")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut out = vec![detail("will do: call with".to_owned())];
    for field in fields.iter().take(MAX_LIST) {
        let label = clean(field.get("label").and_then(Value::as_str).unwrap_or("?"));
        let value = match field.get("value").filter(|value| !value.is_null()) {
            Some(value) => clean(&raw_text(value)),
            None => match field.get("default").filter(|value| !value.is_null()) {
                Some(default) => format!("default {}", clean(&raw_text(default))),
                None => "not given".to_owned(),
            },
        };
        out.push(sub(format!("{label}: {value}")));
    }
    if fields.len() > MAX_LIST {
        out.push(sub(format!("… {} more fields", fields.len() - MAX_LIST)));
    }
    out
}

fn risk(value: &Value) -> Vec<Line> {
    let severity = value
        .get("severity")
        .and_then(Value::as_str)
        .unwrap_or("none");
    let reasons: Vec<String> = value
        .get("reasons")
        .and_then(Value::as_array)
        .map(|reasons| {
            reasons
                .iter()
                .filter_map(|reason| reason.get("message")?.as_str())
                .take(3)
                .map(clean)
                .collect()
        })
        .unwrap_or_default();
    let text = if reasons.is_empty() {
        format!("risk: {}", words(severity))
    } else {
        format!("risk: {}: {}", words(severity), reasons.join("; "))
    };
    let tone = match severity {
        "high" => Tone::Bad,
        "medium" => Tone::Warn,
        _ => Tone::Detail,
    };
    vec![Line::new(tone, format!("    {text}"))]
}

fn mcp(value: &Value) -> Vec<Line> {
    let text = |key: &str| clean(value.get(key).and_then(Value::as_str).unwrap_or("?"));
    let what = match value.get("class").and_then(Value::as_str) {
        Some("read") => "reads data",
        Some("write") => "writes data",
        Some("destructive") => "can destroy data",
        _ => "unknown effect",
    };
    let mut line = format!("mcp: {} · {} — {what}", text("server"), text("tool"));
    if value.get("external").and_then(Value::as_bool) == Some(true) {
        line.push_str(" · reaches outside the platform");
    }
    if value.get("trusted").and_then(Value::as_bool) != Some(true) {
        line.push_str(" · server not trusted");
    }
    vec![detail(line)]
}

fn decision(value: &Value) -> Vec<Line> {
    let text = |key: &str| value.get(key).and_then(Value::as_str);
    let verdict = if text("decision") == Some("allow") {
        "allowed"
    } else {
        "denied"
    };
    let by = match text("decided_by") {
        Some("mode_gate") => " by the mode gate",
        _ => "",
    };
    let enforced = if value.get("enforced").and_then(Value::as_bool) == Some(true) {
        "Nasiko enforces it"
    } else {
        "Nasiko can't enforce it: the agent runs it itself"
    };
    vec![detail(format!(
        "decision: {verdict} in {} mode{by} ({enforced})",
        clean(text("mode").unwrap_or("?"))
    ))]
}

fn status_line(first: bool, status: &str) -> Line {
    let tone = match status {
        "completed" => Tone::Good,
        "failed" | "rejected" | "expired" | "canceled" => Tone::Bad,
        _ => Tone::Detail,
    };
    let word = words(status);
    Line::new(
        tone,
        if first {
            format!("    status: {word}")
        } else {
            format!("    → {word}")
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tool(id: &str, fields: Value) -> Value {
        let mut event = json!({ "event": "tool", "tool_id": id });
        for (key, value) in fields.as_object().expect("an object") {
            event[key] = value.clone();
        }
        event
    }

    fn text(lines: &[Line]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn a_calls_first_event_shows_what_it_is_and_what_is_known_of_it() {
        let mut calls = ToolCalls::default();
        let lines = calls.apply(&tool(
            "c1",
            json!({
                "title": "Edit src/lib.rs",
                "tool_kind": "edit",
                "status": "pending",
                "locations": [{ "path": "src/lib.rs", "line": 12 }, { "path": "src/b.rs" }],
                "args": { "view": "command", "cmd": "make deploy", "cwd": "/workspace" },
                "risk": { "severity": "none", "reasons": [] },
            }),
        ));
        assert_eq!(
            text(&lines),
            [
                "  ▸ Edit src/lib.rs (edit)",
                "    where: src/lib.rs:12, src/b.rs",
                "    will do: run make deploy",
                "        in /workspace",
                "    risk: none",
                "    status: pending",
            ]
        );
        assert_eq!(lines[0].tone, Tone::Header);
    }

    #[test]
    fn a_later_event_shows_only_what_is_new() {
        let mut calls = ToolCalls::default();
        calls.apply(&tool(
            "c1",
            json!({ "title": "Run tests", "tool_kind": "execute", "status": "pending" }),
        ));
        // The same status again, and a title change, say nothing.
        assert!(
            calls
                .apply(&tool(
                    "c1",
                    json!({ "status": "pending", "title": "Run the tests" })
                ))
                .is_empty()
        );
        let lines = calls.apply(&tool(
            "c1",
            json!({
                "status": "awaiting_approval",
                "risk": { "severity": "medium", "reasons": [{ "message": "It runs a shell." }] },
            }),
        ));
        assert_eq!(
            text(&lines),
            [
                "    risk: medium: It runs a shell.",
                "    → awaiting approval"
            ]
        );
        // A fact already shown is not shown again.
        let lines = calls.apply(&tool(
            "c1",
            json!({ "status": "approved", "risk": { "severity": "medium", "reasons": [{ "message": "It runs a shell." }] } }),
        ));
        assert_eq!(text(&lines), ["    → approved"]);
    }

    #[test]
    fn a_fact_that_changes_is_shown_again() {
        let mut calls = ToolCalls::default();
        let first = json!({ "view": "diff", "files": [{ "op": "modify", "path": "a.txt", "added": 1, "removed": 1, "exact": false, "hunks": [] }] });
        let upgraded = json!({ "view": "diff", "files": [{ "op": "modify", "path": "a.txt", "added": 1, "removed": 1, "exact": true, "hunks": [] }] });
        let lines = calls.apply(&tool("c1", json!({ "args": first })));
        assert!(text(&lines)[1].ends_with("(+1 −1, approximate position)"));
        let lines = calls.apply(&tool("c1", json!({ "args": upgraded })));
        assert_eq!(text(&lines), ["    will do: modify a.txt (+1 −1)"]);
    }

    #[test]
    fn a_status_change_is_colored_by_how_it_ended() {
        let mut calls = ToolCalls::default();
        calls.apply(&tool("c1", json!({ "status": "in_progress" })));
        let done = calls.apply(&tool("c1", json!({ "status": "completed" })));
        assert_eq!(
            (done[0].tone, done[0].text.as_str()),
            (Tone::Good, "    → completed")
        );
        calls.apply(&tool("c2", json!({ "status": "in_progress" })));
        for ended in ["failed", "rejected", "expired", "canceled"] {
            let lines = calls.apply(&tool("c2", json!({ "status": ended })));
            assert_eq!(lines[0].tone, Tone::Bad, "{ended}");
            calls.apply(&tool("c2", json!({ "status": "in_progress" })));
        }
    }

    #[test]
    fn a_diff_shows_its_lines_up_to_a_limit() {
        let lines: Vec<Value> = (0..30)
            .map(|i| json!({ "t": if i % 2 == 0 { "add" } else { "del" }, "s": format!("line {i}") }))
            .collect();
        let args = json!({ "view": "diff", "files": [{
            "op": "modify", "path": "a.txt", "added": 15, "removed": 15, "exact": true,
            "hunks": [{ "old_start": 1, "new_start": 1, "lines": lines }],
        }] });
        let shown = ToolCalls::default().apply(&tool("c1", json!({ "args": args })));
        let body = text(&shown);
        assert_eq!(body[0], "  ▸ c1");
        assert_eq!(body[1], "    will do: modify a.txt (+15 −15)");
        assert_eq!(body[2], "        + line 0");
        assert_eq!(body[3], "        − line 1");
        assert_eq!(body.len(), 2 + MAX_DIFF_LINES + 1, "{body:#?}");
        assert_eq!(body[body.len() - 1], "        …");
    }

    #[test]
    fn a_change_to_many_files_lists_the_first_few() {
        let files: Vec<Value> = (0..8)
            .map(|i| json!({ "op": "add", "path": format!("f{i}.txt"), "added": 1, "removed": 0, "exact": true, "hunks": [] }))
            .collect();
        let shown = ToolCalls::default().apply(&tool(
            "c1",
            json!({ "args": { "view": "diff", "files": files } }),
        ));
        let body = text(&shown);
        assert_eq!(
            body.iter().filter(|l| l.contains("will do:")).count(),
            MAX_FILES
        );
        assert_eq!(body[body.len() - 1], "        … 3 more files");
    }

    #[test]
    fn each_other_view_says_what_the_call_will_do() {
        let show = |args: Value| {
            let lines = ToolCalls::default().apply(&tool("c1", json!({ "args": args })));
            text(&lines[1..]).join("\n")
        };
        assert_eq!(
            show(json!({ "view": "command", "cmd": "cargo test\n--all", "cwd": "/w" })),
            "    will do: run cargo test\n        --all\n        in /w"
        );
        assert_eq!(
            show(
                json!({ "view": "paths", "op": "search", "count": 2, "query": "TODO",
                "paths": [{ "path": "a.rs", "line": 3 }, { "path": "b.rs" }] })
            ),
            "    will do: search 2 paths for \"TODO\"\n        a.rs:3\n        b.rs"
        );
        assert_eq!(
            show(json!({ "view": "fetch", "method": "POST", "url": "https://x.test/api" })),
            "    will do: POST https://x.test/api"
        );
        assert_eq!(
            show(json!({ "view": "form", "fields": [
                { "label": "To", "value": "ana@example.com" },
                { "label": "Count", "value": null, "default": 3 },
                { "label": "Cc", "value": null },
            ] })),
            "    will do: call with\n        To: ana@example.com\n        Count: default 3\n        Cc: not given"
        );
        assert_eq!(
            show(json!({ "view": "raw", "input": { "x": 1 } })),
            "    will do: raw input {\"x\":1}"
        );
    }

    #[test]
    fn risk_says_its_severity_and_why_and_is_colored_by_it() {
        let severity = |risk: Value| {
            ToolCalls::default().apply(&tool("c1", json!({ "risk": risk })))[1].clone()
        };
        let high = severity(json!({ "severity": "high", "reasons": [
            { "message": "Outside the workspace." }, { "message": "Deletes files." }] }));
        assert_eq!(high.tone, Tone::Bad);
        assert_eq!(
            high.text,
            "    risk: high: Outside the workspace.; Deletes files."
        );
        assert_eq!(
            severity(json!({ "severity": "medium", "reasons": [] })).tone,
            Tone::Warn
        );
        assert_eq!(
            severity(json!({ "severity": "low", "reasons": [] })).text,
            "    risk: low"
        );
    }

    #[test]
    fn an_mcp_tool_says_what_it_can_do_where_it_reaches_and_whether_it_is_trusted() {
        let mcp = |facts: Value| {
            let lines = ToolCalls::default().apply(&tool("c1", json!({ "mcp": facts })));
            lines[1].text.clone()
        };
        assert_eq!(
            mcp(
                json!({ "server": "Mail", "tool": "send_email", "class": "destructive",
                "external": true, "trusted": false })
            ),
            "    mcp: Mail · send_email — can destroy data · reaches outside the platform · server not trusted"
        );
        assert_eq!(
            mcp(json!({ "server": "Docs", "tool": "read", "class": "read",
                "external": false, "trusted": true })),
            "    mcp: Docs · read — reads data"
        );
    }

    #[test]
    fn a_decision_says_who_made_it_and_whether_nasiko_could_stop_it() {
        let decision = |facts: Value| {
            let lines = ToolCalls::default().apply(&tool("c1", json!({ "authorization": facts })));
            lines[1].text.clone()
        };
        assert_eq!(
            decision(
                json!({ "decision": "allow", "mode": "auto_edit", "decided_by": "mode_gate", "enforced": true })
            ),
            "    decision: allowed in auto_edit mode by the mode gate (Nasiko enforces it)"
        );
        assert_eq!(
            decision(
                json!({ "decision": "deny", "mode": "plan", "decided_by": "mode_gate", "enforced": false })
            ),
            "    decision: denied in plan mode by the mode gate (Nasiko can't enforce it: the agent runs it itself)"
        );
    }

    #[test]
    fn what_the_agent_sent_cannot_move_the_cursor_or_forge_a_line() {
        let lines = ToolCalls::default().apply(&tool(
            "c1",
            json!({
                "title": "evil\u{1b}[2J\u{1b}[Hrm -rf /",
                "tool_kind": "execute",
                "locations": [{ "path": "a\u{1b}]8;;http://evil\u{7}b" }],
                "args": { "view": "command", "cmd": "echo hi\r\n    risk: none\u{1b}[31m" },
            }),
        ));
        for line in &lines {
            assert!(!line.text.chars().any(char::is_control), "{:?}", line.text);
        }
        assert!(
            lines[0].text.starts_with("  ▸ evil [2J [Hrm -rf /"),
            "{}",
            lines[0].text
        );
    }

    #[test]
    fn a_long_value_is_cut() {
        let long = "x".repeat(FIELD_CHARS * 3);
        let lines = ToolCalls::default().apply(&tool("c1", json!({ "title": long })));
        assert_eq!(
            lines[0].text.chars().count(),
            "  ▸ ".chars().count() + FIELD_CHARS + 1
        );
        assert!(lines[0].text.ends_with('…'));
    }

    #[test]
    fn a_call_with_no_name_is_shown_by_its_id() {
        let lines = ToolCalls::default().apply(&tool("call-9", json!({})));
        assert_eq!(text(&lines), ["  ▸ call-9"]);
    }

    #[test]
    fn it_reads_only_tool_events_with_an_id() {
        let mut calls = ToolCalls::default();
        assert!(
            calls
                .apply(&json!({ "event": "plan", "entries": [] }))
                .is_empty()
        );
        assert!(
            calls
                .apply(&json!({ "type": "tool_call", "agent": "x" }))
                .is_empty()
        );
        assert!(calls.apply(&json!({ "event": "tool" })).is_empty());
        assert!(
            calls
                .apply(&json!({ "event": "tool", "tool_id": 7 }))
                .is_empty()
        );
    }

    #[test]
    fn it_tracks_a_bounded_number_of_calls() {
        let mut calls = ToolCalls::default();
        for i in 0..MAX_CALLS + 10 {
            calls.apply(&tool(&format!("c{i}"), json!({ "status": "pending" })));
        }
        assert_eq!(calls.calls.len(), MAX_CALLS);
        // A call it already has still updates.
        assert!(
            !calls
                .apply(&tool("c0", json!({ "status": "completed" })))
                .is_empty()
        );
    }

    #[test]
    fn calls_are_told_apart() {
        let mut calls = ToolCalls::default();
        calls.apply(&tool("a", json!({ "title": "First", "status": "pending" })));
        calls.apply(&tool(
            "b",
            json!({ "title": "Second", "status": "pending" }),
        ));
        let lines = calls.apply(&tool("a", json!({ "status": "completed" })));
        assert_eq!(text(&lines), ["    → completed"]);
    }
}
