//! Agent X-ray in the server (PRD 009): checks an agent's source against what the platform will
//! give it, before the image is built, and keeps the report.
//!
//! [`check_source`] is the one entry point. Every source way in calls it once the source is
//! unpacked and before the image build, so the report exists before the build does. It hands back
//! Doctor's part of the check ([`DoctorWork`]), which the way in runs alongside its image build
//! while the source is still on disk, so the build never waits for Doctor: the build
//! worker for a zip upload, a clone or GitHub import (`upload.rs`), a source update (`update.rs`)
//! and a build without deploy (`build/routes.rs`), and the catalog's own import of a zip, a
//! repository or a registry source artifact (`catalog/import.rs`). In the worker the check stays
//! off the upload request, so the upload answers as fast as before. An agent that arrives as an
//! image is checked by [`super::xray_image`], and an external agent by [`record_external`]; both
//! store through [`record`].
//!
//! After a deploy of that build, [`spawn_live_check`] knocks on the running agent and folds what
//! it saw into the same report: whether it answers where the platform routes, how long it took
//! to start, and whether it serves a card with skills. It sends no message and spends no tokens.
//!
//! Every stored report, and every live check added to one, is handed to the [`ReportAudit`] seam
//! on `AppState`. The open-source wiring records nothing; an edition with an audit trail
//! replaces it at its composition root.
//!
//! X-ray never fails a build, and the only wait it adds before one is the check itself: well under
//! a second for an agent's source, and at most [`TIME_LIMIT`] for a pathological one. The check
//! runs on the blocking pool; an error or a timeout stores a report that says so, and a failure to
//! store is logged. Doctor's proposals, and keeping an upload's files, run beside the build. Both editions run this code: the EE server is the OSS app plus extras, and its build
//! jobs are the same ones.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::Router;
use axum::extract::{Path as UrlPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use nasiko_runtime::ContainerId;
use nasiko_xray::schema::{Attestation, StartupTime, XrayReport};
use nasiko_xray::{AnalysisContext, analyze, apply_attestation, render, rules};
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// How long a check may run. Reading an agent's source takes well under a second; this bounds a
/// pathological upload. The blocking thread cannot be stopped, so on a timeout it finishes on
/// its own and its result is dropped.
pub const TIME_LIMIT: Duration = Duration::from_secs(30);

/// How the source reached the platform, as stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WayIn {
    /// A zip uploaded through `POST /api/agents/upload`.
    Upload,
    /// A repository archive: the catalog clone and the GitHub import.
    Clone,
    /// A zip imported from the catalog (`POST /api/import/upload`). Built inside the request, with
    /// no queued build job, so Doctor cannot rebuild it and keeps none of its files.
    Catalog,
    /// New source for an existing agent (`POST /api/agents/{id}/update`).
    Update,
    /// A source artifact imported from a registry (`catalog/import.rs::import_registry`).
    Registry,
    /// An image built from source without a deploy (`POST /api/builds`).
    Build,
    /// An image pushed to the platform's registry and registered (`nasiko push`,
    /// `POST /api/agents`).
    Push,
    /// A seed or internal agent the platform deploys at startup.
    Seed,
    /// An image deployed by name (`POST /api/containers`, `nasiko deploy`).
    Deploy,
    /// An agent that runs elsewhere: only what the platform saw at its address.
    External,
    /// A deployed agent's image, checked again because the rules changed (`xray_recheck`).
    Recheck,
}

impl WayIn {
    pub fn as_str(self) -> &'static str {
        match self {
            WayIn::Upload => "upload",
            WayIn::Clone => "clone",
            WayIn::Catalog => "catalog",
            WayIn::Update => "update",
            WayIn::Registry => "registry",
            WayIn::Build => "build",
            WayIn::Push => "push",
            WayIn::Seed => "seed",
            WayIn::Deploy => "deploy",
            WayIn::External => "external",
            WayIn::Recheck => "recheck",
        }
    }
}

/// One check of unpacked source.
pub struct SourceCheck<'a> {
    pub agent_id: Uuid,
    pub build_id: Uuid,
    /// Who sent the source; `None` for a queued build that did not record it.
    pub actor_id: Option<Uuid>,
    pub way_in: WayIn,
    /// The source's root: where its Dockerfile is.
    pub source_dir: &'a Path,
    /// The names of the upload's own `env` field. Its values are never read.
    pub caller_env_names: Vec<String>,
    /// The ports the deploy will route to; empty means the platform default.
    pub ports: Vec<u16>,
}

