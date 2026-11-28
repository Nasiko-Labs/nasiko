//! Turning test-runner output into one status per test.

use std::borrow::Cow;
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    Pytest,
    Node,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::Pytest => "parse_log_pytest",
            LogParserKind::Node => "parse_log_node",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Passed,
    Failed,
    Ignored,
}

/// Test name → status. Names are prefixed with their test binary (`crate::path::test`) for
/// Cargo, use pytest node IDs (`path/to/test_file.py::test_name`) for Pytest, or join nested
/// suite/subtest paths with `::` for Node TAP.
pub type TestResults = BTreeMap<String, TestStatus>;

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
        LogParserKind::Pytest => parse_pytest(output),
        LogParserKind::Node => parse_node(output),
    }
}

/// Reads `cargo test` output: `Running … (target/debug/deps/<bin>-<hash>)` or
/// `Doc-tests <crate>` start a binary; `test <name> ... ok|FAILED|ignored` is one result.
fn parse_cargo(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut binary = String::new();
    for line in output.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Running ") {
            binary = binary_name(rest);
        } else if let Some(krate) = line.strip_prefix("Doc-tests ") {
            binary = format!("doc:{}", krate.trim());
        } else if let Some(rest) = line.strip_prefix("test ")
            && let Some((name, verdict)) = rest.rsplit_once(" ... ")
        {
            let status = match verdict.split([',', ' ']).next() {
                Some("ok") => TestStatus::Passed,
                Some("FAILED") => TestStatus::Failed,
                Some("ignored") => TestStatus::Ignored,
                _ => continue,
            };
            results.insert(format!("{binary}::{}", name.trim()), status);
        }
    }
    results
}

/// `unittests src/lib.rs (target/debug/deps/nasiko_compress-1a2b)` → `nasiko_compress`;
/// `tests/it.rs (target/debug/deps/it-9f)` → `it`.
fn binary_name(running: &str) -> String {
    let inside = running
        .rsplit_once('(')
        .map(|(_, r)| r.trim_end_matches(')'))
        .unwrap_or(running);
    let file = inside.rsplit('/').next().unwrap_or(inside);
    match file.rsplit_once('-') {
        Some((name, hash)) if hash.chars().all(|c| c.is_ascii_hexdigit()) => name.to_string(),
        _ => file.to_string(),
    }
}

/// Reads `pytest -rA` output: parses `PASSED`, `FAILED`, `SKIPPED`, and `ERROR` summary lines
/// into normalized pytest node IDs.
pub fn parse_pytest(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let has_summary = output
        .lines()
        .any(|l| is_pytest_summary_header(strip_ansi(l.trim()).as_ref()));
    let mut in_summary = false;
    let mut in_failure_section = false;
    let mut in_captured = false;

    for raw_line in output.lines() {
        let clean = strip_ansi(raw_line.trim());
        let line = clean.as_ref();
        if line == "--- stderr ---" {
            in_summary = false;
            if !has_summary {
                break;
            }
            continue;
        }
        if has_summary {
            if is_pytest_summary_header(line) {
                in_summary = true;
                continue;
            }
            if is_pytest_section_banner(line) {
                in_summary = false;
                continue;
            }
            if !in_summary {
                continue;
            }
        } else if is_pytest_failure_header(line) {
            in_failure_section = true;
            in_captured = false;
            continue;
        } else if is_pytest_captured_header(line) {
            in_captured = true;
            continue;
        } else if is_pytest_section_banner(line) {
            in_failure_section = false;
            in_captured = false;
            continue;
        } else if is_pytest_subsection_banner(line) {
            in_captured = false;
            continue;
        } else if in_failure_section || in_captured {
            continue;
        }

        if let Some((node_id, status)) = parse_pytest_line(line) {
            results.insert(node_id, status);
        } else if in_summary {
            parse_pytest_grouped_skip(line, &mut results);
        }
    }
    results
}

/// Cap expanded count on one grouped skip line to protect against malformed inputs.
const MAX_GROUPED_SKIPS: usize = 10_000;

/// Parses pytest summary grouped skips: `SKIPPED [N] path/to/test_file.py:line: reason`.
fn parse_pytest_grouped_skip(line: &str, results: &mut TestResults) {
    let Some(rest) = strip_status_keyword(line, "SKIPPED") else {
        return;
    };
    let Some(after_open) = rest.strip_prefix('[') else {
        return;
    };
    let Some((count_str, after_bracket)) = after_open.split_once(']') else {
        return;
    };
    let Ok(count) = count_str.parse::<usize>() else {
        return;
    };
    if count == 0 || count > MAX_GROUPED_SKIPS {
        return;
    }
    let location = after_bracket.trim_start();
    let Some(py_idx) = location.find(".py:") else {
        return;
    };
    let file_part = &location[..py_idx + 3];
    if !is_valid_python_path(file_part) {
        return;
    }
    let after_colon = &location[py_idx + 4..];
    let line_str = after_colon
        .split(':')
        .next()
        .map(str::trim)
        .unwrap_or_default();
    if line_str.is_empty() || !line_str.chars().all(|c| c.is_ascii_digit()) {
        return;
    }
    let base = format!("{}:{line_str}", file_part.replace('\\', "/"));
    if count == 1 {
        results.insert(base, TestStatus::Ignored);
    } else {
        for idx in 1..=count {
            results.insert(format!("{base}#{idx}"), TestStatus::Ignored);
        }
    }
}

fn parse_pytest_line(line: &str) -> Option<(String, TestStatus)> {
    let (status, is_error, rest) = if let Some(rest) = strip_status_keyword(line, "PASSED") {
        (TestStatus::Passed, false, rest)
    } else if let Some(rest) = strip_status_keyword(line, "FAILED") {
        (TestStatus::Failed, false, rest)
    } else if let Some(rest) = strip_status_keyword(line, "ERROR") {
        (TestStatus::Failed, true, rest)
    } else {
        let rest = strip_status_keyword(line, "SKIPPED")?;
        (TestStatus::Ignored, false, rest)
    };

    let candidate = if status == TestStatus::Passed {
        rest.trim()
    } else {
        split_pytest_reason(rest).trim()
    };

    if !is_valid_pytest_node_id(candidate, is_error) {
        return None;
    }
    Some((normalize_pytest_node_id(candidate), status))
}

