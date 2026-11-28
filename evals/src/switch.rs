//! A check that can block a model switch: is the new model worse than the current one by more
//! than an allowed drop?
//!
//! The decision is a pure function over the paired task results ([`crate::paired`]), so a
//! script or a CI job gets the same answer every time from the same run.
//!
//! **The rule.** Each task both models attempted counts once, by its first attempt. The change
//! in pass rate is `new − current`, as a share of those tasks. Around it stands a 95% range
//! for a paired difference: the adjusted Wald interval of Bonett and Price (2012). With `n`
//! tasks, `f` tasks only the current model passed and `t` tasks only the new one passed:
//!
//! ```text
//! pf = (f + 1) / (n + 2)        pt = (t + 1) / (n + 2)        d = pt − pf
//! range = d ± 1.96 · √( (pf + pt − d²) / (n + 2) )            kept within −1 and +1
//! ```
//!
//! It is used because it stays honest with few tasks: it never shrinks to zero width when the
//! two models agree on every task, which the plain formula does. Then:
//!
//! * the whole range is above `−max_drop`: not worse by more than the allowed drop;
//! * the whole range is below `−max_drop`: worse by more than the allowed drop;
//! * the range holds `−max_drop`: too few tasks to tell.
//!
//! Worked by hand, with an allowed drop of 10 points:
//!
//! * 26 tasks, no task differs: pf = pt = 1/28, d = 0, range ±1.96·√((2/28)/28) = ±0.0990.
//!   Not worse.
//! * 25 tasks, no task differs: range ±1.96·√((2/27)/27) = ±0.1027. Cannot tell: 25 tasks on
//!   which two models agree do not rule out a 10-point drop. 26 do, just.
//! * 20 tasks, 8 only the current model passed, 0 only the new one: pf = 9/22, pt = 1/22,
//!   d = −0.3636, half-width 1.96·√((10/22 − 0.1322)/22) = 0.2372, range −0.6009 to −0.1264.
//!   Worse.
//! * 10 tasks, 2 only the current model passed, 1 only the new one: pf = 3/12, pt = 2/12,
//!   d = −0.0833, half-width 1.96·√((5/12 − 0.0069)/12) = 0.3622, range −0.4455 to +0.2788.
//!   Cannot tell.

use serde::{Deserialize, Serialize};

use crate::paired::Paired;
use crate::stats::Z95;

/// The drop in pass rate a switch may cost, in percentage points, when none is given.
pub const DEFAULT_MAX_DROP_POINTS: f64 = 10.0;

/// Exit statuses of `nasiko eval local check-switch`. 1 is left for errors (no such run, no
/// such model), so a script can tell "worse" from "the check did not run".
pub const EXIT_NOT_WORSE: i32 = 0;
pub const EXIT_WORSE: i32 = 2;
pub const EXIT_CANNOT_TELL: i32 = 3;

/// The most tasks [`tasks_to_settle`] looks ahead; beyond this it says more tasks alone would
/// not settle the question.
const MOST_TASKS_PROJECTED: u32 = 100_000;

/// What the evidence shows about a switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The new model is not worse than the current one by more than the allowed drop.
    NotWorse,
    /// It is worse by more than the allowed drop.
    Worse,
    /// The range of the change still holds the allowed drop.
    CannotTell,
}

/// The check of one switch, with everything its wording needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchCheck {
    /// The current model.
    pub from: String,
    /// The model to switch to.
    pub to: String,
    /// Tasks both attempted.
    pub tasks: u32,
    pub from_passed: u32,
    pub to_passed: u32,
    /// Tasks only the current model passed, and tasks only the new one passed.
    pub only_from: u32,
    pub only_to: u32,
    /// The change in pass rate, new − current, as a share of the tasks, with its 95% range.
    pub change: f64,
    pub low95: f64,
    pub high95: f64,
    /// The allowed drop, as a share (0.10 for ten points).
    pub max_drop: f64,
    pub verdict: Verdict,
    /// For [`Verdict::CannotTell`]: about how many more tasks would settle it, if the two keep
    /// differing at the rate seen. `None` when more tasks alone would not (the drop seen sits
    /// at the allowed drop), and for the other verdicts.
    pub more_tasks_needed: Option<u32>,
}

/// The 95% range of the change in pass rate (new − current) over `tasks` paired tasks, of
/// which `only_from` only the current model passed and `only_to` only the new one. The counts
/// are real numbers so that a larger run can be projected ([`tasks_to_settle`]).
pub fn change_range(only_from: f64, only_to: f64, tasks: f64) -> (f64, f64) {
    let padded = tasks + 2.0;
    let (lost, won) = ((only_from + 1.0) / padded, (only_to + 1.0) / padded);
    let change = won - lost;
    let half_width = Z95 * ((lost + won - change * change) / padded).sqrt();
    (
        (change - half_width).max(-1.0),
        (change + half_width).min(1.0),
    )
}

