//! Keeps the head, the tail, and everything that went wrong. Drops the INFO/DEBUG middle.
//!
//! A log reaches a model because something in it failed, so severity is the retention signal —
//! never position alone. In a CI log that includes the failures build and test tools print
//! without a level, and the end of each failing step ([`super::ci`]).

use std::borrow::Cow;

use super::ci;
use crate::marker;
use crate::policy::Policy;

pub(super) fn compress(input: &str, policy: &Policy<'_>) -> Option<String> {
    let lines: Vec<&str> = input.lines().collect();
    let (head, tail) = policy.level.log_head_tail();
    if lines.len() <= head + tail + 1 {
        return None;
    }
    let visible: Vec<Cow<'_, str>> = lines.iter().map(|l| ci::visible(l)).collect();
    let severe: Vec<bool> = lines
        .iter()
        .zip(&visible)
        .map(|(l, v)| is_severe(l, v))
        .collect();

    let mut keep = vec![false; lines.len()];
    for (i, v) in visible.iter().enumerate() {
        keep[i] = i < head || i >= lines.len() - tail || severe[i] || is_stack_frame(v);
    }

    // A stack trace is only useful attached to the line that raised it.
    for i in 0..lines.len() {
        if keep[i] && severe[i] {
            for (j, v) in visible.iter().enumerate().skip(i + 1) {
                if !is_stack_frame(v) {
                    break;
                }
                keep[j] = true;
            }
        }
    }

    // A CI log by the rule `ci::is_ci_log` and `detect` use: three runner marker lines. The CI
    // rules below apply only in one, so a log without CI markers compresses as it always did,
    // even if a line of it looks like an exit marker (`ERROR: Job failed: id=…`).
    let markers: Vec<bool> = lines.iter().map(|l| ci::is_marker_line(l)).collect();
    let is_ci = markers.iter().filter(|m| **m).nth(2).is_some();

    // What explains a failed CI step is mostly the step's own output, with no error word.
    if is_ci {
        let travis = lines
            .iter()
            .zip(&markers)
            .any(|(l, m)| *m && l.contains("travis_"));
        for step in ci::failing_steps(&visible, travis, policy.level.log_failing_step_lines()) {
            keep[step].iter_mut().for_each(|k| *k = true);
        }
    }

    // In a CI log, a failure line opens its detail (a stack trace behind sbt's `[info]`, a
    // test's last lines of output), so a few lines around each are kept too.
    if is_ci {
        let (before, after) = policy.level.ci_failure_context();
        let n = lines.len();
        for (i, v) in visible.iter().enumerate() {
            let t = v.trim();
            if ci::is_failure(t) || ci::is_failure_in_ci_log(t) {
                let lo = i.saturating_sub(before);
                let hi = (i + after).min(n - 1);
                keep[lo..=hi].iter_mut().for_each(|k| *k = true);
            }
        }
    }

    Some(render(input, &lines, &keep, policy))
}

/// `lines` with every run of dropped lines replaced by one counted marker. Ends with a newline
/// only if `input` did, so the kept lines stay an exact sub-sequence of the original.
pub(super) fn render(input: &str, lines: &[&str], keep: &[bool], policy: &Policy<'_>) -> String {
    let mut out = String::with_capacity(lines.iter().map(|l| l.len() + 1).sum::<usize>());
    let mut dropped = 0usize;

    for (i, line) in lines.iter().enumerate() {
        if keep[i] {
            if dropped > 0 {
                out.push_str(&marker::elided_lines(dropped, policy.recovery_ref));
                out.push('\n');
                dropped = 0;
            }
            out.push_str(line);
            out.push('\n');
        } else {
            dropped += 1;
        }
    }
    if dropped > 0 {
        out.push_str(&marker::elided_lines(dropped, policy.recovery_ref));
        out.push('\n');
    }
    if !input.ends_with('\n') {
        out.pop();
    }
    out
}

/// `line` and its [`ci::visible`] text. A traceback header is the failure it is about to
/// narrate; the frames that follow it must stay attached to it, and it carries no level word of
/// its own. Nor does a build or test tool's failure line.
fn is_severe(line: &str, visible: &str) -> bool {
    crate::levels::is_severe(line)
        || starts_with_traceback(visible)
        || ci::is_failure(visible.trim())
}

fn starts_with_traceback(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("Traceback") || trimmed.starts_with("Caused by")
}

