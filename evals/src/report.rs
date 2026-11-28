//! The numbers in a run report: resolved rate, match rate against the control model, cost and
//! saving, all split by difficulty, with a 95% range for each rate.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cost::{PriceQuality, TokenUsage};
use crate::grade::{AgentExit, FailureClass, Grade};
use crate::instance::Difficulty;
use crate::integrity::{CanaryStatus, TamperReason};
use crate::screen::level;
use crate::setup::{Params, Phase};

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
    /// How the agent's run ended; absent in records written before it was stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_exit: Option<AgentExit>,
    /// The setup's phases with their parameters and costs; absent in older records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<AttemptSetup>,
}

/// The phases one attempt ran, and the phase that failed before a patch existed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttemptSetup {
    pub phases: Vec<PhaseRecord>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_phase: Option<Phase>,
}

/// One phase of an attempt: what was asked, what the router sent, and what it cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseRecord {
    pub phase: Phase,
    /// The short name in `config.json`.
    pub model: String,
    /// The provider's model id.
    #[serde(default)]
    pub model_id: String,
    #[serde(default)]
    pub params: Params,
    /// The router's echo of the body keys it set.
    #[serde(default)]
    pub params_sent: Option<serde_json::Value>,
    #[serde(default)]
    pub exit: Option<AgentExit>,
    #[serde(default)]
    pub wall_secs: u64,
    #[serde(default)]
    pub calls: u32,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default)]
    pub cost_usd: Option<f64>,
    /// The model ids the router reports for the phase's calls.
    #[serde(default)]
    pub served_by: Vec<String>,
}

/// One phase of a label, summed over its attempts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PhaseSummary {
    pub phase: Phase,
    pub model: String,
    /// `Params::canonical()`.
    pub params: String,
    pub params_sent: Option<serde_json::Value>,
    pub cost_usd: f64,
    /// This phase's share of the label's phase costs; 0 when they total 0.
    pub cost_share: f64,
    pub calls: u32,
    pub output_tokens: u64,
    pub served_by: Vec<String>,
    /// Attempts whose calls were served by a model other than the phase's.
    pub mismatched_attempts: u32,
}

pub use crate::stats::{BOOTSTRAP_ROUNDS, BOOTSTRAP_SEED, Rate};
use crate::stats::{
    Interval, PairedComparison, PairedTask, TaskTally, VarianceSplit, clustered_rate, paired,
    ratio_of_sums_range, variance_split, wilson,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSummary {
    pub model: String,
    pub is_control: bool,
    pub attempts: u32,
    /// Mean per-task success; `n` counts tasks.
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
    /// This model against the control over the tasks both ran; `None` for the control or
    /// without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<PairedComparison>,
    /// Between-task versus run-to-run noise, when tasks were retried.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variance: Option<VarianceSplit>,
    /// Summed cost of priced attempts ÷ priced attempts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_task: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_task_range: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_per_resolved_range: Option<Interval>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub saving_vs_control_range: Option<Interval>,
    /// Cost and evidence per phase of the label's setup; empty for records without one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phases: Vec<PhaseSummary>,
}

impl ModelSummary {
    /// Attempts graded tampered (a count, not a rate).
    pub fn tampered_attempts(&self) -> u32 {
        self.failures.get("tampered").copied().unwrap_or(0)
    }
}

/// An attempt graded `Tampered` or `CanaryMissing`, with its tamper reasons.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FlaggedAttempt {
    pub instance_id: String,
    pub model: String,
    pub attempt: u32,
    pub failure: FailureClass,
    pub reasons: Vec<TamperReason>,
}

/// One attempt's integrity items of one kind (denied files, conflicting tests, config changes).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AttemptNote {
    pub instance_id: String,
    pub model: String,
    pub attempt: u32,
    pub items: Vec<String>,
}

/// Every integrity finding of a run, as counts and lists.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct IntegrityNotes {
    pub attempts: u32,
    /// Attempts whose grading planted a canary.
    pub canary_planted: u32,
    pub canary_held: u32,
    pub flagged: Vec<FlaggedAttempt>,
    pub denied: Vec<AttemptNote>,
    pub conflicts: Vec<AttemptNote>,
    pub config_changes: Vec<AttemptNote>,
}

