//! The `/api/evals/*` handlers for the Evals section and `nasiko eval`. An eval is a dataset (the
//! tasks built from the sessions a person picked) and its runs (the tasks replayed on models).
//! Every object is the caller's own; another user's id reads as `404` with a code. An admin (who
//! may manage users) also reads everyone's evals and their tasks, read-only: every write stays the
//! owner's.
//!
//! Building an eval and running it take minutes to hours: creating one answers at once and the
//! page polls `GET /api/evals/{id}` while it builds or runs.

use std::collections::{BTreeMap, BTreeSet};

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use nasiko_evals::TaskStatus;
use nasiko_evals::instance::Difficulty;
use nasiko_evals::prompt::ScreenVerdict;
use nasiko_evals::spec::EnvSpec;
use nasiko_evals::{agent, diff, opencode};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::ApiError;
use super::discover;
use super::forge;
use super::insights::{self, Config};
use super::jobs::{JobKind, NewJob, enqueue, notify};
use super::store::{self, AttemptRow, Dataset, RunModel, TaskRow};
use super::view::{self, EvalDetail, EvalInput, EvalSummary};
use crate::auth::Claims;
use crate::state::AppState;

/// Most sessions one eval is built from.
const MAX_SESSIONS: usize = 50;
/// Evals the home page lists.
const MAX_EVALS: i64 = 50;
/// Runs read per eval, newest first.
const MAX_RUNS: i64 = 20;
/// Lines of one file's diff the task drawer shows, and files.
const DIFF_LINES: usize = 400;
const DIFF_FILES: usize = 40;

type ApiResult<T> = Result<T, ApiError>;

fn user(claims: &Claims) -> ApiResult<Uuid> {
    claims
        .user_uuid()
        .map_err(|_| ApiError(StatusCode::UNAUTHORIZED, "unauthorized", "not signed in"))
}

fn data(value: impl Serialize) -> Response {
    Json(json!({ "data": value })).into_response()
}

fn created(value: impl Serialize) -> Response {
    (StatusCode::CREATED, Json(json!({ "data": value }))).into_response()
}

fn bad(code: &'static str, message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, code, message)
}

fn no_eval() -> ApiError {
    ApiError(StatusCode::NOT_FOUND, "eval_not_found", "no such eval")
}

fn no_task() -> ApiError {
    ApiError(
        StatusCode::NOT_FOUND,
        "task_not_found",
        "no such task in this eval",
    )
}

fn internal(e: impl std::fmt::Display) -> ApiError {
    ApiError::internal("eval request failed", e)
}

fn respond(result: ApiResult<Response>) -> Response {
    result.unwrap_or_else(IntoResponse::into_response)
}

fn runner_available(state: &AppState) -> bool {
    use nasiko_runtime::BatchRunner;
    state.config.evals.enabled && state.batch_runner.is_available()
}

fn require_runner(state: &AppState) -> ApiResult<()> {
    if runner_available(state) {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "eval_runner_unavailable",
            "this server does not run evals (EVAL_ENABLED is off or no container backend)",
        ))
    }
}

async fn users_eval(state: &AppState, user_id: Uuid, id: Uuid) -> ApiResult<Dataset> {
    store::users_dataset(&state.db, id, user_id)
        .await
        .map_err(internal)?
        .ok_or_else(no_eval)
}

/// An eval the caller may read: their own, or anyone's for whoever may see the team's evals. The
/// owner's name comes with someone else's. Only reads resolve through here; every write goes
/// through [`users_eval`], so it stays the owner's.
async fn viewed_eval(
    state: &AppState,
    claims: &Claims,
    user_id: Uuid,
    id: Uuid,
) -> ApiResult<(Dataset, Option<String>)> {
    if let Some(d) = store::users_dataset(&state.db, id, user_id)
        .await
        .map_err(internal)?
    {
        return Ok((d, None));
    }
    if !can_view_team(state, claims).await {
        return Err(no_eval());
    }
    let d = store::dataset(&state.db, id)
        .await
        .map_err(internal)?
        .ok_or_else(no_eval)?;
    let owner = store::user_name(&state.db, d.user_id)
        .await
        .map_err(internal)?;
    tracing::info!(viewer = %user_id, owner = %d.user_id, eval = %id, "evals: an admin read another person's eval");
    Ok((d, Some(owner)))
}

// ── Context, sessions, eligibility ───────────────────────────────────────────

#[utoipa::path(get, path = "/api/evals/context", tag = "evals",
    responses((status = 200, description = "Who is looking, and what this server can do", body = discover::Context)))]
pub async fn get_context(State(state): State<AppState>, claims: Claims) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let team = can_view_team(&state, &claims).await;
            let context = discover::context(&state, user_id, runner_available(&state), team)
                .await
                .map_err(internal)?;
            Ok(data(context))
        }
        .await,
    )
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct SessionsQuery {
    /// Session ids to list first (picked in Observe › Sessions), comma-separated.
    pub include: Option<String>,
}

fn ids(list: Option<&str>) -> Vec<String> {
    list.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

#[utoipa::path(get, path = "/api/evals/sessions", tag = "evals", params(SessionsQuery),
    responses((status = 200, description = "The caller's Claude Code sessions, each labelled", body = discover::EvalSessions)))]
pub async fn list_sessions(
    State(state): State<AppState>,
    claims: Claims,
    Query(query): Query<SessionsQuery>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let include = ids(query.include.as_deref());
            let list = discover::sessions(&state, user_id, &include)
                .await
                .map_err(internal)?;
            Ok(data(list))
        }
        .await,
    )
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct EligibilityQuery {
    /// Session ids, comma-separated.
    pub ids: Option<String>,
}

#[utoipa::path(get, path = "/api/evals/eligibility", tag = "evals", params(EligibilityQuery),
    responses((status = 200, description = "`{labels: {session id: ready|no_tests|no_code|no_commit|agent|codex}}`")))]
