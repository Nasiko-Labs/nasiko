//! A check that can block a model switch: is the new model worse than the current one by more
//! than an allowed drop?
//!
//! The decision is a pure function over the paired task results ([`crate::paired`]), so a
//! script or a CI job gets the same answer every time from the same run.
//!
//! **The rule.** Each task both models attempted, and whose first attempt was graded for both,
//! counts once, by that first attempt. The change in pass rate is `new − current`, as a share
//! of those tasks. Around it stands a 95% range for a paired difference: the adjusted Wald
//! interval of Bonett and Price (2012). With `n` tasks, `f` tasks only the current model passed
//! and `t` tasks only the new one passed:
//!
//! ```text
//! pf = (f + 1) / (n + 2)        pt = (t + 1) / (n + 2)        d = pt − pf
//! range = d ± 1.96 · √( (pf + pt − d²) / (n + 2) )            kept within −1 and +1
//! ```
//!
//! It is used because it stays honest with few tasks: it never shrinks to zero width when the
//! two models agree on every task, which the plain formula does. Then:
//!
//! * the whole range is above `−max_drop`, and the net losses pass the guard below: not worse
//!   by more than the allowed drop;
//! * the whole range is below `−max_drop`: worse by more than the allowed drop;
//! * otherwise: too few tasks to tell.
//!
//! **The guard.** The range alone says "not worse" too often when the new model loses tasks
//! and almost never wins one: at 26 tasks with a true drop of exactly ten points, all of it
//! losses, it says so 6.5 times in 100 instead of 2.5. So "not worse" also needs the net losses
//! `f − t` to be rare under that worst case: at most `f − t` losses in `n` tasks, each lost with
//! chance `max_drop`, must happen no more than 2.5 times in 100 (an exact binomial tail). With
//! the guard, the chance of "not worse" at a true drop of exactly ten points stays under 3.7
//! in 100. That was worked out exactly for 10 to 150 tasks, with the new model winning back
//! anywhere from 0 to 30 tasks in 100 (in steps of half a task). It is still above 2.5: the
//! range is approximate, as every range is at small counts.
//!
//! **What never reads as OK.** A verdict of "not worse" is held back as "cannot tell" when
//! tasks were left out (only one model tried them, or a first try was not graded), and a caller
//! can hold it back for its own reasons ([`SwitchCheck::withhold`]).
//!
//! Worked by hand, with an allowed drop of 10 points:
//!
//! * 36 tasks, no task differs: range ±1.96·√((2/38)/38) = ±0.0729, and 0.9³⁶ = 0.0225 is
//!   under 0.025. Not worse.
//! * 35 tasks, no task differs: the range ±0.0749 is inside, but 0.9³⁵ = 0.02503 is above
//!   0.025. Cannot tell: 35 tasks on which two models agree do not rule out a 10-point drop.
//! * 20 tasks, 8 only the current model passed, 0 only the new one: pf = 9/22, pt = 1/22,
//!   d = −0.3636, half-width 1.96·√((10/22 − 0.1322)/22) = 0.2372, range −0.6009 to −0.1264.
//!   Worse.
//! * 10 tasks, 2 only the current model passed, 1 only the new one: pf = 3/12, pt = 2/12,
//!   d = −0.0833, half-width 1.96·√((5/12 − 0.0069)/12) = 0.3622, range −0.4455 to +0.2788.
//!   Cannot tell.

use serde::{Deserialize, Serialize};

use crate::paired::Paired;
use crate::report::counted;
use crate::stats::{self, Z95};

/// The drop in pass rate a switch may cost, in percentage points, when none is given.
pub const DEFAULT_MAX_DROP_POINTS: f64 = 10.0;

/// Exit statuses of `nasiko eval local check-switch`. 1 is left for errors (no such run, no
/// such model) and 2 for a mistake on the command line, which the argument parser reports
/// itself. So a script can tell "worse" and "cannot tell" from "the check did not run".
pub const EXIT_NOT_WORSE: i32 = 0;
pub const EXIT_CANNOT_TELL: i32 = 3;
pub const EXIT_WORSE: i32 = 4;

/// The most often the guard lets net losses through at the allowed drop: one side of a 95%
/// range.
const GUARD_CHANCE: f64 = 0.025;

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
    /// The evidence does not settle it.
    CannotTell,
}

