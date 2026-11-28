//! Statistics for run reports: ranges that stay honest with few tasks, paired comparisons
//! against the control, and the switch decision. Pure functions; no I/O and no clock.

use serde::{Deserialize, Serialize};

/// A rate with its 95% range.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rate {
    pub value: f64,
    pub low95: f64,
    pub high95: f64,
    pub n: u32,
}

/// A 95% range.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Interval {
    pub low95: f64,
    pub high95: f64,
}

/// Two-sided 95% normal quantile.
pub const Z_95: f64 = 1.959964;

/// The Wilson score 95% range for `successes` out of `n`, clamped to [0, 1]. Both are `f64` so
/// an effective sample size can be passed. `n <= 0` gives the whole range.
pub fn wilson(successes: f64, n: f64) -> Interval {
    if n <= 0.0 {
        return Interval {
            low95: 0.0,
            high95: 1.0,
        };
    }
    let p = successes / n;
    let z2 = Z_95 * Z_95;
    let scale = 1.0 + z2 / n;
    let centre = (p + z2 / (2.0 * n)) / scale;
    let half = Z_95 / scale * (p * (1.0 - p) / n + z2 / (4.0 * n * n)).sqrt();
    Interval {
        low95: (centre - half).clamp(0.0, 1.0),
        high95: (centre + half).clamp(0.0, 1.0),
    }
}

/// One model's attempts on one task.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TaskTally {
    pub resolved: u32,
    pub attempts: u32,
}

/// The mean per-task success, `n` = tasks, with a Wilson range at an effective sample size that
/// identical retries cannot raise above the number of tasks.
pub fn clustered_rate(tasks: &[TaskTally]) -> Rate {
    let successes = per_task_success(tasks);
    if successes.is_empty() {
        return Rate {
            value: 0.0,
            low95: 0.0,
            high95: 1.0,
            n: 0,
        };
    }
    let value = mean(&successes);
    let attempts: u32 = tasks.iter().map(|t| t.attempts).sum();
    let n_eff = effective_sample_size(&successes, value, f64::from(attempts));
    let range = wilson(value * n_eff, n_eff);
    Rate {
        value,
        low95: range.low95,
        high95: range.high95,
        n: successes.len() as u32,
    }
}

fn per_task_success(tasks: &[TaskTally]) -> Vec<f64> {
    tasks
        .iter()
        .filter(|t| t.attempts > 0)
        .map(|t| f64::from(t.resolved) / f64::from(t.attempts))
        .collect()
}

/// Tasks when the rate is 0 or 1 or there is one task; otherwise the design-effect sample size,
/// kept between the number of tasks and the number of attempts.
fn effective_sample_size(successes: &[f64], value: f64, attempts: f64) -> f64 {
    let tasks = successes.len() as f64;
    if successes.len() < 2 || value == 0.0 || value == 1.0 {
        return tasks;
    }
    let variance = sample_variance(successes);
    if variance == 0.0 {
        return attempts;
    }
    (value * (1.0 - value) / (variance / tasks)).clamp(tasks, attempts.max(tasks))
}

/// One task both models ran: each model's per-task success, and its first attempt's outcome when
/// it has one.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PairedTask {
    pub candidate: f64,
    pub control: f64,
    pub candidate_first: Option<bool>,
    pub control_first: Option<bool>,
}

/// The candidate minus the control over shared tasks, with a normal 95% range, and the
/// first-attempt disagreements with their exact McNemar p-value.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PairedComparison {
    pub tasks: u32,
    pub mean_diff: f64,
    pub sd_diff: f64,
    pub low95: f64,
    pub high95: f64,
    pub both: u32,
    pub candidate_only: u32,
    pub control_only: u32,
    pub neither: u32,
    pub mcnemar_p: f64,
}

