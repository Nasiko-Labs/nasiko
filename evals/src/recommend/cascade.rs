//! "Cheap model first, escalate on a visible failure": the signals an agent in production could
//! see, and the simulation of that policy on stored first attempts.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::grade::{AgentExit, FailureClass};
use crate::recommend::history::{FirstAttempt, PastTask};
use crate::report::AttemptRecord;
use crate::stats::{Interval, Rate, ratio_of_sums_range, wilson};

/// Something an agent in production could notice about its own run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationSignal {
    EmptyPatch,
    LimitReached,
    Crashed,
}

/// The part of an attempt visible without the hidden tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProductionView {
    pub patch_is_empty: bool,
    pub agent_exit: Option<AgentExit>,
}

impl ProductionView {
    /// What production could have seen of a stored attempt; `None` for an infrastructure
    /// error. Only the failure classes the grader sets from the exit and an empty patch alone
    /// are read, never a test result.
    pub fn of(record: &AttemptRecord) -> Option<ProductionView> {
        let failure = record.grade.failure;
        if failure == Some(FailureClass::InfraError)
            || record.agent_exit == Some(AgentExit::InfraError)
        {
            return None;
        }
        let patch_is_empty = matches!(
            failure,
            Some(FailureClass::NoPatch | FailureClass::Budget | FailureClass::AgentCrashed)
        );
        let agent_exit = record.agent_exit.or(match failure {
            Some(FailureClass::Budget) => Some(AgentExit::StepLimit),
            Some(FailureClass::AgentCrashed) => Some(AgentExit::Crashed),
            _ => None,
        });
        Some(ProductionView {
            patch_is_empty,
            agent_exit,
        })
    }
}

/// A crash, then a limit, then an empty patch; otherwise nothing visible went wrong.
pub fn escalation_signal(view: &ProductionView) -> Option<EscalationSignal> {
    match view.agent_exit {
        Some(AgentExit::Crashed) => Some(EscalationSignal::Crashed),
        Some(AgentExit::StepLimit | AgentExit::TimeLimit | AgentExit::DiskLimit) => {
            Some(EscalationSignal::LimitReached)
        }
        _ if view.patch_is_empty => Some(EscalationSignal::EmptyPatch),
        _ => None,
    }
}

/// What a cheap-first cascade would have scored and cost on stored first attempts.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CascadeResult {
    pub first: String,
    pub then: String,
    pub tasks: u32,
    /// Tasks without priced first attempts of both models, or with an infrastructure error.
    pub skipped: u32,
    pub resolved: Rate,
    pub cost_per_task: Option<f64>,
    pub cost_range: Option<Interval>,
    pub escalated: u32,
    /// Escalations by signal, keyed `empty_patch`, `limit_reached`, `crashed`.
    pub by_signal: BTreeMap<String, u32>,
    /// Unresolved first attempts that gave no visible signal: failures nobody would notice.
    pub silent_failures: u32,
}

/// One task under the cascade: its outcome and cost, and the signal that escalated it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CascadeStep {
    pub resolved: bool,
    pub cost_usd: f64,
    pub escalated_on: Option<EscalationSignal>,
}

/// The cascade on one task, deciding escalation from the first attempt's visible signal only;
/// `None` when the task cannot be simulated (unpriced, missing or an infrastructure error).
pub fn cascade_step(
    first: Option<&FirstAttempt>,
    then: Option<&FirstAttempt>,
) -> Option<CascadeStep> {
    let (first, then) = (first?, then?);
    let (first_cost, then_cost) = (first.cost_usd?, then.cost_usd?);
    if first.infra_error {
        return None;
    }
    match first.signal {
        Some(signal) if !then.infra_error => Some(CascadeStep {
            resolved: then.resolved,
            cost_usd: first_cost + then_cost,
            escalated_on: Some(signal),
        }),
        Some(_) => None,
        None => Some(CascadeStep {
            resolved: first.resolved,
            cost_usd: first_cost,
            escalated_on: None,
        }),
    }
}