/// Checks the source and stores the report, and returns Doctor's part, still to run. Never fails:
/// the build goes on whatever happens. Does nothing while `XRAY_ENABLED` is off.
pub async fn check_source<'a>(state: &'a AppState, check: SourceCheck<'a>) -> DoctorWork<'a> {
    if !state.config.xray_enabled {
        return DoctorWork(None);
    }
    let context = deploy_context(state, check.agent_id, check.caller_env_names, check.ports).await;
    let outcome = run(check.source_dir.to_path_buf(), context.clone()).await;
    let report_id = record(
        state,
        Checked {
            agent_id: check.agent_id,
            build_id: Some(check.build_id),
            actor_id: check.actor_id,
            way_in: check.way_in,
            kind: CheckKind::Source,
        },
        &outcome,
    )
    .await;
    match (report_id, outcome) {
        (Some(report_id), Outcome::Finished(report)) => DoctorWork(Some(DoctorInput {
            state,
            report_id,
            build_id: check.build_id,
            way_in: check.way_in,
            source_dir: check.source_dir,
            context,
            report,
        })),
        _ => DoctorWork(None),
    }
}

/// Doctor's part of a source check: its proposals, and for an upload it may fix, the kept files.
/// It reads the source folder, so the way in runs it with [`Self::alongside`] around its image
/// build, before the folder is removed.
#[must_use = "Doctor makes no proposals unless this is run"]
pub struct DoctorWork<'a>(Option<DoctorInput<'a>>);

struct DoctorInput<'a> {
    state: &'a AppState,
    report_id: Uuid,
    build_id: Uuid,
    way_in: WayIn,
    source_dir: &'a Path,
    context: AnalysisContext,
    report: Box<XrayReport>,
}

impl DoctorWork<'_> {
    /// Runs Doctor while `build` runs, and returns `build`'s result once both are done. The build
    /// never waits for Doctor; only the caller's return does, so the folder outlives Doctor.
    pub async fn alongside<T>(self, build: impl std::future::Future<Output = T>) -> T {
        let (built, ()) = tokio::join!(build, self.run());
        built
    }

    async fn run(self) {
        let Some(input) = self.0 else {
            return;
        };
        super::doctor::after_check(
            input.state,
            input.report_id,
            input.build_id,
            input.way_in,
            input.source_dir,
            input.context,
            &input.report,
        )
        .await;
    }
}

/// Who and what a stored outcome is about.
pub(crate) struct Checked {
    pub agent_id: Uuid,
    pub build_id: Option<Uuid>,
    pub actor_id: Option<Uuid>,
    pub way_in: WayIn,
    pub kind: CheckKind,
}

/// Stores an outcome and hands it to the audit seam. `None` when it could not be stored, which
/// is logged: X-ray never fails the way in that called it.
pub(crate) async fn record(state: &AppState, checked: Checked, outcome: &Outcome) -> Option<Uuid> {
    let stored = store(
        &state.db,
        checked.agent_id,
        checked.build_id,
        checked.way_in,
        outcome,
    )
    .await;
    let report_id = match stored {
        Ok(report_id) => report_id,
        Err(e) => {
            tracing::error!(
                agent_id = %checked.agent_id,
                build_id = ?checked.build_id,
                way_in = checked.way_in.as_str(),
                error = %e,
                "agent x-ray: could not store the report"
            );
            return None;
        }
    };
    let (report, error) = match outcome {
        Outcome::Finished(report) => (Some(report.as_ref()), None),
        Outcome::Failed(reason) => (None, Some(reason.clone())),
    };
    let event = ReportStored {
        report_id,
        agent_id: checked.agent_id,
        build_id: checked.build_id,
        actor_id: checked.actor_id,
        check: checked.kind,
        way_in: checked.way_in.as_str().to_string(),
        error,
        ..ReportStored::summarize(report)
    };
    state.xray_audit.report_stored(&state.db, &event).await;
    Some(report_id)
}

/// What registering or syncing an external agent saw: the card it read, and whether the endpoint
/// the card names answered.
pub(crate) struct Seen<'a> {
    pub reachable: bool,
    pub endpoint: String,
    pub card: &'a serde_json::Value,
}

