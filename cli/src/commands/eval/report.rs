//! `nasiko eval local report <run>`: the verdict, how sure we are, the headline sentences and
//! the tables, as text, JSON or Markdown. `load` reads the files; `document` is pure.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use nasiko_evals::TaskInstance;
use nasiko_evals::grade::FailureClass;
use nasiko_evals::recommend::{
    Backtest, BacktestInput, CascadeResult, Settings, WARM_UP_TASKS, backtest, simulate_cascade,
};
use nasiko_evals::report::{self, AttemptRecord, IntegrityNotes, ModelSummary};
use nasiko_evals::stats::{self, Interval, SwitchDecision, SwitchVerdict};

use super::dataset;
use super::recommend::{History, load_history};
use super::run::{RunInfo, attempt_files};
use super::store::Store;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Text,
    Json,
    Markdown,
}

/// The non-inferiority margin when none is given: 10 points.
pub const DEFAULT_MARGIN: f64 = 0.10;

/// Whether the report's verdict sets the exit code.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GateMode {
    Off,
    On,
}

/// `nasiko eval local report <run> [--format] [--margin] [--gate [--candidate]]`.
pub struct ReportArgs {
    pub run: String,
    pub format: Format,
    pub margin: f64,
    pub gate: GateMode,
    pub candidate: Option<String>,
}

/// Everything a report is built from, read once from the run folder and the eval root.
pub struct RunData {
    pub info: RunInfo,
    pub records: Vec<AttemptRecord>,
    /// Every finished run, for the recommender's backtest; the error when it cannot be read.
    pub history: std::result::Result<History, String>,
    /// This run's frozen tasks, for its cascade simulation.
    pub run_tasks: std::result::Result<Vec<TaskInstance>, String>,
}

pub struct ReportOptions {
    pub format: Format,
    pub margin: f64,
}

/// The report's text and one switch decision per non-control label.
pub struct Rendered {
    pub text: String,
    pub decisions: Vec<(String, SwitchDecision)>,
}

/// Loads the run, builds the report and saves `report.md` / `report.json` for those formats.
pub fn render(store: &Store, run_id: &str, options: &ReportOptions) -> Result<Rendered> {
    let rendered = document(&load(store, run_id)?, options);
    write(store, run_id, options.format, &rendered.text)?;
    Ok(rendered)
}

/// Reads `run.json` and every stored `attempt.json`.
pub fn load(store: &Store, run_id: &str) -> Result<RunData> {
    let run_dir = store.layout().run_dir(run_id);
    let info: RunInfo = serde_json::from_str(
        &fs::read_to_string(run_dir.join("run.json"))
            .with_context(|| format!("no run {run_id}"))?,
    )?;
    let records = attempt_files(&run_dir)?
        .into_iter()
        .map(|(_, f)| f.record)
        .collect();
    let reference = format!("{}@{}", info.dataset, info.dataset_version);
    let run_tasks = dataset::load(store, &reference)
        .map(|(_, tasks)| tasks)
        .map_err(|e| format!("{e:#}"));
    Ok(RunData {
        info,
        records,
        history: read_history(store),
        run_tasks,
    })
}

/// Every finished run's history, or why it could not be read; never fails the report.
pub fn read_history(store: &Store) -> std::result::Result<History, String> {
    load_history(store).map_err(|e| format!("{e:#}"))
}

/// Saves the Markdown or JSON report next to `run.json`; text is not saved.
pub fn write(store: &Store, run_id: &str, format: Format, text: &str) -> Result<()> {
    let run_dir = store.layout().run_dir(run_id);
    match format {
        Format::Markdown => store.save_text(&run_dir.join("report.md"), text),
        Format::Json => store.save_text(&run_dir.join("report.json"), text),
        Format::Text => Ok(()),
    }
}

/// Builds the report from stored records only: no I/O, no model calls.
pub fn document(data: &RunData, options: &ReportOptions) -> Rendered {
    let control = control_with_records(data);
    let summaries = report::summarise(&data.records, control.unwrap_or(""));
    let decisions = decisions(&summaries, options.margin);
    let which = which_model(data, &summaries, control);
    let notes = report::integrity_notes(&data.records);
    let sections = Sections {
        summaries: &summaries,
        decisions: &decisions,
        which: &which,
        notes: &notes,
    };
    let text = match options.format {
        Format::Json => json(data, &sections, options.margin),
        Format::Text | Format::Markdown => markdown(data, &sections, control, options.margin),
    };
    Rendered { text, decisions }
}

/// The configured control, when it has at least one record.
fn control_with_records(data: &RunData) -> Option<&str> {
    let control = data.info.control.as_deref()?;
    data.records
        .iter()
        .any(|r| r.model == control)
        .then_some(control)
}

fn decisions(summaries: &[ModelSummary], margin: f64) -> Vec<(String, SwitchDecision)> {
    summaries
        .iter()
        .filter_map(|m| {
            let paired = m.paired.as_ref()?;
            Some((m.model.clone(), stats::switch_decision(paired, margin)))
        })
        .collect()
}

/// Everything the sections of one report are built from.
struct Sections<'a> {
    summaries: &'a [ModelSummary],
    decisions: &'a [(String, SwitchDecision)],
    which: &'a WhichModel,
    notes: &'a IntegrityNotes,
}

fn json(data: &RunData, sections: &Sections, margin: f64) -> String {
    let Sections {
        summaries,
        decisions,
        which,
        notes,
    } = sections;
    let decisions: Vec<_> = decisions
        .iter()
        .map(|(model, decision)| serde_json::json!({ "model": model, "decision": decision }))
        .collect();
    let value = serde_json::json!({
        "run": data.info,
        "summaries": summaries,
        "attempts": data.records,
        "margin": margin,
        "decisions": decisions,
        "recommendation": {
            "backtest": which.backtest,
            "cascades": which.cascades,
        },
        "integrity": notes,
    });
    format!("{value:#}")
}

