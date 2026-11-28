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
    /// Attempts a provider rate limit stopped. Left out of every rate and cost above: they say
    /// nothing about the model.
    #[serde(default)]
    pub not_run: u32,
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
    let (stopped, records): (Vec<AttemptRecord>, Vec<AttemptRecord>) = records
        .iter()
        .cloned()
        .partition(|r| r.grade.failure == Some(FailureClass::ProviderLimit));
    let records = records.as_slice();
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
        .map(|m| ModelSummary {
            not_run: stopped.iter().filter(|r| &r.model == m).count() as u32,
            ..summarise_model(records, m, m == control, &control_wins, &control_cost)
        })
        .collect()
}

fn first_attempts<'a>(records: &'a [AttemptRecord], model: &str) -> Vec<&'a AttemptRecord> {
    records
        .iter()
        .filter(|r| r.model == model && r.attempt == 1)
        .collect()
}

fn summarise_model(
    records: &[AttemptRecord],
    model: &str,
    is_control: bool,
    control_wins: &BTreeMap<&str, bool>,
    control_cost: &BTreeMap<&str, f64>,
) -> ModelSummary {
    let mine: Vec<&AttemptRecord> = records.iter().filter(|r| r.model == model).collect();
    let hits: Vec<bool> = mine.iter().map(|r| r.grade.resolved).collect();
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
    for f in mine.iter().filter_map(|r| r.grade.failure) {
        *failures.entry(failure_name(f).to_string()).or_insert(0) += 1;
    }
    let cost_usd: f64 = mine.iter().filter_map(|r| r.cost_usd).sum();
    let resolved = hits.iter().filter(|h| **h).count();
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
        attempts: mine.len() as u32,
        resolved: rate(&hits),
        match_rate: (!is_control && !matched.is_empty()).then(|| rate(&matched)),
        cost_usd,
        cost_per_resolved: (resolved > 0).then(|| cost_usd / resolved as f64),
        saving_vs_control: (!is_control && control_on_shared > 0.0)
            .then(|| 1.0 - mine_on_shared / control_on_shared),
        saving_vs_original: (orig > 0.0).then(|| 1.0 - mine_vs_orig / orig),
        by_level: by_level.iter().map(|(k, v)| (k.clone(), rate(v))).collect(),
        failures,
        unpriced_attempts: mine.iter().filter(|r| r.cost_usd.is_none()).count() as u32,
        not_run: 0,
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
        FailureClass::ProviderLimit => "provider_limit",
    }
}

/// The share of `true`s, with a bootstrap 95% range.
pub fn rate(hits: &[bool]) -> Rate {
    let n = hits.len();
    if n == 0 {
        return Rate {
            value: 0.0,
            low95: 0.0,
            high95: 0.0,
            n: 0,
        };
    }
    let value = hits.iter().filter(|h| **h).count() as f64 / n as f64;
    let mut rng = SplitMix64(BOOTSTRAP_SEED);
    let mut samples: Vec<f64> = (0..BOOTSTRAP_ROUNDS)
        .map(|_| {
            let wins = (0..n).filter(|_| hits[rng.below(n)]).count();
            wins as f64 / n as f64
        })
        .collect();
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize];
    Rate {
        value,
        low95: at(0.025),
        high95: at(0.975),
        n: n as u32,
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
    format!(
        "{} {matched}{cost}, on {dataset} ({} attempts).",
        m.model, m.attempts
    )
}

/// One run model that is a reasoning-effort setting of an underlying model.
#[derive(Debug, Clone, PartialEq)]
pub struct EffortArm {
    /// The run model's name, as in [`ModelSummary::model`].
    pub run_model: String,
    /// The underlying model, the same for every effort of it.
    pub model: String,
    pub effort: String,
}

/// Efforts from least to most thinking; an unknown one sorts last.
const EFFORT_ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

fn effort_rank(effort: &str) -> usize {
    EFFORT_ORDER
        .iter()
        .position(|e| *e == effort)
        .unwrap_or(EFFORT_ORDER.len())
}

