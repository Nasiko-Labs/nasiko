//! CI build logs (GitHub Actions, Travis, GitLab): the lines that explain a failure.
//!
//! A CI log is a log whose failure carries no log level. A failing pytest run, a compiler error
//! or a jest failure prints `FAILED tests/x.py::t`, `error[E0308]: …` or `✕ renders`, never
//! `ERROR`, so the level rule drops exactly the lines an agent reads a CI log for. And most of
//! what explains a failure is the failing command's own output, with no error word at all: a
//! formatter's file list, a diff of expected output. It ends a median 85–289 lines above the
//! runner's exit marker (`##[error]Process completed with exit code 1.`), so the log compressor
//! keeps the end of each failing step as well as these shapes.

use std::borrow::Cow;
use std::ops::RangeInclusive;

/// `line` as a terminal shows it: the last `\r` segment (a progress bar redraws itself on one
/// line), without ANSI escapes or the timestamp GitHub Actions puts before every line. Every CI
/// rule matches on this, since a runner's prefix or a colour code hides the start of the line.
pub(super) fn visible(line: &str) -> Cow<'_, str> {
    let line = line.trim_end_matches('\r');
    clean(line.rsplit('\r').next().unwrap_or(line))
}

/// Markers CI runners write into a log: Travis's folds and timers, GitHub Actions' groups and
/// annotations, GitLab's sections.
const MARKERS: [&str; 7] = [
    "travis_fold:",
    "travis_time:",
    "##[group]",
    "##[endgroup]",
    "##[error]",
    "section_start:",
    "section_end:",
];

/// Whether `line` carries a runner marker at the start of one of its `\r` segments. Not on
/// [`visible`]: Travis writes `travis_time:end:…\r\x1b[0K`, so its last segment is empty.
pub(crate) fn is_marker_line(line: &str) -> bool {
    if !line.contains("travis_") && !line.contains("##[") && !line.contains("section_") {
        return false;
    }
    line.split('\r').any(|seg| {
        let seg = clean(seg);
        let t = seg.trim_start();
        MARKERS.iter().any(|m| t.starts_with(m))
    })
}

/// Whether `text` is a CI job's log: three lines with runner markers. A document that mentions
/// `travis_fold:` or quotes one marker line doesn't count.
pub(crate) fn is_ci_log(text: &str) -> bool {
    text.lines().filter(|l| is_marker_line(l)).nth(2).is_some()
}

/// `seg` without the GitHub Actions timestamp and ANSI escapes.
fn clean(seg: &str) -> Cow<'_, str> {
    let line = strip_gha_timestamp(seg);
    if !line.contains('\x1b') {
        return Cow::Borrowed(line);
    }
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\x1b' {
            out.push(c);
            continue;
        }
        match chars.next() {
            // CSI: parameters and intermediates, then one final byte in `@`..=`~`.
            Some('[') => {
                for c in chars.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            // Character-set selection (`ESC ( B`): one more character.
            Some('(' | ')') => {
                chars.next();
            }
            _ => {}
        }
    }
    Cow::Owned(out)
}

/// `2026-04-22T16:11:57.0015965Z ` at the start of a GitHub Actions line.
fn strip_gha_timestamp(line: &str) -> &str {
    let b = line.as_bytes();
    let digits =
        |r: std::ops::Range<usize>| b.get(r).is_some_and(|s| s.iter().all(u8::is_ascii_digit));
    let shaped = digits(0..4)
        && b.get(4) == Some(&b'-')
        && digits(5..7)
        && b.get(7) == Some(&b'-')
        && digits(8..10)
        && b.get(10) == Some(&b'T')
        && digits(11..13)
        && digits(14..16)
        && digits(17..19);
    if !shaped {
        return line;
    }
    let mut i = 19;
    if b.get(i) == Some(&b'.') {
        i += 1;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
    }
    if b.get(i) == Some(&b'Z') && b.get(i + 1) == Some(&b' ') {
        line.get(i + 2..).unwrap_or(line)
    } else {
        line
    }
}

