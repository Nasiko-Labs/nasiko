//! "Cheap model first, escalate on a visible failure": the signals an agent in production could
//! see, and the simulation of that policy on stored first attempts.

use serde::{Deserialize, Serialize};

use crate::grade::{AgentExit, FailureClass};
use crate::report::AttemptRecord;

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
            },
            usage: None,
            cost_usd: None,
            worst_price: None,
            wall_secs: 1,
            original_cost_usd: None,
            agent_exit: exit,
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
}
