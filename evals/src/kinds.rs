//! Results by kind of task: how each model did on small, medium and large fixes, and on each
//! part of the code base.
//!
//! A team rarely asks "is this model good". It asks "can it take the small fixes" or "can it
//! work in this crate". The kinds here are fixed rules over the real fix of a task (its gold
//! patch), set before any result is looked at, so a kind is never drawn around a good number:
//!
//! * **Size** ([`fix_size`]): *small* is one file and at most [`SMALL_MAX_LINES`] changed
//!   lines; *large* is more than [`LARGE_OVER_FILES`] files or more than [`LARGE_OVER_LINES`]
//!   changed lines; *medium* is everything between. Changed lines are added plus removed.
//! * **Part of the code base** ([`fix_area`]): the top-level directory of the file, which in
//!   a workspace is the crate. Inside a top-level `src` the directory below it is used
//!   (`src/uri`), because in a single crate every file is under `src`. A fix that spans
//!   several parts belongs to the one that holds most of its changed lines.
//!
//! Lock files are left out of both, as in [`crate::scope`]. A task counts once, by its first
//! attempt. A kind with fewer than [`MIN_TASKS`] tasks is still shown, marked as too few to
//! rely on, and gets no recommendation.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::diff::{self, FileDiff, LineKind};
use crate::paired;
use crate::report::{self, AttemptRecord, Rate, rate};
use crate::scope::BUILD_FILES;
use crate::switch::{self, Verdict};

/// Most changed lines of a small fix.
pub const SMALL_MAX_LINES: u32 = 15;

/// A fix of more changed lines than this is large.
pub const LARGE_OVER_LINES: u32 = 100;

/// A fix of more files than this is large.
pub const LARGE_OVER_FILES: u32 = 3;

/// Fewest tasks of a kind before its rate is relied on.
pub const MIN_TASKS: u32 = 5;

/// The area of a file that sits in no directory.
pub const TOP_LEVEL: &str = "(top level)";

/// The directory inside which the next directory down names the area.
const SOURCE_ROOT: &str = "src";

/// How large the real fix of a task is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixSize {
    Small,
    Medium,
    Large,
}

impl std::fmt::Display for FixSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Small => "small",
            Self::Medium => "medium",
            Self::Large => "large",
        })
    }
}

/// The kinds of one task. `None` where its real fix names no file that counts.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskKinds {
    pub size: Option<FixSize>,
    pub area: Option<String>,
}

/// The kinds of the task whose real fix is `fix`.
pub fn of_fix(fix: &[FileDiff]) -> TaskKinds {
    TaskKinds {
        size: fix_size(fix),
        area: fix_area(fix),
    }
}

fn counted_files(fix: &[FileDiff]) -> impl Iterator<Item = &FileDiff> {
    fix.iter().filter(|file| {
        let name = file.path().rsplit('/').next().unwrap_or_default();
        !file.path().is_empty() && !BUILD_FILES.contains(&name)
    })
}

/// Added plus removed lines of one file's diff.
fn changed_lines(file: &FileDiff) -> u32 {
    diff::hunks(file)
        .iter()
        .flat_map(|hunk| &hunk.lines)
        .filter(|(kind, _)| *kind != LineKind::Context)
        .count() as u32
}

/// The size of a real fix by the thresholds above; `None` when it names no counted file.
pub fn fix_size(fix: &[FileDiff]) -> Option<FixSize> {
    let files = counted_files(fix).count() as u32;
    let lines: u32 = counted_files(fix).map(changed_lines).sum();
    match (files, lines) {
        (0, _) => None,
        (files, lines) if files > LARGE_OVER_FILES || lines > LARGE_OVER_LINES => {
            Some(FixSize::Large)
        }
        (1, lines) if lines <= SMALL_MAX_LINES => Some(FixSize::Small),
        _ => Some(FixSize::Medium),
    }
}

/// The part of the code base one path belongs to.
fn area_of(path: &str) -> String {
    let mut parts = path.split('/');
    let (first, second, third) = (parts.next(), parts.next(), parts.next());
    match (first, second, third) {
        (Some(_), None, _) | (None, _, _) => TOP_LEVEL.to_string(),
        (Some(SOURCE_ROOT), Some(below), Some(_)) => format!("{SOURCE_ROOT}/{below}"),
        (Some(top), _, _) => top.to_string(),
    }
}