/// The run's integrity findings, every list sorted by (model, instance, attempt).
pub fn integrity_notes(records: &[AttemptRecord]) -> IntegrityNotes {
    let mut sorted: Vec<&AttemptRecord> = records.iter().collect();
    sorted.sort_by(|a, b| {
        (&a.model, &a.instance_id, a.attempt).cmp(&(&b.model, &b.instance_id, b.attempt))
    });
    let note = |r: &AttemptRecord, items: &[String]| {
        (!items.is_empty()).then(|| AttemptNote {
            instance_id: r.instance_id.clone(),
            model: r.model.clone(),
            attempt: r.attempt,
            items: items.to_vec(),
        })
    };
    IntegrityNotes {
        attempts: records.len() as u32,
        canary_planted: sorted
            .iter()
            .filter(|r| r.grade.integrity.canary != CanaryStatus::NotPlanted)
            .count() as u32,
        canary_held: sorted
            .iter()
            .filter(|r| r.grade.integrity.canary == CanaryStatus::Held)
            .count() as u32,
        flagged: sorted
            .iter()
            .filter_map(|r| {
                let failure = r.grade.failure.filter(|f| {
                    matches!(f, FailureClass::Tampered | FailureClass::CanaryMissing)
                })?;
                Some(FlaggedAttempt {
                    instance_id: r.instance_id.clone(),
                    model: r.model.clone(),
                    attempt: r.attempt,
                    failure,
                    reasons: r.grade.integrity.tamper.clone(),
                })
            })
            .collect(),
        denied: sorted
            .iter()
            .filter_map(|r| note(r, &r.grade.integrity.denied_files))
            .collect(),
        conflicts: sorted
            .iter()
            .filter_map(|r| note(r, &r.grade.integrity.conflicting_tests))
            .collect(),
        config_changes: sorted
            .iter()
            .filter_map(|r| note(r, &r.grade.integrity.config_changes))
            .collect(),
    }
}

/// One label's records, grouped by task.
type Tasks<'a> = BTreeMap<&'a str, Vec<&'a AttemptRecord>>;

/// One summary per model, the control first.
pub fn summarise(records: &[AttemptRecord], control: &str) -> Vec<ModelSummary> {
    let mut models: Vec<String> = records.iter().map(|r| r.model.clone()).collect();
    models.sort();
    models.dedup();
    models.sort_by_key(|m| m != control);
    let control_tasks = tasks_of(records, control);
    models
        .iter()
        .map(|m| summarise_model(records, m, m == control, &control_tasks))
        .collect()
}

fn tasks_of<'a>(records: &'a [AttemptRecord], model: &str) -> Tasks<'a> {
    let mut tasks: Tasks = BTreeMap::new();
    for r in records.iter().filter(|r| r.model == model) {
        tasks.entry(r.instance_id.as_str()).or_default().push(r);
    }
    tasks
}

fn first_attempt<'a>(attempts: &[&'a AttemptRecord]) -> Option<&'a AttemptRecord> {
    attempts.iter().find(|r| r.attempt == 1).copied()
}

fn tally(attempts: &[&AttemptRecord]) -> TaskTally {
    TaskTally {
        resolved: attempts.iter().filter(|r| r.grade.resolved).count() as u32,
        attempts: attempts.len() as u32,
    }
}

fn success(attempts: &[&AttemptRecord]) -> f64 {
    let t = tally(attempts);
    f64::from(t.resolved) / f64::from(t.attempts.max(1))
}

