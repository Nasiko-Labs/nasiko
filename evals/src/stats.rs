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
