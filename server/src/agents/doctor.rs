//! Doctor on the server (PRD 009, Phase 2): X-ray finds, Doctor proposes, the developer chooses.
//!
//! Right after X-ray checks a source, while its files are unpacked, Doctor makes its proposals
//! (`nasiko_xray::doctor::propose`) and stores them with the report. A web upload or a GitHub
//! import with a blocking problem that Doctor can fix keeps its files in the blob store for
//! [`KEEP_FOR`], under a `private:` key the registry never serves, until the developer chooses:
//!
//! - `manual`: the files are deleted; the developer fixes the agent themselves.
//! - `doctor`: the fixes are applied to the kept files, a normal upload build is queued from them,
//!   and the change is kept on the report as a patch for the developer's own copy. A GitHub import
//!   also gets a pull request with the change, opened as its importer, from the commit it cloned.
//!
//! A sweep deletes kept files nobody chose for once their time is up. Built images are never
//! patched.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use nasiko_github::{FileChange, PullRequest};
use nasiko_runtime::{BlobStoreError, PRIVATE_KEY_PREFIX};
use nasiko_xray::AnalysisContext;
use nasiko_xray::doctor::{self, DoctorRun, Proposal};
use nasiko_xray::rules::DoctorHelp;
use nasiko_xray::schema::{Finding, XrayReport};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

use super::upload::BuildJobPayload;
use super::xray::WayIn;
use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// How long a web upload's files are kept for its owner to choose (decided 2026-12-10).
pub const KEEP_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// How often kept files past their time are looked for.
const SWEEP_EVERY: Duration = Duration::from_secs(10 * 60);

/// Kept files deleted in one sweep, at most.
const SWEEP_BATCH: i64 = 100;

/// Making proposals proves each fix by running X-ray again, so it may take longer than one check.
const PROPOSE_TIME_LIMIT: Duration = Duration::from_secs(60);

/// Opening a GitHub pull request takes a handful of API calls.
const PULL_REQUEST_TIME_LIMIT: Duration = Duration::from_secs(30);

/// Where a report's kept files are in the blob store.
fn source_key(report_id: Uuid) -> String {
    format!("{PRIVATE_KEY_PREFIX}xray-source:{report_id}")
}

// ------------------------------------------------------------ after a check ----

/// Makes and stores the proposals for a source report, and keeps the files when the developer
/// may choose Doctor. Never fails the build: a problem is logged.
pub(crate) async fn after_check(
    state: &AppState,
    report_id: Uuid,
    build_id: Uuid,
    way_in: WayIn,
    dir: &Path,
    context: AnalysisContext,
    report: &XrayReport,
) {
    let proposals = propose(dir.to_path_buf(), report.clone(), context).await;
    if let Err(e) = store_proposals(&state.db, report_id, &proposals).await {
        tracing::error!(%report_id, error = %e, "doctor: could not store the proposals");
        return;
    }
    let from_github =
        way_in == WayIn::Clone && matches!(github_source(&state.db, build_id).await, Ok(Some(_)));
    if keeps_files(way_in, from_github, report, &proposals)
        && let Err(e) = keep_source(state, report_id, dir).await
    {
        tracing::error!(%report_id, error = %e, "doctor: could not keep the upload's files");
    }
}

/// Only a web upload and a GitHub import are fixed on the server, and only when Doctor would have
/// something to do about a problem that stops the agent.
fn keeps_files(
    way_in: WayIn,
    from_github: bool,
    report: &XrayReport,
    proposals: &[Proposal],
) -> bool {
    (way_in == WayIn::Upload || from_github)
        && report.effective_findings().any(Finding::blocks_running)
        && proposals.iter().any(|p| p.kind == DoctorHelp::Fix)
}

async fn propose(dir: PathBuf, report: XrayReport, context: AnalysisContext) -> Vec<Proposal> {
    let task = tokio::task::spawn_blocking(move || doctor::propose(&dir, &report, &context));
    match tokio::time::timeout(PROPOSE_TIME_LIMIT, task).await {
        Ok(Ok(proposals)) => proposals,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "doctor: making the proposals stopped unexpectedly");
            Vec::new()
        }
        Err(_) => {
            tracing::warn!("doctor: making the proposals ran out of time");
            Vec::new()
        }
    }
}

/// Stores steps-only proposals for a report whose agent Doctor cannot change: a pushed or
/// imported image, an external agent. Logged, never returned: the check that called it goes on.
pub(crate) async fn record_guides(
    state: &AppState,
    report_id: Uuid,
    report: &XrayReport,
    context: &AnalysisContext,
) {
    let guides = doctor::guides(report, context);
    if let Err(e) = store_proposals(&state.db, report_id, &guides).await {
        tracing::error!(%report_id, error = %e, "doctor: could not store the steps");
    }
}

fn kind_str(kind: DoctorHelp) -> &'static str {
    match kind {
        DoctorHelp::Fix => "fix",
        DoctorHelp::Draft => "draft",
        DoctorHelp::Guide => "guide",
    }
}