/// Records what registering or syncing an external agent saw at its address: whether it answered
/// and the card it served. Nothing is asked of the agent again: the caller already did both.
/// Does nothing while `XRAY_ENABLED` is off.
pub(crate) async fn record_external(
    state: &AppState,
    agent_id: Uuid,
    actor_id: Uuid,
    seen: Seen<'_>,
) {
    if !state.config.xray_enabled {
        return;
    }
    let report = nasiko_xray::check_external(Attestation {
        reachable: seen.reachable,
        card_served: true,
        endpoint: seen.endpoint,
        startup: None,
        card_skills: Some(skill_count(seen.card)),
    });
    let outcome = Outcome::Finished(Box::new(report));
    let report_id = record(
        state,
        Checked {
            agent_id,
            build_id: None,
            actor_id: Some(actor_id),
            way_in: WayIn::External,
            kind: CheckKind::Live,
        },
        &outcome,
    )
    .await;
    // An external agent's files are not the platform's to change: Doctor gives steps only.
    if let (Some(report_id), Outcome::Finished(report)) = (report_id, &outcome) {
        super::doctor::record_guides(state, report_id, report, &AnalysisContext::local()).await;
    }
}

/// Which check stored a report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CheckKind {
    /// The check of the source, before the build.
    Source,
    /// The live check of the deployed agent, added to the same report; for an external agent,
    /// the whole report.
    Live,
}

impl CheckKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CheckKind::Source => "source",
            CheckKind::Live => "live",
        }
    }
}

/// A report that was just stored, as an audit trail records it: who, which agent and build,
/// and what X-ray concluded. Never the source or the findings' details.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportStored {
    pub report_id: Uuid,
    pub agent_id: Uuid,
    pub build_id: Option<Uuid>,
    /// Who sent the source or registered the agent. `None` for the live check after a deploy,
    /// which the platform runs on its own, and for seed agents.
    pub actor_id: Option<Uuid>,
    pub check: CheckKind,
    pub way_in: String,
    /// Absent when the check did not finish.
    pub verdict: Option<String>,
    pub rule_version: String,
    /// The rules that stop the agent from running, once.
    pub blocking_rules: Vec<String>,
    /// Why the check did not finish.
    pub error: Option<String>,
}