fn strip_status_keyword<'a>(line: &'a str, keyword: &str) -> Option<&'a str> {
    let rest = line.strip_prefix(keyword)?;
    let next = rest.chars().next()?;
    (next == ' ' || next == '\t').then(|| rest.trim_start())
}

/// Splits `<nodeid> - <reason>` on the first top-level `" - "` outside `[...]` brackets.
fn split_pytest_reason(rest: &str) -> &str {
    let bytes = rest.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && rest[i..].starts_with(" - ") => return &rest[..i],
            _ => {}
        }
        i += 1;
    }
    rest
}

fn is_valid_pytest_node_id(candidate: &str, allow_module_only: bool) -> bool {
    if candidate.is_empty() || has_unbracketed_whitespace(candidate) {
        return false;
    }
    match candidate.split_once("::") {
        Some((file_part, item_part)) => {
            is_valid_python_path(file_part) && is_valid_pytest_item(item_part)
        }
        None => allow_module_only && is_valid_python_path(candidate),
    }
}

fn is_valid_python_path(path: &str) -> bool {
    let Some(stem) = path.strip_suffix(".py") else {
        return false;
    };
    if stem.is_empty() || stem.ends_with(['/', '\\']) {
        return false;
    }
    if path
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\''))
    {
        return false;
    }
    // Reject `path.py:12:` style prefixes while allowing Windows drive letters (`C:\...`).
    for (idx, ch) in path.char_indices() {
        if ch == ':' {
            let bytes = path.as_bytes();
            let is_win_drive = idx == 1
                && bytes[0].is_ascii_alphabetic()
                && bytes.get(2).is_some_and(|&b| b == b'/' || b == b'\\');
            if !is_win_drive {
                return false;
            }
        }
    }
    true
}

fn is_valid_pytest_item(item: &str) -> bool {
    if item.is_empty() || item.starts_with(':') || item.ends_with(':') {
        return false;
    }
    let mut depth = 0usize;
    let mut seg_start = 0usize;
    let bytes = item.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => depth = depth.saturating_sub(1),
            b':' if depth == 0 => {
                if !item[i..].starts_with("::") {
                    return false;
                }
                let seg = &item[seg_start..i];
                if !is_valid_item_segment(seg) {
                    return false;
                }
                i += 2;
                seg_start = i;
                continue;
            }
            _ => {}
        }
        i += 1;
    }
    is_valid_item_segment(&item[seg_start..])
}

fn is_valid_item_segment(seg: &str) -> bool {
    !seg.is_empty() && (!seg.contains('[') || seg.ends_with(']'))
}

fn has_unbracketed_whitespace(s: &str) -> bool {
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 && ch.is_whitespace() => return true,
            _ => {}
        }
    }
    false
}

fn normalize_pytest_node_id(node_id: &str) -> String {
    match node_id.split_once("::") {
        Some((file_part, item_part)) => format!("{}::{item_part}", file_part.replace('\\', "/")),
        None => node_id.replace('\\', "/"),
    }
}

fn is_pytest_summary_header(line: &str) -> bool {
    is_pytest_section_banner(line) && line.contains("short test summary info")
}

fn is_pytest_failure_header(line: &str) -> bool {
    is_pytest_section_banner(line) && (line.contains(" FAILURES ") || line.contains(" ERRORS "))
}

fn is_pytest_section_banner(line: &str) -> bool {
    line.len() > 6 && line.starts_with("===") && line.ends_with("===")
}

fn is_pytest_subsection_banner(line: &str) -> bool {
    line.len() > 6 && line.starts_with("___") && line.ends_with("___")
}

fn is_pytest_captured_header(line: &str) -> bool {
    line.len() > 6 && line.starts_with("---") && line.ends_with("---") && line.contains("Captured ")
}