/// "`first`, then `then` on a visible failure" over every task both ran, first attempts only.
pub fn simulate_cascade(past: &[PastTask], first: &str, then: &str) -> CascadeResult {
    let mut result = CascadeResult {
        first: first.to_string(),
        then: then.to_string(),
        tasks: 0,
        skipped: 0,
        resolved: wilson_rate(0, 0),
        cost_per_task: None,
        cost_range: None,
        escalated: 0,
        by_signal: BTreeMap::new(),
        silent_failures: 0,
    };
    let mut costs = Vec::new();
    let mut wins = 0;
    for task in past {
        let attempt = |label: &str| task.outcomes.get(label).and_then(|o| o.first.as_ref());
        let Some(step) = cascade_step(attempt(first), attempt(then)) else {
            result.skipped += 1;
            continue;
        };
        result.tasks += 1;
        wins += u32::from(step.resolved);
        costs.push((step.cost_usd, 1.0));
        match step.escalated_on {
            Some(signal) => {
                result.escalated += 1;
                *result
                    .by_signal
                    .entry(signal_name(signal).to_string())
                    .or_default() += 1;
            }
            None if !step.resolved => result.silent_failures += 1,
            None => {}
        }
    }
    result.resolved = wilson_rate(wins, result.tasks);
    if result.tasks > 0 {
        result.cost_per_task =
            Some(costs.iter().map(|(c, _)| c).sum::<f64>() / f64::from(result.tasks));
        result.cost_range = ratio_of_sums_range(&costs);
    }
    result
}

/// `wins` of `n` with its Wilson range.
pub(crate) fn wilson_rate(wins: u32, n: u32) -> Rate {
    let range = wilson(f64::from(wins), f64::from(n));
    Rate {
        value: if n == 0 {
            0.0
        } else {
            f64::from(wins) / f64::from(n)
        },
        low95: range.low95,
        high95: range.high95,
        n,
    }
}