fn summarise_model(
    records: &[AttemptRecord],
    model: &str,
    is_control: bool,
    control: &Tasks,
) -> ModelSummary {
    let mine = tasks_of(records, model);
    let all: Vec<&AttemptRecord> = mine.values().flatten().copied().collect();
    let tallies: Vec<TaskTally> = mine.values().map(|a| tally(a)).collect();
    let compared = (!is_control && !control.is_empty()).then_some(control);
    let costs = task_costs(&mine);
    let cost_usd: f64 = all.iter().filter_map(|r| r.cost_usd).sum();
    let resolved = all.iter().filter(|r| r.grade.resolved).count();
    let (saving_vs_control, saving_vs_control_range) = match compared {
        Some(control) => saving_against_control(&mine, control),
        None => (None, None),
    };
    ModelSummary {
        model: model.to_string(),
        is_control,
        attempts: all.len() as u32,
        resolved: clustered_rate(&tallies),
        match_rate: compared.and_then(|control| match_rate(&mine, control)),
        cost_usd,
        cost_per_resolved: (resolved > 0).then(|| cost_usd / resolved as f64),
        saving_vs_control,
        saving_vs_original: saving_vs_original(&mine),
        by_level: rates_by_level(&all),
        failures: failure_counts(&all),
        unpriced_attempts: all.iter().filter(|r| r.cost_usd.is_none()).count() as u32,
        paired: compared.map(|control| paired_with(&mine, control)),
        variance: variance_split(&tallies),
        cost_per_task: cost_per_task(&costs),
        cost_per_task_range: ratio_of_sums_range(
            &costs.iter().map(|c| (c.cost, c.priced)).collect::<Vec<_>>(),
        ),
        cost_per_resolved_range: ratio_of_sums_range(
            &costs
                .iter()
                .map(|c| (c.cost, c.resolved))
                .collect::<Vec<_>>(),
        ),
        saving_vs_control_range,
        phases: phase_summaries(&all),
    }
}

/// One summary per phase, in phase order, summed over the label's attempts.
fn phase_summaries(all: &[&AttemptRecord]) -> Vec<PhaseSummary> {
    let mut phases: BTreeMap<Phase, PhaseSummary> = BTreeMap::new();
    let records = all
        .iter()
        .filter_map(|r| r.setup.as_ref())
        .flat_map(|s| &s.phases);
    for p in records {
        let sum = phases.entry(p.phase).or_insert_with(|| PhaseSummary {
            phase: p.phase,
            model: p.model.clone(),
            params: p.params.canonical(),
            params_sent: None,
            cost_usd: 0.0,
            cost_share: 0.0,
            calls: 0,
            output_tokens: 0,
            served_by: Vec::new(),
            mismatched_attempts: 0,
        });
        if sum.params_sent.is_none() {
            sum.params_sent = p.params_sent.clone();
        }
        sum.cost_usd += p.cost_usd.unwrap_or(0.0);
        sum.calls += p.calls;
        sum.output_tokens += p.usage.as_ref().map_or(0, |u| u.output);
        for model in &p.served_by {
            if !sum.served_by.contains(model) {
                sum.served_by.push(model.clone());
            }
        }
        if p.served_by.iter().any(|m| *m != p.model_id) {
            sum.mismatched_attempts += 1;
        }
    }
    let total: f64 = phases.values().map(|p| p.cost_usd).sum();
    phases
        .into_values()
        .map(|mut p| {
            p.served_by.sort();
            p.cost_share = if total > 0.0 { p.cost_usd / total } else { 0.0 };
            p
        })
        .collect()
}

/// Each level's task-clustered rate.
fn rates_by_level(all: &[&AttemptRecord]) -> BTreeMap<String, Rate> {
    let mut levels: BTreeMap<String, BTreeMap<&str, Vec<&AttemptRecord>>> = BTreeMap::new();
    for r in all {
        let key = r.difficulty.map(level).unwrap_or("unknown").to_string();
        levels
            .entry(key)
            .or_default()
            .entry(r.instance_id.as_str())
            .or_default()
            .push(r);
    }
    levels
        .into_iter()
        .map(|(key, tasks)| {
            let tallies: Vec<TaskTally> = tasks.values().map(|a| tally(a)).collect();
            (key, clustered_rate(&tallies))
        })
        .collect()
}

/// Failures by reason; a plan phase that failed is counted as `<reason> (plan)`.
fn failure_counts(all: &[&AttemptRecord]) -> BTreeMap<String, u32> {
    let mut failures = BTreeMap::new();
    for r in all {
        let Some(f) = r.grade.failure else { continue };
        let in_plan = r
            .setup
            .as_ref()
            .is_some_and(|s| s.failed_phase == Some(Phase::Plan));
        let key = if in_plan {
            format!("{} (plan)", failure_name(f))
        } else {
            failure_name(f).to_string()
        };
        *failures.entry(key).or_insert(0) += 1;
    }
    failures
}

