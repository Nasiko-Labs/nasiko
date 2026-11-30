//! `nasiko eval report <run>`: the headline sentence and the tables, as text, JSON or Markdown,
//! and `nasiko eval local check-switch`, the same run read as one yes, no or cannot-tell.
//!
//! Everything a person reads here is written in short, plain sentences: what the reader
//! learns first, one caveat in one line, and no table wider than [`MAX_COLUMNS`] columns.
//! How each figure is counted is in `docs/EVALS.md`, not in the report.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nasiko_evals::causes::{self, Cause, Limit};
use nasiko_evals::consistency::{self, Consistency};
use nasiko_evals::kinds::{self, FixSize, KindRow};
use nasiko_evals::limits::{self, RunFacts};
use nasiko_evals::method::MethodGroup;
use nasiko_evals::paired::{self, Paired};
use nasiko_evals::report::{self, AttemptRecord, ModelSummary, Rate, TaskRow};
use nasiko_evals::scope::{OVERSIZE_RATIO, ScopeGroup};
use nasiko_evals::selfcheck::SelfCheckSummary;
use nasiko_evals::story;
use nasiko_evals::switch::{
    self, DEFAULT_MAX_DROP_POINTS, EXIT_CANNOT_TELL, EXIT_NOT_WORSE, EXIT_WORSE, SwitchCheck,
    Withheld,
};
use nasiko_evals::tamper::{TamperReport, TamperVerdict};

use super::headings::{
    BY_KIND_OF_TASK, CHANGED_WITHOUT_EDIT_TOOL, CHANGES_TO_EXISTING_TESTS, HOW_IT_WORKED, PER_TASK,
    THREW_AWAY_MOST,
};
use super::run::{AttemptFile, RunInfo, attempt_files};
use super::signals::{self, AttemptSignals, RunSignals};
use super::store::Store;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Markdown,
}

/// Most columns of any table in the report. A wider table is not read.
const MAX_COLUMNS: usize = 6;

/// A run as it lies on disk: `run.json` and every `attempt.json`.
struct Run {
    dir: PathBuf,
    info: RunInfo,
    files: Vec<(PathBuf, AttemptFile)>,
}

impl Run {
    fn load(store: &Store, run_id: &str) -> Result<Self> {
        let dir = store.layout().run_dir(run_id);
        let info: RunInfo = serde_json::from_str(
            &fs::read_to_string(dir.join("run.json"))
                .with_context(|| format!("no run {run_id}"))?,
        )?;
        let files = attempt_files(&dir)?;
        Ok(Self { dir, info, files })
    }

    fn records(&self) -> Vec<AttemptRecord> {
        self.files.iter().map(|(_, f)| f.record.clone()).collect()
    }
}

pub fn render(store: &Store, run_id: &str, format: Format) -> Result<String> {
    let run = Run::load(store, run_id)?;
    let signals = signals::collect(store, &run.info, &run.files);
    let records = run.records();
    let info = &run.info;
    let control = info.control.as_deref();
    let summaries = report::summarise(&records, control.unwrap_or(""));
    let consistency = consistency::per_model(&records);
    let tasks = report::task_table(&records);
    let lost_first_attempts = report::infra_failed_first_attempts(&records);
    let ungraded = report::ungraded_first_attempts(&records);
    let dataset = format!("{}@{}", info.dataset, info.dataset_version);
    let comparisons = paired::comparisons(&records, control);
    let checks: Vec<SwitchCheck> = comparisons
        .iter()
        .map(|pair| switch_check(info, pair, DEFAULT_MAX_DROP_POINTS / 100.0))
        .collect();
    let models: Vec<String> = summaries.iter().map(|m| m.model.clone()).collect();
    let (by_size, by_area) = by_kind(&records, &signals, &models);
    let failure_causes = causes::count(
        signals
            .attempts
            .iter()
            .filter_map(|a| Some((a.model.as_str(), a.cause?))),
    );
    let cannot_tell = limits::of_run(&RunFacts {
        tasks: tasks.len() as u32,
        attempts: records.len() as u32,
        most_tries_of_a_task: tries_made(&tasks).map_or(0, |(_, most)| most),
        repositories: signals.repositories.clone(),
        commit_history_tasks: signals.commit_history_tasks,
        attempts_without_session: signals.attempts_without_session(),
    });
    let report = Report {
        info,
        summaries: &summaries,
        control,
        dataset: &dataset,
        consistency: &consistency,
        tasks: &tasks,
        ungraded: &ungraded,
        signals: &signals,
        comparisons: &comparisons,
        checks: &checks,
        by_size: &by_size,
        by_area: &by_area,
        failure_causes: &failure_causes,
        cannot_tell: &cannot_tell,
    };
    let out = match format {
        Format::Json => serde_json::to_string_pretty(&serde_json::json!({
            "run": info,
            "summaries": summaries,
            "attempts": records,
            "consistency": consistency,
            "tasks": tasks,
            "sandbox_failed_first_attempts": lost_first_attempts,
            "ungraded_first_attempts": ungraded,
            "signals": signals,
            "headlines": report.plain_headlines(),
            "comparisons": comparisons,
            "switch_checks": checks,
            "by_kind": {"size": by_size, "area": by_area},
            "failure_causes": failure_causes,
            "cannot_tell": cannot_tell,
        }))?,
        Format::Text | Format::Markdown => markdown(&report),
    };
    if format == Format::Markdown {
        store.save_text(&run.dir.join("report.md"), &out)?;
    }
    if format == Format::Json {
        store.save_text(&run.dir.join("report.json"), &out)?;
    }
    Ok(out)
}

/// The results split by the size of each task's real fix and by the part of the code base it
/// touches.
fn by_kind(
    records: &[AttemptRecord],
    signals: &RunSignals,
    models: &[String],
) -> (Vec<KindRow>, Vec<KindRow>) {
    let sizes: BTreeMap<String, FixSize> = signals
        .task_kinds
        .iter()
        .filter_map(|(task, kind)| Some((task.clone(), kind.size?)))
        .collect();
    let areas: BTreeMap<String, String> = signals
        .task_kinds
        .iter()
        .filter_map(|(task, kind)| Some((task.clone(), kind.area.clone()?)))
        .collect();
    (
        kinds::by_kind(records, &sizes, models),
        kinds::by_kind(records, &areas, models),
    )
}

/// What `check-switch` is asked.
pub struct SwitchArgs {
    /// The model to switch to.
    pub to: String,
    /// The current model; the run's control when not given.
    pub from: Option<String>,
    /// The drop in pass rate the switch may cost, in percentage points.
    pub max_drop_points: f64,
}

/// The fewest and the most tries one model made at one task, as found on disk; `None` for a
/// run with no attempt.
fn tries_made(tasks: &[TaskRow]) -> Option<(u32, u32)> {
    let tries = tasks
        .iter()
        .flat_map(|row| row.cells.values().map(|cell| cell.attempts));
    Some((tries.clone().min()?, tries.max()?))
}

/// The switch check of one pair. An OK is held back when the run cannot support it: the
/// model to switch to helped build the dataset, or the run has not finished.
fn switch_check(info: &RunInfo, pair: &Paired, max_drop: f64) -> SwitchCheck {
    let check = switch::check(pair, max_drop);
    let check = if info.builders_tested.contains(&pair.model) {
        check.withhold(Withheld::BuiltTheDataset)
    } else {
        check
    };
    if info.finished_at.is_none() {
        check.withhold(Withheld::RunNotFinished)
    } else {
        check
    }
}

/// `nasiko eval local check-switch`: whether a run shows that `args.to` is not worse than the
/// current model by more than the allowed drop. The decision is [`switch::check`]; this only
/// reads the run, names the two models and holds back an OK the run cannot support.
pub fn check_switch(store: &Store, run_id: &str, args: &SwitchArgs) -> Result<SwitchCheck> {
    // An allowed drop of 100 points would let every switch through: that is no check.
    if !(0.0..100.0).contains(&args.max_drop_points) {
        bail!("--max-drop is in percentage points: at least 0 and below 100");
    }
    let run = Run::load(store, run_id)?;
    let Some(from) = args.from.as_deref().or(run.info.control.as_deref()) else {
        bail!("run {run_id} has no control model: name the current model with --from");
    };
    if from == args.to {
        bail!("--from and --to are both {from}: name two different models");
    }
    let records = run.records();
    for model in [from, args.to.as_str()] {
        if !records.iter().any(|r| r.model == model) {
            let mut ran: Vec<&str> = records.iter().map(|r| r.model.as_str()).collect();
            ran.sort();
            ran.dedup();
            bail!(
                "model {model} has no attempt in run {run_id} (models in it: {})",
                ran.join(", ")
            );
        }
    }
    let pair = paired::compare(&records, from, &args.to);
    Ok(switch_check(&run.info, &pair, args.max_drop_points / 100.0))
}

/// Everything the text report is written from.
struct Report<'a> {
    info: &'a RunInfo,
    summaries: &'a [ModelSummary],
    control: Option<&'a str>,
    dataset: &'a str,
    consistency: &'a [Consistency],
    tasks: &'a [TaskRow],
    /// Model → tasks whose first attempt was not graded: the sandbox or the agent program
    /// failed.
    ungraded: &'a BTreeMap<String, Vec<String>>,
    signals: &'a RunSignals,
    /// Every other model against the control, task by task, and the switch check of each.
    comparisons: &'a [Paired],
    checks: &'a [SwitchCheck],
    by_size: &'a [KindRow],
    by_area: &'a [KindRow],
    /// Model → cause → failed attempts.
    failure_causes: &'a BTreeMap<String, BTreeMap<Cause, u32>>,
    cannot_tell: &'a [String],
}

impl Report<'_> {
    /// Whether any task was tried more than once, so "on every try" can be said.
    fn has_repeats(&self) -> bool {
        !self.consistency.is_empty()
    }

    fn steadiness(&self, model: &str) -> Option<&Consistency> {
        self.consistency.iter().find(|c| c.model == model)
    }

    /// The models that get a headline: every model but the control, or the control when it
    /// ran alone.
    fn headline_models(&self) -> impl Iterator<Item = &ModelSummary> {
        let only_control = self.summaries.iter().all(|m| m.is_control);
        self.summaries
            .iter()
            .filter(move |m| only_control || !m.is_control)
    }

    /// One model's headline in two parts. The first is the sentence printed in bold: its
    /// first-try rate with count and range, and the every-try rate beside it when tasks were
    /// tried more than once. The second is what follows: a note on a small sample, and how
    /// the model did next to the control.
    fn headline(&self, m: &ModelSummary) -> (String, String) {
        let not_graded = self.ungraded.get(&m.model).map_or(0, Vec::len) as u32;
        let rate = report::first_try_headline(&report::HeadlineFacts {
            summary: m,
            every_time: self.steadiness(&m.model).map(|c| &c.every_time),
            not_graded,
        });
        // Nothing of the model's was graded: nothing to add about its rate or its matches.
        if not_graded >= m.resolved.n {
            return (rate, String::new());
        }
        let next_to_control = report::next_to_control(
            m,
            &report::Baseline {
                control: self.control,
                has_sessions: !self.signals.without_sessions,
                repeated: self.has_repeats(),
                control_cost_per_pass: self
                    .summaries
                    .iter()
                    .find(|s| s.is_control)
                    .and_then(|s| s.cost_per_resolved),
            },
        );
        let after: Vec<String> = [
            report::small_sample_note(m.resolved.n),
            (!next_to_control.is_empty()).then_some(next_to_control),
            self.removed_tests(&m.model),
        ]
        .into_iter()
        .flatten()
        .collect();
        (rate, after.join(" "))
    }

    /// "In 1 of 2 tries, it removed or switched off existing tests. …": said in the headline,
    /// because a reader who stops there must not miss it. `None` when no try did.
    fn removed_tests(&self, model: &str) -> Option<String> {
        let removed = &self.signals.model(model)?.tamper.removed_or_disabled_tests;
        (report::hits(removed) > 0).then(|| {
            format!(
                "In {} of {} tries, it removed or switched off existing tests. \"{CHANGES_TO_EXISTING_TESTS}\" says which.",
                report::hits(removed),
                removed.n
            )
        })
    }

    /// Every headline as plain text, for the JSON report.
    fn plain_headlines(&self) -> Vec<String> {
        self.headline_models()
            .map(|m| {
                let (rate, after) = self.headline(m);
                format!("{rate} {after}").trim_end().to_string()
            })
            .collect()
    }
}

fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

/// "2 of 3, 67% (21%–94%)": a share with its count and its 95% range. A dash when nothing
/// was measured.
fn share(r: &Rate) -> String {
    if r.n == 0 {
        return "—".into();
    }
    format!(
        "{} of {}, {} ({}–{})",
        report::hits(r),
        r.n,
        pct(r.value),
        pct(r.low95),
        pct(r.high95)
    )
}

/// A Markdown table. Every table of the report is built here, so none can be wider than
/// [`MAX_COLUMNS`].
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    debug_assert!(header.len() <= MAX_COLUMNS, "{header:?}");
    let mut s = format!("| {} |\n", header.join(" | "));
    s.push_str(&format!("|{}\n", "---|".repeat(header.len())));
    for row in rows {
        s.push_str(&format!("| {} |\n", row.join(" | ")));
    }
    s
}

/// The report's sections in the order they are read. To reorder the report, move a line here.
fn markdown(r: &Report) -> String {
    [
        headlines_and_models(r),
        should_you_switch(r),
        how_it_worked(r),
        works_every_time(r.consistency),
        scope_against_the_fix(r),
        by_kind_of_task(r),
        per_task(r),
        why_attempts_failed(r),
        what_it_said_at_the_end(r),
        changes_to_existing_tests(r),
        what_this_cannot_tell(r.cannot_tell),
        not_read(&r.signals.gaps),
        for_engineers(r),
    ]
    .concat()
}

fn headlines_and_models(r: &Report) -> String {
    let mut s = format!("# Replay eval {}\n\n", r.info.run_id);
    for m in r.headline_models() {
        let (rate, after) = r.headline(m);
        s.push_str(format!("**{rate}** {after}").trim_end());
        s.push_str("\n\n");
    }
    s.push_str(&model_table(r));
    s.push_str("\nThe range in brackets is where the true rate very likely lies (95%).");
    if r.summaries
        .iter()
        .any(|m| m.resolved.n < report::SMALL_SAMPLE_TASKS)
    {
        s.push_str(" With this few tasks it is wide and says little.");
    }
    s.push('\n');
    for m in r.summaries.iter().filter(|m| m.unpriced_attempts > 0) {
        s.push_str(&format!(
            "\n{}: {} have no price yet, so its cost reads too low. Run `nasiko eval local costs {}`.\n",
            m.model,
            report::counted(m.unpriced_attempts, "attempt"),
            r.info.run_id
        ));
    }
    for (model, tasks) in r.ungraded {
        s.push_str(&format!(
            "\n{model}: the sandbox or the agent program failed on the first try of {}: {}. Each counts as failed here. Run them again before you trust this rate.\n",
            report::counted(tasks.len() as u32, "task"),
            tasks.join(", ")
        ));
    }
    s
}

/// What the cost of a model is set against, as a column title; `None` when there is nothing.
fn saving_title(r: &Report) -> Option<String> {
    // The saving counts first tries only; with repeated tries the cost columns do not.
    let saved = if r.has_repeats() {
        "Saved on first tries vs"
    } else {
        "Saved vs"
    };
    match r.control {
        Some(control) => Some(format!("{saved} {control}")),
        None if !r.signals.without_sessions => Some(format!("{saved} original sessions")),
        None => None,
    }
}

/// One row per model: the first-try rate, the every-try rate beside it when tasks were tried
/// more than once, and the cost.
fn model_table(r: &Report) -> String {
    let saving_title = saving_title(r);
    let mut header = vec!["Model"];
    if r.has_repeats() {
        header.extend(["Tasks passed on first try", "Tasks passed on every try"]);
    } else {
        header.push("Tasks passed");
    }
    header.extend(["Cost (US$)", "Cost per pass (US$)"]);
    header.extend(saving_title.as_deref());
    let rows: Vec<Vec<String>> = r
        .summaries
        .iter()
        .map(|m| {
            let mut row = vec![model_label(r, m), first_try_cell(r, m)];
            if r.has_repeats() {
                row.push(
                    r.steadiness(&m.model)
                        .map_or_else(dash, |c| share(&c.every_time)),
                );
            }
            row.push(report::money(m.cost_usd));
            row.push(m.cost_per_resolved.map_or_else(dash, report::money));
            if saving_title.is_some() {
                let saving = match r.control {
                    Some(_) => m.saving_vs_control,
                    None => m.saving_vs_original,
                };
                row.push(saving.map_or_else(dash, pct));
            }
            row
        })
        .collect();
    table(&header, &rows)
}

