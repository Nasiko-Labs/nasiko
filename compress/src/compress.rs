//! The single funnel. Every invariant lives here rather than in each compressor, so a compressor
//! added later inherits all of them and cannot regress any — the only way to bypass the
//! never-grows check would be making a compressor `pub`, which is a visible API change.

use crate::compressed::Compressed;
use crate::compressors;
use crate::content_type::ContentType;
use crate::detect::detect;
use crate::marker;
use crate::policy::Policy;
use crate::text;

/// Characters kept either side of the elision when an input exceeds `max_input_bytes`.
const CEILING_HEAD_CHARS: usize = 2000;
const CEILING_TAIL_CHARS: usize = 1000;

/// Bytes of an input over `max_input_bytes` that detection reads to tell whether it is a log.
const LOG_PREFIX_BYTES: usize = 64 * 1024;

/// Detect `input`'s shape and compress it.
///
/// Infallible: anything that cannot be compressed — malformed input, a type with no compressor,
/// a policy that excludes it, an output that would not be smaller — comes back unchanged.
pub fn compress<'a>(input: &'a str, policy: &Policy<'_>) -> Compressed<'a> {
    // Checked before the ceiling, so a disabled policy returns any input byte-identical however
    // large, and before detection, whose full JSON parse is the cost the ceiling exists to avoid.
    //
    // Idempotency: input already carrying one of our breadcrumbs is our own prior output (or
    // contains it), and re-eliding around a marker would produce different bytes on every pass.
    if !policy.enabled || marker::contains_marker(input) {
        return Compressed::unchanged(input, ContentType::Prose);
    }

    // Bounded time, checked before detection: the Json rule needs a full parse, and a huge
    // malformed blob must not pay for one before any ceiling applies. A log is the exception: a
    // CI job or a service's output passes 1 MiB easily, and head and tail alone drop the failure
    // in its middle. Detection on a bounded prefix tells a log, and the log compressor is one
    // linear pass, so a log up to `max_log_bytes` is compressed whole. Only when logs are
    // compressed at all: with `log` masked off, the type check below would send it untouched,
    // and the ceiling has to bound what is sent for every type.
    let over_ceiling = input.len() > policy.max_input_bytes;
    // `over_ceiling` first: the prefix check is a detection of its own, wasted on any input
    // the ceiling doesn't apply to.
    let log_exception = over_ceiling
        && input.len() <= policy.max_log_bytes
        && policy.types.contains(ContentType::Log)
        && log_prefix(input);
    if over_ceiling && !log_exception {
        return match text::head_tail(
            input,
            CEILING_HEAD_CHARS,
            CEILING_TAIL_CHARS,
            policy.recovery_ref,
        ) {
            Some(out) if out.len() < input.len() => {
                if policy.dry_run {
                    Compressed::projected(input, ContentType::Prose, out.len())
                } else {
                    Compressed::shrunk(input, ContentType::Prose, out)
                }
            }
            _ => Compressed::unchanged(input, ContentType::Prose),
        };
    }

    let kind = if over_ceiling {
        ContentType::Log
    } else {
        detect(input)
    };

    // The size floor exists because a marker costs about what eliding a small payload saves.
    // JSON is the exception: below the floor it is still rewritten, but only losslessly (no
    // recovery handle, so nothing is cut) — dropping whitespace from a 600-byte tool schema
    // costs no marker and loses nothing.
    let below_floor = input.len() < policy.min_bytes;
    if (below_floor && kind != ContentType::Json) || !policy.types.contains(kind) {
        return Compressed::unchanged(input, kind);
    }
    let lossless_only;
    let policy = if below_floor {
        lossless_only = Policy {
            recovery_ref: None,
            ..*policy
        };
        &lossless_only
    } else {
        policy
    };

    // Fail-closed: compressors return `None` for "no saving found", which is indistinguishable
    // from "could not parse this". There is no error path out of here.
    let out = compressors::dispatch(kind, input, policy);

    // Only a log gets here over the ceiling, and what it sends is bounded too: compressed whole,
    // a log of several MiB can still be larger than a model's context. This also covers a log
    // the compressor found no saving in, which would otherwise go whole.
    let out = if over_ceiling {
        let kept = out.as_deref().unwrap_or(input);
        if kept.len() > policy.max_log_output_bytes {
            head_tail_lines(kept, policy.max_log_output_bytes, policy.recovery_ref).or(out)
        } else {
            out
        }
    } else {
        out
    };

    match out {
        // Never grows — the one length check, which no compressor can skip.
        Some(out) if !out.is_empty() && out.len() < input.len() => {
            if policy.dry_run {
                Compressed::projected(input, kind, out.len())
            } else {
                Compressed::shrunk(input, kind, out)
            }
        }
        _ => Compressed::unchanged(input, kind),
    }
}