/// The part of the code base a real fix touches: where most of its changed lines are, the
/// first by name when two parts hold as many. `None` when it names no counted file.
pub fn fix_area(fix: &[FileDiff]) -> Option<String> {
    let mut lines_by_area: BTreeMap<String, u32> = BTreeMap::new();
    for file in counted_files(fix) {
        *lines_by_area.entry(area_of(file.path())).or_default() += changed_lines(file);
    }
    let most = lines_by_area.values().copied().max()?;
    lines_by_area
        .into_iter()
        .find(|(_, lines)| *lines == most)
        .map(|(area, _)| area)
}

/// One model on the tasks of one kind.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindCell {
    pub model: String,
    /// Tasks of this kind the model passed, each counted by its first attempt.
    pub resolved: Rate,
    /// Whether `resolved` rests on fewer than [`MIN_TASKS`] tasks.
    pub too_few: bool,
    /// Mean cost of one of its attempts on these tasks. `None` when an attempt has no price:
    /// a mean over the priced ones only would rank models on part of what they cost.
    pub mean_cost_usd: Option<f64>,
}

/// What a kind's results allow saying about which model to use for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Advice {
    /// Only one model ran tasks of this kind.
    OneModel,
    /// Fewer than [`MIN_TASKS`] tasks, for the kind or for one of the models.
    TooFewTasks,
    /// These models have an attempt without a price, so "cheapest" cannot be said.
    CostUnknown { models: Vec<String> },
    /// The best model is also the cheapest, and the sign test tells it apart from every other
    /// model.
    BestCostsLeast { best: String },
    /// The model with the highest pass rate is also the cheapest. The sign test does not tell
    /// it apart from the others, but the switch check shows it is not worse than any of them by
    /// more than the allowed drop.
    CostsLeastAndKeptUp { model: String },
    /// These models passed the same share of the tasks, and none costs less than the first.
    /// `cheapest` is the first when it costs less than the others.
    SamePassRate {
        models: Vec<String>,
        cheapest: Option<String>,
    },
    /// The model with the highest pass rate is also the cheapest, but this run can neither
    /// tell it apart from the others nor show it kept up with them.
    CannotTellBest,
    /// `model` is the cheapest that kept up with `best`. `undecided` are cheaper models still
    /// that could not be told either way.
    Cheapest {
        model: String,
        best: String,
        undecided: Vec<String>,
    },
    /// Every cheaper model is worse than `best` by more than the allowed drop.
    NoCheaperKeptUp { best: String },
    /// No cheaper model was shown to keep up, and for `undecided` the tasks are too few to
    /// tell.
    CannotTell {
        best: String,
        undecided: Vec<String>,
    },
}

impl Advice {
    /// The advice in one or two short sentences.
    pub fn in_words(&self) -> String {
        match self {
            Self::OneModel => "Only one model ran these tasks.".to_string(),
            Self::TooFewTasks => "Too few tasks to recommend a model.".to_string(),
            Self::CostUnknown { models } => format!(
                "No recommendation: the cost of {} is not known.",
                models.join(", ")
            ),
            Self::BestCostsLeast { best } => format!("{best} did best and costs least."),
            Self::CostsLeastAndKeptUp { model } => format!(
                "{model} costs least, and the run shows it is at most {:.0} percentage points below any other model.",
                switch::DEFAULT_MAX_DROP_POINTS
            ),
            Self::SamePassRate { models, cheapest } => match cheapest {
                Some(cheapest) => format!(
                    "{} passed the same share. {cheapest} costs less.",
                    models.join(" and ")
                ),
                None => format!(
                    "{} passed the same share and cost the same.",
                    models.join(" and ")
                ),
            },
            Self::CannotTellBest => "Too few tasks to say which is better.".to_string(),
            Self::Cheapest {
                model,
                best,
                undecided,
            } if undecided.is_empty() => {
                format!("{model} is the cheapest model that kept up with {best}.")
            }
            Self::Cheapest {
                model,
                best,
                undecided,
            } => format!(
                "{model} kept up with {best} at lower cost. Too few tasks to say whether {} does.",
                undecided.join(", ")
            ),
            Self::NoCheaperKeptUp { best } => {
                format!("No cheaper model kept up with {best}.")
            }
            Self::CannotTell { best, undecided } => format!(
                "This run cannot yet say whether {} can replace {best}.",
                undecided.join(", ")
            ),
        }
    }
}

/// One kind of task: every model's result on it, and what can be said about which to use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KindRow {
    pub kind: String,
    /// Tasks of this kind with at least one attempt.
    pub tasks: u32,
    /// One cell per model that attempted a task of this kind, in the order of `models`.
    pub cells: Vec<KindCell>,
    pub advice: Advice,
}