impl ReportStored {
    /// The verdict, rule version and blocking rules of `report`; every other field is left for
    /// the caller to fill.
    fn summarize(report: Option<&XrayReport>) -> Self {
        let blocking_rules = report
            .map(|r| {
                r.effective_findings()
                    .filter(|f| f.blocks_running())
                    .map(|f| f.rule_id.clone())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default();
        Self {
            report_id: Uuid::nil(),
            agent_id: Uuid::nil(),
            build_id: None,
            actor_id: None,
            check: CheckKind::Source,
            way_in: String::new(),
            verdict: report.map(|r| r.verdict.as_str().to_string()),
            rule_version: report.map_or_else(
                || rules::RULE_VERSION.to_string(),
                |r| r.rule_version.clone(),
            ),
            blocking_rules,
            error: None,
        }
    }
}

/// Where an edition records that a report was stored. Best effort: the report is already
/// committed, so an implementation logs its own failures and never fails the build.
#[async_trait]
pub trait ReportAudit: Send + Sync {
    async fn report_stored(&self, db: &PgPool, event: &ReportStored);
}

/// The open-source wiring: nothing is recorded.
pub struct NoReportAudit;

#[async_trait]
impl ReportAudit for NoReportAudit {
    async fn report_stored(&self, _db: &PgPool, _event: &ReportStored) {}
}

/// The [`ReportAudit`] on `AppState`, replaceable after the state is built. The build worker
/// takes its clone of the state before an edition's composition root runs, so a plain field swap
/// would never reach the checks it runs; installing into this cell reaches every clone.
pub struct SwappableReportAudit(std::sync::RwLock<std::sync::Arc<dyn ReportAudit>>);

impl SwappableReportAudit {
    pub fn new(initial: std::sync::Arc<dyn ReportAudit>) -> Self {
        Self(std::sync::RwLock::new(initial))
    }

    /// Replaces the implementation for every clone, past and future, of the state this cell
    /// lives in.
    pub fn install(&self, new: std::sync::Arc<dyn ReportAudit>) {
        *self.0.write().expect("x-ray audit lock poisoned") = new;
    }

    pub async fn report_stored(&self, db: &PgPool, event: &ReportStored) {
        let current = self.0.read().expect("x-ray audit lock poisoned").clone();
        current.report_stored(db, event).await;
    }
}

/// What the deploy will give the agent: the names of every env var it will have, and its ports.
///
/// Names only, and without the side effects of building the env: `deploy_env::build` rotates
/// the agent's credentials, so it is never called here. The names come from the same places a
/// deploy takes them — the agent's secrets and platform defaults (`AppState::agent_env`, which
/// only reads), the upload's own `env` field, the platform's keys
/// (`deploy_env::platform_env_names`) and the runtime's injectors
/// (`runtime::injected_env_names`).
pub(crate) async fn deploy_context(
    state: &AppState,
    agent_id: Uuid,
    caller_env_names: Vec<String>,
    ports: Vec<u16>,
) -> AnalysisContext {
    let mut names: BTreeSet<String> = state.agent_env(agent_id).await.into_keys().collect();
    names.extend(caller_env_names);
    names.extend(platform_env_names(state));
    AnalysisContext::for_deploy(names, ports)
}

/// The env var names the platform sets on every agent it deploys: its own keys
/// (`deploy_env::platform_env_names`) and the runtime's injectors. Names only.
fn platform_env_names(state: &AppState) -> BTreeSet<String> {
    let mut names: BTreeSet<String> = super::deploy_env::platform_env_names(state)
        .into_iter()
        .collect();
    names.extend(crate::runtime::injected_env_names(&state.config));
    names
}

/// What a check produced: a report, or why there is none.
#[derive(Debug)]
pub enum Outcome {
    Finished(Box<XrayReport>),
    Failed(String),
}

/// Runs the check on the blocking pool, under [`TIME_LIMIT`]. A panic in the check is a
/// `Failed` outcome, never a crash of the worker.
pub(crate) async fn run(dir: PathBuf, context: AnalysisContext) -> Outcome {
    run_with_limit(move || Ok(analyze(&dir, &context)), TIME_LIMIT).await
}

/// Runs a check that can fail on its own (an image that cannot be read) the same way.
pub(crate) async fn run_with_limit(
    check: impl FnOnce() -> Result<XrayReport, String> + Send + 'static,
    limit: Duration,
) -> Outcome {
    let task = tokio::task::spawn_blocking(check);
    match tokio::time::timeout(limit, task).await {
        Ok(Ok(Ok(report))) => Outcome::Finished(Box::new(report)),
        Ok(Ok(Err(reason))) => Outcome::Failed(reason),
        Ok(Err(e)) => Outcome::Failed(format!("The check stopped unexpectedly: {e}")),
        Err(_) => Outcome::Failed(format!(
            "The check did not finish within {} seconds.",
            limit.as_secs()
        )),
    }
}

/// Stores a check's outcome, with its findings one per row. A check for a build that already
/// has a report (a retried build job) replaces it.
pub async fn store(
    db: &PgPool,
    agent_id: Uuid,
    build_id: Option<Uuid>,
    way_in: WayIn,
    outcome: &Outcome,
) -> Result<Uuid, sqlx::Error> {
    let (report, error) = match outcome {
        Outcome::Finished(report) => (Some(report.as_ref()), None),
        Outcome::Failed(reason) => (None, Some(reason.as_str())),
    };
    let report_json = report
        .map(serde_json::to_value)
        .transpose()
        .map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let language = report
        .and_then(|r| serde_json::to_value(r.language).ok())
        .and_then(|v| v.as_str().map(str::to_string));

    let mut tx = db.begin().await?;
    let report_id: Uuid = sqlx::query_scalar(
        "INSERT INTO agent_xray_reports \
             (agent_id, build_id, way_in, verdict, language, rule_version, report, summary, error) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
         ON CONFLICT (build_id) WHERE build_id IS NOT NULL DO UPDATE SET \
             way_in = EXCLUDED.way_in, verdict = EXCLUDED.verdict, language = EXCLUDED.language, \
             rule_version = EXCLUDED.rule_version, report = EXCLUDED.report, \
             summary = EXCLUDED.summary, error = EXCLUDED.error, updated_at = now() \
         RETURNING id",
    )
    .bind(agent_id)
    .bind(build_id)
    .bind(way_in.as_str())
    .bind(report.map(|r| r.verdict.as_str()))
    .bind(language)
    .bind(rules::RULE_VERSION)
    .bind(report_json)
    .bind(report.map(render::render_report))
    .bind(error)
    .fetch_one(&mut *tx)
    .await?;

    replace_findings(&mut tx, report_id, report).await?;
    tx.commit().await?;
    Ok(report_id)
}

/// Stores a report the live check added to.
async fn update_report(
    db: &PgPool,
    report_id: Uuid,
    report: &XrayReport,
) -> Result<(), sqlx::Error> {
    let report_json = serde_json::to_value(report).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    let mut tx = db.begin().await?;
    sqlx::query(
        "UPDATE agent_xray_reports SET verdict = $2, report = $3, summary = $4, updated_at = now() \
         WHERE id = $1",
    )
    .bind(report_id)
    .bind(report.verdict.as_str())
    .bind(report_json)
    .bind(render::render_report(report))
    .execute(&mut *tx)
    .await?;
    replace_findings(&mut tx, report_id, Some(report)).await?;
    tx.commit().await
}

/// Replaces a report's finding rows with the report's findings.
async fn replace_findings(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    report_id: Uuid,
    report: Option<&XrayReport>,
) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM agent_xray_findings WHERE report_id = $1")
        .bind(report_id)
        .execute(&mut **tx)
        .await?;
    let Some(report) = report else {
        return Ok(());
    };
    let rows = finding_rows(report);
    sqlx::query(
        "INSERT INTO agent_xray_findings (report_id, position, rule_id, outcome, stage) \
         SELECT $1, * FROM UNNEST($2::int[], $3::text[], $4::text[], $5::text[])",
    )
    .bind(report_id)
    .bind(&rows.positions)
    .bind(&rows.rule_ids)
    .bind(&rows.outcomes)
    .bind(&rows.stages)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// A report's findings as columns, for one `UNNEST` insert.
#[derive(Debug, Default, PartialEq, Eq)]
struct FindingRows {
    positions: Vec<i32>,
    rule_ids: Vec<String>,
    outcomes: Vec<String>,
    stages: Vec<String>,
}

fn finding_rows(report: &XrayReport) -> FindingRows {
    let spelling = |value: serde_json::Result<serde_json::Value>| {
        value
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default()
    };
    let mut rows = FindingRows::default();
    for (position, finding) in report.findings.iter().enumerate() {
        rows.positions
            .push(i32::try_from(position).unwrap_or(i32::MAX));
        rows.rule_ids.push(finding.rule_id.clone());
        rows.outcomes
            .push(spelling(serde_json::to_value(finding.outcome)));
        rows.stages
            .push(spelling(serde_json::to_value(finding.stage)));
    }
    rows
}

/// How often the live check knocks on an agent that has not answered yet.
const KNOCK_EVERY: Duration = Duration::from_secs(1);

/// How long one card request may take.
const CARD_TIMEOUT: Duration = Duration::from_secs(5);

/// How many times the card is asked for once the agent answers: its server may be up a moment
/// before its routes are.
const CARD_ATTEMPTS: u32 = 3;

/// Checks a deploy of `build_id` once it is running, in the background, and adds what it saw to
/// the build's report. Called by every deploy of a build X-ray checked, right after the deploy;
/// `agent_url` is the address the deploy returned, empty when the agent has none until it runs.
/// Does nothing while `XRAY_ENABLED` is off.
pub(crate) fn spawn_live_check(
    state: &AppState,
    agent_id: Uuid,
    build_id: Uuid,
    agent_url: String,
) {
    if !state.config.xray_enabled {
        return;
    }
    let state = state.clone();
    let deployed_at = Instant::now();
    tokio::spawn(async move {
        let report = ReportOf::Build(build_id);
        live_check(&state, agent_id, report, agent_url, deployed_at).await;
    });
}

/// Which stored report a live check adds to.
#[derive(Debug, Clone, Copy)]
pub(crate) enum ReportOf {
    /// The report of a build.
    Build(Uuid),
    /// A report with no build behind it (an image), by its id.
    Id(Uuid),
}

/// Knocks on a deployed agent and adds what it saw to its report. `deployed_at` is when its
/// deploy returned, which its startup time is counted from.
pub(crate) async fn live_check(
    state: &AppState,
    agent_id: Uuid,
    report_of: ReportOf,
    agent_url: String,
    deployed_at: Instant,
) {
    let found = match report_of {
        ReportOf::Build(build_id) => for_build(&state.db, build_id).await,
        ReportOf::Id(report_id) => by_id(&state.db, report_id).await,
    };
    let stored = match found {
        Ok(Some(stored)) => stored,
        Ok(None) => return,
        Err(e) => {
            tracing::warn!(%agent_id, ?report_of, error = %e, "agent x-ray: could not read the report to check live");
            return;
        }
    };
    // A check that did not finish has no prediction to confirm.
    let Some(mut report) = stored
        .report
        .and_then(|json| serde_json::from_value::<XrayReport>(json).ok())
    else {
        return;
    };
    let attestation = probe(state, agent_id, agent_url, deployed_at).await;
    apply_attestation(&mut report, attestation);
    if let Err(e) = update_report(&state.db, stored.id, &report).await {
        tracing::error!(%agent_id, ?report_of, error = %e, "agent x-ray: could not store the live check");
        return;
    }
    let event = ReportStored {
        report_id: stored.id,
        agent_id,
        build_id: stored.build_id,
        check: CheckKind::Live,
        way_in: stored.way_in.clone(),
        ..ReportStored::summarize(Some(&report))
    };
    state.xray_audit.report_stored(&state.db, &event).await;
}

/// Knocks on the deployed agent until it answers, for up to twice the platform's startup budget
/// (so a slow agent is told it is slow, not that it is unreachable), then asks for its card.
async fn probe(
    state: &AppState,
    agent_id: Uuid,
    agent_url: String,
    deployed_at: Instant,
) -> Attestation {
    let budget_secs = state.config.agent_startup_budget_secs;
    // An agent with no address until it runs (a Kubernetes pod) gets one once its pod is Ready,
    // which needs its port open; that wait includes queueing for a node, so it is not timed.
    let (url, timed) = if agent_url.is_empty() {
        let container = ContainerId::from_uuid(agent_id);
        match state
            .runtime
            .wait_routable(&container, super::utils::CARD_ROUTABLE_WAIT)
            .await
        {
            Ok(url) => (url, false),
            Err(_) => {
                return Attestation {
                    endpoint: "the agent's own address, which it never got".into(),
                    ..Default::default()
                };
            }
        }
    } else {
        (agent_url, true)
    };

    let knocking_from = if timed { deployed_at } else { Instant::now() };
    let deadline = knocking_from + Duration::from_secs(budget_secs.saturating_mul(2));
    let answered = knock_until(&state.http_client, &url, deadline).await;
    let startup = answered.filter(|_| timed).map(|at| StartupTime {
        took_secs: at.duration_since(deployed_at).as_secs(),
        budget_secs,
    });
    let card = match answered {
        Some(_) => served_card(&state.http_client, &url).await,
        None => None,
    };
    Attestation {
        reachable: answered.is_some(),
        card_served: card.is_some(),
        card_skills: card.as_ref().map(skill_count),
        endpoint: url,
        startup,
    }
}

/// When the agent at `url` first answered an HTTP request, if it did before `deadline`.
async fn knock_until(http: &reqwest::Client, url: &str, deadline: Instant) -> Option<Instant> {
    loop {
        if super::utils::answers_http(http, url).await {
            return Some(Instant::now());
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(KNOCK_EVERY).await;
    }
}

/// The agent's card, at the current well-known name or the older one: a JSON object.
async fn served_card(http: &reqwest::Client, url: &str) -> Option<serde_json::Value> {
    for attempt in 1..=CARD_ATTEMPTS {
        for card_url in super::utils::agent_card_urls(url) {
            let Ok(response) = http.get(&card_url).timeout(CARD_TIMEOUT).send().await else {
                continue;
            };
            if !response.status().is_success() {
                continue;
            }
            if let Ok(card) = response.json::<serde_json::Value>().await
                && card.is_object()
            {
                return Some(card);
            }
        }
        if attempt < CARD_ATTEMPTS {
            tokio::time::sleep(KNOCK_EVERY).await;
        }
    }
    None
}

fn skill_count(card: &serde_json::Value) -> usize {
    card.get("skills")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len)
}

/// A stored report, as the API returns it.
#[derive(Debug, Serialize, sqlx::FromRow)]
pub struct StoredReport {
    pub id: Uuid,
    pub agent_id: Uuid,
    pub build_id: Option<Uuid>,
    pub way_in: String,
    pub verdict: Option<String>,
    pub language: Option<String>,
    pub rule_version: String,
    /// The full `XrayReport`; absent when the check did not finish.
    pub report: Option<serde_json::Value>,
    /// The report as the user reads it.
    pub summary: Option<String>,
    /// Why the check did not finish.
    pub error: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub updated_at: chrono::DateTime<chrono::Utc>,
}

const STORED_COLUMNS: &str = "id, agent_id, build_id, way_in, verdict, language, rule_version, \
                              report, summary, error, created_at, updated_at";

/// The latest report of an agent.
pub async fn latest_for_agent(
    db: &PgPool,
    agent_id: Uuid,
) -> Result<Option<StoredReport>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM agent_xray_reports WHERE agent_id = $1 \
         ORDER BY created_at DESC LIMIT 1"
    ))
    .bind(agent_id)
    .fetch_optional(db)
    .await
}

