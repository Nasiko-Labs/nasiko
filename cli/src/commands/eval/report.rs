//! `nasiko eval report <run>`: the headline sentence and the tables, as text, JSON or Markdown,
//! and `nasiko eval local check-switch`, the same run read as one yes, no or cannot-tell.
//!
//! Everything a person reads here is written in short, plain sentences: what the reader
//! learns first, one caveat in one line, and no table wider than [`MAX_COLUMNS`] columns.
//! How each figure is counted is in `docs/EVALS.md`, not in the report.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use nasiko_evals::causes::{self, Cause, Limit};
use nasiko_evals::consistency::{self, Consistency};
use nasiko_evals::kinds::{self, FixSize, KindRow};
use nasiko_evals::limits::{self, RunFacts};
use nasiko_evals::method::{MethodGroup, REWORK_RATIO};
use nasiko_evals::paired::{self, Paired};
use nasiko_evals::report::{self, AttemptRecord, ModelSummary, Rate, TaskRow};
use nasiko_evals::scope::{OVERSIZE_RATIO, ScopeGroup};
use nasiko_evals::selfcheck::SelfCheckSummary;
use nasiko_evals::story;
use nasiko_evals::switch::{self, DEFAULT_MAX_DROP_POINTS, SwitchCheck};
use nasiko_evals::tamper::{TamperReport, TamperVerdict};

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
    let dataset = format!("{}@{}", info.dataset, info.dataset_version);
    let comparisons = paired::comparisons(&records, control);
    let checks: Vec<SwitchCheck> = comparisons
        .iter()
        .map(|pair| switch::check(pair, DEFAULT_MAX_DROP_POINTS / 100.0))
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
        attempts_per_task: info.attempts,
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
        lost_first_attempts: &lost_first_attempts,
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

/// `nasiko eval local check-switch`: whether a run shows that `args.to` is not worse than the
/// current model by more than the allowed drop. The decision is [`switch::check`]; this only
/// reads the run and names the two models.
pub fn check_switch(store: &Store, run_id: &str, args: &SwitchArgs) -> Result<SwitchCheck> {
    if !(0.0..=100.0).contains(&args.max_drop_points) {
        bail!("--max-drop is in percentage points, from 0 to 100");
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
    Ok(switch::check(&pair, args.max_drop_points / 100.0))
}

/// Everything the text report is written from.
struct Report<'a> {
    info: &'a RunInfo,
    summaries: &'a [ModelSummary],
    control: Option<&'a str>,
    dataset: &'a str,
    consistency: &'a [Consistency],
    tasks: &'a [TaskRow],
    /// Model → tasks whose first attempt failed on the sandbox.
    lost_first_attempts: &'a BTreeMap<String, Vec<String>>,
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
        let every_time = self.steadiness(&m.model).map(|c| &c.every_time);
        let has_sessions = !self.signals.without_sessions;
        let next_to_control = report::next_to_control(m, self.control, has_sessions);
        let after: Vec<String> = [
            report::small_sample_note(m.resolved.n),
            (!next_to_control.is_empty()).then_some(next_to_control),
        ]
        .into_iter()
        .flatten()
        .collect();
        (report::first_try_headline(m, every_time), after.join(" "))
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

/// "2.5"; a dash when there is nothing to take a middle of.
fn median(value: Option<f64>) -> String {
    value.map_or_else(|| "—".into(), |v| format!("{v:.1}"))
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

/// The report's sections in the order they are read. To reorder the report, move a line here
/// or in [`how_it_worked`] and [`what_it_produced`].
fn markdown(r: &Report) -> String {
    [
        headlines_and_models(r),
        should_you_switch(r),
        how_it_worked(r),
        what_it_produced(r),
        by_kind_of_task(r),
        per_task(r),
        why_attempts_failed(r),
        said_done_but_was_wrong(r),
        changes_to_existing_tests(r),
        what_this_cannot_tell(r.cannot_tell),
        not_read(&r.signals.gaps),
        footer(r),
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
    s.push_str("\nThe range in brackets is where the true rate very likely lies (95%).\n");
    for m in r.summaries.iter().filter(|m| m.unpriced_attempts > 0) {
        s.push_str(&format!(
            "\n{}: {} have no price yet, so its cost reads too low. Run `nasiko eval local costs {}`.\n",
            m.model,
            report::counted(m.unpriced_attempts, "attempt"),
            r.info.run_id
        ));
    }
    for (model, tasks) in r.lost_first_attempts {
        s.push_str(&format!(
            "\n{model}: the sandbox failed on the first try of {} (infra_error): {}. Each counts as failed here. Run them again before you trust this rate.\n",
            report::counted(tasks.len() as u32, "task"),
            tasks.join(", ")
        ));
    }
    s
}

/// What the cost of a model is set against, as a column title; `None` when there is nothing.
fn saving_title(r: &Report) -> Option<String> {
    match r.control {
        Some(control) => Some(format!("Saved vs {control}")),
        None if !r.signals.without_sessions => Some("Saved vs original sessions".to_string()),
        None => None,
    }
}

/// One row per model: the first-try rate, the every-try rate beside it when tasks were tried
/// more than once, and the cost.
fn model_table(r: &Report) -> String {
    let saving_title = saving_title(r);
    let mut header = vec!["Model"];
    if r.has_repeats() {
        header.extend(["Passed on first try", "Passed on every try"]);
    } else {
        header.push("Passed");
    }
    header.extend(["Cost (US$)", "Cost per pass"]);
    header.extend(saving_title.as_deref());
    let dash = || "—".to_string();
    let rows: Vec<Vec<String>> = r
        .summaries
        .iter()
        .map(|m| {
            let mut row = vec![model_label(r, m), share(&m.resolved)];
            if r.has_repeats() {
                row.push(
                    r.steadiness(&m.model)
                        .map_or_else(dash, |c| share(&c.every_time)),
                );
            }
            row.push(format!("{:.4}", m.cost_usd));
            row.push(m.cost_per_resolved.map_or_else(dash, |v| format!("{v:.4}")));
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
    s.push_str(
        "Two models on the same tasks. A net figure hides flips, so both directions are shown.\n\n",
    );
    let rows: Vec<Vec<String>> = r
        .comparisons
        .iter()
        .map(|pair| {
            vec![
                pair.base.clone(),
                pair.model.clone(),
                pair.both.to_string(),
                pair.only_base.to_string(),
                pair.only_model.to_string(),
                pair.neither.to_string(),
            ]
        })
        .collect();
    s.push_str(&table(
        &[
            "Model A",
            "Model B",
            "Both passed",
            "Only A passed",
            "Only B passed",
            "Neither passed",
        ],
        &rows,
    ));
    s.push_str("\nA task counts once, by its first try.\n");
    for (pair, check) in r.comparisons.iter().zip(r.checks) {
        s.push_str(&comparison(pair, check));
    }
    s.push_str(&format!(
        "\n`nasiko eval local check-switch {} --to <model>` gives the check as an exit status: 0 OK, 2 worse, 3 cannot tell.\n",
        r.info.run_id
    ));
    s
}

/// One pair of models in words: the flips, their task ids, and the switch check.
fn comparison(pair: &Paired, check: &SwitchCheck) -> String {
    let mut s = format!(
        "\n**{} and {}.** {}\n\n",
        pair.base,
        pair.model,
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
    if pair.unpaired > 0 {
        s.push_str(&format!(
            "- {} tried by only one of them are left out.\n",
            report::counted(pair.unpaired, "task")
        ));
    }
    s.push_str(&format!(
        "- Switch from {} to {}, with a drop of {DEFAULT_MAX_DROP_POINTS:.0} points allowed: {}\n",
        check.from,
        check.to,
        check.in_words().join(" ")
    ));
    s
}

/// How each agent went about the task, the most telling measure first.
fn how_it_worked(r: &Report) -> String {
    [
        HOW_IT_WORKED.to_string(),
        bigger_picture(r),
        ran_before_changing(r),
        how_much_it_rewrote(r),
        tested_its_fix(r),
        read_before_changing(r),
    ]
    .concat()
}

/// What each agent handed in: how steadily it solves a task, and its change next to the fix.
fn what_it_produced(r: &Report) -> String {
    [
        "\n## What it produced\n".to_string(),
        works_every_time(r.consistency),
        scope_against_the_fix(r),
    ]
    .concat()
}

const HOW_IT_WORKED: &str = "
## How it worked

How each agent went about the task, read from its own session record. These are signals, not verdicts: a good change can come from a session that reads badly.

Each table has a row for all attempts, for those that passed and for those that failed. The session reader has not yet been checked against a real run's export. If a table looks empty, read \"Not read\" first.
";

/// One table row per model and group of its attempts (all, passed, failed); `cells` gives the
/// columns after the two that name them.
fn method_rows(r: &Report, cells: impl Fn(&MethodGroup) -> Vec<String>) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    for m in models_in_order(r) {
        let groups = [
            ("all", &m.method.all),
            ("passed", &m.method.resolved),
            ("failed", &m.method.not_resolved),
        ];
        for (name, group) in groups {
            let mut row = vec![m.model.clone(), name.to_string()];
            row.extend(cells(group));
            rows.push(row);
        }
    }
    rows
}

/// Did the agent look where the real fix is, search for the names of the shared items it
/// changed, and look widely before editing.
fn bigger_picture(r: &Report) -> String {
    let mut s = String::from("\n### Looked at the bigger picture\n\n");
    s.push_str("Where it looked. Did the agent look at the files your fix changed? A look is: it opened the file, a search listed it, or a command named it.\n\n");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Compared with your fix",
            "Looked at every file of your fix",
            "Files it changed too",
            "Files with no look shown",
        ],
        &method_rows(r, |g| {
            vec![
                g.compared_with_fix.to_string(),
                share(&g.looked_at_every_fix_file),
                g.fix_files_changed.to_string(),
                g.fix_files_never_looked.to_string(),
            ]
        }),
    ));
    s.push_str("\nThe files of your fix, over all attempts of each model. One broad search lists many files, so files never opened are counted apart.\n\n");
    let files: Vec<Vec<String>> = models_in_order(r)
        .map(|m| {
            let g = &m.method.all;
            vec![
                m.model.clone(),
                g.fix_files_changed.to_string(),
                g.fix_files_looked_not_changed.to_string(),
                g.fix_files_never_opened.to_string(),
                g.fix_files_cannot_tell.to_string(),
                g.fix_files_never_looked.to_string(),
            ]
        })
        .collect();
    s.push_str(&table(
        &[
            "Model",
            "Changed too",
            "Looked at, not changed",
            "Of those, never opened",
            "Cannot tell",
            "No look shown",
        ],
        &files,
    ));
    s.push_str("\nSearched for what it changed. A shared item is a Rust `pub` function, type, constant or field. Did the agent search for the name of each one it changed?\n\n");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Rust patches read",
            "Searched for every name",
            "Shared items changed",
            "Of those, searched for",
        ],
        &method_rows(r, |g| {
            vec![
                g.shared_items_read.to_string(),
                share(&g.searched_for_every_shared_item),
                g.shared_items_changed.to_string(),
                g.shared_items_searched.to_string(),
            ]
        }),
    ));
    s.push_str("\nHow widely, and when. Looking is opening, listing or searching.\n\n");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Sessions read",
            "Median files opened",
            "Median files edited",
            "Looking done before first edit",
        ],
        &method_rows(r, |g| {
            vec![
                g.sessions.to_string(),
                median(g.median_files_looked_at),
                median(g.median_files_edited),
                g.median_share_of_looking_before_first_edit
                    .map_or_else(|| "—".into(), pct),
            ]
        }),
    ));
    s
}

