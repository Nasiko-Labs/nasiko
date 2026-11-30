//! Two models on the same tasks: which tasks flipped, and in which direction.
//!
//! A net figure ("3 points lower") hides flips: a model can lose five tasks and win four. So a
//! comparison keeps both directions with their task ids, and then asks one question of them:
//! could a split this uneven come from chance alone?
//!
//! That question is answered with the exact two-sided sign test on the tasks where the two
//! differ (McNemar's exact test). Tasks both passed or both failed say nothing about which is
//! better, so they are left out of the test. It makes no assumption about the size of the
//! sample, which matters here: a run has tens of tasks, not thousands.
//!
//! A task counts once, by its first attempt ([`report::first_attempt_outcomes`]), as in every
//! rate of the report. Further attempts of a task are not further tasks. A task whose first
//! attempt was not graded for either model (the sandbox or the agent program failed) is left
//! out and counted: two lost attempts are not two models that agree.
//!
//! When a report compares several pairs, each pair must clear a stricter bar: the usual one in
//! twenty divided by the number of pairs (Bonferroni). Otherwise, with enough pairs, one would
//! look like a real difference by chance alone.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::report::{self, AttemptRecord};

/// A split is called a real difference when chance alone would give one this uneven less
/// often than this: the usual one in twenty, for a single pair.
pub const CHANCE_LIMIT: f64 = 0.05;

/// Fewest differing tasks with which the sign test can ever fall under [`CHANCE_LIMIT`]: six,
/// all one way, gives 0.03125. Five, all one way, gives 0.0625.
pub const MIN_DIFFERING_TASKS: u32 = 6;

/// Fewest differing tasks with which the sign test can ever fall under `limit`: the smallest
/// `n` with 2 / 2ⁿ below it. For [`CHANCE_LIMIT`] this is [`MIN_DIFFERING_TASKS`].
pub fn fewest_differing_tasks(limit: f64) -> u32 {
    (1..=u32::BITS)
        .find(|n| 2.0 / 2f64.powi(*n as i32) < limit)
        .unwrap_or(u32::BITS)
}

/// One model against another on the tasks both attempted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paired {
    /// The model compared against: the run's control when it has one.
    pub base: String,
    pub model: String,
    /// Tasks both passed.
    pub both: u32,
    /// Tasks only `base` passed, and their ids, sorted.
    pub only_base: u32,
    pub only_base_tasks: Vec<String>,
    /// Tasks only `model` passed, and their ids, sorted.
    pub only_model: u32,
    pub only_model_tasks: Vec<String>,
    /// Tasks neither passed.
    pub neither: u32,
    /// Tasks only one of the two attempted; left out of everything above.
    pub unpaired: u32,
    /// Tasks both attempted whose first attempt was not graded for at least one of them
    /// ([`report::was_graded`]); left out of everything above.
    pub not_graded: u32,
    /// How often chance alone would give a split at least this uneven, were the two equally
    /// good ([`sign_test`]). `None` when no task differs: there is no split to test.
    pub chance: Option<f64>,
    /// The bar `chance` must fall under to call the split a real difference:
    /// [`CHANCE_LIMIT`], divided by the number of pairs when a report compares several.
    pub chance_limit: f64,
}

impl Paired {
    /// Tasks both attempted.
    pub fn tasks(&self) -> u32 {
        self.both + self.only_base + self.only_model + self.neither
    }

    /// Tasks one passed and the other did not.
    pub fn differing(&self) -> u32 {
        self.only_base + self.only_model
    }

    /// Whether the split is too uneven to put down to chance.
    pub fn told_apart(&self) -> bool {
        self.chance.is_some_and(|chance| chance < self.chance_limit)
    }

