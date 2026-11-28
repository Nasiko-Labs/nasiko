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

/// Reads `pytest -rA` output. A result is either a summary line (`PASSED tests/a.py::test_x`,
/// `FAILED tests/a.py::test_x - reason`) or a verbose line (`tests/a.py::test_x PASSED [ 50%]`).
/// Test ids are kept exactly as pytest prints them (`path::test`, `path::Class::test`), so they
/// match the names a task's `FAIL_TO_PASS` / `PASS_TO_PASS` lists carry.
fn parse_pytest(output: &str) -> TestResults {
    let mut results = TestResults::new();
    for line in output.lines().map(str::trim) {
        if let Some((name, status)) = pytest_result(line) {
            results.insert(name, status);
        }
    }
    results
}

/// One pytest result line, as `(test id, status)`.
fn pytest_result(line: &str) -> Option<(String, TestStatus)> {
    // Summary form: `<STATUS> <test id>[ - <reason>]`.
    if let Some((status, rest)) = line.split_once(char::is_whitespace)
        && let Some(status) = pytest_status(status)
    {
        let token = rest.split_whitespace().next()?;
        // `SKIPPED [1] tests/a.py:12: reason` names a location, not one test.
        if !token.starts_with('[') && is_pytest_id(token) {
            return Some((token.to_string(), status));
        }
    }
    // Verbose form: `<test id> <STATUS>[ [ nn%]]`.
    let mut parts = line.split_whitespace();
    let name = parts.next()?;
    let status = pytest_status(parts.next()?)?;
    is_pytest_id(name).then(|| (name.to_string(), status))
}

/// The status a pytest outcome word names. `XPASS` counts as failed: SWE-bench's grader only
/// counts `PASSED`, and a strict-xfail repository treats an unexpected pass as a failure too.
fn pytest_status(token: &str) -> Option<TestStatus> {
    Some(match token {
        "PASSED" => TestStatus::Passed,
        "FAILED" | "ERROR" | "XPASS" => TestStatus::Failed,
        "SKIPPED" | "XFAIL" => TestStatus::Ignored,
        _ => return None,
    })
}

/// Whether `token` looks like a pytest test id rather than prose or a summary counter. Keeps
/// `PASSED …` summary lines from recording `1` or `[1]` as tests.
fn is_pytest_id(token: &str) -> bool {
    token.contains("::") || token.ends_with(".py") || token.contains(".py:")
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

    const PYTEST_OUT: &str =
        "============================= test session starts ==============================
collected 5 items

tests/test_math.py::test_add PASSED                                      [ 20%]
tests/test_math.py::TestDiv::test_divide FAILED                          [ 40%]
tests/test_math.py::test_skip SKIPPED (needs network)                    [ 60%]
tests/test_math.py::test_flaky ERROR                                     [ 80%]
tests/test_math.py::test_expected_failure XFAIL                          [100%]

=================================== FAILURES ===================================
__________________________________ test_divide __________________________________

=========================== short test summary info ============================
PASSED tests/test_math.py::test_add
FAILED tests/test_math.py::TestDiv::test_divide - ZeroDivisionError: division by zero
SKIPPED [1] tests/test_math.py:9: needs network
ERROR tests/test_math.py::test_flaky - RuntimeError: fixture broke
XFAIL tests/test_math.py::test_expected_failure
========================= 1 failed, 1 passed, 3 skipped, 1 error in 0.05s =========================
";

    #[test]
    fn reads_pytest_verbose_lines_and_the_short_summary() {
        let r = parse(LogParserKind::Pytest, PYTEST_OUT);
        assert_eq!(
            r.get("tests/test_math.py::test_add"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("tests/test_math.py::TestDiv::test_divide"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_math.py::test_skip"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(
            r.get("tests/test_math.py::test_flaky"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("tests/test_math.py::test_expected_failure"),
            Some(&TestStatus::Ignored)
        );
        // Prose, counters and the `SKIPPED [1]` location line are not tests.
        assert_eq!(r.len(), 5, "{r:?}");
    }

    #[test]
    fn an_unexpected_pass_is_not_counted_as_passing() {
        let r = parse(
            LogParserKind::Pytest,
            "XPASS tests/test_a.py::test_x\n1 xpassed in 0.01s\n",
        );
        assert_eq!(r.get("tests/test_a.py::test_x"), Some(&TestStatus::Failed));
    }

    #[test]
    fn pytest_is_named_for_the_public_grader() {
        assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
        assert_eq!(LogParserKind::Cargo.swebench_name(), "parse_log_cargo");
    }
}