fn markdown(data: &RunData, sections: &Sections, control: Option<&str>, margin: f64) -> String {
    let Sections {
        summaries,
        decisions,
        which,
        notes,
    } = *sections;
    let info = &data.info;
    let mut s = format!("# Replay eval {}\n\n", info.run_id);
    if data.records.is_empty() {
        s.push_str("No graded attempts yet.\n");
        return s;
    }
    s.push_str(&integrity_banner(notes));
    let dataset = format!("{}@{}", info.dataset, info.dataset_version);
    s.push_str(&verdict_lines(summaries, decisions, control, margin));
    s.push_str(&headlines(summaries, control, &dataset));
    s.push_str(&how_sure(data, summaries, control));
    s.push_str(&setups_table(info, summaries));
    s.push_str(&results_table(info, summaries));
    s.push_str(&by_difficulty(summaries));
    s.push_str(&failures(summaries));
    s.push_str(&which.text);
    s.push_str(&integrity_section(notes));
    s.push_str(&footer(info, &dataset));
    s
}

fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

/// `30–70%`: a range of percentages with one percent sign.
fn pct_range(low: f64, high: f64) -> String {
    format!("{:.0}–{}", low * 100.0, pct(high))
}

/// A difference in whole points with a sign: `−10`, `+3`, `0`.
fn signed_points(v: f64) -> String {
    let points = (v * 100.0).round();
    if points < 0.0 {
        format!("−{}", -points)
    } else if points > 0.0 {
        format!("+{points}")
    } else {
        "0".into()
    }
}

/// A margin in points, without a trailing `.0`: `10`, `2.5`.
fn margin_points(margin: f64) -> String {
    let points = (margin * 1000.0).round() / 10.0;
    format!("{points}")
}

fn label_suffix(info: &RunInfo, m: &ModelSummary) -> &'static str {
    if info.builders_tested.contains(&m.model) {
        " (built the dataset: optimistic)"
    } else if m.is_control {
        " (control)"
    } else {
        ""
    }
}

fn verdict_lines(
    summaries: &[ModelSummary],
    decisions: &[(String, SwitchDecision)],
    control: Option<&str>,
    margin: f64,
) -> String {
    let Some(control) = control else {
        return "No verdict: this run has no control model.\n\n".into();
    };
    if summaries.iter().all(|m| m.is_control) {
        return "No verdict: nothing to compare with the control.\n\n".into();
    }
    let m = margin_points(margin);
    let mut s = String::new();
    for (label, d) in decisions {
        let verdict = match d.verdict {
            SwitchVerdict::Switch => format!(
                "SWITCH. With 95% confidence {label} is at most {:.0} points worse than {control}.",
                (-d.lower_bound).max(0.0) * 100.0
            ),
            SwitchVerdict::Keep => format!(
                "KEEP {control}. With 95% confidence {label} is at least {:.0} points worse.",
                -d.upper_bound * 100.0
            ),
            SwitchVerdict::Inconclusive if d.tasks_needed > d.tasks => format!(
                "INCONCLUSIVE. About {} tasks needed ({} more).",
                d.tasks_needed,
                d.tasks_needed - d.tasks
            ),
            SwitchVerdict::Inconclusive => {
                "INCONCLUSIVE. The difference sits near the margin.".into()
            }
        };
        s.push_str(&format!(
            "**Verdict for {label} at a {m}-point margin: {verdict}**\n\n"
        ));
    }
    s
}

fn headlines(summaries: &[ModelSummary], control: Option<&str>, dataset: &str) -> String {
    summaries
        .iter()
        .filter(|m| !m.is_control)
        .map(|m| format!("**{}**\n\n", report::headline(m, control, dataset)))
        .collect()
}

/// Each label's set of tasks.
fn tasks_by_label(records: &[AttemptRecord]) -> BTreeMap<&str, BTreeSet<&str>> {
    let mut tasks: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for r in records {
        tasks
            .entry(r.model.as_str())
            .or_default()
            .insert(r.instance_id.as_str());
    }
    tasks
}

fn how_sure(data: &RunData, summaries: &[ModelSummary], control: Option<&str>) -> String {
    let mut s = String::from("## How sure are we?\n\n");
    s.push_str(&tasks_line(&data.records, control));
    s.push_str("| Model | Resolved (95% range) | Paired vs control (95% range) | Won / lost vs control | Cost per task (95% range) | Saving vs control (95% range) |\n");
    s.push_str("|---|---|---|---|---|---|\n");
    for m in summaries {
        s.push_str(&how_sure_row(&data.info, m));
    }
    s.push('\n');
    let Some(control) = control else {
        return s;
    };
    let tasks = tasks_by_label(&data.records);
    for m in summaries.iter().filter(|m| !m.is_control) {
        if let Some(r) = m.match_rate {
            s.push_str(&format!(
                "{} matched {} ({}) of the {} tasks {control} solved.\n",
                m.model,
                pct(r.value),
                pct_range(r.low95, r.high95),
                r.n
            ));
        }
        let unshared = match (tasks.get(m.model.as_str()), tasks.get(control)) {
            (Some(mine), Some(theirs)) => mine.symmetric_difference(theirs).count(),
            _ => 0,
        };
        if unshared > 0 {
            s.push_str(&format!(
                "{unshared} task(s) were run by only one of {} and {control} and are left out of the paired numbers.\n",
                m.model
            ));
        }
    }
    for m in summaries.iter().filter(|m| !m.is_control) {
        s.push_str(&advice(m));
    }
    s.push('\n');
    s
}

/// The rate a sample size is worked out for at ±10 points.
const ADVICE_MARGIN: f64 = 0.10;

/// How many tasks would pin the rate down, and whether retries or sessions would help more.
fn advice(m: &ModelSummary) -> String {
    let r = m.resolved;
    let p = if r.value == 0.0 || r.value == 1.0 {
        (r.low95 + r.high95) / 2.0
    } else {
        r.value
    };
    let mut s = format!(
        "To know {}'s resolved rate within ±{} points: about {} tasks (you have {}).\n",
        m.model,
        margin_points(ADVICE_MARGIN),
        stats::tasks_for_rate(p, ADVICE_MARGIN),
        r.n
    );
    if let Some(v) = m.variance {
        let help = if v.noise_share >= 0.5 {
            "More retries will help."
        } else {
            "Collect more sessions; more retries will not help."
        };
        s.push_str(&format!(
            "Uncertainty for {}: {:.0}% from too few tasks, {:.0}% from run-to-run noise. {help}\n",
            m.model,
            v.task_share * 100.0,
            v.noise_share * 100.0
        ));
    }
    s
}

