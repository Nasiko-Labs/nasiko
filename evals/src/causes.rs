//! Why attempts failed, grouped by cause.
//!
//! A count of grader codes (`tests_failed: 7`) tells a team little. What it wants to know is
//! where the attempt went wrong: did the sandbox fail, did the agent run out of time, did it
//! never find the place, or did it find the place and get the change wrong?
//!
//! Every failed attempt gets ONE cause: the first of [`Cause::IN_ORDER`] that applies. The
//! order goes from what says least about the model's work (the sandbox) to what says most. A
//! cause is the first rule that fits, read from the grade, the patches and the session. It is
//! not proof of why the attempt failed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::grade::{FailureClass, Grade};
use crate::method::FixFiles;
use crate::scope::ScopeDiff;

/// The exit status `timeout` gives when it stopped the agent.
const TIMEOUT_EXIT: &str = "124";

/// How `run` writes a container stopped at a limit into `container.log`.
const STOPPED_FOR_TIME: &str = "stopped: Some(TimeLimit)";
const STOPPED_FOR_DISK: &str = "stopped: Some(DiskLimit)";

/// The one cause a failed attempt is filed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Cause {
    /// The sandbox or the agent program failed: nothing was graded
    /// ([`FailureClass::InfraError`], [`FailureClass::AgentCrashed`]).
    SandboxFailed,
    /// The agent was stopped at its time, step or disk limit.
    RanOut,
    /// It handed in no change to the code.
    NoChange,
    /// Its session shows no look at a file the real fix changed.
    NoLookAtFix,
    /// It looked at a file the real fix changed, and changed only other files.
    LookedChangedElsewhere,
    /// It changed a file the real fix changed, and the tests the fix must turn green still
    /// fail (or its change did not build or apply).
    ChangedFixStillFails,
    /// It broke tests that passed before.
    BrokeOtherTests,
    /// None of the rules could be applied: the files they read are missing.
    NotSorted,
}

impl Cause {
    /// Every cause, in the order they are tried.
    pub const IN_ORDER: [Cause; 8] = [
        Cause::SandboxFailed,
        Cause::RanOut,
        Cause::NoChange,
        Cause::NoLookAtFix,
        Cause::LookedChangedElsewhere,
        Cause::ChangedFixStillFails,
        Cause::BrokeOtherTests,
        Cause::NotSorted,
    ];

    /// The cause as a short line a reader understands without the rules.
    pub fn in_words(self) -> &'static str {
        match self {
            Self::SandboxFailed => "The sandbox or the agent program failed",
            Self::RanOut => "It ran out of time, steps or disk",
            Self::NoChange => "It handed in no code change",
            Self::NoLookAtFix => "Its session shows no look at a file the real fix changed",
            Self::LookedChangedElsewhere => {
                "It looked at a file the real fix changed, but changed other files"
            }
            Self::ChangedFixStillFails => {
                "It changed a file the real fix changed, and the tests still fail"
            }
            Self::BrokeOtherTests => "It broke tests that passed before",
            Self::NotSorted => "Not sorted: the files needed were not read",
        }
    }
}

/// The limit an agent was stopped at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Limit {
    Time,
    Steps,
    Disk,
}

/// Which limit stopped the agent, from what a run leaves in an attempt's `out` folder:
/// the text of `exit_code` (124 when `timeout` stopped opencode), the text of `container.log`
/// (which names a container the runner stopped), and whether the session's last step ended
/// at the step limit ([`crate::opencode::AgentRecord::hit_step_limit`]). `None` when nothing
/// shows a limit; a missing file shows nothing.
pub fn limit_hit(
    exit_code_file: Option<&str>,
    container_log: Option<&str>,
    hit_step_limit: bool,
) -> Option<Limit> {
    let stopped_for = |mark: &str| container_log.is_some_and(|log| log.contains(mark));
    if stopped_for(STOPPED_FOR_DISK) {
        Some(Limit::Disk)
    } else if stopped_for(STOPPED_FOR_TIME) || exit_code_file.map(str::trim) == Some(TIMEOUT_EXIT) {
        Some(Limit::Time)
    } else if hit_step_limit {
        Some(Limit::Steps)
    } else {
        None
    }
}

/// What the rules read about one attempt. A `None` is a file that was not there; the rules
/// that need it are skipped, never guessed.
pub struct Facts<'a> {
    pub grade: &'a Grade,
    pub limit: Option<Limit>,
    /// Whether the patch as handed in changes any file.
    pub handed_in_change: Option<bool>,
    /// What the session shows of the files the real fix changed.
    pub fix_files: Option<&'a FixFiles>,
    /// The graded patch next to the real fix.
    pub scope: Option<&'a ScopeDiff>,
}

