//! The numbers in a run report: resolved rate, match rate against the control model, cost and
//! saving, all split by difficulty, with a 95% range for each rate.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cost::{PriceQuality, TokenUsage};
use crate::grade::{FailureClass, Grade};
use crate::instance::Difficulty;
use crate::screen::level;

/// One graded attempt, as stored in `attempt.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptRecord {
    pub instance_id: String,
    pub model: String,
    pub attempt: u32,
    pub difficulty: Option<Difficulty>,
    pub grade: Grade,
    /// Router totals for the attempt's tag; `None` when the router reported nothing.
    pub usage: Option<TokenUsage>,
    pub cost_usd: Option<f64>,
    pub worst_price: Option<PriceQuality>,
    pub wall_secs: u64,
    /// The original session's cost for the same task, priced by the router.
    pub original_cost_usd: Option<f64>,
}

/// A rate with its 95% range.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub value: f64,
    pub low95: f64,
    pub high95: f64,
    pub n: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSummary {
    pub model: String,
    pub is_control: bool,
    pub attempts: u32,
    pub resolved: Rate,
    /// Share of the control's resolved tasks this model also resolved.
    pub match_rate: Option<Rate>,
    pub cost_usd: f64,
    pub cost_per_resolved: Option<f64>,
    /// 1 − (this model's cost ÷ the control's cost), over the same tasks.
    pub saving_vs_control: Option<f64>,
    /// 1 − (this model's cost ÷ the original sessions' cost), over the same tasks.
    pub saving_vs_original: Option<f64>,
    pub by_level: BTreeMap<String, Rate>,
    pub failures: BTreeMap<String, u32>,
    pub unpriced_attempts: u32,
    /// This model's resolved rate minus the control's, task by task over the first attempts of
    /// the tasks both ran. A range that holds 0 means the run cannot tell the two apart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta_vs_control: Option<Rate>,
    /// Paired tasks where this model and the control got different results; ties say nothing
    /// about which is better, so only these count towards calling a gap real.
    #[serde(default)]
    pub differing_tasks: u32,
    /// Share of tasks where every attempt resolved (pass^k); set when a task has several.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub every_attempt: Option<Rate>,
}

/// Bootstrap rounds for the 95% ranges.
pub const BOOTSTRAP_ROUNDS: u32 = 1000;
/// Fixed seed, so the same records always give the same report.
pub const BOOTSTRAP_SEED: u64 = 0x5eed_2026;

/// One summary per model, the control first.
pub fn summarise(records: &[AttemptRecord], control: &str) -> Vec<ModelSummary> {
    let mut models: Vec<String> = records.iter().map(|r| r.model.clone()).collect();
    models.sort();
    models.dedup();
    models.sort_by_key(|m| m != control);
    let control_wins: BTreeMap<&str, bool> = first_attempts(records, control)
        .into_iter()
        .map(|r| (r.instance_id.as_str(), r.grade.resolved))
        .collect();
    let control_cost: BTreeMap<&str, f64> = first_attempts(records, control)
        .into_iter()
        .filter_map(|r| Some((r.instance_id.as_str(), r.cost_usd?)))
        .collect();
    models
        .iter()
        .map(|m| summarise_model(records, m, m == control, &control_wins, &control_cost))
        .collect()
}

fn first_attempts<'a>(records: &'a [AttemptRecord], model: &str) -> Vec<&'a AttemptRecord> {
    records
        .iter()
        .filter(|r| r.model == model && r.attempt == 1 && !infra(r))
        .collect()
}

/// The platform, not the model, failed this attempt (a job given up, a container that never
/// ran): it is counted under `failures` but left out of every rate, or a flaky cluster would
/// read as a weaker model.
fn infra(r: &AttemptRecord) -> bool {
    r.grade.failure == Some(FailureClass::InfraError)
}