pub(crate) fn signal_name(signal: EscalationSignal) -> &'static str {
    match signal {
        EscalationSignal::EmptyPatch => "empty_patch",
        EscalationSignal::LimitReached => "limit_reached",
        EscalationSignal::Crashed => "crashed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::{Grade, Resolution};

    fn view(patch_is_empty: bool, exit: AgentExit) -> ProductionView {
        ProductionView {
            patch_is_empty,
            agent_exit: Some(exit),
        }
    }

    fn record(failure: Option<FailureClass>, exit: Option<AgentExit>) -> AttemptRecord {
        AttemptRecord {
            instance_id: "t".into(),
            model: "m".into(),
            attempt: 1,
            difficulty: None,
            grade: Grade {
                resolution: Resolution::No,
                resolved: false,
                f2p_passed: 0,
                f2p_total: 1,
                p2p_passed: 0,
                p2p_total: 0,
                failure,
                integrity: Default::default(),
            },
            usage: None,
            cost_usd: None,
            worst_price: None,
            wall_secs: 1,
            original_cost_usd: None,
            agent_exit: exit,
            setup: None,
        }
    }

    fn signal_of(r: &AttemptRecord) -> Option<EscalationSignal> {
        escalation_signal(&ProductionView::of(r).expect("not an infra error"))
    }

    #[test]
    fn signals_come_from_exit_and_patch_only() {
        use EscalationSignal as S;
        assert_eq!(
            escalation_signal(&view(false, AgentExit::Crashed)),
            Some(S::Crashed)
        );
        assert_eq!(
            escalation_signal(&view(false, AgentExit::StepLimit)),
            Some(S::LimitReached)
        );
        assert_eq!(
            escalation_signal(&view(true, AgentExit::Finished)),
            Some(S::EmptyPatch)
        );
        assert_eq!(escalation_signal(&view(false, AgentExit::Finished)), None);
        assert_eq!(
            escalation_signal(&view(true, AgentExit::Crashed)),
            Some(S::Crashed)
        );
    }

    #[test]
    fn hidden_results_never_trigger_escalation() {
        let failures = [
            Some(FailureClass::TestsFailed),
            Some(FailureClass::Regression),
            Some(FailureClass::BuildFailed),
            Some(FailureClass::PatchFailed),
            Some(FailureClass::Tampered),
            Some(FailureClass::CanaryMissing),
            None,
        ];
        let resolutions = [Resolution::Full, Resolution::Partial, Resolution::No];
        for failure in failures {
            for resolution in resolutions {
                for resolved in [true, false] {
                    for counts in 0..16u32 {
                        let n = |bit: u32| if counts & (1 << bit) == 0 { 0 } else { 3 };
                        let mut r = record(failure, Some(AgentExit::Finished));
                        r.grade = Grade {
                            resolution,
                            resolved,
                            f2p_passed: n(0),
                            f2p_total: n(1),
                            p2p_passed: n(2),
                            p2p_total: n(3),
                            failure,
                            integrity: Default::default(),
                        };
                        assert_eq!(signal_of(&r), None, "{:?}", r.grade);
                    }
                }
            }
        }
    }

    #[test]
    fn old_records_infer_the_exit_from_the_failure_class() {
        use EscalationSignal as S;
        assert_eq!(
            signal_of(&record(Some(FailureClass::NoPatch), None)),
            Some(S::EmptyPatch)
        );
        assert_eq!(
            signal_of(&record(Some(FailureClass::Budget), None)),
            Some(S::LimitReached)
        );
        assert_eq!(
            signal_of(&record(Some(FailureClass::AgentCrashed), None)),
            Some(S::Crashed)
        );
        assert_eq!(
            ProductionView::of(&record(Some(FailureClass::InfraError), None)),
            None
        );
        assert_eq!(
            ProductionView::of(&record(None, Some(AgentExit::InfraError))),
            None
        );
    }

    mod simulation {
        use super::super::*;
        use crate::recommend::history::history;
        use crate::recommend::test_support::{attempt, task};

        type Outcome = (Option<FailureClass>, Option<AgentExit>, Option<f64>);

        fn past(cheap: &[Outcome], big: &[Outcome]) -> Vec<crate::recommend::PastTask> {
            let mut tasks = Vec::new();
            let mut records = Vec::new();
            for (i, (c, b)) in cheap.iter().zip(big).enumerate() {
                let id = format!("t{i}");
                tasks.push(task(&id, "o/r", "s", i as i64));
                for (model, (failure, exit, cost)) in [("cheap", c), ("big", b)] {
                    let mut r = attempt(&id, model, 1, *failure, *cost);
                    if exit.is_some() {
                        r.agent_exit = *exit;
                    }
                    records.push(r);
                }
            }
            history(&tasks, &records)
        }

        const OK: Option<FailureClass> = None;
        const FAILED: Option<FailureClass> = Some(FailureClass::TestsFailed);

        #[test]
        fn cascade_known_answer() {
            let cheap = [
                (OK, None, Some(0.10)),
                (Some(FailureClass::NoPatch), None, Some(0.10)),
                (FAILED, None, Some(0.10)),
                (
                    Some(FailureClass::Budget),
                    Some(AgentExit::StepLimit),
                    Some(0.10),
                ),
            ];
            let big = [
                (OK, None, Some(1.0)),
                (OK, None, Some(1.0)),
                (OK, None, Some(1.0)),
                (FAILED, None, Some(1.0)),
            ];
            let r = simulate_cascade(&past(&cheap, &big), "cheap", "big");
            assert_eq!((r.tasks, r.skipped), (4, 0));
            assert!((r.resolved.value - 0.5).abs() < 1e-12);
            assert_eq!(r.resolved.n, 4);
            assert_eq!(r.escalated, 2);
            assert_eq!(r.by_signal.get("empty_patch"), Some(&1));
            assert_eq!(r.by_signal.get("limit_reached"), Some(&1));
            assert_eq!(r.silent_failures, 1);
            assert!((r.cost_per_task.expect("priced") - 0.60).abs() < 1e-12);
            assert!(r.cost_range.is_some());
        }

        #[test]
        fn a_visible_limit_escalates_even_when_the_patch_passed() {
            let cheap = [(OK, Some(AgentExit::StepLimit), Some(0.10))];
            let big = [(FAILED, None, Some(1.0))];
            let r = simulate_cascade(&past(&cheap, &big), "cheap", "big");
            assert_eq!(r.tasks, 1);
            assert_eq!(r.resolved.value, 0.0);
            assert_eq!(r.escalated, 1);
            assert!((r.cost_per_task.expect("priced") - 1.10).abs() < 1e-12);
        }

        #[test]
        fn cascade_skips_unpriced_and_infra_tasks() {
            let cheap = [
                (OK, None, Some(0.10)),
                (OK, None, Some(0.10)),
                (Some(FailureClass::InfraError), None, Some(0.10)),
            ];
            let big = [
                (OK, None, Some(1.0)),
                (OK, None, None),
                (OK, None, Some(1.0)),
            ];
            let r = simulate_cascade(&past(&cheap, &big), "cheap", "big");
            assert_eq!((r.tasks, r.skipped), (1, 2));
            let none = simulate_cascade(&past(&cheap[2..], &big[2..]), "cheap", "big");
            assert_eq!(none.tasks, 0);
            assert_eq!(none.cost_per_task, None);
        }
    }
}