/// Replaces the report's proposals: a retried build job checks its source again.
async fn store_proposals(
    db: &PgPool,
    report_id: Uuid,
    proposals: &[Proposal],
) -> Result<(), sqlx::Error> {
    let mut tx = db.begin().await?;
    sqlx::query("DELETE FROM agent_doctor_proposals WHERE report_id = $1")
        .bind(report_id)
        .execute(&mut *tx)
        .await?;
    for (position, proposal) in proposals.iter().enumerate() {
        let json = serde_json::to_value(proposal).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
        sqlx::query(
            "INSERT INTO agent_doctor_proposals (report_id, position, rule_id, kind, diff, proposal) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(report_id)
        .bind(i32::try_from(position).unwrap_or(i32::MAX))
        .bind(&proposal.rule_id)
        .bind(kind_str(proposal.kind))
        .bind(&proposal.diff)
        .bind(json)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await
}

/// Stores the folder as a gzipped tar under the report's key and sets its time limit.
async fn keep_source(state: &AppState, report_id: Uuid, dir: &Path) -> Result<(), String> {
    let dir = dir.to_path_buf();
    let archive = tokio::task::spawn_blocking(move || gzip(&crate::build::tar_directory(&dir)?))
        .await
        .map_err(|e| format!("archive task: {e}"))??;
    let key = source_key(report_id);
    state
        .oci_storage
        .put_blob(&key, Bytes::from(archive))
        .await
        .map_err(|e| format!("store: {e}"))?;
    sqlx::query(
        "INSERT INTO agent_doctor_kept_sources (report_id, source_key, expires_at) \
         SELECT $1, $2, now() + make_interval(secs => $3) \
         WHERE EXISTS (SELECT 1 FROM agent_xray_reports WHERE id = $1 AND choice IS NULL) \
         ON CONFLICT (report_id) DO UPDATE \
         SET source_key = EXCLUDED.source_key, expires_at = EXCLUDED.expires_at",
    )
    .bind(report_id)
    .bind(&key)
    .bind(KEEP_FOR.as_secs_f64())
    .execute(&state.db)
    .await
    .map_err(|e| format!("record: {e}"))?;
    Ok(())
}

fn gzip(bytes: &[u8]) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(bytes).map_err(|e| format!("gzip: {e}"))?;
    encoder.finish().map_err(|e| format!("gzip: {e}"))
}

// ------------------------------------------------------------------ routes ----

/// `/api/xray/reports/{id}/fixes` and `/api/xray/reports/{id}/choice`, merged into X-ray's own.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/reports/{id}/fixes", get(get_fixes))
        .route("/reports/{id}/choice", post(post_choice))
}

/// What a report's Doctor columns hold.
#[derive(sqlx::FromRow)]
struct ReportRow {
    id: Uuid,
    agent_id: Uuid,
    /// The agent's owner: the only one who may choose how the report is fixed.
    owner_id: Uuid,
    build_id: Option<Uuid>,
    created_at: DateTime<Utc>,
    source_key: Option<String>,
    source_expires_at: Option<DateTime<Utc>>,
    choice: Option<String>,
    chosen_at: Option<DateTime<Utc>>,
    doctor_build_id: Option<Uuid>,
    doctor_diff: Option<String>,
    doctor_pull_request_url: Option<String>,
    doctor_pull_request_error: Option<String>,
}

impl ReportRow {
    fn files_kept(&self) -> bool {
        self.source_key.is_some()
            && self
                .source_expires_at
                .is_some_and(|until| until > Utc::now())
    }
}

/// A superuser may read another user's report, but the choice is the owner's: Doctor rebuilds and
/// redeploys their agent and, for a GitHub import, opens a pull request on their repository.
fn owner_only() -> Response {
    Refusal::new(
        StatusCode::FORBIDDEN,
        "owner_only",
        "only the agent's owner can choose how to fix it",
    )
    .into_response()
}

fn report_not_found() -> Response {
    Refusal::new(
        StatusCode::NOT_FOUND,
        "report_not_found",
        "no such report, or its agent is not yours",
    )
    .into_response()
}

/// The report, for its agent's owner or a superuser only, as for the report itself: proposals
/// quote the agent's source.
async fn report_for(
    state: &AppState,
    claims: &Claims,
    report_id: Uuid,
) -> Result<ReportRow, Response> {
    let row: Option<ReportRow> = sqlx::query_as(
        "SELECT r.id, r.agent_id, a.owner_id, r.build_id, r.created_at, k.source_key, \
                k.expires_at AS source_expires_at, r.choice, r.chosen_at, r.doctor_build_id, \
                r.doctor_diff, r.doctor_pull_request_url, r.doctor_pull_request_error \
         FROM agent_xray_reports r \
         JOIN agents a ON a.id = r.agent_id \
         LEFT JOIN agent_doctor_kept_sources k ON k.report_id = r.id \
         WHERE r.id = $1",
    )
    .bind(report_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| Refusal::internal("doctor: read the report", e).into_response())?;
    match row {
        Some(row) if crate::acl::can_manage_agent(state, claims, row.agent_id).await => Ok(row),
        _ => Err(report_not_found()),
    }
}