/// Why a check whose graded tasks read as "not worse" says "cannot tell" instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Withheld {
    /// Tasks were left out: only one model tried them, or a first try was not graded.
    LeftOutTasks,
    /// The model to switch to helped build the dataset, so its result is likely too good.
    BuiltTheDataset,
    /// The run has not finished, so its results may still change.
    RunNotFinished,
}

/// The check of one switch, with everything its wording needs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwitchCheck {
    /// The current model.
    pub from: String,
    /// The model to switch to.
    pub to: String,
    /// Tasks both attempted and both were graded on.
    pub tasks: u32,
    pub from_passed: u32,
    pub to_passed: u32,
    /// Tasks only the current model passed, and tasks only the new one passed.
    pub only_from: u32,
    pub only_to: u32,
    /// Tasks only one of the two attempted, left out.
    pub unpaired: u32,
    /// Tasks whose first attempt was not graded for one of the two, left out.
    pub not_graded: u32,
    /// The change in pass rate, new − current, as a share of the tasks, with its 95% range.
    pub change: f64,
    pub low95: f64,
    pub high95: f64,
    /// The allowed drop, as a share (0.10 for ten points).
    pub max_drop: f64,
    pub verdict: Verdict,
    /// Set when the graded tasks read as "not worse" but the verdict says "cannot tell".
    pub withheld: Option<Withheld>,
    /// For a [`Verdict::CannotTell`] that more of the same tasks could settle: about how many
    /// more would, if the two keep differing at the rate seen. `None` when more tasks alone
    /// would not (the drop seen sits at the allowed drop), when the verdict was withheld, and
    /// for the other verdicts.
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

/// Paired tasks as counts: real numbers, so that a larger run can be projected.
struct Split {
    only_from: f64,
    only_to: f64,
    tasks: u32,
}

/// The verdict for a split and an allowed drop, as a share.
fn verdict_of(split: &Split, max_drop: f64) -> Verdict {
    let (low, high) = change_range(split.only_from, split.only_to, f64::from(split.tasks));
    if low > -max_drop && net_losses_are_rare(split, max_drop) {
        Verdict::NotWorse
    } else if high < -max_drop {
        Verdict::Worse
    } else {
        Verdict::CannotTell
    }
}

/// The guard: had every task been lost with chance `max_drop` and none won, would net losses
/// as few as these come up no more than [`GUARD_CHANCE`] of the time?
fn net_losses_are_rare(split: &Split, max_drop: f64) -> bool {
    let net_losses = (split.only_from - split.only_to).round() as i64;
    stats::binomial_at_most(net_losses, split.tasks, max_drop) <= GUARD_CHANCE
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
            let projected = Split {
                only_from: lost * n,
                only_to: won * n,
                tasks: *larger,
            };
            verdict_of(&projected, max_drop) != Verdict::CannotTell
        })
        .map(|larger| larger - tasks)
}

/// Checks a switch from `paired.base` to `paired.model`. `max_drop` is a share: 0.10 allows a
/// drop of ten percentage points. A negative allowed drop is read as zero.
pub fn check(paired: &Paired, max_drop: f64) -> SwitchCheck {
    let max_drop = max_drop.max(0.0);
    let tasks = paired.tasks();
    let split = Split {
        only_from: f64::from(paired.only_base),
        only_to: f64::from(paired.only_model),
        tasks,
    };
    let range = change_range(split.only_from, split.only_to, f64::from(tasks));
    let on_graded_tasks = if tasks == 0 {
        Verdict::CannotTell
    } else {
        verdict_of(&split, max_drop)
    };
    let change = if tasks == 0 {
        0.0
    } else {
        (split.only_to - split.only_from) / f64::from(tasks)
    };
    let check = SwitchCheck {
        from: paired.base.clone(),
        to: paired.model.clone(),
        tasks,
        from_passed: paired.both + paired.only_base,
        to_passed: paired.both + paired.only_model,
        only_from: paired.only_base,
        only_to: paired.only_model,
        unpaired: paired.unpaired,
        not_graded: paired.not_graded,
        change,
        low95: range.0,
        high95: range.1,
        max_drop,
        verdict: on_graded_tasks,
        withheld: None,
        more_tasks_needed: (on_graded_tasks == Verdict::CannotTell)
            .then(|| tasks_to_settle(paired, max_drop))
            .flatten(),
    };
    if paired.unpaired + paired.not_graded > 0 {
        check.withhold(Withheld::LeftOutTasks)
    } else {
        check
    }
}

