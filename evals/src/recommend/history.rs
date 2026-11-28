//! Past tasks joined with how each model did on them.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::grade::FailureClass;
use crate::instance::TaskInstance;
use crate::recommend::cascade::{EscalationSignal, ProductionView, escalation_signal};
use crate::recommend::features::Request;
use crate::report::AttemptRecord;

/// A label's first attempt on a task.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FirstAttempt {
    pub resolved: bool,
    pub cost_usd: Option<f64>,
    /// What an agent in production would have noticed; never from hidden tests.
    pub signal: Option<EscalationSignal>,
    pub infra_error: bool,
}

/// How one label did on one task, over all its attempts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelOutcome {
    /// Resolved attempts ÷ attempts.
    pub success: f64,
    pub attempts: u32,
    /// The mean cost of the priced attempts.
    pub cost_usd: Option<f64>,
    pub first: Option<FirstAttempt>,
}

/// One past task: when it was made, what was asked, and each label's outcome.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PastTask {
    pub instance_id: String,
    /// The gold commit's time.
    pub at: DateTime<Utc>,
    pub request: Request,
    pub human_turns: u32,
    pub original_cost_usd: Option<f64>,
    pub outcomes: BTreeMap<String, ModelOutcome>,
}

/// Joins tasks and records by `instance_id`, oldest first. A task without records and a record
/// without a task are dropped; of two tasks with one id the first wins.
pub fn history(tasks: &[TaskInstance], records: &[AttemptRecord]) -> Vec<PastTask> {
    let mut by_task: BTreeMap<&str, Vec<&AttemptRecord>> = BTreeMap::new();
    for r in records {
        by_task.entry(r.instance_id.as_str()).or_default().push(r);
    }
    let mut seen = std::collections::BTreeSet::new();
    let mut past: Vec<PastTask> = tasks
        .iter()
        .filter(|t| seen.insert(t.instance_id.as_str()))
        .filter_map(|t| Some(past_task(t, by_task.get(t.instance_id.as_str())?)))
        .collect();
    past.sort_by(|a, b| (a.at, &a.instance_id).cmp(&(b.at, &b.instance_id)));
    past
}

/// Reads only `instance_id`, `created_at` and `x_nasiko.orig.user_turns` besides the request.
fn past_task(task: &TaskInstance, records: &[&AttemptRecord]) -> PastTask {
    let mut by_label: BTreeMap<&str, Vec<&AttemptRecord>> = BTreeMap::new();
    for r in records {
        by_label.entry(r.model.as_str()).or_default().push(r);
    }
    PastTask {
        instance_id: task.instance_id.clone(),
        at: task.created_at,
        request: Request::from_task(task),
        human_turns: task.x_nasiko.orig.user_turns,
        original_cost_usd: records.iter().find_map(|r| r.original_cost_usd),
        outcomes: by_label
            .into_iter()
            .map(|(label, attempts)| (label.to_string(), outcome(&attempts)))
            .collect(),
    }
}

fn outcome(attempts: &[&AttemptRecord]) -> ModelOutcome {
    let resolved = attempts.iter().filter(|r| r.grade.resolved).count();
    let costs: Vec<f64> = attempts.iter().filter_map(|r| r.cost_usd).collect();
    ModelOutcome {
        success: resolved as f64 / attempts.len().max(1) as f64,
        attempts: attempts.len() as u32,
        cost_usd: (!costs.is_empty()).then(|| costs.iter().sum::<f64>() / costs.len() as f64),
        first: attempts
            .iter()
            .find(|r| r.attempt == 1)
            .map(|r| first_attempt(r)),
    }
}

fn first_attempt(r: &AttemptRecord) -> FirstAttempt {
    FirstAttempt {
        resolved: r.grade.resolved,
        cost_usd: r.cost_usd,
        signal: ProductionView::of(r).and_then(|v| escalation_signal(&v)),
        infra_error: r.grade.failure == Some(FailureClass::InfraError),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recommend::test_support::{attempt, task};

    #[test]
    fn history_joins_and_orders_by_time() {
        let tasks = vec![
            task("c", "o/r", "third", 3),
            task("a", "o/r", "first", 1),
            task("b", "o/r", "second", 2),
            task("lonely", "o/r", "no records", 0),
        ];
        let records = vec![
            attempt("c", "m", 1, None, Some(0.1)),
            attempt("a", "m", 1, None, Some(0.1)),
            attempt("b", "m", 1, None, Some(0.1)),
            attempt("orphan", "m", 1, None, Some(0.1)),
        ];
        let ids: Vec<String> = history(&tasks, &records)
            .into_iter()
            .map(|p| p.instance_id)
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
    }

    #[test]
    fn outcomes_pool_attempts_per_label() {
        let tasks = vec![task("a", "o/r", "s", 1)];
        let records = vec![
            attempt("a", "m", 1, None, Some(0.10)),
            attempt("a", "m", 2, Some(FailureClass::TestsFailed), None),
            attempt("a", "m", 3, None, Some(0.30)),
        ];
        let past = history(&tasks, &records);
        let outcome = &past[0].outcomes["m"];
        assert!((outcome.success - 2.0 / 3.0).abs() < 1e-9);
        assert_eq!(outcome.attempts, 3);
        assert!((outcome.cost_usd.expect("priced") - 0.20).abs() < 1e-9);
        let first = outcome.first.as_ref().expect("attempt 1 exists");
        assert!(first.resolved && !first.infra_error);
        assert_eq!(first.signal, None);
    }

    #[test]
    fn history_carries_turns_and_original_cost() {
        let mut t = task("a", "o/r", "s", 1);
        t.x_nasiko.orig.user_turns = 4;
        let mut second = attempt("a", "n", 1, None, Some(0.1));
        second.original_cost_usd = Some(2.5);
        let records = vec![attempt("a", "m", 1, None, Some(0.1)), second];
        let past = history(&[t], &records);
        assert_eq!(past[0].human_turns, 4);
        assert_eq!(past[0].original_cost_usd, Some(2.5));
    }
}
