//! Turning test-runner output into one status per test.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Which test runner wrote the output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogParserKind {
    Cargo,
    C,
}

impl LogParserKind {
    /// The matching parser's name in SWE-bench (`log_parser` field), so the public grader can
    /// re-check a dataset.
    pub fn swebench_name(self) -> &'static str {
        match self {
            LogParserKind::Cargo => "parse_log_cargo",
            LogParserKind::C => "parse_log_c",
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

/// Marker written by [`crate::spec::eval_script`] after running a C test command so custom
/// `assert()`-based test binaries without structured per-test output can still be graded.
pub const C_TEST_EXIT_MARKER: &str = "__NASIKO_C_TEST_EXIT__=";

pub fn parse(kind: LogParserKind, output: &str) -> TestResults {
    match kind {
        LogParserKind::Cargo => parse_cargo(output),
        LogParserKind::C => parse_c(output),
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

/// Parses C test-runner output (CTest, Meson, Automake, Unity, CMocka, Criterion, Check, TAP),
/// falling back to the harness's final `__NASIKO_C_TEST_EXIT__` marker when no structured
/// per-test lines were printed.
fn parse_c(output: &str) -> TestResults {
    let mut results = TestResults::new();
    let mut exit_code: Option<i32> = None;

    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(code) = line
            .strip_prefix(C_TEST_EXIT_MARKER)
            .and_then(|rest| rest.trim().parse::<i32>().ok())
        {
            exit_code = Some(code);
            continue;
        }
        if let Some((name, status)) = parse_c_line(line) {
            record_status(&mut results, name, status);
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
        results.insert("test_suite".to_string(), status);
    }
    results
}

fn record_status(results: &mut TestResults, name: String, status: TestStatus) {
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

fn parse_c_line(line: &str) -> Option<(String, TestStatus)> {
    parse_ctest_line(line)
        .or_else(|| parse_meson_line(line))
        .or_else(|| parse_automake_line(line))
        .or_else(|| parse_unity_line(line))
        .or_else(|| parse_cmocka_line(line))
        .or_else(|| parse_criterion_line(line))
        .or_else(|| parse_check_line(line))
        .or_else(|| parse_tap_line(line))
}

fn parse_ctest_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^\d+/\d+\s+Test\s+#\d+:\s+(.+?)\s*\.{2,}\s*(Passed|Disabled|\*{3}Failed|\*{3}Timeout|\*{3}Not Run|\*{3}Skipped|\*{3}Exception:[^\n]*?)\s+\d+(?:\.\d+)?\s+sec$",
        )
        .expect("valid ctest regex")
    });
    let caps = re.captures(line)?;
    let name = caps[1].trim().to_string();
    let status = match caps[2].trim() {
        "Passed" => TestStatus::Passed,
        "Disabled" | "***Not Run" | "***Skipped" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    (!name.is_empty()).then_some((name, status))
}

fn parse_meson_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"^\d+/\d+\s+(.+?)\s{2,}(OK|FAIL|SKIP|TIMEOUT|ERROR|EXPECTEDFAIL|UNEXPECTEDPASS)\s+\d+(?:\.\d+)?s\b",
        )
        .expect("valid meson regex")
    });
    let caps = re.captures(line)?;
    let name = caps[1].trim().to_string();
    let status = match &caps[2] {
        "OK" | "EXPECTEDFAIL" => TestStatus::Passed,
        "SKIP" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    (!name.is_empty()).then_some((name, status))
}

fn parse_automake_line(line: &str) -> Option<(String, TestStatus)> {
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
    let name = line[prefix.len()..].trim().to_string();
    (!name.is_empty()).then_some((name, status))
}

fn parse_unity_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^([^:\s]+):\d+:([^:\s]+):(PASS|FAIL|IGNORE)(?::.*)?$")
            .expect("valid unity regex")
    });
    let caps = re.captures(line)?;
    let status = match &caps[3] {
        "PASS" => TestStatus::Passed,
        "IGNORE" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    Some((format!("{}::{}", &caps[1], &caps[2]), status))
}

fn parse_cmocka_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^\[\s*(OK|FAILED|SKIPPED)\s*\]\s+(\S+)$").expect("valid cmocka regex")
    });
    let caps = re.captures(line)?;
    let status = match &caps[1] {
        "OK" => TestStatus::Passed,
        "SKIPPED" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    Some((caps[2].to_string(), status))
}

fn parse_criterion_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^\[(PASS|FAIL|SKIP)\]\s+(.+?)(?::\s*\(\d+(?:\.\d+)?s\))?$")
            .expect("valid criterion regex")
    });
    let caps = re.captures(line)?;
    let status = match &caps[1] {
        "PASS" => TestStatus::Passed,
        "SKIP" => TestStatus::Ignored,
        _ => TestStatus::Failed,
    };
    Some((caps[2].trim().to_string(), status))
}

fn parse_check_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^[^:\s]+:\d+:([PFE]):([^:]+):([^:]+):\d+:").expect("valid check regex")
    });
    let caps = re.captures(line)?;
    let status = match &caps[1] {
        "P" => TestStatus::Passed,
        _ => TestStatus::Failed,
    };
    Some((format!("{}::{}", caps[2].trim(), caps[3].trim()), status))
}

fn parse_tap_line(line: &str) -> Option<(String, TestStatus)> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^(not )?ok\s+(\d+)(?:\s+-\s+|\s+)?(.*)$").expect("valid tap regex")
    });
    let caps = re.captures(line)?;
    let failed = caps.get(1).is_some();
    let num = &caps[2];
    let rest = caps[3].trim();
    let (raw_name, directive) = match rest.split_once('#') {
        Some((before, after)) => (before.trim(), after.trim().to_ascii_lowercase()),
        None => (rest, String::new()),
    };
    let is_skip = directive.starts_with("skip");
    let status = if is_skip {
        TestStatus::Ignored
    } else if failed {
        TestStatus::Failed
    } else {
        TestStatus::Passed
    };
    let name = if raw_name.is_empty() {
        format!("test_{num}")
    } else {
        raw_name.to_string()
    };
    Some((name, status))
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
    fn falls_back_to_c_exit_marker_only_when_no_structured_tests_exist() {
        let unstructured_pass = "All 42 assertions succeeded.\n__NASIKO_C_TEST_EXIT__=0\n";
        assert_eq!(
            parse(LogParserKind::C, unstructured_pass).get("test_suite"),
            Some(&TestStatus::Passed)
        );

        let segfault = "__NASIKO_C_TEST_EXIT__=139\n";
        assert_eq!(
            parse(LogParserKind::C, segfault).get("test_suite"),
            Some(&TestStatus::Failed)
        );

        // Structured output ignores the fallback marker and keeps individual tests.
        let structured = "PASS: unit_a\n__NASIKO_C_TEST_EXIT__=0\n";
        let parsed = parse(LogParserKind::C, structured);
        assert_eq!(parsed.get("unit_a"), Some(&TestStatus::Passed));
        assert!(!parsed.contains_key("test_suite"));

        // Duplicate test names keep the worst status.
        let dup = "PASS: dup_test\nFAIL: dup_test\nPASS: dup_test\n";
        assert_eq!(
            parse(LogParserKind::C, dup).get("dup_test"),
            Some(&TestStatus::Failed)
        );
    }
}