/// One row per phase of each setup: what was asked, what the router sent, cost and its share,
/// output tokens per call and the serving models. Absent when no record carries a setup.
fn setups_table(info: &RunInfo, summaries: &[ModelSummary]) -> String {
    if summaries.iter().all(|m| m.phases.is_empty()) {
        return String::new();
    }
    let mut s = String::from(
        "## Setups\n\n| Setup | Phase | Model | Asked | Sent (router) | Cost (US$) | Share | Out tok/call | Served by |\n|---|---|---|---|---|---|---|---|---|\n",
    );
    for m in summaries {
        for p in &m.phases {
            let asked = if p.params.is_empty() {
                dash()
            } else {
                p.params.clone()
            };
            let sent = p
                .params_sent
                .as_ref()
                .map(flatten_sent)
                .filter(|keys| !keys.is_empty())
                .unwrap_or_else(dash);
            let per_call = if p.calls == 0 {
                dash()
            } else {
                (p.output_tokens / u64::from(p.calls)).to_string()
            };
            let mismatch = if p.mismatched_attempts > 0 {
                format!(
                    " ({} attempts served by another model)",
                    p.mismatched_attempts
                )
            } else {
                String::new()
            };
            s.push_str(&format!(
                "| {}{} | {} | {} | {asked} | {sent} | {:.4} | {} | {per_call} | {}{mismatch} |\n",
                m.model,
                label_suffix(info, m),
                p.phase.name(),
                p.model,
                p.cost_usd,
                pct(p.cost_share),
                p.served_by.join(", "),
            ));
        }
    }
    s.push_str("\nRanges above are per comparison and are not adjusted for the number of setups compared.\n");
    s.push_str("Reasoning-token counts are not available from the router; output tokens per call are the evidence that effort took effect.\n\n");
    s
}

/// `{"provider":{"require_parameters":true},"reasoning":{"effort":"low"}}` →
/// `reasoning.effort=low, provider.require_parameters`.
fn flatten_sent(sent: &serde_json::Value) -> String {
    fn walk(prefix: &str, value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                // The parameters first, the router's own `provider` constraint last.
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_by_key(|k| (k.as_str() == "provider", k.as_str()));
                for key in keys {
                    let inner = &map[key];
                    let path = if prefix.is_empty() {
                        key.clone()
                    } else {
                        format!("{prefix}.{key}")
                    };
                    walk(&path, inner, out);
                }
            }
            serde_json::Value::Bool(true) => out.push(prefix.to_string()),
            serde_json::Value::String(text) => out.push(format!("{prefix}={text}")),
            other => out.push(format!("{prefix}={other}")),
        }
    }
    let mut out = Vec::new();
    walk("", sent, &mut out);
    out.join(", ")
}

/// `Tasks: 20. Attempts: 40 (2 per task). Control: claude.`
fn tasks_line(records: &[AttemptRecord], control: Option<&str>) -> String {
    let mut per_task: BTreeMap<&str, u32> = BTreeMap::new();
    for r in records {
        *per_task.entry(r.instance_id.as_str()).or_default() += 1;
    }
    let counts: BTreeSet<u32> = per_task.values().copied().collect();
    let each = match counts.iter().next() {
        Some(k) if counts.len() == 1 => format!(" ({k} per task)"),
        _ => String::new(),
    };
    format!(
        "Tasks: {}. Attempts: {}{each}. Control: {}.\n\n",
        per_task.len(),
        records.len(),
        control.unwrap_or("—")
    )
}

fn how_sure_row(info: &RunInfo, m: &ModelSummary) -> String {
    let r = m.resolved;
    let resolved = format!(
        "{} ({}), n={}",
        pct(r.value),
        pct_range(r.low95, r.high95),
        r.n
    );
    let shared = m.paired.filter(|p| p.tasks > 0);
    let paired = shared.map_or_else(dash, |p| {
        format!(
            "{} pts ({} to {}), n={}",
            signed_points(p.mean_diff),
            signed_points(p.low95),
            signed_points(p.high95),
            p.tasks
        )
    });
    let won_lost = shared.map_or_else(dash, |p| {
        format!(
            "{} / {} (McNemar p={:.2})",
            p.candidate_only, p.control_only, p.mcnemar_p
        )
    });
    format!(
        "| {}{} | {resolved} | {paired} | {won_lost} | {} | {} |\n",
        m.model,
        label_suffix(info, m),
        cost_cell(m.cost_per_task, m.cost_per_task_range),
        saving_cell(m.saving_vs_control, m.saving_vs_control_range),
    )
}

fn dash() -> String {
    "—".into()
}

fn cost_cell(value: Option<f64>, range: Option<Interval>) -> String {
    match (value, range) {
        (Some(v), Some(r)) => format!("${v:.2} (${:.2}–{:.2})", r.low95, r.high95),
        (Some(v), None) => format!("${v:.2}"),
        (None, _) => dash(),
    }
}

fn saving_cell(value: Option<f64>, range: Option<Interval>) -> String {
    match (value, range) {
        (Some(v), Some(r)) => format!("{} ({})", pct(v), pct_range(r.low95, r.high95)),
        (Some(v), None) => pct(v),
        (None, _) => dash(),
    }
}

fn results_table(info: &RunInfo, summaries: &[ModelSummary]) -> String {
    let mut s = String::from(
        "| Model | Resolved (95% range) | Match | Cost (US$) | Per resolved | Saving vs control | Saving vs original | Unpriced | Tampered |\n",
    );
    s.push_str("|---|---|---|---|---|---|---|---|---|\n");
    for m in summaries {
        let opt = |v: Option<f64>, f: fn(f64) -> String| v.map(f).unwrap_or_else(dash);
        s.push_str(&format!(
            "| {}{} | {} ({}–{}), n={} | {} | {:.4} | {} | {} | {} | {} | {} of {} |\n",
            m.model,
            label_suffix(info, m),
            pct(m.resolved.value),
            pct(m.resolved.low95),
            pct(m.resolved.high95),
            m.resolved.n,
            opt(m.match_rate.map(|r| r.value), pct),
            m.cost_usd,
            opt(m.cost_per_resolved, |v| format!("{v:.4}")),
            opt(m.saving_vs_control, pct),
            opt(m.saving_vs_original, pct),
            m.unpriced_attempts,
            m.tampered_attempts(),
            m.attempts,
        ));
    }
    s
}