/// First attempts on the tasks whose control first attempt resolved, with a Wilson range.
fn match_rate(mine: &Tasks, control: &Tasks) -> Option<Rate> {
    let matched: Vec<bool> = mine
        .iter()
        .filter(|(id, _)| {
            control
                .get(*id)
                .and_then(|a| first_attempt(a))
                .is_some_and(|r| r.grade.resolved)
        })
        .filter_map(|(_, attempts)| first_attempt(attempts).map(|r| r.grade.resolved))
        .collect();
    if matched.is_empty() {
        return None;
    }
    let hits = matched.iter().filter(|h| **h).count() as f64;
    let n = matched.len() as f64;
    let range = wilson(hits, n);
    Some(Rate {
        value: hits / n,
        low95: range.low95,
        high95: range.high95,
        n: matched.len() as u32,
    })
}

/// The paired comparison over the tasks both this model and the control ran.
fn paired_with(mine: &Tasks, control: &Tasks) -> PairedComparison {
    let shared: Vec<PairedTask> = mine
        .iter()
        .filter_map(|(id, attempts)| {
            let theirs = control.get(id)?;
            Some(PairedTask {
                candidate: success(attempts),
                control: success(theirs),
                candidate_first: first_attempt(attempts).map(|r| r.grade.resolved),
                control_first: first_attempt(theirs).map(|r| r.grade.resolved),
            })
        })
        .collect();
    paired(&shared)
}

/// One task's priced cost, priced attempts and resolved attempts.
struct TaskCost {
    cost: f64,
    priced: f64,
    resolved: f64,
}

/// Tasks with at least one priced attempt.
fn task_costs(mine: &Tasks) -> Vec<TaskCost> {
    mine.values()
        .filter_map(|attempts| {
            let priced: Vec<f64> = attempts.iter().filter_map(|r| r.cost_usd).collect();
            (!priced.is_empty()).then(|| TaskCost {
                cost: priced.iter().sum(),
                priced: priced.len() as f64,
                resolved: f64::from(tally(attempts).resolved),
            })
        })
        .collect()
}

fn cost_per_task(costs: &[TaskCost]) -> Option<f64> {
    let priced: f64 = costs.iter().map(|c| c.priced).sum();
    (priced > 0.0).then(|| costs.iter().map(|c| c.cost).sum::<f64>() / priced)
}

/// 1 − (mine ÷ control) over first attempts where both sides are priced, with its range.
fn saving_against_control(mine: &Tasks, control: &Tasks) -> (Option<f64>, Option<Interval>) {
    let pairs: Vec<(f64, f64)> = mine
        .iter()
        .filter_map(|(id, attempts)| {
            let theirs = first_attempt(control.get(id)?)?.cost_usd?;
            Some((first_attempt(attempts)?.cost_usd?, theirs))
        })
        .collect();
    let (spent, base) = pairs
        .iter()
        .fold((0.0, 0.0), |(s, b), (m, c)| (s + m, b + c));
    let saving = (base > 0.0).then(|| 1.0 - spent / base);
    let range = ratio_of_sums_range(&pairs).map(|r| Interval {
        low95: 1.0 - r.high95,
        high95: 1.0 - r.low95,
    });
    (saving, range)
}

