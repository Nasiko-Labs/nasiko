//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;

use quick_xml::XmlVersion;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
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
}