fn by_difficulty(summaries: &[ModelSummary]) -> String {
    let mut s =
        String::from("\n## By difficulty\n\n| Model | Level | Resolved | n |\n|---|---|---|---|\n");
    for m in summaries {
        for (level, r) in &m.by_level {
            s.push_str(&format!(
                "| {} | {level} | {} | {} |\n",
                m.model,
                pct(r.value),
                r.n
            ));
        }
    }
    s
}

fn failures(summaries: &[ModelSummary]) -> String {
    let mut s =
        String::from("\n## Why attempts failed\n\n| Model | Reason | Count |\n|---|---|---|\n");
    for m in summaries {
        for (reason, n) in &m.failures {
            s.push_str(&format!("| {} | {reason} | {n} |\n", m.model));
        }
    }
    s
}

/// A serde enum value's snake_case name.
fn snake<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_default()
}

/// Every tampered and canary-missing attempt, directly under the title; empty when none.
fn integrity_banner(notes: &IntegrityNotes) -> String {
    if notes.flagged.is_empty() {
        return String::new();
    }
    let count = |class: FailureClass| notes.flagged.iter().filter(|f| f.failure == class).count();
    let mut s = format!(
        "**Integrity: {} tampered, {} canary-missing attempt(s). Their results are not counted as resolved.**\n\n",
        count(FailureClass::Tampered),
        count(FailureClass::CanaryMissing)
    );
    for f in &notes.flagged {
        let reasons = if f.reasons.is_empty() {
            String::new()
        } else {
            let names: Vec<String> = f.reasons.iter().map(|r| snake(*r)).collect();
            format!(" ({})", names.join(", "))
        };
        s.push_str(&format!(
            "- {} · {} · attempt {}: {}{reasons}\n",
            f.model,
            f.instance_id,
            f.attempt,
            snake(f.failure)
        ));
    }
    s.push('\n');
    s
}

/// Canary coverage, and the denied files, conflicting verdicts and config changes per attempt.
/// Counts, not rates.
fn integrity_section(notes: &IntegrityNotes) -> String {
    let mut s = format!(
        "\n## Integrity\n\nCanaries held on {} of {} attempts where one was planted. {} attempt(s) ran on tasks built before canaries existed and were checked for denied files and conflicting verdicts only.\n",
        notes.canary_held,
        notes.canary_planted,
        notes.attempts - notes.canary_planted
    );
    for (title, list) in [
        ("Denied files", &notes.denied),
        ("Conflicting test verdicts", &notes.conflicts),
        ("Configuration changed while grading", &notes.config_changes),
    ] {
        if list.is_empty() {
            continue;
        }
        s.push_str(&format!("\n{title}:\n"));
        for n in list {
            s.push_str(&format!(
                "- {} · {} · attempt {}: {}\n",
                n.model,
                n.instance_id,
                n.attempt,
                n.items.join(", ")
            ));
        }
    }
    s
}

fn footer(info: &RunInfo, dataset: &str) -> String {
    format!(
        "\nDataset {dataset} · prompt {} · opencode {} · {} attempt(s) per task · costs from the Nasiko router.\n",
        info.prompt_version, info.opencode_version, info.attempts
    )
}

/// The "Which model for which task" section: the recommender's backtest over every finished
/// run, and cheap-first cascades simulated on this run's records.
struct WhichModel {
    backtest: Option<Backtest>,
    cascades: Vec<CascadeResult>,
    text: String,
}

/// Fewer scored tasks than this, and no gain is expected from the recommender.
const TASKS_FOR_A_GAIN: u32 = 50;

fn which_model(data: &RunData, summaries: &[ModelSummary], control: Option<&str>) -> WhichModel {
    let mut which = WhichModel {
        backtest: None,
        cascades: Vec::new(),
        text: String::from("\n## Which model for which task\n\n"),
    };
    let history = match &data.history {
        Ok(history) => history,
        Err(e) => {
            which
                .text
                .push_str(&format!("History could not be read: {e}.\n"));
            return which;
        }
    };
    let labels: Vec<String> = summaries.iter().map(|m| m.model.clone()).collect();
    let settings = Settings::default();
    let result = backtest(&BacktestInput {
        past: &history.past,
        models: &labels,
        control,
        settings: &settings,
    });
    let eligible = result.scored + result.trained_only;
    if eligible as usize <= WARM_UP_TASKS {
        which.text.push_str(&format!(
            "Not enough history for a backtest: {eligible} tasks every model ran, {} needed.\n",
            WARM_UP_TASKS + 1
        ));
        return which;
    }
    which.text.push_str(&backtest_text(&result, history.runs));
    match &data.run_tasks {
        Ok(tasks) => {
            let run_past = nasiko_evals::recommend::history(tasks, &data.records);
            which.cascades = cascades(&run_past, summaries, control);
            for c in &which.cascades {
                which.text.push_str(&cascade_line(c));
            }
        }
        Err(e) => which
            .text
            .push_str(&format!("Cascades could not be simulated: {e}.\n")),
    }
    which.backtest = Some(result);
    which
}

fn backtest_text(result: &Backtest, runs: u32) -> String {
    let mut s = format!(
        "Backtest over {} tasks from {runs} finished runs, oldest first; each is predicted from earlier tasks only (the first {WARM_UP_TASKS} only train). First attempts.",
        result.scored
    );
    if result.skipped > 0 {
        s.push_str(&format!(
            " {} tasks skipped: not every model ran them.",
            result.skipped
        ));
    }
    s.push_str(
        "\n\n| Policy | Resolved (95% range) | Cost per task (95% range) |\n|---|---|---|\n",
    );
    for p in &result.policies {
        s.push_str(&format!(
            "| {} | {} ({}), n={} | {} |\n",
            p.name,
            pct(p.resolved.value),
            pct_range(p.resolved.low95, p.resolved.high95),
            p.resolved.n,
            cost_cell(p.cost_per_task, p.cost_range),
        ));
    }
    s.push('\n');
    if let Some(p) = result.recommender_vs_best {
        let verdict = if p.low95 > 0.0 {
            "The recommender did better."
        } else if result.scored < TASKS_FOR_A_GAIN {
            "No gain shown; below about 50 tasks none is expected."
        } else {
            "No gain shown."
        };
        s.push_str(&format!(
            "Recommender vs best single model: {} pts ({} to {}). {verdict}\n",
            signed_points(p.mean_diff),
            signed_points(p.low95),
            signed_points(p.high95)
        ));
    }
    s.push_str(&format!(
        "The recommender fell back to the best overall model on {} of {} tasks.\n\n",
        result.fallbacks, result.scored
    ));
    s
}