/// A line a build or test tool prints for a failure without a log level. `t` is a [`visible`]
/// line with its indentation trimmed.
pub(super) fn is_failure(t: &str) -> bool {
    const STARTS: &[&str] = &[
        // pytest: the short summary, and an assertion's `E   ` lines.
        "FAILED ",
        "E  ",
        // rustc and cargo.
        "error[E",
        "error:",
        "--> ",
        "test result: FAILED",
        "failures:",
        // go test.
        "--- FAIL",
        "FAIL\t",
        "FAIL ",
        "panic: ",
        // npm, Gradle, Maven, Ant.
        "npm ERR!",
        "BUILD FAILED",
        "BUILD FAILURE",
        "FAILURE: Build failed",
        // jest, mocha, ava.
        "✕ ",
        "✖ ",
        "× ",
        "● ",
        // Assertions printed by test runners.
        "AssertionError",
        "Assertion failed",
        "Expected:",
        "Received:",
        "Actual:",
        "Expected value",
        // The runner's own failure lines.
        "##[error]",
        "ERROR: Job failed",
        "Done. Your build exited with ",
    ];
    if STARTS.iter().any(|s| t.starts_with(s)) {
        return true;
    }
    // A Travis exit line, when the code isn't 0.
    if exit_marker(t).is_some() {
        return true;
    }
    // pytest's section banners and final count: `=== FAILURES ===`, `= 1 failed, 4 passed =`.
    if t.starts_with("==")
        && [
            " FAILURES ",
            " ERRORS ",
            "short test summary",
            " failed",
            " error",
        ]
        .iter()
        .any(|w| t.contains(w))
    {
        return true;
    }
    // pytest's test header: `_____ test_name _____`.
    if t.starts_with("___")
        && t.ends_with("___")
        && t.trim_matches('_')
            .trim()
            .contains(|c: char| !c.is_whitespace())
    {
        return true;
    }
    // cargo test: `---- name stdout ----`, `thread 'x' panicked at`.
    if (t.starts_with("---- ") && t.ends_with(" stdout ----"))
        || (t.starts_with("thread '") && t.contains("panicked at"))
    {
        return true;
    }
    // mocha's count and numbered failures: `2 failing`, `1) suite test`.
    if t.ends_with(" failing") && t.starts_with(|c: char| c.is_ascii_digit() && c != '0') {
        return true;
    }
    if numbered_failure(t) {
        return true;
    }
    // Maven's surefire: `Tests run: 9, Failures: 1, …`, `<<< FAILURE!`.
    if t.contains("<<< FAILURE!") || t.contains("<<< ERROR!") {
        return true;
    }
    if t.starts_with("Tests run:")
        && (nonzero_after(t, "Failures: ") || nonzero_after(t, "Errors: "))
    {
        return true;
    }
    // make: `make: *** [all] Error 2`, `make[1]: *** …`.
    if t.starts_with("make") && t.contains(": *** ") {
        return true;
    }
    // tsc: `src/a.ts(3,5): error TS2322: …`.
    if t.split("error TS")
        .skip(1)
        .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()))
    {
        return true;
    }
    // gcc, clang, mypy, ghc: `path:line[:col]: error: …`, `…: fatal error: …`.
    compiler_error(t)
}

/// Failure lines too common in other logs to keep everywhere, kept in a CI log ([`is_ci_log`]):
/// ScalaTest's `*** FAILED ***`, an exception's first line (`RuntimeException: …`,
/// `com.x.TimeoutException: 30.seconds`), Travis's `The command "git clone …" failed. Retrying`,
/// and a line that ends by saying something failed (`Running the tests in 'x.R' failed.`).
/// `t` is a [`visible`] line with its indentation trimmed. Lines like these open a failure's
/// detail, so the compressor also keeps a few lines around each.
pub(super) fn is_failure_in_ci_log(t: &str) -> bool {
    // sbt and Maven prefix every line with its level: `[info] - test *** FAILED ***`.
    let t = ["[info] ", "[error] ", "[warn] ", "[INFO] ", "[ERROR] "]
        .iter()
        .find_map(|p| t.strip_prefix(p))
        .unwrap_or(t)
        .trim_start();
    if t.contains("*** FAILED ***") || t.contains("FAILURES!") {
        return true;
    }
    if t.starts_with("The command \"") && t.contains("\" failed") {
        return true;
    }
    let lower_end = t.trim_end_matches(['.', '!', ':', ' ']);
    if lower_end.ends_with(" failed") || lower_end.ends_with(" FAILED") {
        return true;
    }
    // `Name: message` or a bare `Name`, where the name is a (dotted) identifier ending in
    // Exception or Error.
    let name = t.split([':', ' ']).next().unwrap_or("");
    !name.is_empty()
        && (name.ends_with("Exception") || name.ends_with("Error"))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '$' | '\\'))
        && t.get(name.len()..)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(':'))
}