/// The cause of a failed attempt: the first of [`Cause::IN_ORDER`] that applies. `None` for
/// an attempt that resolved its task.
pub fn cause(facts: &Facts) -> Option<Cause> {
    let failure = facts.grade.failure?;
    Cause::IN_ORDER
        .into_iter()
        .find(|cause| applies(*cause, failure, facts))
}

fn applies(cause: Cause, failure: FailureClass, facts: &Facts) -> bool {
    let looks = facts.fix_files;
    match cause {
        Cause::SandboxFailed => {
            matches!(
                failure,
                FailureClass::InfraError | FailureClass::AgentCrashed
            )
        }
        Cause::RanOut => failure == FailureClass::Budget || facts.limit.is_some(),
        Cause::NoChange => {
            failure == FailureClass::NoPatch || facts.handed_in_change == Some(false)
        }
        Cause::NoLookAtFix => looks.is_some_and(|files| !files.never_looked.is_empty()),
        Cause::LookedChangedElsewhere => looks
            .is_some_and(|files| files.changed.is_empty() && !files.looked_not_changed.is_empty()),
        Cause::ChangedFixStillFails => {
            changed_a_fix_file(facts) && !only_broke_other_tests(failure, facts.grade)
        }
        Cause::BrokeOtherTests => failure == FailureClass::Regression,
        Cause::NotSorted => true,
    }
}

/// Whether the attempt's patch changes a file the real fix changed: from the session's view of
/// the fix files, else from the two patches alone.
fn changed_a_fix_file(facts: &Facts) -> bool {
    match (facts.fix_files, facts.scope) {
        (Some(files), _) => !files.changed.is_empty(),
        (None, Some(scope)) => scope.found_place,
        (None, None) => false,
    }
}

/// Whether every test the fix must turn green passed, and the failure is an older test.
fn only_broke_other_tests(failure: FailureClass, grade: &Grade) -> bool {
    failure == FailureClass::Regression && grade.f2p_passed == grade.f2p_total
}