/// Whether `input`'s first [`LOG_PREFIX_BYTES`], cut at a line end, are detected as a log.
fn log_prefix(input: &str) -> bool {
    let head = text::take_bytes(input, LOG_PREFIX_BYTES);
    let head = head.rfind('\n').and_then(|i| head.get(..i)).unwrap_or(head);
    detect(head) == ContentType::Log
}

/// `s` cut to at most `budget` bytes plus a marker: a quarter from the head and the rest from the
/// tail, each cut at a line end where there is one. More goes to the tail because a CI failure
/// sits at the end of its log. `None` if `s` already fits.
fn head_tail_lines(s: &str, budget: usize, recovery_ref: Option<&str>) -> Option<String> {
    if s.len() <= budget {
        return None;
    }
    let head_budget = budget / 4;
    let head = text::take_bytes(s, head_budget);
    let head = head
        .rfind('\n')
        .and_then(|i| head.get(..=i))
        .unwrap_or(head);

    let mut tail_start = s.len() - (budget - head_budget);
    while !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let tail = s.get(tail_start..)?;
    // Skip the partial line, unless it is the only one.
    let tail = tail
        .find('\n')
        .and_then(|i| tail.get(i + 1..))
        .filter(|rest| !rest.is_empty())
        .unwrap_or(tail);
    let tail_start = s.len() - tail.len();
    let middle = s.get(head.len()..tail_start)?;
    if middle.is_empty() {
        return None;
    }

    let sep = if head.is_empty() || head.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    Some(format!(
        "{head}{sep}{}\n{tail}",
        marker::elided_chars(middle.chars().count(), recovery_ref),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::content_type::TypeMask;
    use crate::marker::contains_marker;

    fn enabled() -> Policy<'static> {
        Policy {
            enabled: true,
            min_bytes: 0,
            types: TypeMask::ALL,
            ..Default::default()
        }
    }

    #[test]
    fn small_json_below_the_floor_is_rewritten_losslessly() {
        // A BFCL-style tool schema: 600 bytes, mostly indentation.
        let schema = serde_json::json!([{
            "name": "calculate_triangle_area",
            "description": "Calculate the area of a triangle given its base and height.",
            "parameters": {"type": "dict", "properties": {
                "base": {"type": "integer", "description": "The base of the triangle."},
                "height": {"type": "integer", "description": "The height of the triangle."}
            }, "required": ["base", "height"]}
        }]);
        let input = serde_json::to_string_pretty(&schema).unwrap();
        let policy = Policy {
            min_bytes: 2048,
            recovery_ref: Some("h-ignored-below-the-floor"),
            ..enabled()
        };
        assert!(input.len() < policy.min_bytes);

        let out = compress(&input, &policy);

        assert!(out.is_changed(), "indentation should go");
        let back: serde_json::Value = serde_json::from_str(out.text()).unwrap();
        assert_eq!(back, schema, "nothing may be cut below the floor");
        assert!(!contains_marker(out.text()));
    }

    #[test]
    fn small_non_json_below_the_floor_is_untouched() {
        let log = "2026-01-01T00:00:00Z INFO a\n".repeat(20);
        let policy = Policy {
            min_bytes: 2048,
            ..enabled()
        };
        assert!(!compress(&log, &policy).is_changed());
    }

    fn noisy_log() -> String {
        let mut s = String::new();
        for i in 0..200 {
            s.push_str(&format!(
                "2026-01-01T00:00:{:02}Z INFO handled request {i}\n",
                i % 60
            ));
        }
        s.push_str("2026-01-01T00:05:00Z ERROR upstream timed out\n");
        s
    }

    #[test]
    fn disabled_policy_returns_input_unchanged() {
        let input = noisy_log();
        let out = compress(&input, &Policy::default());
        assert!(!out.is_changed());
        assert_eq!(out.text(), input);
    }

    #[test]
    fn input_below_min_bytes_is_untouched() {
        let policy = Policy {
            min_bytes: 1 << 20,
            ..enabled()
        };
        let input = noisy_log();
        assert!(!compress(&input, &policy).is_changed());
    }

    #[test]
    fn type_excluded_by_mask_is_untouched() {
        let policy = Policy {
            types: TypeMask::NONE,
            ..enabled()
        };
        let input = noisy_log();
        assert!(!compress(&input, &policy).is_changed());
    }

    #[test]
    fn dry_run_reports_the_saving_without_changing_the_text() {
        let input = noisy_log();
        let policy = Policy {
            dry_run: true,
            ..enabled()
        };
        let out = compress(&input, &policy);
        assert_eq!(out.text(), input);
        assert!(!out.is_changed());
        assert!(
            out.saved_bytes() > 0,
            "dry run should still report a saving"
        );
    }

    #[test]
    fn output_carrying_a_marker_is_not_compressed_again() {
        let input = noisy_log();
        let policy = enabled();
        let once = compress(&input, &policy).into_text();
        let twice = compress(&once, &policy);
        assert_eq!(twice.text(), once);
    }

    #[test]
    fn oversized_input_is_truncated_without_parsing() {
        let input = "a".repeat(10_000);
        let policy = Policy {
            max_input_bytes: 1000,
            ..enabled()
        };
        let out = compress(&input, &policy);
        assert!(out.is_changed());
        assert!(out.text().len() < input.len());
        assert!(marker::contains_marker(out.text()));
    }

    #[test]
    fn oversized_input_under_a_disabled_policy_is_byte_identical() {
        let input = "a".repeat(10_000);
        let policy = Policy {
            max_input_bytes: 1000,
            ..Policy::default()
        };
        let out = compress(&input, &policy);
        assert!(!out.is_changed());
        assert_eq!(out.text(), input);
    }

    #[test]
    fn oversized_input_under_dry_run_reports_the_cut_without_making_it() {
        let input = "a".repeat(10_000);
        let policy = Policy {
            max_input_bytes: 1000,
            dry_run: true,
            ..enabled()
        };
        let out = compress(&input, &policy);
        assert_eq!(out.text(), input);
        assert!(!out.is_changed());
        assert!(
            out.saved_bytes() > 0,
            "dry run should still report the ceiling's saving"
        );
    }

    #[test]
    fn oversized_but_incompressible_input_survives_intact() {
        // Shorter than head+tail, so `head_tail` declines and the ceiling must not mangle it.
        let input = "x".repeat(50);
        let policy = Policy {
            max_input_bytes: 10,
            ..enabled()
        };
        assert_eq!(compress(&input, &policy).text(), input);
    }

    #[test]
    fn type_with_no_compressor_is_untouched() {
        let prose = "word ".repeat(2000);
        let out = compress(&prose, &enabled());
        assert_eq!(out.content_type(), ContentType::Prose);
        assert!(!out.is_changed());
    }

    fn service_log(lines: usize) -> String {
        (0..lines)
            .map(|i| {
                if i == lines / 2 {
                    format!("2026-01-01T00:00:00Z ERROR disk full on node {i}\n")
                } else {
                    format!("2026-01-01T00:00:00Z INFO handled request {i} for a client\n")
                }
            })
            .collect()
    }

    #[test]
    fn a_log_over_the_ceiling_is_compressed_whole() {
        let log = service_log(40_000);
        let policy = Policy {
            max_input_bytes: 1 << 20,
            ..enabled()
        };
        assert!(log.len() > policy.max_input_bytes);
        let out = compress(&log, &policy);
        assert_eq!(out.content_type(), ContentType::Log);
        // The failure in the middle survives, which head and tail alone would drop.
        assert!(out.text().contains("ERROR disk full on node 20000"));
        assert!(out.compressed_bytes() < log.len() / 10);
    }

    #[test]
    fn a_log_over_the_second_ceiling_gets_head_and_tail() {
        let log = service_log(40_000);
        let policy = Policy {
            max_input_bytes: 1 << 20,
            max_log_bytes: 2 << 20,
            ..enabled()
        };
        assert!(log.len() > policy.max_log_bytes);
        let out = compress(&log, &policy);
        assert_eq!(out.content_type(), ContentType::Prose);
        assert!(!out.text().contains("disk full"));
    }

    #[test]
    fn anything_else_over_the_ceiling_still_gets_head_and_tail() {
        // A huge JSON payload: its prefix is not a log, and it is never parsed whole.
        let json = format!(r#"{{"items":[{}]}}"#, "1,".repeat(1_000_000));
        let policy = Policy {
            max_input_bytes: 1 << 20,
            ..enabled()
        };
        let out = compress(&json, &policy);
        assert_eq!(out.content_type(), ContentType::Prose);
        assert!(out.compressed_bytes() < 16_384);
    }

    #[test]
    fn a_log_over_the_ceiling_gets_head_and_tail_when_logs_are_masked_off() {
        // The ceiling bounds what is sent for every type; a masked-off log must not go whole.
        let log = service_log(40_000);
        let policy = Policy {
            max_input_bytes: 1 << 20,
            types: TypeMask::from_labels("json").unwrap(),
            ..enabled()
        };
        let out = compress(&log, &policy);
        assert!(out.is_changed());
        assert_eq!(out.content_type(), ContentType::Prose);
        assert!(out.compressed_bytes() < 16_384);
    }

    #[test]
    fn a_log_over_the_ceiling_sends_at_most_the_output_budget() {
        let log = service_log(40_000);
        let uncapped = Policy {
            max_input_bytes: 1 << 20,
            max_log_output_bytes: usize::MAX,
            ..enabled()
        };
        let whole = compress(&log, &uncapped);
        let budget = whole.compressed_bytes() / 2;
        let policy = Policy {
            max_log_output_bytes: budget,
            ..uncapped
        };

        let out = compress(&log, &policy);
        assert_eq!(out.content_type(), ContentType::Log);
        assert!(out.compressed_bytes() <= budget + 128);
        assert!(contains_marker(out.text()));
        // Both ends come from the compressed log, not the raw input.
        let whole_text = whole.text();
        let text = out.text();
        let first = text.lines().next().unwrap();
        let last = text.lines().last().unwrap();
        assert!(whole_text.starts_with(first));
        assert!(whole_text.trim_end().ends_with(last));
    }

    #[test]
    fn a_log_over_the_ceiling_under_the_output_budget_is_not_cut() {
        let log = service_log(40_000);
        let policy = Policy {
            max_input_bytes: 1 << 20,
            ..enabled()
        };
        let out = compress(&log, &policy);
        assert!(out.compressed_bytes() <= policy.max_log_output_bytes);
        assert!(out.text().contains("ERROR disk full on node 20000"));
    }

    #[test]
    fn the_output_budget_does_not_apply_under_the_ceiling() {
        let log = service_log(2_000);
        let policy = Policy {
            max_log_output_bytes: 16,
            ..enabled()
        };
        assert!(log.len() < policy.max_input_bytes);
        let out = compress(&log, &policy);
        assert!(out.compressed_bytes() > 16);
        assert!(out.text().contains("ERROR disk full on node 1000"));
    }

    #[test]
    fn head_tail_lines_cuts_at_line_ends_within_the_budget() {
        let s: String = (0..1000).map(|i| format!("line {i:04}\n")).collect();
        let out = head_tail_lines(&s, 400, None).unwrap();
        let (head, rest) = out.split_once('[').unwrap();
        assert!(head.ends_with('\n') && head.len() <= 100);
        assert!(head.starts_with("line 0000\n"));
        assert!(out.ends_with("line 0999\n"));
        assert!(out.len() <= 400 + 64);
        // Every kept line is whole.
        for line in out.lines().filter(|l| !contains_marker(l)) {
            assert_eq!(line.len(), 9, "{line:?} in {rest:?}");
        }
        assert!(head_tail_lines(&s, s.len(), None).is_none());
    }

    #[test]
    fn head_tail_lines_never_splits_a_multibyte_character() {
        let s = "€".repeat(10_000);
        for budget in [100, 101, 102, 103, 1001] {
            let out = head_tail_lines(&s, budget, None).unwrap();
            assert!(out.len() <= budget + 64);
        }
    }
}
