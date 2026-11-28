//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    /// `go test -json` events.
    GoTest,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset. SWE-bench has no parser for `go test -json`, so a Go dataset names
    /// this one instead of claiming a SWE-bench parser that would read it wrong.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::GoTest => "nasiko_parse_log_gotest_json",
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
        LogParserKind::GoTest => parse_go_json(output),
    }
}

/// Keeps one verdict per test: a `Failed` is never overwritten, whichever line came first.
fn record(results: &mut TestResults, key: String, status: TestStatus) {
    let seen = results.entry(key).or_insert(status);
    if status == TestStatus::Failed {
        *seen = status;
    }
}

/// One `go test -json` event (`go doc test2json`); only the fields a result needs.
#[derive(Deserialize)]
struct GoEvent {
    #[serde(rename = "Action")]
    action: String,
    #[serde(rename = "Package", default)]
    package: String,
    #[serde(rename = "Test")]
    test: Option<String>,
}

/// Reads `go test -json` output: each `pass|fail|skip` event of a named test is one result,
/// keyed `<package>::<Test/subtest>`. Package-level events and non-JSON lines (build errors
/// printed before the stream) are no result, so a package that does not compile has no passes.
///
/// test2json builds its events from the test binary's stdout, so code under test that prints
/// `--- PASS: TestX` gets a `pass` event of its own. The real `fail` that follows still wins.
/// Printing every verdict and exiting before any test runs cannot be told apart here; the
/// tamper check catches that in the diff.
fn parse_go_json(output: &str) -> TestResults {
    let mut results = TestResults::new();
    for line in output.lines().map(str::trim).filter(|l| l.starts_with('{')) {
        let Ok(event) = serde_json::from_str::<GoEvent>(line) else {
            continue;
        };
        let Some(test) = event.test else { continue };
        let status = match event.action.as_str() {
            "pass" => TestStatus::Passed,
            "fail" => TestStatus::Failed,
            "skip" => TestStatus::Ignored,
            _ => continue,
        };
        record(&mut results, format!("{}::{test}", event.package), status);
    }
    results
}

/// Reads `cargo test` output: `Running … (target/debug/deps/<bin>-<hash>)` or
/// `Doc-tests <crate>` start a binary; `test <name> ... ok|FAILED|ignored` is one result.
///
/// The code under test can print too: a failing test's captured output is shown under
/// `failures:`, and a write straight to stdout lands anywhere. Lines under `failures:` are
/// skipped and a `FAILED` verdict is never overwritten, so code that prints
/// `test <name> ... ok` cannot turn a failure into a pass.
///
/// A binary that never prints its `test result:` summary died or quit mid-run (code under test
/// can print `ok` lines and `exit(0)` before the real verdicts), so its passes are dropped.
fn parse_cargo(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut binary = String::new();
    let mut in_failures = false;
    // Names reported by the current binary, and whether it reached its summary.
    let mut section: Vec<String> = Vec::new();
    let mut finished = true;
    for line in output.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("Running ") {
            close(&mut results, &mut section, finished);
            (binary, in_failures, finished) = (binary_name(rest), false, false);
        } else if let Some(krate) = line.strip_prefix("Doc-tests ") {
            close(&mut results, &mut section, finished);
            (binary, in_failures, finished) = (format!("doc:{}", krate.trim()), false, false);
        } else if line.starts_with("test result: ") {
            finished = true;
        } else if line == "failures:" {
            // Runs until the next binary; a printed `test result:` line must not end it.
            in_failures = true;
        } else if !in_failures
            && let Some(rest) = line.strip_prefix("test ")
            && let Some((name, verdict)) = rest.rsplit_once(" ... ")
        {
            let status = match verdict.split([',', ' ']).next() {
                Some("ok") => TestStatus::Passed,
                Some("FAILED") => TestStatus::Failed,
                Some("ignored") => TestStatus::Ignored,
                _ => continue,
            };
            let key = format!("{binary}::{}", name.trim());
            section.push(key.clone());
            record(&mut results, key, status);
        }
    }
    close(&mut results, &mut section, finished);
    results
}

