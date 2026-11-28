//! Turning test-runner output into one status per test.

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

/// Test name → status. Names are prefixed with their test binary (`crate::path::test`), since
/// two binaries can hold tests of the same name.
pub type TestResults = BTreeMap<String, TestStatus>;

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
        LogParserKind::Pytest => parse_pytest(output),
    }
}

/// Reads the short summary of `pytest -rA` the way SWE-bench's `parse_log_pytest` does, so a
/// dataset's test lists match what the public grader computes: a line starting with a status
/// word names its test as the next whitespace-separated token (a `FAILED` line's ` - message`
/// is folded in first), skip counts are omitted, and a later line for the same name wins. `XFAIL` counts as passed and
/// `ERROR` as failed, as SWE-bench grades them.
fn parse_pytest(output: &str) -> TestResults {
    const STATUSES: [(&str, TestStatus); 5] = [
        ("FAILED", TestStatus::Failed),
        ("PASSED", TestStatus::Passed),
        ("SKIPPED", TestStatus::Ignored),
        ("ERROR", TestStatus::Failed),
        ("XFAIL", TestStatus::Passed),
    ];
    let mut results = TestResults::new();
    for line in output.lines() {
        let Some(&(word, status)) = STATUSES.iter().find(|(w, _)| line.starts_with(*w)) else {
            continue;
        };
        let line = if word == "FAILED" {
            line.replace(" - ", " ")
        } else {
            line.to_string()
        };
        if let Some(name) = line.split_whitespace().nth(1) {
            if word == "SKIPPED"
                && name
                    .strip_prefix('[')
                    .and_then(|v| v.strip_suffix(']'))
                    .is_some_and(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
            {
                continue;
            }
            results.insert(name.to_string(), status);
        }
    }
    results
}

/// Exact pytest observations before converting to the SWE-bench key format.
#[derive(Debug, Default, PartialEq)]
pub struct PytestSummary {
    pub tests: TestResults,
    pub collection_errors: Vec<String>,
    pub contradictory: bool,
}

/// Pytest separates a reason from a node ID with " - ". Parameter labels may contain
/// that delimiter, spaces and nested brackets.
fn node_id(text: &str) -> &str {
    let mut depth = 0usize;
    for (pos, ch) in text.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ' ' if depth == 0 && text[pos..].starts_with(" - ") => return text[..pos].trim_end(),
            _ => {}
        }
    }
    text.trim_end()
}

pub fn pytest_summary(output: &str) -> PytestSummary {
    let mut summary = PytestSummary::default();
    for line in output.lines() {
        let Some((word, rest)) = line.split_once(char::is_whitespace) else {
            continue;
        };
        let status = match word {
            "FAILED" | "ERROR" => TestStatus::Failed,
            "PASSED" | "XFAIL" | "XPASS" => TestStatus::Passed,
            "SKIPPED" => TestStatus::Ignored,
            _ => continue,
        };
        let id = node_id(rest.trim_start());
        if id.is_empty() || (word == "SKIPPED" && id.starts_with('[')) {
            continue;
        }
        if word == "ERROR" && !id.contains("::") {
            summary.collection_errors.push(id.to_string());
            continue;
        }
        let stored = summary.tests.entry(id.to_string()).or_insert(status);
        if *stored != status {
            summary.contradictory = true;
            if status == TestStatus::Failed || *stored == TestStatus::Failed {
                *stored = TestStatus::Failed;
            } else {
                *stored = TestStatus::Ignored;
            }
        }
    }
    summary
}

/// Both replay entry points need identifiers that the published public grader can recheck.
pub fn parse_for_grading(kind: LogParserKind, log: &str) -> Result<TestResults, &'static str> {
    if kind == LogParserKind::Cargo {
        return Ok(parse_cargo(log));
    }
    let native = pytest_summary(log);
    if !native.collection_errors.is_empty() {
        return Err("pytest_collection_error");
    }
    if native.contradictory {
        return Err("pytest_conflicting_outcomes");
    }
    let public = parse_pytest(log);
    if public != native.tests {
        return Err("pytest_nonportable_id");
    }
    Ok(public)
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

    // Handwritten format edge cases. Captured pytest 7 and 8 summaries are tested below.
    const PYTEST_OUT: &str = "\
..Fsxs                                                                    [100%]
==================================== PASSES ====================================
=========================== short test summary info ============================
PASSED tests/test_dates.py::test_parse
PASSED tests/test_dates.py::TestRange::test_open[a b-1]
SKIPPED [1] tests/test_dates.py:30: needs tz data
XFAIL tests/test_dates.py::test_leap - known bug
FAILED tests/test_dates.py::test_empty - ValueError: empty string
ERROR tests/test_io.py::test_read - fixture 'tmp' not found
ERROR tests/test_broken.py
  PASSED tests/indented_is_not_a_summary_line.py::t