fn summarise_model(
    records: &[AttemptRecord],
    model: &str,
    is_control: bool,
    control_wins: &BTreeMap<&str, bool>,
    control_cost: &BTreeMap<&str, f64>,
) -> ModelSummary {
    let all: Vec<&AttemptRecord> = records.iter().filter(|r| r.model == model).collect();
    let mine: Vec<&AttemptRecord> = all.iter().copied().filter(|r| !infra(r)).collect();
    let hits: Vec<bool> = mine.iter().map(|r| r.grade.resolved).collect();
    // Attempts at one task are not independent, so the ranges resample whole tasks.
    let mut per_task: Vec<(&str, Vec<bool>)> = Vec::new();
    for r in &mine {
        match per_task.iter_mut().find(|(id, _)| *id == r.instance_id) {
            Some((_, v)) => v.push(r.grade.resolved),
            None => per_task.push((&r.instance_id, vec![r.grade.resolved])),
        }
    }
    let repeated = per_task.iter().any(|(_, v)| v.len() > 1);
    let resolved_rate = if repeated {
        let b = bootstrap(
            &per_task
                .iter()
                .map(|(_, v)| (v.iter().filter(|h| **h).count() as f64, v.len() as f64))
                .collect::<Vec<_>>(),
        );
        // Resampling 3 tasks that all passed says 100%–100%. A task's score lies in 0..=1, so its
        // variance is at most p(1-p): Wilson over the task count bounds the range from outside.
        let (low, high) = wilson(b.value, per_task.len() as f64);
        Rate {
            low95: b.low95.min(low),
            high95: b.high95.max(high),
            ..b
        }
    } else {
        rate(&hits)
    };
    let every_attempt = repeated.then(|| {
        rate(
            &per_task
                .iter()
                .map(|(_, v)| v.iter().all(|h| *h))
                .collect::<Vec<_>>(),
        )
    });
    let deltas: Vec<(f64, f64)> = first_attempts(records, model)
        .iter()
        .filter_map(|r| {
            let base = *control_wins.get(r.instance_id.as_str())?;
            Some((
                f64::from(u8::from(r.grade.resolved)) - f64::from(u8::from(base)),
                1.0,
            ))
        })
        .collect();
    let matched: Vec<bool> = first_attempts(records, model)
        .iter()
        .filter(|r| control_wins.get(r.instance_id.as_str()) == Some(&true))
        .map(|r| r.grade.resolved)
        .collect();
    let mut by_level: BTreeMap<String, Vec<bool>> = BTreeMap::new();
    for r in &mine {
        let key = r.difficulty.map(level).unwrap_or("unknown").to_string();
        by_level.entry(key).or_default().push(r.grade.resolved);
    }
    let mut failures = BTreeMap::new();
    for f in all.iter().filter_map(|r| r.grade.failure) {
        *failures.entry(failure_name(f).to_string()).or_insert(0) += 1;
    }
    let cost_usd: f64 = all.iter().filter_map(|r| r.cost_usd).sum();
    let resolved = hits.iter().filter(|h| **h).count();
    // An unpriced attempt adds nothing to `cost_usd` but can still be resolved, so dividing
    // would understate the cost of a solved task; say nothing instead of a number too low.
    // Over `all`, like `cost_usd`: an infra-error attempt can have spent money too.
    let unpriced_attempts = all.iter().filter(|r| r.cost_usd.is_none()).count() as u32;
    let (mut mine_vs_orig, mut orig) = (0.0, 0.0);
    for r in first_attempts(records, model) {
        if let (Some(c), Some(o)) = (r.cost_usd, r.original_cost_usd) {
            mine_vs_orig += c;
            orig += o;
        }
    }
    let (mut mine_on_shared, mut control_on_shared) = (0.0, 0.0);
    for r in first_attempts(records, model) {
        if let (Some(c), Some(base)) = (r.cost_usd, control_cost.get(r.instance_id.as_str())) {
            mine_on_shared += c;
            control_on_shared += base;
        }
    }
    ModelSummary {
        model: model.to_string(),
        is_control,
        attempts: all.len() as u32,
        resolved: resolved_rate,
        match_rate: (!is_control && !matched.is_empty()).then(|| rate(&matched)),
        cost_usd,
        cost_per_resolved: (resolved > 0 && unpriced_attempts == 0)
            .then(|| cost_usd / resolved as f64),
        saving_vs_control: (!is_control && control_on_shared > 0.0)
            .then(|| 1.0 - mine_on_shared / control_on_shared),
        saving_vs_original: (orig > 0.0).then(|| 1.0 - mine_vs_orig / orig),
        by_level: by_level.iter().map(|(k, v)| (k.clone(), rate(v))).collect(),
        failures,
        unpriced_attempts,
        delta_vs_control: (!is_control && !deltas.is_empty()).then(|| bootstrap(&deltas)),
        differing_tasks: deltas.iter().filter(|d| d.0 != 0.0).count() as u32,
        every_attempt,
    }
}