pub async fn get_eligibility(
    State(state): State<AppState>,
    claims: Claims,
    Query(query): Query<EligibilityQuery>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let wanted = ids(query.ids.as_deref());
            if wanted.len() > 200 {
                return Err(bad("invalid_ids", "ask about at most 200 sessions"));
            }
            let labels = discover::eligibility(&state, user_id, &wanted)
                .await
                .map_err(internal)?;
            Ok(data(json!({ "labels": labels })))
        }
        .await,
    )
}

// ── Evals ────────────────────────────────────────────────────────────────────

/// `POST /api/evals` body.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateEval {
    /// Default: the repository and the day.
    pub name: Option<String>,
    /// Stored for when the server can send mail; none is sent yet.
    pub email_me: Option<bool>,
    /// Up to 50 of the caller's Claude Code sessions.
    #[serde(default)]
    pub session_ids: Vec<String>,
    /// A sample of an organisation's sessions: not available on this server.
    #[schema(value_type = Option<Object>)]
    pub sample: Option<Value>,
    /// The LLM config (name or model) that rewrites requests as issues; default: the config of
    /// the model the sessions mostly used, else the caller's default config.
    pub rewriter: Option<String>,
    /// The LLM configs that judge each task; default: the rewriter. Empty: the caller reviews.
    pub reviewers: Option<Vec<String>>,
    /// Runs of each test set-up, 1-5 (default 3).
    pub gate_runs: Option<i32>,
}

#[utoipa::path(post, path = "/api/evals", tag = "evals", request_body = CreateEval,
    responses(
        (status = 201, description = "`{id}`: building has started"),
        (status = 400, description = "`no_sessions`, `invalid_model`, `invalid_gate_runs` or `sample_unsupported`"),
        (status = 409, description = "`github_not_connected` or `chat_history_off`"),
        (status = 503, description = "`eval_runner_unavailable`"),
    ))]
pub async fn create_eval(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<CreateEval>,
) -> Response {
    respond(create(&state, &claims, body).await)
}

async fn create(state: &AppState, claims: &Claims, body: CreateEval) -> ApiResult<Response> {
    let user_id = user(claims)?;
    if body.sample.is_some() {
        return Err(bad(
            "sample_unsupported",
            "this server builds evals from sessions you pick, not from samples",
        ));
    }
    require_runner(state)?;
    if !state.config.coding_agent_ingest.accept_chat_history {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "chat_history_off",
            "this server keeps no coding-session chat history, which tasks are built from",
        ));
    }
    if forge::connection(state, user_id).await.is_err() {
        return Err(ApiError(
            StatusCode::CONFLICT,
            "github_not_connected",
            "connect GitHub so the sessions' repositories can be read",
        ));
    }
    let picked = ids(Some(&body.session_ids.join(",")));
    if picked.len() > MAX_SESSIONS {
        return Err(bad("no_sessions", "pick at most 50 sessions"));
    }
    let sessions = super::sessions::sessions(
        &state.db,
        user_id,
        insights::CLAUDE,
        None,
        Some(&picked),
        MAX_SESSIONS as i64,
    )
    .await
    .map_err(internal)?;
    if sessions.is_empty() {
        return Err(bad(
            "no_sessions",
            "pick at least one of your Claude Code sessions",
        ));
    }
    let session_ids: Vec<String> = sessions.iter().map(|s| s.session_id.clone()).collect();
    let gate_runs = body.gate_runs.unwrap_or(3);
    if !(1..=5).contains(&gate_runs) {
        return Err(bad("invalid_gate_runs", "gate_runs must be 1-5"));
    }
    let configs = insights::configs(&state.db, user_id)
        .await
        .map_err(internal)?;
    let named = |name: &str| {
        insights::config_named(&configs, name)
            .map(|c| c.id)
            .ok_or(bad(
                "invalid_model",
                "a model must be one of your LLM configs",
            ))
    };
    let rewriter = match body.rewriter.as_deref() {
        Some(name) => Some(named(name)?),
        None => default_builder(state, user_id, &session_ids, &configs).await?,
    };
    let reviewers: Vec<Uuid> = match &body.reviewers {
        Some(list) => list.iter().map(|n| named(n)).collect::<ApiResult<_>>()?,
        None => rewriter.into_iter().collect(),
    };
    let name = body
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| view::default_name(sessions[0].repo.as_deref(), Utc::now()));
    let mut tx = state.db.begin().await.map_err(internal)?;
    let id = store::insert_dataset(
        &mut *tx,
        &store::NewDataset {
            user_id,
            harness: insights::CLAUDE,
            session_ids: &session_ids,
            rewriter_config_id: rewriter,
            reviewer_config_ids: &reviewers,
            gate_runs,
            name: &name,
            email_me: body.email_me.unwrap_or(true),
        },
    )
    .await
    .map_err(internal)?;
    let mut job = NewJob::new(JobKind::Harvest, user_id);
    job.dataset_id = Some(id);
    enqueue(&mut *tx, &job).await.map_err(internal)?;
    tx.commit().await.map_err(internal)?;
    notify(state);
    Ok(created(json!({ "id": id })))
}

/// The config of the model the picked sessions mostly used, else the caller's default config.
async fn default_builder(
    state: &AppState,
    user_id: Uuid,
    session_ids: &[String],
    configs: &[Config],
) -> ApiResult<Option<Uuid>> {
    let top: Option<String> = sqlx::query_scalar(
        "SELECT model FROM trace_usage WHERE session_id = ANY($1) AND user_id = $2 \
         AND model IS NOT NULL GROUP BY model ORDER BY sum(output_tokens) DESC LIMIT 1",
    )
    .bind(session_ids)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)?;
    if let Some(found) = top.and_then(|m| configs.iter().find(|c| c.model.as_deref() == Some(&m))) {
        return Ok(Some(found.id));
    }
    sqlx::query_scalar(
        "SELECT id FROM llm_configs WHERE created_by = $1 AND is_default AND deleted_at IS NULL",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(internal)
}