/// The results split by kind. `kind_of` gives each task's kind; a task it does not hold is
/// left out (the caller says how many). Rows are sorted by kind, cells follow `models`.
///
/// **Which model to use for a kind.** The best model is the one with the highest pass rate
/// (the cheaper one, then the first by name, when two are level). A cheaper model *kept up*
/// when the switch check ([`switch::check`]) from the best to it, on the tasks of this kind,
/// with [`switch::DEFAULT_MAX_DROP_POINTS`] allowed, says it is not worse. The advice names
/// the cheapest model that kept up. When no model is cheaper than the best, it says "did best"
/// only when the sign test tells the best apart from every other model (one in twenty, shared
/// over the others); models level with it are named as level. It names nobody on fewer than
/// [`MIN_TASKS`] tasks or while a price is missing.
pub fn by_kind<K: Ord + ToString>(
    records: &[AttemptRecord],
    kind_of: &BTreeMap<String, K>,
    models: &[String],
) -> Vec<KindRow> {
    let mut tasks_by_kind: BTreeMap<&K, BTreeSet<&str>> = BTreeMap::new();
    for record in records {
        if let Some(kind) = kind_of.get(&record.instance_id) {
            tasks_by_kind
                .entry(kind)
                .or_default()
                .insert(record.instance_id.as_str());
        }
    }
    tasks_by_kind
        .into_iter()
        .map(|(kind, tasks)| {
            let of_kind: Vec<AttemptRecord> = records
                .iter()
                .filter(|record| tasks.contains(record.instance_id.as_str()))
                .cloned()
                .collect();
            let cells: Vec<KindCell> = models
                .iter()
                .filter_map(|model| cell(&of_kind, model))
                .collect();
            KindRow {
                kind: kind.to_string(),
                tasks: tasks.len() as u32,
                advice: advise(&of_kind, &cells),
                cells,
            }
        })
        .collect()
}

/// `model`'s cell over the records of one kind; `None` when it attempted none of its tasks.
fn cell(of_kind: &[AttemptRecord], model: &str) -> Option<KindCell> {
    let results = report::first_attempt_results(of_kind, model);
    if results.is_empty() {
        return None;
    }
    let passed: Vec<bool> = results.into_values().collect();
    let resolved = rate(&passed);
    let costs: Vec<Option<f64>> = of_kind
        .iter()
        .filter(|record| record.model == model)
        .map(|record| record.cost_usd)
        .collect();
    let priced: Option<Vec<f64>> = costs.iter().copied().collect();
    Some(KindCell {
        model: model.to_string(),
        too_few: resolved.n < MIN_TASKS,
        resolved,
        mean_cost_usd: priced.map(|costs| costs.iter().sum::<f64>() / costs.len() as f64),
    })
}

fn advise(of_kind: &[AttemptRecord], cells: &[KindCell]) -> Advice {
    if cells.len() < 2 {
        return Advice::OneModel;
    }
    if cells.iter().any(|cell| cell.too_few) {
        return Advice::TooFewTasks;
    }
    let priced: Vec<(&KindCell, f64)> = cells
        .iter()
        .filter_map(|cell| Some((cell, cell.mean_cost_usd?)))
        .collect();
    if priced.len() < cells.len() {
        let unpriced = cells.iter().filter(|cell| cell.mean_cost_usd.is_none());
        return Advice::CostUnknown {
            models: unpriced.map(|cell| cell.model.clone()).collect(),
        };
    }
    let Some((best, best_cost)) = best_of(&priced) else {
        return Advice::OneModel;
    };
    let mut cheaper: Vec<(&KindCell, f64)> = priced
        .iter()
        .copied()
        .filter(|(_, cost)| *cost < best_cost)
        .collect();
    cheaper.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.model.cmp(&b.0.model)));
    if cheaper.is_empty() {
        return best_costs_least(of_kind, (best, best_cost), &priced);
    }
    cheapest_that_kept_up(of_kind, best, &cheaper)
}

