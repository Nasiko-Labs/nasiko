//! Does the recommender's advice pay off? Walk past tasks oldest first, recommend for each from
//! the tasks before it only, and score the advice with the first attempts really recorded.

use serde::{Deserialize, Serialize};

use crate::recommend::cascade::{cascade_step, wilson_rate};
use crate::recommend::history::PastTask;
use crate::recommend::predict::{Policy, Settings, recommend};
use crate::stats::{Interval, PairedComparison, PairedTask, Rate, paired, ratio_of_sums_range};

/// Eligible tasks used only to train before the first scored task.
pub const WARM_UP_TASKS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    Control,
    Cheapest,
    BestSingle,
    Recommender,
    Oracle,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PolicyResult {
    pub kind: PolicyKind,
    pub name: String,
    pub resolved: Rate,
    pub cost_per_task: Option<f64>,
    pub cost_range: Option<Interval>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Backtest {
    pub scored: u32,
    pub trained_only: u32,
    /// Tasks some listed model has no priced, non-infrastructure first attempt on.
    pub skipped: u32,
    pub policies: Vec<PolicyResult>,
    pub recommender_vs_best: Option<PairedComparison>,
    /// Scored tasks on which the recommender fell back to the best overall model.
    pub fallbacks: u32,
}

pub struct BacktestInput<'a> {
    pub past: &'a [PastTask],
    pub models: &'a [String],
    pub control: Option<&'a str>,
    pub settings: &'a Settings,
}

/// One scored outcome: resolved, and what it cost.
type Scored = (bool, f64);

/// Scores five policies on the same tasks: always the control, always the cheapest model,
/// the best single model, the recommender and the oracle. The cheapest and best single models
/// are picked with hindsight over the scored tasks, which tilts the comparison against the
/// recommender: a gain it shows is conservative.
pub fn backtest(input: &BacktestInput) -> Backtest {
    let eligible = eligible_tasks(input);
    let scored_tasks = eligible.get(WARM_UP_TASKS..).unwrap_or(&[]);
    let advice = advise(input, &eligible);
    let per_model: Vec<(&String, Vec<Scored>)> = input
        .models
        .iter()
        .map(|m| (m, scored_tasks.iter().map(|t| single(t, m)).collect()))
        .collect();
    let mut policies = Vec::new();
    if let Some((model, outcomes)) = input
        .control
        .and_then(|c| per_model.iter().find(|(m, _)| m.as_str() == c))
    {
        policies.push(result(
            PolicyKind::Control,
            format!("Always {model} (control)"),
            outcomes,
        ));
    }
    let cheapest = per_model.iter().min_by(|a, b| {
        total_cost(&a.1)
            .total_cmp(&total_cost(&b.1))
            .then(a.0.cmp(b.0))
    });
    if let Some((model, outcomes)) = cheapest {
        policies.push(result(
            PolicyKind::Cheapest,
            format!("Always {model} (cheapest)"),
            outcomes,
        ));
    }
    let best = per_model.iter().min_by(|a, b| {
        wins(&b.1)
            .cmp(&wins(&a.1))
            .then(total_cost(&a.1).total_cmp(&total_cost(&b.1)))
            .then(a.0.cmp(b.0))
    });
    if let Some((model, outcomes)) = best {
        policies.push(result(
            PolicyKind::BestSingle,
            format!("Always {model} (best single model)"),
            outcomes,
        ));
    }
    let recommended: Vec<Scored> = advice.iter().map(|a| a.outcome).collect();
    policies.push(result(
        PolicyKind::Recommender,
        "Recommender".into(),
        &recommended,
    ));
    let oracle: Vec<Scored> = scored_tasks
        .iter()
        .map(|t| oracle(t, input.models))
        .collect();
    policies.push(result(
        PolicyKind::Oracle,
        "Oracle (cheapest model that solved it)".into(),
        &oracle,
    ));
    Backtest {
        scored: scored_tasks.len() as u32,
        trained_only: eligible.len().min(WARM_UP_TASKS) as u32,
        skipped: (input.past.len() - eligible.len()) as u32,
        policies,
        recommender_vs_best: best
            .filter(|_| !scored_tasks.is_empty())
            .map(|(_, outcomes)| versus(&recommended, outcomes)),
        fallbacks: advice.iter().filter(|a| a.fallback).count() as u32,
    }
}

