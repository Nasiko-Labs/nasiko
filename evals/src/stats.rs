//! The statistics the run report needs: a 95% range for a share, an exact binomial tail, and a
//! median.

/// z for a two-sided 95% range: the 97.5th percentile of the standard normal distribution.
pub const Z95: f64 = 1.959_963_984_540_054;

/// The 95% Wilson score interval for `hits` successes in `n` trials, as `(low, high)`.
///
/// Unlike a bootstrap or the plain ±1.96·√(p(1−p)/n) range, it does not shrink to zero width
/// when every trial succeeded or every trial failed: 10 of 10 gives about 72% to 100%, not
/// 100% to 100%. `n = 0` gives `(0.0, 0.0)`: nothing was measured.
pub fn wilson95(hits: u32, n: u32) -> (f64, f64) {
    if n == 0 {
        return (0.0, 0.0);
    }
    let trials = f64::from(n);
    let share = f64::from(hits.min(n)) / trials;
    let z2 = Z95 * Z95;
    let shrink = 1.0 + z2 / trials;
    let centre = (share + z2 / (2.0 * trials)) / shrink;
    let half_width =
        Z95 * (share * (1.0 - share) / trials + z2 / (4.0 * trials * trials)).sqrt() / shrink;
    // At 0 of n and n of n the formula gives exactly 0 and 1; rounding must not move them.
    let low = if hits == 0 {
        0.0
    } else {
        (centre - half_width).max(0.0)
    };
    let high = if hits >= n {
        1.0
    } else {
        (centre + half_width).min(1.0)
    };
    (low, high)
}

/// The exact chance that `n` independent trials, each a hit with chance `p`, give at most
/// `hits` hits: the sum of C(n,i)·pⁱ·(1−p)ⁿ⁻ⁱ for i from 0 to `hits`. A negative `hits` gives 0;
/// `hits ≥ n` gives 1.
///
/// Worked by hand: at most 0 hits of 26 at 0.1 is 0.9²⁶ = 0.0646; of 36 it is 0.9³⁶ = 0.0225.
pub fn binomial_at_most(hits: i64, n: u32, p: f64) -> f64 {
    if hits < 0 {
        return 0.0;
    }
    if hits >= i64::from(n) || p <= 0.0 {
        return 1.0;
    }
    if p >= 1.0 {
        return 0.0;
    }
    // Each term C(n,i)·pⁱ·(1−p)ⁿ⁻ⁱ is built from the one before, in logarithms, so a large n
    // neither overflows the binomial nor underflows the powers.
    let (log_hit, log_miss) = (p.ln(), (1.0 - p).ln());
    let mut log_term = f64::from(n) * log_miss;
    let mut tail = log_term.exp();
    for i in 0..hits as u32 {
        log_term += f64::from(n - i).ln() - f64::from(i + 1).ln() + log_hit - log_miss;
        tail += log_term.exp();
    }
    tail.min(1.0)
}

/// The middle value (the mean of the two middle values for an even count); `None` when empty.
pub fn median(values: &[f64]) -> Option<f64> {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let mid = sorted.len() / 2;
    match sorted.len() {
        0 => None,
        len if len % 2 == 1 => Some(sorted[mid]),
        _ => Some((sorted[mid - 1] + sorted[mid]) / 2.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Wilson bound is a share `p` for which the observed share sits exactly 1.96 standard
    /// errors away, the standard error taken at `p` itself. Zero when `p` is such a bound.
    fn distance_from_a_wilson_bound(bound: f64, hits: u32, n: u32) -> f64 {
        let observed = f64::from(hits) / f64::from(n);
        let standard_error = (bound * (1.0 - bound) / f64::from(n)).sqrt();
        ((observed - bound).abs() - Z95 * standard_error).abs()
    }

    #[test]
    fn bounds_solve_the_wilson_equation() {
        for (hits, n) in [(10, 10), (0, 10), (5, 10), (1, 3), (7, 25), (99, 100)] {
            let (low, high) = wilson95(hits, n);
            assert!(
                distance_from_a_wilson_bound(low, hits, n) < 1e-12,
                "low of {hits}/{n}"
            );
            assert!(
                distance_from_a_wilson_bound(high, hits, n) < 1e-12,
                "high of {hits}/{n}"
            );
            let observed = f64::from(hits) / f64::from(n);
            assert!(low <= observed && observed <= high, "{hits}/{n}");
        }
    }

    #[test]
    fn all_passed_and_all_failed_keep_a_real_width() {
        let (low, high) = wilson95(10, 10);
        assert!((low - 0.722).abs() < 5e-4, "{low}");
        assert_eq!(high, 1.0);
        let (low, high) = wilson95(0, 10);
        assert_eq!(low, 0.0);
        assert!((high - 0.278).abs() < 5e-4, "{high}");
        let (low, high) = wilson95(5, 10);
        assert!((low - 0.237).abs() < 5e-4, "{low}");
        assert!((high - 0.763).abs() < 5e-4, "{high}");
        assert!(
            (low + high - 1.0).abs() < 1e-12,
            "5 of 10 is symmetric around one half"
        );
    }

    #[test]
    fn nothing_measured_gives_zeros_and_more_trials_narrow_the_range() {
        assert_eq!(wilson95(0, 0), (0.0, 0.0));
        let width = |hits, n| {
            let (low, high) = wilson95(hits, n);
            high - low
        };
        assert!(width(50, 100) < width(5, 10));
        assert!(width(100, 100) < width(10, 10));
    }

    #[test]
    fn the_binomial_tail_matches_values_worked_by_hand() {
        let close = |got: f64, expected: f64| assert!((got - expected).abs() < 1e-12, "{got}");
        close(binomial_at_most(0, 26, 0.1), 0.9_f64.powi(26));
        close(binomial_at_most(0, 36, 0.1), 0.9_f64.powi(36));
        // At most 1 of 60: 0.9⁶⁰ + 60 · 0.1 · 0.9⁵⁹.
        close(
            binomial_at_most(1, 60, 0.1),
            0.9_f64.powi(60) + 6.0 * 0.9_f64.powi(59),
        );
        close(binomial_at_most(2, 4, 0.5), 11.0 / 16.0);
        assert_eq!(binomial_at_most(-1, 10, 0.1), 0.0);
        assert_eq!(binomial_at_most(10, 10, 0.1), 1.0);
        assert_eq!(binomial_at_most(3, 10, 0.0), 1.0);
        assert_eq!(binomial_at_most(3, 10, 1.0), 0.0);
    }

    #[test]
    fn median_of_odd_even_and_empty() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }
}