/// The report of a build.
pub async fn for_build(db: &PgPool, build_id: Uuid) -> Result<Option<StoredReport>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM agent_xray_reports WHERE build_id = $1"
    ))
    .bind(build_id)
    .fetch_optional(db)
    .await
}

/// A report by its id.
async fn by_id(db: &PgPool, report_id: Uuid) -> Result<Option<StoredReport>, sqlx::Error> {
    sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM agent_xray_reports WHERE id = $1"
    ))
    .bind(report_id)
    .fetch_optional(db)
    .await
}

/// Whether the agent has any report yet.
pub(crate) async fn has_report(db: &PgPool, agent_id: Uuid) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM agent_xray_reports WHERE agent_id = $1)")
        .bind(agent_id)
        .fetch_one(db)
        .await
        .unwrap_or_else(|e| {
            tracing::warn!(%agent_id, error = %e, "agent x-ray: could not look for a report");
            true
        })
}

/// The ports an existing agent's last deploy routed to, for a way in that does not carry its own
/// (a source update). Empty when it has never been deployed: the platform default then applies.
pub async fn deployed_ports(db: &PgPool, agent_id: Uuid) -> Vec<u16> {
    let ports: Option<Vec<i32>> = sqlx::query_scalar(
        "SELECT spec_ports FROM agent_deployments WHERE agent_id = $1 AND spec_ports IS NOT NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(%agent_id, error = %e, "agent x-ray: could not read the deployed ports");
        None
    });
    ports
        .unwrap_or_default()
        .into_iter()
        .filter_map(|p| u16::try_from(p).ok())
        .collect()
}