fn is_stack_frame(line: &str) -> bool {
    let trimmed = line.trim_start();
    if line.len() == trimmed.len() {
        // Unindented lines are frames only when they announce one.
        return trimmed.starts_with("Caused by") || trimmed.starts_with("Traceback");
    }
    trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed.starts_with("Caused by")
        || (trimmed.contains(':') && trimmed.contains(".rs"))
        || (trimmed.contains(':') && trimmed.contains(".py"))
        || (trimmed.contains(':') && trimmed.contains(".js"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content_type::TypeMask;
    use crate::policy::Level;

    fn policy() -> Policy<'static> {
        Policy {
            enabled: true,
            min_bytes: 0,
            types: TypeMask::ALL,
            level: Level::Balanced,
            ..Default::default()
        }
    }

    fn noisy(errors_at: &[usize], total: usize) -> String {
        (0..total)
            .map(|i| {
                if errors_at.contains(&i) {
                    format!("2026-01-01T00:00:00Z ERROR failure number {i}\n")
                } else {
                    format!("2026-01-01T00:00:00Z INFO handled request {i}\n")
                }
            })
            .collect()
    }

    #[test]
    fn the_output_ends_with_a_newline_only_if_the_input_did() {
        let with = noisy(&[100], 200);
        assert!(compress(&with, &policy()).unwrap().ends_with('\n'));
        let without = with.trim_end_matches('\n');
        let out = compress(without, &policy()).unwrap();
        assert!(!out.ends_with('\n'));
        assert!(out.ends_with("handled request 199"));
    }

    #[test]
    fn keeps_errors_from_the_middle_and_drops_info_noise() {
        let input = noisy(&[100], 200);
        let out = compress(&input, &policy()).unwrap();

        assert!(out.len() < input.len());
        assert!(out.contains("failure number 100"), "dropped the error");
        assert!(out.contains("lines elided"));
        assert!(!out.contains("handled request 100"));
    }

    #[test]
    fn keeps_head_and_tail() {
        let input = noisy(&[], 200);
        let out = compress(&input, &policy()).unwrap();
        assert!(out.contains("handled request 0"));
        assert!(out.contains("handled request 199"));
    }

    #[test]
    fn keeps_stack_frames_attached_to_their_traceback() {
        // Tracebacks arrive without any log-level line, so the only retention signal is the
        // traceback header itself.
        let mut input = noisy(&[], 10);
        input.push_str("Traceback (most recent call last):\n");
        input.push_str("  File \"/app/src/main.py\", line 9, in <module>\n");
        input.push_str("    run()\n");

        let out = compress(&input, &policy()).unwrap();

        assert!(out.contains("Traceback (most recent call last)"));
        assert!(out.contains("File \"/app/src/main.py\""));
    }

    #[test]
    fn keeps_stack_frames_attached_to_their_error() {
        let mut input = noisy(&[], 100);
        input.push_str("2026-01-01T00:00:00Z ERROR boom\n");
        input.push_str("    at src/main.rs:42\n");
        input.push_str("    at src/lib.rs:7\n");
        input.push_str(&noisy(&[], 100));

        let out = compress(&input, &policy()).unwrap();

        assert!(out.contains("at src/main.rs:42"));
        assert!(out.contains("at src/lib.rs:7"));
    }

    #[test]
    fn keeps_lower_case_and_structured_errors_from_the_middle() {
        let mut lines: Vec<String> = (0..200)
            .map(|i| {
                format!(
                    "[Sun Dec 04 05:{:02}:00 2005] [notice] child {i} started",
                    i % 60
                )
            })
            .collect();
        lines[100] =
            "[Sun Dec 04 05:15:09 2005] [error] [client 222.166.160.184] Directory index forbidden"
                .into();
        lines[120] = "ts=05:20:00 level=fatal msg=\"disk full\"".into();
        lines[140] = "[Sun Dec 04 05:30:00 2005] [notice] parity error corrected".into();
        let input = lines.join("\n");

        let out = compress(&input, &policy()).unwrap();

        assert!(out.contains("222.166.160.184"), "dropped the [error] line");
        assert!(out.contains("disk full"), "dropped the level=fatal line");
        assert!(
            !out.contains("parity error corrected"),
            "kept a notice that only mentions an error"
        );
    }

    #[test]
    fn short_log_is_left_alone() {
        let input = noisy(&[], 4);
        assert!(compress(&input, &policy()).is_none());
    }

    #[test]
    fn elision_counts_are_accurate() {
        let input = noisy(&[], 200);
        let out = compress(&input, &policy()).unwrap();
        let (head, tail) = Level::Balanced.log_head_tail();
        let expected = 200 - head - tail;
        assert!(
            out.contains(&format!("{expected} lines elided")),
            "wrong count in: {out}"
        );
    }

    #[test]
    fn multibyte_log_lines_do_not_panic() {
        let input: String = (0..200)
            .map(|i| format!("2026-01-01T00:00:00Z INFO naïve · café · {i}\n"))
            .collect();
        assert!(compress(&input, &policy()).is_some());
    }

    fn conservative() -> Policy<'static> {
        Policy {
            level: Level::Conservative,
            ..policy()
        }
    }

    /// A GitHub Actions job: setup noise, then a failing step whose cause has no log level.
    fn gha_failure() -> String {
        let ts = "2026-04-22T16:11:57.0015965Z";
        let mut s = String::new();
        for i in 0..600 {
            s.push_str(&format!("{ts} Downloading package {i}\n"));
        }
        s.push_str(&format!(
            "{ts} ##[group]Run cargo test\n{ts} cargo test\n{ts} ##[endgroup]\n"
        ));
        for i in 0..200 {
            s.push_str(&format!("{ts}    Compiling crate{i} v0.1.0\n"));
        }
        s.push_str(&format!(
            "{ts} error[E0308]: mismatched types\n{ts}   --> src/lib.rs:5:5\n\
             {ts} expected `u32`, found `&str`\n{ts} at run (/work/x.js:9:1)\n"
        ));
        for i in 0..100 {
            s.push_str(&format!("{ts} note {i}\n"));
        }
        s.push_str(&format!(
            "{ts} ##[error]Process completed with exit code 101.\n"
        ));
        for i in 0..50 {
            s.push_str(&format!("{ts} Post job cleanup {i}\n"));
        }
        s
    }

    #[test]
    fn a_ci_failure_without_a_log_level_survives() {
        let out = compress(&gha_failure(), &conservative()).unwrap();
        // The compiler error, its location and the plain-text detail in the failing step.
        for kept in [
            "error[E0308]: mismatched types",
            "--> src/lib.rs:5:5",
            "expected `u32`, found `&str`",
            "##[error]Process completed with exit code 101.",
            "Run cargo test",
        ] {
            assert!(out.contains(kept), "{kept}");
        }
        // Setup noise before the step and cleanup after it still go.
        assert!(!out.contains("Downloading package 300"));
        assert!(!out.contains("Post job cleanup 20"));
    }

    #[test]
    fn a_step_longer_than_the_window_keeps_its_end() {
        // At the aggressive level a failing step keeps 100 lines above its exit marker.
        let p = Policy {
            level: Level::Aggressive,
            ..policy()
        };
        let out = compress(&gha_failure(), &p).unwrap();
        assert!(out.contains("note 99") && out.contains("error[E0308]"));
        assert!(!out.contains("Compiling crate150 "));
    }

    #[test]
    fn a_service_log_without_ci_markers_is_compressed_as_before() {
        // No exit markers and no build-tool failures: only the level rule and head/tail apply.
        let input = noisy(&[100, 250], 400);
        let out = compress(&input, &conservative()).unwrap();
        let kept: Vec<&str> = out.lines().filter(|l| !l.contains("elided")).collect();
        assert_eq!(kept.len(), 10 + 10 + 2);
    }

    #[test]
    fn a_service_log_with_job_failed_lines_is_compressed_as_before() {
        // `ERROR: Job failed` is GitLab's exit marker, but a service may log it too. Without
        // runner markers it is a severe line, not the end of a failing step with 400 lines
        // above it.
        let ts = "2026-01-01T00:00:00Z";
        let input: String = (0..2000)
            .map(|i| {
                if i % 500 == 499 {
                    format!("{ts} ERROR: Job failed: id={i}\n")
                } else {
                    format!("{ts} INFO handled request {i}\n")
                }
            })
            .collect();
        let out = compress(&input, &conservative()).unwrap();
        let kept: Vec<&str> = out.lines().filter(|l| !l.contains("elided")).collect();
        // Head, tail, and the failure lines outside them (499, 999, 1499; 1999 is the last line).
        assert_eq!(kept.len(), 10 + 10 + 3, "{out}");
        assert!(!out.contains("handled request 498"));
    }

    #[test]
    fn a_failure_in_a_ci_log_keeps_its_detail() {
        let body = |prefix: &str| {
            let mut s = String::from(prefix);
            for i in 0..300 {
                s.push_str(&format!("[info] - test {i} passed\n"));
            }
            s.push_str("[info] - streams *** FAILED ***\n[info]   TimeoutException: 30.seconds\n");
            s.push_str("[info]   detail line one\n");
            for i in 300..600 {
                s.push_str(&format!("[info] - test {i} passed\n"));
            }
            s
        };
        let travis = "travis_fold:start:a\r\x1b[0K\ntravis_time:start:b\r\x1b[0K\n\
                      travis_fold:end:a\r\x1b[0K\nDone. Your build exited with 1.\n";
        let out = compress(&body(travis), &conservative()).unwrap();
        assert!(out.contains("*** FAILED ***") && out.contains("detail line one"));
        // The same lines outside a CI log: none of them is a failure line there.
        let out = compress(&body(""), &conservative()).unwrap();
        assert!(!out.contains("detail line one"));
    }
}