/// The advice when no model is cheaper than the best: name it as best only on evidence.
fn best_costs_least(
    of_kind: &[AttemptRecord],
    (best, best_cost): (&KindCell, f64),
    priced: &[(&KindCell, f64)],
) -> Advice {
    let others: Vec<&KindCell> = priced
        .iter()
        .map(|(cell, _)| *cell)
        .filter(|cell| cell.model != best.model)
        .collect();
    let level: Vec<(&KindCell, f64)> = priced
        .iter()
        .copied()
        .filter(|(cell, _)| cell.model != best.model && cell.resolved.value == best.resolved.value)
        .collect();
    if !level.is_empty() {
        let mut models = vec![best.model.clone()];
        models.extend(level.iter().map(|(cell, _)| cell.model.clone()));
        let costs_less = level.iter().all(|(_, cost)| best_cost < *cost);
        return Advice::SamePassRate {
            models,
            cheapest: costs_less.then(|| best.model.clone()),
        };
    }
    let shared_limit = paired::CHANCE_LIMIT / others.len() as f64;
    let pairs: Vec<paired::Paired> = others
        .iter()
        .map(|other| paired::compare(of_kind, &other.model, &best.model))
        .collect();
    let told_apart = pairs.iter().all(|pair| {
        pair.only_model > pair.only_base && pair.chance.is_some_and(|c| c < shared_limit)
    });
    if told_apart {
        return Advice::BestCostsLeast {
            best: best.model.clone(),
        };
    }
    let allowed_drop = switch::DEFAULT_MAX_DROP_POINTS / 100.0;
    let kept_up = pairs
        .iter()
        .all(|pair| switch::check(pair, allowed_drop).verdict == Verdict::NotWorse);
    if kept_up {
        Advice::CostsLeastAndKeptUp {
            model: best.model.clone(),
        }
    } else {
        Advice::CannotTellBest
    }
}

/// The cell with the highest pass rate; the cheaper, then the first by name, when level.
fn best_of<'a>(priced: &[(&'a KindCell, f64)]) -> Option<(&'a KindCell, f64)> {
    priced.iter().copied().max_by(|a, b| {
        (a.0.resolved.value.total_cmp(&b.0.resolved.value))
            .then(b.1.total_cmp(&a.1))
            .then(b.0.model.cmp(&a.0.model))
    })
}