/// One stored proposal, as the API returns it.
#[derive(Serialize)]
struct StoredProposal {
    id: Uuid,
    /// `offered`, `accepted` or `rejected`.
    status: String,
    #[serde(flatten)]
    proposal: Proposal,
}

/// `GET /api/xray/reports/{id}/fixes`.
#[derive(Serialize)]
struct Fixes {
    report_id: Uuid,
    /// `doctor` or `manual`, once chosen.
    choice: Option<String>,
    chosen_at: Option<DateTime<Utc>>,
    /// Doctor can still be chosen: the files are kept and nothing was chosen yet.
    can_choose_doctor: bool,
    /// Until when the files are kept.
    kept_until: Option<DateTime<Utc>>,
    /// The build Doctor queued.
    doctor_build_id: Option<Uuid>,
    /// Every change Doctor made, as one unified diff for `git apply`.
    patch: Option<String>,
    /// A GitHub import's pull request with the change, or why it could not be opened.
    pull_request_url: Option<String>,
    pull_request_error: Option<String>,
    proposals: Vec<StoredProposal>,
}

async fn get_fixes(
    State(state): State<AppState>,
    claims: Claims,
    UrlPath(report_id): UrlPath<Uuid>,
) -> Response {
    let report = match report_for(&state, &claims, report_id).await {
        Ok(report) => report,
        Err(refused) => return refused,
    };
    let rows: Vec<(Uuid, String, serde_json::Value)> = match sqlx::query_as(
        "SELECT id, status, proposal FROM agent_doctor_proposals \
         WHERE report_id = $1 ORDER BY position",
    )
    .bind(report_id)
    .fetch_all(&state.db)
    .await
    {
        Ok(rows) => rows,
        Err(e) => return Refusal::internal("doctor: read the proposals", e).into_response(),
    };
    let proposals = rows
        .into_iter()
        .filter_map(|(id, status, json)| {
            let proposal = serde_json::from_value(json).ok()?;
            Some(StoredProposal {
                id,
                status,
                proposal,
            })
        })
        .collect();
    data(
        StatusCode::OK,
        Fixes {
            report_id,
            can_choose_doctor: claims.user_uuid().ok() == Some(report.owner_id)
                && report.choice.is_none()
                && report.files_kept(),
            kept_until: report
                .files_kept()
                .then_some(report.source_expires_at)
                .flatten(),
            choice: report.choice,
            chosen_at: report.chosen_at,
            doctor_build_id: report.doctor_build_id,
            patch: report.doctor_diff,
            pull_request_url: report.doctor_pull_request_url,
            pull_request_error: report.doctor_pull_request_error,
            proposals,
        },
    )
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Choice {
    Doctor,
    Manual,
}

#[derive(Deserialize)]
struct ChoiceBody {
    choice: Choice,
}

/// What choosing Doctor started.
#[derive(Serialize)]
struct DoctorStarted {
    build_id: Uuid,
    /// The version the fixed agent is built as: the upload's own, or the next free one when the
    /// upload's version was already deployed.
    version: String,
    changed_files: Vec<String>,
    patch: String,
    /// For a GitHub import: the pull request with the change, or why it could not be opened. The
    /// rebuild is queued either way.
    #[serde(skip_serializing_if = "Option::is_none")]
    pull_request_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pull_request_error: Option<String>,
}

/// `POST /api/xray/reports/{id}/choice` with `{"choice": "doctor" | "manual"}`. Once per report.
async fn post_choice(
    State(state): State<AppState>,
    claims: Claims,
    UrlPath(report_id): UrlPath<Uuid>,
    Json(body): Json<ChoiceBody>,
) -> Response {
    let report = match report_for(&state, &claims, report_id).await {
        Ok(report) => report,
        Err(refused) => return refused,
    };
    let Ok(chooser) = claims.user_uuid() else {
        return report_not_found();
    };
    if chooser != report.owner_id {
        return owner_only();
    }
    if report.choice.is_some() {
        return already_chosen();
    }
    match body.choice {
        Choice::Manual => choose_manual(&state, &report, chooser).await,
        Choice::Doctor => choose_doctor(&state, &report, chooser).await,
    }
}

fn already_chosen() -> Response {
    Refusal::new(
        StatusCode::CONFLICT,
        "already_chosen",
        "a choice was already made for this report",
    )
    .into_response()
}

async fn choose_manual(state: &AppState, report: &ReportRow, chooser: Uuid) -> Response {
    let kept = match record_manual(&state.db, report.id, chooser).await {
        Ok(Some(kept)) => kept,
        Ok(None) => return already_chosen(),
        Err(e) => return Refusal::internal("doctor: record the choice", e).into_response(),
    };
    decide_fixes(&state.db, report.id, chooser, &[]).await;
    if let Some(key) = kept {
        delete_kept(state, &key).await;
    }
    data(StatusCode::OK, serde_json::json!({ "choice": "manual" }))
}

/// Records `manual` and forgets the kept files. `None` when a choice was already made; otherwise
/// the key of the files to delete, if any were kept.
async fn record_manual(
    db: &PgPool,
    report_id: Uuid,
    chooser: Uuid,
) -> Result<Option<Option<String>>, sqlx::Error> {
    let mut tx = db.begin().await?;
    let chosen = sqlx::query(
        "UPDATE agent_xray_reports SET choice = 'manual', chosen_by = $2, chosen_at = now() \
         WHERE id = $1 AND choice IS NULL",
    )
    .bind(report_id)
    .bind(chooser)
    .execute(&mut *tx)
    .await?;
    if chosen.rows_affected() == 0 {
        return Ok(None);
    }
    let kept: Option<String> = sqlx::query_scalar(
        "DELETE FROM agent_doctor_kept_sources WHERE report_id = $1 RETURNING source_key",
    )
    .bind(report_id)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some(kept))
}