/// Compares the candidate with the control task by task. A normal interval, not a bootstrap:
/// with few disagreeing tasks a bootstrap's percentiles jump in whole-task steps.
pub fn paired(tasks: &[PairedTask]) -> PairedComparison {
    let diffs: Vec<f64> = tasks.iter().map(|t| t.candidate - t.control).collect();
    let mean_diff = mean(&diffs);
    let sd_diff = sample_variance(&diffs).sqrt();
    let half = if diffs.is_empty() {
        0.0
    } else {
        Z_95 * sd_diff / (diffs.len() as f64).sqrt()
    };
    let mut comparison = PairedComparison {
        tasks: diffs.len() as u32,
        mean_diff,
        sd_diff,
        low95: mean_diff - half,
        high95: mean_diff + half,
        both: 0,
        candidate_only: 0,
        control_only: 0,
        neither: 0,
        mcnemar_p: 1.0,
    };
    for task in tasks {
        match (task.candidate_first, task.control_first) {
            (Some(true), Some(true)) => comparison.both += 1,
            (Some(true), Some(false)) => comparison.candidate_only += 1,
            (Some(false), Some(true)) => comparison.control_only += 1,
            (Some(false), Some(false)) => comparison.neither += 1,
            _ => {}
        }
    }
    comparison.mcnemar_p = mcnemar_exact(comparison.candidate_only, comparison.control_only);
    comparison
}

/// Exact two-sided McNemar p-value: `min(1, 2·P(X ≤ min(b, c)))`, `X ~ Binomial(b + c, ½)`.
/// Summed in log space so counts in the hundreds neither overflow nor underflow.
pub fn mcnemar_exact(candidate_only: u32, control_only: u32) -> f64 {
    let trials = candidate_only + control_only;
    if trials == 0 {
        return 1.0;
    }
    let smaller = candidate_only.min(control_only);
    let m = f64::from(trials);
    let mut log_choose = 0.0;
    let mut tail = 0.0;
    for i in 0..=smaller {
        if i > 0 {
            log_choose += (m - f64::from(i) + 1.0).ln() - f64::from(i).ln();
        }
        tail += (log_choose - m * std::f64::consts::LN_2).exp();
    }
    (2.0 * tail).min(1.0)
}

/// One-sided 95% normal quantile.
pub const Z_ONE_SIDED_95: f64 = 1.644854;
/// Normal quantile for 80% power.
pub const Z_POWER_80: f64 = 0.841621;
/// The chance of a wrong SWITCH or KEEP the task floors allow.
pub const ERROR_LEVEL: f64 = 0.05;

/// What to do about a candidate model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwitchVerdict {
    Switch,
    Keep,
    Inconclusive,
}

/// A non-inferiority verdict on the paired difference, with its one-sided 95% bounds.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SwitchDecision {
    pub verdict: SwitchVerdict,
    pub margin: f64,
    pub lower_bound: f64,
    pub upper_bound: f64,
    pub tasks: u32,
    pub tasks_needed: u32,
}

/// Tasks a one-sided 5% test with 80% power needs to show the difference is above `−margin`.
pub fn tasks_for_non_inferiority(sd_diff: f64, margin: f64) -> u32 {
    (((Z_ONE_SIDED_95 + Z_POWER_80) * sd_diff / margin).powi(2)).ceil() as u32
}

/// SWITCH when the candidate is at most `margin` worse with 95% confidence, KEEP when it is
/// surely more than `margin` worse, otherwise INCONCLUSIVE. Both verdicts need a minimum number
/// of tasks: agreement on a few tasks proves little.
pub fn switch_decision(paired: &PairedComparison, margin: f64) -> SwitchDecision {
    let n = paired.tasks;
    let half = if n == 0 {
        0.0
    } else {
        Z_ONE_SIDED_95 * paired.sd_diff / f64::from(n).sqrt()
    };
    let lower_bound = paired.mean_diff - half;
    let upper_bound = paired.mean_diff + half;
    let n_switch = tasks_to_rule_out(1.0 - margin);
    let n_keep = tasks_to_rule_out((1.0 + margin) / 2.0);
    let verdict = if n >= n_switch && lower_bound > -margin {
        SwitchVerdict::Switch
    } else if n >= n_keep && upper_bound < -margin {
        SwitchVerdict::Keep
    } else {
        SwitchVerdict::Inconclusive
    };
    SwitchDecision {
        verdict,
        margin,
        lower_bound,
        upper_bound,
        tasks: n,
        tasks_needed: n_switch.max(tasks_for_non_inferiority(paired.sd_diff, margin)),
    }
}

