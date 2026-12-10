//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    Pytest,
    /// `go test -json` events.
    GoTest,
    /// C test runners: CTest, Meson, Automake, Unity, CMocka, Criterion, Check, TAP.
    C,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset. SWE-bench has no parser for `go test -json`, so a Go dataset names
    /// this one instead of claiming a SWE-bench parser that would read it wrong.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::Pytest => "parse_log_pytest",
            LogParserKind::GoTest => "nasiko_parse_log_gotest_json",
            LogParserKind::C => "nasiko_parse_log_c",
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
        LogParserKind::GoTest => parse_go_json(output),
        LogParserKind::C => parse_c(output),
    }
}

/// Where the pytest command writes its JUnit report inside the container.
pub const PYTEST_JUNIT_PATH: &str = "/tmp/nasiko-pytest.xml";
/// The lines around the JUnit report the grading script prints after the tests, so the report
/// reaches the parser through the container's log like the rest of the output.
pub const PYTEST_REPORT_BEGIN: &str = "<<<nasiko-pytest-junit";
pub const PYTEST_REPORT_END: &str = "nasiko-pytest-junit>>>";

/// Reads a pytest run: its JUnit report when the output carries a usable one, else the `-rA`
/// short summary. Tests are named by pytest node id, `tests/test_a.py::TestX::test_y[param]`,
/// the same from either source and stable across runs.
///
/// How outcomes count, following pytest's own verdict on the run:
/// * passed, xfail (an expected failure that did fail) and non-strict xpass leave the run green
///   and read as `Passed`; a strict xpass is reported as a failure and reads as one;
/// * failed, and an error in a test's setup or teardown, read as `Failed`;
/// * a module that fails to collect (an `ImportError`, say) reads as `Failed` under its file's
///   path, and its tests are absent, so none of them passed: for new tests on the old code that
///   is exactly a failure before the fix;
/// * skipped reads as `Ignored`. It is never `Passed`, so a test the fix's run skips (one that
///   needs the network the containers do not have, say) is in neither test list.
fn parse_pytest(output: &str) -> TestResults {
    pytest_report(output)
        .and_then(parse_junit)
        .filter(|results| !results.is_empty())
        .unwrap_or_else(|| parse_pytest_summary(output))
}

fn pytest_report(output: &str) -> Option<&str> {
    let start = output.find(PYTEST_REPORT_BEGIN)? + PYTEST_REPORT_BEGIN.len();
    let end = start + output[start..].find(PYTEST_REPORT_END)?;
    Some(&output[start..end])
}

/// A JUnit report written with `junit_family=xunit1`, whose test cases carry their `file`.
/// `None` when it is not well-formed XML or a test case lacks its file, since the node id could
/// then only be guessed.
fn parse_junit(xml: &str) -> Option<TestResults> {
    let mut reader = Reader::from_str(xml.trim());
    let mut results = TestResults::new();
    let mut open: Option<(String, TestStatus)> = None;
    loop {
        match reader.read_event().ok()? {
            Event::Empty(e) if e.name().as_ref() == "testcase" => {
                results.insert(junit_node_id(&e)?, TestStatus::Passed);
            }
            Event::Start(e) if e.name().as_ref() == "testcase" => {
                open = Some((junit_node_id(&e)?, TestStatus::Passed));
            }
            Event::Start(e) | Event::Empty(e) => {
                if let (Some((_, status)), Some(child)) = (open.as_mut(), junit_outcome(&e)) {
                    *status = child;
                }
            }
            Event::End(e) if e.name().as_ref() == "testcase" => {
                if let Some((id, status)) = open.take() {
                    results.insert(id, status);
                }
            }
            Event::Eof => return Some(results),
            _ => {}
        }
    }
}

/// The outcome a test case's child element records; `None` for other children.
fn junit_outcome(element: &BytesStart<'_>) -> Option<TestStatus> {
    match element.name().as_ref() {
        "failure" | "error" => Some(TestStatus::Failed),
        "skipped" if attribute(element, "type").as_deref() == Some("pytest.xfail") => {
            Some(TestStatus::Passed)
        }
        "skipped" => Some(TestStatus::Ignored),
        _ => None,
    }
}