/// `GET /api/agents/{id}/xray`.
pub fn router() -> Router<AppState> {
    Router::new().route("/{id}/xray", get(get_agent_xray))
}

/// `/api/xray/*`: the rule list, and X-ray's own accuracy (`super::xray_metrics`).
pub fn api_router() -> Router<AppState> {
    Router::new()
        .route("/rules", get(get_rules))
        .route("/metrics", get(super::xray_metrics::get_metrics))
        .route("/context", get(get_context))
        .merge(super::doctor::router())
}

/// The agent's latest report, `null` while it has none. Owner or superuser only, as for its
/// builds: a report quotes the agent's source.
async fn get_agent_xray(
    State(state): State<AppState>,
    claims: Claims,
    UrlPath(agent_id): UrlPath<Uuid>,
) -> Response {
    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        return Refusal::new(
            StatusCode::NOT_FOUND,
            "agent_not_found",
            "no such agent, or not yours",
        )
        .into_response();
    }
    match latest_for_agent(&state.db, agent_id).await {
        Ok(report) => data(StatusCode::OK, report),
        Err(e) => {
            tracing::error!(%agent_id, error = %e, "agent x-ray: could not read the report");
            internal_error()
        }
    }
}

/// What a check outside the server (`nasiko validate`) needs to judge an agent as the server will:
/// the env var names every deploy sets, and the port an agent is routed on unless it declares one.
#[derive(Serialize)]
struct CheckContext {
    env_names: BTreeSet<String>,
    default_port: u16,
}