/// The verdict for a range of the change and an allowed drop, both as shares.
fn verdict_of((low, high): (f64, f64), max_drop: f64) -> Verdict {
    if low > -max_drop {
        Verdict::NotWorse
    } else if high < -max_drop {
        Verdict::Worse
    } else {
        Verdict::CannotTell
    }
}

/// How many more tasks would give a verdict, if the two models kept differing on the same
/// share of tasks, in the same directions. `None` when even [`MOST_TASKS_PROJECTED`] tasks
/// would not, or when no task was compared (there is no rate to project).
fn tasks_to_settle(paired: &Paired, max_drop: f64) -> Option<u32> {
    let tasks = paired.tasks();
    if tasks == 0 {
        return None;
    }
    let share = |count: u32| f64::from(count) / f64::from(tasks);
    let (lost, won) = (share(paired.only_base), share(paired.only_model));
    (tasks + 1..=MOST_TASKS_PROJECTED)
        .find(|larger| {
            let n = f64::from(*larger);
            verdict_of(change_range(lost * n, won * n, n), max_drop) != Verdict::CannotTell
        })
        .map(|larger| larger - tasks)
}

/// Checks a switch from `paired.base` to `paired.model`. `max_drop` is a share: 0.10 allows a
/// drop of ten percentage points. A negative allowed drop is read as zero.
pub fn check(paired: &Paired, max_drop: f64) -> SwitchCheck {
    let max_drop = max_drop.max(0.0);
    let tasks = paired.tasks();
    let range = change_range(
        f64::from(paired.only_base),
        f64::from(paired.only_model),
        f64::from(tasks),
    );
    let verdict = if tasks == 0 {
        Verdict::CannotTell
    } else {
        verdict_of(range, max_drop)
    };
    let change = if tasks == 0 {
        0.0
    } else {
        (f64::from(paired.only_model) - f64::from(paired.only_base)) / f64::from(tasks)
    };
    SwitchCheck {
        from: paired.base.clone(),
        to: paired.model.clone(),
        tasks,
        from_passed: paired.both + paired.only_base,
        to_passed: paired.both + paired.only_model,
        only_from: paired.only_base,
        only_to: paired.only_model,
        change,
        low95: range.0,
        high95: range.1,
        max_drop,
        verdict,
        more_tasks_needed: (verdict == Verdict::CannotTell)
            .then(|| tasks_to_settle(paired, max_drop))
            .flatten(),
    }
}

/// "+28", "-45", "0": a share as whole percentage points with its sign.
fn points(share: f64) -> String {
    match (share * 100.0).round() as i64 {
        0 => "0".to_string(),
        whole => format!("{whole:+}"),
    }
}

/// "10", "2.5": an allowed drop, as percentage points.
fn drop_points(share: f64) -> String {
    let value = share * 100.0;
    if (value - value.round()).abs() < 1e-9 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}")
    }
}

impl SwitchCheck {
    /// The exit status a script reads the verdict from.
    pub fn exit_code(&self) -> i32 {
        match self.verdict {
            Verdict::NotWorse => EXIT_NOT_WORSE,
            Verdict::Worse => EXIT_WORSE,
            Verdict::CannotTell => EXIT_CANNOT_TELL,
        }
    }

    /// The verdict first, then the counts and the range it rests on, one short sentence each.
    pub fn in_words(&self) -> Vec<String> {
        let (from, to) = (&self.from, &self.to);
        let allowed = drop_points(self.max_drop);
        if self.tasks == 0 {
            return vec![
                format!("Cannot tell: no task was tried by both {from} and {to}."),
                "Run both models on the same tasks, then check again.".to_string(),
            ];
        }
        let tasks = crate::report::counted(self.tasks, "task");
        let counts = format!(
            "{to} passed {} of {tasks}. {from} passed {}.",
            self.to_passed, self.from_passed
        );
        let too_few = match self.tasks {
            1 => "1 task is too few".to_string(),
            _ => format!("{tasks} are too few"),
        };
        let range = format!(
            "The true change is very likely between {} and {} points.",
            points(self.low95),
            points(self.high95)
        );
        match self.verdict {
            Verdict::NotWorse => vec![
                format!(
                    "OK on this evidence: {to} is not worse than {from} by more than {allowed} points."
                ),
                counts,
                range,
            ],
            Verdict::Worse => vec![
                format!(
                    "Do not switch on this evidence: {to} is worse than {from} by more than {allowed} points."
                ),
                counts,
                range,
            ],
            Verdict::CannotTell => vec![
                format!(
                    "Cannot tell: {too_few} to say whether {to} is worse than {from} by more than {allowed} points."
                ),
                counts,
                range,
                self.what_would_settle_it(),
            ],
        }
    }