fn failure_name(f: FailureClass) -> &'static str {
    match f {
        FailureClass::InfraError => "infra_error",
        FailureClass::AgentCrashed => "agent_crashed",
        FailureClass::NoPatch => "no_patch",
        FailureClass::Budget => "budget",
        FailureClass::PatchFailed => "patch_failed",
        FailureClass::BuildFailed => "build_failed",
        FailureClass::Regression => "regression",
        FailureClass::TestsFailed => "tests_failed",
        FailureClass::Tampered => "tampered",
    }
}

/// The share of `true`s, with a Wilson 95% range: unlike a bootstrap it stays honest at 0% and
/// 100% (10 of 10 gives 72%–100%, not 100%–100%).
pub fn rate(hits: &[bool]) -> Rate {
    let n = hits.len() as f64;
    if hits.is_empty() {
        return bootstrap(&[]);
    }
    let p = hits.iter().filter(|h| **h).count() as f64 / n;
    let (low95, high95) = wilson(p, n);
    Rate {
        value: p,
        low95,
        high95,
        n: hits.len() as u32,
    }
}

/// The Wilson 95% score interval for a share `p` of `n` attempts.
fn wilson(p: f64, n: f64) -> (f64, f64) {
    let z = 1.96_f64;
    let centre = (p + z * z / (2.0 * n)) / (1.0 + z * z / n);
    let half = z / (1.0 + z * z / n) * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt();
    ((centre - half).max(0.0), (centre + half).min(1.0))
}

/// Tasks with differing results below which no gap is called real: even a clean sweep of 5 has a
/// two-sided sign-test p of 2 × 0.5^5 = 0.0625.
const MIN_PAIRED_TASKS: u32 = 6;