/// The fewest straight outcomes, each with chance `p`, whose joint chance is at most 5%.
fn tasks_to_rule_out(p: f64) -> u32 {
    (ERROR_LEVEL.ln() / p.ln()).ceil() as u32
}

/// Tasks needed to know a rate near `p` within `±margin` at 95%.
pub fn tasks_for_rate(p: f64, margin: f64) -> u32 {
    (Z_95 * Z_95 * p * (1.0 - p) / (margin * margin)).ceil() as u32
}

/// How much of a rate's uncertainty comes from which tasks are in the dataset (between tasks)
/// and how much from run-to-run noise on the same task (within tasks).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct VarianceSplit {
    pub tasks: u32,
    pub between_task: f64,
    pub within_task: f64,
    pub task_share: f64,
    pub noise_share: f64,
}

/// The split over tasks with at least two attempts; `None` with fewer than two such tasks or
/// when there is no variance at all.
pub fn variance_split(tasks: &[TaskTally]) -> Option<VarianceSplit> {
    let retried: Vec<&TaskTally> = tasks.iter().filter(|t| t.attempts >= 2).collect();
    if retried.len() < 2 {
        return None;
    }
    let attempts: Vec<f64> = retried.iter().map(|t| f64::from(t.attempts)).collect();
    let successes: Vec<f64> = retried
        .iter()
        .map(|t| f64::from(t.resolved) / f64::from(t.attempts))
        .collect();
    let within_terms: Vec<f64> = successes
        .iter()
        .zip(&attempts)
        .map(|(s, k)| s * (1.0 - s) * k / (k - 1.0))
        .collect();
    let within_task = mean(&within_terms);
    let noise_of_means: Vec<f64> = within_terms
        .iter()
        .zip(&attempts)
        .map(|(w, k)| w / k)
        .collect();
    let between_task = (sample_variance(&successes) - mean(&noise_of_means)).max(0.0);
    let total = between_task + within_task / mean(&attempts);
    if total == 0.0 {
        return None;
    }
    let task_share = between_task / total;
    Some(VarianceSplit {
        tasks: retried.len() as u32,
        between_task,
        within_task,
        task_share,
        noise_share: 1.0 - task_share,
    })
}

/// Bootstrap rounds for the 95% ranges.
pub const BOOTSTRAP_ROUNDS: u32 = 1000;
/// Fixed seed, so the same records always give the same report.
pub const BOOTSTRAP_SEED: u64 = 0x5eed_2026;