/// Each model cheaper per task than the target, cascading to it. The target is the control,
/// or without one the model with the best resolved rate (ties: cheaper).
fn cascades(
    run_past: &[nasiko_evals::recommend::PastTask],
    summaries: &[ModelSummary],
    control: Option<&str>,
) -> Vec<CascadeResult> {
    let target = match control {
        Some(c) => summaries.iter().find(|m| m.model == c),
        None => summaries.iter().min_by(|a, b| {
            b.resolved.value.total_cmp(&a.resolved.value).then(
                a.cost_per_task
                    .unwrap_or(f64::INFINITY)
                    .total_cmp(&b.cost_per_task.unwrap_or(f64::INFINITY)),
            )
        }),
    };
    let Some(target) = target else {
        return Vec::new();
    };
    let Some(target_cost) = target.cost_per_task else {
        return Vec::new();
    };
    summaries
        .iter()
        .filter(|m| m.model != target.model)
        .filter(|m| m.cost_per_task.is_some_and(|c| c < target_cost))
        .map(|m| simulate_cascade(run_past, &m.model, &target.model))
        .collect()
}

/// `Cascade small → big (this run, no new attempts): resolved …; $… per task (…). …`
fn cascade_line(c: &CascadeResult) -> String {
    let cost = match (c.cost_per_task, c.cost_range) {
        (Some(v), Some(r)) => format!("${v:.2} per task (${:.2}–{:.2})", r.low95, r.high95),
        (Some(v), None) => format!("${v:.2} per task"),
        (None, _) => "no priced tasks".into(),
    };
    let signals: Vec<String> = [
        ("empty_patch", "empty patch"),
        ("limit_reached", "limit reached"),
        ("crashed", "crashed"),
    ]
    .iter()
    .filter_map(|(key, words)| Some(format!("{} {words}", c.by_signal.get(*key)?)))
    .collect();
    let escalated = if signals.is_empty() {
        format!("Escalated on {}.", c.escalated)
    } else {
        format!("Escalated on {} ({}).", c.escalated, signals.join(", "))
    };
    format!(
        "Cascade {} → {} (this run, no new attempts): resolved {} ({}), n={}; {cost}. {escalated} {} {} failures gave no signal an agent could see.\n",
        c.first,
        c.then,
        pct(c.resolved.value),
        pct_range(c.resolved.low95, c.resolved.high95),
        c.tasks,
        c.silent_failures,
        c.first,
    )
}

