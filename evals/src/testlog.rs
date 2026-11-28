//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    GoTest,
    Pytest,
    JsJson,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::GoTest => "parse_log_gotest",
            LogParserKind::Pytest => "parse_log_pytest",
            LogParserKind::JsJson => "parse_log_jsjson",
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

/// Test name → status. Cargo and Go names are prefixed with their test binary or package, since
/// two of those can hold tests of the same name; pytest keys are bare node ids.
pub type TestResults = BTreeMap<String, TestStatus>;

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
        LogParserKind::GoTest => parse_gotest(output),
        LogParserKind::Pytest => parse_pytest(output),
        LogParserKind::JsJson => parse_js_json(output),
    }
}

/// Markers the jest/vitest command prints around its `--json` report (Task 3 builds the command).
pub const JS_JSON_BEGIN: &str = "---NASIKO-JSON-BEGIN---";
pub const JS_JSON_END: &str = "---NASIKO-JSON-END---";

/// Reads jest/vitest JSON reports found between column-0 BEGIN/END marker lines. Keys are
/// `<file>::<ancestors > title>`; a repeated key in one file gets ` #2`, ` #3`. A block that is
/// not valid JSON, an unterminated one, and a suite with no assertions add nothing.
fn parse_js_json(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut block: Option<String> = None;
    for line in output.lines() {
        if line.starts_with(JS_JSON_END) {
            let Some(json) = block.take() else { continue };
            if let Ok(report) = serde_json::from_str::<serde_json::Value>(&json) {
                add_js_report(&report, &mut results);
            }
        } else if let Some(b) = block.as_mut() {
            b.push_str(line);
            b.push('\n');
        } else if line.starts_with(JS_JSON_BEGIN) {
            block = Some(String::new());
        }
    }
    results
}