/// Whether the agent ran the build or tests before it first changed existing code.
fn ran_before_changing(r: &Report) -> String {
    let mut s = String::from("\n### Ran the build or tests before changing code\n\n");
    s.push_str("Did the agent run the build or the tests before it first changed existing code? A failing run does not prove it saw this task's problem.\n\n");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Ran build or tests first",
            "Of those, a run showed a failure",
        ],
        &method_rows(r, |g| {
            vec![
                share(&g.ran_before_first_change),
                g.first_run_showed_failure.to_string(),
            ]
        }),
    ));
    s
}

/// How much the agent wrote against how much it kept.
fn how_much_it_rewrote(r: &Report) -> String {
    let mut s = String::from("\n### How much it rewrote\n\n");
    s.push_str("Lines the agent wrote for each line it kept. 1.0 means it wrote its change once. Rewriting is not wrong.\n\n");
    let heavy = format!("Wrote over {REWORK_RATIO:.0}x what it kept, or kept none");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Median lines written per line kept",
            heavy.as_str(),
            "Kept none",
            "Edited a file not in its patch",
        ],
        &method_rows(r, |g| {
            vec![
                median(g.median_rework_ratio),
                share(&g.reworked_heavily),
                g.kept_nothing.to_string(),
                g.with_abandoned_files.to_string(),
            ]
        }),
    ));
    s.push_str("\nA model that rewrites whole files reads high here.\n");
    s
}

/// Whether the agent looked at the files it edited before editing them.
fn read_before_changing(r: &Report) -> String {
    let mut s = String::from("\n### Read before changing\n\n");
    s.push_str("Did the agent look at a file before it first edited it? Expect high numbers: opencode's edit tool tells every model to read first.\n\n");
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Edited existing files",
            "Looked at each one first",
            "Files edited with no look shown",
            "Cannot tell",
        ],
        &method_rows(r, |g| {
            vec![
                g.edited_existing_files.to_string(),
                share(&g.looked_before_every_edit),
                g.files_edited_without_looking.to_string(),
                g.files_edited_cannot_tell.to_string(),
            ]
        }),
    ));
    s
}