/// `file::Class::name` from a test case's `file`, `classname` (`tests.test_core.TestGroup`) and
/// `name`; just the file for a module that failed to collect (empty `classname`).
fn junit_node_id(testcase: &BytesStart<'_>) -> Option<String> {
    let file = attribute(testcase, "file").filter(|f| !f.is_empty())?;
    let classname = attribute(testcase, "classname").unwrap_or_default();
    if classname.is_empty() {
        return Some(file);
    }
    let name = attribute(testcase, "name").unwrap_or_default();
    let module = file
        .rsplit('/')
        .next()
        .unwrap_or(&file)
        .trim_end_matches(".py");
    let mut parts: Vec<&str> = vec![file.as_str()];
    parts.extend(classname.split('.').skip_while(|c| *c != module).skip(1));
    parts.push(&name);
    Some(parts.join("::"))
}

fn attribute(element: &BytesStart<'_>, name: &str) -> Option<String> {
    element
        .attributes()
        .flatten()
        .find(|a| a.key.as_ref() == name)
        .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|v| v.into_owned())
}

/// The heading of pytest's short test summary (`-rA`); lines before it are the tests' own output.
const SUMMARY_HEADING: &str = "short test summary info";

/// Reads `-rA`'s short summary: `PASSED <id>`, `FAILED <id> - <message>`, `ERROR <file>` for a
/// module that failed to collect, and so on. Skip lines name a file and line, not a test, and
/// are left out.
fn parse_pytest_summary(output: &str) -> TestResults {
    let summary = output
        .rfind(SUMMARY_HEADING)
        .map_or(output, |at| &output[at..]);
    summary.lines().filter_map(summary_line).collect()
}

fn summary_line(line: &str) -> Option<(String, TestStatus)> {
    let (word, rest) = line.split_once(' ')?;
    let status = match word {
        "PASSED" | "XFAIL" | "XPASS" => TestStatus::Passed,
        "FAILED" | "ERROR" => TestStatus::Failed,
        _ => return None,
    };
    Some((summary_node_id(rest).to_string(), status))
}

/// The node id at the start of a summary line's rest. A parametrized id ends at the bracket
/// closing its parameters, which may hold spaces, ` - ` or brackets of their own
/// (`test_p[x - y]`, `test_p[[1]]`); otherwise the id ends where ` - <message>` begins.
fn summary_node_id(rest: &str) -> &str {
    let rest = rest.trim();
    let message = rest.find(" - ").unwrap_or(rest.len());
    match rest.find('[').filter(|open| *open < message) {
        Some(open) => closing_bracket(rest, open).map_or(rest, |close| &rest[..=close]),
        None => &rest[..message],
    }
}

fn closing_bracket(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (at, c) in text[open..].char_indices() {
        match c {
            '[' => depth += 1,
            ']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(open + at);
                }
            }
            _ => {}
        }
    }
    None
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

/// The line the grading script prints after a C run with the tests' exit code (see
/// [`crate::spec::eval_script`]), so a suite of plain `assert()` programs that prints no result
/// per test can still be graded.
pub const C_TEST_EXIT_MARKER: &str = "__NASIKO_C_TEST_EXIT__=";

/// The one test a C run without per-test results reads as, from [`C_TEST_EXIT_MARKER`].
pub const C_SUITE_TEST: &str = "test_suite";

/// Reads a C run: every per-test line any of the common runners prints. With none, the whole
/// suite is one test, [`C_SUITE_TEST`], passed when the tests exited 0. The script prints the
/// marker last, so it is the one read; a line from the run naming the suite test is ignored, so
/// code under test cannot print that verdict itself. A test reported more than once keeps its
/// worst status.
fn parse_c(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut exit_code = None;
    for line in output.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(code) = line
            .strip_prefix(C_TEST_EXIT_MARKER)
            .and_then(|rest| rest.trim().parse::<i32>().ok())
        {
            exit_code = Some(code);
            continue;
        }
        if let Some((name, status)) = c_result_line(line)
            && name != C_SUITE_TEST
        {
            record_worst(&mut results, name, status);
        }
    }
    if results.is_empty()
        && let Some(code) = exit_code
    {
        let status = if code == 0 {
            TestStatus::Passed
        } else {
            TestStatus::Failed
        };
        results.insert(C_SUITE_TEST.to_string(), status);
    }
    results
}

