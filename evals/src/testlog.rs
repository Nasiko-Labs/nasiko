//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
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

/// A parsed log: one status per test, plus the names whose lines disagreed.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ParsedLog {
    pub results: TestResults,
    /// Result keys that were reported with different verdicts, sorted and deduplicated.
    pub conflicts: Vec<String>,
}

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    parse_checked(kind, output).results
}

/// Parses `output`, keeping the worst verdict when a test is reported more than once, and
/// lists the tests whose lines disagreed: extra output cannot turn a failure into a pass.
pub fn parse_checked(kind: LogParserKind, output: &str) -> ParsedLog {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
    }
}

/// Failed beats Ignored beats Passed.
fn severity(status: TestStatus) -> u8 {
    match status {
        TestStatus::Passed => 0,
        TestStatus::Ignored => 1,
        TestStatus::Failed => 2,
    }
}

/// Reads `cargo test` output: `Running … (target/debug/deps/<bin>-<hash>)` or
/// `Doc-tests <crate>` start a binary; `test <name> ... ok|FAILED|ignored` is one result.
fn parse_cargo(output: &str) -> ParsedLog {
    let mut parsed = ParsedLog::default();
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
            let key = format!("{binary}::{}", name.trim());
            match parsed.results.get(&key).copied() {
                Some(seen) if seen != status => {
                    if severity(status) > severity(seen) {
                        parsed.results.insert(key.clone(), status);
                    }
                    parsed.conflicts.push(key);
                }
                Some(_) => {}
                None => {
                    parsed.results.insert(key, status);
                }
            }
        }
    }
    parsed.conflicts.sort();
    parsed.conflicts.dedup();
    parsed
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

    const RUNNING: &str = "     Running unittests src/lib.rs (target/debug/deps/c-0a1b)\n";

    #[test]
    fn a_test_reported_failed_then_ok_counts_as_failed() {
        for lines in [
            "test t ... FAILED\ntest t ... ok\n",
            "test t ... ok\ntest t ... FAILED\n",
        ] {
            let parsed = parse_checked(LogParserKind::Cargo, &format!("{RUNNING}{lines}"));
            assert_eq!(parsed.results["c::t"], TestStatus::Failed, "{lines}");
            assert_eq!(parsed.conflicts, ["c::t"]);
        }
    }

    #[test]
    fn identical_repeated_lines_are_not_a_conflict() {
        let parsed = parse_checked(
            LogParserKind::Cargo,
            &format!("{RUNNING}test t ... ok\ntest t ... ok\n"),
        );
        assert_eq!(parsed.results["c::t"], TestStatus::Passed);
        assert!(parsed.conflicts.is_empty());
    }

    #[test]
    fn parse_returns_the_checked_results() {
        let log = format!(
            "{RUNNING}test a ... ok\ntest b ... FAILED\ntest c ... ignored\ntest d ... ok\ntest d ... ignored\n"
        );
        let checked = parse_checked(LogParserKind::Cargo, &log);
        assert_eq!(parse(LogParserKind::Cargo, &log), checked.results);
        assert_eq!(checked.results["c::d"], TestStatus::Ignored);
        assert_eq!(checked.conflicts, ["c::d"]);
    }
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
}