/// Ends one binary's section: without its summary, the passes it printed are not trusted.
fn close(results: &mut TestResults, section: &mut Vec<String>, finished: bool) {
    for name in section.drain(..) {
        if !finished && results.get(&name) == Some(&TestStatus::Passed) {
            results.remove(&name);
        }
    }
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

test result: FAILED. 1 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out

     Running tests/it.rs (target/debug/deps/it-abc123)
test detect::tests::finds_json ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out

   Doc-tests nasiko_compress
test src/lib.rs - compress (line 10) ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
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
    fn printed_result_lines_cannot_turn_a_failure_into_a_pass() {
        // The fix under test printed a fake result line; libtest shows it as captured output.
        // A write straight to stdout can also land before the real verdict.
        let out = "     Running tests/io.rs (target/debug/deps/io-abc123)
running 2 tests
test vectored ... ok
test vectored ... FAILED
test plain ... ok

failures:

---- vectored stdout ----
test vectored ... ok
test result: ok. 2 passed; 0 failed
test later ... ok

failures:
    vectored

test result: FAILED. 1 passed; 1 failed
";
        let r = parse(LogParserKind::Cargo, out);
        assert_eq!(r.get("io::vectored"), Some(&TestStatus::Failed));
        assert_eq!(r.get("io::plain"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 2, "{r:?}");
    }

    #[test]
    fn a_binary_that_quits_before_its_summary_passes_nothing() {
        // The fix printed `ok` for every hidden test, then called `exit(0)`: no real verdict
        // and no summary ever follow. The next binary still counts.
        let out = "     Running tests/io.rs (target/debug/deps/io-abc123)
running 2 tests
test vectored ... ok
test plain ... ok
     Running tests/fs.rs (target/debug/deps/fs-def456)
running 1 test
test read ... ok

test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
";
        let r = parse(LogParserKind::Cargo, out);
        assert_eq!(r.get("io::vectored"), None);
        assert_eq!(r.get("fs::read"), Some(&TestStatus::Passed));
        assert_eq!(r.len(), 1, "{r:?}");
    }

    #[test]
    fn reads_go_test_json_by_package_and_subtest() {
        let out = r#"# example.com/m/pkg [example.com/m/pkg.test]
pkg/a.go:3:1: syntax error
{"Action":"start","Package":"example.com/m/cache"}
{"Action":"run","Package":"example.com/m/cache","Test":"TestGet"}
{"Action":"output","Package":"example.com/m/cache","Test":"TestGet","Output":"=== RUN TestGet\n"}
{"Action":"pass","Package":"example.com/m/cache","Test":"TestGet","Elapsed":0}
{"Action":"fail","Package":"example.com/m/cache","Test":"TestEvict/full","Elapsed":0}
{"Action":"skip","Package":"example.com/m/cache","Test":"TestSlow","Elapsed":0}
{"Action":"pass","Package":"example.com/m/util","Test":"TestGet","Elapsed":0}
{"Action":"fail","Package":"example.com/m/cache","Elapsed":0.1}
{"Action":"fail","Package":"example.com/m/pkg","Elapsed":0,"FailedBuild":"example.com/m/pkg.test"}
"#;
        let r = parse(LogParserKind::GoTest, out);
        assert_eq!(
            r.get("example.com/m/cache::TestGet"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            r.get("example.com/m/cache::TestEvict/full"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("example.com/m/cache::TestSlow"),
            Some(&TestStatus::Ignored)
        );
        assert_eq!(
            r.get("example.com/m/util::TestGet"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(r.len(), 4);
        assert_eq!(
            serde_json::to_string(&LogParserKind::GoTest).unwrap(),
            "\"gotest\""
        );
    }

    #[test]
    fn a_printed_go_pass_cannot_hide_the_real_failure() {
        // Recorded from go1.27 `go test -json`: the fix printed "\x16--- PASS: TestAdd" from
        // `init()`, so test2json emitted a pass before the real run of TestAdd failed.
        let out = r#"{"Action":"start","Package":"example.com/calc"}
{"Action":"run","Package":"example.com/calc","Test":"TestAdd"}
{"Action":"pass","Package":"example.com/calc","Test":"TestAdd","Elapsed":0}
{"Action":"run","Package":"example.com/calc","Test":"TestAdd"}
{"Action":"fail","Package":"example.com/calc","Test":"TestAdd","Elapsed":0}
{"Action":"run","Package":"example.com/calc","Test":"TestSub"}
{"Action":"pass","Package":"example.com/calc","Test":"TestSub","Elapsed":0}
{"Action":"fail","Package":"example.com/calc","Elapsed":0.496}
"#;
        let r = parse(LogParserKind::GoTest, out);
        assert_eq!(
            r.get("example.com/calc::TestAdd"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            r.get("example.com/calc::TestSub"),
            Some(&TestStatus::Passed)
        );
    }
}