/// The recommender's choice on each scored task, oldest first.
pub fn recommender_choices(input: &BacktestInput) -> Vec<Policy> {
    advise(input, &eligible_tasks(input))
        .into_iter()
        .map(|a| a.policy)
        .collect()
}

/// Tasks every listed model has a priced, non-infrastructure first attempt on, keeping only
/// those models' outcomes, oldest first.
fn eligible_tasks(input: &BacktestInput) -> Vec<PastTask> {
    input
        .past
        .iter()
        .filter(|t| {
            input.models.iter().all(|m| {
                t.outcomes
                    .get(m)
                    .and_then(|o| o.first.as_ref())
                    .is_some_and(|f| f.cost_usd.is_some() && !f.infra_error)
            })
        })
        .map(|t| {
            let mut kept = t.clone();
            kept.outcomes.retain(|m, _| input.models.contains(m));
            kept
        })
        .collect()
}

struct Advice {
    policy: Policy,
    outcome: Scored,
    fallback: bool,
}

/// Recommends for each scored task from strictly earlier eligible tasks, and scores the advice.
fn advise(input: &BacktestInput, eligible: &[PastTask]) -> Vec<Advice> {
    (WARM_UP_TASKS..eligible.len())
        .map(|i| {
            let task = &eligible[i];
            match recommend(&task.request, &eligible[..i], input.settings) {
                Ok(rec) => Advice {
                    outcome: score(task, &rec.policy),
                    policy: rec.policy,
                    fallback: rec.fallback_used,
                },
                // Unreachable for eligible tasks (every model is priced and the history holds
                // the warm-up tasks); counted as a fallback to the first model all the same.
                Err(_) => {
                    let model = input.models.first().cloned().unwrap_or_default();
                    Advice {
                        outcome: single(task, &model),
                        policy: Policy::Single { model },
                        fallback: true,
                    }
                }
            }
        })
        .collect()
}

fn score(task: &PastTask, policy: &Policy) -> Scored {
    match policy {
        Policy::Single { model } => single(task, model),
        Policy::Cascade { first, then } => {
            let attempt = |m: &str| task.outcomes.get(m).and_then(|o| o.first.as_ref());
            cascade_step(attempt(first), attempt(then))
                .map_or_else(|| single(task, first), |s| (s.resolved, s.cost_usd))
        }
    }
}

fn single(task: &PastTask, model: &str) -> Scored {
    task.outcomes
        .get(model)
        .and_then(|o| o.first.as_ref())
        .map_or((false, 0.0), |f| (f.resolved, f.cost_usd.unwrap_or(0.0)))
}

/// The cheapest model that solved the task, else the cheapest model.
fn oracle(task: &PastTask, models: &[String]) -> Scored {
    let all: Vec<Scored> = models.iter().map(|m| single(task, m)).collect();
    let cheapest = |pick: &dyn Fn(&&Scored) -> bool| {
        all.iter()
            .filter(pick)
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .copied()
    };
    cheapest(&|s| s.0)
        .or_else(|| cheapest(&|_| true))
        .unwrap_or((false, 0.0))
}

fn wins(outcomes: &[Scored]) -> usize {
    outcomes.iter().filter(|(r, _)| *r).count()
}

fn total_cost(outcomes: &[Scored]) -> f64 {
    outcomes.iter().map(|(_, c)| c).sum()
}

fn result(kind: PolicyKind, name: String, outcomes: &[Scored]) -> PolicyResult {
    let n = outcomes.len();
    let costs: Vec<(f64, f64)> = outcomes.iter().map(|(_, c)| (*c, 1.0)).collect();
    PolicyResult {
        kind,
        name,
        resolved: wilson_rate(wins(outcomes) as u32, n as u32),
        cost_per_task: (n > 0).then(|| total_cost(outcomes) / n as f64),
        cost_range: ratio_of_sums_range(&costs),
    }
}