/// The 95% range of `Σnumerator ÷ Σdenominator`, one `(numerator, denominator)` pair per task,
/// from a seeded bootstrap over whole tasks. `None` below two tasks or when the upper end is not
/// finite (for example every denominator is 0).
pub fn ratio_of_sums_range(pairs: &[(f64, f64)]) -> Option<Interval> {
    if pairs.len() < 2 {
        return None;
    }
    let mut rng = SplitMix64(BOOTSTRAP_SEED);
    let mut samples: Vec<f64> = (0..BOOTSTRAP_ROUNDS)
        .map(|_| {
            let (num, den) = (0..pairs.len()).fold((0.0, 0.0), |(num, den), _| {
                let (n, d) = pairs[rng.below(pairs.len())];
                (num + n, den + d)
            });
            num / den
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
    let range = Interval {
        low95: at(0.025),
        high95: at(0.975),
    };
    range.high95.is_finite().then_some(range)
}

/// A tiny seeded generator, so reports need no `rand` crate and are repeatable.
pub(crate) struct SplitMix64(pub(crate) u64);

impl SplitMix64 {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn mean(values: &[f64]) -> f64 {
    if values.is_empty() {
        return 0.0;
    }
    values.iter().sum::<f64>() / values.len() as f64
}

/// Sample variance (divisor n − 1); 0 below two values.
fn sample_variance(values: &[f64]) -> f64 {
    if values.len() < 2 {
        return 0.0;
    }
    let m = mean(values);
    values.iter().map(|v| (v - m).powi(2)).sum::<f64>() / (values.len() - 1) as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-3
    }

    #[test]
    fn wilson_known_answers() {
        let all = wilson(10.0, 10.0);
        assert!(
            close(all.low95, 0.7225) && close(all.high95, 1.0),
            "{all:?}"
        );
        let some = wilson(12.0, 20.0);
        assert!(
            close(some.low95, 0.3866) && close(some.high95, 0.7812),
            "{some:?}"
        );
        let none = wilson(0.0, 10.0);
        assert!(
            close(none.low95, 0.0) && close(none.high95, 0.2775),
            "{none:?}"
        );
        assert_eq!(
            wilson(0.0, 0.0),
            Interval {
                low95: 0.0,
                high95: 1.0
            }
        );
    }

    fn tallies(outcomes: &[(u32, u32)]) -> Vec<TaskTally> {
        outcomes
            .iter()
            .map(|&(resolved, attempts)| TaskTally { resolved, attempts })
            .collect()
    }

    fn twenty_tasks(attempts: u32) -> Vec<TaskTally> {
        (0..20)
            .map(|i| TaskTally {
                resolved: if i < 12 { attempts } else { 0 },
                attempts,
            })
            .collect()
    }

    #[test]
    fn clustered_rate_equals_wilson_with_one_attempt() {
        let rate = clustered_rate(&twenty_tasks(1));
        assert!(close(rate.value, 0.6) && rate.n == 20, "{rate:?}");
        assert!(
            close(rate.low95, 0.3866) && close(rate.high95, 0.7812),
            "{rate:?}"
        );
        let plain = wilson(12.0, 20.0);
        assert!(close(rate.low95, plain.low95) && close(rate.high95, plain.high95));
    }

    #[test]
    fn repeating_identical_attempts_does_not_narrow() {
        assert_eq!(
            clustered_rate(&twenty_tasks(3)),
            clustered_rate(&twenty_tasks(1))
        );
        let all_solved = clustered_rate(&tallies(&[(3, 3); 10]));
        assert!(close(all_solved.low95, 0.7225), "{all_solved:?}");
    }

    #[test]
    fn retries_widen_effective_n() {
        let rate = clustered_rate(&tallies(&[(2, 2), (0, 2), (1, 2), (1, 2)]));
        assert!(close(rate.value, 0.5) && rate.n == 4, "{rate:?}");
        assert!(
            close(rate.low95, 0.1876) && close(rate.high95, 0.8124),
            "{rate:?}"
        );
    }

    /// One-attempt tasks: `both` solved by both, `candidate_only`, `control_only`, `neither`.
    pub(super) fn one_attempt_pairs(
        both: usize,
        candidate_only: usize,
        control_only: usize,
        neither: usize,
    ) -> Vec<PairedTask> {
        let task = |candidate: bool, control: bool| PairedTask {
            candidate: f64::from(u8::from(candidate)),
            control: f64::from(u8::from(control)),
            candidate_first: Some(candidate),
            control_first: Some(control),
        };
        std::iter::repeat_n(task(true, true), both)
            .chain(std::iter::repeat_n(task(true, false), candidate_only))
            .chain(std::iter::repeat_n(task(false, true), control_only))
            .chain(std::iter::repeat_n(task(false, false), neither))
            .collect()
    }

    #[test]
    fn paired_known_answer() {
        let p = paired(&one_attempt_pairs(10, 0, 2, 8));
        assert_eq!(p.tasks, 20);
        assert!(
            close(p.mean_diff, -0.10) && close(p.sd_diff, 0.3078),
            "{p:?}"
        );
        assert!(close(p.low95, -0.2349) && close(p.high95, 0.0349), "{p:?}");
        assert_eq!(
            (p.both, p.candidate_only, p.control_only, p.neither),
            (10, 0, 2, 8)
        );
        assert!(close(p.mcnemar_p, 0.5), "{p:?}");
    }

    #[test]
    fn paired_of_nothing_is_zero() {
        let p = paired(&[]);
        assert_eq!((p.tasks, p.mean_diff, p.sd_diff), (0, 0.0, 0.0));
        assert_eq!(p.mcnemar_p, 1.0);
    }

    #[test]
    fn mcnemar_known_answers() {
        assert!((mcnemar_exact(0, 2) - 0.5).abs() < 1e-12);
        assert!((mcnemar_exact(1, 9) - 0.021484375).abs() < 1e-12);
        assert_eq!(mcnemar_exact(0, 0), 1.0);
        assert_eq!(mcnemar_exact(3, 3), 1.0);
        let large = mcnemar_exact(300, 400);
        assert!(large.is_finite() && large > 0.0 && large < 0.01, "{large}");
    }

    #[test]
    fn ratio_range_is_repeatable_and_contains_the_value() {
        let pairs = [(1.0, 1.0), (2.0, 1.0), (0.5, 1.0), (4.0, 2.0), (1.5, 1.0)];
        let first = ratio_of_sums_range(&pairs).expect("five tasks give a range");
        let second = ratio_of_sums_range(&pairs).expect("five tasks give a range");
        assert_eq!(first, second);
        assert!(
            first.low95 <= 9.0 / 6.0 && 9.0 / 6.0 <= first.high95,
            "{first:?}"
        );
        assert!(first.low95 < first.high95, "{first:?}");
        assert_eq!(ratio_of_sums_range(&[(1.0, 1.0)]), None);
        assert_eq!(
            ratio_of_sums_range(&[(1.0, 0.0), (2.0, 0.0), (3.0, 0.0)]),
            None
        );
    }

    #[test]
    fn tasks_for_non_inferiority_known_answer() {
        assert_eq!(tasks_for_non_inferiority(0.3078, 0.10), 59);
        assert_eq!(tasks_for_non_inferiority(0.0, 0.10), 0);
    }

    fn decide(
        both: usize,
        candidate_only: usize,
        control_only: usize,
        neither: usize,
    ) -> SwitchDecision {
        switch_decision(
            &paired(&one_attempt_pairs(
                both,
                candidate_only,
                control_only,
                neither,
            )),
            0.10,
        )
    }

    #[test]
    fn switch_decisions() {
        let example = decide(10, 0, 2, 8);
        assert_eq!(example.verdict, SwitchVerdict::Inconclusive);
        assert!(
            close(example.lower_bound, -0.2132) && close(example.upper_bound, 0.0132),
            "{example:?}"
        );
        assert_eq!((example.tasks, example.tasks_needed), (20, 59));

        let good = decide(30, 2, 1, 7);
        assert_eq!(good.verdict, SwitchVerdict::Switch);
        assert!(close(good.lower_bound, -0.0468), "{good:?}");

        let bad = decide(11, 0, 9, 0);
        assert_eq!(bad.verdict, SwitchVerdict::Keep);
        assert!(close(bad.upper_bound, -0.2623), "{bad:?}");

        let few = decide(5, 0, 0, 0);
        assert_eq!(few.verdict, SwitchVerdict::Inconclusive);
        assert_eq!(few.tasks_needed, 29);

        assert_eq!(decide(28, 0, 0, 0).verdict, SwitchVerdict::Inconclusive);
        assert_eq!(decide(29, 0, 0, 0).verdict, SwitchVerdict::Switch);
        assert_eq!(decide(0, 0, 5, 0).verdict, SwitchVerdict::Inconclusive);
        assert_eq!(decide(0, 0, 6, 0).verdict, SwitchVerdict::Keep);
    }

    #[test]
    fn sample_sizes() {
        assert_eq!(tasks_for_rate(0.6, 0.10), 93);
        assert_eq!(tasks_for_rate(0.5, 0.10), 97);
        assert_eq!(tasks_for_rate(0.0, 0.10), 0);
    }

    #[test]
    fn variance_split_known_answer() {
        let split = variance_split(&tallies(&[(2, 2), (0, 2), (1, 2), (1, 2)]))
            .expect("retried tasks give a split");
        assert_eq!(split.tasks, 4);
        assert!(
            close(split.within_task, 0.25) && close(split.between_task, 0.0417),
            "{split:?}"
        );
        assert!(
            close(split.task_share, 0.25) && close(split.noise_share, 0.75),
            "{split:?}"
        );
        assert_eq!(
            variance_split(&tallies(&[(1, 1), (0, 1), (1, 1), (0, 1)])),
            None
        );
        assert_eq!(variance_split(&tallies(&[(2, 2); 4])), None);
    }

    #[test]
    fn clustered_rate_of_nothing_is_empty() {
        assert_eq!(
            clustered_rate(&[]),
            Rate {
                value: 0.0,
                low95: 0.0,
                high95: 1.0,
                n: 0
            }
        );
    }
}
