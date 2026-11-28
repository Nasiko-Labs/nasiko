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
}
