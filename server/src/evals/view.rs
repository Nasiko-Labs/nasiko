//! An eval as the Evals section shows it (`ui/shared/features/src/evals/types.ts`): a dataset
//! and its runs, mapped from the tables with no I/O, so the mapping is tested on its own.
//!
//! - The build is one row per task (several for a long session), and one per session that gave
//!   none, each at one of five stages: find the commit, write the request, build the code,
//!   check the tests, check fairness.
//! - Why a task or session can't be used is a short reason code the page words.
//! - A run's cells line up with its models, the baseline (the model the sessions used) first.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use nasiko_evals::instance::Difficulty;
use nasiko_evals::{TaskInstance, TaskStatus};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use super::store::{AttemptRow, Dataset, RunModel, RunRow, TaskRow};

/// How long each kind of step usually takes this person, in seconds.
#[derive(Debug, Clone, Copy)]
pub struct StepTimes {
    pub harvest: f64,
    pub rewrite: f64,
    pub build: f64,
    pub screen: f64,
}

impl Default for StepTimes {
    /// Before any of the person's own steps finished: a build and its gate take the longest.
    fn default() -> Self {
        Self {
            harvest: 60.0,
            rewrite: 60.0,
            build: 1200.0,
            screen: 60.0,
        }
    }
}

/// Everything one eval's page is made from.
pub struct EvalInput<'a> {
    pub dataset: &'a Dataset,
    pub tasks: &'a [TaskRow],
    /// Tasks with a step running now (the rest of the unfinished ones wait their turn).
    pub running: &'a BTreeSet<Uuid>,
    /// `chat_sessions.title` per session id.
    pub session_titles: &'a BTreeMap<String, String>,
    /// Newest first, each with its attempts.
    pub runs: &'a [(RunRow, Vec<AttemptRow>)],
    /// The original session's cost of each task, when priced.
    pub original_costs: &'a BTreeMap<Uuid, f64>,
    /// The names of the models that rewrote or screened the tasks.
    pub builders: Vec<String>,
    pub times: StepTimes,
    /// Eval steps this server runs at once.
    pub concurrency: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EvalSummary {
    pub id: Uuid,
    pub name: String,
    pub was: Option<String>,
    pub repo: String,
    pub team: Option<String>,
    pub created_at: DateTime<Utc>,
    /// `building`, `ready` (tasks to run) or `done` (it has a run).
    pub status: &'static str,
    pub kind: &'static str,
    pub tasks: usize,
    pub sessions: usize,
    pub build: Option<BuildProgress>,
    /// The latest run's totals, baseline first; empty until a run.
    pub models: Vec<ModelResult>,
    pub original_cost: Option<f64>,
    pub teams: Vec<String>,
    pub repos: usize,
    pub projection: Option<f64>,
    /// Why the build stopped, when it failed as a whole.
    pub error: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BuildProgress {
    pub done: usize,
    pub total: usize,
    pub minutes_left: u32,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct EvalDetail {
    #[serde(flatten)]
    pub summary: EvalSummary,
    pub email_me: bool,
    pub funnel: Funnel,
    pub build_rows: Vec<BuildRow>,
    pub tasks_list: Vec<TaskItem>,
    pub runs: Vec<RunResult>,
    pub builders: Vec<String>,
    #[schema(value_type = Option<Object>)]
    pub by_team: Option<Value>,
    #[schema(value_type = Option<Object>)]
    pub connections: Option<Value>,
    /// Whose eval it is, when an admin is looking at someone else's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// The viewer may read the eval but not change or run it: it is someone else's.
    pub read_only: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Funnel {
    pub sessions: usize,
    /// Sessions that gave at least one task.
    pub became: usize,
    /// Tasks ready to run.
    pub ready: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct BuildRow {
    pub session_id: String,
    pub session_title: String,
    /// The task this row builds; `None` for a session that gave no task.
    pub task_id: Option<Uuid>,
    /// Stages done, 0-5; for `cant_use`, the stage that failed.
    pub stage: u8,
    /// `queued`, `building`, `ready` or `cant_use`.
    pub state: &'static str,
    pub task_title: Option<String>,
    pub reason: Option<&'static str>,
    pub minutes_left: Option<u32>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TaskItem {
    pub id: Uuid,
    pub title: String,
    pub title_from_session: bool,
    pub session_id: String,
    pub session_title: String,
    /// `under_15`, `15_60` or `over_60`; `None` before the task was judged.
    pub difficulty: Option<&'static str>,
    pub request: String,
    pub new_tests: usize,
    pub keep_tests: usize,
    pub usable: bool,
    pub reason: Option<&'static str>,
    /// What the original session that did this work cost, when priced: what every model is
    /// compared with (the sessions' own model is never re-run).
    pub original_cost: Option<f64>,
}

#[derive(Debug, Clone, Serialize, utoipa::ToSchema)]
pub struct ModelResult {
    pub name: String,
    pub provider: String,
    pub baseline: bool,
    pub solved: usize,
    /// Of the tasks the baseline solved, how many this model also solved; `None` for the
    /// baseline, and the model's own count when the run has no baseline.
    pub matched: Option<usize>,
    pub cost: f64,
    pub builder: bool,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RunResult {
    pub id: Uuid,
    pub at: DateTime<Utc>,
    pub tasks: usize,
    pub attempts: i32,
    pub models: Vec<ModelResult>,
    pub original_cost: f64,
    pub rows: Vec<RunRowView>,
    pub by_difficulty: Vec<DifficultyBand>,
    /// `running`, `done`, `failed` or `cancelled`.
    pub status: &'static str,
    pub progress: Progress,
    /// Per model with 95% ranges (`ModelSummary`), once the run is done.
    #[schema(value_type = Option<Object>)]
    pub report: Option<Value>,
    pub error: Option<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Progress {
    pub done: usize,
    pub total: usize,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct RunRowView {
    pub task_id: Uuid,
    pub title: String,
    pub difficulty: &'static str,
    pub original: OriginalCell,
    /// One per model, in the run's model order.
    pub cells: Vec<Cell>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct OriginalCell {
    pub cost: f64,
    pub minutes: f64,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct Cell {
    pub model: String,
    /// The first attempt resolved the task (SWE-bench's rule).
    pub solved: bool,
    /// Every attempt's router cost.
    pub cost: f64,
    pub minutes: f64,
    /// Why the first attempt did not solve it (`no_patch`, `regression`, ...).
    pub outcome: Option<String>,
    /// Existing tests a regression broke.
    pub broke: Option<u32>,
    /// `pending`, `running` or `done` (also for an attempt that failed or was cancelled).
    pub status: &'static str,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DifficultyBand {
    pub difficulty: &'static str,
    pub tasks: usize,
    /// Tasks solved per model name.
    pub solved: BTreeMap<String, usize>,
}

/// The page's difficulty band for a task's estimated effort.
pub fn band(difficulty: Difficulty) -> &'static str {
    match difficulty {
        Difficulty::Under15Min => "under_15",
        Difficulty::Min15To1H => "15_60",
        Difficulty::H1To4 | Difficulty::Over4H => "over_60",
    }
}

/// Why a session gave no task, from its harvest outcome; and whether trying again may help.
pub fn session_reason(outcome: &str) -> &'static str {
    match outcome {
        "no_tests" => "no_tests",
        "no_edits_in_repo" | "no_edits" | "no_typed_message" | "no_chat_history" => "no_code",
        "no_match" | "ambiguous" | "not_found" | "no_repo" | "not_github" => "no_commit",
        "too_large" => "unsupported",
        // GitHub could not be read or the step failed: usually temporary.
        _ => "fetch_failed",
    }
}

/// Why a task can't be used, from its reject reason (`gate: NoFailToPass`, `screen: ...`).
pub fn task_reason(reject_reason: &str) -> &'static str {
    let (kind, detail) = reject_reason
        .split_once(':')
        .map(|(k, d)| (k.trim(), d.trim()))
        .unwrap_or((reject_reason, ""));
    match kind {
        "gate" => match detail {
            "GoldDoesNotBuild" | "BaseDoesNotBuild" => "gold_does_not_build",
            "NoFailToPass" => "tests_already_pass",
            "AllFlaky" => "flaky_tests",
            _ => "gold_does_not_build",
        },
        "screen" if detail.starts_with("clarity") => "unclear_request",
        "screen" => "unfair_tests",
        "p1" => "unclear_request",
        "error" => "fetch_failed",
        _ => "unsupported",
    }
}

/// The stage a task's reject reason failed at (0 find the commit … 4 check fairness).
fn failed_stage(reject_reason: &str) -> u8 {
    match task_reason(reject_reason) {
        "unclear_request" if reject_reason.starts_with("p1") => 1,
        "gold_does_not_build" | "unsupported" | "fetch_failed" => 2,
        "tests_already_pass" | "flaky_tests" => 3,
        _ => 4,
    }
}

/// Stages a task in progress has done, from the step it waits for.
fn stage_done(stage: &str) -> u8 {
    match stage {
        "rewrite" => 1,
        "build" => 2,
        "gate" => 3,
        "screen" | "review" => 4,
        _ => 5,
    }
}

/// Seconds a task in progress still needs, from the step it waits for.
fn seconds_left(stage: &str, t: &StepTimes) -> f64 {
    match stage {
        "rewrite" => t.rewrite + t.build + t.screen,
        "build" => t.build + t.screen,
        "gate" => t.build / 2.0 + t.screen,
        "screen" => t.screen,
        _ => 0.0,
    }
}

fn minutes(secs: f64) -> u32 {
    (secs / 60.0).ceil().max(1.0) as u32
}

/// The request's first line, as a title.
pub fn title(task: &TaskInstance) -> String {
    task.problem_statement
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or_default()
        .trim_start_matches('#')
        .trim()
        .chars()
        .take(200)
        .collect()
}

/// The default name of an eval: its repository (the last part) and the day it was made.
pub fn default_name(repo: Option<&str>, at: DateTime<Utc>) -> String {
    let day = at.format("%b %-d");
    match repo {
        Some(repo) => format!("{} · {day}", repo.rsplit('/').next().unwrap_or(repo)),
        None => format!("Eval · {day}"),
    }
}

/// A provider's name as people know it.
pub fn provider_name(provider: &str) -> String {
    match provider.to_ascii_lowercase().as_str() {
        "anthropic" | "bedrock" => "Anthropic".into(),
        "openai" | "azure" | "azure_openai" => "OpenAI".into(),
        "nebius" => "Nebius".into(),
        "google" | "gemini" | "vertex" => "Google".into(),
        "" => "Other".into(),
        other => {
            let mut chars = other.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect())
                .unwrap_or_default()
        }
    }
}

fn building(d: &Dataset) -> bool {
    matches!(d.status.as_str(), "harvesting" | "preparing")
}

pub fn eval(input: &EvalInput) -> EvalDetail {
    let d = input.dataset;
    let building = building(d);
    let (build_rows, tasks_list) = build_rows(input);
    let runs: Vec<RunResult> = input.runs.iter().map(|(r, a)| run(input, r, a)).collect();
    let usable = tasks_list.iter().filter(|t| t.usable).count();
    let sessions_with_tasks: BTreeSet<&str> = input
        .tasks
        .iter()
        .map(|t| t.source_session_id.as_str())
        .collect();
    let left: f64 = build_rows
        .iter()
        .filter_map(|r| r.minutes_left)
        .map(|m| m as f64 * 60.0)
        .sum();
    let build = building.then(|| BuildProgress {
        done: build_rows
            .iter()
            .filter(|r| matches!(r.state, "ready" | "cant_use"))
            .count(),
        total: build_rows.len(),
        minutes_left: minutes(left / input.concurrency.max(1) as f64),
    });
    let repos: BTreeSet<&str> = input.tasks.iter().map(|t| t.repo.as_str()).collect();
    let latest = runs.first();
    let summary = EvalSummary {
        id: d.id,
        name: d
            .name
            .clone()
            .unwrap_or_else(|| default_name(repos.iter().next().copied(), d.created_at)),
        was: None,
        repo: repos
            .iter()
            .next()
            .map(|r| r.to_string())
            .unwrap_or_default(),
        team: None,
        created_at: d.created_at,
        status: if building {
            "building"
        } else if runs.is_empty() {
            "ready"
        } else {
            "done"
        },
        kind: "sessions",
        tasks: latest.map(|r| r.tasks).unwrap_or(usable),
        sessions: d.session_ids.len(),
        build,
        models: latest.map(|r| r.models.clone()).unwrap_or_default(),
        original_cost: latest.map(|r| r.original_cost),
        teams: Vec::new(),
        repos: repos.len(),
        projection: None,
        error: d.error.clone(),
    };
    EvalDetail {
        summary,
        email_me: d.email_me,
        funnel: Funnel {
            sessions: d.session_ids.len(),
            became: sessions_with_tasks.len(),
            ready: usable,
        },
        build_rows,
        tasks_list,
        runs,
        builders: input.builders.clone(),
        by_team: None,
        connections: None,
        owner: None,
        read_only: false,
    }
}

fn build_rows(input: &EvalInput) -> (Vec<BuildRow>, Vec<TaskItem>) {
    let d = input.dataset;
    let t = &input.times;
    let mut rows = Vec::new();
    let mut items = Vec::new();
    let session_title = |id: &str| input.session_titles.get(id).cloned().unwrap_or_default();
    for session_id in &d.session_ids {
        let tasks: Vec<&TaskRow> = input
            .tasks
            .iter()
            .filter(|r| &r.source_session_id == session_id)
            .collect();
        if tasks.is_empty() {
            let (state, reason, left) = match d.outcomes.0.get(session_id).map(String::as_str) {
                // Not harvested yet (or being harvested again).
                None if building(d) => (
                    "building",
                    None,
                    Some(minutes(t.harvest + t.rewrite + t.build + t.screen)),
                ),
                Some(o) if o != "task" => ("cant_use", Some(session_reason(o)), None),
                // Its outcome or its tasks are gone: reading it again may help.
                _ => ("cant_use", Some("fetch_failed"), None),
            };
            rows.push(BuildRow {
                session_id: session_id.clone(),
                session_title: session_title(session_id),
                task_id: None,
                stage: 0,
                state,
                task_title: None,
                reason,
                minutes_left: left,
            });
            continue;
        }
        for row in tasks {
            let task = &row.instance.0;
            let status = task.x_nasiko.status;
            let reject = task.x_nasiko.reject_reason.as_deref();
            let (stage, state, reason, left) = match (status, row.stage.as_str()) {
                (TaskStatus::Verified, _) => (5, "ready", None, None),
                (TaskStatus::Rejected, _) => {
                    let why = reject.unwrap_or("error: unknown");
                    (failed_stage(why), "cant_use", Some(task_reason(why)), None)
                }
                // The gate kept it and no reviewer model judged it: a person decides.
                (_, "review") => (4, "cant_use", Some("needs_review"), None),
                (_, stage) => {
                    let state = if input.running.contains(&row.id) {
                        "building"
                    } else {
                        "queued"
                    };
                    (
                        stage_done(stage),
                        state,
                        None,
                        Some(minutes(seconds_left(stage, t))),
                    )
                }
            };
            let title = title(task);
            rows.push(BuildRow {
                session_id: session_id.clone(),
                session_title: session_title(session_id),
                task_id: Some(row.id),
                stage,
                state,
                task_title: Some(title.clone()),
                reason,
                minutes_left: left,
            });
            if matches!(state, "ready" | "cant_use") {
                items.push(TaskItem {
                    id: row.id,
                    title,
                    title_from_session: !task.x_nasiko.statement_rewritten,
                    session_id: session_id.clone(),
                    session_title: session_title(session_id),
                    difficulty: task.difficulty.map(band),
                    request: task.problem_statement.clone(),
                    new_tests: task.fail_to_pass.len(),
                    keep_tests: task.pass_to_pass.len(),
                    usable: state == "ready",
                    reason,
                    original_cost: input.original_costs.get(&row.id).copied(),
                });
            }
        }
    }
    (rows, items)
}

fn run(input: &EvalInput, run: &RunRow, attempts: &[AttemptRow]) -> RunResult {
    let tasks: Vec<&TaskRow> = {
        let ids: BTreeSet<Uuid> = attempts.iter().map(|a| a.task_id).collect();
        input.tasks.iter().filter(|t| ids.contains(&t.id)).collect()
    };
    let models = ordered_models(&run.models.0, &tasks);
    let first = |task: Uuid, model: Uuid| {
        attempts
            .iter()
            .filter(|a| a.task_id == task && a.model_id == model)
            .min_by_key(|a| a.attempt_no)
    };
    let mut rows = Vec::new();
    for task in &tasks {
        let instance = &task.instance.0;
        let cells = models
            .iter()
            .map(|m| {
                let all: Vec<&AttemptRow> = attempts
                    .iter()
                    .filter(|a| a.task_id == task.id && a.model_id == m.id)
                    .collect();
                cell(m, first(task.id, m.id), &all)
            })
            .collect();
        rows.push(RunRowView {
            task_id: task.id,
            title: title(instance),
            difficulty: instance.difficulty.map(band).unwrap_or("15_60"),
            original: OriginalCell {
                cost: input.original_costs.get(&task.id).copied().unwrap_or(0.0),
                minutes: original_minutes(task),
            },
            cells,
        });
    }
    let baseline = models
        .first()
        .filter(|m| is_baseline(m, &tasks))
        .map(|m| m.id);
    let solved_by = |model: usize| -> BTreeSet<Uuid> {
        rows.iter()
            .filter(|r| r.cells[model].solved)
            .map(|r| r.task_id)
            .collect()
    };
    let base_solved = baseline.map(|_| solved_by(0));
    let results = models
        .iter()
        .enumerate()
        .map(|(i, m)| {
            let solved = solved_by(i);
            let is_base = Some(m.id) == baseline;
            ModelResult {
                name: m.name.clone(),
                provider: provider_name(&m.provider),
                baseline: is_base,
                solved: solved.len(),
                matched: match (&base_solved, is_base) {
                    (_, true) => None,
                    (Some(base), false) => Some(solved.intersection(base).count()),
                    (None, false) => Some(solved.len()),
                },
                cost: round2(rows.iter().map(|r| r.cells[i].cost).sum()),
                builder: m.builder,
            }
        })
        .collect();
    let by_difficulty = ["under_15", "15_60", "over_60"]
        .into_iter()
        .filter_map(|band| {
            let in_band: Vec<&RunRowView> = rows.iter().filter(|r| r.difficulty == band).collect();
            (!in_band.is_empty()).then(|| DifficultyBand {
                difficulty: band,
                tasks: in_band.len(),
                solved: models
                    .iter()
                    .enumerate()
                    .map(|(i, m)| {
                        let n = in_band.iter().filter(|r| r.cells[i].solved).count();
                        (m.name.clone(), n)
                    })
                    .collect(),
            })
        })
        .collect();
    let done = attempts
        .iter()
        .filter(|a| !matches!(a.status.as_str(), "pending" | "running"))
        .count();
    RunResult {
        id: run.id,
        at: run.created_at,
        tasks: tasks.len(),
        attempts: run.attempts,
        models: results,
        original_cost: round2(rows.iter().map(|r| r.original.cost).sum()),
        rows,
        by_difficulty,
        status: match run.status.as_str() {
            "done" => "done",
            "failed" => "failed",
            "cancelled" => "cancelled",
            _ => "running",
        },
        progress: Progress {
            done,
            total: attempts.len(),
        },
        report: run.report.as_ref().map(|r| r.0.clone()),
        error: run.error.clone(),
    }
}

/// The run's models with the baseline (the model the original sessions mostly used) first.
fn ordered_models(models: &[RunModel], tasks: &[&TaskRow]) -> Vec<RunModel> {
    let mut ordered = models.to_vec();
    if let Some(i) = ordered.iter().position(|m| is_baseline(m, tasks)) {
        let base = ordered.remove(i);
        ordered.insert(0, base);
    }
    ordered
}

fn is_baseline(model: &RunModel, tasks: &[&TaskRow]) -> bool {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for t in tasks {
        *counts
            .entry(t.instance.0.x_nasiko.orig.model.as_str())
            .or_default() += 1;
    }
    let top = counts.iter().max_by_key(|(_, n)| **n).map(|(m, _)| *m);
    top.is_some_and(|top| model.model.as_deref() == Some(top))
}

fn cell(model: &RunModel, first: Option<&AttemptRow>, all: &[&AttemptRow]) -> Cell {
    let record = first.and_then(|a| a.record.as_ref()).map(|r| &r.0);
    let grade = record.map(|r| &r.grade);
    let outcome = grade
        .and_then(|g| g.failure)
        .and_then(|f| serde_json::to_value(f).ok())
        .and_then(|v| v.as_str().map(str::to_string));
    let broke = grade
        .filter(|_| outcome.as_deref() == Some("regression"))
        .map(|g| g.p2p_total.saturating_sub(g.p2p_passed));
    Cell {
        model: model.name.clone(),
        solved: grade.is_some_and(|g| g.resolved),
        cost: round2(
            all.iter()
                .filter_map(|a| a.record.as_ref().and_then(|r| r.0.cost_usd))
                .sum(),
        ),
        minutes: record.map_or(0.0, |r| round1(r.wall_secs as f64 / 60.0)),
        outcome,
        broke,
        status: match first.map(|a| a.status.as_str()) {
            Some("pending") | None => "pending",
            Some("running") => "running",
            _ => "done",
        },
    }
}

/// From the message that led to the work to its commit.
fn original_minutes(task: &TaskRow) -> f64 {
    let instance = &task.instance.0;
    task.source
        .0
        .task_messages
        .first()
        .map(|m| (instance.created_at - m.at).num_seconds())
        .filter(|s| *s >= 0)
        .map_or(0.0, |s| round1(s as f64 / 60.0))
}

fn round2(x: f64) -> f64 {
    // `+ 0.0` turns -0.0 into 0.0: an empty f64 `sum()` is -0.0, which serialises as "-0.0" and shows as "-$0.00".
    (x * 100.0).round() / 100.0 + 0.0
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_attempt_with_no_cost_is_zero_not_negative_zero() {
        let none: f64 = std::iter::empty::<f64>().sum();
        assert_eq!(serde_json::to_string(&round2(none)).unwrap(), "0.0");
    }

    #[test]
    fn reject_reasons_map_to_the_pages_reasons_and_stages() {
        let cases = [
            ("gate: GoldDoesNotBuild", "gold_does_not_build", 2),
            ("gate: NoFailToPass", "tests_already_pass", 3),
            ("gate: AllFlaky", "flaky_tests", 3),
            ("screen: clarity scored 2", "unclear_request", 4),
            ("screen: test validity scored 2", "unfair_tests", 4),
            ("screen: flagged: x", "unfair_tests", 4),
            ("p1: not a task", "unclear_request", 1),
            ("error: timed out", "fetch_failed", 2),
            ("unsupported: only Cargo", "unsupported", 2),
        ];
        for (why, reason, stage) in cases {
            assert_eq!(
                (task_reason(why), failed_stage(why)),
                (reason, stage),
                "{why}"
            );
        }
    }

    #[test]
    fn session_outcomes_map_to_reasons() {
        assert_eq!(session_reason("no_tests"), "no_tests");
        assert_eq!(session_reason("no_edits_in_repo"), "no_code");
        assert_eq!(session_reason("no_match"), "no_commit");
        assert_eq!(session_reason("repo_not_accessible"), "fetch_failed");
        assert_eq!(session_reason("unreadable"), "fetch_failed");
    }

    #[test]
    fn efforts_map_to_bands_and_names_default_to_the_repo_and_day() {
        assert_eq!(band(Difficulty::Under15Min), "under_15");
        assert_eq!(band(Difficulty::H1To4), "over_60");
        let at = "2026-11-30T10:00:00Z".parse().unwrap();
        assert_eq!(default_name(Some("acme/app"), at), "app · Nov 30");
        assert_eq!(default_name(None, at), "Eval · Nov 30");
        assert_eq!(provider_name("openai"), "OpenAI");
        assert_eq!(provider_name("llamacpp"), "Llamacpp");
    }
}