fn record_worst(results: &mut TestResults, name: String, status: TestStatus) {
    let rank = |s: TestStatus| match s {
        TestStatus::Passed => 0,
        TestStatus::Ignored => 1,
        TestStatus::Failed => 2,
    };
    results
        .entry(name)
        .and_modify(|existing| {
            if rank(status) > rank(*existing) {
                *existing = status;
            }
        })
        .or_insert(status);
}

fn c_result_line(line: &str) -> Option<(String, TestStatus)> {
    ctest_line(line)
        .or_else(|| meson_line(line))
        .or_else(|| automake_line(line))
        .or_else(|| unity_line(line))
        .or_else(|| cmocka_line(line))
        .or_else(|| criterion_line(line))
        .or_else(|| check_line(line))
        .or_else(|| tap_line(line))
}

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid regex"))
}

/// `1/4 Test #1: parse_ok ......   Passed    0.01 sec`
fn ctest_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(
        &RE,
        r"^\d+/\d+\s+Test\s+#\d+:\s+(.+?)\s*\.{2,}\s*(Passed|Disabled|\*{3}Failed|\*{3}Timeout|\*{3}Not Run|\*{3}Skipped|\*{3}Exception:.*?)\s+\d+(?:\.\d+)?\s+sec$",
    )
    .captures(line)?;
    let status = match caps[2].trim() {
        "Passed" => TestStatus::Passed,
        "Disabled" | "***Not Run" | "***Skipped" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    named(&caps[1], status)
}

/// `2/3 unit / eval         FAIL            0.02s   exit status 1`
fn meson_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(
        &RE,
        r"^\d+/\d+\s+(.+?)\s{2,}(OK|FAIL|SKIP|TIMEOUT|ERROR|EXPECTEDFAIL|UNEXPECTEDPASS)\s+\d+(?:\.\d+)?s\b",
    )
    .captures(line)?;
    let status = match &caps[2] {
        "OK" | "EXPECTEDFAIL" => TestStatus::Passed,
        "SKIP" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    named(&caps[1], status)
}

/// `PASS: test_alpha`, as Automake's test driver prints it.
fn automake_line(line: &str) -> Option<(String, TestStatus)> {
    let (prefix, status) = [
        ("PASS: ", TestStatus::Passed),
        ("XFAIL: ", TestStatus::Passed),
        ("FAIL: ", TestStatus::Failed),
        ("XPASS: ", TestStatus::Failed),
        ("ERROR: ", TestStatus::Failed),
        ("SKIP: ", TestStatus::Ignored),
    ]
    .into_iter()
    .find(|(p, _)| line.starts_with(p))?;
    named(&line[prefix.len()..], status)
}

/// `test/test_calc.c:12:test_add:PASS`
fn unity_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps =
        regex(&RE, r"^([^:\s]+):\d+:([^:\s]+):(PASS|FAIL|IGNORE)(?::.*)?$").captures(line)?;
    let status = match &caps[3] {
        "PASS" => TestStatus::Passed,
        "IGNORE" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    Some((format!("{}::{}", &caps[1], &caps[2]), status))
}

/// `[       OK ] test_a`
fn cmocka_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(&RE, r"^\[\s*(OK|FAILED|SKIPPED)\s*\]\s+(\S+)$").captures(line)?;
    let status = match &caps[1] {
        "OK" => TestStatus::Passed,
        "SKIPPED" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    Some((caps[2].to_string(), status))
}

/// `[PASS] math::add: (0.00s)`
fn criterion_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(
        &RE,
        r"^\[(PASS|FAIL|SKIP)\]\s+(.+?)(?::\s*\(\d+(?:\.\d+)?s\))?$",
    )
    .captures(line)?;
    let status = match &caps[1] {
        "PASS" => TestStatus::Passed,
        "SKIP" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    named(&caps[2], status)
}