/// Why choosing Doctor did not go through, after the choice was claimed.
enum DoctorFailed {
    /// The developer's own situation: told as it is.
    Refused(Refusal),
    Internal(String),
}

async fn choose_doctor(state: &AppState, report: &ReportRow, chooser: Uuid) -> Response {
    if !report.files_kept() {
        return files_gone();
    }
    // A newer version replaced this one: fixing the old files would deploy them over it.
    match newer_version_exists(&state.db, report).await {
        Ok(false) => {}
        Ok(true) => {
            return Refusal::new(
                StatusCode::CONFLICT,
                "newer_version",
                "a newer version of this agent replaced this one",
            )
            .into_response();
        }
        Err(e) => return Refusal::internal("doctor: read newer reports", e).into_response(),
    }
    let claimed: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(
        "UPDATE agent_xray_reports r SET choice = 'doctor', chosen_by = $2, chosen_at = now() \
         FROM agent_doctor_kept_sources k \
         WHERE r.id = $1 AND r.choice IS NULL AND k.report_id = r.id AND k.expires_at > now() \
         RETURNING k.source_key",
    )
    .bind(report.id)
    .bind(chooser)
    .fetch_optional(&state.db)
    .await;
    let key = match claimed {
        Ok(Some(key)) => key,
        Ok(None) => return already_chosen(),
        Err(e) => return Refusal::internal("doctor: record the choice", e).into_response(),
    };
    match run_doctor(state, report, &key, chooser).await {
        Ok((started, run)) => {
            finish_doctor(state, report.id, chooser, &started, &run).await;
            delete_kept(state, &key).await;
            data(StatusCode::ACCEPTED, started)
        }
        Err(failed) => {
            // Undone, so the developer can try again or fix it themselves.
            if let Err(e) = sqlx::query(
                "UPDATE agent_xray_reports SET choice = NULL, chosen_by = NULL, chosen_at = NULL \
                 WHERE id = $1 AND choice = 'doctor' AND doctor_build_id IS NULL",
            )
            .bind(report.id)
            .execute(&state.db)
            .await
            {
                tracing::error!(report_id = %report.id, error = %e, "doctor: could not undo the choice");
            }
            match failed {
                DoctorFailed::Refused(refusal) => refusal.into_response(),
                DoctorFailed::Internal(e) => {
                    Refusal::internal("doctor: fix and rebuild", e).into_response()
                }
            }
        }
    }
}

fn files_gone() -> Response {
    gone_refusal().into_response()
}

/// The agent has a version newer than the report's: any later report, however it arrived (source,
/// or an image by `nasiko push` or a deploy, which has no build), except a re-check, which reads
/// again the image already deployed.
async fn newer_version_exists(db: &PgPool, report: &ReportRow) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM agent_xray_reports \
                        WHERE agent_id = $1 AND created_at > $2 AND id <> $3 AND way_in <> $4)",
    )
    .bind(report.agent_id)
    .bind(report.created_at)
    .bind(report.id)
    .bind(WayIn::Recheck.as_str())
    .fetch_one(db)
    .await
}

/// What the fixed files are rebuilt with: the original build's owner, ports, env and storage.
struct Rebuild {
    owner_id: Uuid,
    name: String,
    ports: Vec<u16>,
    /// The caller's own env, sealed for the owner (`upload::seal_job_env`).
    env: HashMap<String, String>,
    env_encrypted: bool,
    writable: bool,
    writable_path: Option<String>,
    workload_kind: String,
}