fn add_js_report(report: &serde_json::Value, results: &mut TestResults) {
    let str_of = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    for file in report["testResults"].as_array().into_iter().flatten() {
        let name = str_of(&file["name"]);
        let name = name.strip_prefix("/testbed/").unwrap_or(&name);
        let mut seen: BTreeMap<String, u32> = BTreeMap::new();
        for t in file["assertionResults"].as_array().into_iter().flatten() {
            let status = match t["status"].as_str() {
                Some("passed") => TestStatus::Passed,
                Some("failed") => TestStatus::Failed,
                Some("pending" | "skipped" | "todo" | "disabled") => TestStatus::Ignored,
                _ => continue,
            };
            let mut parts: Vec<String> =
                t["ancestorTitles"].as_array().into_iter().flatten().map(str_of).collect();
            parts.push(str_of(&t["title"]));
            let mut key = format!("{name}::{}", parts.join(" > "));
            let n = seen.entry(key.clone()).or_insert(0);
            *n += 1;
            if *n > 1 {
                key = format!("{key} #{n}");
            }
            results.insert(key, status);
        }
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

/// Reads `pytest -v` output. A column-0 `<node id> STATUS` line is one result; a column-0
/// `FAILED|ERROR <node id or path>` summary line is the only record of a collection error.
/// Keys are bare node ids. Failure is sticky (a teardown ERROR after PASSED stays Failed).
fn parse_pytest(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut record = |key: &str, status: TestStatus| {
        let slot = results.entry(key.to_string()).or_insert(status);
        if *slot != TestStatus::Failed {
            *slot = status;
        }
    };
    for line in output.lines() {
        if line.is_empty() || line.starts_with(char::is_whitespace) {
            continue;
        }
        if let Some(rest) = line.strip_prefix("FAILED ").or_else(|| line.strip_prefix("ERROR ")) {
            // Captured-log lines (`ERROR    root:x.py:3 boom`) also start this way.
            let key = node_id(rest).0;
            if key.contains("::") || key.ends_with(".py") {
                record(key, TestStatus::Failed);
            }
            continue;
        }
        let (id, rest) = node_id(line);
        if !id.contains("::") {
            continue;
        }
        match rest.split_whitespace().next() {
            Some("PASSED") => record(id, TestStatus::Passed),
            Some("FAILED" | "ERROR") => record(id, TestStatus::Failed),
            Some("SKIPPED" | "XFAIL" | "XPASS") => record(id, TestStatus::Ignored),
            _ => {}
        }
    }
    results
}

/// Splits off a pytest node id: it ends at the first whitespace outside `[...]`.
fn node_id(s: &str) -> (&str, &str) {
    let mut depth = 0u32;
    for (i, c) in s.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            c if c.is_whitespace() && depth == 0 => return (&s[..i], &s[i..]),
            _ => {}
        }
    }
    (s, "")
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

    const PY_OUT: &str = "\
============================= test session starts ==============================
rootdir: /testbed
collecting ... collected 9 items

tests/test_a.py::test_ok PASSED                                          [ 11%]
tests/test_a.py::TestK::test_m PASSED                                    [ 22%]
tests/test_a.py::test_p[1-a b] PASSED                                    [ 33%]
tests/test_a.py::test_p[2-c] FAILED                                      [ 44%]
tests/test_a.py::test_skip SKIPPED (FAILED earlier)                      [ 55%]
tests/test_a.py::test_xf XFAIL (known bug)                               [ 66%]
tests/test_a.py::test_xp XPASS                                           [ 77%]
tests/test_b.py::test_fix ERROR                                          [ 88%]
tests/test_b.py::test_td PASSED                                          [100%]
tests/test_b.py::test_td ERROR                                           [100%]
    tests/test_x.py::test_fake PASSED
tests/test_a.py::test_hung

_______________ ERROR collecting tests/test_c.py _______________
=========================== short test summary info ============================
FAILED tests/test_a.py::test_p[2-c] - assert 2 == 3
ERROR tests/test_b.py::test_fix - fixture 'x' not found
ERROR tests/test_c.py - ImportError: cannot import name 'y'
";

    #[test]
    fn pytest_keys_are_node_ids_and_params_with_spaces_stay_whole() {
        let r = parse(LogParserKind::Pytest, PY_OUT);
        assert_eq!(r.get("tests/test_a.py::test_ok"), Some(&TestStatus::Passed));
        assert_eq!(r.get("tests/test_a.py::TestK::test_m"), Some(&TestStatus::Passed));
        assert_eq!(r.get("tests/test_a.py::test_p[1-a b]"), Some(&TestStatus::Passed));
        assert_eq!(r.get("tests/test_a.py::test_p[2-c]"), Some(&TestStatus::Failed));
    }

    #[test]
    fn pytest_skip_xfail_xpass_are_ignored_even_when_the_reason_names_a_status() {
        let r = parse(LogParserKind::Pytest, PY_OUT);
        for k in ["test_skip", "test_xf", "test_xp"] {
            assert_eq!(r.get(&format!("tests/test_a.py::{k}")), Some(&TestStatus::Ignored));
        }
    }

    #[test]
    fn pytest_setup_and_teardown_errors_and_collection_errors_are_failures() {
        let r = parse(LogParserKind::Pytest, PY_OUT);
        assert_eq!(r.get("tests/test_b.py::test_fix"), Some(&TestStatus::Failed));
        assert_eq!(r.get("tests/test_b.py::test_td"), Some(&TestStatus::Failed)); // PASSED then ERROR
        assert_eq!(r.get("tests/test_c.py"), Some(&TestStatus::Failed));
    }

    #[test]
    fn pytest_ignores_indented_lines_unfinished_tests_and_headers() {
        let r = parse(LogParserKind::Pytest, PY_OUT);
        assert!(!r.contains_key("tests/test_x.py::test_fake"));
        assert!(!r.contains_key("tests/test_a.py::test_hung"));
        assert_eq!(r.len(), 10);
    }

    #[test]
    fn pytest_summary_lines_without_a_node_id_or_py_path_add_nothing() {
        let r = parse(
            LogParserKind::Pytest,
            "ERROR    root:test_a.py:3 boom
FAILED to connect
ERROR tests/test_c.py - x
",
        );
        assert_eq!(r.keys().collect::<Vec<_>>(), ["tests/test_c.py"]);
    }

    #[test]
    fn pytest_parser_serialises_as_pytest() {
        assert_eq!(serde_json::to_string(&LogParserKind::Pytest).unwrap(), "\"pytest\"");
        assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
    }

    fn js_log(json: &str) -> String {
        format!("noise\n---NASIKO-JSON-BEGIN---\n{json}\n---NASIKO-JSON-END---\n")
    }
    const JS_OK: &str = r#"{"testResults":[
 {"name":"/testbed/src/a.test.ts","status":"failed","assertionResults":[
   {"ancestorTitles":["Parser"],"title":"reads","status":"passed"},
   {"ancestorTitles":["Parser","nested"],"title":"fails","status":"failed"},
   {"ancestorTitles":[],"title":"later","status":"pending"},
   {"ancestorTitles":[],"title":"someday","status":"todo"},
   {"ancestorTitles":[],"title":"dup","status":"passed"},
   {"ancestorTitles":[],"title":"dup","status":"failed"}]},
 {"name":"/testbed/src/b.test.ts","status":"passed","assertionResults":[
   {"ancestorTitles":["Parser"],"title":"reads","status":"passed"}]},
 {"name":"/testbed/src/broken.test.ts","status":"failed","assertionResults":[]}]}"#;

    #[test]
    fn js_results_are_keyed_by_file_so_same_names_do_not_collide() {
        let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
        assert_eq!(r.get("src/a.test.ts::Parser > reads"), Some(&TestStatus::Passed));
        assert_eq!(r.get("src/b.test.ts::Parser > reads"), Some(&TestStatus::Passed));
    }
    #[test]
    fn js_nested_skipped_todo_and_failed_statuses() {
        let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
        assert_eq!(r.get("src/a.test.ts::Parser > nested > fails"), Some(&TestStatus::Failed));
        assert_eq!(r.get("src/a.test.ts::later"), Some(&TestStatus::Ignored));
        assert_eq!(r.get("src/a.test.ts::someday"), Some(&TestStatus::Ignored));
    }
    #[test]
    fn js_duplicate_names_in_one_file_get_a_counter() {
        let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
        assert_eq!(r.get("src/a.test.ts::dup"), Some(&TestStatus::Passed));
        assert_eq!(r.get("src/a.test.ts::dup #2"), Some(&TestStatus::Failed));
    }
    #[test]
    fn a_js_suite_that_fails_to_load_adds_nothing_and_parsing_continues() {
        let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
        assert!(!r.keys().any(|k| k.starts_with("src/broken.test.ts")));
        assert_eq!(r.len(), 7);
    }
    #[test]
    fn js_without_a_json_block_or_with_a_bad_one_is_empty() {
        assert!(parse(LogParserKind::JsJson, "PASS src/a.test.ts\n").is_empty());
        assert!(parse(LogParserKind::JsJson, &js_log("{not json")).is_empty());
        assert!(parse(LogParserKind::JsJson, "---NASIKO-JSON-BEGIN---\n").is_empty()); // killed mid-run
    }
    #[test]
    fn an_indented_marker_inside_test_output_is_not_a_block() {
        let log = "  ---NASIKO-JSON-BEGIN---\n{\"testResults\":[]}\n  ---NASIKO-JSON-END---\n";
        assert!(parse(LogParserKind::JsJson, log).is_empty());
    }
    #[test]
    fn js_parser_serialises_as_jsjson() {
        assert_eq!(serde_json::to_string(&LogParserKind::JsJson).unwrap(), "\"jsjson\"");
        assert_eq!(LogParserKind::JsJson.swebench_name(), "parse_log_jsjson");
    }
}