/// `GET /api/xray/context`, for any signed-in user: names only, never a value, and the same for
/// every agent (an agent's own secrets are not included).
async fn get_context(State(state): State<AppState>, _claims: Claims) -> Response {
    data(
        StatusCode::OK,
        CheckContext {
            env_names: platform_env_names(&state),
            default_port: nasiko_xray::context::PLATFORM_DEFAULT_PORT,
        },
    )
}

/// Every rule X-ray checks, as the report names them: so the upload page, the build page and the
/// report say the same words.
#[derive(Serialize)]
struct RuleList {
    rules_version: &'static str,
    rules: &'static [rules::RuleSpec],
}

/// `GET /api/xray/rules`, for any signed-in user: the rules are the platform's, not an agent's.
async fn get_rules(_claims: Claims) -> Response {
    data(
        StatusCode::OK,
        RuleList {
            rules_version: rules::RULE_VERSION,
            rules: rules::RULES,
        },
    )
}

pub(crate) fn internal_error() -> Response {
    Refusal::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        "internal error",
    )
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_xray::schema::Verdict;
    use std::fs;

    /// An agent's source in a folder of its own, removed when dropped.
    struct AgentDir(PathBuf);

    impl AgentDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for AgentDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn agent_dir(main_py: &str) -> AgentDir {
        let dir = std::env::temp_dir().join(format!("xray-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("Dockerfile"),
            "FROM python:3.12-slim\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        fs::write(
            dir.join("AgentCard.json"),
            r#"{"protocolVersion": "0.3.0", "preferredTransport": "JSONRPC", "skills": [{"id": "e", "description": "Echoes"}]}"#,
        )
        .unwrap();
        fs::write(dir.join("main.py"), main_py).unwrap();
        AgentDir(dir)
    }

    #[tokio::test]
    async fn a_check_finishes_with_a_report() {
        let dir = agent_dir("uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n");
        let outcome = run(dir.path().to_path_buf(), AnalysisContext::local()).await;
        let Outcome::Finished(report) = outcome else {
            panic!("expected a report: {outcome:?}");
        };
        assert_eq!(report.verdict, Verdict::CannotRun);
        let rows = finding_rows(&report);
        assert!(
            rows.rule_ids
                .contains(&rules::id::PORT_MISMATCH.to_string())
        );
        assert_eq!(
            rows.positions,
            (0..rows.rule_ids.len() as i32).collect::<Vec<_>>()
        );
        assert!(
            rows.outcomes
                .iter()
                .all(|o| o == "gap" || o == "unknown" || o == "pass")
        );
        assert!(rows.stages.iter().all(|s| s == "source"));
    }

    /// A check that runs past its limit is a failed outcome, and the caller goes on.
    #[tokio::test]
    async fn a_check_past_its_limit_fails_without_waiting() {
        let dir = agent_dir("x = 1\n");
        let path = dir.path().to_path_buf();
        let slow = move || {
            std::thread::sleep(Duration::from_millis(500));
            Ok(analyze(&path, &AnalysisContext::local()))
        };
        let started = std::time::Instant::now();
        let outcome = run_with_limit(slow, Duration::from_millis(20)).await;
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "it waited for the check"
        );
        let Outcome::Failed(reason) = outcome else {
            panic!("expected a timeout: {outcome:?}");
        };
        assert!(reason.contains("did not finish"), "{reason}");
    }

    #[test]
    fn a_card_without_a_skills_list_has_none() {
        assert_eq!(
            skill_count(&serde_json::json!({"skills": [{"id": "a"}, {"id": "b"}]})),
            2
        );
        assert_eq!(skill_count(&serde_json::json!({"skills": []})), 0);
        assert_eq!(skill_count(&serde_json::json!({"name": "x"})), 0);
    }

    #[tokio::test]
    async fn knocking_on_nothing_gives_up_at_the_deadline() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let started = Instant::now();
        let answered = knock_until(
            &reqwest::Client::new(),
            &url,
            started + Duration::from_millis(300),
        )
        .await;
        assert!(answered.is_none());
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    /// The audit trail gets the conclusion, each blocking rule once, and nothing quoted from
    /// the source.
    #[tokio::test]
    async fn a_report_is_summarized_for_the_audit_trail() {
        let dir = agent_dir("uvicorn.run(app, host=\"127.0.0.1\", port=5000)\n");
        let Outcome::Finished(report) =
            run(dir.path().to_path_buf(), AnalysisContext::local()).await
        else {
            panic!("expected a report");
        };
        let event = ReportStored::summarize(Some(&report));
        assert_eq!(event.verdict.as_deref(), Some("cannot_run"));
        assert_eq!(event.rule_version, rules::RULE_VERSION);
        assert!(
            event
                .blocking_rules
                .contains(&rules::id::PORT_MISMATCH.to_string())
        );
        let mut unique = event.blocking_rules.clone();
        unique.dedup();
        assert_eq!(unique, event.blocking_rules);

        let failed = ReportStored::summarize(None);
        assert_eq!(failed.verdict, None);
        assert!(failed.blocking_rules.is_empty());
    }

    /// A clone of the cell taken before an install, as the build worker's is, sees the install.
    #[tokio::test]
    async fn an_installed_audit_reaches_clones_taken_before() {
        struct Counting(std::sync::atomic::AtomicUsize);

        #[async_trait]
        impl ReportAudit for Counting {
            async fn report_stored(&self, _db: &PgPool, _event: &ReportStored) {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
        }

        let cell = std::sync::Arc::new(SwappableReportAudit::new(std::sync::Arc::new(
            NoReportAudit,
        )));
        let workers_clone = cell.clone();
        let counting = std::sync::Arc::new(Counting(std::sync::atomic::AtomicUsize::new(0)));
        cell.install(counting.clone());

        let db = PgPool::connect_lazy("postgres://unused/never").unwrap();
        workers_clone
            .report_stored(&db, &ReportStored::summarize(None))
            .await;
        assert_eq!(counting.0.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn ways_in_have_stable_spellings() {
        assert_eq!(
            [
                WayIn::Upload,
                WayIn::Clone,
                WayIn::Catalog,
                WayIn::Update,
                WayIn::Registry,
                WayIn::Build,
                WayIn::Push,
                WayIn::Seed,
                WayIn::Deploy,
                WayIn::External,
                WayIn::Recheck
            ]
            .map(WayIn::as_str),
            [
                "upload", "clone", "catalog", "update", "registry", "build", "push", "seed",
                "deploy", "external", "recheck"
            ]
        );
    }
}