    /// The comparison for a reader who is not a statistician.
    pub fn in_words(&self) -> String {
        let (model, base) = (&self.model, &self.base);
        if self.tasks() == 0 && self.not_graded > 0 {
            return format!("No task was graded for both {model} and {base}.");
        }
        if self.tasks() == 0 {
            return format!("No task was tried by both {model} and {base}.");
        }
        let Some(chance) = self.chance else {
            return format!(
                "{model} and {base} passed and failed exactly the same tasks. That alone does not show they are equally good."
            );
        };
        let split = format!(
            "{model} passed {} that {base} failed. {base} passed {} that {model} failed.",
            report::counted(self.only_model, "task"),
            report::counted(self.only_base, "task"),
        );
        let how_often = how_often_by_chance(chance, self.chance_limit);
        if self.told_apart() {
            let better = if self.only_model > self.only_base {
                model
            } else {
                base
            };
            return format!(
                "{split} {how_often} So {better} is very likely better on tasks like these."
            );
        }
        format!(
            "{split} {how_often} So this run cannot tell the two apart.{}",
            self.why_not_settled(chance)
        )
    }

    /// Why a split that is not told apart could not be, when that is not plain from its size.
    fn why_not_settled(&self, chance: f64) -> String {
        let fewest = fewest_differing_tasks(self.chance_limit);
        if self.differing() < fewest {
            format!(
                " The two differ on fewer than {fewest} tasks. That is never enough to pick a winner."
            )
        } else if chance < CHANCE_LIMIT {
            " Several pairs are compared here, so a gap this rare can still come from chance."
                .to_string()
        } else {
            String::new()
        }
    }
}

/// "If the two models were equally good, a gap this big would still show up about 13 times in
/// 100.", for a chance between 0 and 1. Next to the bar it is held against (`limit`), one
/// decimal is kept, so 4.9 and 5.2 never both read as 5.
fn how_often_by_chance(chance: f64, limit: f64) -> String {
    let in_100 = chance * 100.0;
    let how_often = if in_100.round() == (limit * 100.0).round() {
        format!("about {in_100:.1} times in 100")
    } else {
        match in_100.round() as u32 {
            0 => "less than 1 time in 100".to_string(),
            1 => "about 1 time in 100".to_string(),
            100 => "almost every time".to_string(),
            times => format!("about {times} times in 100"),
        }
    };
    format!("If the two models were equally good, a gap this big would still show up {how_often}.")
}

/// The exact two-sided sign test: how often would `a + b` fair coin tosses come out at least
/// as uneven as `a` against `b`? This is McNemar's exact test when `a` and `b` are the tasks
/// only one model and only the other passed.
///
/// With n = a + b and k the smaller of the two, it is 2 · (C(n,0) + … + C(n,k)) / 2ⁿ, at most
/// 1. Worked by hand:
///
/// * 6 against 0: 2 · 1 / 64 = 0.03125
/// * 5 against 0: 2 · 1 / 32 = 0.0625
/// * 7 against 1: 2 · (1 + 8) / 256 = 0.0703125
/// * 10 against 2: 2 · (1 + 12 + 66) / 4096 = 0.03857421875
/// * 3 against 2: 2 · (1 + 5 + 10) / 32 = 1
///
/// `None` when both are zero: there is nothing to test.
pub fn sign_test(a: u32, b: u32) -> Option<f64> {
    let (n, k) = (a + b, a.min(b));
    if n == 0 {
        return None;
    }
    // Each term C(n,i) / 2ⁿ is built from the one before, in logarithms, so that a large n
    // neither overflows the binomial nor underflows the power of two.
    let mut log_term = -f64::from(n) * std::f64::consts::LN_2;
    let mut tail = log_term.exp();
    for i in 0..k {
        log_term += f64::from(n - i).ln() - f64::from(i + 1).ln();
        tail += log_term.exp();
    }
    Some((2.0 * tail).min(1.0))
}