/// `1) suite name`: mocha's and PHPUnit's numbered failures.
fn numbered_failure(t: &str) -> bool {
    let rest = t.trim_start_matches(|c: char| c.is_ascii_digit());
    (1..=4).contains(&(t.len() - rest.len()))
        && rest
            .strip_prefix(") ")
            .is_some_and(|r| r.starts_with(|c: char| !c.is_whitespace()))
}

/// Whether `key` is followed by a number other than 0 (`Failures: 2`).
fn nonzero_after(t: &str, key: &str) -> bool {
    t.split(key)
        .skip(1)
        .any(|rest| rest.starts_with(|c: char| c.is_ascii_digit()) && !rest.starts_with("0"))
}

/// `path:line[:col]: error` or `: fatal error`, with no space in the path.
fn compiler_error(t: &str) -> bool {
    for needle in [": error", ": fatal error"] {
        let Some((loc, _)) = t.split_once(needle) else {
            continue;
        };
        let mut parts = loc.rsplit(':');
        let last_is_num = parts
            .next()
            .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        if last_is_num && !loc.contains(' ') && loc.contains(':') {
            return true;
        }
    }
    false
}

/// The code in what follows a Travis command's closing quote: ` exited with 2.`, ` failed and
/// exited with 2 during .`
fn exit_code(after: &str) -> Option<u32> {
    let after = after.trim_start();
    let code = after
        .strip_prefix("exited with ")
        .or_else(|| after.strip_prefix("failed and exited with "))?;
    code.split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()
}

/// For an exit marker that reports a failure, the command the step ran, if the runner names it
/// (Travis: `The command "make test" exited with 2.`), or `""` (GitHub Actions, GitLab).
/// `None` for any other line, and for an exit code of 0.
fn exit_marker(t: &str) -> Option<&str> {
    if let Some(rest) = t.strip_prefix("The command \"") {
        let (cmd, after) = rest.rsplit_once('"')?;
        return (exit_code(after)? != 0).then_some(cmd);
    }
    if let Some(code) = t.strip_prefix("##[error]Process completed with exit code ") {
        let code = code.trim_end_matches('.');
        return (code.parse::<u32>().ok()? != 0).then_some("");
    }
    t.starts_with("ERROR: Job failed").then_some("")
}

