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
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::Pytest => "parse_log_pytest",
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
/// Cargo, or use the pytest node ID (`path/to/test_file.py::test_name`) for Pytest.
pub type TestResults = BTreeMap<String, TestStatus>;

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
        LogParserKind::Pytest => parse_pytest(output),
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
        assert_eq!(
            serde_json::to_string(&LogParserKind::Pytest).unwrap(),
            "\"pytest\""
        );
        assert_eq!(
            serde_json::from_str::<LogParserKind>("\"pytest\"").unwrap(),
            LogParserKind::Pytest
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
}