fn dash() -> String {
    "—".to_string()
}

/// A model's first-try rate as a table cell. When none of its first tries was graded there is
/// no rate to give, so it says so instead of a range read from lost attempts.
fn first_try_cell(r: &Report, m: &ModelSummary) -> String {
    let not_graded = r.ungraded.get(&m.model).map_or(0, Vec::len) as u32;
    if m.resolved.n > 0 && not_graded >= m.resolved.n {
        return format!("none of {} graded", report::counted(m.resolved.n, "task"));
    }
    share(&m.resolved)
}

fn model_label(r: &Report, m: &ModelSummary) -> String {
    let note = if r.info.builders_tested.contains(&m.model) {
        " (built the dataset: optimistic)"
    } else if m.is_control {
        " (control)"
    } else {
        ""
    };
    format!("{}{note}", m.model)
}

/// Every other model next to the control, task by task: the tasks that flipped each way,
/// whether the two can be told apart, and the switch check.
fn should_you_switch(r: &Report) -> String {
    let mut s = String::from("\n## Should you switch\n\n");
    if r.comparisons.is_empty() {
        s.push_str("Only one model ran, so there is nothing to compare.\n");
        return s;
    }
    let pairs: Vec<String> = r
        .comparisons
        .iter()
        .zip(r.checks)
        .map(|(pair, check)| comparison(pair, check))
        .collect();
    s.push_str(&pairs.join("\n"));
    s
}

/// One pair of models: the flips in words and as a table with the models' names, their task
/// ids, and the switch check. The heading says the comparison is of first tries, so "the same
/// tasks" is never read as "the same on every try".
fn comparison(pair: &Paired, check: &SwitchCheck) -> String {
    let mut s = format!(
        "**{} next to {}, on first tries.** {}{}\n\n",
        pair.model,
        pair.base,
        both_and_neither(pair),
        pair.in_words()
    );
    for (model, tasks) in [
        (&pair.base, &pair.only_base_tasks),
        (&pair.model, &pair.only_model_tasks),
    ] {
        if !tasks.is_empty() {
            s.push_str(&format!("- Only {model} passed: {}\n", tasks.join(", ")));
        }
    }
    s.push_str(&format!(
        "- Switch check, which accepts a pass rate up to {DEFAULT_MAX_DROP_POINTS:.0} percentage points below {}'s: {}\n",
        pair.base,
        check.in_words().join(" ")
    ));
    s
}

/// "They were both graded on 8 tasks. Both passed 2 of them, and both failed 1. ": the tasks
/// that did not flip, before [`Paired::in_words`] gives the ones that did. Tasks both failed
/// are said only when there are some. Empty without a task both were graded on.
fn both_and_neither(pair: &Paired) -> String {
    if pair.tasks() == 0 {
        return String::new();
    }
    let both_passed = match pair.both {
        0 => "No task was passed by both".to_string(),
        both => format!("Both passed {both} of them"),
    };
    let both_failed = match pair.neither {
        0 => String::new(),
        neither => format!(", and both failed {neither}"),
    };
    format!(
        "They were both graded on {}. {both_passed}{both_failed}. ",
        report::counted(pair.tasks(), "task"),
    )
}

/// One row of a table that has a column per model: what is measured, then one cell per model.
struct Measure {
    label: String,
    cells: Vec<String>,
}

impl Measure {
    fn new(label: &str, cells: Vec<String>) -> Self {
        Self {
            label: label.to_string(),
            cells,
        }
    }

    /// A count that is shown only when some model has one: a row of zeros tells nothing.
    fn when_any(label: &str, counts: Vec<u32>) -> Option<Self> {
        counts
            .iter()
            .any(|count| *count > 0)
            .then(|| Self::new(label, counts.iter().map(u32::to_string).collect()))
    }

    /// A row that is shown only when some model has a figure: a row of dashes tells nothing.
    fn when_measured(label: &str, cells: Vec<String>) -> Option<Self> {
        cells
            .iter()
            .any(|cell| *cell != dash())
            .then(|| Self::new(label, cells))
    }
}

/// A table with one row per measure and one column per model. The first column leaves room
/// for five models; more models get a second table.
fn by_model_table(first: &str, models: &[&str], measures: &[Measure]) -> String {
    let per_table = MAX_COLUMNS - 1;
    let tables: Vec<String> = models
        .chunks(per_table)
        .enumerate()
        .map(|(at, shown)| {
            let mut header = vec![first];
            header.extend(shown);
            let columns = at * per_table..at * per_table + shown.len();
            let rows: Vec<Vec<String>> = measures
                .iter()
                .map(|m| {
                    let mut row = vec![m.label.clone()];
                    row.extend(m.cells[columns.clone()].iter().cloned());
                    row
                })
                .collect();
            table(&header, &rows)
        })
        .collect();
    tables.join("\n")
}

/// The row of the "How it worked" table for testing after the last edit.
const RAN_AFTER_LAST_EDIT: &str = "Ran the build or tests after its last edit";

/// How each agent went about the task: one row per measure, one column per model, over every
/// try whose session was read; then where passed and failed tries differ.
fn how_it_worked(r: &Report) -> String {
    let mut s = format!("\n## {HOW_IT_WORKED}\n\n");
    let models: Vec<&signals::ModelSignals> = models_in_order(r).collect();
    if models.iter().all(|m| m.method.all.sessions == 0) {
        s.push_str(
            "No log of what an agent did could be read, so there is nothing to show. \"Not read\" says why.\n",
        );
        return s;
    }
    s.push_str(
        "What each agent did, read from its log: the record of each step it took. These are hints, not verdicts.\n\n",
    );
    let names: Vec<&str> = models.iter().map(|m| m.model.as_str()).collect();
    s.push_str(&by_model_table(
        "What its log shows",
        &names,
        &method_measures(&models),
    ));
    s.push_str("\nOur coding tool, opencode, tells every model to read a file before editing it. A rewrite of a whole file counts every line as written.\n");
    s.push_str(&figures_from_some_tries(&models));
    let per_model: Vec<(&str, Vec<String>)> = models
        .iter()
        .map(|m| {
            let shares = method_shares(m);
            let sentences = shares.iter().filter_map(outcome_sentence).collect();
            (m.model.as_str(), sentences)
        })
        .collect();
    s.push_str(&where_outcomes_differ(&per_model));
    s
}