/// `tests/check_money.c:10:P:Core:test_create:0: Passed`
fn check_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(&RE, r"^[^:\s]+:\d+:([PFE]):([^:]+):([^:]+):\d+:").captures(line)?;
    let status = if &caps[1] == "P" {
        TestStatus::Passed
    } else {
        TestStatus::Failed
    };
    Some((format!("{}::{}", caps[2].trim(), caps[3].trim()), status))
}

/// `ok 1 - parses basic input`, `not ok 2 - overflow`, `ok 3 - x # SKIP no tty`
fn tap_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let caps = regex(&RE, r"^(not )?ok\s+(\d+)(?:\s+-\s+|\s+)?(.*)$").captures(line)?;
    let rest = caps[3].trim();
    let (name, directive) = match rest.split_once('#') {
        Some((before, after)) => (before.trim(), after.trim().to_ascii_lowercase()),
        None => (rest, String::new()),
    };
    let status = if directive.starts_with("skip") {
        TestStatus::Ignored
    } else if caps.get(1).is_some() {
        TestStatus::Failed
    } else {
        TestStatus::Passed
    };
    let name = if name.is_empty() {
        format!("test_{}", &caps[2])
    } else {
        name.to_string()
    };
    Some((name, status))
}

fn named(name: &str, status: TestStatus) -> Option<(String, TestStatus)> {
    let name = name.trim();
    (!name.is_empty()).then(|| (name.to_string(), status))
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

    // Real pytest 8.3.4 output (python:3.12, `-rA` and `--junitxml` with `junit_family=xunit1`)
    // for a project with every outcome; run 2 sets FLAKE=1, which fails `test_flaky` only.
    const RUN1_SUMMARY: &str = include_str!("../testdata/pytest/run1.rA.txt");
    const RUN1_JUNIT: &str = include_str!("../testdata/pytest/run1.junit.xml");
    const RUN2_SUMMARY: &str = include_str!("../testdata/pytest/run2.rA.txt");
    const RUN2_JUNIT: &str = include_str!("../testdata/pytest/run2.junit.xml");

    /// What the grading script prints: pytest's own output, then its JUnit report.
    fn script_output(summary: &str, junit: &str) -> String {
        format!("{summary}{PYTEST_REPORT_BEGIN}\n{junit}\n{PYTEST_REPORT_END}\n")
    }

    fn status(results: &TestResults, id: &str) -> Option<TestStatus> {
        results.get(id).copied()
    }

    #[test]
    fn the_junit_report_gives_every_outcome_under_a_stable_node_id() {
        let r = parse(
            LogParserKind::Pytest,
            &script_output(RUN1_SUMMARY, RUN1_JUNIT),
        );
        let core = |name: &str| format!("tests/test_core.py::{name}");
        use TestStatus::{Failed, Ignored, Passed};
        for (id, want) in [
            ("test_top.py::test_top".to_string(), Passed),
            (core("test_pass"), Passed),
            (core("test_fail"), Failed),
            (core("test_error"), Failed),
            (core("test_param[a b]"), Passed),
            (core("test_param[x - y]"), Passed),
            (core("test_param[[1]]"), Passed),
            (core("test_param[3]"), Failed),
            (core("TestGroup::test_method"), Passed),
            (core("test_skipped"), Ignored),
            (core("test_xfail"), Passed),
            (core("test_xpass"), Passed),
            (core("test_flaky"), Passed),
            ("tests/test_broken.py".to_string(), Failed),
        ] {
            assert_eq!(status(&r, &id), Some(want), "{id}");
        }
        assert_eq!(r.len(), 14, "{r:?}");
        assert_eq!(status(&r, "tests/test_broken.py::test_never"), None);
    }

    #[test]
    fn without_a_junit_report_the_short_summary_is_read() {
        let r = parse(LogParserKind::Pytest, RUN1_SUMMARY);
        assert_eq!(
            status(&r, "tests/test_core.py::test_param[[1]]"),
            Some(TestStatus::Passed)
        );
        assert_eq!(
            status(&r, "tests/test_core.py::test_param[3]"),
            Some(TestStatus::Failed)
        );
        assert_eq!(
            status(&r, "tests/test_broken.py"),
            Some(TestStatus::Failed),
            "a collection error fails its file"
        );
        assert_eq!(
            status(&r, "tests/test_core.py::test_skipped"),
            None,
            "a skip line names no test"
        );
        assert_eq!(r.len(), 13);
    }

    #[test]
    fn junit_and_the_summary_agree_on_every_test_but_skips() {
        for (summary, junit) in [(RUN1_SUMMARY, RUN1_JUNIT), (RUN2_SUMMARY, RUN2_JUNIT)] {
            let mut from_junit = parse(LogParserKind::Pytest, &script_output(summary, junit));
            from_junit.retain(|_, s| *s != TestStatus::Ignored);
            assert_eq!(from_junit, parse(LogParserKind::Pytest, summary));
        }
    }

    #[test]
    fn two_real_runs_differ_only_in_the_flaky_test() {
        let one = parse(
            LogParserKind::Pytest,
            &script_output(RUN1_SUMMARY, RUN1_JUNIT),
        );
        let two = parse(
            LogParserKind::Pytest,
            &script_output(RUN2_SUMMARY, RUN2_JUNIT),
        );
        let changed: Vec<&String> = one
            .keys()
            .filter(|id| one.get(*id) != two.get(*id))
            .collect();
        assert_eq!(changed, ["tests/test_core.py::test_flaky"]);
    }

    #[test]
    fn a_broken_or_empty_junit_report_falls_back_to_the_summary() {
        for junit in ["", "<testsuites><testcase name=", "not xml at all"] {
            let r = parse(LogParserKind::Pytest, &script_output(RUN1_SUMMARY, junit));
            assert_eq!(r, parse(LogParserKind::Pytest, RUN1_SUMMARY), "{junit:?}");
        }
        assert!(parse(LogParserKind::Pytest, "").is_empty());
    }

    #[test]
    fn lines_a_test_prints_before_the_summary_are_not_results() {
        let printed = format!("PASSED tests/test_core.py::test_fail\n{RUN1_SUMMARY}");
        let r = parse(LogParserKind::Pytest, &printed);
        assert_eq!(
            status(&r, "tests/test_core.py::test_fail"),
            Some(TestStatus::Failed)
        );
        assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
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

    #[test]
    fn parses_ctest_meson_and_automake_c_outputs() {
        let ctest = "\
1/4 Test #1: parse_ok .........................   Passed    0.01 sec
2/4 Test #2: overflow .........................***Failed    0.02 sec
3/4 Test #3: crash_test .......................***Exception: SegFault  0.01 sec
4/4 Test #4: skipped_test .....................***Skipped   0.00 sec
";
        let r = parse(LogParserKind::C, ctest);
        assert_eq!(r.get("parse_ok"), Some(&TestStatus::Passed));
        assert_eq!(r.get("overflow"), Some(&TestStatus::Failed));
        assert_eq!(r.get("crash_test"), Some(&TestStatus::Failed));
        assert_eq!(r.get("skipped_test"), Some(&TestStatus::Ignored));
        assert_eq!(r.len(), 4);

        let meson = "\
1/3 unit / parse        OK              0.01s
2/3 unit / eval         FAIL            0.02s   exit status 1
3/3 unit / skip         SKIP            0.00s
";
        let m = parse(LogParserKind::C, meson);
        assert_eq!(m.get("unit / parse"), Some(&TestStatus::Passed));
        assert_eq!(m.get("unit / eval"), Some(&TestStatus::Failed));
        assert_eq!(m.get("unit / skip"), Some(&TestStatus::Ignored));

        let automake = "PASS: test_alpha\nFAIL: test_beta\nSKIP: test_gamma\n# PASS: 1\n";
        let a = parse(LogParserKind::C, automake);
        assert_eq!(a.get("test_alpha"), Some(&TestStatus::Passed));
        assert_eq!(a.get("test_beta"), Some(&TestStatus::Failed));
        assert_eq!(a.get("test_gamma"), Some(&TestStatus::Ignored));
        assert_eq!(a.len(), 3);
    }

    #[test]
    fn parses_tap_unity_cmocka_criterion_and_check_outputs() {
        let tap = "1..3\nok 1 - parses basic input\nnot ok 2 - handles overflow\nok 3 - skipped # SKIP no tty\n";
        let t = parse(LogParserKind::C, tap);
        assert_eq!(t.get("parses basic input"), Some(&TestStatus::Passed));
        assert_eq!(t.get("handles overflow"), Some(&TestStatus::Failed));
        assert_eq!(t.get("skipped"), Some(&TestStatus::Ignored));

        let unity = "test/test_calc.c:12:test_add:PASS\ntest/test_calc.c:18:test_sub:FAIL: Expected 1 Was 2\ntest/test_calc.c:25:test_skip:IGNORE\n";
        let u = parse(LogParserKind::C, unity);
        assert_eq!(
            u.get("test/test_calc.c::test_add"),
            Some(&TestStatus::Passed)
        );
        assert_eq!(
            u.get("test/test_calc.c::test_sub"),
            Some(&TestStatus::Failed)
        );
        assert_eq!(
            u.get("test/test_calc.c::test_skip"),
            Some(&TestStatus::Ignored)
        );

        let cmocka = "[==========] Running 2 test(s).\n[       OK ] test_a\n[  FAILED  ] test_b\n[  PASSED  ] 1 test(s).\n";
        let cm = parse(LogParserKind::C, cmocka);
        assert_eq!(cm.get("test_a"), Some(&TestStatus::Passed));
        assert_eq!(cm.get("test_b"), Some(&TestStatus::Failed));
        assert_eq!(cm.len(), 2);

        let criterion = "[PASS] math::add: (0.00s)\n[FAIL] math::div: (0.01s)\n";
        let cr = parse(LogParserKind::C, criterion);
        assert_eq!(cr.get("math::add"), Some(&TestStatus::Passed));
        assert_eq!(cr.get("math::div"), Some(&TestStatus::Failed));

        let check = "tests/check_money.c:10:P:Core:test_create:0: Passed\ntests/check_money.c:15:F:Core:test_neg:0: Assertion failed\n";
        let ch = parse(LogParserKind::C, check);
        assert_eq!(ch.get("Core::test_create"), Some(&TestStatus::Passed));
        assert_eq!(ch.get("Core::test_neg"), Some(&TestStatus::Failed));
    }

    #[test]
    fn a_c_suite_without_per_test_results_is_one_test_by_its_exit_code() {
        let suite = |out: &str| parse(LogParserKind::C, out).get(C_SUITE_TEST).copied();
        let pass = format!("All 42 assertions succeeded.\n{C_TEST_EXIT_MARKER}0\n");
        assert_eq!(suite(&pass), Some(TestStatus::Passed));
        assert_eq!(
            suite(&format!("{C_TEST_EXIT_MARKER}139\n")),
            Some(TestStatus::Failed)
        );

        // Per-test results win over the suite.
        let structured = parse(
            LogParserKind::C,
            &format!("PASS: unit_a\n{C_TEST_EXIT_MARKER}0\n"),
        );
        assert_eq!(structured.get("unit_a"), Some(&TestStatus::Passed));
        assert!(!structured.contains_key(C_SUITE_TEST));

        // Code under test can print neither the suite's verdict nor an earlier marker: the
        // script's own marker comes last.
        let forged =
            format!("PASS: {C_SUITE_TEST}\n{C_TEST_EXIT_MARKER}0\n{C_TEST_EXIT_MARKER}1\n");
        assert_eq!(suite(&forged), Some(TestStatus::Failed));

        // A test reported more than once keeps its worst status.
        let dup = "PASS: dup_test\nFAIL: dup_test\nPASS: dup_test\n";
        assert_eq!(
            parse(LogParserKind::C, dup).get("dup_test"),
            Some(&TestStatus::Failed)
        );
    }
}