    fn what_would_settle_it(&self) -> String {
        match self.more_tasks_needed {
            Some(more) => format!(
                "About {more} more tasks would settle it, if the two keep differing at this rate."
            ),
            None => format!(
                "More tasks alone may not settle it: the drop seen here is close to the {} points allowed.",
                drop_points(self.max_drop)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired::{compare, tests::run};

    const TEN_POINTS: f64 = 0.10;

    /// `tasks` paired tasks: `only_from` only the current model passed, `only_to` only the new
    /// one, and both passed the rest.
    fn switch(tasks: usize, only_from: usize, only_to: usize) -> SwitchCheck {
        let mut outcomes = vec![(true, false); only_from];
        outcomes.extend(vec![(false, true); only_to]);
        outcomes.extend(vec![(true, true); tasks - only_from - only_to]);
        check(
            &compare(&run("claude", "flint", &outcomes), "claude", "flint"),
            TEN_POINTS,
        )
    }

    fn close(got: f64, expected: f64) {
        assert!((got - expected).abs() < 5e-5, "{got} is not {expected}");
    }

    #[test]
    fn twenty_six_tasks_in_agreement_rule_out_a_ten_point_drop_and_twenty_five_do_not() {
        let enough = switch(26, 0, 0);
        close(enough.low95, -0.0990);
        close(enough.high95, 0.0990);
        assert_eq!(enough.verdict, Verdict::NotWorse);
        assert_eq!(enough.exit_code(), EXIT_NOT_WORSE);
        assert_eq!(enough.more_tasks_needed, None);
        let short = switch(25, 0, 0);
        close(short.low95, -0.1027);
        assert_eq!(short.verdict, Verdict::CannotTell);
        assert_eq!(short.exit_code(), EXIT_CANNOT_TELL);
        assert_eq!(short.more_tasks_needed, Some(1));
    }

    #[test]
    fn a_clear_drop_is_worse_and_says_so_with_its_counts() {
        let worse = switch(20, 8, 0);
        close(worse.change, -0.4);
        close(worse.low95, -0.6009);
        close(worse.high95, -0.1264);
        assert_eq!(worse.verdict, Verdict::Worse);
        assert_eq!(worse.exit_code(), EXIT_WORSE);
        assert_eq!(
            worse.in_words(),
            vec![
                "Do not switch on this evidence: flint is worse than claude by more than 10 points.",
                "flint passed 12 of 20 tasks. claude passed 20.",
                "The true change is very likely between -60 and -13 points.",
            ]
        );
    }

    #[test]
    fn a_small_run_cannot_tell_and_says_what_would_settle_it() {
        let unclear = switch(10, 2, 1);
        close(unclear.low95, -0.4455);
        close(unclear.high95, 0.2788);
        assert_eq!(unclear.verdict, Verdict::CannotTell);
        // The drop seen is ten points, exactly the allowed drop: more of the same never
        // moves the range off it.
        assert_eq!(unclear.more_tasks_needed, None);
        assert_eq!(
            unclear.in_words(),
            vec![
                "Cannot tell: 10 tasks are too few to say whether flint is worse than claude by more than 10 points.",
                "flint passed 8 of 10 tasks. claude passed 9.",
                "The true change is very likely between -45 and +28 points.",
                "More tasks alone may not settle it: the drop seen here is close to the 10 points allowed.",
            ]
        );
        let agreeing = switch(10, 0, 0);
        assert_eq!(agreeing.more_tasks_needed, Some(16));
        assert_eq!(
            agreeing.in_words()[3],
            "About 16 more tasks would settle it, if the two keep differing at this rate."
        );
    }

    #[test]
    fn a_better_model_passes_and_no_shared_task_cannot_be_told() {
        let better = switch(40, 1, 6);
        close(better.low95, -0.0162);
        close(better.high95, 0.2543);
        assert_eq!(better.verdict, Verdict::NotWorse);
        assert_eq!(
            better.in_words()[0],
            "OK on this evidence: flint is not worse than claude by more than 10 points."
        );
        let nothing = switch(0, 0, 0);
        assert_eq!(nothing.verdict, Verdict::CannotTell);
        assert_eq!(nothing.more_tasks_needed, None);
        assert_eq!(
            nothing.in_words()[0],
            "Cannot tell: no task was tried by both claude and flint."
        );
    }

    #[test]
    fn the_allowed_drop_moves_the_verdict_and_is_never_negative() {
        let paired = compare(
            &run("claude", "flint", &[(true, true); 26]),
            "claude",
            "flint",
        );
        assert_eq!(check(&paired, 0.10).verdict, Verdict::NotWorse);
        assert_eq!(check(&paired, 0.05).verdict, Verdict::CannotTell);
        assert_eq!(check(&paired, -0.5).max_drop, 0.0);
        assert_eq!(drop_points(0.025), "2.5");
        assert_eq!(points(-0.004), "0");
    }
}