/// `model` against `base` on the tasks both attempted, each task counted by its first attempt.
/// Tasks only one attempted, and tasks whose first attempt was not graded for either, are
/// counted and left out.
pub fn compare(records: &[AttemptRecord], base: &str, model: &str) -> Paired {
    let base_results = report::first_attempt_outcomes(records, base);
    let model_results = report::first_attempt_outcomes(records, model);
    let mut paired = Paired {
        base: base.to_string(),
        model: model.to_string(),
        both: 0,
        only_base: 0,
        only_base_tasks: Vec::new(),
        only_model: 0,
        only_model_tasks: Vec::new(),
        neither: 0,
        unpaired: 0,
        not_graded: 0,
        chance: None,
        chance_limit: CHANCE_LIMIT,
    };
    for (task, base_passed) in &base_results {
        match (*base_passed, model_results.get(task).copied()) {
            (_, None) => paired.unpaired += 1,
            (None, Some(_)) | (Some(_), Some(None)) => paired.not_graded += 1,
            (Some(true), Some(Some(true))) => paired.both += 1,
            (Some(false), Some(Some(false))) => paired.neither += 1,
            (Some(true), Some(Some(false))) => paired.only_base_tasks.push(task.clone()),
            (Some(false), Some(Some(true))) => paired.only_model_tasks.push(task.clone()),
        }
    }
    paired.unpaired += only_in(&model_results, &base_results);
    paired.only_base = paired.only_base_tasks.len() as u32;
    paired.only_model = paired.only_model_tasks.len() as u32;
    paired.chance = sign_test(paired.only_base, paired.only_model);
    paired
}

/// How many tasks `results` holds that `others` does not.
fn only_in<T>(results: &BTreeMap<String, T>, others: &BTreeMap<String, T>) -> u32 {
    results
        .keys()
        .filter(|task| !others.contains_key(*task))
        .count() as u32
}