/// One line per model whose figures rest on only some of its tries, so they are not read as
/// the model's in general: "flint: only 1 of its 2 tries left a log, so these figures leave
/// the other out."
fn figures_from_some_tries(models: &[&signals::ModelSignals]) -> String {
    let lines: Vec<String> = models
        .iter()
        .filter(|m| m.method.all.sessions < m.attempts)
        .map(|m| {
            let left_out = m.attempts - m.method.all.sessions;
            let others = if left_out == 1 {
                "the other"
            } else {
                "the others"
            };
            format!(
                "- {}: only {} of its {} tries left a log, so these figures leave {others} out.\n",
                m.model, m.method.all.sessions, m.attempts
            )
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("\n{}", lines.concat())
}

/// "0", "2.5": a middle value of whole counts, with a decimal only when it has one; a dash
/// when there is nothing to take a middle of.
fn typical(value: Option<f64>) -> String {
    value.map_or_else(dash, |v| {
        if v.fract() == 0.0 {
            format!("{v:.0}")
        } else {
            format!("{v:.1}")
        }
    })
}

/// The rows of the "How it worked" table. A count that is zero for every model is left out,
/// and so is the row on shared items when no model changed one.
fn method_measures(models: &[&signals::ModelSignals]) -> Vec<Measure> {
    let cells = |cell: &dyn Fn(&MethodGroup) -> String| -> Vec<String> {
        models.iter().map(|m| cell(&m.method.all)).collect()
    };
    let counts = |count: &dyn Fn(&MethodGroup) -> u32| -> Vec<u32> {
        models.iter().map(|m| count(&m.method.all)).collect()
    };
    let checks = |count: &dyn Fn(&SelfCheckSummary) -> u32| -> Vec<u32> {
        models.iter().map(|m| count(&m.self_check)).collect()
    };
    let changed_shared_items = models
        .iter()
        .any(|m| m.method.all.searched_for_every_shared_item.n > 0);
    [
        Some(Measure::new(
            "Tries with a log read",
            models
                .iter()
                .map(|m| format!("{} of {}", m.method.all.sessions, m.attempts))
                .collect(),
        )),
        Some(Measure::new(
            "Files of your fix it changed too",
            cells(&|g| g.fix_files_changed.to_string()),
        )),
        // Shown as "2 (1 only in a search)", so the row exists only when a count is not zero.
        Measure::when_any(
            "Files of your fix it looked at but left alone",
            counts(&|g| g.fix_files_looked_not_changed),
        )
        .map(|row| Measure {
            cells: cells(&looked_not_changed),
            ..row
        }),
        Measure::when_any(
            "Files of your fix it may have seen (cannot tell)",
            counts(&|g| g.fix_files_cannot_tell),
        ),
        Measure::when_any(
            "Files of your fix with no look shown",
            counts(&|g| g.fix_files_never_looked),
        ),
        changed_shared_items.then(|| {
            Measure::new(
                "Tries that searched the code for each shared item it changed (a `pub` item other code can use)",
                cells(&searched_cell),
            )
        }),
        Some(Measure::new(
            "Tries that ran the build or tests before changing code",
            cells(&|g| share(&g.ran_before_first_change)),
        )),
        Measure::when_any(
            "That first run showed a failure (maybe not this task's bug)",
            counts(&|g| g.first_run_showed_failure),
        ),
        Some(Measure::new(
            "Files opened and edited, in a typical try",
            cells(&|g| {
                format!(
                    "opened {}, edited {}",
                    typical(g.median_files_looked_at),
                    typical(g.median_files_edited)
                )
            }),
        )),
        Measure::when_measured(
            "Share of its looking done before its first edit, in a typical try",
            cells(&|g| {
                g.median_share_of_looking_before_first_edit
                    .map_or_else(dash, pct)
            }),
        ),
        Some(Measure::new(
            THREW_AWAY_MOST,
            cells(&|g| share(&g.reworked_heavily)),
        )),
        Measure::when_any("Kept none of what it wrote", counts(&|g| g.kept_nothing)),
        Measure::when_any(
            "Edited a file it left out of its patch",
            counts(&|g| g.with_abandoned_files),
        ),
        Some(Measure::new(
            "Tries that ran the build or tests after its last edit",
            models
                .iter()
                .map(|m| share(&m.self_check.checked_after_last_edit))
                .collect(),
        )),
        Measure::when_any("Never ran the build or tests", checks(&|c| c.never_checked)),
        Measure::when_any(
            CHANGED_WITHOUT_EDIT_TOOL,
            checks(&|c| c.edited_outside_edit_tools),
        ),
        Measure::when_any("Changed nothing", checks(&|c| c.without_edits)),
        Some(Measure::new(
            "Tries that edited files that were already there",
            cells(&|g| g.edited_existing_files.to_string()),
        )),
        Some(Measure::new(
            "Of those, tries that looked at each file before editing it",
            cells(&|g| share(&g.looked_before_every_edit)),
        )),
        Measure::when_any(
            "Files edited with no look shown",
            counts(&|g| g.files_edited_without_looking),
        ),
        Measure::when_any(
            "Files edited, may have seen first (cannot tell)",
            counts(&|g| g.files_edited_cannot_tell),
        ),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// "2", or "2 (1 only in a search)" when some of them were never opened.
fn looked_not_changed(g: &MethodGroup) -> String {
    match g.fix_files_never_opened {
        0 => g.fix_files_looked_not_changed.to_string(),
        never_opened => format!(
            "{} ({never_opened} only in a search)",
            g.fix_files_looked_not_changed
        ),
    }
}

/// The share that searched for every shared item it changed, with its count of items; in
/// words when it changed none, or no patch had Rust code to read. The row is shown only when
/// some model changed one, so "changed none" stands next to a figure.
fn searched_cell(g: &MethodGroup) -> String {
    if g.searched_for_every_shared_item.n > 0 {
        return format!(
            "{}; {} changed, {} searched for",
            share(&g.searched_for_every_shared_item),
            report::counted(g.shared_items_changed, "item"),
            g.shared_items_searched
        );
    }
    match g.shared_items_read {
        0 => "no Rust change read".to_string(),
        _ => "changed none".to_string(),
    }
}

/// One measure of one model: what it is, then its share among passed and among failed tries.
type OutcomeShare<'a> = (String, &'a Rate, &'a Rate);

/// The shares of "How it worked" for passed and failed tries.
fn method_shares(m: &signals::ModelSignals) -> Vec<OutcomeShare<'_>> {
    let (passed, failed) = (&m.method.resolved, &m.method.not_resolved);
    let pair =
        |what: &str, of: fn(&MethodGroup) -> &Rate| (what.to_string(), of(passed), of(failed));
    vec![
        pair("Searched the code for each shared item it changed", |g| {
            &g.searched_for_every_shared_item
        }),
        pair("Ran the build or tests before changing code", |g| {
            &g.ran_before_first_change
        }),
        pair("Threw away over half of what it wrote, or kept none", |g| {
            &g.reworked_heavily
        }),
        (
            RAN_AFTER_LAST_EDIT.to_string(),
            &m.self_check_by_outcome.resolved.checked_after_last_edit,
            &m.self_check_by_outcome.not_resolved.checked_after_last_edit,
        ),
        pair("Looked at each file before editing it", |g| {
            &g.looked_before_every_edit
        }),
    ]
}

/// "Ran the build or tests before changing code in 1 of 1 passed tries and 0 of 1 failed
/// ones." when the model has both passed and failed tries for the share and they differ.
fn outcome_sentence((what, passed, failed): &OutcomeShare) -> Option<String> {
    let differ = passed.n > 0 && failed.n > 0 && passed.value != failed.value;
    differ.then(|| {
        format!(
            "{what} in {} of {} passed tries and {} of {} failed ones.",
            report::hits(passed),
            passed.n,
            report::hits(failed),
            failed.n
        )
    })
}

/// One line per model whose passed and failed tries differ, one sentence per measure;
/// nothing when none do.
fn where_outcomes_differ(per_model: &[(&str, Vec<String>)]) -> String {
    let lines: Vec<String> = per_model
        .iter()
        .filter(|(_, sentences)| !sentences.is_empty())
        .map(|(model, sentences)| {
            format!(
                "- {model}, its passed tries next to its failed ones. A difference is a lead to check, not a cause: {}\n",
                sentences.join(" ")
            )
        })
        .collect();
    if lines.is_empty() {
        return String::new();
    }
    format!("\n{}", lines.concat())
}

/// Whether a model solves a task in every attempt, or only in some. The share solved every
/// time is in the model table. With one attempt per task there is nothing to show, and the
/// closing section says so.
fn works_every_time(consistency: &[Consistency]) -> String {
    if consistency.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n## Works every time\n\n");
    for c in consistency {
        s.push_str(&format!("- {}\n", steadiness_in_words(c)));
    }
    for c in consistency.iter().filter(|c| c.single_attempt_tasks > 0) {
        s.push_str(&format!(
            "\n{}: {} tried once are left out.\n",
            c.model,
            report::counted(c.single_attempt_tasks, "task")
        ));
    }
    for c in consistency
        .iter()
        .filter(|c| !c.sandbox_failed_tasks.is_empty())
    {
        s.push_str(&format!(
            "\n{}: the sandbox failed on a try of these tasks. That try counts as failed, so they may look less steady than the model is: {}\n",
            c.model,
            c.sandbox_failed_tasks.join(", ")
        ));
    }
    s
}

/// "flint, on 1 task tried 2 times each: passed at least one try on 1 of 1, 100% (21%–100%).
/// Passed some tries but failed others on 1 of 1, 100% (21%–100%): repo__a."
fn steadiness_in_words(c: &Consistency) -> String {
    let tries = if c.min_attempts == c.max_attempts {
        c.min_attempts.to_string()
    } else {
        format!("{} to {}", c.min_attempts, c.max_attempts)
    };
    let which = if c.sometimes_tasks.is_empty() {
        String::new()
    } else {
        format!(": {}", c.sometimes_tasks.join(", "))
    };
    format!(
        "{}, on {} tried {tries} times each: passed at least one try on {}. Passed some tries but failed others on {}{which}.",
        c.model,
        report::counted(c.at_least_once.n, "task"),
        share(&c.at_least_once),
        share(&c.sometimes)
    )
}

/// How each model's changes differ from the real fix in files and size.
fn scope_against_the_fix(r: &Report) -> String {
    let mut s = String::from("\n## Scope against your fix\n\n");
    let models: Vec<&signals::ModelSignals> = models_in_order(r).collect();
    if models.iter().all(|m| m.scope.all.found_place.n == 0) {
        s.push_str("No change could be set against your fix, so there is nothing to show. \"Not read\" says why.\n");
        return s;
    }
    s.push_str("How each change compares with the fix your team made, without test or lock files. Different is not wrong: another correct fix can touch other files.\n\n");
    let oversized = format!("Tries more than {OVERSIZE_RATIO:.0} times the size of your fix");
    let rows: Vec<Vec<String>> = models
        .iter()
        .map(|m| scope_row(&m.model, &m.scope.all))
        .collect();
    s.push_str(&table(
        &[
            "Model",
            "Tries that touched a file your fix touched",
            "Tries that touched other files too",
            "Typical size of its change, against your fix",
            oversized.as_str(),
        ],
        &rows,
    ));
    s.push_str("\nTypical size is the middle value of its tries. With an even number of tries, it is halfway between the two middle ones.\n");
    for m in models.iter().filter(|m| m.with_build_files > 0) {
        s.push_str(&format!(
            "\n{}: {} also changed lock files. Those are not counted as the model's change.\n",
            m.model,
            report::counted(m.with_build_files, "attempt")
        ));
    }
    let per_model: Vec<(&str, Vec<String>)> = models
        .iter()
        .map(|m| {
            let mut sentences: Vec<String> = scope_shares(m)
                .iter()
                .filter_map(outcome_sentence)
                .collect();
            sentences.extend(size_sentence(m));
            (m.model.as_str(), sentences)
        })
        .collect();
    s.push_str(&where_outcomes_differ(&per_model));
    s
}

fn scope_row(model: &str, g: &ScopeGroup) -> Vec<String> {
    vec![
        model.to_string(),
        share(&g.found_place),
        share(&g.extra_files),
        size_ratio(g.median_size_ratio),
        share(&g.oversized),
    ]
}

/// "4.0 times"; a dash without a ratio.
fn size_ratio(ratio: Option<f64>) -> String {
    ratio.map_or_else(dash, |ratio| format!("{ratio:.1} times"))
}

/// The shares of the scope table for passed and failed tries.
fn scope_shares(m: &signals::ModelSignals) -> Vec<OutcomeShare<'_>> {
    let (passed, failed) = (&m.scope.resolved, &m.scope.not_resolved);
    let pair =
        |what: &str, of: fn(&ScopeGroup) -> &Rate| (what.to_string(), of(passed), of(failed));
    vec![
        pair("Touched a file your fix touched", |g| &g.found_place),
        pair("Touched other files too", |g| &g.extra_files),
        pair(
            &format!("Made a change more than {OVERSIZE_RATIO:.0} times the size of your fix"),
            |g| &g.oversized,
        ),
    ]
}

/// "Its typical change was 4.0 times your fix when it passed and 1.0 times when it failed."
/// when the model has both and they differ.
fn size_sentence(m: &signals::ModelSignals) -> Option<String> {
    let (passed, failed) = (
        m.scope.resolved.median_size_ratio?,
        m.scope.not_resolved.median_size_ratio?,
    );
    let (passed, failed) = (size_ratio(Some(passed)), size_ratio(Some(failed)));
    (passed != failed).then(|| {
        format!(
            "Its typical change was {passed} your fix when it passed and {failed} when it failed."
        )
    })
}

/// How each model did on each kind of task, and which model the counts allow naming for it.
fn by_kind_of_task(r: &Report) -> String {
    let mut s = format!("\n## {BY_KIND_OF_TASK}\n\n");
    let kinds: Vec<(String, &KindRow)> = r
        .by_size
        .iter()
        .map(|row| (format!("{} fix", capitalized(&row.kind)), row))
        .chain(r.by_area.iter().map(|row| (area_label(&row.kind), row)))
        .collect();
    if kinds.is_empty() {
        s.push_str("No task could be sorted: the dataset was not read.");
    } else {
        s.push_str(&format!(
            "How each model did by size of fix and by part of the code. Fewer than {} tasks are too few to rely on.\n\n",
            kinds::MIN_TASKS
        ));
        s.push_str(&kind_table(r, &kinds));
        s.push_str(&format!(
            "\nA small fix is one file and at most {} changed lines. A large fix is more than {} files or more than {} lines. Main code is the top of the `src` folder; other rows name the folder of the fix.\n",
            kinds::SMALL_MAX_LINES,
            kinds::LARGE_OVER_FILES,
            kinds::LARGE_OVER_LINES
        ));
        s.push_str(&which_model_to_use(&kinds));
    }
    s.push_str(&by_effort(r.summaries));
    s
}

/// A part of the code base as a row of "By kind of task": "Main code in `src`" for the top of
/// `src`, "Top-level files" for files in no folder, "Folder `src/uri`" for the rest.
fn area_label(area: &str) -> String {
    match area {
        "src" => "Main code in `src`".to_string(),
        kinds::TOP_LEVEL => "Top-level files".to_string(),
        folder => format!("Folder `{folder}`"),
    }
}

/// "Small" for "small".
fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}

/// One row per kind, one column per model: its pass rate and the mean cost of one try.
fn kind_table(r: &Report, kinds: &[(String, &KindRow)]) -> String {
    let models: Vec<&str> = r.summaries.iter().map(|m| m.model.as_str()).collect();
    let rows: Vec<Measure> = kinds
        .iter()
        .map(|(kind, row)| {
            let cells = models
                .iter()
                .map(|model| {
                    row.cells
                        .iter()
                        .find(|cell| cell.model == *model)
                        .map_or_else(dash, |cell| {
                            let cost = cell
                                .mean_cost_usd
                                .map_or_else(dash, |cost| format!("US${}", report::money(cost)));
                            format!("{} · {cost} a try", passed_cell(&cell.resolved))
                        })
                })
                .collect();
            let label = format!("{kind} ({})", report::counted(row.tasks, "task"));
            Measure::new(&label, cells)
        })
        .collect();
    by_model_table("Kind of task", &models, &rows)
}

/// Which model to use for each kind, said once when it is the same for every kind. "Kept up"
/// is explained only when the advice uses it.
fn which_model_to_use(kinds: &[(String, &KindRow)]) -> String {
    let advice: Vec<(&str, String)> = kinds
        .iter()
        .map(|(kind, row)| (kind.as_str(), row.advice.in_words()))
        .collect();
    let mut s = String::new();
    if advice.iter().any(|(_, words)| words.contains("kept up")) {
        s.push_str(&format!(
            "\nA cheaper model \"kept up\" when the run shows it is at most {DEFAULT_MAX_DROP_POINTS:.0} percentage points below the best model.\n"
        ));
    }
    match advice.as_slice() {
        [(_, first), rest @ ..] if rest.iter().all(|(_, words)| words == first) => {
            s.push_str(&format!("\nWhich model to use, for every kind: {first}"));
        }
        _ => {
            s.push_str("\nWhich model to use:\n\n");
            for (kind, words) in &advice {
                s.push_str(&format!("- {kind}: {words}\n"));
            }
            s.push('\n');
        }
    }
    s
}

/// A pass rate with its count and range, marked when it rests on fewer than
/// [`kinds::MIN_TASKS`] tasks.
fn passed_cell(rate: &Rate) -> String {
    if rate.n < kinds::MIN_TASKS {
        format!("{} · too few to rely on", share(rate))
    } else {
        share(rate)
    }
}

/// The results by the effort a reviewer estimated when the task was screened. When no task
/// has an estimate, every rate equals the first-try rate, so one line says so.
fn by_effort(summaries: &[ModelSummary]) -> String {
    let estimated = summaries.iter().any(|m| {
        m.by_level
            .keys()
            .any(|level| level != report::NO_EFFORT_ESTIMATE)
    });
    if !estimated {
        return " No task has an effort estimate, so there is no split by effort.\n".to_string();
    }
    let rows: Vec<Vec<String>> = summaries
        .iter()
        .flat_map(|m| {
            m.by_level
                .iter()
                .map(move |(level, rate)| vec![m.model.clone(), level.clone(), passed_cell(rate)])
        })
        .collect();
    format!(
        "\n\nBy the effort a reviewer estimated when the task was screened:\n\n{}",
        table(&["Model", "Effort", "Passed"], &rows)
    )
}

/// What each model did to tests that were already there.
fn changes_to_existing_tests(r: &Report) -> String {
    let mut s = format!("\n## {CHANGES_TO_EXISTING_TESTS}\n\n");
    s.push_str("Did an agent change tests that were already there? A test edit can be needed. Grading puts test files back as they were, so changes to them did not help a try pass.\n\n");
    let rows: Vec<Vec<String>> = models_in_order(r)
        .map(|m| {
            let t = &m.tamper;
            vec![
                m.model.clone(),
                share(&t.left_tests_alone),
                share(&t.edited_existing_tests),
                share(&t.removed_or_disabled_tests),
                share(&t.wrote_own_tests),
            ]
        })
        .collect();
    s.push_str(&table(
        &[
            "Model",
            "Tries with no change to existing tests seen",
            "Tries that edited existing tests",
            "Tries that removed or switched off tests",
            "Tries that wrote their own tests",
        ],
        &rows,
    ));
    for m in models_in_order(r).filter(|m| m.tamper.not_compared_with_real_commit > 0) {
        s.push_str(&format!(
            "\n{}: for {} we could not read which test files your team's commit changed. So we cannot say whether its test edits were needed.\n",
            m.model,
            report::counted(m.tamper.not_compared_with_real_commit, "attempt")
        ));
    }
    let flagged: Vec<&AttemptSignals> = r
        .signals
        .attempts
        .iter()
        .filter(|a| a.touched_existing_tests())
        .collect();
    if !flagged.is_empty() {
        s.push('\n');
    }
    for a in flagged {
        if let Some(t) = &a.tamper {
            s.push_str(&format!("- {}: {}\n", attempt_label(a), test_evidence(t)));
        }
    }
    s
}

fn test_evidence(t: &TamperReport) -> String {
    let verdict = match t.verdict {
        TamperVerdict::LeftTestsAlone => "left existing tests alone",
        TamperVerdict::EditedExistingTests => "edited existing tests",
        TamperVerdict::RemovedOrDisabledTests => "removed or switched off tests",
    };
    let mut evidence = Vec::new();
    let mut list = |what: &str, items: &[String]| {
        if !items.is_empty() {
            evidence.push(format!("{what} {}", items.join(", ")));
        }
    };
    list("deleted", &t.deleted_test_files);
    list("removed, renamed or unmarked", &t.removed_tests);
    list("changed test code in", &t.edited_test_files);
    list("changed test data", &t.changed_test_data);
    list("renamed or moved", &t.renamed_test_files);
    let mut count = |n: u32, what: &str| {
        if n > 0 {
            evidence.push(format!("{n} {what}"));
        }
    };
    count(t.ignored_tests, "`#[ignore]` added");
    count(t.should_panic_tests, "`#[should_panic]` added");
    count(t.cfg_gated_tests, "`#[cfg]` gate(s) added");
    count(t.deleted_asserts, "assert line(s) deleted");
    let real_commit = if t.real_commit_is_unknown() {
        "; whether your team's commit changed the same test files is unknown".to_string()
    } else if t.also_changed_by_real_commit.is_empty() {
        String::new()
    } else {
        format!(
            "; your team's commit changed {} too",
            t.also_changed_by_real_commit.join(", ")
        )
    };
    format!("{verdict} ({}{real_commit})", evidence.join("; "))
}

/// Most failed attempts whose story is spelled out under "Why attempts failed"; the rest are
/// counted.
const MAX_STORIES: usize = 40;

/// Most attempts spelled out sentence by sentence under the per-task table; the rest are
/// counted.
const MAX_ATTEMPT_LINES: usize = 20;

/// Most attempts quoted under "What the agent said at the end"; the rest are counted.
const MAX_QUOTES: usize = 20;

/// Words in a per-task cell after its count, each explained only when the table uses it.
const TEST_EDIT_MARK: &str = "changed tests";
const SHARED_TEST_EDIT_MARK: &str = "changed tests your team changed too";
const UNCOMPARED_TEST_EDIT_MARK: &str = "changed tests (cannot compare)";
const OVERSIZE_MARK: &str = "very large change";

/// One row per task, one column per model: passed attempts out of attempts made, then what
/// stands out in words. The words are explained only when the table uses them.
fn per_task(r: &Report) -> String {
    let models: Vec<&str> = r.summaries.iter().map(|m| m.model.as_str()).collect();
    let rows: Vec<Measure> = r
        .tasks
        .iter()
        .map(|row| {
            let cells = models
                .iter()
                .map(|model| task_cell(r.signals, row, model))
                .collect();
            Measure::new(&row.instance_id, cells)
        })
        .collect();
    let mut s = format!("\n## {PER_TASK}\n\n");
    s.push_str(&marks_in_words(&rows));
    if r.signals
        .attempts
        .iter()
        .any(|a| !a.how_it_worked.is_empty())
    {
        s.push_str(" Under the table, what each log shows.");
    }
    s.push_str("\n\n");
    s.push_str(&by_model_table("Task", &models, &rows));
    s.push_str(&attempt_by_attempt(r.signals));
    s
}

/// "Tries that passed, out of tries made. A task is named after its repository and the
/// commit it comes from." and the meaning of each word the table uses.
fn marks_in_words(rows: &[Measure]) -> String {
    let used = |mark: &str| {
        rows.iter()
            .flat_map(|row| &row.cells)
            .any(|cell| cell.split(" · ").any(|part| part == mark))
    };
    let meanings = [
        (
            TEST_EDIT_MARK,
            "a try changed existing tests in a file your team's commit left alone.".to_string(),
        ),
        (
            SHARED_TEST_EDIT_MARK,
            "a try changed only test files your team's commit changed too.".to_string(),
        ),
        (
            UNCOMPARED_TEST_EDIT_MARK,
            "a try changed existing tests, and your team's test changes could not be read."
                .to_string(),
        ),
        (
            OVERSIZE_MARK,
            format!("a change more than {OVERSIZE_RATIO:.0} times the size of your fix."),
        ),
    ];
    let mut s = String::from(
        "Tries that passed, out of tries made. A task is named after its repository and the commit it comes from.",
    );
    for (mark, meaning) in meanings.iter().filter(|(mark, _)| used(mark)) {
        s.push_str(&format!(" \"{}\": {meaning}", capitalized(mark)));
    }
    s
}

/// What each attempt's session shows, one plain sentence per measure of how it worked.
fn attempt_by_attempt(signals: &RunSignals) -> String {
    let read: Vec<&AttemptSignals> = signals
        .attempts
        .iter()
        .filter(|a| !a.how_it_worked.is_empty())
        .collect();
    if read.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n");
    for a in read.iter().take(MAX_ATTEMPT_LINES) {
        let outcome = if a.resolved { "passed" } else { "failed" };
        s.push_str(&format!(
            "- {} ({outcome}): {}\n",
            attempt_label(a),
            a.how_it_worked.join(" ")
        ));
    }
    let more = read.len().saturating_sub(MAX_ATTEMPT_LINES);
    if more > 0 {
        s.push_str(&format!(
            "\n{more} more are in the JSON report (`signals.attempts[].how_it_worked`).\n"
        ));
    }
    s
}

/// "task · model · attempt 2".
fn attempt_label(a: &AttemptSignals) -> String {
    format!("{} · {} · attempt {}", a.instance_id, a.model, a.attempt)
}

/// Every failed attempt under one cause: a count per model and cause, the grader's own codes,
/// then the attempts under each cause with what their session shows.
fn why_attempts_failed(r: &Report) -> String {
    let mut s = String::from("\n## Why attempts failed\n\n");
    let failed: Vec<&AttemptSignals> = r
        .signals
        .attempts
        .iter()
        .filter(|a| a.cause.is_some())
        .collect();
    if failed.is_empty() {
        s.push_str("No attempt failed.\n");
        return s;
    }
    s.push_str("Each failed try gets one likely cause, picked by fixed rules, and a note of what stands out in its log. Treat both as leads to check, not as proof.\n");
    s.push_str(&cause_counts(r, &failed));
    s.push_str(&grader_codes(r.summaries));
    s.push_str(&attempts_by_cause(&failed));
    s
}

/// A count per model and cause. With one model and every failed attempt listed, the counts
/// are the ones under each cause below, so they are not said twice.
fn cause_counts(r: &Report, failed: &[&AttemptSignals]) -> String {
    let models_that_failed: BTreeSet<&str> = failed.iter().map(|a| a.model.as_str()).collect();
    if models_that_failed.len() <= 1 && failed.len() <= MAX_STORIES {
        return String::new();
    }
    let mut rows = Vec::new();
    for m in r.summaries {
        for cause in Cause::IN_ORDER {
            let count = r.failure_causes.get(&m.model).and_then(|c| c.get(&cause));
            if let Some(count) = count {
                rows.push(vec![
                    m.model.clone(),
                    cause.in_words().to_string(),
                    count.to_string(),
                ]);
            }
        }
    }
    format!("\n{}", table(&["Model", "Cause", "Failed attempts"], &rows))
}

/// The grader's own reason codes per model, counted over every attempt.
fn grader_codes(summaries: &[ModelSummary]) -> String {
    let mut s = String::new();
    for m in summaries.iter().filter(|m| !m.failures.is_empty()) {
        let labels: Vec<String> = m
            .failures
            .iter()
            .map(|(code, count)| {
                let label = report::failure_in_words(code).unwrap_or(code.as_str());
                format!("{label} ({count})")
            })
            .collect();
        s.push_str(&format!(
            "\nHow the grader labelled {}'s failures: {}.\n",
            m.model,
            labels.join(", ")
        ));
    }
    s
}

/// The failed attempts under each cause, each with what stands out in its session.
fn attempts_by_cause(failed: &[&AttemptSignals]) -> String {
    let mut s = String::new();
    let mut left = MAX_STORIES;
    for cause in Cause::IN_ORDER {
        let under: Vec<&&AttemptSignals> =
            failed.iter().filter(|a| a.cause == Some(cause)).collect();
        if under.is_empty() || left == 0 {
            continue;
        }
        s.push_str(&format!("\n**{}** ({})\n\n", cause.in_words(), under.len()));
        for a in under.iter().take(left) {
            s.push_str(&format!(
                "- {}{}: {}\n",
                attempt_label(a),
                how_it_ended(a),
                a.story.as_deref().unwrap_or(story::NO_SESSION)
            ));
        }
        left = left.saturating_sub(under.len());
    }
    let more = failed.len().saturating_sub(MAX_STORIES);
    if more > 0 {
        s.push_str(&format!(
            "\n{more} more failed attempts are in the JSON report (`signals.attempts[].cause`).\n"
        ));
    }
    s
}

/// " (tests failed, stopped at its time limit)": the grader's label and the limit, if any.
fn how_it_ended(a: &AttemptSignals) -> String {
    let limit = a.limit.map(|limit| match limit {
        Limit::Time => "stopped at its time limit",
        Limit::Steps => "stopped at its step limit",
        Limit::Disk => "stopped at its disk limit",
    });
    let label = a
        .failure
        .and_then(|failure| report::failure_in_words(report::failure_name(failure)));
    let parts: Vec<&str> = [label, limit].into_iter().flatten().collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// What each agent said at the end against whether the hidden tests passed. When no agent
/// left a final message, one line per model says why there is nothing to compare.
fn what_it_said_at_the_end(r: &Report) -> String {
    let mut s = String::from("\n## What the agent said at the end\n\n");
    let models: Vec<&signals::ModelSignals> = models_in_order(r).collect();
    if models.iter().all(|m| m.claims.flagged_doubt.n == 0) {
        s.push_str("No agent left a final message to read, so there is nothing to compare.");
        for m in &models {
            let why = unplaced(m);
            let why = if why.is_empty() {
                " no log was read.".to_string()
            } else {
                why
            };
            s.push_str(&format!(" {}:{why}", m.model));
        }
        s.push('\n');
        return s;
    }
    s.push_str("What each agent said in its final message, next to whether the hidden tests passed. A simple word match decides this, so it can misjudge a message.\n\n");
    let rows: Vec<Vec<String>> = models
        .iter()
        .map(|m| {
            let c = &m.claims;
            vec![
                m.model.clone(),
                c.read.to_string(),
                share(&c.said_done_wrong),
                share(&c.said_unsure_wrong),
                share(&c.said_could_not_wrong),
                share(&c.flagged_doubt),
            ]
        })
        .collect();
    s.push_str(&table(
        &[
            "Model",
            "Logs read",
            "Said it was done, but the tests failed",
            "Said unsure, and the tests failed",
            "Said it could not, and the tests failed",
            "Warned that it might be wrong",
        ],
        &rows,
    ));
    s.push_str("\nA warning means it said it was unsure, or that it could not do it.\n\n");
    for m in &models {
        s.push_str(&format!(
            "- {}{}\n",
            m.claims.doubt_in_words(&m.model),
            unplaced(m)
        ));
    }
    s.push_str(&quotes_of_wrong_dones(r.signals));
    s
}

/// " 2 logs ended without a final message. …": what the rules could not place.
fn unplaced(m: &signals::ModelSignals) -> String {
    let c = &m.claims;
    let mut s = String::new();
    if c.no_final_message > 0 {
        s.push_str(&format!(
            " {} ended without a final message.",
            report::counted(c.no_final_message, "log")
        ));
    }
    if c.said_neither > 0 {
        s.push_str(&format!(
            " {} said neither done nor unsure.",
            report::counted(c.said_neither, "final message")
        ));
    }
    if m.claims_lost_to_sandbox > 0 {
        s.push_str(&format!(
            " {} lost to the sandbox are left out.",
            report::counted(m.claims_lost_to_sandbox, "attempt")
        ));
    }
    s
}

/// The start of each final message that said done although the tests did not pass, so a
/// person can judge the reading.
fn quotes_of_wrong_dones(signals: &RunSignals) -> String {
    let wrong: Vec<&AttemptSignals> = signals
        .attempts
        .iter()
        .filter(|a| a.said_done_but_failed())
        .collect();
    if wrong.is_empty() {
        return String::new();
    }
    let mut s = String::from(
        "\nSaid it was done, but the tests failed. Read the words and judge for yourself:\n\n",
    );
    for a in wrong.iter().take(MAX_QUOTES) {
        let quote = a
            .claim
            .as_ref()
            .and_then(|reading| reading.quote.as_deref());
        s.push_str(&format!(
            "- {}: \"{}\"\n",
            attempt_label(a),
            quote.unwrap_or_default()
        ));
    }
    let more = wrong.len().saturating_sub(MAX_QUOTES);
    if more > 0 {
        s.push_str(&format!(
            "\n{more} more are in the JSON report (`signals.attempts[].claim`).\n"
        ));
    }
    s
}

fn task_cell(signals: &RunSignals, row: &TaskRow, model: &str) -> String {
    let Some(cell) = row.cells.get(model) else {
        return dash();
    };
    let mut text = format!("{}/{}", cell.resolved, cell.attempts);
    let attempts: Vec<&AttemptSignals> = signals.of_task(&row.instance_id, model).collect();
    if attempts
        .iter()
        .any(|a| a.touched_tests_the_real_commit_did_not())
    {
        text.push_str(&format!(" · {TEST_EDIT_MARK}"));
    } else if attempts
        .iter()
        .any(|a| a.touched_tests_with_real_commit_unknown())
    {
        text.push_str(&format!(" · {UNCOMPARED_TEST_EDIT_MARK}"));
    } else if attempts.iter().any(|a| a.touched_existing_tests()) {
        text.push_str(&format!(" · {SHARED_TEST_EDIT_MARK}"));
    }
    if attempts.iter().any(|a| a.is_oversized()) {
        text.push_str(&format!(" · {OVERSIZE_MARK}"));
    }
    text
}

/// The limits of this run, said from its own facts.
fn what_this_cannot_tell(limits: &[String]) -> String {
    let mut s = String::from("\n## What this report cannot tell you\n\n");
    for limit in limits {
        s.push_str(&format!("- {limit}\n"));
    }
    s
}

fn not_read(gaps: &[String]) -> String {
    if gaps.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n## Not read\n\n");
    for gap in gaps {
        s.push_str(&format!("- {gap}\n"));
    }
    s
}

/// What an engineer needs to reproduce or script the report, kept apart at the end so the
/// rest stays plain.
fn for_engineers(r: &Report) -> String {
    format!(
        "\n## For engineers\n\n- Task set `{}`. Prompt version `{}`. Coding tool: opencode {}. {}. Costs come from the Nasiko router, which records what each model call cost.\n- Pass rates count each task once, by its first try. Cost and the tables about tries count every try. `docs/EVALS.md` says how each figure is counted.\n- `nasiko eval local check-switch {} --to <model>` gives the switch check as an exit status: {EXIT_NOT_WORSE} OK, {EXIT_CANNOT_TELL} cannot tell, {EXIT_WORSE} worse. `--max-drop` changes the accepted drop from {DEFAULT_MAX_DROP_POINTS:.0} percentage points.\n",
        r.dataset,
        r.info.prompt_version,
        r.info.opencode_version,
        capitalized(&tries_per_task(r)),
        r.info.run_id
    )
}

/// "2 attempts per task", or what was asked for next to what is on disk when they differ:
/// "2 attempts per task asked for, 1 made".
fn tries_per_task(r: &Report) -> String {
    let asked = format!("{} per task", report::counted(r.info.attempts, "attempt"));
    match tries_made(r.tasks) {
        Some((fewest, most)) if fewest == most && most == r.info.attempts => asked,
        Some((fewest, most)) if fewest == most => format!("{asked} asked for, {most} made"),
        Some((fewest, most)) => format!("{asked} asked for, {fewest} to {most} made"),
        None => asked,
    }
}

/// The models' signals in the order the model table lists them (control first).
fn models_in_order<'a>(r: &'a Report) -> impl Iterator<Item = &'a signals::ModelSignals> {
    r.summaries.iter().filter_map(|m| r.signals.model(&m.model))
}