fn strip_ansi(s: &str) -> Cow<'_, str> {
    if !s.as_bytes().contains(&0x1b) {
        return Cow::Borrowed(s);
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if bytes.get(i) == Some(&b'[') {
                i += 1;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
            } else if bytes.get(i).is_some_and(|b| (0x20..=0x7e).contains(b)) {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    Cow::Owned(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TapDirective {
    Skip,
    Todo,
}

struct SubtestFrame {
    indent: usize,
    name: String,
    has_children: bool,
    any_child_failed: bool,
}

struct PendingTapTest {
    name: String,
    indent: usize,
    status: TestStatus,
    has_children: bool,
    any_child_failed: bool,
    is_suite: bool,
    failure_type: Option<String>,
}

/// Reads `node --test --test-reporter=tap` output into `TestResults`.
///
/// Nested suites and subtests are joined deterministically with `::` (e.g. `suite::subtest`).
/// `# SKIP` and `# TODO` (whether `ok` or `not ok`) map to `TestStatus::Ignored`, matching Node's
/// non-failing `# todo` summary semantics and preventing unfinished TODO tests from counting as
/// passed or failing the build. Container summary lines with child results (passing suites or
/// `failureType: 'subtestsFailed'`) are deduplicated so parent and child outcomes are not counted
/// twice.
pub fn parse_node(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let has_version = has_top_level_tap_version(output);
    let mut started = !has_version;
    let mut stack: Vec<SubtestFrame> = Vec::new();
    let mut pending: Option<PendingTapTest> = None;
    let mut yaml_indent: Option<usize> = None;

    for raw_line in output.split(['\n', '\r']) {
        let clean = strip_ansi(raw_line);
        let (indent, rest) = tap_indent_and_rest(clean.as_ref().trim_end());

        if indent == 0 && rest == "--- stderr ---" {
            flush_pending(&mut pending, &mut results);
            break;
        }
        if !started {
            if indent == 0 && is_tap_version_line(rest) {
                started = true;
            }
            continue;
        }
        if let Some(y_indent) = yaml_indent {
            if consume_yaml_line(indent, rest, y_indent, &mut pending) {
                continue;
            }
            // Recover cleanly when a truncated YAML block never emitted `...`.
            yaml_indent = None;
            flush_pending(&mut pending, &mut results);
            if indent == y_indent && rest == "..." {
                continue;
            }
        }

        if rest.is_empty() {
            continue;
        }
        if rest == "---"
            && let Some(p) = pending.as_ref()
            && indent > p.indent
        {
            yaml_indent = Some(indent);
            continue;
        }

        flush_pending(&mut pending, &mut results);

        if is_bail_out(rest) {
            break;
        }
        if indent == 0 && is_tap_version_line(rest) {
            stack.clear();
            continue;
        }
        if let Some(raw_subtest) = rest.strip_prefix("# Subtest:") {
            pop_frames_at_or_deeper(&mut stack, indent);
            let name = unescape_tap(raw_subtest.trim());
            if !name.is_empty() {
                stack.push(SubtestFrame {
                    indent,
                    name,
                    has_children: false,
                    any_child_failed: false,
                });
            }
            continue;
        }
        if rest.starts_with('#') || is_tap_plan(rest) {
            continue;
        }
        if let Some(parsed) = parse_tap_test_line(rest) {
            pending = build_pending_tap_test(indent, parsed, &mut stack);
        }
    }

    flush_pending(&mut pending, &mut results);
    results
}

fn has_top_level_tap_version(output: &str) -> bool {
    for raw_line in output.split(['\n', '\r']) {
        let clean = strip_ansi(raw_line);
        let (indent, rest) = tap_indent_and_rest(clean.as_ref().trim_end());
        if indent == 0 && rest == "--- stderr ---" {
            break;
        }
        if indent == 0 && is_tap_version_line(rest) {
            return true;
        }
    }
    false
}

/// Returns `true` while still inside the YAML block (`...` transitions out and returns `false` so
/// the caller flushes `pending` immediately after the closing marker).
fn consume_yaml_line(
    indent: usize,
    rest: &str,
    yaml_indent: usize,
    pending: &mut Option<PendingTapTest>,
) -> bool {
    if rest.is_empty() {
        return true;
    }
    if indent == yaml_indent && rest == "..." {
        return false;
    }
    if indent < yaml_indent {
        return false;
    }
    if indent == yaml_indent
        && let Some(p) = pending.as_mut()
    {
        if let Some(val) = rest.strip_prefix("type:") {
            p.is_suite = yaml_scalar(val) == "suite";
        } else if let Some(val) = rest.strip_prefix("failureType:") {
            p.failure_type = Some(yaml_scalar(val).to_string());
        }
    }
    true
}

fn flush_pending(pending: &mut Option<PendingTapTest>, results: &mut TestResults) {
    let Some(p) = pending.take() else { return };
    let skip = match p.status {
        TestStatus::Passed => p.has_children || p.is_suite,
        TestStatus::Ignored => p.has_children,
        TestStatus::Failed => {
            p.has_children
                && (p.any_child_failed || p.failure_type.as_deref() == Some("subtestsFailed"))
        }
    };
    if !skip {
        results.insert(p.name, p.status);
    }
}

fn build_pending_tap_test(
    indent: usize,
    (passed, num, desc, directive): (bool, Option<u64>, String, Option<TapDirective>),
    stack: &mut Vec<SubtestFrame>,
) -> Option<PendingTapTest> {
    pop_frames_deeper_than(stack, indent);
    let closed_frame = if stack.last().is_some_and(|f| f.indent == indent) {
        stack.pop()
    } else {
        None
    };

    let leaf_name = if !desc.is_empty() {
        desc
    } else if let Some(frame) = closed_frame.as_ref() {
        frame.name.clone()
    } else {
        let n = num?;
        format!("test {n}")
    };

    let status = match directive {
        Some(TapDirective::Skip | TapDirective::Todo) => TestStatus::Ignored,
        None if passed => TestStatus::Passed,
        None => TestStatus::Failed,
    };

    let mut full_name = String::new();
    for ancestor in stack.iter_mut() {
        ancestor.has_children = true;
        if status == TestStatus::Failed {
            ancestor.any_child_failed = true;
        }
        if !full_name.is_empty() {
            full_name.push_str("::");
        }
        full_name.push_str(&ancestor.name);
    }
    if !full_name.is_empty() {
        full_name.push_str("::");
    }
    full_name.push_str(&leaf_name);

    let (has_children, any_child_failed) = closed_frame
        .map(|f| (f.has_children, f.any_child_failed))
        .unwrap_or((false, false));

    Some(PendingTapTest {
        name: full_name,
        indent,
        status,
        has_children,
        any_child_failed,
        is_suite: false,
        failure_type: None,
    })
}

fn pop_frames_at_or_deeper(stack: &mut Vec<SubtestFrame>, indent: usize) {
    while stack.last().is_some_and(|f| f.indent >= indent) {
        stack.pop();
    }
}

fn pop_frames_deeper_than(stack: &mut Vec<SubtestFrame>, indent: usize) {
    while stack.last().is_some_and(|f| f.indent > indent) {
        stack.pop();
    }
}

fn tap_indent_and_rest(line: &str) -> (usize, &str) {
    let mut indent = 0usize;
    for (idx, ch) in line.char_indices() {
        match ch {
            ' ' => indent += 1,
            '\t' => indent += 4,
            _ => return (indent, &line[idx..]),
        }
    }
    (indent, "")
}

fn is_tap_version_line(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("TAP version ")
        .map(str::trim)
        .is_some_and(|v| !v.is_empty() && v.chars().all(|c| c.is_ascii_digit()))
}

fn is_tap_plan(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("1..") else {
        return false;
    };
    let token = rest.split([' ', '\t', '#']).next().unwrap_or("");
    !token.is_empty() && token.chars().all(|c| c.is_ascii_digit())
}

fn is_bail_out(trimmed: &str) -> bool {
    trimmed
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("bail out!"))
}

fn yaml_scalar(raw: &str) -> &str {
    raw.trim().trim_matches(['\'', '"', ' '])
}

/// Parses `(ok|not ok)( <num> | - <desc> | <num> - <desc>)[ # (SKIP|TODO)...]`.
/// Rejects bare `ok`/`not ok` or prose lacking both a test number and `-` separator.
fn parse_tap_test_line(trimmed: &str) -> Option<(bool, Option<u64>, String, Option<TapDirective>)> {
    let (passed, rest) = if let Some(r) = trimmed.strip_prefix("not ok") {
        (false, r)
    } else {
        let r = trimmed.strip_prefix("ok")?;
        (true, r)
    };
    let next = rest.chars().next()?;
    if next != ' ' && next != '\t' {
        return None;
    }
    let after_kw = rest.trim_start();
    let (body, directive) = split_tap_directive(after_kw);
    let body = body.trim();
    if body.is_empty() {
        return None;
    }

    let digit_end = body
        .char_indices()
        .find(|&(_, c)| !c.is_ascii_digit())
        .map(|(i, _)| i)
        .unwrap_or(body.len());
    let (num, after_num) = if digit_end > 0
        && (digit_end == body.len() || body[digit_end..].starts_with([' ', '\t']))
    {
        let parsed = body[..digit_end].parse::<u64>().ok()?;
        (Some(parsed), body[digit_end..].trim_start())
    } else {
        (None, body)
    };

    if num.is_none() && !after_num.starts_with('-') {
        return None;
    }
    let raw_desc = after_num
        .strip_prefix('-')
        .map(str::trim_start)
        .unwrap_or(after_num);
    let desc = unescape_tap(raw_desc.trim());
    Some((passed, num, desc, directive))
}

fn split_tap_directive(input: &str) -> (&str, Option<TapDirective>) {
    let mut escaped = false;
    let mut prev_ws = true;
    for (idx, ch) in input.char_indices() {
        if escaped {
            escaped = false;
            prev_ws = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            prev_ws = false;
            continue;
        }
        if ch == '#'
            && prev_ws
            && let Some(dir) = parse_directive_keyword(input[idx + 1..].trim_start())
        {
            return (&input[..idx], Some(dir));
        }
        prev_ws = ch == ' ' || ch == '\t';
    }
    (input, None)
}

fn parse_directive_keyword(after_hash: &str) -> Option<TapDirective> {
    if starts_with_directive(after_hash, "SKIP") {
        Some(TapDirective::Skip)
    } else if starts_with_directive(after_hash, "TODO") {
        Some(TapDirective::Todo)
    } else {
        None
    }
}

fn starts_with_directive(text: &str, keyword: &str) -> bool {
    text.get(..keyword.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(keyword))
        && text[keyword.len()..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
}

/// Unescapes Node's TAP description escapes (`\\` and `\#`) while leaving non-escape backslashes
/// (such as unescaped Windows paths in hand-authored TAP) untouched.
fn unescape_tap(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next @ ('\\' | '#')) = chars.peek()
        {
            out.push(next);
            chars.next();
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "   Compiling x v0.1.0
     Running unittests src/lib.rs (target/debug/deps/nasiko_compress-0f1e2d3c)

running 3 tests
test detect::tests::finds_json ... ok
test policy::tests::slow ... ignored, needs network
test text::tests::wraps ... FAILED

     Running tests/it.rs (target/debug/deps/it-abc123)
test detect::tests::finds_json ... ok
   Doc-tests nasiko_compress
test src/lib.rs - compress (line 10) ... ok
";

    #[test]
    fn reads_every_binary_and_status() {
        let r = parse(LogParserKind::Cargo, OUT);
        assert_eq!(
            r.get("nasiko_compress::detect::tests::finds_json"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("nasiko_compress::policy::tests::slow"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(
            r.get("nasiko_compress::text::tests::wraps"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("it::detect::tests::finds_json"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("doc:nasiko_compress::src/lib.rs - compress (line 10)"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn log_parser_kind_serializes_and_names_swebench_parsers() {
        assert_eq!(LogParserKind::Cargo.swebench_name(), "parse_log_cargo");
        assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
        assert_eq!(LogParserKind::Node.swebench_name(), "parse_log_node");
        assert_eq!(
            serde_json::to_string(&LogParserKind::Cargo).unwrap(),
            "\"cargo\""
        );
        assert_eq!(
            serde_json::to_string(&LogParserKind::Pytest).unwrap(),
            "\"pytest\""
        );
        assert_eq!(
            serde_json::from_str::<LogParserKind>("\"pytest\"").unwrap(),
            LogParserKind::Pytest
        );
        assert_eq!(
            serde_json::to_string(&LogParserKind::Node).unwrap(),
            "\"node\""
        );
        assert_eq!(
            serde_json::from_str::<LogParserKind>("\"node\"").unwrap(),
            LogParserKind::Node
        );
    }

    #[test]
    fn pytest_single_outcomes() {
        assert_eq!(
            parse(
                LogParserKind::Pytest,
                "PASSED tests/test_api.py::test_create_user\n"
            ),
            BTreeMap::from([(
                "tests/test_api.py::test_create_user".into(),
                TestStatus::Passed
            )])
        );
        assert_eq!(
            parse(
                LogParserKind::Pytest,
                "FAILED tests/test_api.py::test_delete_user - AssertionError: 404 != 204\n"
            ),
            BTreeMap::from([(
                "tests/test_api.py::test_delete_user".into(),
                TestStatus::Failed
            )])
        );
        assert_eq!(
            parse(
                LogParserKind::Pytest,
                "SKIPPED tests/test_api.py::test_optional_feature\n"
            ),
            BTreeMap::from([(
                "tests/test_api.py::test_optional_feature".into(),
                TestStatus::Ignored
            )])
        );
        assert_eq!(
            parse(
                LogParserKind::Pytest,
                "ERROR tests/test_api.py::test_database_setup - RuntimeError: boom\n"
            ),
            BTreeMap::from([(
                "tests/test_api.py::test_database_setup".into(),
                TestStatus::Failed
            )])
        );
    }

    #[test]
    fn pytest_realistic_output_ignores_captured_streams_and_tracebacks() {
        let out = "\
============================= test session starts ==============================
platform linux -- Python 3.12.1, pytest-8.3.2, pluggy-1.5.0
collected 5 items

tests/test_api.py .FE.s                                                  [100%]

==================================== ERRORS ====================================
____________________ ERROR at setup of test_database_setup _____________________
    def fixture_setup():
>       raise RuntimeError(\"ERROR tests/test_fake.py::test_in_traceback\")
E       RuntimeError: FAILED tests/test_fake.py::test_in_exception
----------------------------- Captured stdout setup ----------------------------
PASSED tests/test_fake.py::test_captured_stdout
=================================== FAILURES ===================================
_______________________________ test_delete_user _______________________________
    def test_delete_user():
>       assert False
E       AssertionError
----------------------------- Captured stderr call -----------------------------
SKIPPED tests/test_fake.py::test_captured_stderr
=========================== short test summary info ============================
\x1b[32mPASSED\x1b[0m tests/test_api.py::test_create_user
PASSED tests/test_api.py::TestAdmin::test_permissions
SKIPPED tests/test_api.py::test_optional_feature
XFAIL tests/test_api.py::test_expected_fail
XPASS tests/test_api.py::test_unexpected_pass
FAILED tests/test_api.py::test_delete_user - AssertionError: expected 204
ERROR tests/test_api.py::test_database_setup - RuntimeError: db down
ERROR tests/test_broken_module.py - ImportError: missing dep
============= 1 failed, 2 passed, 1 skipped, 1 xfailed, 1 error in 0.14s =============
--- stderr ---
PASSED tests/test_fake.py::test_after_stderr_marker
";
        let r = parse(LogParserKind::Pytest, out);
        assert_eq!(
            r.get("tests/test_api.py::test_create_user"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::TestAdmin::test_permissions"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_optional_feature"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_delete_user"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_database_setup"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_broken_module.py"),
            Some(&TestStatus::Failed)
        );
        assert!(!r.contains_key("tests/test_api.py::test_expected_fail"));
        assert!(!r.contains_key("tests/test_api.py::test_unexpected_pass"));
        assert!(!r.keys().any(|k| k.contains("test_fake.py")));
        assert_eq!(r.len(), 6);
    }

    #[test]
    fn pytest_parameterized_and_special_punctuation_node_ids() {
        let out = "\
=========================== short test summary info ============================
PASSED tests/test_api.py::test_user[admin-123]
PASSED tests/test_api.py::test_math[1 - 2::3]
FAILED tests/test_api.py::test_chars[a/b,c:d;e=f+g!@#$%^&*()] - AssertionError: x - y
PASSED tests/test_api.py::test_nested[a[0]]
PASSED tests/test_api.py::test_bracket_literal[[]
PASSED tests/test_api.py::TestSuite[cfg-1]::test_case[v2.0_alpha]
";
        let r = parse(LogParserKind::Pytest, out);
        assert_eq!(
            r.get("tests/test_api.py::test_user[admin-123]"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_math[1 - 2::3]"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_chars[a/b,c:d;e=f+g!@#$%^&*()]"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_nested[a[0]]"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_bracket_literal[[]"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_api.py::TestSuite[cfg-1]::test_case[v2.0_alpha]"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.len(), 6);
    }

    #[test]
    fn pytest_normalizes_windows_separators_in_file_path_only() {
        let out = "\
PASSED tests\\sub\\test_api.py::test_create_user
FAILED C:\\repo\\tests\\test_api.py::test_param[a\\b] - AssertionError
ERROR tests\\conftest.py - ImportError: bad import
";
        let r = parse(LogParserKind::Pytest, out);
        assert_eq!(
            r.get("tests/sub/test_api.py::test_create_user"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("C:/repo/tests/test_api.py::test_param[a\\b]"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(r.get("tests/conftest.py"), Some(&TestStatus::Failed));
        assert_eq!(r.len(), 3);
    }

    #[test]
    fn pytest_handles_empty_no_summary_and_malformed_lines() {
        assert!(parse(LogParserKind::Pytest, "").is_empty());
        assert!(parse(LogParserKind::Pytest, "   \n\t\n").is_empty());

        let no_summary = "\
============================= test session starts ==============================
collected 0 items
ERROR: could not connect to database
PASSED check complete
FAILED to initialize worker
SKIPPED [1] tests/test_api.py:12: requires redis
=== no tests ran in 0.01s ===
";
        assert!(parse(LogParserKind::Pytest, no_summary).is_empty());

        let malformed = "\
PASSED
PASSED
FAILED - missing node id
FAILED tests/test_api.py::
FAILED tests/test_api.py::test_unclosed[abc
FAILED tests/test_api.py::bad space::test_x
PASSED .py::test_missing_stem
PASSED tests/.py::test_missing_stem
PASSED tests/test_api.py
FAILED tests/test_api.py
SKIPPED tests/test_api.py
ERROR db::connect
ERROR tests/test_api.py:12: syntax error
ERROR collecting tests/test_api.py
=================================== FAILURES ===================================
_______________________________ test_some_failure ______________________________
PASSED tests/test_api.py::test_inside_failure_traceback
----------------------------- Captured stdout call -----------------------------
PASSED tests/test_api.py::test_inside_captured
--- stderr ---
PASSED tests/test_api.py::test_inside_stderr
\x1béinvalid line
";
        assert!(parse(LogParserKind::Pytest, malformed).is_empty());
        assert_eq!(
            parse(
                LogParserKind::Pytest,
                "\x1b[32mPASSED\x1b[0m tests/test_api.py::test_caf\u{00e9}\n"
            ),
            BTreeMap::from([(
                "tests/test_api.py::test_caf\u{00e9}".into(),
                TestStatus::Passed
            )])
        );
    }

    #[test]
    fn pytest_duplicate_identifiers_are_last_wins() {
        let out = "\
=========================== short test summary info ============================
PASSED tests/test_api.py::test_teardown_boom
ERROR tests/test_api.py::test_teardown_boom - RuntimeError: teardown failed
FAILED tests/test_api.py::test_flaky_rerun - AssertionError
PASSED tests/test_api.py::test_flaky_rerun
";
        let r = parse(LogParserKind::Pytest, out);
        assert_eq!(
            r.get("tests/test_api.py::test_teardown_boom"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_api.py::test_flaky_rerun"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn pytest_parses_grouped_skipped_summary_lines() {
        let out = "\
============================= test session starts ==============================
collected 4 items

tests/test_probes.py .sss                                                [100%]

==================================== PASSES ====================================
----------------------------- Captured stdout call -----------------------------
SKIPPED [1] tests/test_fake.py:9: spoofed in stdout
=========================== short test summary info ============================
PASSED tests/test_probes.py::test_ok
SKIPPED [1] tests/test_probes.py:11: requires redis
SKIPPED [2] tests\\sub\\test_multi.py:25: windows only: win32
========================= 1 passed, 3 skipped in 0.02s =========================
";
        let r = parse(LogParserKind::Pytest, out);
        assert_eq!(
            r.get("tests/test_probes.py::test_ok"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.get("tests/test_probes.py:11"), Some(&TestStatus::Ignored));
        assert_eq!(
            r.get("tests/sub/test_multi.py:25#1"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(
            r.get("tests/sub/test_multi.py:25#2"),
            Some(&TestStatus::Ignored)
        );
        assert!(!r.keys().any(|k| k.contains("test_fake.py")));
        assert_eq!(r.len(), 4);
    }

    #[test]
    fn node_single_outcomes_and_directives_hand_authored() {
        assert_eq!(
            parse(LogParserKind::Node, "ok 1 - adds numbers\n"),
            BTreeMap::from([("adds numbers".into(), TestStatus::Passed)])
        );
        assert_eq!(
            parse(LogParserKind::Node, "not ok 1 - handles null\n"),
            BTreeMap::from([("handles null".into(), TestStatus::Failed)])
        );
        assert_eq!(
            parse(
                LogParserKind::Node,
                "ok 1 - skips redis # SKIP needs redis\n"
            ),
            BTreeMap::from([("skips redis".into(), TestStatus::Ignored)])
        );
        assert_eq!(
            parse(
                LogParserKind::Node,
                "not ok 1 - pending feature # TODO not implemented yet\n\
                 ok 2 - todo passing # TODO\n"
            ),
            BTreeMap::from([
                ("pending feature".into(), TestStatus::Ignored),
                ("todo passing".into(), TestStatus::Ignored),
            ])
        );
        // Hash inside test name without directive keyword stays intact.
        assert_eq!(
            parse(
                LogParserKind::Node,
                "ok 1 - fixes issue #123 and adds \\#4\n"
            ),
            BTreeMap::from([("fixes issue #123 and adds #4".into(), TestStatus::Passed)])
        );
    }

    #[test]
    fn node_multiple_numbered_and_unnumbered_tests_hand_authored() {
        let out = "\
TAP version 13
1..5
ok 1 - first test
not ok 2 - second test
ok 3 without dash
ok - unnumbered with dash
ok 5
";
        let r = parse(LogParserKind::Node, out);
        assert_eq!(r.get("first test"), Some(&TestStatus::Passed));
        assert_eq!(r.get("second test"), Some(&TestStatus::Failed));
        assert_eq!(r.get("without dash"), Some(&TestStatus::Passed));
        assert_eq!(r.get("unnumbered with dash"), Some(&TestStatus::Passed));
        assert_eq!(r.get("test 5"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn node_captured_real_output_multi_file_nested_and_yaml() {
        // Captured verbatim from `node v26.13.0 --test --test-reporter=tap`.
        let out = concat!(
            "TAP version 13\n",
            "# ok 99 - fake stdout line inside test\n",
            "# Subtest: single passing top-level test\n",
            "ok 1 - single passing top-level test\n",
            "  ---\n",
            "  duration_ms: 0.329375\n",
            "  type: 'test'\n",
            "  ...\n",
            "# Subtest: failing assertion\n",
            "not ok 2 - failing assertion\n",
            "  ---\n",
            "  duration_ms: 0.517875\n",
            "  type: 'test'\n",
            "  location: '/repo/sample.test.mjs:8:1'\n",
            "  failureType: 'testCodeFailure'\n",
            "  error: |-\n",
            "    Expected values to be strictly equal:\n",
            "    \n",
            "    1 !== 2\n",
            "    \n",
            "  code: 'ERR_ASSERTION'\n",
            "  ...\n",
            "# Subtest: skipped via option\n",
            "ok 3 - skipped via option # SKIP needs redis\n",
            "  ---\n",
            "  duration_ms: 0.04775\n",
            "  type: 'test'\n",
            "  ...\n",
            "# Subtest: todo test failing\n",
            "not ok 4 - todo test failing # TODO not implemented yet\n",
            "  ---\n",
            "  duration_ms: 0.256\n",
            "  type: 'test'\n",
            "  failureType: 'testCodeFailure'\n",
            "  ...\n",
            "# Subtest: todo test passing\n",
            "ok 5 - todo test passing # TODO\n",
            "  ---\n",
            "  duration_ms: 0.039958\n",
            "  type: 'test'\n",
            "  ...\n",
            "# Subtest: nested parent\n",
            "    # Subtest: child passes\n",
            "    ok 1 - child passes\n",
            "      ---\n",
            "      duration_ms: 0.061667\n",
            "      type: 'test'\n",
            "      ...\n",
            "    # Subtest: child fails\n",
            "    not ok 2 - child fails\n",
            "      ---\n",
            "      duration_ms: 0.332209\n",
            "      type: 'test'\n",
            "      error: |-\n",
            "        Expected values to be strictly equal:\n",
            "        + actual - expected\n",
            "        \n",
            "        + 'ok 1 - fake'\n",
            "        - 'not ok 2 - fake'\n",
            "        \n",
            "      ...\n",
            "    # Subtest: child skipped\n",
            "    ok 3 - child skipped # SKIP\n",
            "      ---\n",
            "      duration_ms: 0.052584\n",
            "      type: 'test'\n",
            "      ...\n",
            "    1..3\n",
            "not ok 6 - nested parent\n",
            "  ---\n",
            "  duration_ms: 0.719583\n",
            "  type: 'test'\n",
            "  failureType: 'subtestsFailed'\n",
            "  error: '1 subtest failed'\n",
            "  code: 'ERR_TEST_FAILURE'\n",
            "  ...\n",
            "# Subtest: Math suite\n",
            "    # Subtest: adds \\#1\n",
            "    ok 1 - adds \\#1\n",
            "      ---\n",
            "      duration_ms: 0.047375\n",
            "      type: 'test'\n",
            "      ...\n",
            "    1..1\n",
            "ok 7 - Math suite\n",
            "  ---\n",
            "  duration_ms: 0.161042\n",
            "  type: 'suite'\n",
            "  ...\n",
            "1..7\n",
            "# tests 10\n",
            "# suites 1\n",
            "# pass 3\n",
            "# fail 2\n",
            "# cancelled 0\n",
            "# skipped 2\n",
            "# todo 2\n",
            "# duration_ms 46.494583\n",
        );
        let r = parse_node(out);
        assert_eq!(
            r.get("single passing top-level test"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.get("failing assertion"), Some(&TestStatus::Failed));
        assert_eq!(r.get("skipped via option"), Some(&TestStatus::Ignored));
        assert_eq!(r.get("todo test failing"), Some(&TestStatus::Ignored));
        assert_eq!(r.get("todo test passing"), Some(&TestStatus::Ignored));
        assert_eq!(
            r.get("nested parent::child passes"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("nested parent::child fails"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("nested parent::child skipped"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(r.get("Math suite::adds #1"), Some(&TestStatus::Passed));
        // Parent containers with child results are not double-counted.
        assert!(!r.contains_key("nested parent"));
        assert!(!r.contains_key("Math suite"));
        assert!(!r.keys().any(|k| k.contains("fake")));
        assert_eq!(r.len(), 9);
    }

    #[test]
    fn node_captured_real_output_parent_error_hook_failure_and_empty_suite() {
        // Captured from `node v26.13.0 --test --test-reporter=tap`.
        let out = "\
TAP version 13
# Subtest: Suite A
    # Subtest: Nested Suite B
        # Subtest: deep leaf
        ok 1 - deep leaf
          ---
          duration_ms: 0.267459
          type: 'test'
          ...
        1..1
    ok 1 - Nested Suite B
      ---
      duration_ms: 0.858
      type: 'suite'
      ...
    1..1
ok 1 - Suite A
  ---
  duration_ms: 1.251625
  type: 'suite'
  ...
# Subtest: Skipped Suite
ok 2 - Skipped Suite # SKIP disabled
  ---
  duration_ms: 0.028667
  type: 'suite'
  ...
# Subtest: empty suite
ok 3 - empty suite
  ---
  duration_ms: 0.178
  type: 'suite'
  ...
# Subtest: parent throws after passing child
    # Subtest: passing child
    ok 1 - passing child
      ---
      duration_ms: 0.038791
      type: 'test'
      ...
    1..1
not ok 4 - parent throws after passing child
  ---
  duration_ms: 0.127458
  type: 'test'
  failureType: 'testCodeFailure'
  error: 'parent boom'
  ...
# Subtest: Hook failure suite
    # Subtest: skipped because before failed
    not ok 1 - skipped because before failed
      ---
      duration_ms: 0
      type: 'test'
      failureType: 'cancelledByParent'
      ...
    1..1
not ok 5 - Hook failure suite
  ---
  duration_ms: 0.064875
  type: 'suite'
  failureType: 'hookFailed'
  error: 'before hook failed'
  ...
1..5
# tests 3
# suites 4
# pass 2
# fail 1
# cancelled 1
# skipped 0
# todo 0
";
        let r = parse(LogParserKind::Node, out);
        assert_eq!(
            r.get("Suite A::Nested Suite B::deep leaf"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.get("Skipped Suite"), Some(&TestStatus::Ignored));
        // Empty passing suite is omitted rather than counted as a passing test.
        assert!(!r.contains_key("empty suite"));
        assert!(!r.contains_key("Suite A"));
        assert!(!r.contains_key("Suite A::Nested Suite B"));
        // Parent's own thrown error is preserved when its children all passed.
        assert_eq!(
            r.get("parent throws after passing child::passing child"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("parent throws after passing child"),
            Some(&TestStatus::Failed)
        );
        // Cancelled child already marks Hook failure suite failed without double-counting.
        assert_eq!(
            r.get("Hook failure suite::skipped because before failed"),
            Some(&TestStatus::Failed)
        );
        assert!(!r.contains_key("Hook failure suite"));
        assert_eq!(r.len(), 5);
    }

    #[test]
    fn node_yaml_diagnostic_blocks_ignore_embedded_tap_like_text() {
        let out = "\
TAP version 13
not ok 1 - rejects spoofed yaml
  ---
  duration_ms: 1.0
  type: 'test'
  error: |-
    ok 2 - must stay inside yaml
    not ok 3 - must stay inside yaml
    type: 'suite'
    ...
  ...
ok 2 - runs after yaml
  ---
  duration_ms: 0.2
  type: 'test'
  ...
1..2
";
        let r = parse(LogParserKind::Node, out);
        assert_eq!(r.get("rejects spoofed yaml"), Some(&TestStatus::Failed));
        assert_eq!(r.get("runs after yaml"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn node_handles_ansi_and_crlf_line_endings_hand_authored() {
        let out = concat!(
            "\x1b[36mTAP version 13\x1b[0m\r\n",
            "\x1b[90m# Subtest: ansi suite\x1b[0m\r\n",
            "    \x1b[32mok 1 - passes with ansi\x1b[0m\r\n",
            "    \x1b[31mnot ok 2 - fails with ansi\x1b[0m\r\n",
            "    1..2\r\n",
            "not ok 1 - ansi suite\r\n",
            "  ---\r\n",
            "  type: 'suite'\r\n",
            "  failureType: 'subtestsFailed'\r\n",
            "  ...\r\n",
            "1..1\r\n",
        );
        let r = parse(LogParserKind::Node, out);
        assert_eq!(
            r.get("ansi suite::passes with ansi"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("ansi suite::fails with ansi"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(r.len(), 2);

        // Standalone `\r` separators must also split TAP records cleanly.
        let cr_only = "ok 1 - first cr\rnot ok 2 - second cr\r";
        assert_eq!(
            parse(LogParserKind::Node, cr_only),
            BTreeMap::from([
                ("first cr".into(), TestStatus::Passed),
                ("second cr".into(), TestStatus::Failed),
            ])
        );
    }

    #[test]
    fn node_handles_empty_and_truncated_output_safely() {
        assert!(parse(LogParserKind::Node, "").is_empty());
        assert!(parse(LogParserKind::Node, "   \r\n\t\n").is_empty());
        assert!(parse(LogParserKind::Node, "TAP version 13\n1..0\n# tests 0\n").is_empty());

        // Truncated inside YAML and open nested subtest without closing summary lines.
        let truncated = "\
TAP version 13
# Subtest: outer
    # Subtest: finished before crash
    ok 1 - finished before crash
      ---
      duration_ms: 0.1
      error: |-
        partial yaml without closing ellipsis
# Subtest: sibling after unclosed outer
ok 2 - sibling after unclosed outer
";
        let r = parse(LogParserKind::Node, truncated);
        assert_eq!(
            r.get("outer::finished before crash"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("sibling after unclosed outer"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.len(), 2);

        // Truncated immediately after a test point line (still inside YAML block).
        let truncated_mid_yaml = "ok 1 - completes cleanly\n  ---\n  duration_ms: 0.4";
        assert_eq!(
            parse(LogParserKind::Node, truncated_mid_yaml),
            BTreeMap::from([("completes cleanly".into(), TestStatus::Passed)])
        );
    }

    #[test]
    fn node_rejects_malformed_and_arbitrary_text_without_panicking() {
        let out = "\
ok starting worker
not ok to ignore prose
okay 1 - wrong keyword
ok 1abc - malformed number
ok
not ok
# tests 10
# suites 2
# pass 8
# fail 2
1..2
# Subtest:
ok 1 - real top-level test
\x1b[32mok\x1b[0m
--- stderr ---
ok 99 - spoofed from stderr
not ok 100 - spoofed error from stderr
";
        assert_eq!(
            parse(LogParserKind::Node, out),
            BTreeMap::from([("real top-level test".into(), TestStatus::Passed)])
        );

        // Pre-header stdout noise (as emitted under --test-isolation=none) is ignored before `TAP version 13`.
        let pre_header_noise = "\
ok 50 - raw stdout spoof
not ok 51 - raw stdout spoof
TAP version 13
ok 1 - isolated test
1..1
";
        assert_eq!(
            parse(LogParserKind::Node, pre_header_noise),
            BTreeMap::from([("isolated test".into(), TestStatus::Passed)])
        );
    }

    #[test]
    fn node_duplicate_identifiers_are_last_wins() {
        // Mirrors duplicate `shared::same name` across multiple test files or reruns.
        let out = "\
TAP version 13
# Subtest: shared
    # Subtest: same name
    ok 1 - same name
      ---
      type: 'test'
      ...
    1..1
ok 1 - shared
  ---
  type: 'suite'
  ...
# Subtest: shared
    # Subtest: same name
    not ok 1 - same name
      ---
      type: 'test'
      ...
    1..1
not ok 2 - shared
  ---
  type: 'suite'
  failureType: 'subtestsFailed'
  ...
ok 3 - flaky_retry
not ok 4 - flaky_retry
ok 5 - flaky_retry
1..5
";
        let r = parse(LogParserKind::Node, out);
        assert_eq!(r.get("shared::same name"), Some(&TestStatus::Failed));
        assert_eq!(r.get("flaky_retry"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 2);
    }

    #[test]
    fn node_bail_out_preserves_prior_results_and_ignores_trailing_lines() {
        let out = "\
TAP version 13
ok 1 - boots database
not ok 2 - runs migrations
Bail out! database connection lost
ok 3 - should never be recorded
";
        let r = parse(LogParserKind::Node, out);
        assert_eq!(r.get("boots database"), Some(&TestStatus::Passed));
        assert_eq!(r.get("runs migrations"), Some(&TestStatus::Failed));
        assert!(!r.contains_key("should never be recorded"));
        assert_eq!(r.len(), 2);

        assert!(
            parse(
                LogParserKind::Node,
                "TAP version 13\nBail out! immediate abort\nok 1 - unreachable\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn node_file_wrapped_subtests_and_captured_timeouts_hooks_import_errors() {
        // Node 18/20 style file-wrapped TAP prevents identical leaf names in separate files from colliding.
        let file_wrapped = "\
TAP version 13
# Subtest: tests/a.test.js
    # Subtest: works
    ok 1 - works
      ---
      duration_ms: 0.4
      ...
    1..1
ok 1 - tests/a.test.js
  ---
  duration_ms: 12.0
  ...
# Subtest: tests/b.test.js
    # Subtest: works
    not ok 1 - works
      ---
      duration_ms: 0.5
      ...
    1..1
not ok 2 - tests/b.test.js
  ---
  duration_ms: 13.0
  ...
1..2
";
        let wrapped = parse(LogParserKind::Node, file_wrapped);
        assert_eq!(
            wrapped.get("tests/a.test.js::works"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            wrapped.get("tests/b.test.js::works"),
            Some(&TestStatus::Failed)
        );
        assert!(!wrapped.contains_key("tests/a.test.js"));
        assert!(!wrapped.contains_key("tests/b.test.js"));
        assert_eq!(wrapped.len(), 2);

        // Captured from `node v26.13.0 --test --test-reporter=tap`: timeouts, empty-suite before hook,
        // failing after hook with passing child, and top-level ESM import failure.
        let captured = "\
TAP version 13
# Subtest: empty suite before fail
not ok 1 - empty suite before fail
  ---
  duration_ms: 0.33225
  type: 'suite'
  failureType: 'hookFailed'
  error: 'empty suite before boom'
  ...
# Subtest: parent timeouts after passing child
    # Subtest: quick pass
    ok 1 - quick pass
      ---
      duration_ms: 0.069833
      type: 'test'
      ...
    1..1
not ok 2 - parent timeouts after passing child
  ---
  duration_ms: 16.4395
  type: 'test'
  failureType: 'testTimeoutFailure'
  error: 'test timed out after 15ms'
  ...
# Error [ERR_MODULE_NOT_FOUND]: Cannot find module '/repo/missing_mod.mjs' imported from /repo/broken.test.mjs
# Subtest: /repo/broken.test.mjs
not ok 3 - /repo/broken.test.mjs
  ---
  duration_ms: 28.198541
  type: 'test'
  failureType: 'testCodeFailure'
  exitCode: 1
  ...
1..3
";
        let r = parse(LogParserKind::Node, captured);
        assert_eq!(r.get("empty suite before fail"), Some(&TestStatus::Failed));
        assert_eq!(
            r.get("parent timeouts after passing child::quick pass"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("parent timeouts after passing child"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(r.get("/repo/broken.test.mjs"), Some(&TestStatus::Failed));
        assert_eq!(r.len(), 4);
    }
}