XPASS tests/test_dates.py::test_flaky
";

    #[test]
    fn reads_the_pytest_short_summary_like_swe_bench() {
        let r = parse(LogParserKind::Pytest, PYTEST_OUT);
        let status = |name: &str| r.get(name).copied();
        assert_eq!(
            status("tests/test_dates.py::test_parse"),
            Some(TestStatus::Passed)
        );
        // A parametrised id keeps only its first token, exactly as SWE-bench reads it.
        assert_eq!(
            status("tests/test_dates.py::TestRange::test_open[a"),
            Some(TestStatus::Passed)
        );
        assert_eq!(status("[1]"), None);
        assert_eq!(
            status("tests/test_dates.py::test_leap"),
            Some(TestStatus::Passed)
        );
        assert_eq!(
            status("tests/test_dates.py::test_empty"),
            Some(TestStatus::Failed)
        );
        assert_eq!(
            status("tests/test_io.py::test_read"),
            Some(TestStatus::Failed)
        );
        assert_eq!(status("tests/test_broken.py"), Some(TestStatus::Failed));
        assert_eq!(r.len(), 6, "{r:?}");
    }

    #[test]
    fn a_later_pytest_line_for_the_same_test_wins() {
        let r = parse(
            LogParserKind::Pytest,
            "FAILED tests/a.py::t - boom\nPASSED tests/a.py::t\n",
        );
        assert_eq!(r.get("tests/a.py::t"), Some(&TestStatus::Passed));
    }

    #[test]
    fn captured_summaries_match_pinned_public_grader() {
        let expected = serde_json::from_str::<TestResults>(include_str!(
            "../tests/fixtures/pytest/public.json"
        ))
        .unwrap();
        for log in [
            include_str!("../tests/fixtures/pytest/7.4.4.txt"),
            include_str!("../tests/fixtures/pytest/8.3.5.txt"),
        ] {
            assert_eq!(parse(LogParserKind::Pytest, log), expected);
            assert_eq!(
                parse_for_grading(LogParserKind::Pytest, log),
                Err("pytest_collection_error")
            );
        }
    }

    #[test]
    fn native_summary_retains_identity_collection_failures_and_the_worst_observation() {
        let log = include_str!("../tests/fixtures/pytest/8.3.5.txt");
        let summary = pytest_summary(log);
        for id in ["a b", "a c"] {
            assert_eq!(
                summary.tests[&format!("tests/test_examples.py::test_with_spaces[{id}]")],
                TestStatus::Passed
            );
        }
        assert_eq!(summary.collection_errors, ["tests/test_collection.py"]);
        assert_eq!(
            summary.tests["tests/test_examples.py::test_unexpected"],
            TestStatus::Passed
        );
        let name = "tests/example.py::TestNested::test_param[a - [b c]]";
        for (first, second) in [("FAILED", "PASSED"), ("PASSED", "FAILED")] {
            let s = pytest_summary(&format!(
                "{first} {name} - run one\n{second} {name} - run two"
            ));
            assert_eq!(s.tests[name], TestStatus::Failed);
            assert!(s.contradictory);
        }
    }

    #[test]
    fn incomplete_or_contradictory_pytest_runs_cannot_qualify_or_grade() {
        for (log, reason) in [
            (
                "ERROR tests/test_module.py - collection failed",
                "pytest_collection_error",
            ),
            (
                "FAILED tests/t.py::test_name - different\nPASSED tests/t.py::test_name",
                "pytest_conflicting_outcomes",
            ),
            ("PASSED tests/t.py::test_p[a b]", "pytest_nonportable_id"),
        ] {
            assert_eq!(parse_for_grading(LogParserKind::Pytest, log), Err(reason));
        }
        let log = "PASSED tests/t.py::test_ok\nFAILED tests/t.py::test_no - reason";
        assert_eq!(
            parse_for_grading(LogParserKind::Pytest, log).unwrap(),
            parse(LogParserKind::Pytest, log)
        );
    }

    #[test]
    fn parsers_keep_their_swe_bench_names() {
        assert_eq!(LogParserKind::Cargo.swebench_name(), "parse_log_cargo");
        assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
    }
}