/// The lines to keep for each failing step: from the step's start, or `tail` lines above its
/// exit marker if the step is longer, down to the marker. A step starts at the runner's echo of
/// the command the marker names (`$ make test`) or at GitHub Actions' `##[group]Run` line.
///
/// Travis wraps a multi-line command in its exit line (`The command "case $X in` … `" exited
/// with 1.`), so the marker ends where the quote closes. And a Travis log that never reaches its
/// closing `Done. Your build exited with N.` was cut off mid-step: its end is a failing step's.
pub(super) fn failing_steps(
    visible: &[Cow<'_, str>],
    travis: bool,
    tail: usize,
) -> Vec<RangeInclusive<usize>> {
    let mut ends: Vec<(usize, Option<&str>)> = Vec::new();
    let mut i = 0;
    while i < visible.len() {
        let t = visible[i].trim();
        if let Some(cmd) = exit_marker(t) {
            ends.push((i, (!cmd.is_empty()).then_some(cmd)));
        } else if let Some(first) = t.strip_prefix("The command \"").filter(|r| {
            // A one-line marker that isn't a failure (`… exited with 0.`, `… failed.
            // Retrying, 2 of 3.`) is not the first line of a wrapped command.
            r.rsplit_once('"').is_none_or(|(_, after)| {
                exit_code(after).is_none() && !after.trim_start().starts_with("failed")
            })
        }) {
            // A wrapped command: find where its quote closes, a few lines on.
            let close =
                (i + 1..visible.len().min(i + 50)).find(|&j| visible[j].trim().starts_with("\" "));
            if let Some(j) = close {
                if exit_code(visible[j].trim().trim_start_matches('"')).is_some_and(|c| c != 0) {
                    ends.push((j, Some(first)));
                }
                i = j;
            }
        }
        i += 1;
    }
    if travis
        && !visible
            .iter()
            .any(|l| l.trim().starts_with("Done. Your build exited with "))
    {
        ends.push((visible.len().saturating_sub(1), Some("")));
    }

    let mut out = Vec::new();
    for (end, cmd) in ends {
        let floor = end.saturating_sub(tail);
        let start = (floor..end).rev().find(|&j| {
            let t = visible[j].trim();
            match cmd {
                None => t.starts_with("##[group]Run "),
                // A cut-off Travis log: its last command.
                Some("") => t.starts_with("$ "),
                Some(cmd) => t.strip_prefix("$ ") == Some(cmd),
            }
        });
        out.push(start.unwrap_or(floor)..=end);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visible_strips_the_runner_prefix_and_colour() {
        assert_eq!(
            visible("2026-04-22T16:11:57.0015965Z     error[E0308]: mismatched types"),
            "    error[E0308]: mismatched types"
        );
        assert_eq!(
            visible("\x1b[31;1mThe command \"x\" exited with 1.\x1b[0m\r"),
            "The command \"x\" exited with 1."
        );
        assert_eq!(
            visible("Receiving 10%\rReceiving 100%, done.\r"),
            "Receiving 100%, done."
        );
        assert_eq!(visible("plain"), "plain");
    }

    #[test]
    fn failure_shapes() {
        for t in [
            "FAILED tests/test_a.py::test_b - assert 1 == 2",
            "E       AssertionError: assert 1 == 2",
            "==================== FAILURES ====================",
            "======= 1 failed, 41 passed in 7.85s =======",
            "_________________ test_readme _________________",
            "error[E0308]: mismatched types",
            "--> src/lib.rs:5:5",
            "thread 'main' panicked at 'boom', src/main.rs:1:1",
            "test result: FAILED. 550 passed; 1 failed",
            "src/a.ts(3,5): error TS2322: Type 'x' is not assignable",
            "pandas/compat/pyarrow.py:69: error: Call to untyped function",
            "moments_simd.hpp:255:50: fatal error: x.h: No such file",
            "npm ERR! code ELIFECYCLE",
            "make: *** [test-ci] Error 1",
            "make[2]: *** [all] Error 2",
            "BUILD FAILED in 7m 41s",
            "Tests run: 9, Failures: 1, Errors: 0, Skipped: 0",
            "--- FAIL: TestX (0.00s)",
            "✕ renders the header (5 ms)",
            "2 failing",
            "1) DB_test::test_db_valid",
            "The command \"make test\" exited with 2.",
            "##[error]Process completed with exit code 1.",
        ] {
            assert!(is_failure(t), "{t}");
        }
    }

    #[test]
    fn routine_lines_are_not_failures() {
        for t in [
            "The command \"make test\" exited with 0.",
            "Tests run: 9, Failures: 0, Errors: 0, Skipped: 0",
            "======= 41 passed in 7.85s =======",
            "Compiling serde v1.0.0",
            "see http://example.com:8080: errors are logged",
            "0 failing",
            "Step 1) install",
            "The error handling section explains it.",
        ] {
            assert!(!is_failure(t), "{t}");
        }
    }

    fn vis(s: &str) -> Vec<Cow<'_, str>> {
        s.lines().map(visible).collect()
    }

    /// `failing_steps` as the log compressor calls it.
    fn steps(log: &str, tail: usize) -> Vec<RangeInclusive<usize>> {
        let travis = log
            .lines()
            .any(|l| is_marker_line(l) && l.contains("travis_"));
        failing_steps(&vis(log), travis, tail)
    }

    #[test]
    fn a_travis_step_runs_from_its_command_to_its_exit_line() {
        let log = "$ setup\nok\n$ make test\nout 1\nout 2\nThe command \"make test\" exited with 2.\ndone";
        assert_eq!(steps(log, 100), vec![2..=5]);
        // A step longer than the tail keeps only its last lines.
        assert_eq!(steps(log, 2), vec![3..=5]);
        // A passing step keeps nothing.
        let ok = "$ make test\nout\nThe command \"make test\" exited with 0.";
        assert!(steps(ok, 100).is_empty());
    }

    #[test]
    fn a_wrapped_travis_command_ends_where_its_quote_closes() {
        let log = "$ case \"$B\" in\nboom\nThe command \"case \"$B\" in\n  x) make;;\nesac\n\" exited with 1.\nDone. Your build exited with 1.";
        assert_eq!(steps(log, 100), vec![0..=5]);
    }

    #[test]
    fn a_one_line_exit_marker_does_not_open_a_wrapped_command() {
        // A passing step's exit line must not be read as a wrapped command whose quote closes
        // at the next `" exited` line: that skips b's exit line and names the wrong command.
        let log = "$ b\nb out\nThe command \"a\" exited with 0.\nThe command \"b\" exited with 1.\n\
                   $ case $X in\nboom\nThe command \"case $X in\n  x) make;;\n\" exited with 1.";
        assert_eq!(steps(log, 100), vec![0..=3, 4..=8]);
        // Nor is a retried command's.
        let retry = log.replace(
            "The command \"a\" exited with 0.",
            "The command \"a\" failed. Retrying, 2 of 3.",
        );
        assert_eq!(steps(&retry, 100), vec![0..=3, 4..=8]);
    }

    #[test]
    fn a_cut_off_travis_log_ends_in_a_failing_step() {
        let log = "travis_fold:start:install\n$ make lint\nlint 1\nlint 2";
        assert_eq!(steps(log, 100), vec![1..=3]);
        // One that reached its closing line is complete.
        let done = format!("{log}\nDone. Your build exited with 0.");
        assert!(steps(&done, 100).is_empty());
        // Without Travis markers, an ending is just an ending.
        assert!(steps("$ make lint\nlint 1\nlint 2", 100).is_empty());
    }

    #[test]
    fn a_github_actions_step_runs_from_its_group_line() {
        let log = "2026-01-01T00:00:00.1Z ##[group]Run make\n2026-01-01T00:00:00.1Z make\n\
                   2026-01-01T00:00:00.1Z ##[endgroup]\n2026-01-01T00:00:00.1Z boom\n\
                   2026-01-01T00:00:00.1Z ##[error]Process completed with exit code 2.";
        assert_eq!(steps(log, 100), vec![0..=4]);
    }

    #[test]
    fn ci_logs_are_told_by_runner_markers() {
        let travis = "travis_fold:start:git\r\x1b[0K$ git clone x\ntravis_time:end:1:start=1\r\x1b[0K\n\
                      travis_fold:end:git\r\x1b[0K\nrest";
        assert!(is_ci_log(travis));
        let gha = "2026-01-01T00:00:00.1Z ##[group]Run make\n2026-01-01T00:00:00.1Z ##[endgroup]\n\
                   2026-01-01T00:00:00.1Z ##[error]Process completed with exit code 2.";
        assert!(is_ci_log(gha));
        // A doc that mentions markers, even on a line of their own once or twice, is not a log.
        let doc =
            "Travis writes `travis_fold:start:x` lines.\ntravis_fold:start:x\n##[group]Run\nprose";
        assert!(!is_ci_log(doc));
    }

    #[test]
    fn failure_lines_kept_only_in_ci_logs() {
        for t in [
            "[info] - http/2 client *** FAILED ***",
            "RuntimeException: Undefined property: CI_DB_mysql_driver::$_is_unbuffered",
            "[info]   com.twitter.util.TimeoutException: 30.seconds",
            "The command \"eval git clone x\" failed. Retrying, 2 of 3.",
            "Running the tests in 'tests/test-all.R' failed.",
            "FAILURES!",
            "AssertionError",
        ] {
            assert!(is_failure_in_ci_log(t), "{t}");
        }
        for t in [
            "Compiling serde v1.0.0",
            "ErrorHandling is configured",
            "The command \"make\" exited with 0.",
            "see MyError in the docs",
        ] {
            assert!(!is_failure_in_ci_log(t), "{t}");
        }
    }
}