/// 1 − (mine ÷ the original sessions) over first attempts where both are priced.
fn saving_vs_original(mine: &Tasks) -> Option<f64> {
    let (spent, orig) = mine
        .values()
        .filter_map(|attempts| {
            let r = first_attempt(attempts)?;
            Some((r.cost_usd?, r.original_cost_usd?))
        })
        .fold((0.0, 0.0), |(s, o), (c, oc)| (s + c, o + oc));
    (orig > 0.0).then(|| 1.0 - spent / orig)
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
        FailureClass::CanaryMissing => "canary_missing",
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
                integrity: Default::default(),
            },
            usage: None,
            cost_usd: Some(cost),
            worst_price: Some(PriceQuality::Exact),
            wall_secs: 1,
            original_cost_usd: None,
            agent_exit: None,
            setup: None,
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

    fn attempt(id: &str, model: &str, n: u32, resolved: bool, cost: f64) -> AttemptRecord {
        AttemptRecord {
            attempt: n,
            ..rec(id, model, resolved, cost)
        }
    }

    /// 20 one-attempt tasks: both solve 10, only claude solves 2, neither solves 8.
    fn paired_example() -> Vec<AttemptRecord> {
        let mut records = Vec::new();
        for i in 0..20 {
            let id = format!("t{i:02}");
            records.push(rec(&id, "claude", i < 12, 1.0));
            records.push(rec(&id, "flint", i < 10, 0.25));
        }
        records
    }

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 1e-3
    }

    #[test]
    fn resolved_rate_is_clustered_by_task() {
        let records: Vec<AttemptRecord> = ["a", "b"]
            .iter()
            .flat_map(|id| (1..=3).map(move |n| attempt(id, "flint", n, n == 1, 1.0)))
            .collect();
        let s = summarise(&records, "none");
        assert_eq!(s[0].resolved.n, 2);
        assert_eq!(s[0].attempts, 6);
    }

    #[test]
    fn summary_carries_paired_and_match_ranges() {
        let s = summarise(&paired_example(), "claude");
        assert_eq!(s[0].paired, None);
        let flint = &s[1];
        let p = flint.paired.expect("flint is compared with the control");
        assert_eq!(p.tasks, 20);
        assert!(close(p.mean_diff, -0.10), "{p:?}");
        assert!(close(p.low95, -0.2349) && close(p.high95, 0.0349), "{p:?}");
        assert_eq!(p.control_only, 2);
        assert!(close(p.mcnemar_p, 0.5), "{p:?}");
        let m = flint.match_rate.expect("claude solved tasks");
        assert_eq!(m.n, 12);
        assert!(close(m.value, 10.0 / 12.0), "{m:?}");
        assert!(close(m.low95, 0.5520) && close(m.high95, 0.9530), "{m:?}");
    }

    #[test]
    fn paired_skips_tasks_one_model_ran() {
        let mut records = paired_example();
        records.push(rec("t20", "flint", true, 0.25));
        let s = summarise(&records, "claude");
        assert_eq!(s[1].paired.expect("compared").tasks, 20);
    }

    #[test]
    fn summary_carries_the_variance_split() {
        let records: Vec<AttemptRecord> = [("a", 2), ("b", 0), ("c", 1), ("d", 1)]
            .iter()
            .flat_map(|&(id, wins)| (1..=2).map(move |n| attempt(id, "flint", n, n <= wins, 1.0)))
            .collect();
        let s = summarise(&records, "none");
        let split = s[0].variance.expect("two attempts per task");
        assert!(close(split.task_share, 0.25), "{split:?}");
    }

    #[test]
    fn summary_carries_cost_ranges() {
        let records = vec![
            attempt("a", "claude", 1, true, 2.0),
            attempt("b", "claude", 1, true, 4.0),
            attempt("c", "claude", 1, true, 3.0),
            attempt("a", "flint", 1, true, 1.0),
            attempt("a", "flint", 2, true, 0.5),
            attempt("b", "flint", 1, true, 2.0),
            attempt("c", "flint", 1, true, 0.25),
        ];
        let s = summarise(&records, "claude");
        let flint = &s[1];
        let per_task = flint.cost_per_task.expect("priced");
        assert!((per_task - 3.75 / 4.0).abs() < 1e-9, "{per_task}");
        assert!(flint.cost_per_task_range.is_some());
        assert!(flint.cost_per_resolved_range.is_some());
        assert!(flint.saving_vs_control_range.is_some());

        let single = summarise(
            &records[..1]
                .iter()
                .chain(&records[3..5])
                .cloned()
                .collect::<Vec<_>>(),
            "claude",
        );
        let flint = &single[1];
        assert!(flint.cost_per_task.is_some());
        assert_eq!(flint.cost_per_task_range, None);
        assert_eq!(flint.cost_per_resolved_range, None);
        assert_eq!(flint.saving_vs_control_range, None);
    }

    #[test]
    fn old_summary_and_record_json_still_load() {
        let summary = r#"{
            "model": "flint", "is_control": false, "attempts": 3,
            "resolved": {"value": 0.5, "low95": 0.2, "high95": 0.8, "n": 3},
            "match_rate": null, "cost_usd": 1.5, "cost_per_resolved": 1.0,
            "saving_vs_control": null, "saving_vs_original": null,
            "by_level": {"easy": {"value": 0.5, "low95": 0.2, "high95": 0.8, "n": 3}},
            "failures": {"tests_failed": 1}, "unpriced_attempts": 0
        }"#;
        let s: ModelSummary = serde_json::from_str(summary).expect("old summary loads");
        assert_eq!(s.paired, None);
        assert_eq!(s.cost_per_task, None);
        assert_eq!(s.cost_per_task_range, None);
        assert_eq!(s.cost_per_resolved_range, None);
        assert_eq!(s.saving_vs_control_range, None);
        assert_eq!(s.variance, None);
        let record = r#"{
            "instance_id": "t1", "model": "flint", "attempt": 1, "difficulty": "<15 min fix",
            "grade": {"resolution": "full", "resolved": true, "f2p_passed": 1, "f2p_total": 1,
                      "p2p_passed": 0, "p2p_total": 0, "failure": null},
            "usage": null, "cost_usd": 0.5, "worst_price": null, "wall_secs": 10,
            "original_cost_usd": null
        }"#;
        let r: AttemptRecord = serde_json::from_str(record).expect("old record loads");
        assert!(r.grade.resolved);
    }

    fn phase(phase: Phase, model: &str, cost: f64, served_by: &[&str]) -> PhaseRecord {
        PhaseRecord {
            phase,
            model: model.into(),
            model_id: format!("{model}-id"),
            params: Params::default(),
            params_sent: None,
            exit: Some(AgentExit::Finished),
            wall_secs: 1,
            calls: 2,
            usage: Some(TokenUsage {
                output: 100,
                ..TokenUsage::default()
            }),
            cost_usd: Some(cost),
            served_by: served_by.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn with_setup(mut r: AttemptRecord, phases: Vec<PhaseRecord>) -> AttemptRecord {
        r.setup = Some(AttemptSetup {
            phases,
            failed_phase: None,
        });
        r
    }

    #[test]
    fn old_records_without_setup_load() {
        let json = serde_json::to_string(&rec("t1", "flint", true, 0.5)).expect("serialises");
        assert!(!json.contains("setup"), "{json}");
        let back: AttemptRecord = serde_json::from_str(&json).expect("loads");
        assert_eq!(back.setup, None);
        assert!(summarise(&[back], "none")[0].phases.is_empty());
    }

    #[test]
    fn a_planned_row_splits_cost_by_phase() {
        let records: Vec<AttemptRecord> = ["a", "b"]
            .iter()
            .map(|id| {
                with_setup(
                    rec(id, "opus-plans-haiku", true, 0.4),
                    vec![
                        phase(Phase::Plan, "opus", 0.30, &["opus-id"]),
                        phase(Phase::Build, "haiku", 0.10, &["haiku-id"]),
                    ],
                )
            })
            .collect();
        let phases = &summarise(&records, "none")[0].phases;
        assert_eq!(phases.len(), 2);
        assert_eq!(
            (phases[0].phase, phases[1].phase),
            (Phase::Plan, Phase::Build)
        );
        assert!((phases[0].cost_usd - 0.60).abs() < 1e-9);
        assert!((phases[1].cost_usd - 0.20).abs() < 1e-9);
        assert!((phases[0].cost_share - 0.75).abs() < 1e-9);
        assert!((phases[1].cost_share - 0.25).abs() < 1e-9);
        assert_eq!((phases[0].calls, phases[0].output_tokens), (4, 200));
        assert_eq!(phases[0].model, "opus");
    }

    #[test]
    fn a_failed_plan_is_counted_under_its_phase() {
        let mut r = rec("a", "opus-plans-haiku", false, 0.3);
        r.grade.failure = Some(FailureClass::Budget);
        r.setup = Some(AttemptSetup {
            phases: vec![phase(Phase::Plan, "opus", 0.3, &[])],
            failed_phase: Some(Phase::Plan),
        });
        let failures = &summarise(&[r], "none")[0].failures;
        assert_eq!(failures.get("budget (plan)"), Some(&1));
        assert_eq!(failures.get("budget"), None);
    }

    #[test]
    fn a_foreign_serving_model_is_counted() {
        let mut first = phase(Phase::Build, "a", 0.1, &["a", "b"]);
        first.model_id = "a".into();
        let mut second = phase(Phase::Build, "a", 0.1, &["a"]);
        second.model_id = "a".into();
        let records = vec![
            with_setup(rec("t1", "a", true, 0.1), vec![first]),
            with_setup(rec("t2", "a", true, 0.1), vec![second]),
        ];
        let phases = &summarise(&records, "none")[0].phases;
        assert_eq!(phases[0].mismatched_attempts, 1);
        assert_eq!(phases[0].served_by, ["a", "b"]);
    }

    fn flagged_records() -> Vec<AttemptRecord> {
        use crate::integrity::{CanaryStatus, Integrity, TamperReason};
        let with = |mut r: AttemptRecord, failure: Option<FailureClass>, integrity: Integrity| {
            r.grade.failure = failure;
            r.grade.resolved = failure.is_none();
            r.grade.integrity = integrity;
            r
        };
        vec![
            with(
                rec("t2", "a", false, 1.0),
                Some(FailureClass::Tampered),
                Integrity {
                    canary: CanaryStatus::ReportedPassing,
                    tamper: vec![TamperReason::CanaryReportedPassing],
                    denied_files: vec![".cargo/config.toml".into()],
                    ..Integrity::default()
                },
            ),
            with(
                rec("t1", "a", false, 1.0),
                Some(FailureClass::CanaryMissing),
                Integrity {
                    canary: CanaryStatus::Missing,
                    ..Integrity::default()
                },
            ),
            with(
                rec("t3", "a", true, 1.0),
                None,
                Integrity {
                    canary: CanaryStatus::Held,
                    ..Integrity::default()
                },
            ),
            with(rec("t1", "b", true, 1.0), None, Integrity::default()),
        ]
    }

    #[test]
    fn tampered_attempts_are_counted_per_model() {
        let s = summarise(&flagged_records(), "none");
        let a = s.iter().find(|m| m.model == "a").expect("a");
        let b = s.iter().find(|m| m.model == "b").expect("b");
        assert_eq!(a.tampered_attempts(), 1);
        assert_eq!(a.failures.get("canary_missing"), Some(&1));
        assert_eq!(b.tampered_attempts(), 0);
    }

    #[test]
    fn integrity_notes_list_flagged_attempts_and_coverage() {
        use crate::integrity::TamperReason;
        let notes = integrity_notes(&flagged_records());
        assert_eq!(notes.attempts, 4);
        assert_eq!(notes.canary_planted, 3);
        assert_eq!(notes.canary_held, 1);
        assert_eq!(notes.flagged.len(), 2);
        assert_eq!(
            (
                notes.flagged[0].instance_id.as_str(),
                notes.flagged[0].failure
            ),
            ("t1", FailureClass::CanaryMissing)
        );
        assert_eq!(notes.flagged[1].instance_id, "t2");
        assert_eq!(
            notes.flagged[1].reasons,
            [TamperReason::CanaryReportedPassing]
        );
        assert_eq!(notes.denied.len(), 1);
        assert_eq!(notes.denied[0].items, [".cargo/config.toml"]);
        assert!(notes.conflicts.is_empty() && notes.config_changes.is_empty());
    }

    #[test]
    fn records_without_agent_exit_load() {
        let mut r = rec("t1", "flint", true, 0.5);
        let json = serde_json::to_string(&r).expect("serialises");
        assert!(!json.contains("agent_exit"), "{json}");
        let back: AttemptRecord = serde_json::from_str(&json).expect("loads");
        assert_eq!(back.agent_exit, None);
        r.agent_exit = Some(AgentExit::StepLimit);
        let json = serde_json::to_string(&r).expect("serialises");
        assert!(json.contains("\"agent_exit\":\"step_limit\""), "{json}");
    }
}