/// Goes through the cheaper models from the cheapest up and stops at the first that kept up.
fn cheapest_that_kept_up(
    of_kind: &[AttemptRecord],
    best: &KindCell,
    cheaper: &[(&KindCell, f64)],
) -> Advice {
    let allowed_drop = switch::DEFAULT_MAX_DROP_POINTS / 100.0;
    let mut undecided = Vec::new();
    for (candidate, _) in cheaper {
        let pair = paired::compare(of_kind, &best.model, &candidate.model);
        match switch::check(&pair, allowed_drop).verdict {
            Verdict::NotWorse => {
                return Advice::Cheapest {
                    model: candidate.model.clone(),
                    best: best.model.clone(),
                    undecided,
                };
            }
            Verdict::CannotTell => undecided.push(candidate.model.clone()),
            Verdict::Worse => {}
        }
    }
    if undecided.is_empty() {
        Advice::NoCheaperKeptUp {
            best: best.model.clone(),
        }
    } else {
        Advice::CannotTell {
            best: best.model.clone(),
            undecided,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::patch;
    use crate::report::fixtures::rec;
    use crate::report::rate_of;

    /// A diff that replaces `lines` lines of `path`.
    fn change(path: &str, lines: usize) -> FileDiff {
        let text = |word: &str| -> String { (0..lines).map(|i| format!("{word} {i}\n")).collect() };
        let diff = patch::diff_texts(path, Some(&text("old")), &text("new"));
        diff::parse_unified(&diff).expect("a diff").remove(0)
    }

    #[test]
    fn size_follows_the_stated_thresholds_at_their_edges() {
        // A replaced line is one removed and one added: two changed lines.
        assert_eq!(fix_size(&[change("src/lib.rs", 7)]), Some(FixSize::Small));
        assert_eq!(fix_size(&[change("src/lib.rs", 8)]), Some(FixSize::Medium));
        let two_small_files = [change("src/a.rs", 1), change("src/b.rs", 1)];
        assert_eq!(fix_size(&two_small_files), Some(FixSize::Medium));
        assert_eq!(fix_size(&[change("src/lib.rs", 50)]), Some(FixSize::Medium));
        assert_eq!(fix_size(&[change("src/lib.rs", 51)]), Some(FixSize::Large));
        let four_files: Vec<FileDiff> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| change(&format!("src/{name}.rs"), 1))
            .collect();
        assert_eq!(fix_size(&four_files), Some(FixSize::Large));
        assert_eq!(fix_size(&four_files[..3]), Some(FixSize::Medium));
        // A lock file is not part of the fix.
        let with_lock = [change("src/lib.rs", 2), change("Cargo.lock", 400)];
        assert_eq!(fix_size(&with_lock), Some(FixSize::Small));
        assert_eq!(fix_size(&[change("Cargo.lock", 4)]), None);
        assert_eq!(fix_size(&[]), None);
        assert!(FixSize::Small < FixSize::Medium && FixSize::Medium < FixSize::Large);
    }

    #[test]
    fn the_area_is_the_crate_or_the_directory_below_src() {
        assert_eq!(area_of("evals/src/report.rs"), "evals");
        assert_eq!(area_of("src/uri/path.rs"), "src/uri");
        assert_eq!(area_of("src/uri/deep/more.rs"), "src/uri");
        assert_eq!(area_of("src/lib.rs"), "src");
        assert_eq!(area_of("build.rs"), TOP_LEVEL);
        // Most changed lines decide; the first by name on a tie.
        let spread = [change("cli/src/a.rs", 2), change("evals/src/b.rs", 9)];
        assert_eq!(fix_area(&spread).as_deref(), Some("evals"));
        let level = [change("evals/src/b.rs", 3), change("cli/src/a.rs", 3)];
        assert_eq!(fix_area(&level).as_deref(), Some("cli"));
        assert_eq!(fix_area(&[change("Cargo.lock", 3)]), None);
        assert_eq!(
            of_fix(&[change("src/header/map.rs", 2)]),
            TaskKinds {
                size: Some(FixSize::Small),
                area: Some("src/header".into()),
            }
        );
    }

    /// `count` tasks of one kind, named from `first`; each model's outcome and cost per task.
    fn tasks(first: usize, count: usize, models: &[(&str, bool, f64)]) -> Vec<AttemptRecord> {
        (first..first + count)
            .flat_map(|i| {
                models.iter().map(move |(model, passed, cost)| {
                    rec(&format!("t{i:03}"), model, *passed, *cost)
                })
            })
            .collect()
    }

    fn sizes(records: &[AttemptRecord], size: FixSize) -> BTreeMap<String, FixSize> {
        records
            .iter()
            .map(|record| (record.instance_id.clone(), size))
            .collect()
    }

    fn models() -> Vec<String> {
        vec!["claude".to_string(), "flint".to_string()]
    }

    /// Turns the first `count` passes of `model` into failures.
    fn fail_first(records: &mut [AttemptRecord], model: &str, count: usize) {
        for record in records.iter_mut().filter(|r| r.model == model).take(count) {
            record.grade.resolved = false;
        }
    }

    fn advice(records: &[AttemptRecord]) -> Advice {
        let rows = by_kind(records, &sizes(records, FixSize::Small), &models());
        assert_eq!(rows.len(), 1, "{rows:?}");
        rows[0].advice.clone()
    }

    #[test]
    fn a_kind_with_few_tasks_is_shown_marked_and_gets_no_recommendation() {
        let mut records = tasks(0, 4, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        let mut kinds = sizes(&records, FixSize::Small);
        let large = tasks(100, 5, &[("claude", true, 4.0), ("flint", false, 1.0)]);
        kinds.extend(sizes(&large, FixSize::Large));
        records.extend(large);
        // A task without a known kind is left out.
        records.push(rec("unknown", "flint", true, 1.0));
        let rows = by_kind(&records, &kinds, &models());
        assert_eq!(
            rows.iter().map(|row| row.kind.as_str()).collect::<Vec<_>>(),
            vec!["small", "large"],
            "sorted by size, not by name"
        );
        let small = &rows[0];
        assert_eq!(small.tasks, 4);
        assert_eq!(small.cells[1].model, "flint");
        assert_eq!(small.cells[1].resolved, rate_of(4, 4));
        assert!(small.cells[1].too_few);
        assert_eq!(small.cells[1].mean_cost_usd, Some(1.0));
        assert_eq!(small.advice, Advice::TooFewTasks);
        assert_eq!(
            small.advice.in_words(),
            "Too few tasks to recommend a model."
        );
        // Five tasks, all lost by the cheaper model: the change is at most about -20 points.
        let large = &rows[1];
        assert!(!large.cells[0].too_few);
        assert_eq!(large.cells[1].resolved, rate_of(0, 5));
        assert_eq!(
            large.advice,
            Advice::NoCheaperKeptUp {
                best: "claude".into()
            }
        );
        assert_eq!(
            large.advice.in_words(),
            "No cheaper model kept up with claude."
        );
    }

    #[test]
    fn the_cheapest_model_is_named_only_when_it_is_shown_to_keep_up() {
        // flint loses one task of 60 that claude passed: the change is very likely between
        // -7 and +4 points, inside the ten allowed.
        let mut enough = tasks(0, 60, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        fail_first(&mut enough, "flint", 1);
        assert_eq!(
            advice(&enough).in_words(),
            "flint is the cheapest model that kept up with claude."
        );
        // The same one task lost of 25: between -16 and +8 points. Not shown either way.
        let mut short = tasks(0, 25, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        fail_first(&mut short, "flint", 1);
        assert_eq!(
            advice(&short),
            Advice::CannotTell {
                best: "claude".into(),
                undecided: vec!["flint".into()]
            }
        );
        assert_eq!(
            advice(&short).in_words(),
            "This run cannot yet say whether flint can replace claude."
        );
        // The best model is the cheaper one, and six flips one way tell it apart.
        let cheap_and_best = tasks(0, 6, &[("claude", false, 4.0), ("flint", true, 1.0)]);
        assert_eq!(
            advice(&cheap_and_best).in_words(),
            "flint did best and costs least."
        );
    }

    #[test]
    fn did_best_is_said_only_when_the_counts_tell_the_best_apart() {
        // flint passes 3 of 5 and claude 2 of 5; they differ on one task.
        let mut close_call = tasks(0, 5, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        fail_first(&mut close_call, "claude", 3);
        fail_first(&mut close_call, "flint", 2);
        assert_eq!(advice(&close_call), Advice::CannotTellBest);
        assert_eq!(
            advice(&close_call).in_words(),
            "Too few tasks to say which is better."
        );
        // Level rates are said as level, never as "did best".
        let level = tasks(0, 6, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        assert_eq!(
            advice(&level).in_words(),
            "flint and claude passed the same share. flint costs less."
        );
        let same_cost = tasks(0, 6, &[("claude", true, 1.0), ("flint", true, 1.0)]);
        assert_eq!(
            advice(&same_cost).in_words(),
            "claude and flint passed the same share and cost the same."
        );
        let both_failed = tasks(0, 6, &[("claude", false, 4.0), ("flint", false, 1.0)]);
        assert_eq!(
            advice(&both_failed).in_words(),
            "flint and claude passed the same share. flint costs less."
        );
        // One task apart in 60: not told apart, but the cheapest is shown to keep up.
        let mut kept_up = tasks(0, 60, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        fail_first(&mut kept_up, "claude", 1);
        assert_eq!(
            advice(&kept_up).in_words(),
            "flint costs least, and the run shows it is at most 10 percentage points below any other model."
        );
    }

    #[test]
    fn no_model_is_named_without_prices_or_with_one_model() {
        let mut unpriced = tasks(0, 6, &[("claude", true, 4.0), ("flint", true, 1.0)]);
        unpriced[1].cost_usd = None;
        assert_eq!(
            advice(&unpriced),
            Advice::CostUnknown {
                models: vec!["flint".into()]
            }
        );
        assert_eq!(
            advice(&unpriced).in_words(),
            "No recommendation: the cost of flint is not known."
        );
        let alone = tasks(0, 6, &[("flint", true, 1.0)]);
        assert_eq!(advice(&alone), Advice::OneModel);
    }

    #[test]
    fn a_cheaper_model_that_cannot_be_told_is_named_beside_the_one_that_kept_up() {
        let mut records = tasks(
            0,
            60,
            &[
                ("claude", true, 4.0),
                ("flint", true, 2.0),
                ("glm", true, 1.0),
            ],
        );
        // flint loses one task of 60 and keeps up. glm, the cheapest, loses five: its change
        // is very likely between -16 and 0 points, which still holds the ten allowed.
        fail_first(&mut records, "flint", 1);
        fail_first(&mut records, "glm", 5);
        let all = vec!["claude".to_string(), "flint".to_string(), "glm".to_string()];
        let rows = by_kind(&records, &sizes(&records, FixSize::Medium), &all);
        assert_eq!(
            rows[0].advice,
            Advice::Cheapest {
                model: "flint".into(),
                best: "claude".into(),
                undecided: vec!["glm".into()]
            }
        );
        assert_eq!(
            rows[0].advice.in_words(),
            "flint kept up with claude at lower cost. Too few tasks to say whether glm does."
        );
    }
}