/// The comparisons a report shows: every other model against the control. Without a control
/// (or when the control has no attempt in the run), every pair of models once, the first by
/// name as the base. With several pairs, each is held to [`CHANCE_LIMIT`] divided by their
/// number.
pub fn comparisons(records: &[AttemptRecord], control: Option<&str>) -> Vec<Paired> {
    let mut models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
    models.sort();
    models.dedup();
    let mut pairs: Vec<Paired> = match control.filter(|control| models.contains(control)) {
        Some(control) => models
            .iter()
            .filter(|model| **model != control)
            .map(|model| compare(records, control, model))
            .collect(),
        None => models
            .iter()
            .enumerate()
            .flat_map(|(i, base)| models[i + 1..].iter().map(move |model| (*base, *model)))
            .map(|(base, model)| compare(records, base, model))
            .collect(),
    };
    let limit = CHANCE_LIMIT / pairs.len().max(1) as f64;
    for pair in &mut pairs {
        pair.chance_limit = limit;
    }
    pairs
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::report::fixtures::{nth, rec};

    /// `base` and `model` on tasks `t0, t1, …`: one pair of outcomes per task.
    pub(crate) fn run(base: &str, model: &str, outcomes: &[(bool, bool)]) -> Vec<AttemptRecord> {
        outcomes
            .iter()
            .enumerate()
            .flat_map(|(i, (base_passed, model_passed))| {
                let task = format!("t{i:02}");
                [
                    rec(&task, base, *base_passed, 4.0),
                    rec(&task, model, *model_passed, 1.0),
                ]
            })
            .collect()
    }

    #[test]
    fn the_sign_test_matches_vectors_worked_by_hand() {
        let close = |a: u32, b: u32, expected: f64| {
            let got = sign_test(a, b).expect("a split");
            assert!((got - expected).abs() < 1e-12, "{a} v {b}: {got}");
        };
        close(6, 0, 0.03125);
        close(0, 6, 0.03125);
        close(5, 0, 0.0625);
        close(7, 1, 0.0703125);
        close(10, 2, 0.038_574_218_75);
        close(3, 2, 1.0);
        close(1, 1, 1.0);
        assert_eq!(sign_test(0, 0), None);
        // A large split gives a number, not NaN or a panic: 2 / 2²⁰⁰⁰ is below the smallest
        // float, so it is 0.
        let lopsided = sign_test(2000, 0).expect("a split");
        assert_eq!(lopsided, 0.0);
        close(2000, 2000, 1.0);
        assert_eq!(fewest_differing_tasks(CHANCE_LIMIT), MIN_DIFFERING_TASKS);
        // Three pairs: each needs 2 / 2ⁿ under 0.05 / 3, so 7 differing tasks.
        assert_eq!(fewest_differing_tasks(CHANCE_LIMIT / 3.0), 7);
    }

    #[test]
    fn flips_are_counted_in_both_directions_with_their_tasks() {
        let records = run(
            "claude",
            "flint",
            &[
                (true, true),
                (true, false),
                (false, true),
                (false, false),
                (true, false),
            ],
        );
        let paired = compare(&records, "claude", "flint");
        assert_eq!(
            (
                paired.both,
                paired.only_base,
                paired.only_model,
                paired.neither
            ),
            (1, 2, 1, 1)
        );
        assert_eq!(paired.only_base_tasks, vec!["t01", "t04"]);
        assert_eq!(paired.only_model_tasks, vec!["t02"]);
        assert_eq!((paired.tasks(), paired.differing()), (5, 3));
        assert_eq!(paired.chance, Some(1.0));
        assert!(!paired.told_apart());
        assert_eq!(
            paired.in_words(),
            "flint passed 1 task that claude failed. claude passed 2 tasks that flint failed. If the two models were equally good, a gap this big would still show up almost every time. So this run cannot tell the two apart. The two differ on fewer than 6 tasks. That is never enough to pick a winner."
        );
    }

    #[test]
    fn six_flips_one_way_tell_two_models_apart_and_five_do_not() {
        let six = run("claude", "flint", &[(true, false); 6]);
        let paired = compare(&six, "claude", "flint");
        assert!(paired.told_apart());
        assert_eq!(
            paired.in_words(),
            "flint passed 0 tasks that claude failed. claude passed 6 tasks that flint failed. If the two models were equally good, a gap this big would still show up about 3 times in 100. So claude is very likely better on tasks like these."
        );
        let five = run("claude", "flint", &[(false, true); 5]);
        let paired = compare(&five, "claude", "flint");
        assert!(!paired.told_apart());
        assert!(
            paired
                .in_words()
                .ends_with("about 6 times in 100. So this run cannot tell the two apart. The two differ on fewer than 6 tasks. That is never enough to pick a winner."),
            "{}",
            paired.in_words()
        );
    }

    #[test]
    fn next_to_the_bar_one_decimal_keeps_opposite_answers_apart() {
        // 13 against 4 gives 0.0490 and 16 against 6 gives 0.0525: both round to 5.
        let mut lopsided = vec![(true, false); 13];
        lopsided.extend(vec![(false, true); 4]);
        let under = compare(&run("claude", "flint", &lopsided), "claude", "flint");
        assert!(under.told_apart());
        assert!(
            under
                .in_words()
                .contains("about 4.9 times in 100. So claude is very likely better"),
            "{}",
            under.in_words()
        );
        let mut closer = vec![(true, false); 16];
        closer.extend(vec![(false, true); 6]);
        let over = compare(&run("claude", "flint", &closer), "claude", "flint");
        assert!(!over.told_apart());
        assert!(
            over.in_words()
                .contains("about 5.2 times in 100. So this run cannot tell"),
            "{}",
            over.in_words()
        );
    }

    #[test]
    fn a_task_lost_to_the_sandbox_on_either_side_is_left_out_not_counted_as_agreement() {
        use crate::report::fixtures::infra_failed;
        let mut records = run("claude", "flint", &[(true, true), (false, true)]);
        for task in ["x", "y"] {
            records.push(infra_failed(task, "claude", 1));
            records.push(infra_failed(task, "flint", 1));
        }
        // Only the control lost this one; flint passed it.
        records.push(infra_failed("z", "claude", 1));
        records.push(rec("z", "flint", true, 1.0));
        let paired = compare(&records, "claude", "flint");
        assert_eq!(paired.not_graded, 3);
        assert_eq!((paired.tasks(), paired.neither), (2, 0));
        let lost: Vec<AttemptRecord> = ["x", "y"]
            .iter()
            .flat_map(|task| {
                [
                    infra_failed(task, "claude", 1),
                    infra_failed(task, "flint", 1),
                ]
            })
            .collect();
        let nothing = compare(&lost, "claude", "flint");
        assert_eq!((nothing.tasks(), nothing.not_graded), (0, 2));
        assert_eq!(
            nothing.in_words(),
            "No task was graded for both flint and claude."
        );
    }

    #[test]
    fn several_pairs_must_each_clear_a_stricter_bar() {
        // Nine flips against one clear one in twenty (0.039) but not one in twenty shared by
        // three pairs (0.017).
        let mut outcomes = vec![(true, false); 9];
        outcomes.push((false, true));
        let mut records = run("claude", "flint", &outcomes);
        for other in ["glm", "kimi"] {
            records.extend((0..10).map(|i| rec(&format!("t{i:02}"), other, true, 1.0)));
        }
        let pairs = comparisons(&records, Some("claude"));
        assert_eq!(pairs.len(), 3);
        let flint = &pairs[0];
        assert!((flint.chance_limit - CHANCE_LIMIT / 3.0).abs() < 1e-12);
        assert!(!flint.told_apart());
        assert!(
            flint.in_words().ends_with(
                "So this run cannot tell the two apart. Several pairs are compared here, so a gap this rare can still come from chance."
            ),
            "{}",
            flint.in_words()
        );
        assert!(compare(&records, "claude", "flint").told_apart());
    }

    #[test]
    fn the_same_results_show_no_difference_and_no_test() {
        let records = run("claude", "flint", &[(true, true), (false, false)]);
        let paired = compare(&records, "claude", "flint");
        assert_eq!(paired.chance, None);
        assert_eq!(
            paired.in_words(),
            "flint and claude passed and failed exactly the same tasks. That alone does not show they are equally good."
        );
    }

    #[test]
    fn a_task_counts_by_its_first_attempt_and_unshared_tasks_are_left_out() {
        let records = vec![
            nth("a", "claude", 1, true),
            nth("a", "claude", 2, false),
            // flint's first attempt failed; its later pass does not make the task a pass.
            nth("a", "flint", 1, false),
            nth("a", "flint", 2, true),
            nth("b", "claude", 1, true),
            nth("c", "flint", 1, true),
        ];
        let paired = compare(&records, "claude", "flint");
        assert_eq!((paired.only_base, paired.only_model), (1, 0));
        assert_eq!(paired.only_base_tasks, vec!["a"]);
        assert_eq!(paired.unpaired, 2);
        assert_eq!(paired.tasks(), 1);
        let none = compare(&records[4..], "claude", "flint");
        assert_eq!(
            none.in_words(),
            "No task was tried by both flint and claude."
        );
    }

    #[test]
    fn every_model_is_compared_with_the_control_or_with_each_other() {
        let mut records = run("claude", "flint", &[(true, false)]);
        records.push(rec("t00", "glm", true, 1.0));
        assert_eq!(comparisons(&records, Some("claude"))[0].chance_limit, 0.025);
        let pairs = |control| -> Vec<(String, String)> {
            comparisons(&records, control)
                .into_iter()
                .map(|p| (p.base, p.model))
                .collect()
        };
        let named = |pairs: &[(&str, &str)]| -> Vec<(String, String)> {
            pairs
                .iter()
                .map(|(base, model)| (base.to_string(), model.to_string()))
                .collect()
        };
        assert_eq!(
            pairs(Some("claude")),
            named(&[("claude", "flint"), ("claude", "glm")])
        );
        let every_pair = named(&[("claude", "flint"), ("claude", "glm"), ("flint", "glm")]);
        assert_eq!(pairs(None), every_pair);
        assert_eq!(pairs(Some("absent")), every_pair);
    }
}