/// Everything one eval's page needs, read in one go.
async fn detail(state: &AppState, user_id: Uuid, dataset: &Dataset) -> ApiResult<EvalDetail> {
    let db = &state.db;
    let tasks = store::tasks_of(db, dataset.id).await.map_err(internal)?;
    let running: BTreeSet<Uuid> = sqlx::query_scalar(
        "SELECT task_id FROM eval_jobs WHERE dataset_id = $1 AND status = 'running' \
         AND task_id IS NOT NULL",
    )
    .bind(dataset.id)
    .fetch_all(db)
    .await
    .map_err(internal)?
    .into_iter()
    .collect();
    let session_titles: BTreeMap<String, String> = sqlx::query_as(
        "SELECT session_id, COALESCE(title, '') FROM chat_sessions \
         WHERE user_id = $1 AND session_id = ANY($2)",
    )
    .bind(user_id)
    .bind(&dataset.session_ids)
    .persistent(false)
    .fetch_all(db)
    .await
    .map_err(internal)?
    .into_iter()
    .collect();
    let mut runs = Vec::new();
    for run in store::users_runs(db, user_id, Some(dataset.id), MAX_RUNS)
        .await
        .map_err(internal)?
    {
        let attempts = store::attempts_of(db, run.id).await.map_err(internal)?;
        runs.push((run, attempts));
    }
    let in_runs: BTreeSet<Uuid> = runs
        .iter()
        .flat_map(|(_, a)| a.iter().map(|a| a.task_id))
        .collect();
    // Every task that ran or can run: the Models panel adds up the ticked ones' sessions.
    let mut original_costs = BTreeMap::new();
    for task in tasks
        .iter()
        .filter(|t| in_runs.contains(&t.id) || t.instance.0.x_nasiko.status == TaskStatus::Verified)
    {
        if let Some(cost) = super::attempt::original_cost_of(state, &task.source.0).await {
            original_costs.insert(task.id, cost);
        }
    }
    let configs = insights::configs(db, user_id).await.map_err(internal)?;
    let builders = dataset
        .rewriter_config_id
        .iter()
        .chain(&dataset.reviewer_config_ids)
        .filter_map(|id| configs.iter().find(|c| c.id == *id))
        .map(|c| c.display().to_string())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let building = matches!(dataset.status.as_str(), "harvesting" | "preparing");
    let times = if building {
        insights::step_times(db, user_id).await.map_err(internal)?
    } else {
        view::StepTimes::default()
    };
    Ok(view::eval(&EvalInput {
        dataset,
        tasks: &tasks,
        running: &running,
        session_titles: &session_titles,
        runs: &runs,
        original_costs: &original_costs,
        builders,
        times,
        concurrency: state.config.evals.worker_concurrency,
    }))
}

#[utoipa::path(get, path = "/api/evals", tag = "evals",
    responses((status = 200, description = "`{evals}`: the caller's evals, newest first", body = [EvalSummary])))]
pub async fn list_evals(State(state): State<AppState>, claims: Claims) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let mut evals = Vec::new();
            for d in store::users_datasets(&state.db, user_id, MAX_EVALS)
                .await
                .map_err(internal)?
            {
                evals.push(detail(&state, user_id, &d).await?.summary);
            }
            Ok(data(json!({ "evals": evals })))
        }
        .await,
    )
}

/// Whether the caller may see everyone's eval results (the team view): whoever may manage users
/// (OSS: superusers; EE: admins and up).
pub(super) async fn can_view_team(state: &AppState, claims: &Claims) -> bool {
    let identity: nasiko_auth::Identity = claims.clone().into();
    state.auth.can_manage_users(&identity).await
}

/// Everyone else's evals, each as its summary (models, solved, cost, the original sessions' cost)
/// and its owner; the caller's own are in `GET /api/evals`. Each opens read-only through
/// `GET /api/evals/{id}` and its tasks, as its owner sees it.
#[utoipa::path(get, path = "/api/evals/team", tag = "evals",
    responses((status = 200, description = "`{evals}`: everyone else's evals, each summary with its `owner`, newest first", body = [EvalSummary]),
              (status = 403, description = "`forbidden`: not an admin")))]
pub async fn list_team_evals(State(state): State<AppState>, claims: Claims) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            if !can_view_team(&state, &claims).await {
                return Err(ApiError(
                    StatusCode::FORBIDDEN,
                    "forbidden",
                    "the team's eval results are for admins",
                ));
            }
            let mut evals = Vec::new();
            for (d, owner) in store::others_datasets(&state.db, user_id, MAX_EVALS)
                .await
                .map_err(internal)?
            {
                let mut summary =
                    serde_json::to_value(detail(&state, d.user_id, &d).await?.summary)
                        .map_err(internal)?;
                summary["owner"] = json!(owner);
                evals.push(summary);
            }
            Ok(data(json!({ "evals": evals })))
        }
        .await,
    )
}

#[utoipa::path(get, path = "/api/evals/{id}", tag = "evals",
    params(("id" = Uuid, Path, description = "Eval id")),
    responses((status = 200, description = "The eval: its build, tasks and runs; an admin's view of someone else's carries `owner` and `read_only`", body = EvalDetail),
              (status = 404, description = "`eval_not_found`")))]
pub async fn get_eval(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let (d, owner) = viewed_eval(&state, &claims, user_id, id).await?;
            let mut detail = detail(&state, d.user_id, &d).await?;
            detail.read_only = owner.is_some();
            detail.owner = owner;
            Ok(data(detail))
        }
        .await,
    )
}