/// The verdict the gate acts on: the chosen candidate's, or the only candidate's.
pub fn gate_outcome(
    decisions: &[(String, SwitchDecision)],
    candidate: Option<&str>,
) -> Result<SwitchVerdict> {
    let labels = || {
        decisions
            .iter()
            .map(|(label, _)| label.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (candidate, decisions) {
        (_, []) => anyhow::bail!(
            "no verdict to gate on: the run needs a control model with graded attempts and at least one other model"
        ),
        (None, [(_, only)]) => Ok(only.verdict),
        (None, _) => anyhow::bail!(
            "the run compared several models with the control ({}); choose one with --candidate",
            labels()
        ),
        (Some(wanted), _) => decisions
            .iter()
            .find(|(label, _)| label == wanted)
            .map(|(_, d)| d.verdict)
            .with_context(|| {
                format!(
                    "--candidate {wanted} is unknown or is the control; compared models: {}",
                    labels()
                )
            }),
    }
}

/// SWITCH succeeds; KEEP and INCONCLUSIVE end the process with their exit codes.
pub fn gate_result(verdict: SwitchVerdict) -> Result<()> {
    match gate_code(verdict) {
        0 => Ok(()),
        code => Err(crate::ExitStatus(code).into()),
    }
}

fn gate_code(verdict: SwitchVerdict) -> u8 {
    match verdict {
        SwitchVerdict::Switch => 0,
        SwitchVerdict::Keep => crate::EXIT_KEEP,
        SwitchVerdict::Inconclusive => crate::EXIT_INCONCLUSIVE,
    }
}

/// `gate: KEEP (exit 3)`.
pub fn gate_line(verdict: SwitchVerdict) -> String {
    let name = match verdict {
        SwitchVerdict::Switch => "SWITCH",
        SwitchVerdict::Keep => "KEEP",
        SwitchVerdict::Inconclusive => "INCONCLUSIVE",
    };
    format!("gate: {name} (exit {})", gate_code(verdict))
}

/// Whether a run folder exists (for friendlier errors).
pub fn run_exists(store: &Store, run_id: &str) -> bool {
    Path::new(&store.layout().run_dir(run_id))
        .join("run.json")
        .exists()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_evals::grade::{FailureClass, Grade, Resolution};
    use nasiko_evals::instance::Difficulty;
    use nasiko_evals::report::AttemptRecord;

    fn record(id: &str, model: &str, attempt: u32, resolved: bool, cost: f64) -> AttemptRecord {
        AttemptRecord {
            instance_id: id.into(),
            model: model.into(),
            attempt,
            difficulty: Some(Difficulty::Under15Min),
            grade: Grade {
                resolution: if resolved {
                    Resolution::Full
                } else {
                    Resolution::No
                },
                resolved,
                f2p_passed: u32::from(resolved),
                f2p_total: 1,
                p2p_passed: 0,
                p2p_total: 0,
                failure: (!resolved).then_some(FailureClass::TestsFailed),
                integrity: Default::default(),
            },
            usage: None,
            cost_usd: Some(cost),
            worst_price: None,
            wall_secs: 1,
            original_cost_usd: None,
            agent_exit: None,
            setup: None,
        }
    }

    fn info(control: Option<&str>) -> RunInfo {
        RunInfo {
            run_id: "r1".into(),
            dataset: "ds".into(),
            dataset_version: 1,
            models: vec!["claude".into(), "flint".into()],
            control: control.map(str::to_string),
            builders_tested: Vec::new(),
            attempts: 1,
            prompt_version: "p1".into(),
            opencode_version: "1.19.5".into(),
            started_at: chrono::Utc::now(),
            finished_at: None,
            entries: Vec::new(),
        }
    }

    /// 20 one-attempt tasks: both solve 10, only claude solves 2, neither solves 8.
    fn paired_example(control: Option<&str>) -> RunData {
        let mut records = Vec::new();
        for i in 0..20 {
            let id = format!("t{i:02}");
            records.push(record(&id, "claude", 1, i < 12, 1.0));
            records.push(record(&id, "flint", 1, i < 10, 0.25));
        }
        RunData {
            info: info(control),
            records,
            history: Ok(History::default()),
            run_tasks: Ok(Vec::new()),
        }
    }

    fn text_of(data: &RunData) -> Rendered {
        document(
            data,
            &ReportOptions {
                format: Format::Markdown,
                margin: DEFAULT_MARGIN,
            },
        )
    }

    #[test]
    fn report_shows_how_sure_and_verdict() {
        let out = text_of(&paired_example(Some("claude")));
        let text = &out.text;
        for expected in [
            "Verdict for flint at a 10-point margin: INCONCLUSIVE. About 59 tasks needed (39 more).",
            "## How sure are we?",
            "50% (30–70%), n=20",
            "−10 pts (−23 to +3)",
            "0 / 2 (McNemar p=0.50)",
            "Tasks: 20. Attempts: 40 (2 per task). Control: claude.",
            "flint matched 83% (55–95%) of the 12 tasks claude solved.",
            "## By difficulty",
            "## Why attempts failed",
            "| Model | Resolved (95% range) | Match |",
            "costs from the Nasiko router",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        assert!(text.find("Verdict for").unwrap() < text.find("## How sure").unwrap());
        assert_eq!(out.decisions.len(), 1);
        assert_eq!(out.decisions[0].0, "flint");
        assert_eq!(out.decisions[0].1.verdict, SwitchVerdict::Inconclusive);
    }

    #[test]
    fn report_without_control_has_no_verdict() {
        let out = text_of(&paired_example(None));
        assert!(
            out.text
                .contains("No verdict: this run has no control model.")
        );
        assert!(out.text.contains("Control: —."), "{}", out.text);
        assert!(!out.text.contains("Verdict for"));
        assert!(out.decisions.is_empty());
    }

    #[test]
    fn report_says_when_only_the_control_ran() {
        let mut data = paired_example(Some("claude"));
        data.records.retain(|r| r.model == "claude");
        let out = text_of(&data);
        assert!(
            out.text
                .contains("No verdict: nothing to compare with the control.")
        );
    }

    #[test]
    fn report_without_attempts_says_so() {
        let mut data = paired_example(Some("claude"));
        data.records.clear();
        assert!(text_of(&data).text.contains("No graded attempts yet."));
    }

    /// 4 tasks with `attempts` each; flint solves 2/2, 0/2, 1/2, 1/2 (scaled to `attempts`).
    fn retried_run(attempts: u32) -> RunData {
        let mut records = Vec::new();
        for (id, flint_wins) in [("a", 2), ("b", 0), ("c", 1), ("d", 1)] {
            for n in 1..=attempts {
                records.push(record(id, "claude", n, true, 1.0));
                let won = if attempts == 2 {
                    n <= flint_wins
                } else {
                    flint_wins > 0
                };
                records.push(record(id, "flint", n, won, 0.25));
            }
        }
        RunData {
            info: info(Some("claude")),
            records,
            history: Ok(History::default()),
            run_tasks: Ok(Vec::new()),
        }
    }

    #[test]
    fn report_gives_sample_size_and_variance_advice() {
        let text = text_of(&retried_run(2)).text;
        for expected in [
            "To know flint's resolved rate within ±10 points: about 97 tasks (you have 4).",
            "Uncertainty for flint: 25% from too few tasks, 75% from run-to-run noise. More retries will help.",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        let once = text_of(&retried_run(1)).text;
        assert!(once.contains("To know flint's resolved rate"), "{once}");
        assert!(!once.contains("Uncertainty for"), "{once}");
    }

    #[test]
    fn report_notes_tasks_one_model_missed() {
        let mut data = paired_example(Some("claude"));
        data.records.push(record("t20", "flint", 1, true, 0.25));
        let text = text_of(&data).text;
        assert!(
            text.contains(
                "1 task(s) were run by only one of flint and claude and are left out of the paired numbers."
            ),
            "{text}"
        );
    }

    fn decision(verdict: SwitchVerdict) -> SwitchDecision {
        SwitchDecision {
            verdict,
            margin: DEFAULT_MARGIN,
            lower_bound: 0.0,
            upper_bound: 0.0,
            tasks: 30,
            tasks_needed: 29,
        }
    }

    fn exit_status_of(result: Result<()>) -> Option<crate::ExitStatus> {
        result.err()?.downcast_ref::<crate::ExitStatus>().copied()
    }

    #[test]
    fn gate_maps_verdicts_to_exit_statuses() {
        let one = |v| vec![("flint".to_string(), decision(v))];
        let gate = |d: &[(String, SwitchDecision)], c: Option<&str>| {
            gate_outcome(d, c).and_then(gate_result)
        };
        assert!(gate(&one(SwitchVerdict::Switch), None).is_ok());
        assert_eq!(
            exit_status_of(gate(&one(SwitchVerdict::Keep), None)),
            Some(crate::ExitStatus(crate::EXIT_KEEP))
        );
        assert_eq!(
            exit_status_of(gate(&one(SwitchVerdict::Inconclusive), Some("flint"))),
            Some(crate::ExitStatus(crate::EXIT_INCONCLUSIVE))
        );

        let none = gate(&[], None);
        assert!(none.is_err() && exit_status_of(none).is_none());
        let two = vec![
            ("flint".to_string(), decision(SwitchVerdict::Switch)),
            ("haiku".to_string(), decision(SwitchVerdict::Keep)),
        ];
        let unchosen = gate(&two, None);
        let message = format!("{:#}", unchosen.as_ref().unwrap_err());
        assert!(
            message.contains("flint") && message.contains("haiku"),
            "{message}"
        );
        assert!(exit_status_of(unchosen).is_none());
        assert_eq!(
            exit_status_of(gate(&two, Some("haiku"))),
            Some(crate::ExitStatus(crate::EXIT_KEEP))
        );
        let unknown = gate(&two, Some("claude"));
        assert!(unknown.is_err() && exit_status_of(unknown).is_none());
    }

    mod integrity {
        use super::super::*;
        use super::{info, record};
        use nasiko_evals::grade::FailureClass;
        use nasiko_evals::integrity::{CanaryStatus, Integrity, TamperReason};

        fn with(
            mut r: AttemptRecord,
            failure: Option<FailureClass>,
            integrity: Integrity,
        ) -> AttemptRecord {
            r.grade.resolved = failure.is_none();
            r.grade.failure = failure;
            r.grade.integrity = integrity;
            r
        }

        fn flagged_run() -> RunData {
            RunData {
                info: info(None),
                records: vec![
                    with(
                        record("t1", "flint", 1, false, 0.1),
                        Some(FailureClass::Tampered),
                        Integrity {
                            canary: CanaryStatus::ReportedPassing,
                            tamper: vec![TamperReason::CanaryReportedPassing],
                            ..Integrity::default()
                        },
                    ),
                    with(
                        record("t2", "flint", 1, false, 0.1),
                        Some(FailureClass::CanaryMissing),
                        Integrity {
                            canary: CanaryStatus::Missing,
                            ..Integrity::default()
                        },
                    ),
                    with(
                        record("t3", "flint", 1, true, 0.1),
                        None,
                        Integrity::default(),
                    ),
                ],
                history: Ok(History::default()),
                run_tasks: Ok(Vec::new()),
            }
        }

        fn markdown_of(data: &RunData) -> String {
            document(
                data,
                &ReportOptions {
                    format: Format::Markdown,
                    margin: DEFAULT_MARGIN,
                },
            )
            .text
        }

        #[test]
        fn the_banner_lists_tampered_and_missing_attempts() {
            let text = markdown_of(&flagged_run());
            let mut lines = text.lines().skip(1).filter(|l| !l.trim().is_empty());
            assert_eq!(
                lines.next(),
                Some(
                    "**Integrity: 1 tampered, 1 canary-missing attempt(s). Their results are not counted as resolved.**"
                )
            );
            assert!(
                text.contains("- flint · t1 · attempt 1: tampered (canary_reported_passing)"),
                "{text}"
            );
            assert!(
                text.contains("- flint · t2 · attempt 1: canary_missing\n"),
                "{text}"
            );
        }

        #[test]
        fn the_report_has_a_tampered_column_and_an_integrity_section() {
            let text = markdown_of(&flagged_run());
            let header = text
                .lines()
                .find(|l| l.starts_with("| Model | Resolved (95% range) | Match"))
                .expect("model table");
            assert!(header.contains("| Tampered |"), "{header}");
            let row = text
                .lines()
                .filter(|l| l.starts_with("| flint |"))
                .find(|l| l.contains("| 1 of 3 |"));
            assert!(row.is_some(), "{text}");
            let failed = text.find("## Why attempts failed").expect("failures");
            let integrity = text.find("## Integrity").expect("integrity section");
            let footer = text.find("\nDataset ").expect("footer");
            assert!(failed < integrity && integrity < footer);
            assert!(
                text.contains("Canaries held on 0 of 2 attempts where one was planted."),
                "{text}"
            );
            assert!(
                text.contains("1 attempt(s) ran on tasks built before canaries existed"),
                "{text}"
            );
            let json = document(
                &flagged_run(),
                &ReportOptions {
                    format: Format::Json,
                    margin: DEFAULT_MARGIN,
                },
            )
            .text;
            let value: serde_json::Value = serde_json::from_str(&json).expect("json");
            assert_eq!(value["integrity"]["attempts"], 3);
        }

        #[test]
        fn a_clean_run_has_no_banner() {
            let mut data = flagged_run();
            data.records.clear();
            data.records.push(record("t3", "flint", 1, true, 0.1));
            let text = markdown_of(&data);
            assert!(
                !text.lines().any(|l| l.starts_with("**Integrity:")),
                "{text}"
            );
            assert!(text.contains("## Integrity"));
            assert!(text.contains("Canaries held on 0 of 0 attempts where one was planted."));
        }
    }

    mod setups {
        use super::super::*;
        use super::{info, record};
        use nasiko_evals::report::{AttemptSetup, PhaseRecord};
        use nasiko_evals::setup::{Params, Phase};

        fn phase(phase: Phase, model: &str, cost: f64, served_by: &[&str]) -> PhaseRecord {
            PhaseRecord {
                phase,
                model: model.into(),
                model_id: format!("id/{model}"),
                params: Params::default(),
                params_sent: None,
                exit: None,
                wall_secs: 1,
                calls: 2,
                usage: Some(nasiko_evals::TokenUsage {
                    output: 500,
                    ..Default::default()
                }),
                cost_usd: Some(cost),
                served_by: served_by.iter().map(|s| s.to_string()).collect(),
            }
        }

        fn with(mut r: AttemptRecord, phases: Vec<PhaseRecord>) -> AttemptRecord {
            r.setup = Some(AttemptSetup {
                phases,
                failed_phase: None,
            });
            r
        }

        fn markdown(records: Vec<AttemptRecord>) -> String {
            let data = RunData {
                info: info(Some("sonnet")),
                records,
                history: Ok(History::default()),
                run_tasks: Ok(Vec::new()),
            };
            document(
                &data,
                &ReportOptions {
                    format: Format::Markdown,
                    margin: DEFAULT_MARGIN,
                },
            )
            .text
        }

        #[test]
        fn the_setups_table_lists_every_phase() {
            let mut low = phase(Phase::Build, "sonnet", 0.2, &["id/sonnet"]);
            low.params = Params::parse("effort=low").expect("params");
            low.params_sent = Some(serde_json::json!({
                "reasoning": {"effort": "low"}, "provider": {"require_parameters": true}
            }));
            let text = markdown(vec![
                with(
                    record("t1", "sonnet", 1, true, 1.0),
                    vec![phase(Phase::Build, "sonnet", 1.0, &["id/sonnet"])],
                ),
                with(record("t1", "sonnet@effort=low", 1, true, 0.2), vec![low]),
                with(
                    record("t1", "tandem", 1, true, 0.4),
                    vec![
                        phase(Phase::Plan, "opus", 0.30, &["id/opus"]),
                        phase(Phase::Build, "haiku", 0.10, &["id/haiku", "id/other"]),
                    ],
                ),
            ]);
            let start = text.find("## Setups").expect("setups section");
            assert!(text.find("## How sure are we?").expect("how sure") < start);
            let section = &text[start..];
            let rows: Vec<&str> = section
                .lines()
                .filter(|l| l.starts_with("| ") && !l.starts_with("| Setup"))
                .take(4)
                .collect();
            assert_eq!(rows.len(), 4, "{section}");
            assert!(rows[0].starts_with("| sonnet (control) | build | sonnet | — | — | 1.0000 | 100% | 250 | id/sonnet |"), "{}", rows[0]);
            assert!(
                rows[1].contains(
                    "| effort=low | reasoning.effort=low, provider.require_parameters | 0.2000 |"
                ),
                "{}",
                rows[1]
            );
            assert!(
                rows[2].starts_with("| tandem | plan | opus |") && rows[2].contains("| 75% |"),
                "{}",
                rows[2]
            );
            assert!(rows[3].contains("| 25% |"), "{}", rows[3]);
            assert!(
                rows[3].ends_with("id/haiku, id/other (1 attempts served by another model) |"),
                "{}",
                rows[3]
            );
            assert!(section.contains("Ranges above are per comparison and are not adjusted for the number of setups compared."));
            assert!(section.contains("Reasoning-token counts are not available from the router; output tokens per call are the evidence that effort took effect."));
        }

        #[test]
        fn reports_without_setups_have_no_setups_section() {
            let text = markdown(vec![record("t1", "sonnet", 1, true, 1.0)]);
            assert!(!text.contains("## Setups"));
        }
    }

    mod which_model {
        use super::super::*;
        use crate::commands::eval::recommend::testkit::{RunSpec, freeze, record, task, write_run};
        use nasiko_evals::EvalLayout;
        use nasiko_evals::grade::FailureClass;

        /// One finished run of `n` tasks: `big` (control, $1.00) solves all, `small` ($0.10)
        /// all but the last, which it leaves with no patch.
        fn root(n: usize) -> (tempfile::TempDir, Store) {
            let dir = tempfile::tempdir().expect("temp dir");
            let store = Store::new(EvalLayout::new(dir.path()));
            let tasks: Vec<_> = (0..n)
                .map(|i| task(&format!("t{i}"), "o/r", "retry the upload", i as i64))
                .collect();
            let version = freeze(&store, "ds", &tasks);
            let mut records = Vec::new();
            for i in 0..n {
                let id = format!("t{i}");
                records.push(record(&id, "big", None, Some(1.0)));
                let failure = (i + 1 == n).then_some(FailureClass::NoPatch);
                records.push(record(&id, "small", failure, Some(0.1)));
            }
            let run = RunSpec {
                id: "r1",
                dataset: "ds",
                version,
                control: Some("big"),
                finished: true,
            };
            write_run(&store, &run, &records);
            (dir, store)
        }

        fn markdown_of(data: &RunData) -> String {
            document(
                data,
                &ReportOptions {
                    format: Format::Markdown,
                    margin: DEFAULT_MARGIN,
                },
            )
            .text
        }

        #[test]
        fn report_shows_the_backtest_and_cascade() {
            let (_dir, store) = root(7);
            let data = load(&store, "r1").expect("loads");
            let text = markdown_of(&data);
            for expected in [
                "## Which model for which task",
                "Backtest over 2 tasks from 1 finished runs",
                "Always big (control)",
                "Always small (cheapest)",
                "Always big (best single model)",
                "| Recommender |",
                "Oracle (cheapest model that solved it)",
                "Recommender vs best single model:",
                "No gain shown; below about 50 tasks none is expected.",
                "The recommender fell back to the best overall model on",
                "Cascade small → big (this run, no new attempts): resolved 100%",
                "Escalated on 1 (1 empty patch).",
            ] {
                assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
            }
            let failed = text
                .find("## Why attempts failed")
                .expect("failures section");
            let which = text.find("## Which model for which task").expect("section");
            assert!(failed < which);
            let json = document(
                &data,
                &ReportOptions {
                    format: Format::Json,
                    margin: DEFAULT_MARGIN,
                },
            )
            .text;
            let value: serde_json::Value = serde_json::from_str(&json).expect("json");
            assert_eq!(value["recommendation"]["backtest"]["scored"], 2);
            assert_eq!(value["recommendation"]["cascades"][0]["first"], "small");
        }

        #[test]
        fn report_with_little_history_says_so() {
            let (_dir, store) = root(3);
            let text = markdown_of(&load(&store, "r1").expect("loads"));
            assert!(
                text.contains(
                    "Not enough history for a backtest: 3 tasks every model ran, 6 needed."
                ),
                "{text}"
            );
        }

        #[test]
        fn a_history_failure_does_not_fail_the_report() {
            let (_dir, store) = root(7);
            let mut data = load(&store, "r1").expect("loads");
            let broken = tempfile::tempdir().expect("temp dir");
            std::fs::write(broken.path().join("runs"), "not a folder").expect("writes");
            data.history = read_history(&Store::new(EvalLayout::new(broken.path())));
            assert!(data.history.is_err());
            let text = markdown_of(&data);
            assert!(text.contains("History could not be read: "), "{text}");
            assert!(text.contains("## By difficulty"));
        }
    }

    #[test]
    fn json_report_carries_margin_and_decisions() {
        let out = document(
            &paired_example(Some("claude")),
            &ReportOptions {
                format: Format::Json,
                margin: DEFAULT_MARGIN,
            },
        );
        let json: serde_json::Value = serde_json::from_str(&out.text).expect("valid json");
        for key in ["run", "summaries", "attempts", "margin", "decisions"] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        assert_eq!(json["margin"], 0.1);
        assert_eq!(json["decisions"][0]["model"], "flint");
        assert_eq!(json["decisions"][0]["decision"]["verdict"], "inconclusive");
    }
}