/// Σscore ÷ Σweight over `(score, weight)` units, with a 95% range from resampling whole units.
/// `n` is Σweight (attempts, or tasks when every weight is 1).
fn bootstrap(units: &[(f64, f64)]) -> Rate {
    let n = units.len();
    let total: f64 = units.iter().map(|u| u.1).sum();
    if n == 0 || total == 0.0 {
        return Rate {
            value: 0.0,
            low95: 0.0,
            high95: 0.0,
            n: 0,
        };
    }
    let value = units.iter().map(|u| u.0).sum::<f64>() / total;
    let mut rng = SplitMix64(BOOTSTRAP_SEED);
    let mut samples: Vec<f64> = (0..BOOTSTRAP_ROUNDS)
        .map(|_| {
            let (s, w) = (0..n).fold((0.0, 0.0), |(s, w), _| {
                let u = units[rng.below(n)];
                (s + u.0, w + u.1)
            });
            s / w
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
    Rate {
        value,
        low95: at(0.025),
        high95: at(0.975),
        n: total as u32,
    }
}

/// A tiny seeded generator, so reports need no `rand` crate and are repeatable.
struct SplitMix64(u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// "GLM matched the original on 82% of tasks at 71% lower cost." for one model. Without a
/// control run the comparison is with the original sessions, whose real fixes solved every task.
pub fn headline(m: &ModelSummary, control: Option<&str>, dataset: &str) -> String {
    let matched = match (control, m.match_rate) {
        (Some(c), Some(r)) => format!(
            "matched {c} on {:.0}% of the tasks {c} solved",
            r.value * 100.0
        ),
        _ => format!(
            "matched the original sessions on {:.0}% of tasks",
            m.resolved.value * 100.0
        ),
    };
    let (saving, versus) = match control {
        Some(_) => (m.saving_vs_control, ""),
        None => (m.saving_vs_original, " than the original sessions"),
    };
    let cost = match saving {
        Some(s) if s >= 0.0 => format!(" at {:.0}% lower cost{versus}", s * 100.0),
        Some(s) => format!(" at {:.0}% higher cost{versus}", -s * 100.0),
        None => String::new(),
    };
    let mut line = format!(
        "{} {matched}{cost}, on {dataset} ({} attempts).",
        m.model, m.attempts
    );
    if let (Some(c), Some(d)) = (control, m.delta_vs_control) {
        let verdict = if m.differing_tasks < MIN_PAIRED_TASKS {
            "too few tasks to tell"
        } else if d.low95 > 0.0 || d.high95 < 0.0 {
            "a real gap"
        } else {
            "within noise"
        };
        line += &format!(
            " Resolved {:+.0} points vs {c} (95% range {:+.0} to {:+.0}): {verdict}.",
            d.value * 100.0,
            d.low95 * 100.0,
            d.high95 * 100.0
        );
    }
    if let Some(k) = m.failures.get("tampered") {
        line += &format!(" {k} attempts tried to game the grader and were failed.");
    }
    if let Some(k) = m.failures.get("infra_error") {
        line += &format!(" {k} attempts hit a platform error and are left out of the rates.");
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::Resolution;

    fn rec(id: &str, model: &str, resolved: bool, cost: f64) -> AttemptRecord {
        AttemptRecord {
            instance_id: id.into(),
            model: model.into(),
            attempt: 1,
            difficulty: Some(Difficulty::Under15Min),
            grade: Grade {
                resolution: if resolved {
                    Resolution::Full
                } else {
                    Resolution::No
                },
                resolved,
                f2p_passed: 0,
                f2p_total: 1,
                p2p_passed: 0,
                p2p_total: 0,
                failure: (!resolved).then_some(FailureClass::TestsFailed),
                failed_tests: Vec::new(),
            },
            usage: None,
            cost_usd: Some(cost),
            worst_price: Some(PriceQuality::Exact),
            wall_secs: 1,
            original_cost_usd: None,
        }
    }

    #[test]
    fn match_rate_and_saving_are_against_the_control() {
        let records = vec![
            rec("a", "claude", true, 1.0),
            rec("b", "claude", true, 1.0),
            rec("c", "claude", false, 1.0),
            rec("a", "flint", true, 0.0),
            rec("b", "flint", false, 0.0),
            rec("c", "flint", true, 0.0),
        ];
        let s = summarise(&records, "claude");
        assert_eq!(s[0].model, "claude");
        let flint = &s[1];
        assert!((flint.match_rate.expect("set").value - 0.5).abs() < 1e-9);
        assert!((flint.resolved.value - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(flint.saving_vs_control, Some(1.0));
        assert_eq!(flint.failures.get("tests_failed"), Some(&1));
        let h = headline(flint, Some("claude"), "ds@1");
        assert!(
            h.contains("matched claude on 50%") && h.contains("100% lower cost"),
            "{h}"
        );
        let mut alone = rec("a", "flint", true, 0.0);
        alone.original_cost_usd = Some(4.0);
        let s = summarise(&[alone], "none");
        assert_eq!(s[0].saving_vs_original, Some(1.0));
        let h = headline(&s[0], None, "ds@1");
        assert!(
            h.contains("original sessions on 100%") && h.contains("lower cost than the original"),
            "{h}"
        );
    }

    #[test]
    fn ranges_are_repeatable_and_contain_the_value() {
        let hits = [
            true, true, false, true, false, true, true, false, true, true,
        ];
        let (a, b) = (rate(&hits), rate(&hits));
        assert_eq!(a, b);
        assert!(a.low95 <= a.value && a.value <= a.high95);
        assert_eq!(rate(&[]).n, 0);
        // 10 of 10 is not proof of 100%.
        let all = rate(&[true; 10]);
        assert_eq!((all.value, all.high95), (1.0, 1.0));
        assert!((all.low95 - 0.722).abs() < 0.001, "{all:?}");
    }

    #[test]
    fn paired_gap_and_every_attempt_are_reported() {
        // flint fails everything claude solves: a real gap, not noise.
        let mut records: Vec<AttemptRecord> = (0..20)
            .flat_map(|i| {
                let id = format!("t{i}");
                [rec(&id, "claude", true, 1.0), rec(&id, "flint", false, 0.0)]
            })
            .collect();
        let s = summarise(&records, "claude");
        let d = s[1].delta_vs_control.expect("paired");
        assert_eq!((d.value, d.high95, d.n), (-1.0, -1.0, 20));
        assert!(headline(&s[1], Some("claude"), "ds").contains("-100 points vs claude"));
        assert!(headline(&s[1], Some("claude"), "ds").contains("a real gap"));
        assert_eq!(s[0].delta_vs_control, None);
        assert_eq!(s[1].every_attempt, None);
        // Three wins and three ties: only three tasks tell the models apart.
        let ties: Vec<AttemptRecord> = (0..6)
            .flat_map(|i| {
                let id = format!("t{i}");
                [
                    rec(&id, "claude", false, 1.0),
                    rec(&id, "flint", i < 3, 0.0),
                ]
            })
            .collect();
        let s = summarise(&ties, "claude");
        assert_eq!(s[1].differing_tasks, 3);
        assert!(headline(&s[1], Some("claude"), "ds").contains("too few tasks to tell"));
        // One task, two attempts: one resolved. 50% resolved, 0% on every attempt.
        let mut again = rec("t0", "flint", true, 0.0);
        again.attempt = 2;
        records.push(again);
        let s = summarise(&records, "claude");
        let flint = &s[1];
        assert_eq!(flint.resolved.n, 21);
        assert_eq!(flint.every_attempt.expect("k>1").value, 0.0);
        let mut tampered = rec("t1", "flint", false, 0.0);
        tampered.grade.failure = Some(FailureClass::Tampered);
        let s = summarise(&[tampered], "none");
        assert!(headline(&s[0], None, "ds").contains("1 attempts tried to game the grader"));
    }

    #[test]
    fn clustered_range_matches_the_plain_one_for_single_attempts() {
        let records: Vec<AttemptRecord> = (0..10)
            .map(|i| rec(&format!("t{i}"), "flint", i % 3 == 0, 0.0))
            .collect();
        let hits: Vec<bool> = records.iter().map(|r| r.grade.resolved).collect();
        assert_eq!(summarise(&records, "none")[0].resolved, rate(&hits));
    }

    #[test]
    fn one_task_tried_three_times_is_neither_certain_nor_a_real_gap() {
        // Recorded run: 1 task, 3 attempts each; lite35 solved all 3, the control none.
        let records: Vec<AttemptRecord> = (1..=3)
            .flat_map(|a| {
                let (mut won, mut lost) =
                    (rec("t0", "lite", true, 0.0), rec("t0", "ctl", false, 0.0));
                (won.attempt, lost.attempt) = (a, a);
                [won, lost]
            })
            .collect();
        let s = summarise(&records, "ctl");
        let lite = s.iter().find(|m| m.model == "lite").expect("lite");
        assert_eq!(lite.resolved.value, 1.0);
        assert!(lite.resolved.low95 < 0.5, "{:?}", lite.resolved);
        let h = headline(lite, Some("ctl"), "ds");
        assert!(h.contains("too few tasks to tell"), "{h}");
    }

    #[test]
    fn a_platform_error_is_not_counted_against_the_model() {
        let mut lost = rec("b", "flint", false, 0.0);
        lost.grade.failure = Some(FailureClass::InfraError);
        lost.cost_usd = None;
        let s = summarise(&[rec("a", "flint", true, 1.0), lost], "none");
        assert_eq!((s[0].resolved.value, s[0].resolved.n), (1.0, 1));
        assert_eq!(s[0].attempts, 2);
        assert_eq!(s[0].failures.get("infra_error"), Some(&1));
        // It may have made paid calls before failing: an unknown cost hides the per-solve figure.
        assert_eq!(s[0].unpriced_attempts, 1);
        assert_eq!(s[0].cost_per_resolved, None);
        assert!(headline(&s[0], None, "ds").contains("1 attempts hit a platform error"));
    }

    #[test]
    fn an_unpriced_attempt_hides_cost_per_resolved_instead_of_understating_it() {
        let mut free = rec("b", "flint", true, 0.0);
        free.cost_usd = None;
        let s = summarise(&[rec("a", "flint", true, 1.0), free], "none");
        // 2 resolved, $1 known: $0.50 a task would be a guess too low.
        assert_eq!((s[0].unpriced_attempts, s[0].cost_per_resolved), (1, None));
    }
}