/// `PATCH /api/evals/{id}` body.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct UpdateEval {
    /// A blank name is ignored.
    pub name: Option<String>,
    pub email_me: Option<bool>,
}

#[utoipa::path(patch, path = "/api/evals/{id}", tag = "evals", request_body = UpdateEval,
    params(("id" = Uuid, Path, description = "Eval id")),
    responses((status = 200, description = "The eval", body = EvalDetail),
              (status = 404, description = "`eval_not_found`")))]
pub async fn update_eval(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateEval>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            users_eval(&state, user_id, id).await?;
            let name = body
                .name
                .as_deref()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            store::update_dataset(&state.db, id, name, body.email_me)
                .await
                .map_err(internal)?;
            let d = users_eval(&state, user_id, id).await?;
            Ok(data(detail(&state, user_id, &d).await?))
        }
        .await,
    )
}

#[utoipa::path(delete, path = "/api/evals/{id}", tag = "evals",
    params(("id" = Uuid, Path, description = "Eval id")),
    responses((status = 204, description = "Deleted, with its tasks and runs"),
              (status = 404, description = "`eval_not_found`"),
              (status = 409, description = "`busy`: it is still being built or run")))]
pub async fn delete_eval(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            users_eval(&state, user_id, id).await?;
            let busy: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM eval_jobs j LEFT JOIN eval_runs r ON r.id = j.run_id \
                 WHERE (j.dataset_id = $1 OR r.dataset_id = $1) \
                   AND j.status IN ('pending', 'running'))",
            )
            .bind(id)
            .fetch_one(&state.db)
            .await
            .map_err(internal)?;
            if busy {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "busy",
                    "the eval is still being built or run",
                ));
            }
            sqlx::query("DELETE FROM eval_datasets WHERE id = $1 AND user_id = $2")
                .bind(id)
                .bind(user_id)
                .execute(&state.db)
                .await
                .map_err(internal)?;
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        .await,
    )
}

// ── Runs ─────────────────────────────────────────────────────────────────────

/// `POST /api/evals/{id}/runs` body.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct CreateRun {
    /// Tasks of the eval that are ready to run.
    pub task_ids: Vec<String>,
    /// Models by name (the models list's `name`), or LLM config name.
    pub models: Vec<String>,
    /// Attempts per task and model, 1-5 (default 1).
    pub attempts: Option<i32>,
}

#[utoipa::path(post, path = "/api/evals/{id}/runs", tag = "evals", request_body = CreateRun,
    params(("id" = Uuid, Path, description = "Eval id")),
    responses((status = 201, description = "The eval, its new run first and running", body = EvalDetail),
              (status = 400, description = "`empty_selection`, `invalid_tasks`, `invalid_model` or `invalid_attempts`"),
              (status = 404, description = "`eval_not_found`"),
              (status = 503, description = "`eval_runner_unavailable`")))]
pub async fn create_run(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
    Json(body): Json<CreateRun>,
) -> Response {
    respond(start_run(&state, &claims, id, body).await)
}

async fn start_run(
    state: &AppState,
    claims: &Claims,
    id: Uuid,
    body: CreateRun,
) -> ApiResult<Response> {
    let user_id = user(claims)?;
    require_runner(state)?;
    if state.config.evals.router_url.is_none() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "eval_runner_unavailable",
            "EVAL_ROUTER_URL is not set, so attempts cannot reach the model router",
        ));
    }
    let dataset = users_eval(state, user_id, id).await?;
    if body.task_ids.is_empty() || body.models.is_empty() {
        return Err(bad(
            "empty_selection",
            "pick at least one task and one model",
        ));
    }
    let attempts = body.attempts.unwrap_or(1);
    if !(1..=5).contains(&attempts) {
        return Err(bad("invalid_attempts", "attempts must be 1-5"));
    }
    let picked: BTreeSet<Uuid> = body
        .task_ids
        .iter()
        .map(|t| t.parse())
        .collect::<Result<_, _>>()
        .map_err(|_| bad("invalid_tasks", "pick tasks of this eval"))?;
    let tasks: Vec<TaskRow> = store::tasks_of(&state.db, id)
        .await
        .map_err(internal)?
        .into_iter()
        .filter(|t| picked.contains(&t.id))
        .collect();
    if tasks.len() != picked.len()
        || tasks
            .iter()
            .any(|t| t.instance.0.x_nasiko.status != TaskStatus::Verified)
    {
        return Err(bad(
            "invalid_tasks",
            "pick tasks of this eval that are ready to run",
        ));
    }
    let configs = insights::configs(&state.db, user_id)
        .await
        .map_err(internal)?;
    let builders: BTreeSet<Uuid> = dataset
        .rewriter_config_id
        .into_iter()
        .chain(dataset.reviewer_config_ids.iter().copied())
        .collect();
    let mut models: Vec<RunModel> = Vec::new();
    for name in &body.models {
        let c = insights::config_named(&configs, name).ok_or(bad(
            "invalid_model",
            "a model must be one of your LLM configs",
        ))?;
        if models.iter().any(|m| m.id == c.id) {
            continue;
        }
        models.push(RunModel {
            id: c.id,
            name: c.display().to_string(),
            provider: c.provider.clone(),
            model: c.model.clone(),
            builder: builders.contains(&c.id),
        });
    }

    let mut tx = state.db.begin().await.map_err(internal)?;
    let run_id: Uuid = sqlx::query_scalar(
        "INSERT INTO eval_runs (user_id, dataset_id, models, attempts) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(user_id)
    .bind(id)
    .bind(sqlx::types::Json(&models))
    .bind(attempts)
    .fetch_one(&mut *tx)
    .await
    .map_err(internal)?;
    for task in &tasks {
        for model in &models {
            for n in 1..=attempts {
                store::insert_attempt(&mut *tx, run_id, task.id, model.id, n, &task.instance.0)
                    .await
                    .map_err(internal)?;
            }
        }
    }
    for model in &models {
        let mut job = NewJob::new(JobKind::RunPreflight, user_id);
        job.run_id = Some(run_id);
        job.model_id = Some(model.id);
        enqueue(&mut *tx, &job).await.map_err(internal)?;
    }
    tx.commit().await.map_err(internal)?;
    notify(state);
    Ok(created(detail(state, user_id, &dataset).await?))
}