/// The rebuild of the build `build_id`, from the job that built it: a web upload carries all of
/// it; a GitHub import carries its owner, ports and env, and the agent row its storage and kind.
async fn rebuild_of(
    db: &PgPool,
    agent_id: Uuid,
    build_id: Uuid,
) -> Result<Option<Rebuild>, sqlx::Error> {
    let payload: Option<serde_json::Value> = sqlx::query_scalar(
        "SELECT payload FROM build_jobs \
         WHERE payload->>'kind' IN ('Upload', 'GithubClone') AND payload->>'build_id' = $1 \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(build_id.to_string())
    .fetch_optional(db)
    .await?;
    let Some(job) = payload.and_then(|p| serde_json::from_value::<BuildJobPayload>(p).ok()) else {
        return Ok(None);
    };
    match job {
        BuildJobPayload::Upload {
            owner_id,
            name,
            ports,
            env,
            env_encrypted,
            writable,
            writable_path,
            workload_kind,
            ..
        } => Ok(Some(Rebuild {
            owner_id,
            name,
            ports,
            env,
            env_encrypted,
            writable,
            writable_path,
            workload_kind,
        })),
        BuildJobPayload::GithubClone {
            owner_id,
            name,
            ports,
            env,
            ..
        } => {
            let stored: Option<(bool, Option<String>, String)> = sqlx::query_as(
                "SELECT writable, writable_path, workload_kind FROM agents WHERE id = $1",
            )
            .bind(agent_id)
            .fetch_optional(db)
            .await?;
            let (writable, writable_path, workload_kind) =
                stored.unwrap_or((false, None, String::new()));
            Ok(Some(Rebuild {
                owner_id,
                name,
                ports,
                env: super::upload::seal_job_env(owner_id, env),
                env_encrypted: true,
                writable,
                writable_path,
                workload_kind,
            }))
        }
        _ => Ok(None),
    }
}

/// Where a GitHub import's files came from (`upload::execute_github_clone_and_deploy`).
#[derive(Debug, Clone, sqlx::FromRow)]
struct GithubSource {
    repo: String,
    branch: String,
    base_sha: String,
}

async fn github_source(db: &PgPool, build_id: Uuid) -> Result<Option<GithubSource>, sqlx::Error> {
    sqlx::query_as(
        "SELECT repo, branch, base_sha FROM agent_doctor_github_sources WHERE build_id = $1",
    )
    .bind(build_id)
    .fetch_optional(db)
    .await
}

/// The fixed files: the diff, the archive to rebuild from, and each changed file's new content.
struct Fixed {
    run: DoctorRun,
    zip: Vec<u8>,
    files: Vec<FileChange>,
}

/// Fixes the kept files in a private folder and queues a normal upload build from them; for a
/// GitHub import, then opens the pull request with the chooser's own GitHub connection, never
/// anyone else's.
async fn run_doctor(
    state: &AppState,
    report: &ReportRow,
    key: &str,
    chooser: Uuid,
) -> Result<(DoctorStarted, DoctorRun), DoctorFailed> {
    let build_id = report
        .build_id
        .ok_or_else(|| DoctorFailed::Internal("the report has no build".into()))?;
    let rebuild = rebuild_of(&state.db, report.agent_id, build_id)
        .await
        .map_err(|e| DoctorFailed::Internal(e.to_string()))?
        .ok_or_else(|| DoctorFailed::Internal("the build's job is not recorded".into()))?;
    let github = github_source(&state.db, build_id)
        .await
        .map_err(|e| DoctorFailed::Internal(e.to_string()))?;
    let context = super::xray::deploy_context(
        state,
        report.agent_id,
        rebuild.env.keys().cloned().collect(),
        rebuild.ports.clone(),
    )
    .await;

    let archive = match state.oci_storage.get_blob(key).await {
        Ok(archive) => archive,
        Err(BlobStoreError::NotFound(_)) => return Err(DoctorFailed::Refused(gone_refusal())),
        Err(e) => return Err(DoctorFailed::Internal(e.to_string())),
    };
    let work = std::env::temp_dir().join(format!("nasiko-doctor-fix-{}", Uuid::new_v4()));
    let fixing = work.clone();
    let task = tokio::task::spawn_blocking(move || -> Result<Fixed, String> {
        crate::build::extract_tar_gzip(&archive, &fixing)?;
        let run = doctor::fix_all(&fixing, &context).map_err(|e| e.to_string())?;
        let zip = crate::build::zip_directory(&fixing)?;
        let files = run
            .changed_files
            .iter()
            .map(|path| {
                std::fs::read_to_string(fixing.join(path))
                    .map(|content| FileChange {
                        path: path.clone(),
                        content,
                    })
                    .map_err(|e| format!("read {path}: {e}"))
            })
            .collect::<Result<_, _>>()?;
        Ok(Fixed { run, zip, files })
    });
    let fixed = tokio::time::timeout(PROPOSE_TIME_LIMIT, task).await;
    // On a time-out the task may still be writing; the folder is removed either way.
    let _ = tokio::fs::remove_dir_all(&work).await;
    let Fixed { run, zip, files } = fixed
        .map_err(|_| DoctorFailed::Internal("fixing ran out of time".into()))?
        .map_err(|e| DoctorFailed::Internal(e.to_string()))?
        .map_err(DoctorFailed::Internal)?;
    if run.fixed.is_empty() {
        return Err(DoctorFailed::Refused(Refusal::new(
            StatusCode::CONFLICT,
            "nothing_to_fix",
            "Doctor has no fix it can prove for these files",
        )));
    }
    let (new_build, version) = queue_rebuild(state, report.agent_id, build_id, rebuild, zip)
        .await
        .map_err(DoctorFailed::Internal)?;
    let (pull_request_url, pull_request_error) = match github {
        Some(source) => {
            let change = pull_request_for(&source, report.id, &run, files, &version);
            match open_pull_request(state, chooser, &change).await {
                Ok(url) => (Some(url), None),
                Err(reason) => {
                    tracing::warn!(report_id = %report.id, repo = %source.repo, %reason, "doctor: could not open the pull request");
                    (None, Some(reason))
                }
            }
        }
        None => (None, None),
    };
    Ok((
        DoctorStarted {
            build_id: new_build,
            version,
            changed_files: run.changed_files.clone(),
            patch: run.diff.clone(),
            pull_request_url,
            pull_request_error,
        },
        run,
    ))
}

/// The pull request for a fixed GitHub import: the fixed files committed on a branch named for the
/// report, from the commit the import cloned, into the branch it cloned.
fn pull_request_for(
    source: &GithubSource,
    report_id: Uuid,
    run: &DoctorRun,
    files: Vec<FileChange>,
    version: &str,
) -> PullRequest {
    let fixes: Vec<String> = run
        .fixed
        .iter()
        .map(|proposal| {
            let message = nasiko_xray::rules::rule(&proposal.rule_id)
                .map_or(proposal.rule_id.as_str(), |spec| spec.message);
            match &proposal.location {
                Some(at) => format!("- {message} (`{}:{}`)", at.file, at.line),
                None => format!("- {message}"),
            }
        })
        .collect();
    let count = run.fixed.len();
    let problems = if count == 1 { "problem" } else { "problems" };
    let title = format!("Fix {count} {problems} Nasiko Agent X-ray found");
    PullRequest {
        repo: source.repo.clone(),
        base_branch: source.branch.clone(),
        base_sha: source.base_sha.clone(),
        head_branch: format!("nasiko-doctor/{}", &report_id.simple().to_string()[..12]),
        commit_message: format!("{title}\n\n{}", fixes.join("\n")),
        body: format!(
            "Agent X-ray found {count} {problems} that stop this agent from running on Nasiko, and \
             Doctor fixed them. Nasiko built and deployed the fixed files as version {version}.\n\n\
             {}\n\nThis branch starts at {}, the commit Nasiko imported.",
            fixes.join("\n"),
            source.base_sha
        ),
        title,
        files,
    }
}

/// Opens `change` as the person who chose Doctor (the agent's owner), with their own GitHub
/// connection. The reason when it could not be.
async fn open_pull_request(
    state: &AppState,
    chooser: Uuid,
    change: &PullRequest,
) -> Result<String, String> {
    let github = state
        .github_svc
        .as_ref()
        .ok_or("GitHub is not configured on this server")?;
    let token = super::upload::github_token_of(&state.db, chooser)
        .await
        .ok_or("the agent's owner has not connected GitHub")?;
    tokio::time::timeout(
        PULL_REQUEST_TIME_LIMIT,
        github.open_pull_request(&token, change),
    )
    .await
    .map_err(|_| "GitHub did not answer in time".to_string())?
    .map_err(|e| e.to_string())
}

fn gone_refusal() -> Refusal {
    Refusal::new(
        StatusCode::GONE,
        "files_gone",
        "the upload's files are kept for 24 hours and are gone now; upload again",
    )
}

/// Queues the fixed files as an upload of the same agent, as `POST /api/agents/upload` does: the
/// agent marked deploying, a build record, a build job. The version is the upload's own, or the
/// next free one when it is already in the agent's history.
async fn queue_rebuild(
    state: &AppState,
    agent_id: Uuid,
    original_build: Uuid,
    rebuild: Rebuild,
    zip: Vec<u8>,
) -> Result<(Uuid, String), String> {
    let Rebuild {
        owner_id,
        name,
        ports,
        env,
        env_encrypted,
        writable,
        writable_path,
        workload_kind,
    } = rebuild;
    let db = &state.db;
    let uploaded: String = sqlx::query_scalar("SELECT version_tag FROM agent_builds WHERE id = $1")
        .bind(original_build)
        .fetch_one(db)
        .await
        .map_err(|e| format!("read the upload's version: {e}"))?;
    let taken: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_versions WHERE agent_id = $1 AND version = $2)",
    )
    .bind(agent_id)
    .bind(&uploaded)
    .fetch_one(db)
    .await
    .map_err(|e| format!("read the version history: {e}"))?;
    let version = if taken {
        super::upload::suggest_next_version(db, agent_id, &uploaded).await
    } else {
        uploaded
    };
    let image_tag = crate::agents::build_image_tag(
        &state.config.agent_image_registry,
        owner_id,
        &name,
        &version,
    );

    let mut tx = db.begin().await.map_err(|e| e.to_string())?;
    let prior: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT version, image, status FROM agents WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
    )
    .bind(agent_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let Some((prior_version, prior_image, prior_status)) = prior else {
        return Err("the agent was deleted".into());
    };
    sqlx::query(
        "UPDATE agents SET version = $2, image = $3, status = 'deploying', updated_at = now() \
         WHERE id = $1",
    )
    .bind(agent_id)
    .bind(&version)
    .bind(&image_tag)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let build_id: Uuid = sqlx::query_scalar(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference) VALUES ($1, $2, $3) \
         RETURNING id",
    )
    .bind(agent_id)
    .bind(&version)
    .bind(&image_tag)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;

    let folder = std::env::temp_dir().join(format!("nasiko-doctor-{build_id}"));
    let zip_path = folder.join("source.zip");
    tokio::fs::create_dir_all(&folder)
        .await
        .map_err(|e| format!("write the fixed files: {e}"))?;
    tokio::fs::write(&zip_path, zip)
        .await
        .map_err(|e| format!("write the fixed files: {e}"))?;

    let upload_id = build_id.to_string();
    let payload = BuildJobPayload::Upload {
        build_id,
        agent_id,
        owner_id,
        upload_id: upload_id.clone(),
        name: name.clone(),
        zip_path: zip_path.to_string_lossy().into_owned(),
        image_tag,
        ports,
        env,
        env_encrypted,
        writable,
        writable_path,
        workload_kind,
        prior_version: Some(prior_version),
        prior_image,
        prior_status: Some(prior_status),
    };
    let payload = serde_json::to_value(&payload).map_err(|e| e.to_string())?;
    let queued =
        sqlx::query("INSERT INTO build_jobs (agent_id, owner_id, payload) VALUES ($1, $2, $3)")
            .bind(agent_id)
            .bind(owner_id)
            .bind(payload)
            .execute(&mut *tx)
            .await;
    if let Err(e) = queued {
        let _ = tokio::fs::remove_dir_all(&folder).await;
        return Err(e.to_string());
    }
    if let Err(e) = tx.commit().await {
        let _ = tokio::fs::remove_dir_all(&folder).await;
        return Err(e.to_string());
    }
    state.wake_build_worker().await;
    super::utils::set_upload_status(
        db,
        &upload_id,
        &name,
        owner_id,
        "initiated",
        Some(agent_id),
        None,
    )
    .await;
    Ok((build_id, version))
}