/// How many failed attempts of each model fall under each cause. Models and causes with no
/// failed attempt have no entry.
pub fn count<'a>(
    causes: impl IntoIterator<Item = (&'a str, Cause)>,
) -> BTreeMap<String, BTreeMap<Cause, u32>> {
    let mut counts: BTreeMap<String, BTreeMap<Cause, u32>> = BTreeMap::new();
    for (model, cause) in causes {
        *counts
            .entry(model.to_string())
            .or_default()
            .entry(cause)
            .or_default() += 1;
    }
    counts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::Resolution;

    fn failed(failure: FailureClass) -> Grade {
        Grade {
            resolution: Resolution::No,
            resolved: false,
            f2p_passed: 0,
            f2p_total: 2,
            p2p_passed: 3,
            p2p_total: 3,
            failure: Some(failure),
        }
    }

    fn files(changed: &[&str], looked: &[&str], never_looked: &[&str]) -> FixFiles {
        let owned = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        FixFiles {
            changed: owned(changed),
            looked_not_changed: owned(looked),
            never_looked: owned(never_looked),
            ..FixFiles::default()
        }
    }

    /// The cause of an attempt that handed in a change and hit no limit.
    fn cause_of(grade: &Grade, fix_files: Option<&FixFiles>) -> Option<Cause> {
        cause(&Facts {
            grade,
            limit: None,
            handed_in_change: Some(true),
            fix_files,
            scope: None,
        })
    }

    #[test]
    fn the_first_cause_that_applies_is_the_one_given() {
        let tests_failed = failed(FailureClass::TestsFailed);
        let never = files(&[], &[], &["src/lib.rs"]);
        let looked = files(&[], &["src/lib.rs"], &[]);
        let changed = files(&["src/lib.rs"], &[], &[]);
        assert_eq!(
            cause_of(&tests_failed, Some(&never)),
            Some(Cause::NoLookAtFix)
        );
        assert_eq!(
            cause_of(&tests_failed, Some(&looked)),
            Some(Cause::LookedChangedElsewhere)
        );
        assert_eq!(
            cause_of(&tests_failed, Some(&changed)),
            Some(Cause::ChangedFixStillFails)
        );
        // A file it never looked at comes before a file it changed.
        let part = files(&["src/lib.rs"], &[], &["src/uri.rs"]);
        assert_eq!(
            cause_of(&tests_failed, Some(&part)),
            Some(Cause::NoLookAtFix)
        );
        // The sandbox comes before everything the session shows.
        let lost = failed(FailureClass::InfraError);
        assert_eq!(cause_of(&lost, Some(&never)), Some(Cause::SandboxFailed));
        let crashed = failed(FailureClass::AgentCrashed);
        assert_eq!(cause_of(&crashed, None), Some(Cause::SandboxFailed));
    }

    #[test]
    fn a_limit_and_an_empty_patch_come_before_where_it_looked() {
        let tests_failed = failed(FailureClass::TestsFailed);
        let never = files(&[], &[], &["src/lib.rs"]);
        let with = |limit, handed_in_change| {
            cause(&Facts {
                grade: &tests_failed,
                limit,
                handed_in_change,
                fix_files: Some(&never),
                scope: None,
            })
        };
        assert_eq!(with(Some(Limit::Time), Some(true)), Some(Cause::RanOut));
        assert_eq!(with(None, Some(false)), Some(Cause::NoChange));
        assert_eq!(with(None, None), Some(Cause::NoLookAtFix));
        assert_eq!(
            cause_of(&failed(FailureClass::Budget), None),
            Some(Cause::RanOut)
        );
        assert_eq!(
            cause_of(&failed(FailureClass::NoPatch), None),
            Some(Cause::NoChange)
        );
    }

    #[test]
    fn broken_older_tests_are_their_own_cause_only_when_the_new_tests_pass() {
        let changed = files(&["src/lib.rs"], &[], &[]);
        let mut regression = failed(FailureClass::Regression);
        // The new tests still fail too: the change itself is what stands out.
        assert_eq!(
            cause_of(&regression, Some(&changed)),
            Some(Cause::ChangedFixStillFails)
        );
        regression.f2p_passed = regression.f2p_total;
        assert_eq!(
            cause_of(&regression, Some(&changed)),
            Some(Cause::BrokeOtherTests)
        );
        // Without a session nothing says where it looked; the grade still does.
        assert_eq!(cause_of(&regression, None), Some(Cause::BrokeOtherTests));
    }

    #[test]
    fn without_a_session_the_patches_alone_can_show_a_change_to_a_fix_file() {
        let tests_failed = failed(FailureClass::BuildFailed);
        let scope = |found_place: bool| ScopeDiff {
            found_place,
            shared: Vec::new(),
            extra: Vec::new(),
            missed: Vec::new(),
            build_files: Vec::new(),
            model_lines: Default::default(),
            fix_lines: Default::default(),
            size_ratio: None,
        };
        let with = |scope: &ScopeDiff| {
            cause(&Facts {
                grade: &tests_failed,
                limit: None,
                handed_in_change: Some(true),
                fix_files: None,
                scope: Some(scope),
            })
        };
        assert_eq!(with(&scope(true)), Some(Cause::ChangedFixStillFails));
        // It changed other files, and no session says whether it looked: not guessed.
        assert_eq!(with(&scope(false)), Some(Cause::NotSorted));
        // A file a command may have shown is neither a look nor no look.
        let unclear = FixFiles {
            cannot_tell: vec!["src/lib.rs".into()],
            ..FixFiles::default()
        };
        assert_eq!(
            cause_of(&failed(FailureClass::TestsFailed), Some(&unclear)),
            Some(Cause::NotSorted)
        );
    }

    #[test]
    fn a_resolved_attempt_has_no_cause() {
        let mut passed = failed(FailureClass::TestsFailed);
        passed.failure = None;
        passed.resolved = true;
        assert_eq!(cause_of(&passed, None), None);
    }

    #[test]
    fn the_limit_is_read_from_what_the_run_left() {
        assert_eq!(limit_hit(Some("124\n"), None, false), Some(Limit::Time));
        let stopped = "container exit: None, stopped: Some(TimeLimit)\n";
        assert_eq!(limit_hit(None, Some(stopped), false), Some(Limit::Time));
        let full = "container exit: None, stopped: Some(DiskLimit)\n";
        assert_eq!(limit_hit(Some("124"), Some(full), true), Some(Limit::Disk));
        assert_eq!(limit_hit(Some("0"), None, true), Some(Limit::Steps));
        let fine = "container exit: Some(0), stopped: None\n";
        assert_eq!(limit_hit(Some("0\n"), Some(fine), false), None);
        assert_eq!(limit_hit(None, None, false), None);
    }

    #[test]
    fn causes_are_counted_per_model() {
        let counts = count([
            ("flint", Cause::NoLookAtFix),
            ("flint", Cause::NoLookAtFix),
            ("flint", Cause::RanOut),
            ("claude", Cause::NoChange),
        ]);
        assert_eq!(counts["flint"][&Cause::NoLookAtFix], 2);
        assert_eq!(counts["flint"][&Cause::RanOut], 1);
        assert_eq!(counts["claude"].len(), 1);
        assert_eq!(
            Cause::IN_ORDER.len(),
            8,
            "every cause has a place in the order"
        );
    }
}
