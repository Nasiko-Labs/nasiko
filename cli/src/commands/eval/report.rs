//! `nasiko eval local report <run>`: the verdict, how sure we are, the headline sentences and
//! the tables, as text, JSON or Markdown. `load` reads the files; `document` is pure.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use nasiko_evals::report::{self, AttemptRecord, ModelSummary};
use nasiko_evals::stats::{self, Interval, SwitchDecision, SwitchVerdict};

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

/// Everything a report is built from, read once from the run folder.
pub struct RunData {
    pub info: RunInfo,
    pub records: Vec<AttemptRecord>,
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
    Ok(RunData { info, records })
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
    let text = match options.format {
        Format::Json => json(data, &summaries, &decisions, options.margin),
        Format::Text | Format::Markdown => {
            markdown(data, &summaries, &decisions, control, options.margin)
        }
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

fn json(
    data: &RunData,
    summaries: &[ModelSummary],
    decisions: &[(String, SwitchDecision)],
    margin: f64,
) -> String {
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
    });
    format!("{value:#}")
}

fn markdown(
    data: &RunData,
    summaries: &[ModelSummary],
    decisions: &[(String, SwitchDecision)],
    control: Option<&str>,
    margin: f64,
) -> String {
    let info = &data.info;
    let mut s = format!("# Replay eval {}\n\n", info.run_id);
    if data.records.is_empty() {
        s.push_str("No graded attempts yet.\n");
        return s;
    }
    let dataset = format!("{}@{}", info.dataset, info.dataset_version);
    s.push_str(&verdict_lines(summaries, decisions, control, margin));
    s.push_str(&headlines(summaries, control, &dataset));
    s.push_str(&how_sure(data, summaries, control));
    s.push_str(&results_table(info, summaries));
    s.push_str(&by_difficulty(summaries));
    s.push_str(&failures(summaries));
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
        "| Model | Resolved (95% range) | Match | Cost (US$) | Per resolved | Saving vs control | Saving vs original | Unpriced |\n",
    );
    s.push_str("|---|---|---|---|---|---|---|---|\n");
    for m in summaries {
        let opt = |v: Option<f64>, f: fn(f64) -> String| v.map(f).unwrap_or_else(dash);
        s.push_str(&format!(
            "| {}{} | {} ({}–{}), n={} | {} | {:.4} | {} | {} | {} | {} |\n",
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

fn footer(info: &RunInfo, dataset: &str) -> String {
    format!(
        "\nDataset {dataset} · prompt {} · opencode {} · {} attempt(s) per task · costs from the Nasiko router.\n",
        info.prompt_version, info.opencode_version, info.attempts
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
            },
            usage: None,
            cost_usd: Some(cost),
            worst_price: None,
            wall_secs: 1,
            original_cost_usd: None,
            agent_exit: None,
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