/// Records what Doctor did on the report and its proposals. Logged, not returned: the build is
/// already queued.
async fn finish_doctor(
    state: &AppState,
    report_id: Uuid,
    chooser: Uuid,
    started: &DoctorStarted,
    run: &DoctorRun,
) {
    let recorded = sqlx::query(
        "WITH gone AS (DELETE FROM agent_doctor_kept_sources WHERE report_id = $1) \
         UPDATE agent_xray_reports SET doctor_build_id = $2, doctor_diff = $3, \
             doctor_pull_request_url = $4, doctor_pull_request_error = $5 \
         WHERE id = $1",
    )
    .bind(report_id)
    .bind(started.build_id)
    .bind(&started.patch)
    .bind(&started.pull_request_url)
    .bind(&started.pull_request_error)
    .execute(&state.db)
    .await;
    if let Err(e) = recorded {
        tracing::error!(%report_id, error = %e, "doctor: could not record the rebuild");
    }
    decide_fixes(&state.db, report_id, chooser, &run.fixed).await;
}

/// Marks the report's fix proposals: the ones Doctor applied (by rule and finding) accepted, the
/// rest rejected.
async fn decide_fixes(db: &PgPool, report_id: Uuid, chooser: Uuid, applied: &[Proposal]) {
    let rules: Vec<&str> = applied.iter().map(|p| p.rule_id.as_str()).collect();
    let details: Vec<&str> = applied.iter().map(|p| p.detail.as_str()).collect();
    if let Err(e) = sqlx::query(
        "UPDATE agent_doctor_proposals p \
         SET status = CASE WHEN EXISTS ( \
                 SELECT 1 FROM unnest($3::text[], $4::text[]) AS a(rule_id, detail) \
                 WHERE a.rule_id = p.rule_id AND a.detail = p.proposal->>'detail') \
             THEN 'accepted' ELSE 'rejected' END, \
             decided_by = $2, decided_at = now() \
         WHERE p.report_id = $1 AND p.kind = 'fix' AND p.status = 'offered'",
    )
    .bind(report_id)
    .bind(chooser)
    .bind(&rules)
    .bind(&details)
    .execute(db)
    .await
    {
        tracing::error!(%report_id, error = %e, "doctor: could not record the proposals' outcome");
    }
}