#[utoipa::path(post, path = "/api/evals/{id}/runs/{run}/cancel", tag = "evals",
    params(("id" = Uuid, Path), ("run" = Uuid, Path)),
    responses((status = 200, description = "Cancelled: no new attempt starts", body = EvalDetail),
              (status = 404, description = "`eval_not_found` or `run_not_found`")))]
pub async fn cancel_run(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, run_id)): Path<(Uuid, Uuid)>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let dataset = users_eval(&state, user_id, id).await?;
            store::users_run(&state.db, run_id, user_id)
                .await
                .map_err(internal)?
                .filter(|r| r.dataset_id == id)
                .ok_or(ApiError(
                    StatusCode::NOT_FOUND,
                    "run_not_found",
                    "no such run",
                ))?;
            let mut tx = state.db.begin().await.map_err(internal)?;
            for sql in [
                "UPDATE eval_attempts SET status = 'cancelled', finished_at = now() \
                 WHERE run_id = $1 AND status = 'pending'",
                "UPDATE eval_jobs SET status = 'failed', error = 'cancelled', finished_at = now() \
                 WHERE run_id = $1 AND status = 'pending'",
                "UPDATE eval_runs SET status = 'cancelled', finished_at = now() \
                 WHERE id = $1 AND status NOT IN ('done', 'failed', 'cancelled')",
            ] {
                sqlx::query(sql)
                    .bind(run_id)
                    .execute(&mut *tx)
                    .await
                    .map_err(internal)?;
            }
            tx.commit().await.map_err(internal)?;
            Ok(data(detail(&state, user_id, &dataset).await?))
        }
        .await,
    )
}

// ── Tasks ────────────────────────────────────────────────────────────────────

async fn eval_task(state: &AppState, user_id: Uuid, id: Uuid, task: &str) -> ApiResult<TaskRow> {
    users_eval(state, user_id, id).await?;
    dataset_task(state, id, task).await
}

/// One task of eval `id`, whoever owns it: callers check who may see the eval first.
async fn dataset_task(state: &AppState, id: Uuid, task: &str) -> ApiResult<TaskRow> {
    let task_id: Uuid = task.parse().map_err(|_| no_task())?;
    store::task(&state.db, task_id)
        .await
        .map_err(internal)?
        .filter(|t| t.dataset_id == id)
        .ok_or_else(no_task)
}