/// Whether a model solves a task in every attempt, or only in some.
fn works_every_time(consistency: &[Consistency]) -> String {
    let mut s = String::from("\n### Works every time\n\n");
    if consistency.is_empty() {
        s.push_str(
            "Each task was tried once, so this run cannot show whether a pass repeats. Run with `--attempts 3` to find out.\n",
        );
        return s;
    }
    s.push_str("Does a model pass a task every time, or only on a lucky try? Only tasks tried more than once are counted.\n\n");
    let rows: Vec<Vec<String>> = consistency
        .iter()
        .map(|c| {
            let tries = if c.min_attempts == c.max_attempts {
                c.min_attempts.to_string()
            } else {
                format!("{}–{}", c.min_attempts, c.max_attempts)
            };
            vec![
                c.model.clone(),
                tries,
                share(&c.every_time),
                share(&c.at_least_once),
                share(&c.sometimes),
            ]
        })
        .collect();
    s.push_str(&table(
        &[
            "Model",
            "Tries per task",
            "Passed every time",
            "Passed at least once",
            "Passed only sometimes",
        ],
        &rows,
    ));
    for c in consistency.iter().filter(|c| !c.sometimes_tasks.is_empty()) {
        s.push_str(&format!(
            "\nPassed only sometimes by {}: {}\n",
            c.model,
            c.sometimes_tasks.join(", ")
        ));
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
            "\n{}: the sandbox failed on a try of these tasks (infra_error). That try counts as failed, so they may look less steady than the model is: {}\n",
            c.model,
            c.sandbox_failed_tasks.join(", ")
        ));
    }
    s
}

/// How each model's changes differ from the real fix in files and size.
fn scope_against_the_fix(r: &Report) -> String {
    let mut s = String::from("\n### Scope against your fix\n\n");
    s.push_str("How each change compares with the fix your team made. Different is not wrong: another correct fix can touch other files.\n\n");
    let oversized = format!("More than {OVERSIZE_RATIO:.0}x your fix");
    let mut rows = Vec::new();
    for m in models_in_order(r) {
        let groups = [
            ("all", &m.scope.all),
            ("passed", &m.scope.resolved),
            ("failed", &m.scope.not_resolved),
        ];
        for (name, group) in groups {
            rows.push(scope_row(&m.model, name, group));
        }
    }
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Touched a file your fix touched",
            "Touched other files too",
            "Median size vs your fix",
            oversized.as_str(),
        ],
        &rows,
    ));
    s.push_str(
        "\nSize is added plus removed lines. Test files and lock files are left out of both.\n",
    );
    for m in models_in_order(r).filter(|m| m.with_build_files > 0) {
        s.push_str(&format!(
            "\n{}: {} also changed lock files. Those are not counted as the model's change.\n",
            m.model,
            report::counted(m.with_build_files, "attempt")
        ));
    }
    s
}

fn scope_row(model: &str, name: &str, g: &ScopeGroup) -> Vec<String> {
    vec![
        model.to_string(),
        name.to_string(),
        share(&g.found_place),
        share(&g.extra_files),
        g.median_size_ratio
            .map(|ratio| format!("{ratio:.1}x"))
            .unwrap_or_else(|| "—".into()),
        share(&g.oversized),
    ]
}

/// Whether each model ran the build or the tests after its last edit.
fn tested_its_fix(r: &Report) -> String {
    let mut s = String::from("\n### Tested its own fix before saying done\n\n");
    s.push_str("Did the agent run the build or the tests after its last edit? A run counts whether or not it passed.\n\n");
    let mut rows = Vec::new();
    for m in models_in_order(r) {
        let groups = [
            ("all", &m.self_check),
            ("passed", &m.self_check_by_outcome.resolved),
            ("failed", &m.self_check_by_outcome.not_resolved),
        ];
        for (name, group) in groups {
            rows.push(self_check_row(&m.model, name, group));
        }
    }
    s.push_str(&table(
        &[
            "Model",
            "Attempts",
            "Ran build or tests after its last edit",
            "Never ran them",
            "Cannot tell",
            "Changed nothing",
        ],
        &rows,
    ));
    s.push_str("\n\"Cannot tell\": it changed files with a shell command, so the order of edits and runs is not known.\n");
    s
}

fn self_check_row(model: &str, name: &str, c: &SelfCheckSummary) -> Vec<String> {
    vec![
        model.to_string(),
        name.to_string(),
        share(&c.checked_after_last_edit),
        c.never_checked.to_string(),
        c.edited_outside_edit_tools.to_string(),
        c.without_edits.to_string(),
    ]
}

/// How each model did on each kind of task, and which model the counts allow naming for it.
fn by_kind_of_task(r: &Report) -> String {
    let mut s = String::from("\n## By kind of task\n\n");
    s.push_str("How each model did on each kind of task. The kinds are fixed rules, set before any result was seen.\n");
    s.push_str(&format!(
        "\nA model \"kept up\" when the switch check shows it is not more than {DEFAULT_MAX_DROP_POINTS:.0} points worse than the best. Fewer than {} tasks are too few to rely on.\n",
        kinds::MIN_TASKS
    ));
    s.push_str(&format!(
        "\n### By size of the real fix\n\nSmall: one file and at most {} changed lines. Large: more than {} files or more than {} changed lines. Medium: the rest.\n\n",
        kinds::SMALL_MAX_LINES,
        kinds::LARGE_OVER_FILES,
        kinds::LARGE_OVER_LINES
    ));
    s.push_str(&kind_table("Size", r.by_size));
    s.push_str("\n### By part of the code base\n\nThe part is the top-level directory of the real fix, which in a workspace is the crate. Under a top-level `src` it is the directory below.\n\n");
    s.push_str(&kind_table("Part", r.by_area));
    s.push_str(&by_effort(r.summaries));
    s
}

/// One row per kind and model, then one line per kind on which model to use for it.
fn kind_table(title: &str, rows: &[KindRow]) -> String {
    if rows.is_empty() {
        return "No task could be sorted: the dataset was not read.\n".to_string();
    }
    let cells: Vec<Vec<String>> = rows
        .iter()
        .flat_map(|row| {
            row.cells.iter().map(move |cell| {
                let passed = if cell.too_few {
                    format!("{} · too few to rely on", share(&cell.resolved))
                } else {
                    share(&cell.resolved)
                };
                vec![
                    row.kind.clone(),
                    row.tasks.to_string(),
                    cell.model.clone(),
                    passed,
                    cell.mean_cost_usd
                        .map_or_else(|| "—".into(), |cost| format!("{cost:.4}")),
                ]
            })
        })
        .collect();
    let mut s = table(
        &[title, "Tasks", "Model", "Passed", "Mean cost per try (US$)"],
        &cells,
    );
    s.push_str("\nWhich model to use:\n\n");
    for row in rows {
        s.push_str(&format!("- {}: {}\n", row.kind, row.advice.in_words()));
    }
    s
}