async fn delete_kept(state: &AppState, key: &str) {
    match state.oci_storage.delete_blob(key).await {
        Ok(()) | Err(BlobStoreError::NotFound(_)) => {}
        Err(e) => tracing::warn!(key, error = %e, "doctor: could not delete kept files"),
    }
}

// ------------------------------------------------------------------- sweep ----

/// The lock the sweeper's leader holds.
pub const SWEEP_LOCK: nasiko_leader::LockKey =
    nasiko_leader::LockKey::named("server.xray_doctor_sweep");

/// Deletes kept files past their time, on one replica, forever. Spawned at startup whether or not
/// X-ray is on: files kept while it was on still have to go when it is turned off.
pub async fn run_sweeper(state: AppState) {
    nasiko_leader::every(state.db.clone(), SWEEP_LOCK, SWEEP_EVERY, || async {
        match sweep_once(&state.db, state.oci_storage.as_ref()).await {
            Ok(0) => {}
            Ok(deleted) => {
                tracing::info!(deleted, "doctor: deleted kept upload files past their time")
            }
            Err(e) => tracing::warn!(error = %e, "doctor: sweep of kept files skipped"),
        }
    })
    .await;
}

/// One pass. The files go first and the row after, so a failed delete is tried again next time.
pub async fn sweep_once(
    db: &PgPool,
    storage: &dyn nasiko_runtime::BlobStore,
) -> Result<usize, sqlx::Error> {
    let expired: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT report_id, source_key FROM agent_doctor_kept_sources \
         WHERE expires_at <= now() ORDER BY expires_at LIMIT $1",
    )
    .bind(SWEEP_BATCH)
    .fetch_all(db)
    .await?;
    let mut deleted = 0;
    for (report_id, key) in expired {
        match storage.delete_blob(&key).await {
            Ok(()) | Err(BlobStoreError::NotFound(_)) => {}
            Err(e) => {
                tracing::warn!(%report_id, error = %e, "doctor: could not delete kept files");
                continue;
            }
        }
        sqlx::query(
            "DELETE FROM agent_doctor_kept_sources WHERE report_id = $1 AND source_key = $2",
        )
        .bind(report_id)
        .bind(&key)
        .execute(db)
        .await?;
        deleted += 1;
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kept_files_live_under_the_private_prefix() {
        let key = source_key(Uuid::nil());
        assert!(key.starts_with(PRIVATE_KEY_PREFIX), "{key}");
    }

    fn run_with(fixed: Vec<Proposal>) -> DoctorRun {
        DoctorRun {
            fixed,
            changed_files: vec!["main.py".into()],
            diff: String::new(),
        }
    }

    fn proposal(rule_id: &str, line: u32) -> Proposal {
        Proposal {
            rule_id: rule_id.into(),
            kind: DoctorHelp::Fix,
            detail: "seen".into(),
            location: Some(nasiko_xray::schema::Location {
                file: "main.py".into(),
                line,
                start_byte: 0,
                end_byte: 0,
                snippet: String::new(),
            }),
            edits: Vec::new(),
            diff: None,
            steps: Vec::new(),
        }
    }

    /// The branch starts at the cloned commit, is proposed for the cloned branch, and the text
    /// names every fix by its rule's message and place.
    #[test]
    fn the_pull_request_starts_at_the_cloned_commit_and_names_each_fix() {
        let source = GithubSource {
            repo: "acme/agent".into(),
            branch: "main".into(),
            base_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        };
        let run = run_with(vec![
            proposal(nasiko_xray::rules::id::BINDS_LOCALHOST_ONLY, 3),
            proposal(nasiko_xray::rules::id::PORT_MISMATCH, 3),
        ]);
        let files = vec![FileChange {
            path: "main.py".into(),
            content: "fixed".into(),
        }];
        let report = Uuid::parse_str("12345678-9abc-4def-8123-456789abcdef").unwrap();
        let change = pull_request_for(&source, report, &run, files.clone(), "1.0.1");
        assert_eq!(change.base_sha, source.base_sha);
        assert_eq!(change.base_branch, "main");
        assert_eq!(change.head_branch, "nasiko-doctor/123456789abc");
        assert_eq!(change.files, files);
        assert_eq!(change.title, "Fix 2 problems Nasiko Agent X-ray found");
        assert!(
            change.body.contains("Listen on 0.0.0.0. (`main.py:3`)"),
            "{}",
            change.body
        );
        assert!(change.body.contains("version 1.0.1"), "{}", change.body);
        assert!(change.commit_message.starts_with(&change.title));
    }

    /// An agent X-ray finds blocking problems in, with the proposals Doctor makes for it.
    fn broken_agent() -> (XrayReport, Vec<Proposal>) {
        let dir = std::env::temp_dir().join(format!("doctor-keeps-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("main.py"),
            "import uvicorn\nuvicorn.run(app, host=\"127.0.0.1\", port=8000)\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("Dockerfile"),
            "FROM python:3.12\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        let context = AnalysisContext::local();
        let report = nasiko_xray::analyze(&dir, &context);
        let proposals = doctor::propose(&dir, &report, &context);
        let _ = std::fs::remove_dir_all(&dir);
        (report, proposals)
    }

    /// Files are kept only where Doctor can fix them on the server: a web upload or a GitHub
    /// import. Another clone (the catalog's) has nothing to send a fix back to.
    #[test]
    fn a_web_upload_and_a_github_import_keep_their_files_and_nothing_else_does() {
        let (report, proposals) = broken_agent();
        assert!(keeps_files(WayIn::Upload, false, &report, &proposals));
        assert!(keeps_files(WayIn::Clone, true, &report, &proposals));
        assert!(!keeps_files(WayIn::Clone, false, &report, &proposals));
        assert!(!keeps_files(WayIn::Push, false, &report, &proposals));
        assert!(!keeps_files(WayIn::Catalog, false, &report, &proposals));
        assert!(!keeps_files(WayIn::Upload, false, &report, &[]));
    }

    #[test]
    fn kind_names_match_the_table() {
        assert_eq!(kind_str(DoctorHelp::Fix), "fix");
        assert_eq!(kind_str(DoctorHelp::Draft), "draft");
        assert_eq!(kind_str(DoctorHelp::Guide), "guide");
    }
}
