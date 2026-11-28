//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    GoTest,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::GoTest => "parse_log_gotest",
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
        LogParserKind::GoTest => parse_gotest(output),
    }
}

/// Reads `go test -v` output. `--- PASS|FAIL|SKIP: <name>` lines are held until the package's
/// `ok|FAIL <pkg> …` summary line names the package. Anything still held at the end (timeout,
/// kill) is kept under its bare name.
fn parse_gotest(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut pending: Vec<(String, TestStatus)> = Vec::new();
    for line in output.lines() {
        let verdict = line.trim_start().strip_prefix("--- ").and_then(|r| {
            let (word, rest) = r.split_once(": ")?;
            let status = match word {
                "PASS" => TestStatus::Passed,
                "FAIL" => TestStatus::Failed,
                "SKIP" => TestStatus::Ignored,
                _ => return None,
            };
            Some((rest.split_whitespace().next()?.to_string(), status))
        });
        if let Some(entry) = verdict {
            pending.push(entry);
        } else if !line.starts_with(char::is_whitespace)
            && let mut f = line.split_whitespace()
            && matches!(f.next(), Some("ok" | "FAIL"))
            && let Some(pkg) = f.next()
        {
            for (name, status) in pending.drain(..) {
                results.insert(format!("{pkg}::{name}"), status);
            }
        }
    }
    results.extend(pending);
    results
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

    const GO_OUT: &str = "\
=== RUN   TestParse
--- PASS: TestParse (0.00s)
=== RUN   TestTable
=== RUN   TestTable/one
    --- PASS: TestTable/one (0.00s)
=== RUN   TestTable/two
    --- FAIL: TestTable/two (0.00s)
--- FAIL: TestTable (0.00s)
FAIL
FAIL\texample.com/m/a\t0.01s
=== RUN   TestParse
--- PASS: TestParse (0.00s)
=== RUN   TestSlow
--- SKIP: TestSlow (0.00s)
ok  \texample.com/m/b\t0.02s
FAIL\texample.com/m/c [build failed]
?   \texample.com/m/d\t[no test files]
=== RUN   TestLast
--- PASS: TestLast (0.00s)
ok  \texample.com/m/e\t0.01s
";

    #[test]
    fn go_results_are_keyed_by_package_so_same_names_do_not_collide() {
        let r = parse(LogParserKind::GoTest, GO_OUT);
        assert_eq!(r.get("example.com/m/a::TestParse"), Some(&TestStatus::Passed));
        assert_eq!(r.get("example.com/m/b::TestParse"), Some(&TestStatus::Passed));
    }

    #[test]
    fn go_subtests_skips_and_failures_are_recorded() {
        let r = parse(LogParserKind::GoTest, GO_OUT);
        assert_eq!(r.get("example.com/m/a::TestTable/one"), Some(&TestStatus::Passed));
        assert_eq!(r.get("example.com/m/a::TestTable/two"), Some(&TestStatus::Failed));
        assert_eq!(r.get("example.com/m/a::TestTable"), Some(&TestStatus::Failed));
        assert_eq!(r.get("example.com/m/b::TestSlow"), Some(&TestStatus::Ignored));
    }

    #[test]
    fn a_go_package_that_fails_to_build_adds_nothing_and_parsing_continues() {
        let r = parse(LogParserKind::GoTest, GO_OUT);
        assert!(!r.keys().any(|k| k.starts_with("example.com/m/c::")));
        assert_eq!(r.get("example.com/m/e::TestLast"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 7);
    }

    #[test]
    fn go_parser_serialises_as_gotest() {
        assert_eq!(serde_json::to_string(&LogParserKind::GoTest).unwrap(), "\"gotest\"");
        assert_eq!(LogParserKind::GoTest.swebench_name(), "parse_log_gotest");
    }
}