/// "45", "9.9": whole percentage points of a share's size, with one decimal kept where the
/// whole number would equal the allowed drop, so -9.9 and -10.3 never both read as -10.
fn points(size: f64, max_drop: f64) -> String {
    let value = size * 100.0;
    let whole = value.round();
    if whole == (max_drop * 100.0).round() && (value - whole).abs() > 1e-9 {
        format!("{value:.1}")
    } else {
        format!("{whole:.0}")
    }
}

/// "45 points down", "28 points up", "0 points": one end of the range of the change.
fn moved(share: f64, max_drop: f64) -> String {
    let size = points(share.abs(), max_drop);
    match size.as_str() {
        "0" => "0 points".to_string(),
        _ if share < 0.0 => format!("{size} points down"),
        _ => format!("{size} points up"),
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

/// "is" for one, "are" for any other count.
fn is_or_are(count: u32) -> &'static str {
    if count == 1 { "is" } else { "are" }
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

    /// Holds back a "not worse" for `reason`: the verdict becomes "cannot tell". Any other
    /// verdict is kept as it is: a check never turns into OK this way.
    pub fn withhold(mut self, reason: Withheld) -> Self {
        if self.verdict == Verdict::NotWorse {
            self.verdict = Verdict::CannotTell;
            self.withheld = Some(reason);
            self.more_tasks_needed = None;
        }
        self
    }

    /// The verdict first, then the counts, what was left out and the range it rests on, one
    /// short sentence each.
    pub fn in_words(&self) -> Vec<String> {
        let mut sentences = vec![self.verdict_in_words()];
        if self.tasks > 0 {
            sentences.push(format!(
                "{} passed {} of {}. {} passed {}.",
                self.to,
                self.to_passed,
                counted(self.tasks, "task"),
                self.from,
                self.from_passed
            ));
        }
        sentences.extend(self.left_out_in_words());
        if self.tasks > 0 {
            sentences.push(self.range_in_words());
        }
        if self.verdict == Verdict::CannotTell {
            sentences.push(self.what_would_settle_it());
        }
        sentences
    }

    fn verdict_in_words(&self) -> String {
        let (from, to, allowed) = (&self.from, &self.to, drop_points(self.max_drop));
        let why = match (self.verdict, self.withheld) {
            (Verdict::NotWorse, _) => {
                return format!(
                    "OK to switch on this run: {to}'s pass rate is at most {allowed} percentage points below {from}'s."
                );
            }
            (Verdict::Worse, _) => {
                return format!(
                    "Do not switch on this run: {to}'s pass rate is more than {allowed} percentage points below {from}'s."
                );
            }
            (_, _) if self.tasks == 0 && self.not_graded > 0 => {
                "No task was graded for both.".to_string()
            }
            (_, _) if self.tasks == 0 => "No task was tried by both.".to_string(),
            (_, Some(Withheld::LeftOutTasks)) => {
                "Some tasks were left out, so this check does not say OK.".to_string()
            }
            (_, Some(Withheld::BuiltTheDataset)) => {
                format!("{to} helped build this dataset, so its result is likely too good.")
            }
            (_, Some(Withheld::RunNotFinished)) => "This run has not finished.".to_string(),
            (_, None) => format!(
                "{} too few to rule out a drop of more than {allowed} percentage points.",
                match self.tasks {
                    1 => "1 task is".to_string(),
                    tasks => format!("{tasks} tasks are"),
                }
            ),
        };
        format!("Can you switch from {from} to {to}? Not known yet. {why}")
    }

    fn left_out_in_words(&self) -> Vec<String> {
        let mut sentences = Vec::new();
        if self.unpaired > 0 {
            sentences.push(format!(
                "{} tried by only one of them {} left out.",
                counted(self.unpaired, "task"),
                is_or_are(self.unpaired)
            ));
        }
        if self.not_graded > 0 {
            sentences.push(format!(
                "{} {} left out: the sandbox or the agent program failed on a first try.",
                counted(self.not_graded, "task"),
                is_or_are(self.not_graded)
            ));
        }
        sentences
    }

    /// "Switching would very likely move the pass rate by between 45 points down and 28
    /// points up."
    fn range_in_words(&self) -> String {
        let (low, high) = (
            moved(self.low95, self.max_drop),
            moved(self.high95, self.max_drop),
        );
        let between = match (
            low.strip_suffix(" points down"),
            high.strip_suffix(" points down"),
        ) {
            (Some(most), Some(least)) => format!("between {most} and {least} points down"),
            _ => match (
                low.strip_suffix(" points up"),
                high.strip_suffix(" points up"),
            ) {
                (Some(least), Some(most)) => format!("between {least} and {most} points up"),
                _ => format!("between {low} and {high}"),
            },
        };
        format!("Switching would very likely move the pass rate by {between}.")
    }

    fn what_would_settle_it(&self) -> String {
        match (self.tasks, self.withheld, self.more_tasks_needed) {
            (0, _, _) => "Run both models on the same tasks, then check again.".to_string(),
            (_, Some(Withheld::LeftOutTasks), _) => {
                "Run the left-out tasks again on both models, then check again.".to_string()
            }
            (_, Some(Withheld::BuiltTheDataset), _) => {
                "Build the dataset with another model, then run it again.".to_string()
            }
            (_, Some(Withheld::RunNotFinished), _) => {
                "Check again when the run has finished.".to_string()
            }
            (_, None, Some(more)) => format!(
                "Test about {} before deciding. This guess assumes later tasks go like these.",
                counted(more, "more task")
            ),
            (_, None, None) => format!(
                "The drop seen here sits right at your {}-point limit, so more tasks may still give no clear answer. Decide whether a drop this size is acceptable.",
                drop_points(self.max_drop)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired::{compare, tests::run};
    use crate::report::fixtures::{infra_failed, rec};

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
    fn thirty_six_tasks_in_agreement_rule_out_a_ten_point_drop_and_thirty_five_do_not() {
        let enough = switch(36, 0, 0);
        close(enough.low95, -0.0729);
        assert_eq!(enough.verdict, Verdict::NotWorse);
        assert_eq!(enough.exit_code(), EXIT_NOT_WORSE);
        assert_eq!(enough.more_tasks_needed, None);
        let short = switch(35, 0, 0);
        // The range alone is inside the ten points; the guard is not passed.
        close(short.low95, -0.0749);
        assert_eq!(short.verdict, Verdict::CannotTell);
        assert_eq!(short.exit_code(), EXIT_CANNOT_TELL);
        assert_eq!(short.more_tasks_needed, Some(1));
        assert_eq!(
            short.in_words()[3],
            "Test about 1 more task before deciding. This guess assumes later tasks go like these."
        );
    }

    #[test]
    fn the_guard_stops_an_ok_that_the_range_alone_would_give() {
        // 26 tasks in agreement: the range is ±9.9 points, inside the ten allowed, but 26
        // tasks with no loss come up 6.5 times in 100 at a true drop of ten points.
        let agreeing = switch(26, 0, 0);
        close(agreeing.low95, -0.0990);
        assert_eq!(agreeing.verdict, Verdict::CannotTell);
        assert_eq!(agreeing.more_tasks_needed, Some(10));
        // One decimal where the whole number would equal the allowed drop.
        assert_eq!(
            agreeing.in_words()[2],
            "Switching would very likely move the pass rate by between 9.9 points down and 9.9 points up."
        );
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
                "Do not switch on this run: flint's pass rate is more than 10 percentage points below claude's.",
                "flint passed 12 of 20 tasks. claude passed 20.",
                "Switching would very likely move the pass rate by between 60 and 13 points down.",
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
                "Can you switch from claude to flint? Not known yet. 10 tasks are too few to rule out a drop of more than 10 percentage points.",
                "flint passed 8 of 10 tasks. claude passed 9.",
                "Switching would very likely move the pass rate by between 45 points down and 28 points up.",
                "The drop seen here sits right at your 10-point limit, so more tasks may still give no clear answer. Decide whether a drop this size is acceptable.",
            ]
        );
        let agreeing = switch(10, 0, 0);
        assert_eq!(agreeing.more_tasks_needed, Some(26));
        assert_eq!(
            agreeing.in_words()[3],
            "Test about 26 more tasks before deciding. This guess assumes later tasks go like these."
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
            "OK to switch on this run: flint's pass rate is at most 10 percentage points below claude's."
        );
        assert_eq!(
            better.in_words()[2],
            "Switching would very likely move the pass rate by between 2 points down and 25 points up."
        );
        let nothing = switch(0, 0, 0);
        assert_eq!(nothing.verdict, Verdict::CannotTell);
        assert_eq!(nothing.more_tasks_needed, None);
        assert_eq!(
            nothing.in_words(),
            vec![
                "Can you switch from claude to flint? Not known yet. No task was tried by both.",
                "Run both models on the same tasks, then check again.",
            ]
        );
    }

    #[test]
    fn nothing_graded_is_never_ok() {
        // Every first try of both models was lost to the sandbox: 26 "agreeing" failures.
        let lost: Vec<_> = (0..26)
            .flat_map(|i| {
                let task = format!("t{i:02}");
                [
                    infra_failed(&task, "claude", 1),
                    infra_failed(&task, "flint", 1),
                ]
            })
            .collect();
        let none = check(&compare(&lost, "claude", "flint"), TEN_POINTS);
        assert_eq!(none.verdict, Verdict::CannotTell);
        assert_eq!(none.exit_code(), EXIT_CANNOT_TELL);
        assert_eq!((none.tasks, none.not_graded), (0, 26));
        assert_eq!(
            none.in_words(),
            vec![
                "Can you switch from claude to flint? Not known yet. No task was graded for both.",
                "26 tasks are left out: the sandbox or the agent program failed on a first try.",
                "Run both models on the same tasks, then check again.",
            ]
        );
    }

    #[test]
    fn tasks_left_out_hold_back_an_ok_and_are_counted() {
        // 40 tasks both passed, then 14 only the current model ran, and one task whose first
        // try the sandbox lost.
        let mut records = run("claude", "flint", &[(true, true); 40]);
        records.extend((40..54).map(|i| rec(&format!("t{i:02}"), "claude", true, 4.0)));
        records.push(rec("t99", "claude", true, 4.0));
        records.push(infra_failed("t99", "flint", 1));
        let held = check(&compare(&records, "claude", "flint"), TEN_POINTS);
        assert_eq!((held.unpaired, held.not_graded), (14, 1));
        assert_eq!(held.verdict, Verdict::CannotTell);
        assert_eq!(held.withheld, Some(Withheld::LeftOutTasks));
        assert_eq!(held.more_tasks_needed, None);
        assert_eq!(
            held.in_words(),
            vec![
                "Can you switch from claude to flint? Not known yet. Some tasks were left out, so this check does not say OK.",
                "flint passed 40 of 40 tasks. claude passed 40.",
                "14 tasks tried by only one of them are left out.",
                "1 task is left out: the sandbox or the agent program failed on a first try.",
                "Switching would very likely move the pass rate by between 7 points down and 7 points up.",
                "Run the left-out tasks again on both models, then check again.",
            ]
        );
        // A worse verdict stands: holding back only ever removes an OK.
        let mut losing = run("claude", "flint", &[(true, false); 20]);
        losing.push(rec("extra", "claude", true, 4.0));
        let worse = check(&compare(&losing, "claude", "flint"), TEN_POINTS);
        assert_eq!((worse.verdict, worse.withheld), (Verdict::Worse, None));
    }

    #[test]
    fn a_caller_can_hold_back_an_ok_for_its_own_reason() {
        let built = switch(40, 1, 6).withhold(Withheld::BuiltTheDataset);
        assert_eq!(built.verdict, Verdict::CannotTell);
        assert_eq!(
            built.in_words()[0],
            "Can you switch from claude to flint? Not known yet. flint helped build this dataset, so its result is likely too good."
        );
        let unfinished = switch(40, 1, 6).withhold(Withheld::RunNotFinished);
        assert_eq!(
            unfinished.in_words().last().map(String::as_str),
            Some("Check again when the run has finished.")
        );
        let worse = switch(20, 8, 0).withhold(Withheld::RunNotFinished);
        assert_eq!((worse.verdict, worse.withheld), (Verdict::Worse, None));
    }

    #[test]
    fn the_allowed_drop_moves_the_verdict_and_is_never_negative() {
        let paired = compare(
            &run("claude", "flint", &[(true, true); 36]),
            "claude",
            "flint",
        );
        assert_eq!(check(&paired, 0.10).verdict, Verdict::NotWorse);
        assert_eq!(check(&paired, 0.05).verdict, Verdict::CannotTell);
        assert_eq!(check(&paired, -0.5).max_drop, 0.0);
        assert_eq!(drop_points(0.025), "2.5");
        assert_eq!(moved(-0.004, TEN_POINTS), "0 points");
        assert_eq!(moved(-0.103, TEN_POINTS), "10.3 points down");
        assert_eq!(moved(0.28, TEN_POINTS), "28 points up");
    }
}