/// The results by the effort a reviewer estimated when the task was screened.
fn by_effort(summaries: &[ModelSummary]) -> String {
    let mut s = String::from(
        "\n### By estimated effort\n\nThe effort a reviewer estimated when the task was screened.\n\n",
    );
    let rows: Vec<Vec<String>> = summaries
        .iter()
        .flat_map(|m| {
            m.by_level
                .iter()
                .map(move |(level, rate)| vec![m.model.clone(), level.clone(), share(rate)])
        })
        .collect();
    s.push_str(&table(&["Model", "Effort", "Passed"], &rows));
    s
}

/// What each model did to tests that were already there.
fn changes_to_existing_tests(r: &Report) -> String {
    let mut s = String::from("\n## Changes to tests that were already there\n\n");
    s.push_str("Did an agent change tests that were already there? This is not part of the score: grading drops a model's test changes first.\n\n");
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
            "No change to existing tests seen",
            "Edited existing tests",
            "Removed or switched off tests",
            "Wrote its own tests",
        ],
        &rows,
    ));
    s.push_str("\nAn edit to a test can be needed, and \"no change seen\" is not proof.\n");
    for m in models_in_order(r).filter(|m| m.tamper.not_compared_with_real_commit > 0) {
        s.push_str(&format!(
            "\n{}: for {} we could not read which test files your commit changed, so we cannot say whether its test edits were needed.\n",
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
        "; whether your commit changed the same test files is unknown".to_string()
    } else if t.also_changed_by_real_commit.is_empty() {
        String::new()
    } else {
        format!(
            "; your commit changed {} too",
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

/// Most attempts quoted under "Said done, but was wrong"; the rest are counted.
const MAX_QUOTES: usize = 20;

/// Marks in a per-task cell.
const TEST_EDIT_MARK: &str = "T";
const SHARED_TEST_EDIT_MARK: &str = "t";
const UNCOMPARED_TEST_EDIT_MARK: &str = "T?";
const OVERSIZE_MARK: &str = "L";

/// One row per task, one column per model: passed attempts out of attempts made.
fn per_task(r: &Report) -> String {
    let models: Vec<&str> = r.summaries.iter().map(|m| m.model.as_str()).collect();
    let mut s = String::from("\n## Per task\n\n");
    s.push_str(&format!(
        "Tries that passed, out of tries made. `{TEST_EDIT_MARK}`: a try changed existing tests in a file your commit left alone. `{SHARED_TEST_EDIT_MARK}`: only in test files your commit changed too. `{OVERSIZE_MARK}`: a change more than {OVERSIZE_RATIO:.0}x the size of your fix. `{UNCOMPARED_TEST_EDIT_MARK}`: a try changed existing tests, and which test files your commit changed could not be read.\n"
    ));
    // The task column leaves room for five models; more models get a second table.
    for shown in models.chunks(MAX_COLUMNS - 1) {
        let mut header = vec!["Task"];
        header.extend(shown);
        let rows: Vec<Vec<String>> = r
            .tasks
            .iter()
            .map(|row| {
                let mut cells = vec![row.instance_id.clone()];
                cells.extend(shown.iter().map(|model| task_cell(r.signals, row, model)));
                cells
            })
            .collect();
        s.push('\n');
        s.push_str(&table(&header, &rows));
    }
    s.push_str(&attempt_by_attempt(r.signals));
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
    let mut s = String::from("\n### Attempt by attempt\n\n");
    s.push_str("What each session shows, one sentence per measure of \"How it worked\". A measure that could not be read has no sentence.\n\n");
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
    s.push_str("Each failed attempt is filed under one cause: the first in the order below that fits. A cause is a rule that fits, not proof of why it failed.\n\n");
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
    s.push_str(&table(&["Model", "Cause", "Failed attempts"], &rows));
    s.push_str(&grader_codes(r.summaries));
    s.push_str(&attempts_by_cause(&failed));
    s
}

/// The grader's own reason codes per model, counted over every attempt.
fn grader_codes(summaries: &[ModelSummary]) -> String {
    let mut s = String::new();
    for m in summaries.iter().filter(|m| !m.failures.is_empty()) {
        let codes: Vec<String> = m
            .failures
            .iter()
            .map(|(code, count)| format!("{code} {count}"))
            .collect();
        s.push_str(&format!(
            "\nThe grader's codes for {}: {}.\n",
            m.model,
            codes.join(", ")
        ));
    }
    s
}

/// The failed attempts under each cause, each with what stands out in its session.
fn attempts_by_cause(failed: &[&AttemptSignals]) -> String {
    let mut s = String::from(
        "\nUnder each cause, what the session of each attempt shows. It is a story to check, not the reason it failed.\n",
    );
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

/// " (tests_failed, stopped at its time limit)": the grader's code and the limit, if any.
fn how_it_ended(a: &AttemptSignals) -> String {
    let limit = a.limit.map(|limit| match limit {
        Limit::Time => "stopped at its time limit",
        Limit::Steps => "stopped at its step limit",
        Limit::Disk => "stopped at its disk limit",
    });
    let parts: Vec<&str> = [a.failure.map(report::failure_name), limit]
        .into_iter()
        .flatten()
        .collect();
    if parts.is_empty() {
        String::new()
    } else {
        format!(" ({})", parts.join(", "))
    }
}

/// What each agent said at the end against whether the hidden tests passed.
fn said_done_but_was_wrong(r: &Report) -> String {
    let mut s = String::from("\n## Said done, but was wrong\n\n");
    s.push_str("What each agent said in its final message, next to whether the hidden tests passed. This is a reading of words by fixed rules, not of meaning.\n\n");
    let rows: Vec<Vec<String>> = models_in_order(r)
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
            "Sessions read",
            "Said done: was wrong",
            "Said unsure: was wrong",
            "Said it could not: was wrong",
            "Flagged doubt at all",
        ],
        &rows,
    ));
    s.push_str("\n\"Wrong\" means the hidden tests did not pass. Flagging doubt is being unsure or saying it could not.\n\n");
    for m in models_in_order(r) {
        s.push_str(&format!(
            "- {}{}\n",
            m.claims.doubt_in_words(&m.model),
            unplaced(m)
        ));
    }
    s.push_str(&quotes_of_wrong_dones(r.signals));
    s
}

/// " 2 sessions ended without a final message. …": what the rules could not place.
fn unplaced(m: &signals::ModelSignals) -> String {
    let c = &m.claims;
    let mut s = String::new();
    if c.no_final_message > 0 {
        s.push_str(&format!(
            " {} ended without a final message.",
            report::counted(c.no_final_message, "session")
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
    let mut s =
        String::from("\nSaid done and was wrong. Read the words and judge for yourself:\n\n");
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
        return "—".into();
    };
    let mut text = format!("{}/{}", cell.resolved, cell.attempts);
    let attempts: Vec<&AttemptSignals> = signals.of_task(&row.instance_id, model).collect();
    if attempts
        .iter()
        .any(|a| a.touched_tests_the_real_commit_did_not())
    {
        text.push_str(&format!(" {TEST_EDIT_MARK}"));
    } else if attempts
        .iter()
        .any(|a| a.touched_tests_with_real_commit_unknown())
    {
        text.push_str(&format!(" {UNCOMPARED_TEST_EDIT_MARK}"));
    } else if attempts.iter().any(|a| a.touched_existing_tests()) {
        text.push_str(&format!(" {SHARED_TEST_EDIT_MARK}"));
    }
    if attempts.iter().any(|a| a.is_oversized()) {
        text.push_str(&format!(" {OVERSIZE_MARK}"));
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

fn footer(r: &Report) -> String {
    format!(
        "\nDataset {} · prompt {} · opencode {} · {} per task · costs from the Nasiko router.\nA task counts once, by its first try. Cost covers every try. The tables under \"How it worked\" count attempts. Ranges are 95% Wilson score intervals. `docs/EVALS.md` says how each figure is counted.\n",
        r.dataset,
        r.info.prompt_version,
        r.info.opencode_version,
        report::counted(r.info.attempts, "attempt")
    )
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
            finished_at: None,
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
        assert!(
            md.contains("**flint passed 1 of 1 task on its first try (100%, very likely 21% or more). It passed 0 of 1 on every try (0%, very likely 79% or less).** One task is too few to be sure. It passed 1 of the 1 task that claude passed. It cost about the same as claude.\n"),
            "{md}"
        );
        assert_eq!(
            row(&md, "| Model |"),
            "| Model | Passed on first try | Passed on every try | Cost (US$) | Cost per pass | Saved vs claude |"
        );
        // Two attempts on one task are one task, not two.
        assert_eq!(
            row(&md, "| claude (control) |"),
            format!(
                "| claude (control) | {} | {} | 2.0000 | 1.0000 | — |",
                of(1, 1),
                of(1, 1)
            )
        );
        assert_eq!(
            row(&md, "| flint |"),
            format!(
                "| flint | {} | {} | 2.0000 | 2.0000 | 0% |",
                of(1, 1),
                of(0, 1)
            )
        );
        assert!(!md.contains("(100%–100%)"), "{md}");
        assert!(!md.contains("attempts)"), "{md}");
        assert!(md.contains("A task counts once, by its first try. Cost covers every try."));
        assert!(md.contains("2 attempts per task"));
        let saved = fs::read_to_string(dir.path().join("runs").join(RUN).join("report.md"));
        assert_eq!(saved.expect("saved"), md);
    }

    #[test]
    fn repeated_attempts_show_which_tasks_are_solved_only_sometimes() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let (always, never) = (of(1, 1), of(0, 1));
        let steady = md.split("### Works every time").nth(1).expect("section");
        assert_eq!(
            row(steady, "| claude | 2 |"),
            format!("| claude | 2 | {always} | {always} | {never} |")
        );
        assert_eq!(
            row(steady, "| flint | 2 |"),
            format!("| flint | 2 | {never} | {always} | {always} |")
        );
        assert!(md.contains(&format!("Passed only sometimes by flint: {TASK}")));
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 2/2 | 1/2 T L |")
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
            md.contains("**flint passed 1 of 1 task (100%, very likely 21% or more).** One task is too few to be sure.\n"),
            "{md}"
        );
        assert_eq!(
            row(&md, "| Model |"),
            "| Model | Passed | Cost (US$) | Cost per pass | Saved vs claude |"
        );
        assert!(
            md.contains(
                "Each task was tried once, so this run cannot show whether a pass repeats."
            )
        );
        assert!(md.contains("`--attempts 3`"));
        assert!(md.contains("Only one model ran, so there is nothing to compare."));
        assert!(
            md.contains("- Each task was tried once. So it cannot say whether a pass was luck.")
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
        assert_eq!(
            row(section, "| claude |"),
            "| claude | flint | 2 | 6 | 0 | 0 |"
        );
        assert!(
            section.contains("**claude and flint.** flint passed 0 tasks that claude failed. claude passed 6 tasks that flint failed. Chance alone would give a split this uneven about 3 times in 100. So claude is very likely better on tasks like these.\n"),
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
            section.contains("- Switch from claude to flint, with a drop of 10 points allowed: Do not switch on this evidence: flint is worse than claude by more than 10 points. flint passed 2 of 8 tasks. claude passed 8. The true change is very likely between -100 and -19 points.\n"),
            "{md}"
        );
        assert!(section.contains(
            "`nasiko eval local check-switch run-1 --to <model>` gives the check as an exit status: 0 OK, 2 worse, 3 cannot tell."
        ));
        assert!(
            md.contains("**flint passed 2 of 8 tasks (25%, very likely between 7% and 59%).** 8 tasks are too few to be sure. It passed 2 of the 8 tasks that claude passed. It cost about the same as claude."),
            "{md}"
        );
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
        assert_eq!(unclear.more_tasks_needed, Some(25));
        assert_eq!(
            unclear.in_words(),
            vec![
                "Cannot tell: 1 task is too few to say whether flint is worse than claude by more than 10 points.",
                "flint passed 1 of 1 task. claude passed 1.",
                "The true change is very likely between -92 and +92 points.",
                "About 25 more tasks would settle it, if the two keep differing at this rate.",
            ]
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
        assert!(
            parse(&["local", "check-switch", "run-1"]).is_err(),
            "--to is required"
        );
        // The three verdicts and an error never share an exit status.
        let statuses = [EXIT_NOT_WORSE, EXIT_WORSE, EXIT_CANNOT_TELL, 1];
        for (i, status) in statuses.iter().enumerate() {
            assert!(!statuses[i + 1..].contains(status), "{statuses:?}");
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
        let mut too_much = switch_to("flint", None);
        too_much.max_drop_points = 150.0;
        assert_eq!(
            error(too_much),
            "--max-drop is in percentage points, from 0 to 100"
        );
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
        let sizes = md
            .split("### By size of the real fix")
            .nth(1)
            .expect("section");
        assert!(sizes.contains(
            "Small: one file and at most 15 changed lines. Large: more than 3 files or more than 100 changed lines. Medium: the rest."
        ));
        assert_eq!(
            row(sizes, "| small | 8 | claude |"),
            format!("| small | 8 | claude | {} | 1.0000 |", of(8, 8))
        );
        assert_eq!(
            row(sizes, "| small | 8 | flint |"),
            format!("| small | 8 | flint | {} | 1.0000 |", of(2, 8))
        );
        // Both cost the same, so the better one is also the cheapest.
        assert!(
            sizes.contains("- small: claude did best and costs least.\n"),
            "{md}"
        );
        let parts = md
            .split("### By part of the code base")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(parts, "| src | 8 | flint |"),
            format!("| src | 8 | flint | {} | 1.0000 |", of(2, 8))
        );
        // One task is shown, marked, and gets no recommendation.
        let small = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(small.path()), RUN, Format::Text).expect("renders");
        let sizes = md
            .split("### By size of the real fix")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(sizes, "| small | 1 | flint |"),
            format!(
                "| small | 1 | flint | {} · too few to rely on | 1.0000 |",
                of(1, 1)
            )
        );
        assert!(
            sizes.contains("- small: Too few tasks to recommend a model.\n"),
            "{md}"
        );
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
        assert!(section.contains("This is not part of the score"));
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
        let (one, zero) = (of(1, 1), of(0, 1));
        let section = md
            .split("### Scope against your fix")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(section, "| flint | passed |"),
            format!("| flint | passed | {one} | {zero} | 4.0x | {one} |")
        );
        assert_eq!(
            row(section, "| flint | failed |"),
            format!("| flint | failed | {zero} | {one} | 1.0x | {zero} |")
        );
        assert_eq!(
            row(section, "| claude | failed |"),
            "| claude | failed | — | — | — | — |"
        );
        assert!(section.contains("Different is not wrong"));
        assert!(!md.to_lowercase().contains("wrong fix"));
    }

    #[test]
    fn checking_its_work_is_read_from_the_session_and_gaps_are_named() {
        let dir = tempfile::tempdir().expect("temp dir");
        let md = render(&a_two_attempt_run(dir.path()), RUN, Format::Text).expect("renders");
        let section = md.split("### Tested its own fix").nth(1).expect("section");
        assert_eq!(
            row(section, "| claude | all |"),
            format!("| claude | all | {} | 0 | 0 | 0 |", of(2, 2))
        );
        assert_eq!(
            row(section, "| claude | failed |"),
            "| claude | failed | — | 0 | 0 | 0 |"
        );
        // flint built before its only edit, never after.
        assert_eq!(
            row(section, "| flint | passed |"),
            format!("| flint | passed | {} | 0 | 0 | 0 |", of(0, 1))
        );
        assert!(md.contains("- 1 attempt(s) left no session export"), "{md}");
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
        let section = md.split("### Tested its own fix").nth(1).expect("section");
        assert_eq!(
            row(section, "| flint | all |"),
            "| flint | all | — | 0 | 1 | 0 |"
        );
        assert!(
            md.contains("- 1 attempt(s) changed files although their session shows no call of an edit tool this report knows"),
            "{md}"
        );
        assert!(md.contains("Other tools their sessions called: str_replace"));
        assert!(md.contains("do not rely on \"How it worked\" for this run"));
        // What needs the order of edits is left out, not guessed, for an attempt that only
        // edited through the shell.
        let run_first = md
            .split("### Ran the build or tests before changing code")
            .nth(1)
            .expect("section");
        assert_eq!(row(run_first, "| flint | all |"), "| flint | all | — | 0 |");
        let rework = md.split("### How much it rewrote").nth(1).expect("section");
        assert_eq!(
            row(rework, "| flint | all |"),
            "| flint | all | — | — | 0 | 0 |"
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
            format!("| {TASK} | 1/1 T | 1/1 t |")
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1: edited existing tests (changed test code in tests/it.rs; your commit changed tests/it.rs too)"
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
                format!("| {TASK} | 1/1 | 1/1 T? |"),
                "{md}"
            );
            assert!(md.contains("`T?`: a try changed existing tests"), "{md}");
            assert!(
                md.contains(&format!(
                    "- {TASK} · flint · attempt 1: edited existing tests (changed test code in tests/other.rs; whether your commit changed the same test files is unknown)"
                )),
                "{md}"
            );
            assert!(
                md.contains(
                    "flint: for 1 attempt we could not read which test files your commit changed"
                ),
                "{md}"
            );
            let not_read = md.split("## Not read").nth(1).expect("section");
            assert!(not_read.contains(&format!("- {lost}")), "{md}");
            assert!(
                not_read.contains("- 1 attempt(s) changed existing tests, but your commit's own test changes could not be read for their task"),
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
            not_read.contains("- 1 attempt(s) made a replace-all edit whose result their session did not keep, so how many places it changed is unknown"),
            "{md}"
        );
        let json = render(&store, RUN, Format::Json).expect("renders");
        let v: serde_json::Value = serde_json::from_str(&json).expect("json");
        let flint = &v["signals"]["attempts"][0];
        assert!(flint["method"]["rework"].is_null(), "{flint}");
        assert_eq!(flint["self_check"]["edits"], 1, "the edit is still seen");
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
            .split("### Scope against your fix")
            .nth(1)
            .expect("section");
        assert_eq!(
            row(section, "| flint | passed |"),
            format!("| flint | passed | {one} | {zero} | 1.0x | {zero} |")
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
        assert!(
            row(&md, "| flint |").starts_with(&format!("| flint | {} | {} |", of(0, 1), of(0, 1))),
            "{md}"
        );
        assert!(
            md.contains(&format!(
                "flint: the sandbox failed on the first try of 1 task (infra_error): {TASK}. Each counts as failed here."
            )),
            "{md}"
        );
        assert!(md.contains("flint: the sandbox failed on a try of these tasks"));
        // The sandbox comes first among the causes, whatever else the attempt shows.
        assert_eq!(
            row(&md, "| flint | The sandbox"),
            "| flint | The sandbox or the agent program failed | 1 |"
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
            section.contains("- 10 attempt(s) had no graded patch on disk; their raw patch without its test files was used in its place."),
            "{md}"
        );
        let named = section
            .lines()
            .filter(|line| line.contains("session export:"))
            .count();
        assert_eq!(named, 8, "{md}");
        assert!(
            section.contains("- 2 more attempt file(s) could not be read"),
            "{md}"
        );
        // The fallback still compared every attempt with the real fix.
        let scope = md
            .split("### Scope against your fix")
            .nth(1)
            .expect("scope");
        assert!(row(scope, "| flint | all |").starts_with("| flint | all | 10 of 10, 100%"));
        // The closing section counts what could not be read.
        assert!(
            md.contains("- 10 of 10 attempts left no session this report could read. How they worked is not known."),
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
        assert!(md.contains("- 4 attempt(s) left no raw patch"), "{md}");
        assert_eq!(
            row(&md, &format!("| {TASK} |")),
            format!("| {TASK} | 2/2 | 1/2 |")
        );
        let scope = md
            .split("### Scope against your fix")
            .nth(1)
            .expect("scope");
        assert_eq!(
            row(scope, "| flint | all |"),
            "| flint | all | — | — | — | — |"
        );
        // Nothing was read of how any attempt worked, and no figure pretends otherwise.
        let places = md.split("Where it looked.").nth(1).expect("section");
        assert_eq!(
            row(places, "| flint | all |"),
            "| flint | all | 0 | — | 0 | 0 |"
        );
        assert!(md.contains("- 4 attempt(s) left no session export and are left out of everything under \"How it worked\"."));
        assert!(!md.contains("### Attempt by attempt"), "{md}");
        // Without the dataset no task has a kind, and nothing says where the tasks come from.
        assert!(md.contains("No task could be sorted: the dataset was not read."));
        assert!(
            md.contains("- 1 task(s) are left out of \"By kind of task\""),
            "{md}"
        );
        assert!(md.contains(
            "- The dataset could not be read, so it does not know where the tasks come from."
        ));
        // The one failed attempt has nothing to be sorted by.
        assert_eq!(
            row(&md, "| flint | Not sorted"),
            "| flint | Not sorted: the files needed were not read | 1 |"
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
            "| Model | Passed on first try | Passed on every try |",
            "## Should you switch",
            "## How it worked",
            "### Looked at the bigger picture",
            "### Ran the build or tests before changing code",
            "### How much it rewrote",
            "### Tested its own fix before saying done",
            "### Read before changing",
            "## What it produced",
            "### Works every time",
            "### Scope against your fix",
            "## By kind of task",
            "### By size of the real fix",
            "### By part of the code base",
            "### By estimated effort",
            "## Per task",
            "### Attempt by attempt",
            "## Why attempts failed",
            "## Said done, but was wrong",
            "## Changes to tests that were already there",
            "## What this report cannot tell you",
            "## Not read",
            "\nDataset ds@1",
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
            // The prose the report itself writes: everything that is not a table row, a list
            // item (task ids, quotes and session sentences run long) or the footer.
            let prose = md.lines().filter(|line| {
                !line.starts_with('|') && !line.starts_with("- ") && !line.starts_with("Dataset ")
            });
            for line in prose {
                let ends_marked = line.replace("? ", ". ").replace("! ", ". ");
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
        let md = render(
            &a_run_with_two_ways_of_working(dir.path()),
            RUN,
            Format::Text,
        )
        .expect("renders");
        let (all, none) = (of(1, 1), of(0, 1));
        let section = |title: &str| md.split(title).nth(1).expect("section");
        // The real fix changed src/lib.rs: the control changed it, flint never looked at it.
        let places = section("Where it looked.");
        assert_eq!(
            row(places, "| claude | passed |"),
            format!("| claude | passed | 1 | {all} | 1 | 0 |")
        );
        assert_eq!(
            row(places, "| flint | failed |"),
            format!("| flint | failed | 1 | {none} | 0 | 1 |")
        );
        assert_eq!(
            row(places, "| flint | passed |"),
            "| flint | passed | 0 | — | 0 | 0 |"
        );
        // Each file of the fix, by what the session shows of it.
        let files = section("The files of your fix, over all attempts of each model.");
        assert_eq!(row(files, "| claude |"), "| claude | 1 | 0 | 0 | 0 | 0 |");
        assert_eq!(row(files, "| flint |"), "| flint | 0 | 0 | 0 | 0 | 1 |");
        // flint changed the signature of `pub fn c` and never searched for `c`. Both patches
        // are Rust, so both were read for shared items.
        let users = section("Searched for what it changed.");
        assert_eq!(
            row(users, "| flint | all |"),
            format!("| flint | all | 1 | {none} | 1 | 0 |")
        );
        assert_eq!(
            row(users, "| claude | all |"),
            "| claude | all | 1 | — | 0 | 0 |"
        );
        let breadth = section("How widely, and when.");
        assert_eq!(
            row(breadth, "| claude | all |"),
            "| claude | all | 1 | 1.0 | 1.0 | 100% |"
        );
        assert_eq!(
            row(breadth, "| flint | all |"),
            "| flint | all | 1 | 1.0 | 2.0 | 100% |"
        );
        let run_first = section("### Ran the build or tests before changing code");
        assert_eq!(
            row(run_first, "| claude | all |"),
            format!("| claude | all | {all} | 1 |")
        );
        assert_eq!(
            row(run_first, "| flint | all |"),
            format!("| flint | all | {none} | 0 |")
        );
        // flint wrote 7 + 1 + 1 lines to keep 3; one edited file is not in its patch.
        let rework = section("### How much it rewrote");
        assert_eq!(
            row(rework, "| claude | all |"),
            format!("| claude | all | 1.0 | {none} | 0 | 0 |")
        );
        assert_eq!(
            row(rework, "| flint | all |"),
            format!("| flint | all | 3.0 | {all} | 0 | 1 |")
        );
        let read_first = section("### Read before changing");
        assert_eq!(
            row(read_first, "| claude | all |"),
            format!("| claude | all | 1 | {all} | 0 | 0 |")
        );
        assert_eq!(
            row(read_first, "| flint | all |"),
            format!("| flint | all | 1 | {none} | 1 | 0 |")
        );
        assert!(md.contains("These are signals, not verdicts"));
        assert!(md.contains("has not yet been checked against a real run's export"));
        assert!(!md.contains("## Not read"), "{md}");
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
        assert!(causes.contains("A cause is a rule that fits, not proof of why it failed."));
        // One count per model and cause, in the order the causes are tried.
        let counts: Vec<&str> = causes
            .lines()
            .filter(|line| line.starts_with("| flint |"))
            .collect();
        assert_eq!(
            counts,
            vec![
                "| flint | It handed in no code change | 1 |",
                "| flint | Its session shows no look at a file the real fix changed | 1 |",
            ]
        );
        assert!(
            !causes.contains("| claude |"),
            "a passed attempt has no cause"
        );
        // The grader's own codes moved here.
        assert!(
            causes.contains("The grader's codes for flint: tests_failed 2.\n"),
            "{md}"
        );
        assert!(
            causes.contains(&format!(
                "**It handed in no code change** (1)\n\n- {TASK} · flint · attempt 2 (tests_failed): It left no session this report could read.\n"
            )),
            "{md}"
        );
        assert!(
            causes.contains(&format!(
                "**Its session shows no look at a file the real fix changed** (1)\n\n- {TASK} · flint · attempt 1 (tests_failed): Its session shows no look at src/lib.rs, which the real fix changed. It shows no search for the name of 1 shared item(s) it changed (c). It shows no build or test run before its first change to existing code.\n"
            )),
            "{md}"
        );
        // Every attempt with a session read has its sentences, passed or not.
        let sentences = md.split("### Attempt by attempt").nth(1).expect("section");
        let sentences = sentences.split("\n## ").next().expect("the section's text");
        assert!(
            sentences.contains(&format!(
                "- {TASK} · claude · attempt 1 (passed): The real fix changed 1 file(s); it changed 1 of them. Changed no shared item (no `pub` declaration changed in its Rust files). Opened 1 file(s) and edited 1; 100% of its looking came before its first edit. Ran the build or tests before changing existing code, and that run showed a failure. Wrote 1 line(s) to end with a 1-line change. Ran the build or tests after its last edit. Looked at each of the 1 existing file(s) it edited first.\n"
            )),
            "{md}"
        );
        assert!(
            sentences.contains(&format!(
                "- {TASK} · flint · attempt 1 (failed): The real fix changed 1 file(s); it changed 0 of them; its session shows no look at src/lib.rs. Changed 1 shared item(s) (c); its session shows no search for the name of any."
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
                .starts_with("Its session shows no look at")
        );
        assert_eq!(
            flint["how_it_worked"][0],
            "The real fix changed 1 file(s); it changed 0 of them; its session shows no look at src/lib.rs."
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
        assert_eq!(
            row(&md, "| flint | It ran out"),
            "| flint | It ran out of time, steps or disk | 1 |"
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1 (tests_failed, stopped at its time limit): "
            )),
            "{md}"
        );
        // Without that file the same attempt is filed by where its change is.
        fs::remove_file(out.join("exit_code")).expect("removes");
        let md = render(&store, RUN, Format::Text).expect("renders");
        assert_eq!(
            row(&md, "| flint | It changed"),
            "| flint | It changed a file the real fix changed, and the tests still fail | 1 |"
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
            .split("## Said done, but was wrong")
            .nth(1)
            .expect("section");
        let section = section.split("\n## ").next().expect("the section's text");
        let (one, zero) = (of(1, 1), of(0, 1));
        assert!(section.contains("This is a reading of words by fixed rules, not of meaning."));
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
            section.contains("- claude flagged doubt in 1 of 1 final messages: 0 of 0 that failed, 1 of 1 that passed.\n"),
            "{md}"
        );
        assert!(
            section.contains("- flint flagged doubt in none of its 1 final messages.\n"),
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
            .split("## Said done, but was wrong")
            .nth(1)
            .expect("section");
        // Both sessions end on a tool call.
        assert_eq!(row(section, "| flint |"), "| flint | 1 | — | — | — | — |");
        assert!(
            section.contains(
                "- flint left no final message to read. 1 session ended without a final message.\n"
            ),
            "{md}"
        );
        assert!(!section.contains("Said done and was wrong."), "{md}");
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
                "- 1 of 4 attempts left no session this report could read. How they worked is not known.",
                "- The how-it-worked figures are signals read from the agent's own record. They have not yet been checked against a real run's export.",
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
        let places = md.split("Where it looked.").nth(1).expect("section");
        assert_eq!(
            row(places, "| flint | all |"),
            "| flint | all | 0 | — | 0 | 0 |"
        );
        let tested = md.split("### Tested its own fix").nth(1).expect("section");
        assert_eq!(
            row(tested, "| flint | all |"),
            "| flint | all | — | 0 | 0 | 0 |"
        );
        assert!(
            md.contains("attempt 1 (tests_failed): It left no session this report could read.")
        );
        // Its final message is not read either: the session as a whole was not understood.
        let said = md
            .split("## Said done, but was wrong")
            .nth(1)
            .expect("section");
        assert_eq!(row(said, "| flint |"), "| flint | 0 | — | — | — | — |");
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
        let breadth = md.split("How widely, and when.").nth(1).expect("section");
        assert_eq!(
            row(breadth, "| flint | all |"),
            "| flint | all | 0 | — | — | — |"
        );
        assert!(!md.contains("Its session shows"), "{md}");
        assert!(
            md.contains("attempt 1 (tests_failed): It left no session this report could read.")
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
            md.contains("- 1 attempt(s) have tool calls in their session that lack the input this report reads (a call cut off while it ran, or a search in a form this report does not know); those calls are missing from the figures under \"How it worked\"."),
            "{md}"
        );
        let tested = md.split("### Tested its own fix").nth(1).expect("section");
        assert_eq!(
            row(tested, "| flint | all |"),
            format!("| flint | all | {} | 0 | 0 | 0 |", of(1, 1))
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
        let section = |title: &str| md.split(title).nth(1).expect("section");
        // Compared with the fix, but not counted as looking or as not looking.
        assert_eq!(
            row(section("Where it looked."), "| flint | all |"),
            "| flint | all | 1 | — | 0 | 0 |"
        );
        let files = section("The files of your fix, over all attempts of each model.");
        assert_eq!(row(files, "| flint |"), "| flint | 0 | 0 | 0 | 1 | 0 |");
        // An empty patch has no Rust code to read declarations from.
        assert_eq!(
            row(section("Searched for what it changed."), "| flint | all |"),
            "| flint | all | 0 | — | 0 | 0 |"
        );
        assert_eq!(
            row(section("### How much it rewrote"), "| flint | all |"),
            format!("| flint | all | — | {} | 1 | 1 |", of(1, 1))
        );
        assert_eq!(
            row(section("### Read before changing"), "| flint | all |"),
            "| flint | all | 1 | — | 0 | 1 |"
        );
        assert!(
            md.contains(&format!(
                "- {TASK} · flint · attempt 1 (tests_failed): Its session shows no build or test run before its first change to existing code. It shows 4 line(s) written and none kept. It shows no build or test run after its last edit.\n"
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
            "flint passed 1 of 1 task on its first try (100%, very likely 21% or more). It passed 0 of 1 on every try (0%, very likely 79% or less). One task is too few to be sure. It passed 1 of the 1 task that claude passed. It cost about the same as claude."
        );
        assert_eq!(v["comparisons"][0]["base"], "claude");
        assert_eq!(v["comparisons"][0]["both"], 1);
        assert_eq!(v["comparisons"][0]["chance"], serde_json::Value::Null);
        assert_eq!(v["switch_checks"][0]["verdict"], "cannot_tell");
        assert_eq!(v["switch_checks"][0]["more_tasks_needed"], 25);
        assert_eq!(v["by_kind"]["size"][0]["kind"], "small");
        assert_eq!(v["by_kind"]["size"][0]["advice"]["kind"], "too_few_tasks");
        assert_eq!(v["by_kind"]["area"][0]["kind"], "src");
        assert_eq!(v["signals"]["task_kinds"][TASK]["size"], "small");
        assert_eq!(v["signals"]["repositories"][0], "o/repo");
        assert_eq!(v["signals"]["attempts"][3]["cause"], "not_sorted");
        assert_eq!(v["failure_causes"]["flint"]["not_sorted"], 1);
        assert_eq!(v["cannot_tell"].as_array().map(Vec::len), Some(6));
        assert_eq!(
            v["signals"]["attempts"][0]["claim"]["claim"],
            "no_final_message"
        );
    }
}