#[derive(Deserialize, utoipa::IntoParams)]
pub struct TaskQuery {
    /// The run to show (default: the newest run that has the task).
    pub run: Option<Uuid>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TaskDetail {
    pub id: Uuid,
    pub title: String,
    pub difficulty: &'static str,
    pub session_title: String,
    pub request: String,
    pub real_fix: Vec<DiffFile>,
    /// One per model of the run (its first attempt).
    pub attempts: Vec<AttemptDetail>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DiffFile {
    pub file: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct DiffLine {
    /// `' '`, `'+'` or `'-'`.
    pub op: String,
    pub text: String,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct TestCount {
    pub passed: u32,
    pub total: u32,
    pub names: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct KeptTests {
    pub passed: u32,
    pub total: u32,
    /// The existing tests the change broke.
    pub broke: Vec<String>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct StepView {
    pub depth: u8,
    pub text: String,
    pub time: Option<String>,
    pub tokens: Option<String>,
    /// `ok`, `warn` or none.
    pub tone: Option<&'static str>,
}

#[derive(Debug, Serialize, utoipa::ToSchema)]
pub struct AttemptDetail {
    pub model: String,
    pub solved: bool,
    pub outcome: Option<String>,
    pub broke: Option<u32>,
    pub new_tests: TestCount,
    pub existing: KeptTests,
    pub diff: Vec<DiffFile>,
    pub steps: Vec<StepView>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cost: f64,
    pub time: String,
}

#[utoipa::path(get, path = "/api/evals/{id}/tasks/{task}", tag = "evals",
    params(("id" = Uuid, Path), ("task" = String, Path), TaskQuery),
    responses((status = 200, description = "The task: its request, the real fix and each model's attempt", body = TaskDetail),
              (status = 404, description = "`eval_not_found` or `task_not_found`")))]
pub async fn get_task(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, task)): Path<(Uuid, String)>,
    Query(query): Query<TaskQuery>,
) -> Response {
    respond(
        async {
            let (dataset, _) = viewed_eval(&state, &claims, user(&claims)?, id).await?;
            let row = dataset_task(&state, id, &task).await?;
            // The owner's runs and session title: an admin reads someone else's eval as they see it.
            let user_id = dataset.user_id;
            let runs = store::users_runs(&state.db, user_id, Some(id), MAX_RUNS)
                .await
                .map_err(internal)?;
            let mut shown: Option<(Vec<RunModel>, Vec<AttemptRow>)> = None;
            for run in runs
                .into_iter()
                .filter(|r| query.run.is_none_or(|want| r.id == want))
            {
                let attempts: Vec<AttemptRow> = store::attempts_of(&state.db, run.id)
                    .await
                    .map_err(internal)?
                    .into_iter()
                    .filter(|a| a.task_id == row.id)
                    .collect();
                if !attempts.is_empty() {
                    shown = Some((run.models.0, attempts));
                    break;
                }
            }
            let task = &row.instance.0;
            let mut attempts = Vec::new();
            if let Some((models, rows)) = shown {
                for model in &models {
                    if let Some(first) = rows
                        .iter()
                        .filter(|a| a.model_id == model.id)
                        .min_by_key(|a| a.attempt_no)
                    {
                        attempts.push(attempt_detail(&state, model, first, task).await);
                    }
                }
            }
            let title: Option<String> = sqlx::query_scalar(
                "SELECT title FROM chat_sessions WHERE user_id = $1 AND session_id = $2",
            )
            .bind(user_id)
            .bind(&row.source_session_id)
            .fetch_optional(&state.db)
            .await
            .map_err(internal)?
            .flatten();
            Ok(data(TaskDetail {
                id: row.id,
                title: view::title(task),
                difficulty: task.difficulty.map(view::band).unwrap_or("15_60"),
                session_title: title.unwrap_or_default(),
                request: task.problem_statement.clone(),
                real_fix: diff_files(&task.patch),
                attempts,
            }))
        }
        .await,
    )
}

fn diff_files(patch: &str) -> Vec<DiffFile> {
    let Ok(files) = diff::parse_unified(patch) else {
        return Vec::new();
    };
    files
        .iter()
        .take(DIFF_FILES)
        .map(|f| DiffFile {
            file: f.path().to_string(),
            lines: f
                .hunk_lines()
                .into_iter()
                .take(DIFF_LINES)
                .map(|(op, text)| DiffLine {
                    op: op.to_string(),
                    text: text.to_string(),
                })
                .collect(),
        })
        .collect()
}

async fn attempt_detail(
    state: &AppState,
    model: &RunModel,
    attempt: &AttemptRow,
    task: &nasiko_evals::TaskInstance,
) -> AttemptDetail {
    let record = attempt.record.as_ref().map(|r| &r.0);
    let grade = record.map(|r| &r.grade);
    let failed: BTreeSet<&str> = grade
        .map(|g| g.failed_tests.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let outcome = grade
        .and_then(|g| g.failure)
        .and_then(|f| serde_json::to_value(f).ok())
        .and_then(|v| v.as_str().map(str::to_string));
    let usage = record.and_then(|r| r.usage.as_ref());
    let wall = record.map_or(0, |r| r.wall_secs);
    let tokens_total = usage.map(|u| u.input + u.output + u.cache_read + u.cache_write);
    let mut steps = vec![StepView {
        depth: 0,
        text: format!("Agent run · {}", model.name),
        time: record.map(|_| duration(wall as f64)),
        tokens: tokens_total.map(tokens),
        tone: None,
    }];
    if let Some(key) = attempt.artifacts.0.get(agent::EXPORT_FILE)
        && let Ok(bytes) = state.oci_storage.get_blob(key).await
        && let Ok(parsed) = opencode::steps(&String::from_utf8_lossy(&bytes))
    {
        steps.extend(parsed.into_iter().map(|s| StepView {
            depth: s.depth + 1,
            text: s.text,
            time: s.secs.map(duration),
            tokens: s.tokens.map(tokens),
            tone: s.warn.then_some("warn"),
        }));
    }
    AttemptDetail {
        model: model.name.clone(),
        solved: grade.is_some_and(|g| g.resolved),
        broke: grade
            .filter(|_| outcome.as_deref() == Some("regression"))
            .map(|g| g.p2p_total.saturating_sub(g.p2p_passed)),
        outcome,
        new_tests: TestCount {
            passed: grade.map_or(0, |g| g.f2p_passed),
            total: task.fail_to_pass.len() as u32,
            names: task.fail_to_pass.clone(),
        },
        existing: KeptTests {
            passed: grade.map_or(0, |g| g.p2p_passed),
            total: task.pass_to_pass.len() as u32,
            broke: task
                .pass_to_pass
                .iter()
                .filter(|n| failed.contains(n.as_str()))
                .cloned()
                .collect(),
        },
        diff: diff_files(attempt.patch.as_deref().unwrap_or_default()),
        steps,
        input_tokens: usage.map_or(0, |u| u.input + u.cache_read + u.cache_write),
        output_tokens: usage.map_or(0, |u| u.output),
        cost: record.and_then(|r| r.cost_usd).unwrap_or(0.0),
        time: duration(wall as f64),
    }
}

/// `4 min 10 s`, `3 s`, `1 h 2 min`.
fn duration(secs: f64) -> String {
    let s = secs.round() as u64;
    match s {
        0..60 => format!("{s} s"),
        60..3600 if s.is_multiple_of(60) => format!("{} min", s / 60),
        60..3600 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, (s % 3600) / 60),
    }
}

/// `950`, `12.0k`, `1.2M`.
fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{:.1}M", n as f64 / 1_000_000.0),
    }
}

#[utoipa::path(post, path = "/api/evals/{id}/tasks/{task}/retry", tag = "evals",
    params(("id" = Uuid, Path), ("task" = String, Path, description = "A task id, or a session id (or `<eval>:<session>`) for a session that gave no task")),
    responses((status = 200, description = "The eval, building that task or session again", body = EvalDetail),
              (status = 404, description = "`eval_not_found` or `task_not_found`"),
              (status = 409, description = "`not_retryable`: it did not fail for a reason that may pass")))]
pub async fn retry_task(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, task)): Path<(Uuid, String)>,
) -> Response {
    respond(retry(&state, &claims, id, &task).await)
}

