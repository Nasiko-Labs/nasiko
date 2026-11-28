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
//! A task counts once, by its first attempt ([`report::first_attempt_results`]), as in every
//! rate of the report. Further attempts of a task are not further tasks.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::report::{self, AttemptRecord};

/// A split is called a real difference when chance alone would give one this uneven less
/// often than this: the usual one in twenty.
pub const CHANCE_LIMIT: f64 = 0.05;

/// Fewest differing tasks with which the sign test can ever fall under [`CHANCE_LIMIT`]: six,
/// all one way, gives 0.03125. Five, all one way, gives 0.0625.
pub const MIN_DIFFERING_TASKS: u32 = 6;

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
    /// How often chance alone would give a split at least this uneven, were the two equally
    /// good ([`sign_test`]). `None` when no task differs: there is no split to test.
    pub chance: Option<f64>,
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
        self.chance.is_some_and(|chance| chance < CHANCE_LIMIT)
    }

    /// The comparison for a reader who is not a statistician.
    pub fn in_words(&self) -> String {
        let (model, base) = (&self.model, &self.base);
        if self.tasks() == 0 {
            return format!("No task was tried by both {model} and {base}.");
        }
        let Some(chance) = self.chance else {
            return format!(
                "{model} and {base} passed the same tasks and failed the same tasks. This run shows no difference between them."
            );
        };
        let split = format!(
            "{model} passed {} that {base} failed. {base} passed {} that {model} failed.",
            report::counted(self.only_model, "task"),
            report::counted(self.only_base, "task"),
        );
        if self.told_apart() {
            let better = if self.only_model > self.only_base {
                model
            } else {
                base
            };
            return format!(
                "{split} {} So {better} is very likely better on tasks like these.",
                how_often_by_chance(chance)
            );
        }
        let too_few = if self.differing() < MIN_DIFFERING_TASKS {
            format!(
                " With fewer than {MIN_DIFFERING_TASKS} tasks that differ, no split can settle it."
            )
        } else {
            String::new()
        };
        format!(
            "{split} {} So this run cannot tell the two apart.{too_few}",
            how_often_by_chance(chance)
        )
    }
}

/// "Chance alone would give a split this uneven about 3 times in 100.", for a chance between
/// 0 and 1.
fn how_often_by_chance(chance: f64) -> String {
    let how_often = match (chance * 100.0).round() as u32 {
        0 => "less than 1 time in 100".to_string(),
        1 => "about 1 time in 100".to_string(),
        100 => "almost every time".to_string(),
        times => format!("about {times} times in 100"),
    };
    format!("Chance alone would give a split this uneven {how_often}.")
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
pub fn compare(records: &[AttemptRecord], base: &str, model: &str) -> Paired {
    let base_results = report::first_attempt_results(records, base);
    let model_results = report::first_attempt_results(records, model);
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
        chance: None,
    };
    for (task, base_passed) in &base_results {
        match (base_passed, model_results.get(task)) {
            (_, None) => paired.unpaired += 1,
            (true, Some(true)) => paired.both += 1,
            (false, Some(false)) => paired.neither += 1,
            (true, Some(false)) => paired.only_base_tasks.push(task.clone()),
            (false, Some(true)) => paired.only_model_tasks.push(task.clone()),
        }
    }
    paired.unpaired += only_in(&model_results, &base_results);
    paired.only_base = paired.only_base_tasks.len() as u32;
    paired.only_model = paired.only_model_tasks.len() as u32;
    paired.chance = sign_test(paired.only_base, paired.only_model);
    paired
}

/// How many tasks `results` holds that `others` does not.
fn only_in(results: &BTreeMap<String, bool>, others: &BTreeMap<String, bool>) -> u32 {
    results
        .keys()
        .filter(|task| !others.contains_key(*task))
        .count() as u32
}

/// The comparisons a report shows: every other model against the control. Without a control
/// (or when the control has no attempt in the run), every pair of models once, the first by
/// name as the base.
pub fn comparisons(records: &[AttemptRecord], control: Option<&str>) -> Vec<Paired> {
    let mut models: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
    models.sort();
    models.dedup();
    match control.filter(|control| models.contains(control)) {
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
    }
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
        // A large split neither overflows nor underflows.
        let lopsided = sign_test(2000, 0).expect("a split");
        assert!((0.0..1e-300).contains(&lopsided), "{lopsided}");
        close(2000, 2000, 1.0);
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
            "flint passed 1 task that claude failed. claude passed 2 tasks that flint failed. Chance alone would give a split this uneven almost every time. So this run cannot tell the two apart. With fewer than 6 tasks that differ, no split can settle it."
        );
    }

    #[test]
    fn six_flips_one_way_tell_two_models_apart_and_five_do_not() {
        let six = run("claude", "flint", &[(true, false); 6]);
        let paired = compare(&six, "claude", "flint");
        assert!(paired.told_apart());
        assert_eq!(
            paired.in_words(),
            "flint passed 0 tasks that claude failed. claude passed 6 tasks that flint failed. Chance alone would give a split this uneven about 3 times in 100. So claude is very likely better on tasks like these."
        );
        let five = run("claude", "flint", &[(false, true); 5]);
        let paired = compare(&five, "claude", "flint");
        assert!(!paired.told_apart());
        assert!(
            paired
                .in_words()
                .ends_with("about 6 times in 100. So this run cannot tell the two apart. With fewer than 6 tasks that differ, no split can settle it."),
            "{}",
            paired.in_words()
        );
    }

    #[test]
    fn the_same_results_show_no_difference_and_no_test() {
        let records = run("claude", "flint", &[(true, true), (false, false)]);
        let paired = compare(&records, "claude", "flint");
        assert_eq!(paired.chance, None);
        assert_eq!(
            paired.in_words(),
            "flint and claude passed the same tasks and failed the same tasks. This run shows no difference between them."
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