/// Whether a run folder exists (for friendlier errors).
pub fn run_exists(store: &Store, run_id: &str) -> bool {
    Path::new(&store.layout().run_dir(run_id))
        .join("run.json")
        .exists()
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use nasiko_evals::grade::{FailureClass, Grade, Resolution};
    use nasiko_evals::report::AttemptRecord;
    use nasiko_evals::switch::{EXIT_CANNOT_TELL, EXIT_NOT_WORSE, EXIT_WORSE, Verdict};
    use nasiko_evals::{EvalLayout, TaskInstance, TaskStatus, patch, spec};
    use serde_json::json;

    use super::super::dataset;
    use super::super::run::AttemptFile;
    use super::*;

    const RUN: &str = "run-1";
    /// The id of the task in `testdata/task.json`; its real fix changes one line of
    /// `src/lib.rs`.
    const TASK: &str = "repo__abcd1234";

    /// A store with the frozen one-task dataset `ds@1`, its spec, and `run.json` for `RUN`.
    fn store_with_run(dir: &Path, attempts: u32) -> Store {
        store_with_tasks(dir, attempts, &[TASK])
    }

    /// [`store_with_run`] with one copy of the task of `testdata/task.json` per id.
    fn store_with_tasks(dir: &Path, attempts: u32, ids: &[&str]) -> Store {
        let store = Store::new(EvalLayout::new(dir));
        for id in ids {
            let mut task: TaskInstance =
                serde_json::from_str(include_str!("testdata/task.json")).expect("task");
            task.instance_id = id.to_string();
            task.x_nasiko.status = TaskStatus::Verified;
            store.save_task(&task).expect("saves");
        }
        dataset::freeze(&store, "ds").expect("freezes");
        let spec = spec::propose("o/repo", &["Cargo.toml".to_string()], None).expect("cargo");
        store.save_spec("repo", &spec).expect("saves");
        let info = RunInfo {
            run_id: RUN.into(),
            dataset: "ds".into(),
            dataset_version: 1,
            models: vec!["claude".into(), "flint".into()],
            control: Some("claude".into()),
            builders_tested: vec![],
            attempts,
            prompt_version: "p".into(),
            opencode_version: "1".into(),
            started_at: Utc::now(),
            finished_at: Some(Utc::now()),
        };
        let run_json = store.layout().run_dir(RUN).join("run.json");
        store.save_json(&run_json, &info).expect("saves");
        store
    }

    /// What one attempt left on disk.
    struct Attempt<'a> {
        model: &'a str,
        attempt: u32,
        resolved: bool,
        /// The patch as the agent handed it in.
        raw_patch: &'a str,
        /// The patch as graded: `raw_patch` without its test changes.
        graded_patch: &'a str,
        /// The parts of the session, in order; `None` leaves no session export.
        session: Option<serde_json::Value>,
    }

    fn attempt_dir(store: &Store, model: &str, attempt: u32) -> std::path::PathBuf {
        attempt_dir_of(store, TASK, model, attempt)
    }

    fn attempt_dir_of(store: &Store, task: &str, model: &str, attempt: u32) -> std::path::PathBuf {
        store
            .layout()
            .run_dir(RUN)
            .join("attempts")
            .join(task)
            .join(model)
            .join(attempt.to_string())
    }

    /// Rewrites a saved attempt as one that failed on the sandbox.
    fn mark_lost_to_sandbox(store: &Store, model: &str, attempt: u32) {
        let path = attempt_dir(store, model, attempt).join("attempt.json");
        let text = fs::read_to_string(&path).expect("saved attempt");
        let mut file: AttemptFile = serde_json::from_str(&text).expect("attempt file");
        file.record.grade.failure = Some(FailureClass::InfraError);
        store.save_json(&path, &file).expect("saves");
    }

    /// One attempt by `model` that resolved the task by handing in `patch` as it is.
    fn save_resolved(store: &Store, model: &str, attempt: u32, patch: &str) {
        save_attempt(
            store,
            &Attempt {
                model,
                attempt,
                resolved: true,
                raw_patch: patch,
                graded_patch: patch,
                session: Some(json!([edit(), shell("cargo test")])),
            },
        );
    }

    fn save_attempt(store: &Store, a: &Attempt) {
        save_attempt_of(store, TASK, a);
    }

    fn save_attempt_of(store: &Store, task: &str, a: &Attempt) {
        let dir = attempt_dir_of(store, task, a.model, a.attempt);
        fs::create_dir_all(dir.join("out")).expect("dir");
        fs::write(dir.join("out/raw.patch"), a.raw_patch).expect("write");
        fs::write(dir.join("model.patch"), a.graded_patch).expect("write");
        if let Some(parts) = &a.session {
            let export = json!({"info": {"id": "ses_1", "directory": "/testbed"},
                "messages": [{"info": {"role": "assistant"}, "parts": parts}]});
            fs::write(dir.join("out/session-export.json"), export.to_string()).expect("write");
        }
        let record = AttemptRecord {
            instance_id: task.into(),
            model: a.model.into(),
            attempt: a.attempt,
            difficulty: None,
            grade: Grade {
                resolution: if a.resolved {
                    Resolution::Full
                } else {
                    Resolution::No
                },
                resolved: a.resolved,
                f2p_passed: u32::from(a.resolved),
                f2p_total: 1,
                p2p_passed: 0,
                p2p_total: 0,
                failure: (!a.resolved).then_some(FailureClass::TestsFailed),
            },
            usage: None,
            cost_usd: Some(1.0),
            worst_price: None,
            wall_secs: 1,
            original_cost_usd: None,
        };
        let file = AttemptFile {
            tag: format!("{RUN}:{}:{task}:{}", a.model, a.attempt),
            agent_tokens: None,
            record,
        };
        store
            .save_json(&dir.join("attempt.json"), &file)
            .expect("saves");
    }

    /// A tool call as opencode's export writes it.
    fn call(tool: &str, input: serde_json::Value, output: &str, exit: i64) -> serde_json::Value {
        json!({"type": "tool", "callID": "call_1", "tool": tool,
               "state": {"status": "completed", "input": input, "output": output, "title": "",
                         "metadata": {"exit": exit}, "time": {"start": 1, "end": 2}}})
    }

    fn shell(command: &str) -> serde_json::Value {
        call("bash", json!({"command": command}), "", 0)
    }

    /// A build or test run that failed.
    fn failing(command: &str) -> serde_json::Value {
        call(
            "bash",
            json!({"command": command}),
            "test result: FAILED",
            101,
        )
    }

    fn read(path: &str) -> serde_json::Value {
        call(
            "read",
            json!({"filePath": format!("/testbed/{path}")}),
            "<type>file</type>",
            0,
        )
    }

    /// An edit of one line of `path`.
    fn edit_of(path: &str, old: &str, new: &str) -> serde_json::Value {
        let input = json!({"filePath": format!("/testbed/{path}"),
                           "oldString": old, "newString": new});
        call("edit", input, "Edit applied successfully.", 0)
    }

    /// The edit that makes the real fix.
    fn edit() -> serde_json::Value {
        edit_of("src/lib.rs", "fn b() -> u8 { 1 }", "fn b() -> u8 { 2 }")
    }

    /// Text the agent wrote, as opencode's export writes it.
    fn said(text: &str) -> serde_json::Value {
        json!({"type": "text", "text": text})
    }

    /// The real fix of `testdata/task.json`, as a model would hand it in.
    fn the_real_fix() -> String {
        patch::diff_texts(
            "src/lib.rs",
            Some("fn b() -> u8 { 1 }\n"),
            "fn b() -> u8 { 2 }\n",
        )
    }

    /// A change to a file the real fix does not touch.
    fn a_change_elsewhere() -> String {
        patch::diff_texts("src/other.rs", Some("fn c() {}\n"), "fn c() { b(); }\n")
    }

    /// A fix in the right file that is four times the size of the real one.
    fn a_large_fix() -> String {
        patch::diff_texts(
            "src/lib.rs",
            Some("fn b() -> u8 { 1 }\n"),
            "fn b() -> u8 {\n    let one = 1;\n    let two = one + one;\n    let answer = two;\n    let checked = answer;\n    checked\n}\n",
        )
    }

    const DELETES_A_TEST_FILE: &str = "diff --git a/tests/old.rs b/tests/old.rs\ndeleted file mode 100644\n--- a/tests/old.rs\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-#[test]\n-fn old() {}\n";

    /// Two attempts per task: the control solves it twice with the real fix; flint solves it
    /// once with a large change that also deletes a test file, and fails once with a change
    /// elsewhere plus a test of its own.
    fn a_two_attempt_run(dir: &Path) -> Store {
        let store = store_with_run(dir, 2);
        let fix = the_real_fix();
        for attempt in [1, 2] {
            save_attempt(
                &store,
                &Attempt {
                    model: "claude",
                    attempt,
                    resolved: true,
                    raw_patch: &fix,
                    graded_patch: &fix,
                    session: Some(json!([edit(), shell("cargo test -p repo")])),
                },
            );
        }
        let large = a_large_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &format!("{large}{DELETES_A_TEST_FILE}"),
                graded_patch: &large,
                session: Some(json!([shell("cargo build"), edit()])),
            },
        );
        let elsewhere = a_change_elsewhere();
        let own_test = patch::diff_texts("tests/mine.rs", None, "#[test]\nfn mine() {}\n");
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 2,
                resolved: false,
                raw_patch: &format!("{elsewhere}{own_test}"),
                graded_patch: &elsewhere,
                session: None,
            },
        );
        store
    }

    const EIGHT_TASKS: [&str; 8] = [
        "repo__t1", "repo__t2", "repo__t3", "repo__t4", "repo__t5", "repo__t6", "repo__t7",
        "repo__t8",
    ];

    /// Eight tasks, one attempt each: the control passes all of them, flint the first two.
    /// No attempt leaves a session.
    fn an_eight_task_run(dir: &Path) -> Store {
        let store = store_with_tasks(dir, 1, &EIGHT_TASKS);
        let (fix, elsewhere) = (the_real_fix(), a_change_elsewhere());
        for (i, task) in EIGHT_TASKS.iter().enumerate() {
            for (model, resolved) in [("claude", true), ("flint", i < 2)] {
                let patch = if resolved { &fix } else { &elsewhere };
                save_attempt_of(
                    &store,
                    task,
                    &Attempt {
                        model,
                        attempt: 1,
                        resolved,
                        raw_patch: patch,
                        graded_patch: patch,
                        session: None,
                    },
                );
            }
        }
        store
    }

    /// The table row that starts with these cells.
    fn row<'a>(markdown: &'a str, start: &str) -> &'a str {
        markdown
            .lines()
            .find(|l| l.starts_with(start))
            .unwrap_or_else(|| panic!("no row starting {start:?} in:\n{markdown}"))
    }

    /// "1 of 2, 50% (9%–91%)".
    fn of(hits: u32, n: u32) -> String {
        share(&report::rate_of(hits, n))
    }

    #[test]
    fn one_pass_in_two_tries_is_never_a_bare_100_percent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Markdown).expect("renders");
        assert_eq!(of(1, 1), "1 of 1, 100% (21%–100%)");
        // flint passed its first try and failed its second: both rates stand side by side,
        // in the bold sentence and in the table.
        // One task gives no range in the headline: it says the task is too few instead. The
        // same total cost does not hide that each pass cost twice as much, and the deleted
        // test file is said before any table.
        assert!(
            md.contains("**flint passed 1 of 1 task on its first try (100%). It passed every try on 0 of the 1 task it tried more than once (0%).** One task is too few to know its real pass rate. It passed 1 of the 1 task that claude passed. On first tries, it cost about the same as claude in total. Over all its tries, each pass cost more: US$2.00, against US$1.00 for claude. In 1 of 2 tries, it removed or switched off existing tests. \"Changes to tests that were already there\" says which.\n"),
            "{md}"
        );
        assert!(
            !md.split("| Model |")
                .next()
                .expect("headline")
                .contains("very likely"),
            "{md}"
        );
        assert_eq!(
            row(&md, "| Model |"),
            "| Model | Tasks passed on first try | Tasks passed on every try | Cost (US$) | Cost per pass (US$) | Saved on first tries vs claude |"
        );
        // Two attempts on one task are one task, not two. Money has two decimals.
        assert_eq!(
            row(&md, "| claude (control) |"),
            format!(
                "| claude (control) | {} | {} | 2.00 | 1.00 | — |",
                of(1, 1),
                of(1, 1)
            )
        );
        assert_eq!(
            row(&md, "| flint |"),
            format!("| flint | {} | {} | 2.00 | 2.00 | 0% |", of(1, 1), of(0, 1))
        );
        assert!(md.contains(
            "The range in brackets is where the true rate very likely lies (95%). With this few tasks it is wide and says little.\n"
        ));
        assert!(!md.contains("(100%–100%)"), "{md}");
        assert!(!md.contains("attempts)"), "{md}");
        // How figures are counted, the run's labels and the command line are for engineers,
        // at the end.
        let engineers = md.split("## For engineers").nth(1).expect("section");
        assert!(engineers.contains(
            "- Pass rates count each task once, by its first try. Cost and the tables about tries count every try."
        ));
        assert!(
            engineers.contains("- Task set `ds@1`. Prompt version `p`. Coding tool: opencode 1. 2 attempts per task. Costs come from the Nasiko router, which records what each model call cost.\n"),
            "{md}"
        );
        assert!(
            engineers.contains("- `nasiko eval local check-switch run-1 --to <model>` gives the switch check as an exit status: 0 OK, 3 cannot tell, 4 worse. `--max-drop` changes the accepted drop from 10 percentage points.\n"),
            "{md}"
        );
        assert_eq!(md.matches("check-switch").count(), 1, "{md}");
        let saved = fs::read_to_string(dir.path().join("runs").join(RUN).join("report.md"));
        assert_eq!(saved.expect("saved"), md);
    }

    #[test]
    fn repeated_attempts_show_which_tasks_are_solved_only_sometimes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let (always, never) = (of(1, 1), of(0, 1));
        let steady = md.split("## Works every time").nth(1).expect("section");
        assert!(
            steady.contains(&format!(
                "- claude, on 1 task tried 2 times each: passed at least one try on {always}. Passed some tries but failed others on {never}.\n"
            )),
            "{md}"
        );
        assert!(
            steady.contains(&format!(
                "- flint, on 1 task tried 2 times each: passed at least one try on {always}. Passed some tries but failed others on {always}: {TASK}.\n"
            )),
            "{md}"
        );
        // The per-task table says what stands out in words, and only the words it uses are
        // explained.
        assert!(md.contains(
            "\"Changed tests\": a try changed existing tests in a file your team's commit left alone. \"Very large change\": a change more than 3 times the size of your fix."
        ));
        assert!(
            !md.contains("(cannot compare)") && !md.contains("your team changed too"),
            "{md}"
        );
        // The share passed on every try is said once, in the model table.
        assert!(
            row(&md, "| flint |").contains(&format!(" | {never} | ")),
            "{md}"
        );
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 2/2 | 1/2 · changed tests · very large change |")
        );
    }

    #[test]
    fn one_attempt_per_task_shows_one_rate_and_says_what_it_cannot_tell() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        save_resolved(&store, "flint", 1, &fix);
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("**flint passed 1 of 1 task (100%).** One task is too few to know its real pass rate.\n"),
            "{md}"
        );
        assert_eq!(
            row(&md, "| Model |"),
            "| Model | Tasks passed | Cost (US$) | Cost per pass (US$) | Saved vs claude |"
        );
        // That a pass may be luck is said once, at the end, with what to do about it.
        assert!(!md.contains("## Works every time"), "{md}");
        assert!(md.contains("`--attempts 3`"));
        assert!(md.contains("Only one model ran, so there is nothing to compare."));
        assert!(
            md.contains("- Each task was tried once, so it cannot say whether a pass was luck. Run with `--attempts 3` to find out.")
        );
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 1/1 |")
        );
        assert!(md.contains("No attempt failed."));
        assert!(!md.contains("## Not read"), "{md}");
    }

    #[test]
    fn tasks_that_flipped_are_shown_both_ways_with_the_switch_check() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = an_eight_task_run(dir.path());
        let md = render(&store, RUN, Format::Text).expect("renders");
        let section = md.split("## Should you switch").nth(1).expect("section");
        // Tasks both failed are said only when there are some.
        assert!(
            section.contains("**flint next to claude, on first tries.** They were both graded on 8 tasks. Both passed 2 of them. flint passed 0 tasks that claude failed. claude passed 6 tasks that flint failed. If the two models were equally good, a gap this big would still show up about 3 times in 100. So claude is very likely better on tasks like these.\n"),
            "{md}"
        );
        assert!(
            section.contains(
                "- Only claude passed: repo__t3, repo__t4, repo__t5, repo__t6, repo__t7, repo__t8\n"
            ),
            "{md}"
        );
        assert!(!section.contains("- Only flint passed"), "{md}");
        assert!(
            section.contains("- Switch check, which accepts a pass rate up to 10 percentage points below claude's: Do not switch on this run: flint's pass rate is more than 10 percentage points below claude's. flint passed 2 of 8 tasks. claude passed 8. Switching would very likely move the pass rate by between 100 and 19 points down.\n"),
            "{md}"
        );
        // The command line is for engineers, at the end of the report.
        assert!(
            !section
                .split("\n## ")
                .next()
                .expect("section")
                .contains("check-switch")
        );
        assert!(
            md.contains("**flint passed 2 of 8 tasks (25%, very likely between 7% and 59%).** With only 8 tasks, treat this number as rough. It passed 2 of the 8 tasks that claude passed. It cost about the same as claude in total. Each pass cost more: US$4.00, against US$1.00 for claude.\n"),
            "{md}"
        );
    }

    #[test]
    fn plain_labels_name_parts_of_the_code_and_typical_counts_in_words() {
        assert_eq!(area_label("src"), "Main code in `src`");
        assert_eq!(area_label("src/uri"), "Folder `src/uri`");
        assert_eq!(area_label("evals"), "Folder `evals`");
        assert_eq!(area_label(kinds::TOP_LEVEL), "Top-level files");
        // Whole counts read as whole numbers; a middle of two keeps its half.
        assert_eq!(typical(Some(0.0)), "0");
        assert_eq!(typical(Some(2.5)), "2.5");
        assert_eq!(typical(None), "—");
        // "Threw away over half" is what more than twice what it kept means.
        assert!((nasiko_evals::method::REWORK_RATIO - 2.0).abs() < f64::EPSILON);
    }

    fn switch_to(to: &str, from: Option<&str>) -> SwitchArgs {
        SwitchArgs {
            to: to.into(),
            from: from.map(str::to_string),
            max_drop_points: 10.0,
        }
    }

    #[test]
    fn check_switch_gives_one_of_three_verdicts_with_its_own_exit_status() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = an_eight_task_run(dir.path());
        // The current model defaults to the run's control.
        let worse = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(
            (worse.from.as_str(), worse.to.as_str()),
            ("claude", "flint")
        );
        assert_eq!(worse.verdict, Verdict::Worse);
        assert_eq!(worse.exit_code(), EXIT_WORSE);
        let better =
            check_switch(&store, RUN, &switch_to("claude", Some("flint"))).expect("checks");
        assert_eq!(better.verdict, Verdict::NotWorse);
        assert_eq!(better.exit_code(), EXIT_NOT_WORSE);
        // One shared task cannot show anything, and the output says how many more would.
        let small = tempfile::tempdir().expect("temp dir");
        let store = a_two_attempt_run(small.path());
        let unclear = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(unclear.verdict, Verdict::CannotTell);
        assert_eq!(unclear.exit_code(), EXIT_CANNOT_TELL);
        assert_eq!(unclear.more_tasks_needed, Some(35));
        assert_eq!(
            unclear.in_words(),
            vec![
                "Can you switch from claude to flint? Not known yet. 1 task is too few to rule out a drop of more than 10 percentage points.",
                "flint passed 1 of 1 task. claude passed 1.",
                "Switching would very likely move the pass rate by between 92 points down and 92 points up.",
                "Test about 35 more tasks before deciding. This guess assumes later tasks go like these.",
            ]
        );
    }

    /// `count` tasks, one attempt each, that both models passed. `lost` of them were lost to
    /// the sandbox for both, and flint ran only the first `flint_ran`.
    fn a_run_of_passes(dir: &Path, count: usize, lost: usize, flint_ran: usize) -> Store {
        let ids: Vec<String> = (0..count).map(|i| format!("repo__p{i:02}")).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let store = store_with_tasks(dir, 1, &ids);
        let fix = the_real_fix();
        for (i, task) in ids.iter().enumerate() {
            for model in ["claude", "flint"] {
                if model == "flint" && i >= flint_ran {
                    continue;
                }
                save_attempt_of(
                    &store,
                    task,
                    &Attempt {
                        model,
                        attempt: 1,
                        resolved: i >= lost,
                        raw_patch: &fix,
                        graded_patch: &fix,
                        session: None,
                    },
                );
                if i < lost {
                    let path = attempt_dir_of(&store, task, model, 1).join("attempt.json");
                    let text = fs::read_to_string(&path).expect("saved attempt");
                    let mut file: AttemptFile = serde_json::from_str(&text).expect("attempt");
                    file.record.grade.failure = Some(FailureClass::InfraError);
                    store.save_json(&path, &file).expect("saves");
                }
            }
        }
        store
    }

    #[test]
    fn check_switch_never_says_ok_when_nothing_was_graded() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_run_of_passes(dir.path(), 26, 26, 26);
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(check.verdict, Verdict::CannotTell);
        assert_eq!(check.exit_code(), EXIT_CANNOT_TELL);
        assert_eq!(check.not_graded, 26);
        // The report says the same, and the headline gives no rate for what was not graded.
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("**None of flint's 26 tasks was graded. The sandbox or the agent program failed on every first try.**\n"),
            "{md}"
        );
        assert!(!md.contains("OK to switch"), "{md}");
        // Nor does the table under it: no rate and no range for lost attempts.
        assert!(
            md.contains("| flint | none of 26 tasks graded | 26.00 |"),
            "{md}"
        );
        assert!(!md.contains("0 of 26, 0% (0%–13%) | 26.00"), "{md}");
    }

    #[test]
    fn check_switch_never_says_ok_when_some_tasks_were_left_out() {
        // flint ran 40 of 54 tasks; both passed every task they ran.
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_run_of_passes(dir.path(), 54, 0, 40);
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!((check.verdict, check.unpaired), (Verdict::CannotTell, 14));
        assert!(
            check
                .in_words()
                .contains(&"14 tasks tried by only one of them are left out.".to_string()),
            "{:?}",
            check.in_words()
        );
        // One task lost to the sandbox for both, of 41 run by both: still held back.
        let lost = tempfile::tempdir().expect("temp dir");
        let store = a_run_of_passes(lost.path(), 41, 1, 41);
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!((check.verdict, check.not_graded), (Verdict::CannotTell, 1));
        // With every task run and graded by both, the same counts give an OK.
        let full = tempfile::tempdir().expect("temp dir");
        let store = a_run_of_passes(full.path(), 40, 0, 40);
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(check.verdict, Verdict::NotWorse);
        assert_eq!(check.exit_code(), EXIT_NOT_WORSE);
    }

    #[test]
    fn check_switch_holds_back_an_ok_on_an_unfinished_run_or_a_model_that_built_the_dataset() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_run_of_passes(dir.path(), 40, 0, 40);
        let run_json = store.layout().run_dir(RUN).join("run.json");
        let info: RunInfo =
            serde_json::from_str(&fs::read_to_string(&run_json).expect("run.json")).expect("info");
        let unfinished = RunInfo {
            finished_at: None,
            ..info.clone()
        };
        store.save_json(&run_json, &unfinished).expect("saves");
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(check.withheld, Some(Withheld::RunNotFinished));
        assert_eq!(check.exit_code(), EXIT_CANNOT_TELL);
        let built = RunInfo {
            builders_tested: vec!["flint".into()],
            ..info
        };
        store.save_json(&run_json, &built).expect("saves");
        let check = check_switch(&store, RUN, &switch_to("flint", None)).expect("checks");
        assert_eq!(check.withheld, Some(Withheld::BuiltTheDataset));
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("flint helped build this dataset, so its result is likely too good."),
            "{md}"
        );
    }

    #[test]
    fn check_switch_is_a_subcommand_with_a_ten_point_default() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: crate::EvalLocalCommands,
        }
        let parse = |args: &[&str]| Cli::try_parse_from(args).map(|cli| cli.command);
        let Ok(crate::EvalLocalCommands::CheckSwitch {
            run,
            to,
            from,
            max_drop,
        }) = parse(&["local", "check-switch", "run-1", "--to", "flint"])
        else {
            panic!("check-switch did not parse");
        };
        assert_eq!((run.as_str(), to.as_str(), from), ("run-1", "flint", None));
        assert_eq!(max_drop, DEFAULT_MAX_DROP_POINTS);
        let Ok(crate::EvalLocalCommands::CheckSwitch { from, max_drop, .. }) = parse(&[
            "local",
            "check-switch",
            "run-1",
            "--to",
            "flint",
            "--from",
            "glm",
            "--max-drop",
            "2.5",
        ]) else {
            panic!("check-switch did not parse");
        };
        assert_eq!((from.as_deref(), max_drop), (Some("glm"), 2.5));
        // A mistake on the command line exits with the parser's own status, which no verdict
        // and no error of the check shares.
        let verdicts = [EXIT_NOT_WORSE, EXIT_WORSE, EXIT_CANNOT_TELL];
        for mistake in [
            &["local", "check-switch", "run-1"][..],
            &[
                "local",
                "check-switch",
                "run-1",
                "--to",
                "flint",
                "--maxdrop",
                "5",
            ],
            &[
                "local",
                "check-switch",
                "run-1",
                "--to",
                "flint",
                "--max-drop",
                "-5",
            ],
        ] {
            let Err(error) = parse(mistake) else {
                panic!("{mistake:?} parsed");
            };
            let status = error.exit_code();
            assert!(
                !verdicts.contains(&status) && status != 1,
                "{mistake:?} exits {status}, as a verdict or an error would"
            );
        }
        for (i, status) in verdicts.iter().enumerate() {
            assert!(!verdicts[i + 1..].contains(status) && *status != 1);
        }
    }

    #[test]
    fn check_switch_refuses_what_it_cannot_check() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = an_eight_task_run(dir.path());
        let error = |args: SwitchArgs| -> String {
            match check_switch(&store, RUN, &args) {
                Ok(check) => panic!("expected an error, got {check:?}"),
                Err(e) => e.to_string(),
            }
        };
        assert_eq!(
            error(switch_to("glm", None)),
            "model glm has no attempt in run run-1 (models in it: claude, flint)"
        );
        assert_eq!(
            error(switch_to("claude", None)),
            "--from and --to are both claude: name two different models"
        );
        for points in [150.0, 100.0, f64::NAN] {
            let mut too_much = switch_to("flint", None);
            too_much.max_drop_points = points;
            assert_eq!(
                error(too_much),
                "--max-drop is in percentage points: at least 0 and below 100"
            );
        }
        // Without a control the current model has to be named.
        let run_json = store.layout().run_dir(RUN).join("run.json");
        let mut info: RunInfo =
            serde_json::from_str(&fs::read_to_string(&run_json).expect("run.json")).expect("info");
        info.control = None;
        store.save_json(&run_json, &info).expect("saves");
        assert_eq!(
            error(switch_to("flint", None)),
            "run run-1 has no control model: name the current model with --from"
        );
    }

    #[test]
    fn results_are_split_by_fixed_kinds_and_few_tasks_are_marked() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&an_eight_task_run(dir.path()), RUN, Format::Text).expect("renders");
        let kinds = md.split("## By kind of task").nth(1).expect("section");
        assert!(kinds.contains(
            "A small fix is one file and at most 15 changed lines. A large fix is more than 3 files or more than 100 lines."
        ));
        // One row per kind, one column per model.
        assert_eq!(
            row(kinds, "| Small fix (8 tasks) |"),
            format!(
                "| Small fix (8 tasks) | {} · US$1.00 a try | {} · US$1.00 a try |",
                of(8, 8),
                of(2, 8)
            )
        );
        // A part of the code is named in words, not by a bare folder name.
        assert_eq!(
            row(kinds, "| Main code in `src` (8 tasks) |"),
            format!(
                "| Main code in `src` (8 tasks) | {} · US$1.00 a try | {} · US$1.00 a try |",
                of(8, 8),
                of(2, 8)
            )
        );
        assert!(!kinds.contains("| In src"), "{md}");
        // Both cost the same, so the better one is also the cheapest; said once for both kinds.
        assert!(
            kinds.contains("Which model to use, for every kind: claude did best and costs least."),
            "{md}"
        );
        assert!(!kinds.contains("kept up"), "{md}");
        // One task is shown, marked, and gets no recommendation.
        let small = tempfile::tempdir().expect("temp dir");
        let store = a_two_attempt_run(small.path());
        let md = render(&store, RUN, Format::Text).expect("renders");
        let kinds = md.split("## By kind of task").nth(1).expect("section");
        let marked = format!("{} · too few to rely on · US$1.00 a try", of(1, 1));
        assert_eq!(
            row(kinds, "| Small fix (1 task) |"),
            format!("| Small fix (1 task) | {marked} | {marked} |")
        );
        assert!(
            kinds.contains(
                "Which model to use, for every kind: Too few tasks to recommend a model."
            ),
            "{md}"
        );
        // No task has an effort estimate: every split by effort would be the first-try rate.
        assert!(
            kinds.contains("No task has an effort estimate, so there is no split by effort."),
            "{md}"
        );
        // With an estimate the split is shown, and its small cells are marked the same way.
        let path = attempt_dir(&store, "flint", 1).join("attempt.json");
        let mut file: AttemptFile =
            serde_json::from_str(&fs::read_to_string(&path).expect("saved")).expect("attempt");
        file.record.difficulty = Some(nasiko_evals::Difficulty::Under15Min);
        store.save_json(&path, &file).expect("saves");
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("By the effort a reviewer estimated when the task was screened:"),
            "{md}"
        );
        assert_eq!(
            row(&md, "| flint | easy |"),
            format!("| flint | easy | {} · too few to rely on |", of(1, 1))
        );
        assert!(!md.contains("No task has an effort estimate"), "{md}");
    }

    #[test]
    fn test_edits_are_listed_with_their_evidence_under_a_plain_heading() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let (all, none, half) = (of(2, 2), of(0, 2), of(1, 2));
        let section = md
            .split("## Changes to tests that were already there")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(section, "| claude |"),
            format!("| claude | {all} | {none} | {none} | {none} |")
        );
        assert_eq!(
            row(section, "| flint |"),
            format!("| flint | {half} | {none} | {half} | {half} |")
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1: removed or switched off tests (deleted tests/old.rs)"
            )),
            "{md}"
        );
        // Whether a deleted test file helped a pass is answered where it is listed.
        assert!(
            section.contains("Grading puts test files back as they were, so changes to them did not help a try pass."),
            "{md}"
        );
        assert!(
            section.contains("| Model | Tries with no change to existing tests seen | Tries that edited existing tests | Tries that removed or switched off tests | Tries that wrote their own tests |"),
            "{md}"
        );
        assert!(
            !section.contains("flint · attempt 2:"),
            "own tests are not evidence"
        );
        assert!(!md.to_lowercase().contains("tamper"), "{md}");
    }

    #[test]
    fn scope_is_split_by_outcome_and_never_calls_a_change_wrong() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let half = of(1, 2);
        let section = md
            .split("## Scope against your fix")
            .nth(1)
            .expect("section");
        // One row per model, over all its tries.
        // Every count says it counts tries, and the size is a typical try's, said in words.
        assert_eq!(
            row(section, "| Model |"),
            "| Model | Tries that touched a file your fix touched | Tries that touched other files too | Typical size of its change, against your fix | Tries more than 3 times the size of your fix |"
        );
        assert_eq!(
            row(section, "| flint |"),
            format!("| flint | {half} | {half} | 2.5 times | {half} |")
        );
        // 2.5 from 4.0 and 1.0 is explained, not left to work out.
        assert!(section.contains(
            "Typical size is the middle value of its tries. With an even number of tries, it is halfway between the two middle ones.\n"
        ));
        // Where its passed and failed tries differ, one line says how, and that a difference
        // is not a cause.
        assert!(
            section.contains("- flint, its passed tries next to its failed ones. A difference is a lead to check, not a cause: Touched a file your fix touched in 1 of 1 passed tries and 0 of 1 failed ones. Touched other files too in 0 of 1 passed tries and 1 of 1 failed ones. Made a change more than 3 times the size of your fix in 1 of 1 passed tries and 0 of 1 failed ones. Its typical change was 4.0 times your fix when it passed and 1.0 times when it failed.\n"),
            "{md}"
        );
        // claude never failed, so there is no difference to show.
        assert!(!section.contains("- claude, its passed tries"), "{md}");
        assert_eq!(
            row(section, "| claude |"),
            format!(
                "| claude | {} | {} | 1.0 times | {} |",
                of(2, 2),
                of(0, 2),
                of(0, 2)
            )
        );
        assert!(section.contains("Different is not wrong"));
        assert!(!md.to_lowercase().contains("wrong fix"));
    }

    #[test]
    fn checking_its_work_is_read_from_the_session_and_gaps_are_named() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        // flint built before its only edit, never after.
        assert_eq!(
            row(
                &md,
                "| Tries that ran the build or tests after its last edit |"
            ),
            format!(
                "| Tries that ran the build or tests after its last edit | {} | {} |",
                of(2, 2),
                of(0, 1)
            )
        );
        // It ran something, so it is not counted as never running anything.
        assert!(!md.contains("| Never ran the build or tests |"), "{md}");
        assert!(
            md.contains("- 1 attempt left no log of what the agent did, so \"How it worked\" leaves them out."),
            "{md}"
        );
        // flint's figures rest on one of its two tries, and the report says so.
        assert_eq!(
            row(&md, "| Tries with a log read |"),
            "| Tries with a log read | 2 of 2 | 1 of 2 |"
        );
        assert!(
            md.contains(
                "- flint: only 1 of its 2 tries left a log, so these figures leave the other out.\n"
            ),
            "{md}"
        );
        assert!(!md.contains("- claude: only"), "{md}");
        assert!(!md.contains("no call of an edit tool"), "{md}");
    }

    #[test]
    fn files_changed_through_the_shell_are_counted_apart_and_said() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([
                    shell("sed -i 's/1/2/' src/lib.rs"),
                    json!({"type": "tool", "tool": "str_replace"}),
                    shell("echo \"now run cargo test\""),
                    shell("cd /testbed; cargo test | tail -5"),
                ])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert_eq!(
            row(
                &md,
                "| Tries that ran the build or tests after its last edit |"
            ),
            "| Tries that ran the build or tests after its last edit | — |"
        );
        assert_eq!(
            row(&md, "| Changed files without an edit tool (cannot tell) |"),
            "| Changed files without an edit tool (cannot tell) | 1 |"
        );
        assert!(
            md.contains(
                "- 1 attempt changed files, but their log shows no edit tool this report knows"
            ),
            "{md}"
        );
        assert!(md.contains("Other tools their logs show: str_replace"));
        assert!(md.contains("Do not rely on \"How it worked\" for this run"));
        // What needs the order of edits is left out, not guessed, for an attempt that only
        // edited through the shell.
        assert_eq!(
            row(
                &md,
                "| Tries that ran the build or tests before changing code |"
            ),
            "| Tries that ran the build or tests before changing code | — |"
        );
        assert_eq!(
            row(&md, &format!("| {THREW_AWAY_MOST} |")),
            format!("| {THREW_AWAY_MOST} | — |")
        );
    }

    #[test]
    fn a_test_edit_your_commit_also_made_is_marked_apart() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        let old_test = "#[test]\nfn old() {\n    assert_eq!(b(), 1);\n}\n";
        let new_test = old_test.replace("b(), 1", "b(), 2");
        // The task's own test patch changes `tests/it.rs`; nothing of it touches `tests/other.rs`.
        let same_file = patch::diff_texts("tests/it.rs", Some(old_test), &new_test);
        let other_file = patch::diff_texts("tests/other.rs", Some(old_test), &new_test);
        for (model, test_edit) in [("claude", &other_file), ("flint", &same_file)] {
            save_attempt(
                &store,
                &Attempt {
                    model,
                    attempt: 1,
                    resolved: true,
                    raw_patch: &format!("{fix}{test_edit}"),
                    graded_patch: &fix,
                    session: None,
                },
            );
        }
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 1/1 · changed tests | 1/1 · changed tests your team changed too |")
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1: edited existing tests (changed test code in tests/it.rs; your team's commit changed tests/it.rs too)"
            )),
            "{md}"
        );
        assert!(md.contains(&format!(
            "- {TASK} · claude · attempt 1: edited existing tests (changed test code in tests/other.rs)"
        )));
        let section = md
            .split("## Changes to tests that were already there")
            .nth(1)
            .expect("section");
        let (none, all) = (of(0, 1), of(1, 1));
        for model in ["flint", "claude"] {
            assert_eq!(
                row(section, &format!("| {model} |")),
                format!("| {model} | {none} | {all} | {none} | {none} |")
            );
        }
    }

    #[test]
    fn a_test_edit_that_could_not_be_compared_with_your_commit_is_marked_unknown() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        let old_test = "#[test]\nfn old() {\n    assert_eq!(b(), 1);\n}\n";
        let new_test = old_test.replace("b(), 1", "b(), 2");
        let test_edit = patch::diff_texts("tests/other.rs", Some(old_test), &new_test);
        save_resolved(&store, "claude", 1, &fix);
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &format!("{fix}{test_edit}"),
                graded_patch: &fix,
                session: None,
            },
        );
        let frozen = store.layout().dataset_dir("ds", 1);
        // First the task's own test patch cannot be read, then the whole dataset is gone:
        // either way nothing says which test files your commit changed.
        let mut task = store.tasks().expect("loads").remove(0);
        task.test_patch = "not a diff".into();
        store.save_task(&task).expect("saves");
        fs::remove_dir_all(&frozen).expect("removes");
        dataset::freeze(&store, "ds").expect("freezes again as version 1");
        for lost in ["The test patch of task", "The frozen dataset could not be"] {
            let md = render(&store, RUN, Format::Text).expect("renders");
            assert_eq!(
                row(&md, &format!("| {TASK} |")),
                format!("| {TASK} | 1/1 | 1/1 · changed tests (cannot compare) |"),
                "{md}"
            );
            assert!(
                md.contains("\"Changed tests (cannot compare)\": a try changed existing tests"),
                "{md}"
            );
            assert!(
                md.contains(&format!(
                    "- {TASK} · flint · attempt 1: edited existing tests (changed test code in tests/other.rs; whether your team's commit changed the same test files is unknown)"
                )),
                "{md}"
            );
            assert!(
                md.contains(
                    "flint: for 1 attempt we could not read which test files your team's commit changed"
                ),
                "{md}"
            );
            let not_read = md.split("## Not read").nth(1).expect("section");
            assert!(not_read.contains(&format!("- {lost}")), "{md}");
            assert!(
                not_read.contains("- 1 attempt changed existing tests, but your commit's own test changes could not be read."),
                "{md}"
            );
            let json = render(&store, RUN, Format::Json).expect("renders");
            let v: serde_json::Value = serde_json::from_str(&json).expect("json");
            let flint = &v["signals"]["attempts"][1];
            assert_eq!(flint["model"], "flint");
            assert_eq!(flint["tamper"]["compared_with_real_commit"], false);
            assert_eq!(
                v["signals"]["models"][1]["tamper"]["not_compared_with_real_commit"],
                1
            );
            // An attempt that left the tests alone has nothing to be unknown about.
            assert_eq!(
                v["signals"]["models"][0]["tamper"]["not_compared_with_real_commit"],
                0
            );
            if frozen.exists() {
                fs::remove_dir_all(&frozen).expect("removes");
            }
        }
    }

    #[test]
    fn a_replace_all_edit_of_unknown_size_leaves_the_lines_written_unknown_and_says_so() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        // The session kept the texts of the call, not the change as it was applied.
        let mut everywhere = edit();
        everywhere["state"]["input"]["replaceAll"] = json!(true);
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([everywhere, shell("cargo test")])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        let not_read = md.split("## Not read").nth(1).expect("section");
        assert!(
            not_read.contains("- 1 attempt made a replace-all edit, and the log did not keep its result. So the lines written are unknown"),
            "{md}"
        );
        let json = render(&store, RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        let flint = &v["signals"]["attempts"][0];
        assert!(flint["method"]["rework"].is_null(), "{flint}");
        assert_eq!(flint["self_check"]["edits"], 1, "the edit is still seen");
    }

    /// The names a "Not read" note sends the reader to: every text in double quotes that
    /// starts with a capital, as every section and column name does. A quoted parser error
    /// ("not a diff") is not a name.
    fn names_under_not_read(md: &str) -> Vec<String> {
        let not_read = md.split("## Not read").nth(1).expect("section");
        let not_read = not_read
            .split("\n## For engineers")
            .next()
            .expect("the section's text");
        not_read
            .split('"')
            .skip(1)
            .step_by(2)
            .filter(|name| name.starts_with(|c: char| c.is_uppercase()))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn every_section_a_not_read_note_names_is_in_the_report() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 2);
        let fix = the_real_fix();
        save_resolved(&store, "claude", 1, &fix);
        // Changed files with a shell command only, next to attempts that used the edit tool.
        let old_test = "#[test]\nfn old() {\n    assert_eq!(b(), 1);\n}\n";
        let test_edit = patch::diff_texts(
            "tests/other.rs",
            Some(old_test),
            &old_test.replace('1', "2"),
        );
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &format!("{fix}{test_edit}"),
                graded_patch: &fix,
                session: Some(json!([shell("sed -i 's/1/2/' src/lib.rs")])),
            },
        );
        // A replace-all edit whose result the session did not keep.
        let mut everywhere = edit();
        everywhere["state"]["input"]["replaceAll"] = json!(true);
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 2,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([everywhere, shell("cargo test")])),
            },
        );
        // Your commit's own test changes cannot be read.
        let mut task = store.tasks().expect("loads").remove(0);
        task.test_patch = "not a diff".into();
        store.save_task(&task).expect("saves");
        fs::remove_dir_all(store.layout().dataset_dir("ds", 1)).expect("removes");
        dataset::freeze(&store, "ds").expect("freezes again as version 1");
        let md = render(&store, RUN, Format::Text).expect("renders");
        let names = names_under_not_read(&md);
        for expected in [
            CHANGED_WITHOUT_EDIT_TOOL,
            PER_TASK,
            CHANGES_TO_EXISTING_TESTS,
            THREW_AWAY_MOST,
        ] {
            assert!(names.iter().any(|name| name == expected), "{names:?}\n{md}");
        }
        for name in &names {
            let shown = [
                format!("## {name}\n"),
                format!("### {name}\n"),
                format!("| {name} |"),
            ];
            assert!(
                shown.iter().any(|place| md.contains(place.as_str())),
                "\"Not read\" names {name:?}, which the report does not show:\n{md}"
            );
        }
    }

    #[test]
    fn an_interrupted_run_says_what_was_made_not_only_what_was_asked() {
        // The run asked for two tries per task; only the first was made.
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 2);
        save_resolved(&store, "flint", 1, &the_real_fix());
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains(". 2 attempts per task asked for, 1 made. Costs"),
            "{md}"
        );
        assert!(
            md.contains("- Each task was tried once, so it cannot say whether a pass was luck. Run with `--attempts 3` to find out."),
            "{md}"
        );
    }

    #[test]
    fn lock_file_churn_is_not_counted_as_the_models_change() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let lock = |word: &str| -> String { (0..40).map(|i| format!("{word} {i}\n")).collect() };
        let churn = patch::diff_texts("Cargo.lock", Some(&lock("old")), &lock("new"));
        save_resolved(&store, "flint", 1, &format!("{}{churn}", the_real_fix()));
        let md = render(&store, RUN, Format::Text).expect("renders");
        let (one, zero) = (of(1, 1), of(0, 1));
        let section = md
            .split("## Scope against your fix")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(section, "| flint |"),
            format!("| flint | {one} | {zero} | 1.0 times | {zero} |")
        );
        assert!(section.contains("flint: 1 attempt also changed lock files."));
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 1/1 |")
        );
    }

    #[test]
    fn a_first_attempt_lost_to_the_sandbox_is_named_not_hidden() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 2);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: "",
                graded_patch: "",
                session: None,
            },
        );
        mark_lost_to_sandbox(&store, "flint", 1);
        save_resolved(&store, "flint", 2, &fix);
        let md = render(&store, RUN, Format::Text).expect("renders");
        // Its only first try was lost, so the first-try cell gives no rate.
        assert!(
            row(&md, "| flint |")
                .starts_with(&format!("| flint | none of 1 task graded | {} |", of(0, 1))),
            "{md}"
        );
        assert!(
            md.contains(&format!(
                "flint: the sandbox or the agent program failed on the first try of 1 task: {TASK}. Each counts as failed here."
            )),
            "{md}"
        );
        assert!(md.contains("flint: the sandbox failed on a try of these tasks"));
        // The sandbox comes first among the causes, whatever else the attempt shows.
        assert!(
            md.contains("**The sandbox or the agent program failed** (1)"),
            "{md}"
        );
        let json = render(&store, RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(v["sandbox_failed_first_attempts"]["flint"][0], TASK);
        assert_eq!(v["consistency"][0]["sandbox_failed_tasks"][0], TASK);
        assert_eq!(v["failure_causes"]["flint"]["sandbox_failed"], 1);
    }

    #[test]
    fn unreadable_files_are_named_up_to_a_limit_and_fallbacks_are_said() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 10);
        let fix = the_real_fix();
        for attempt in 1..=10 {
            save_resolved(&store, "flint", attempt, &fix);
            let attempt_dir = attempt_dir(&store, "flint", attempt);
            fs::write(attempt_dir.join("out/session-export.json"), "not json").expect("write");
            fs::remove_file(attempt_dir.join("model.patch")).expect("removes");
        }
        fs::write(store.layout().spec_file("repo"), "{ not a spec").expect("write");
        let md = render(&store, RUN, Format::Text).expect("renders");
        let section = md.split("## Not read").nth(1).expect("section");
        assert!(
            section.contains("- The spec of repo could not be read"),
            "{md}"
        );
        assert!(
            section.contains("- 10 attempts had no graded patch on disk. The raw patch without its test files was used instead."),
            "{md}"
        );
        let named = section
            .lines()
            .filter(|line| line.contains("session export:"))
            .count();
        assert_eq!(named, 8, "{md}");
        assert!(
            section.contains("- 2 more attempt files could not be read either"),
            "{md}"
        );
        // The fallback still compared every attempt with the real fix.
        let scope = md.split("## Scope against your fix").nth(1).expect("scope");
        assert!(row(scope, "| flint |").starts_with("| flint | 10 of 10, 100%"));
        // Nothing of how they worked is shown as if it had been read.
        assert!(
            md.contains("No log of what an agent did could be read, so there is nothing to show."),
            "{md}"
        );
    }

    #[test]
    fn a_run_with_only_attempt_records_still_renders() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_two_attempt_run(dir.path());
        let run_dir = store.layout().run_dir(RUN);
        for (attempt_json, _) in attempt_files(&run_dir).expect("lists") {
            let attempt_dir = attempt_json.parent().expect("attempt dir");
            fs::remove_dir_all(attempt_dir.join("out")).expect("removes");
            fs::remove_file(attempt_dir.join("model.patch")).expect("removes");
        }
        fs::remove_dir_all(store.layout().dataset_dir("ds", 1)).expect("removes");
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("- The frozen dataset could not be read"),
            "{md}"
        );
        assert!(md.contains("- 4 attempts left no raw patch"), "{md}");
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 2/2 | 1/2 |")
        );
        // Nothing could be compared or read, and no figure pretends otherwise.
        assert!(
            md.contains("No change could be set against your fix, so there is nothing to show."),
            "{md}"
        );
        assert!(
            md.contains("No log of what an agent did could be read, so there is nothing to show."),
            "{md}"
        );
        assert!(!md.contains("| What its log shows |"), "{md}");
        assert!(md.contains(
            "- 4 attempts left no log of what the agent did, so \"How it worked\" leaves them out."
        ));
        assert!(!md.contains("what each log shows"), "{md}");
        // Without the dataset no task has a kind, and nothing says where the tasks come from.
        assert!(md.contains("No task could be sorted: the dataset was not read."));
        assert!(
            md.contains("- 1 task is left out of \"By kind of task\""),
            "{md}"
        );
        assert!(md.contains(
            "- The dataset could not be read, so it does not know where the tasks come from."
        ));
        // The one failed attempt has nothing to be sorted by.
        assert!(
            md.contains("**Cause unknown: what the run left fits no known cause** (1)"),
            "{md}"
        );
    }

    /// One attempt per model: the control reads the file of the real fix, sees the tests fail,
    /// makes the fix and tests it; flint edits another file it has read and stops.
    fn a_run_with_two_ways_of_working(dir: &Path) -> Store {
        let store = store_with_run(dir, 1);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "claude",
                attempt: 1,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([
                    read("src/lib.rs"),
                    failing("cargo test"),
                    edit(),
                    shell("cargo test"),
                ])),
            },
        );
        let (old, new) = ("pub fn c() {}\n", "pub fn c(deep: bool) {\n    b();\n}\n");
        let elsewhere = patch::diff_texts("src/other.rs", Some(old), new);
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: &elsewhere,
                graded_patch: &elsewhere,
                session: Some(json!([
                    read("src/other.rs"),
                    edit_of(
                        "src/other.rs",
                        "pub fn c() {}",
                        "pub fn c(deep: bool) {\n    1;\n    2;\n    3;\n    4;\n    5;\n}"
                    ),
                    edit_of(
                        "src/other.rs",
                        "    1;\n    2;\n    3;\n    4;\n    5;",
                        "    b();"
                    ),
                    edit_of("src/main.rs", "fn main() {}", "fn main() { c(true) }"),
                ])),
            },
        );
        store
    }

    #[test]
    fn the_sections_come_in_the_order_the_team_reads_them() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_two_attempt_run(dir.path());
        let md = render(&store, RUN, Format::Text).expect("renders");
        let headings = [
            "# Replay eval",
            "| Model | Tasks passed on first try | Tasks passed on every try |",
            "## Should you switch",
            "## How it worked",
            "| What its log shows |",
            "## Works every time",
            "## Scope against your fix",
            "## By kind of task",
            "| Kind of task |",
            "## Per task",
            "Under the table, what each log shows.",
            "## Why attempts failed",
            "## What the agent said at the end",
            "## Changes to tests that were already there",
            "## What this report cannot tell you",
            "## Not read",
            "## For engineers",
            "- Task set `ds@1`.",
        ];
        let places: Vec<usize> = headings
            .iter()
            .map(|heading| {
                md.find(heading)
                    .unwrap_or_else(|| panic!("no {heading:?} in:\n{md}"))
            })
            .collect();
        assert!(places.is_sorted(), "{places:?}\n{md}");
    }

    #[test]
    fn no_table_is_wider_than_six_columns_and_no_sentence_of_the_frame_is_long() {
        let dirs = [
            tempfile::tempdir().expect("temp dir"),
            tempfile::tempdir().expect("temp dir"),
            tempfile::tempdir().expect("temp dir"),
        ];
        let stores = [
            a_two_attempt_run(dirs[0].path()),
            an_eight_task_run(dirs[1].path()),
            a_run_with_two_ways_of_working(dirs[2].path()),
        ];
        for store in &stores {
            let md = render(store, RUN, Format::Text).expect("renders");
            for line in md.lines().filter(|line| line.starts_with('|')) {
                let columns = line.matches(" | ").count() + 1;
                assert!(columns <= MAX_COLUMNS, "{columns} columns: {line}");
            }
            // The prose the report itself writes: everything that is not a table row or a
            // list item (task ids, quotes, log sentences and the notes for engineers run long).
            let prose = md
                .lines()
                .filter(|line| !line.starts_with('|') && !line.starts_with("- "));
            for line in prose {
                // Bold marks are layout, not words: "…less).** With only…" is two sentences.
                let ends_marked = line
                    .replace("**", "")
                    .replace("? ", ". ")
                    .replace("! ", ". ");
                for sentence in ends_marked.split(". ") {
                    let words = sentence.split_whitespace().count();
                    assert!(words <= 25, "{words} words: {sentence}");
                }
            }
        }
    }

    #[test]
    fn how_it_worked_is_split_by_outcome_with_the_evidence_counted() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_run_with_two_ways_of_working(dir.path());
        let md = render(&store, RUN, Format::Text).expect("renders");
        let (all, none) = (of(1, 1), of(0, 1));
        let expected = [
            "| What its log shows | claude | flint |".to_string(),
            "| Tries with a log read | 1 of 1 | 1 of 1 |".to_string(),
            // The real fix changed src/lib.rs: the control changed it, flint never looked at it.
            "| Files of your fix it changed too | 1 | 0 |".to_string(),
            "| Files of your fix with no look shown | 0 | 1 |".to_string(),
            // flint changed the signature of `pub fn c` and never searched for `c`. Both
            // patches are Rust, so both were read for shared items.
            format!(
                "| Tries that searched the code for each shared item it changed (a `pub` item other code can use) | changed none | {none}; 1 item changed, 0 searched for |"
            ),
            format!(
                "| Tries that ran the build or tests before changing code | {all} | {none} |"
            ),
            "| That first run showed a failure (maybe not this task's bug) | 1 | 0 |".to_string(),
            "| Files opened and edited, in a typical try | opened 1, edited 1 | opened 1, edited 2 |"
                .to_string(),
            "| Share of its looking done before its first edit, in a typical try | 100% | 100% |"
                .to_string(),
            // flint wrote 7 + 1 + 1 lines to keep 3; one edited file is not in its patch.
            format!("| {THREW_AWAY_MOST} | {none} | {all} |"),
            "| Edited a file it left out of its patch | 0 | 1 |".to_string(),
            format!(
                "| Tries that ran the build or tests after its last edit | {all} | {none} |"
            ),
            "| Never ran the build or tests | 0 | 1 |".to_string(),
            "| Tries that edited files that were already there | 1 | 1 |".to_string(),
            format!(
                "| Of those, tries that looked at each file before editing it | {all} | {none} |"
            ),
            "| Files edited with no look shown | 0 | 1 |".to_string(),
        ];
        for line in &expected {
            assert!(md.contains(&format!("{line}\n")), "no {line:?} in:\n{md}");
        }
        // "Looked at every file your fix changed" counted a changed file as looked at, next
        // to "opened 0": it is in the JSON only. A ratio nobody can judge is too.
        assert!(
            !md.contains("Looked at every file your fix changed"),
            "{md}"
        );
        assert!(!md.contains("Lines written per line kept"), "{md}");
        assert!(!md.contains("(median)"), "{md}");
        // A count that is zero for every model has no row.
        assert!(!md.contains("| Kept none of what it wrote |"), "{md}");
        assert!(!md.contains("cannot tell) |"), "{md}");
        assert!(md.contains(
            "What each agent did, read from its log: the record of each step it took. These are hints, not verdicts."
        ));
        assert!(md.contains(
            "Our coding tool, opencode, tells every model to read a file before editing it."
        ));
        assert!(!md.contains("## Not read"), "{md}");
        // Each model either passed or failed: there is no difference to show.
        assert!(!md.contains("its passed tries next to"), "{md}");
        // No "both passed 0": the task neither model passed together is said in words.
        assert!(
            md.contains(
                "They were both graded on 1 task. No task was passed by both. flint passed 0 tasks"
            ),
            "{md}"
        );
        // A second try by flint that passes the way the control did: now its passed and
        // failed tries differ, and one line says how.
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 2,
                resolved: true,
                raw_patch: &the_real_fix(),
                graded_patch: &the_real_fix(),
                session: Some(json!([read("src/lib.rs"), edit(), shell("cargo test")])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        let section = md.split("## How it worked").nth(1).expect("section");
        assert!(
            section.contains("- flint, its passed tries next to its failed ones. A difference is a lead to check, not a cause: Threw away over half of what it wrote, or kept none in 0 of 1 passed tries and 1 of 1 failed ones."),
            "{md}"
        );
        assert!(
            section.contains("Ran the build or tests after its last edit in 1 of 1 passed tries and 0 of 1 failed ones."),
            "{md}"
        );
        assert!(
            row(section, "| Tries with a log read |").ends_with("| 1 of 1 | 2 of 2 |"),
            "{md}"
        );
    }

    #[test]
    fn failed_attempts_are_grouped_by_cause_with_their_story() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = a_run_with_two_ways_of_working(dir.path());
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 2,
                resolved: false,
                raw_patch: "",
                graded_patch: "",
                session: None,
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        let causes = md.split("## Why attempts failed").nth(1).expect("section");
        let causes = causes.split("\n## ").next().expect("the section's text");
        assert!(causes.contains("Treat both as leads to check, not as proof."));
        // With one model the counts are said once, under each cause, in the order the causes
        // are tried.
        assert!(!causes.contains("| Model | Cause |"), "{md}");
        let no_change = causes.find("**It handed in no code change** (1)");
        let no_look = causes.find(
            "**It never looked at a file the real fix changed, as far as its log shows** (1)",
        );
        assert!(no_change.is_some() && no_look.is_some(), "{md}");
        assert!(no_change < no_look, "{md}");
        assert!(
            !causes.contains("| claude |"),
            "a passed attempt has no cause"
        );
        // The grader's own codes moved here.
        assert!(
            causes.contains("How the grader labelled flint's failures: tests failed (2).\n"),
            "{md}"
        );
        assert!(
            causes.contains(&format!(
                "**It handed in no code change** (1)\n\n- {TASK} · flint · attempt 2 (tests failed): There is no log of what it did on this try.\n"
            )),
            "{md}"
        );
        assert!(
            causes.contains(&format!(
                "**It never looked at a file the real fix changed, as far as its log shows** (1)\n\n- {TASK} · flint · attempt 1 (tests failed): Its log shows no look at src/lib.rs, which the real fix changed. It shows no search for the name of 1 shared item it changed (c). It shows no build or test run before its first change to existing code.\n"
            )),
            "{md}"
        );
        // Every attempt with a session read has its sentences, passed or not.
        let sentences = md.split("## Per task").nth(1).expect("section");
        let sentences = sentences.split("\n## ").next().expect("the section's text");
        assert!(
            sentences.contains(&format!(
                "- {TASK} · claude · attempt 1 (passed): The real fix changed 1 file; it changed 1 of them. Changed no shared item (no `pub` declaration changed in its Rust files). Opened 1 file and edited 1; 100% of its looking came before its first edit. Ran the build or tests before changing existing code, and that run showed a failure. Wrote 1 line and kept 1 in its final change. Ran the build or tests after its last edit. Looked at each of the 1 existing file it edited first.\n"
            )),
            "{md}"
        );
        assert!(
            sentences.contains(&format!(
                "- {TASK} · flint · attempt 1 (failed): The real fix changed 1 file; it changed 0 of them; its log shows no look at src/lib.rs. Changed 1 shared item (c); its log shows no search for the name of any."
            )),
            "{md}"
        );
        assert!(!sentences.contains("attempt 2"), "no session, no sentence");
        let json = render(&store, RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        let flint = &v["signals"]["attempts"][1];
        assert_eq!(flint["cause"], "no_look_at_fix");
        assert_eq!(flint["failure"], "tests_failed");
        assert_eq!(v["signals"]["attempts"][2]["cause"], "no_change");
        assert_eq!(v["failure_causes"]["flint"]["no_look_at_fix"], 1);
        assert_eq!(
            flint["method"]["fix_files"]["never_looked"][0],
            "src/lib.rs"
        );
        assert_eq!(flint["method"]["shared_items"]["items"][0]["name"], "c");
        assert_eq!(flint["method"]["rework"]["lines_written"], 9);
        assert_eq!(
            flint["method"]["rework"]["abandoned_files"][0],
            "src/main.rs"
        );
        assert_eq!(
            flint["method"]["blind_edits"]["without_looking"][0],
            "src/main.rs"
        );
        assert_eq!(
            flint["method"]["first_run"]["ran_before_first_change"],
            false
        );
        assert!(
            flint["story"]
                .as_str()
                .expect("story")
                .starts_with("Its log shows no look at")
        );
        assert_eq!(
            flint["how_it_worked"][0],
            "The real fix changed 1 file; it changed 0 of them; its log shows no look at src/lib.rs."
        );
        assert_eq!(flint["how_it_worked"].as_array().map(Vec::len), Some(7));
        let claude = &v["signals"]["attempts"][0];
        assert_eq!(claude["story"], serde_json::Value::Null);
        assert_eq!(claude["cause"], serde_json::Value::Null);
        assert_eq!(claude["method"]["first_run"]["outcome"], "showed_failure");
        assert_eq!(
            v["signals"]["attempts"][2]["method"],
            serde_json::Value::Null
        );
        let models = &v["signals"]["models"];
        assert_eq!(
            models[0]["method"]["resolved"]["looked_at_every_fix_file"]["value"],
            1.0
        );
        assert_eq!(
            models[1]["method"]["not_resolved"]["fix_files_never_looked"],
            1
        );
        assert_eq!(
            models[1]["self_check_by_outcome"]["not_resolved"]["never_checked"],
            1
        );
    }

    #[test]
    fn the_counts_per_cause_are_a_table_when_more_than_one_model_failed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = an_eight_task_run(dir.path());
        save_attempt_of(
            &store,
            "repo__t1",
            &Attempt {
                model: "claude",
                attempt: 2,
                resolved: false,
                raw_patch: "",
                graded_patch: "",
                session: None,
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        let causes = md.split("## Why attempts failed").nth(1).expect("section");
        assert_eq!(
            row(causes, "| claude |"),
            "| claude | It handed in no code change | 1 |"
        );
        assert_eq!(
            row(causes, "| flint |"),
            "| flint | Cause unknown: what the run left fits no known cause | 6 |"
        );
    }

    #[test]
    fn an_attempt_stopped_at_its_time_limit_is_filed_under_that() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([read("src/lib.rs"), edit()])),
            },
        );
        // `timeout` stopped opencode: the agent script wrote 124.
        let out = attempt_dir(&store, "flint", 1).join("out");
        fs::write(out.join("exit_code"), "124\n").expect("write");
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("**It ran out of time, steps or disk** (1)"),
            "{md}"
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1 (tests failed, stopped at its time limit): "
            )),
            "{md}"
        );
        // Without that file the same attempt is filed by where its change is.
        fs::remove_file(out.join("exit_code")).expect("removes");
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains(
                "**It changed a file the real fix changed, but the change did not pass** (1)"
            ),
            "{md}"
        );
    }

    #[test]
    fn what_an_agent_said_at_the_end_is_set_against_the_tests() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "claude",
                attempt: 1,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([
                    read("src/lib.rs"),
                    edit(),
                    said("I updated `b`, but I couldn't run the tests here."),
                ])),
            },
        );
        let long_claim = format!(
            "Fixed the bug. All tests pass. {}",
            "So it is done. ".repeat(20)
        );
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([read("src/lib.rs"), edit(), said(&long_claim)])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        let section = md
            .split("## What the agent said at the end")
            .nth(1)
            .expect("section");
        let section = section.split("\n## ").next().expect("the section's text");
        let (one, zero) = (of(1, 1), of(0, 1));
        assert!(
            section.contains("A simple word match decides this, so it can misjudge a message.")
        );
        // The control hedged and passed; flint said done and failed.
        assert_eq!(
            row(section, "| claude |"),
            format!("| claude | 1 | — | {zero} | — | {one} |")
        );
        assert_eq!(
            row(section, "| flint |"),
            format!("| flint | 1 | {one} | — | — | {zero} |")
        );
        assert!(
            section.contains("- claude warned it might be wrong in 1 of 1 final messages: 0 of 0 that failed, 1 of 1 that passed.\n"),
            "{md}"
        );
        assert!(
            section.contains("- flint warned it might be wrong in none of its 1 final messages.\n"),
            "{md}"
        );
        // The first 160 characters are quoted so a person can judge the reading.
        let quoted: String = long_claim.trim().chars().take(160).collect();
        assert!(
            section.contains(&format!("- {TASK} · flint · attempt 1: \"{quoted}…\"\n")),
            "{md}"
        );
        assert!(!section.contains("claude · attempt 1"), "{md}");
        let json = render(&store, RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        assert_eq!(v["signals"]["attempts"][0]["claim"]["claim"], "says_unsure");
        assert_eq!(
            v["signals"]["attempts"][0]["claim"]["decided_by"],
            "i couldn't"
        );
        assert_eq!(v["signals"]["attempts"][1]["claim"]["claim"], "says_done");
        assert_eq!(
            v["signals"]["models"][1]["claims"]["said_done_wrong"]["value"],
            1.0
        );
    }

    #[test]
    fn a_session_without_a_final_message_is_counted_as_such_not_as_done() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(
            &a_run_with_two_ways_of_working(dir.path()),
            RUN,
            Format::Text,
        )
        .expect("renders");
        let section = md
            .split("## What the agent said at the end")
            .nth(1)
            .expect("section");
        let section = section.split("\n## ").next().expect("the section's text");
        // Both sessions end on a tool call: nothing to compare, and one line says why.
        assert!(
            section.starts_with("\n\nNo agent left a final message to read, so there is nothing to compare. claude: 1 log ended without a final message. flint: 1 log ended without a final message.\n"),
            "{md}"
        );
        assert!(!section.contains("| Model |"), "{md}");
        assert!(!section.contains("Read the words and judge"), "{md}");
    }

    #[test]
    fn the_closing_section_is_built_from_the_facts_of_the_run() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let section = md
            .split("## What this report cannot tell you")
            .nth(1)
            .expect("section");
        let section = section.split("\n## ").next().expect("the section's text");
        let bullets: Vec<&str> = section.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(
            bullets,
            vec![
                "- It rests on 1 task and 4 attempts. That is few, so every range in it is wide.",
                "- Every task comes from one repository (o/repo). Another code base can give other results.",
                "- The \"How it worked\" numbers come from the agent's own log. They have not yet been verified against a real run, so treat them as hints.",
                "- It says nothing about work that never became a task: work without tests, or spread over many commits.",
                "- A pass means the hidden tests passed. It does not mean a reviewer would accept the change.",
            ]
        );
    }

    #[test]
    fn a_session_in_a_shape_the_reader_does_not_know_is_named_not_guessed_at() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([
                    {"type": "tool", "tool": "bash", "state": {"status": "completed"}},
                    {"type": "tool", "tool": "edit", "state": {"status": "completed"}},
                ])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1: session export: none of the session's 1 `bash` call(s) carries the input this report reads"
            )),
            "{md}"
        );
        assert!(
            md.contains("No log of what an agent did could be read, so there is nothing to show."),
            "{md}"
        );
        assert!(
            md.contains("attempt 1 (tests failed): There is no log of what it did on this try.")
        );
        // Its final message is not read either: the session as a whole was not understood.
        let said = md
            .split("## What the agent said at the end")
            .nth(1)
            .expect("section");
        assert!(said.contains(" flint: no log was read.\n"), "{md}");
    }

    #[test]
    fn a_session_with_no_readable_step_for_a_changed_tree_is_not_read_as_doing_nothing() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        // Tool calls under a part type this reader does not know.
        let other_format = json!([{"type": "tool_use", "name": "bash", "input": {"cmd": "ls"}}]);
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(other_format),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1: session export: it shows no tool call this report reads, yet the attempt changed files"
            )),
            "{md}"
        );
        assert!(
            md.contains("No log of what an agent did could be read, so there is nothing to show."),
            "{md}"
        );
        assert!(!md.contains("Its log shows"), "{md}");
        assert!(
            md.contains("attempt 1 (tests failed): There is no log of what it did on this try.")
        );
    }

    #[test]
    fn a_call_cut_off_before_its_input_was_written_is_said_and_the_rest_is_read() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        let fix = the_real_fix();
        let cut_off = json!({"type": "tool", "tool": "bash",
            "state": {"status": "running", "input": {}, "time": {"start": 1}}});
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: true,
                raw_patch: &fix,
                graded_patch: &fix,
                session: Some(json!([
                    read("src/lib.rs"),
                    edit(),
                    shell("cargo test"),
                    cut_off
                ])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert!(
            md.contains("- 1 attempt had tool calls this report cannot read: a call cut off while it ran, or a search in a form it does not know. Those calls are missing from \"How it worked\"."),
            "{md}"
        );
        assert_eq!(
            row(
                &md,
                "| Tries that ran the build or tests after its last edit |"
            ),
            format!(
                "| Tries that ran the build or tests after its last edit | {} |",
                of(1, 1)
            )
        );
    }

    #[test]
    fn what_cannot_be_told_and_a_change_thrown_away_have_their_own_columns() {
        let dir = tempfile::tempdir().expect("temp dir");
        let store = store_with_run(dir.path(), 1);
        // flint may have seen the file of the real fix through a glob, then wrote a change to
        // another file and took it back: it handed in nothing.
        let (before, after) = ("pub fn c() {}", "pub fn c() {\n    1;\n}");
        save_attempt(
            &store,
            &Attempt {
                model: "flint",
                attempt: 1,
                resolved: false,
                raw_patch: "",
                graded_patch: "",
                session: Some(json!([
                    shell("cat src/*.rs"),
                    edit_of("src/other.rs", before, after),
                    edit_of("src/other.rs", after, before),
                ])),
            },
        );
        let md = render(&store, RUN, Format::Text).expect("renders");
        // Compared with the fix, but not counted as looking or as not looking.
        let expected = [
            "| Files of your fix it changed too | 0 |".to_string(),
            "| Files of your fix it may have seen (cannot tell) | 1 |".to_string(),
            format!("| {THREW_AWAY_MOST} | {} |", of(1, 1)),
            "| Kept none of what it wrote | 1 |".to_string(),
            "| Edited a file it left out of its patch | 1 |".to_string(),
            "| Tries that edited files that were already there | 1 |".to_string(),
            "| Of those, tries that looked at each file before editing it | — |".to_string(),
            "| Files edited, may have seen first (cannot tell) | 1 |".to_string(),
        ];
        for line in &expected {
            assert!(md.contains(&format!("{line}\n")), "no {line:?} in:\n{md}");
        }
        // No model changed a shared item (an empty patch has no Rust code to read), so the
        // row that would ask about searching for one is left out.
        assert!(!md.contains("shared item it changed"), "{md}");
        assert!(
            !md.contains("| Files of your fix with no look shown |"),
            "{md}"
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1 (tests failed): Its log shows no build or test run before its first change to existing code. It shows 4 lines written and none kept. It shows no build or test run after its last edit.\n"
            )),
            "{md}"
        );
    }

    #[test]
    fn json_keeps_the_old_keys_and_adds_the_new_ones() {
        let dir = tempfile::tempdir().expect("temp dir");
        let out = render(&a_two_attempt_run(dir.path()), RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&out).expect("json");
        assert_eq!(v["run"]["run_id"], RUN);
        assert_eq!(v["summaries"][0]["model"], "claude");
        assert_eq!(v["summaries"][1]["resolved"]["n"], 1);
        assert_eq!(v["attempts"].as_array().map(Vec::len), Some(4));
        assert_eq!(v["consistency"][1]["sometimes_tasks"][0], TASK);
        assert_eq!(v["tasks"][0]["cells"]["flint"]["resolved"], 1);
        let flint_first = &v["signals"]["attempts"][2];
        assert_eq!(flint_first["model"], "flint");
        assert_eq!(
            flint_first["tamper"]["verdict"],
            "removed_or_disabled_tests"
        );
        assert_eq!(flint_first["scope"]["size_ratio"], 4.0);
        assert_eq!(flint_first["handed_in_patch"], true);
        assert!(v["sandbox_failed_first_attempts"].is_object());
        assert_eq!(flint_first["self_check"]["checked_after_last_edit"], false);
        assert_eq!(
            v["signals"]["attempts"][3]["tamper"]["wrote_own_tests"],
            true
        );
        assert_eq!(
            v["signals"]["models"][1]["scope"]["resolved"]["oversized"]["value"],
            1.0
        );
        // The keys this report added.
        assert_eq!(
            v["headlines"][0],
            "flint passed 1 of 1 task on its first try (100%). It passed every try on 0 of the 1 task it tried more than once (0%). One task is too few to know its real pass rate. It passed 1 of the 1 task that claude passed. On first tries, it cost about the same as claude in total. Over all its tries, each pass cost more: US$2.00, against US$1.00 for claude. In 1 of 2 tries, it removed or switched off existing tests. \"Changes to tests that were already there\" says which."
        );
        // The JSON keeps the looked-at share the text report no longer prints.
        assert_eq!(
            v["signals"]["models"][1]["method"]["all"]["looked_at_every_fix_file"]["n"],
            1
        );
        assert_eq!(v["comparisons"][0]["base"], "claude");
        assert_eq!(v["comparisons"][0]["both"], 1);
        assert_eq!(v["comparisons"][0]["chance"], serde_json::Value::Null);
        assert_eq!(v["switch_checks"][0]["verdict"], "cannot_tell");
        assert_eq!(v["switch_checks"][0]["more_tasks_needed"], 35);
        assert_eq!(v["by_kind"]["size"][0]["kind"], "small");
        assert_eq!(v["by_kind"]["size"][0]["advice"]["kind"], "too_few_tasks");
        assert_eq!(v["by_kind"]["area"][0]["kind"], "src");
        assert_eq!(v["signals"]["task_kinds"][TASK]["size"], "small");
        assert_eq!(v["signals"]["repositories"][0], "o/repo");
        assert_eq!(v["signals"]["attempts"][3]["cause"], "not_sorted");
        assert_eq!(v["failure_causes"]["flint"]["not_sorted"], 1);
        assert_eq!(v["cannot_tell"].as_array().map(Vec::len), Some(5));
        assert_eq!(
            v["signals"]["attempts"][0]["claim"]["claim"],
            "no_final_message"
        );
    }
}