fn versus(recommended: &[Scored], best: &[Scored]) -> PairedComparison {
    let tasks: Vec<PairedTask> = recommended
        .iter()
        .zip(best)
        .map(|(r, b)| PairedTask {
            candidate: f64::from(u8::from(r.0)),
            control: f64::from(u8::from(b.0)),
            candidate_first: Some(r.0),
            control_first: Some(b.0),
        })
        .collect();
    paired(&tasks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::FailureClass;
    use crate::recommend::history::history;
    use crate::recommend::test_support::{attempt, task};

    /// `n` tasks one day apart: `big` ($1.00) solves every task, `small` ($0.10) all but the
    /// tasks listed in `small_fails` (1-based).
    fn tasks(n: usize, small_fails: &[usize]) -> Vec<PastTask> {
        let mut ts = Vec::new();
        let mut records = Vec::new();
        for i in 1..=n {
            let id = format!("t{i}");
            ts.push(task(&id, "o/r", "retry the upload", i as i64));
            records.push(attempt(&id, "big", 1, None, Some(1.0)));
            let failure = small_fails.contains(&i).then_some(FailureClass::NoPatch);
            records.push(attempt(&id, "small", 1, failure, Some(0.1)));
        }
        history(&ts, &records)
    }

    fn models() -> Vec<String> {
        vec!["big".into(), "small".into()]
    }

    fn run(past: &[PastTask], models: &[String]) -> Backtest {
        backtest(&BacktestInput {
            past,
            models,
            control: Some("big"),
            settings: &Settings::default(),
        })
    }

    fn policy(b: &Backtest, kind: PolicyKind) -> &PolicyResult {
        b.policies
            .iter()
            .find(|p| p.kind == kind)
            .expect("policy present")
    }

    #[test]
    fn the_first_five_tasks_only_train() {
        let b = run(&tasks(7, &[7]), &models());
        assert_eq!((b.trained_only, b.scored, b.skipped), (5, 2, 0));
    }

    #[test]
    fn tasks_missing_a_model_are_skipped() {
        let mut past = tasks(7, &[7]);
        let mut lonely = past[0].clone();
        lonely.instance_id = "lonely".into();
        lonely.outcomes.remove("small");
        past.push(lonely);
        let b = run(&past, &models());
        assert_eq!((b.scored, b.skipped), (2, 1));
    }

    #[test]
    fn backtest_uses_only_earlier_tasks() {
        let names = models();
        let settings = Settings::default();
        let choices = |past: &[PastTask]| {
            recommender_choices(&BacktestInput {
                past,
                models: &names,
                control: Some("big"),
                settings: &settings,
            })
        };
        let before = tasks(8, &[7]);
        let mut after = before.clone();
        let newest = after.last_mut().expect("eight tasks");
        for o in newest.outcomes.values_mut() {
            o.success = 1.0 - o.success;
            if let Some(f) = o.first.as_mut() {
                f.resolved = !f.resolved;
            }
        }
        let (a, b) = (choices(&before), choices(&after));
        assert_eq!(a.len(), 3);
        assert_eq!(a[..2], b[..2]);
    }

    #[test]
    fn backtest_known_answer() {
        let b = run(&tasks(7, &[7]), &models());
        let control = policy(&b, PolicyKind::Control);
        assert_eq!(control.name, "Always big (control)");
        assert_eq!((control.resolved.value, control.resolved.n), (1.0, 2));
        assert!((control.cost_per_task.expect("priced") - 1.0).abs() < 1e-12);
        let cheapest = policy(&b, PolicyKind::Cheapest);
        assert_eq!(cheapest.name, "Always small (cheapest)");
        assert!((cheapest.resolved.value - 0.5).abs() < 1e-12);
        assert!((cheapest.cost_per_task.expect("priced") - 0.1).abs() < 1e-12);
        let best = policy(&b, PolicyKind::BestSingle);
        assert_eq!(best.name, "Always big (best single model)");
        let oracle = policy(&b, PolicyKind::Oracle);
        assert_eq!(oracle.name, "Oracle (cheapest model that solved it)");
        assert_eq!(oracle.resolved.value, 1.0);
        assert!((oracle.cost_per_task.expect("priced") - 0.55).abs() < 1e-12);
        assert_eq!(policy(&b, PolicyKind::Recommender).name, "Recommender");
        assert_eq!(b.recommender_vs_best.expect("scored").tasks, 2);
    }

    #[test]
    fn oracle_is_never_beaten_on_resolved() {
        let mut nobody = tasks(7, &[7]);
        let last = nobody.last_mut().expect("seven tasks");
        for o in last.outcomes.values_mut() {
            o.success = 0.0;
            if let Some(f) = o.first.as_mut() {
                f.resolved = false;
            }
        }
        for past in [tasks(7, &[7]), nobody] {
            let b = run(&past, &models());
            let oracle = policy(&b, PolicyKind::Oracle).resolved.value;
            for p in &b.policies {
                assert!(oracle >= p.resolved.value, "{} beat the oracle", p.name);
            }
        }
    }
}