/// "gpt-oss-120b at low effort resolved 7 of 10 tasks, against 8 of 10 at high effort, at 62%
/// lower cost per task." One line per underlying model run at two or more efforts: its lowest
/// effort against its highest, the decision "is the cheaper setting good enough?".
pub fn effort_headlines(summary: &[ModelSummary], arms: &[EffortArm]) -> Vec<String> {
    let mut by_model: BTreeMap<&str, Vec<&EffortArm>> = BTreeMap::new();
    for arm in arms {
        by_model.entry(arm.model.as_str()).or_default().push(arm);
    }
    let find = |arm: &EffortArm| summary.iter().find(|m| m.model == arm.run_model);
    by_model
        .into_iter()
        .filter_map(|(model, mut efforts)| {
            efforts.sort_by_key(|a| effort_rank(&a.effort));
            let (low, high) = (efforts.first()?, efforts.last()?);
            if effort_rank(&low.effort) == effort_rank(&high.effort) {
                return None;
            }
            Some(effort_line(
                model,
                (find(low)?, &low.effort),
                (find(high)?, &high.effort),
            ))
        })
        .collect()
}

fn effort_line(model: &str, low: (&ModelSummary, &str), high: (&ModelSummary, &str)) -> String {
    let solved = |m: &ModelSummary| (m.resolved.value * m.resolved.n as f64).round() as u32;
    let per_task = |m: &ModelSummary| (m.attempts > 0).then(|| m.cost_usd / m.attempts as f64);
    let (l, h) = (low.0, high.0);
    let cost = match (per_task(l), per_task(h)) {
        (Some(lc), Some(hc)) if hc > 0.0 => {
            let saving = 1.0 - lc / hc;
            if saving >= 0.0 {
                format!(", at {:.0}% lower cost per task", saving * 100.0)
            } else {
                format!(", at {:.0}% higher cost per task", -saving * 100.0)
            }
        }
        _ => String::new(),
    };
    let not_run = l.not_run + h.not_run;
    let stopped = match not_run {
        0 => String::new(),
        1 => " 1 attempt not run: provider limit.".to_string(),
        n => format!(" {n} attempts not run: provider limit."),
    };
    format!(
        "{model} at {} effort resolved {} of {} tasks, against {} of {} at {} effort{cost}.{stopped}",
        low.1,
        solved(l),
        l.resolved.n,
        solved(h),
        h.resolved.n,
        high.1,
    )
}