async fn retry(state: &AppState, claims: &Claims, id: Uuid, task: &str) -> ApiResult<Response> {
    let user_id = user(claims)?;
    let dataset = users_eval(state, user_id, id).await?;
    require_runner(state)?;
    let not_retryable = ApiError(
        StatusCode::CONFLICT,
        "not_retryable",
        "only a step that failed for a reason that may pass is tried again",
    );
    // A task of this eval; anything else names a session (session ids are UUIDs too).
    let row = match task.parse::<Uuid>() {
        Ok(task_id) => store::task(&state.db, task_id)
            .await
            .map_err(internal)?
            .filter(|t| t.dataset_id == id),
        Err(_) => None,
    };
    let mut job;
    if let Some(row) = row {
        let task_id = row.id;
        let mut instance = row.instance.0.clone();
        let failed = instance
            .x_nasiko
            .reject_reason
            .as_deref()
            .is_some_and(|r| view::task_reason(r) == "fetch_failed");
        if instance.x_nasiko.status != TaskStatus::Rejected || !failed {
            return Err(not_retryable);
        }
        instance.x_nasiko.status = TaskStatus::Candidate;
        instance.x_nasiko.reject_reason = None;
        let (stage, kind) =
            if dataset.rewriter_config_id.is_some() && !instance.x_nasiko.statement_rewritten {
                ("rewrite", JobKind::TaskRewrite)
            } else {
                ("build", JobKind::TaskBuild)
            };
        store::save_task(&state.db, task_id, &instance, stage)
            .await
            .map_err(internal)?;
        job = NewJob::new(kind, user_id);
        job.task_id = Some(task_id);
    } else {
        // A session id, or `<eval>:<session>` (the id the page gives a session that gave no task).
        let session = task.rsplit_once(':').map_or(task, |(_, s)| s);
        if !dataset.session_ids.iter().any(|s| s == session) {
            return Err(no_task());
        }
        let outcome = dataset.outcomes.0.get(session).map(String::as_str);
        if outcome.is_some_and(|o| o == "task" || view::session_reason(o) != "fetch_failed") {
            return Err(not_retryable);
        }
        sqlx::query(
            "UPDATE eval_datasets SET outcomes = outcomes - $2::text, updated_at = now() \
             WHERE id = $1",
        )
        .bind(id)
        .bind(session)
        .execute(&state.db)
        .await
        .map_err(internal)?;
        job = NewJob::new(JobKind::Harvest, user_id);
        job.session_id = Some(session.to_string());
    }
    job.dataset_id = Some(id);
    store::set_dataset_status(&state.db, id, "preparing", None)
        .await
        .map_err(internal)?;
    enqueue(&state.db, &job).await.map_err(internal)?;
    notify(state);
    let d = users_eval(state, user_id, id).await?;
    Ok(data(detail(state, user_id, &d).await?))
}

/// `POST /api/evals/{id}/tasks/{task}/review` body: a person's verdict, on prompt P3's scale.
#[derive(Deserialize, utoipa::ToSchema)]
pub struct ReviewBody {
    /// 0 (clear) to 3 (unclear).
    pub clarity: u8,
    /// 0 (any correct fix passes) to 3 (only this exact fix passes).
    pub test_validity: u8,
    #[serde(default)]
    pub other_problems: Vec<String>,
    /// `<15 min fix`, `15 min - 1 hour`, `1-4 hours` or `>4 hours`.
    #[schema(value_type = String)]
    pub effort: Difficulty,
}

#[utoipa::path(post, path = "/api/evals/{id}/tasks/{task}/review", tag = "evals", request_body = ReviewBody,
    params(("id" = Uuid, Path), ("task" = String, Path)),
    responses((status = 200, description = "The eval, the task decided again", body = EvalDetail),
              (status = 400, description = "`invalid_review`"),
              (status = 404, description = "`eval_not_found` or `task_not_found`"),
              (status = 409, description = "`not_reviewable`: only tasks the gate found reproducible are reviewed")))]
pub async fn review_task(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, task)): Path<(Uuid, String)>,
    Json(body): Json<ReviewBody>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let row = eval_task(&state, user_id, id, &task).await?;
            if !super::review::reviewable(&row) {
                return Err(ApiError(
                    StatusCode::CONFLICT,
                    "not_reviewable",
                    "only a task the gate found reproducible is reviewed",
                ));
            }
            if body.clarity > 3 || body.test_validity > 3 {
                return Err(bad("invalid_review", "scores are 0-3"));
            }
            let verdict = ScreenVerdict {
                reviewer: String::new(),
                clarity: body.clarity,
                clarity_reason: String::new(),
                test_validity: body.test_validity,
                test_validity_reason: String::new(),
                other_problems: body.other_problems,
                effort: body.effort,
                effort_reason: String::new(),
            };
            super::review::record_human(&state, &row, verdict, &claims.username)
                .await
                .map_err(internal)?;
            let d = users_eval(&state, user_id, id).await?;
            Ok(data(detail(&state, user_id, &d).await?))
        }
        .await,
    )
}

// ── Models, routing, monitor hint ────────────────────────────────────────────

#[derive(Deserialize, utoipa::IntoParams)]
pub struct EvalQuery {
    /// The eval whose sessions' model is the baseline (default: the caller's newest eval).
    pub eval: Option<Uuid>,
}

/// The baseline model of an eval (what its sessions mostly used) and its tasks' mean tokens.
async fn eval_baseline(
    state: &AppState,
    user_id: Uuid,
    eval: Option<Uuid>,
) -> ApiResult<(Option<String>, Option<(f64, f64)>)> {
    let id = match eval {
        Some(id) => Some(users_eval(state, user_id, id).await?.id),
        None => store::users_datasets(&state.db, user_id, 1)
            .await
            .map_err(internal)?
            .first()
            .map(|d| d.id),
    };
    let Some(id) = id else {
        return Ok((None, None));
    };
    let tasks = store::tasks_of(&state.db, id).await.map_err(internal)?;
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let (mut tin, mut tout) = (0.0, 0.0);
    for t in &tasks {
        let orig = &t.instance.0.x_nasiko.orig;
        *counts.entry(orig.model.as_str()).or_default() += 1;
        tin += (orig.usage.input + orig.usage.cache_read + orig.usage.cache_write) as f64;
        tout += orig.usage.output as f64;
    }
    let baseline = counts
        .into_iter()
        .filter(|(m, _)| !m.is_empty())
        .max_by_key(|(_, n)| *n)
        .map(|(m, _)| m.to_string());
    let n = tasks.len() as f64;
    let tokens = (n > 0.0 && tin > 0.0).then(|| (tin / n, tout / n));
    Ok((baseline, tokens))
}