/// Whether `candidate` may replace `baseline`: `Err` when its resolved rate is lower by more than
/// `max_drop` (a share, `0.10` for 10 points) beyond doubt, i.e. even the top of its 95% range is
/// below the baseline's rate minus the drop. A drop that noise could explain passes, with a
/// warning, so a small run never blocks a switch on luck alone. The message says why either way.
pub fn gate(
    baseline: &ModelSummary,
    candidate: &ModelSummary,
    max_drop: f64,
) -> Result<String, String> {
    let pct = |x: f64| format!("{:.0}%", x * 100.0);
    let (b, c) = (&baseline.resolved, &candidate.resolved);
    if c.n == 0 {
        return Err(format!(
            "{} has no graded attempts ({} not run): nothing to judge",
            candidate.model, candidate.not_run
        ));
    }
    let floor = b.value - max_drop;
    let facts = format!(
        "{} resolved {} (95% range {}–{}), {} resolved {}; allowed drop {} points",
        candidate.model,
        pct(c.value),
        pct(c.low95),
        pct(c.high95),
        baseline.model,
        pct(b.value),
        pct(max_drop).trim_end_matches('%'),
    );
    if c.high95 < floor {
        Err(format!("worse beyond noise: {facts}"))
    } else if c.value < floor {
        Ok(format!(
            "passes, but only within noise; run more tasks to be sure: {facts}"
        ))
    } else {
        Ok(format!("passes: {facts}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::Resolution;

    fn summary_with(model: &str, value: f64, low95: f64, high95: f64, n: u32) -> ModelSummary {
        let mut m = summarise(&[rec("t1", model, true, 1.0)], "").remove(0);
        m.resolved = Rate {
            value,
            low95,
            high95,
            n,
        };
        m
    }

    #[test]
    fn the_gate_fails_a_candidate_worse_beyond_noise() {
        let baseline = summary_with("oss-high", 0.9, 0.8, 1.0, 20);
        let candidate = summary_with("oss-low", 0.5, 0.3, 0.7, 20);

        let err = gate(&baseline, &candidate, 0.10).unwrap_err();

        assert!(err.starts_with("worse beyond noise"), "{err}");
    }

    #[test]
    fn the_gate_passes_a_drop_that_noise_could_explain_with_a_warning() {
        let baseline = summary_with("oss-high", 0.9, 0.6, 1.0, 5);
        let candidate = summary_with("oss-low", 0.6, 0.2, 1.0, 5);

        let ok = gate(&baseline, &candidate, 0.10).unwrap();

        assert!(ok.contains("only within noise"), "{ok}");
    }

    #[test]
    fn the_gate_passes_a_candidate_within_the_allowed_drop() {
        let baseline = summary_with("oss-high", 0.9, 0.8, 1.0, 20);
        let candidate = summary_with("oss-low", 0.85, 0.7, 0.95, 20);

        assert!(
            gate(&baseline, &candidate, 0.10)
                .unwrap()
                .starts_with("passes:")
        );
    }

    #[test]
    fn the_gate_refuses_a_candidate_with_no_graded_attempts() {
        let baseline = summary_with("oss-high", 0.9, 0.8, 1.0, 20);
        let candidate = summary_with("oss-low", 0.0, 0.0, 0.0, 0);

        assert!(gate(&baseline, &candidate, 0.10).is_err());
    }

    fn arm(run_model: &str, model: &str, effort: &str) -> EffortArm {
        EffortArm {
            run_model: run_model.into(),
            model: model.into(),
            effort: effort.into(),
        }
    }

    #[test]
    fn the_effort_headline_compares_the_lowest_effort_with_the_highest() {
        let records = vec![
            rec("t1", "oss-low", true, 1.0),
            rec("t2", "oss-low", false, 1.0),
            rec("t1", "oss-medium", true, 2.0),
            rec("t2", "oss-medium", true, 2.0),
            rec("t1", "oss-high", true, 4.0),
            rec("t2", "oss-high", true, 4.0),
        ];
        let summary = summarise(&records, "");
        let arms = [
            arm("oss-high", "gpt-oss-120b", "high"),
            arm("oss-low", "gpt-oss-120b", "low"),
            arm("oss-medium", "gpt-oss-120b", "medium"),
        ];

        assert_eq!(
            effort_headlines(&summary, &arms),
            vec![
                "gpt-oss-120b at low effort resolved 1 of 2 tasks, against 2 of 2 at high \
                 effort, at 75% lower cost per task."
                    .to_string()
            ]
        );
    }

    #[test]
    fn a_model_at_one_effort_gets_no_effort_headline() {
        let summary = summarise(&[rec("t1", "oss-low", true, 1.0)], "");

        assert!(effort_headlines(&summary, &[arm("oss-low", "gpt-oss-120b", "low")]).is_empty());
    }

    #[test]
    fn the_effort_headline_counts_attempts_not_run() {
        let mut limited = rec("t2", "oss-low", false, 0.0);
        limited.grade.failure = Some(FailureClass::ProviderLimit);
        let records = vec![
            rec("t1", "oss-low", true, 1.0),
            limited,
            rec("t1", "oss-high", true, 2.0),
            rec("t2", "oss-high", true, 2.0),
        ];
        let summary = summarise(&records, "");
        let arms = [arm("oss-low", "m", "low"), arm("oss-high", "m", "high")];

        assert_eq!(
            effort_headlines(&summary, &arms),
            vec![
                "m at low effort resolved 1 of 1 tasks, against 2 of 2 at high effort, at 50% \
                 lower cost per task. 1 attempt not run: provider limit."
                    .to_string()
            ]
        );
    }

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
            },
            usage: None,
            cost_usd: Some(cost),
            worst_price: Some(PriceQuality::Exact),
            wall_secs: 1,
            original_cost_usd: None,
        }
    }

    #[test]
    fn a_provider_limit_is_not_run_and_stays_out_of_the_rates() {
        let mut limited = rec("t2", "gpt-oss-low", false, 0.5);
        limited.grade.failure = Some(FailureClass::ProviderLimit);
        let records = vec![rec("t1", "gpt-oss-low", true, 1.0), limited];

        let summary = summarise(&records, "");

        assert_eq!(summary.len(), 1);
        assert_eq!(summary[0].not_run, 1);
        assert_eq!(summary[0].attempts, 1);
        assert_eq!(summary[0].resolved.value, 1.0);
        assert_eq!(summary[0].cost_usd, 1.0);
        assert!(summary[0].failures.is_empty());
    }

    #[test]
    fn a_model_stopped_on_every_attempt_still_gets_a_row() {
        let mut limited = rec("t1", "gpt-oss-low", false, 0.5);
        limited.grade.failure = Some(FailureClass::ProviderLimit);

        let summary = summarise(&[limited], "");

        assert_eq!(summary[0].not_run, 1);
        assert_eq!(summary[0].attempts, 0);
        assert_eq!(summary[0].resolved.n, 0);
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
    }
}