#[utoipa::path(get, path = "/api/evals/models", tag = "evals", params(EvalQuery),
    responses((status = 200, description = "The baseline and the models the caller can test, with prices", body = insights::ModelsList)))]
pub async fn list_models(
    State(state): State<AppState>,
    claims: Claims,
    Query(query): Query<EvalQuery>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let (baseline, tokens) = eval_baseline(&state, user_id, query.eval).await?;
            let list = insights::models(&state.db, user_id, baseline, tokens)
                .await
                .map_err(internal)?;
            Ok(data(list))
        }
        .await,
    )
}

#[utoipa::path(get, path = "/api/evals/routing", tag = "evals", params(EvalQuery),
    responses((status = 200, description = "Whether Claude Code goes through one of the caller's routers, and what it saved", body = insights::Routing)))]
pub async fn get_routing(
    State(state): State<AppState>,
    claims: Claims,
    Query(query): Query<EvalQuery>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let (baseline, _) = eval_baseline(&state, user_id, query.eval).await?;
            let tested: Vec<String> = sqlx::query_scalar(
                "SELECT DISTINCT m->>'model' FROM eval_runs r, jsonb_array_elements(r.models) m \
                 WHERE r.user_id = $1 AND ($2::uuid IS NULL OR r.dataset_id = $2) \
                   AND m->>'model' IS NOT NULL",
            )
            .bind(user_id)
            .bind(query.eval)
            .fetch_all(&state.db)
            .await
            .map_err(internal)?;
            let routing = insights::routing(&state.db, user_id, &tested, baseline.as_deref())
                .await
                .map_err(internal)?;
            Ok(data(routing))
        }
        .await,
    )
}

#[utoipa::path(get, path = "/api/evals/monitor-hint", tag = "evals",
    responses((status = 200, description = "The caller's Claude Code spend over the last 30 days", body = insights::MonitorHint)))]
pub async fn get_monitor_hint(State(state): State<AppState>, claims: Claims) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let hint = insights::monitor_hint(&state.db, user_id, Utc::now())
                .await
                .map_err(internal)?;
            Ok(data(hint))
        }
        .await,
    )
}

// ── Organisation features (not on this server) ──────────────────────────────

/// Eval settings, scopes and schedules are for admins and team leads, which this server has
/// none of.
pub async fn org_only(_claims: Claims) -> Response {
    ApiError(
        StatusCode::FORBIDDEN,
        "forbidden",
        "eval settings, scopes and schedules are for organisation admins",
    )
    .into_response()
}

pub async fn no_schedule(_claims: Claims, Path(_id): Path<String>) -> Response {
    ApiError(
        StatusCode::NOT_FOUND,
        "schedule_not_found",
        "no such scheduled eval",
    )
    .into_response()
}

// ── Build settings ───────────────────────────────────────────────────────────

#[utoipa::path(get, path = "/api/evals/specs/{owner}/{repo}", tag = "evals",
    params(("owner" = String, Path), ("repo" = String, Path)),
    responses((status = 200, description = "The repository's build and test settings"),
              (status = 404, description = "`spec_not_found`")))]
pub async fn get_spec(
    State(state): State<AppState>,
    claims: Claims,
    Path((owner, repo)): Path<(String, String)>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let spec = store::spec(&state.db, user_id, &format!("{owner}/{repo}"))
                .await
                .map_err(internal)?
                .ok_or(ApiError(
                    StatusCode::NOT_FOUND,
                    "spec_not_found",
                    "no settings for this repository yet",
                ))?;
            Ok(data(spec))
        }
        .await,
    )
}

#[utoipa::path(put, path = "/api/evals/specs/{owner}/{repo}", tag = "evals",
    params(("owner" = String, Path), ("repo" = String, Path)),
    responses((status = 200, description = "Saved"), (status = 400, description = "`invalid_spec`")))]
pub async fn put_spec(
    State(state): State<AppState>,
    claims: Claims,
    Path((owner, repo)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    respond(
        async {
            let user_id = user(&claims)?;
            let full = format!("{owner}/{repo}");
            let mut spec: EnvSpec = serde_json::from_value(body).map_err(|_| {
                bad(
                    "invalid_spec",
                    "not build settings (see GET on this path for the shape)",
                )
            })?;
            if spec.test_cmd.trim().is_empty()
                || spec.build_cmd.trim().is_empty()
                || spec.toolchain_image.trim().is_empty()
                || spec.timeout_secs == 0
            {
                return Err(bad(
                    "invalid_spec",
                    "toolchain_image, build_cmd, test_cmd and timeout_secs are required",
                ));
            }
            if !(1024..=65536).contains(&spec.memory_mib) {
                return Err(bad("invalid_spec", "memory_mib is 1024 to 65536"));
            }
            spec.repo = full.clone();
            spec.local_path = None;
            store::save_spec(&state.db, user_id, &full, &spec)
                .await
                .map_err(internal)?;
            Ok(data(spec))
        }
        .await,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_and_token_counts_read_like_the_page_writes_them() {
        assert_eq!(duration(3.2), "3 s");
        assert_eq!(duration(250.0), "4 min 10 s");
        assert_eq!(duration(120.0), "2 min");
        assert_eq!(duration(3720.0), "1 h 2 min");
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(12_000), "12.0k");
        assert_eq!(tokens(1_234_567), "1.2M");
    }

    #[test]
    fn id_lists_are_trimmed_and_deduplicated() {
        assert_eq!(ids(Some(" b,a,,b ")), vec!["a", "b"]);
        assert!(ids(None).is_empty());
    }
}
