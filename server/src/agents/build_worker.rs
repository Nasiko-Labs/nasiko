use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use sqlx::PgPool;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::agent_lifecycle::SwappableAgentDeletionHook;
use crate::state::AppState;
use nasiko_types::signal::{Signal, SignalEntity, SignalSink};

const MAX_ATTEMPTS: i32 = 3;
/// How often a running job refreshes its `picked_at`, the lease that says some replica is still
/// executing it.
const LEASE_HEARTBEAT: Duration = Duration::from_secs(60);
/// How long a job's lease may go unrefreshed before the job counts as stuck: its replica died or
/// was killed mid-build. Several heartbeats, so one slow database write never trips it.
const STUCK_JOB_MINS: i64 = 5;

use super::update::{AgentVersionRow, execute_agent_rollback, execute_agent_update};
use super::upload::{
    BuildJobPayload, McpBuildSourcePayload, execute_clone_and_deploy,
    execute_github_clone_and_deploy, execute_upload_and_deploy, open_job_env,
};
use crate::build::routes::execute_build;

/// A job targets exactly one of an agent or an MCP connector — enforced by
/// `chk_build_jobs_one_target` (`038_mcp_connector_uploads.sql`), so `agent_id`
/// and `connector_id` are never both `Some`.
///
/// `pub` alongside [`claim_next_job`], so an integration test can assert *which*
/// job a claim returned rather than only that one was returned.
#[derive(Debug, sqlx::FromRow)]
pub struct BuildJob {
    pub id: Uuid,
    pub agent_id: Option<Uuid>,
    pub connector_id: Option<Uuid>,
    pub payload: serde_json::Value,
    pub attempt: i32,
}

/// Main build worker loop. Spawned once at server startup.
///
/// Receives notifications on `notify` when a new job is queued; also polls
/// every 5 seconds as a fallback in case a notification is lost.
///
/// A separate periodic sweep (every minute) re-runs `recover_stuck_jobs` to
/// catch jobs left `in_progress` by a crashed replica — without this, a multi-replica
/// cluster where no replica restarts would leave stuck jobs stranded indefinitely.
///
/// Drains the queue immediately after each wake-up rather than sleeping between
/// jobs, so a burst of uploads doesn't pay the 5-second poll lag per job.
///
/// Up to `config.build_concurrency` jobs run at once. Two jobs for the *same*
/// agent or connector never overlap — [`claim_next_job`] skips a target that
/// already has a build in flight.
///
/// Stops claiming once the server drains (`state.shutdown`); jobs already running keep their
/// leases until the process exits, and are recovered by another replica after that.
pub async fn run(state: AppState, mut notify: mpsc::Receiver<()>) {
    recover_stuck_jobs(
        &state.db,
        state.signals.as_ref(),
        &state.agent_deletion_hook,
    )
    .await;

    // First tick fires after the interval, not immediately — startup already ran recovery.
    let recovery_start = tokio::time::Instant::now() + Duration::from_secs(60);
    let mut recovery_tick = tokio::time::interval_at(recovery_start, Duration::from_secs(60));
    recovery_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    // Config clamps this to 1..=256, but the field is a plain `usize` that test
    // and bench harnesses set by struct literal — a 0 would make the drain loop
    // body unreachable and silently park the worker forever.
    let concurrency = state.config.build_concurrency.max(1);
    let mut tasks: tokio::task::JoinSet<()> = tokio::task::JoinSet::new();

    tracing::info!(concurrency, "build worker: started");
    loop {
        if state.shutdown.is_cancelled() {
            tracing::info!(
                in_flight = tasks.len(),
                "build worker: server stopping, no longer claiming"
            );
            return;
        }
        // Drain: claim while there is a free slot and the queue has a claimable job.
        // Claim runs here in the worker loop (minimal, no panic risk); execute runs
        // in a spawned task so a panicking build can't take the worker down.
        while tasks.len() < concurrency {
            let job = match claim_next_job(&state.db).await {
                Ok(Some(j)) => j,
                Ok(None) => {
                    tracing::debug!("build worker: nothing claimable");
                    break;
                }
                Err(e) => {
                    tracing::error!(%e, "build worker: claim error");
                    break;
                }
            };

            let job_id = job.id;
            let old_attempt = job.attempt; // pre-increment; DB now holds old_attempt + 1

            // Inline attempt cap: fail immediately if this claim pushed attempt over the limit.
            if old_attempt >= MAX_ATTEMPTS {
                fail_job(
                    &state.db,
                    state.signals.as_ref(),
                    job_id,
                    JobTarget::of(&job),
                    "max attempts exceeded",
                )
                .await;
                // Must also terminalize the agent/connector here, not just the job row:
                // once this row is 'failed' it falls outside recover_stuck_jobs's
                // exhausted-job query (which only re-scans rows still 'in_progress'), so
                // without this call the target would stay in a non-terminal state forever
                // with no path back (RUN-4, extended to MCP connectors).
                if let Some(agent_id) = job.agent_id {
                    fail_agent_terminal(&state.db, agent_id, &state.agent_deletion_hook).await;
                } else if let Some(connector_id) = job.connector_id {
                    crate::mcp::build::fail_mcp_connector_terminal(&state.db, connector_id).await;
                }
                tracing::warn!(job_id = %job_id, attempt = old_attempt + 1, "build worker: job exceeded max attempts");
                continue; // try next job
            }

            let state_clone = state.clone();
            let db = state.db.clone();
            let deletion_hook = state.agent_deletion_hook.clone();
            let signals = state.signals.clone();
            let target = JobTarget::of(&job);
            tasks.spawn(async move {
                // Nested spawn keeps the panic-isolation contract: job_id and
                // old_attempt stay in scope here, so a panicking build resets
                // immediately instead of waiting out STUCK_JOB_MINS. The outer
                // task only awaits and writes to the DB — it can't itself panic.
                let execution = tokio::task::spawn(execute_claimed_job(state_clone, job));
                let outcome = tokio::select! {
                    outcome = execution => outcome,
                    never = heartbeat_lease(&db, job_id, old_attempt + 1) => match never {},
                };
                match outcome {
                    // Job finished; success or failure already recorded in the DB
                    // by execute_claimed_job.
                    Ok(()) => {}
                    Err(ref e) if e.is_panic() => {
                        tracing::error!(job_id = %job_id, "build worker: job panicked — resetting immediately");
                        reset_panicked_job(&db, signals.as_ref(), job_id, target, old_attempt, &deletion_hook).await;
                    }
                    // Only reachable if the inner task is aborted, which nothing
                    // does — dropping its handle detaches rather than cancels.
                    Err(_) => {}
                }
            });
        }

        tokio::select! {
            _ = state.shutdown.cancelled() => {}
            // A slot freed up — loop back and refill it without waiting for the poll.
            _ = tasks.join_next(), if !tasks.is_empty() => {}
            msg = notify.recv() => {
                if msg.is_none() {
                    // Sender was dropped — server is shutting down. Return without
                    // draining: in-flight jobs stay 'in_progress' and are re-queued by
                    // recover_stuck_jobs on the next boot, exactly as they are today
                    // when the runtime aborts them. Awaiting them instead could block
                    // for a full build_timeout (30 min) only to be killed at the pod's
                    // termination grace period.
                    tracing::info!(in_flight = tasks.len(), "build worker: notification channel closed, exiting");
                    return;
                }
            }
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = recovery_tick.tick() => {
                recover_stuck_jobs(&state.db, state.signals.as_ref(), &state.agent_deletion_hook).await;
                // Fall through to the drain loop: recovered jobs are now pending.
            }
        }
    }
}

/// Refresh a running job's lease every [`LEASE_HEARTBEAT`] until dropped (the job finished).
///
/// Fenced on `attempt`: if this replica stalled long enough for the lease to lapse and another
/// replica re-claimed the job, the attempt has moved on and this beat changes nothing.
async fn heartbeat_lease(db: &PgPool, job_id: Uuid, attempt: i32) -> std::convert::Infallible {
    let mut beat = tokio::time::interval(LEASE_HEARTBEAT);
    beat.tick().await; // the claim itself just set picked_at
    loop {
        beat.tick().await;
        let renewed = sqlx::query(
            "UPDATE build_jobs SET picked_at = now()
             WHERE id = $1 AND status = 'in_progress' AND attempt = $2",
        )
        .bind(job_id)
        .bind(attempt)
        .execute(db)
        .await;
        match renewed {
            Ok(r) if r.rows_affected() == 0 => {
                tracing::warn!(job_id = %job_id, "build worker: job lease lost to another replica");
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!(job_id = %job_id, error = %e, "build worker: lease heartbeat failed")
            }
        }
    }
}

/// Handle jobs whose lease (`picked_at`, refreshed by [`heartbeat_lease`] while the job runs)
/// has gone unrefreshed for `STUCK_JOB_MINS`: the replica running them died.
///
/// Called at startup and every minute so stuck jobs from a crashed replica are recovered without
/// requiring a server restart. The `make_interval` form keeps the threshold in one place rather
/// than embedding it as a string literal in two separate SQL statements.
///
/// A job running on any replica, this one included, is refreshing its lease and so is never
/// swept, however long the build takes. A job failed here for good counts as a build failure.
async fn recover_stuck_jobs(
    db: &PgPool,
    signals: &dyn SignalSink,
    deletion_hook: &Arc<SwappableAgentDeletionHook>,
) {
    // Permanently fail exhausted jobs (>= MAX_ATTEMPTS attempts already made).
    // RETURNING agent_id, connector_id so we can also drive the target to a
    // terminal state (RUN-4, extended to MCP connectors) — otherwise its
    // *_builds row stays 'building' and any waiting SSE/poll waits forever.
    match sqlx::query_as::<_, (Option<Uuid>, Option<Uuid>)>(
        "UPDATE build_jobs SET status = 'failed', error_msg = 'max attempts exceeded', completed_at = now()
         WHERE status = 'in_progress' AND picked_at < now() - make_interval(mins => $2::int) AND attempt >= $1
         RETURNING agent_id, connector_id",
    )
    .bind(MAX_ATTEMPTS)
    .bind(STUCK_JOB_MINS)
    .fetch_all(db)
    .await
    {
        Ok(rows) => {
            for (agent_id, connector_id) in rows {
                record_build_failure(
                    signals,
                    JobTarget {
                        agent_id,
                        connector_id,
                    },
                );
                if let Some(agent_id) = agent_id {
                    fail_agent_terminal(db, agent_id, deletion_hook).await;
                } else if let Some(connector_id) = connector_id {
                    crate::mcp::build::fail_mcp_connector_terminal(db, connector_id).await;
                }
            }
        }
        Err(e) => tracing::error!(%e, "build worker: exhausted-job recovery query failed"),
    }

    // Reset remaining stuck jobs so they get another try.
    match sqlx::query(
        "UPDATE build_jobs SET status = 'pending', picked_at = NULL
         WHERE status = 'in_progress' AND picked_at < now() - make_interval(mins => $2::int) AND attempt < $1",
    )
    .bind(MAX_ATTEMPTS)
    .bind(STUCK_JOB_MINS)
    .execute(db)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            tracing::warn!(count = r.rows_affected(), "build worker: reset stuck in_progress jobs");
        }
        Ok(_) => {}
        Err(e) => {
            tracing::error!(%e, "build worker: stuck-job recovery query failed");
        }
    }
}

/// Claim one pending job from the queue.
///
/// Sets status to `in_progress` and increments attempt within a transaction.
/// Returns `Ok(None)` if the queue holds nothing claimable. The returned
/// `job.attempt` is the pre-increment value; the DB now holds `attempt + 1`.
///
/// `FOR UPDATE SKIP LOCKED` stops two claimers taking the *same* row, across
/// this worker's slots and across replicas.
///
/// The same-target clause below reads committed state, so on its own it would
/// leave a window across replicas: a claim transaction that has not yet
/// committed is invisible to another replica's subquery, so both could claim
/// siblings of one target. The advisory lock closes that by serializing the
/// read-then-write per target, which is why the two clauses are both needed.
///
/// `pub` (not `pub(crate)`) so the same-target clause is directly testable from
/// an integration test — same reasoning as [`infer_build_status`]. Takes the
/// pool rather than `AppState` because that is all it touches, which also lets
/// a test drive it against a bare migrated database with no worker running.
pub async fn claim_next_job(db: &PgPool) -> anyhow::Result<Option<BuildJob>> {
    let mut tx = db.begin().await?;

    // The NOT EXISTS clause serializes per target. Two builds of the same agent
    // resolve to the same `image_tag` (`agents::build_image_tag` is
    // name + version) and would deploy the same container_id, so running them
    // concurrently makes the surviving image nondeterministic. The serial
    // worker used to prevent this implicitly; with build_concurrency > 1 it has
    // to be explicit.
    //
    // Skipped, not failed: the row stays 'pending' and is claimed on a later
    // drain pass once its in-flight sibling finishes.
    //
    // Bounded by STUCK_JOB_MINS so an orphan can't block a target forever: a
    // replica SIGKILLed mid-build leaves an 'in_progress' row nobody will ever
    // complete, and without this bound every later build of that agent would
    // wait for the recovery sweep to clear it. Past the threshold the row is
    // about to be swept anyway, so it stops counting as a live sibling.
    //
    // NOT EXISTS rather than NOT IN: `=` is NULL-safe, so a job targeting an
    // agent is never blocked by an in-flight connector job (and vice versa)
    // without needing IS NOT NULL guards. Every row sets exactly one of the two
    // columns — enforced by `chk_build_jobs_one_target`.
    //
    // The advisory lock makes the same-target rule hold across replicas too.
    // NOT EXISTS reads committed state, so two replicas can both pass it before
    // either commits; taking a lock keyed on the target id serializes the
    // read-then-write, and the loser's subquery then sees the winner's
    // 'in_progress' row. `try_` (not the blocking form) keeps the existing
    // semantics: a contended target yields false, the row is filtered out and
    // stays 'pending' for the next drain, rather than holding the transaction
    // open. The lock is released when this transaction ends, a moment later.
    //
    // Note the predicate runs on every candidate row the scan considers, not
    // only the one LIMIT returns, so a busy queue briefly holds a lock per
    // candidate. Harmless — they last until this transaction commits — but it
    // means a concurrent replica can come up empty while work exists and pick
    // it up on the next drain instead.
    //
    // The 'a:'/'c:' prefixes keep the two id spaces apart, so an agent and a
    // connector that happened to share a UUID can't collide on one lock key.
    // COALESCE picks whichever column is set — exactly one always is.
    let job = sqlx::query_as::<_, BuildJob>(
        "SELECT id, agent_id, connector_id, payload, attempt
         FROM build_jobs j
         WHERE status = 'pending'
           AND NOT EXISTS (
                 SELECT 1 FROM build_jobs b
                 WHERE b.status = 'in_progress'
                   AND b.picked_at > now() - make_interval(mins => $1::int)
                   AND (b.agent_id = j.agent_id OR b.connector_id = j.connector_id)
               )
           AND pg_try_advisory_xact_lock(
                 hashtext(coalesce('a:' || j.agent_id::text, 'c:' || j.connector_id::text))
               )
         ORDER BY created_at, id
         FOR UPDATE SKIP LOCKED
         LIMIT 1",
    )
    .bind(STUCK_JOB_MINS)
    .fetch_optional(&mut *tx)
    .await?;

    let Some(job) = job else {
        tx.rollback().await?;
        return Ok(None);
    };

    sqlx::query(
        "UPDATE build_jobs SET status = 'in_progress', picked_at = now(), attempt = attempt + 1 WHERE id = $1",
    )
    .bind(job.id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(Some(job))
}

/// Execute an already-claimed build job.
///
/// Runs as a `tokio::task::spawn` target so panics are isolated from the worker loop.
/// Marks the job done or failed in the DB before returning — the caller does not
/// need to do any DB cleanup on `Ok(())`.
async fn execute_claimed_job(state: AppState, job: BuildJob) {
    let target = JobTarget::of(&job);
    let payload: BuildJobPayload = match serde_json::from_value(job.payload) {
        Ok(p) => p,
        Err(e) => {
            tracing::error!(job_id = %job.id, %e, "build worker: invalid payload, marking failed");
            fail_job(
                &state.db,
                state.signals.as_ref(),
                job.id,
                target,
                "invalid job payload",
            )
            .await;
            return;
        }
    };

    let build_id = payload.build_id();

    tracing::info!(
        job_id = %job.id,
        agent_id = ?job.agent_id,
        connector_id = ?job.connector_id,
        name = %payload.label(),
        "build worker: job claimed"
    );

    let start = std::time::Instant::now();

    match payload {
        BuildJobPayload::Upload {
            build_id: _,
            agent_id,
            owner_id,
            upload_id,
            name,
            zip_path,
            image_tag,
            ports,
            env,
            env_encrypted,
            writable,
            writable_path,
            workload_kind,
            prior_version,
            prior_image,
            prior_status,
        } => {
            let job_env = match open_job_env(owner_id, env, env_encrypted) {
                Ok(env) => env,
                Err(e) => {
                    tracing::error!(job_id = %job.id, %agent_id, %e, "build worker: job env does not decrypt, failing");
                    fail_job(
                        &state.db,
                        state.signals.as_ref(),
                        job.id,
                        target,
                        "job env could not be decrypted",
                    )
                    .await;
                    fail_agent_terminal(&state.db, agent_id, &state.agent_deletion_hook).await;
                    return;
                }
            };
            // Empty (old job rows) or unrecognized → `Agent`, the pre-existing
            // behavior.
            let workload_kind =
                nasiko_runtime::WorkloadKind::from_db_str(&workload_kind).unwrap_or_default();
            execute_upload_and_deploy(
                &state,
                build_id,
                agent_id,
                owner_id,
                upload_id,
                name,
                std::path::PathBuf::from(&zip_path),
                image_tag,
                ports,
                job_env,
                writable,
                writable_path,
                workload_kind,
                prior_version,
                prior_image,
                prior_status,
            )
            .await;
        }

        BuildJobPayload::Update {
            build_id: _,
            agent_id,
            owner_id,
            agent_owner_id,
            name,
            zip_path,
            image_tag,
            new_version,
            prev_version,
            prev_image,
            prev_status,
            changelog,
            writable,
            writable_path,
        } => {
            let source_data = match zip_path {
                Some(ref path) => match tokio::fs::read(path).await {
                    Ok(data) => Some(data),
                    Err(e) => {
                        tracing::error!(job_id = %job.id, %path, %e, "build worker: cannot read update zip");
                        fail_job(
                            &state.db,
                            state.signals.as_ref(),
                            job.id,
                            target,
                            "failed to read update source",
                        )
                        .await;
                        return;
                    }
                },
                None => None,
            };
            execute_agent_update(
                state.clone(),
                build_id,
                agent_id,
                owner_id,
                agent_owner_id,
                name,
                source_data,
                image_tag,
                new_version,
                prev_version,
                prev_image,
                prev_status,
                changelog,
                writable,
                writable_path,
            )
            .await;
        }

        BuildJobPayload::Rollback {
            rollback_build_id: _,
            agent_id,
            caller_id,
            agent_owner_id,
            agent_name,
            target_version,
            target_image_tag,
            reason,
            writable,
            writable_path,
        } => {
            let target = AgentVersionRow {
                version: target_version,
                image_tag: target_image_tag,
                can_rollback: true,
            };
            execute_agent_rollback(
                state.clone(),
                build_id,
                agent_id,
                caller_id,
                agent_owner_id,
                agent_name,
                target,
                reason,
                writable,
                writable_path,
            )
            .await;
        }

        BuildJobPayload::Clone {
            build_id: _,
            agent_id,
            owner_id,
            upload_id,
            name,
            tar_gz_path,
            image_tag: _,
            ports,
            env,
        } => {
            // This legacy job variant is never actually enqueued anymore
            // (superseded by `GithubClone`), kept for in-flight compat.
            execute_clone_and_deploy(
                &state,
                build_id,
                agent_id,
                owner_id,
                upload_id,
                name,
                std::path::PathBuf::from(&tar_gz_path),
                ports,
                env,
                None,
                // This legacy job variant is never actually enqueued
                // anymore (superseded by `GithubClone`), so there's no
                // snapshot to restore on a version conflict.
                None,
                None,
                None,
            )
            .await;
        }

        BuildJobPayload::GithubClone {
            build_id: _,
            agent_id,
            owner_id,
            upload_id,
            name,
            repo_full_name,
            branch,
            image_tag: _,
            ports,
            env,
            version_override,
            prior_version,
            prior_image,
            prior_status,
        } => {
            execute_github_clone_and_deploy(
                state.clone(),
                build_id,
                agent_id,
                owner_id,
                upload_id,
                name,
                repo_full_name,
                branch,
                ports,
                env,
                version_override,
                prior_version,
                prior_image,
                prior_status,
            )
            .await;
        }

        BuildJobPayload::StandaloneBuild {
            build_id: _,
            agent_id: _,
            agent_name,
            github_url,
            source_key,
            version_tag,
        } => {
            execute_build(
                state.runtime.clone(),
                state.db.clone(),
                build_id,
                agent_name,
                github_url,
                source_key,
                version_tag,
                state.oci_storage.clone(),
                state.http_client.clone(),
                state.config.git_clone_allowed_hosts.clone(),
                state.config.capability_generator_model.clone(),
                state.llm_backend.clone(),
            )
            .await;
        }

        BuildJobPayload::McpServerUpload {
            build_id: _,
            connector_id,
            owner_id,
            name,
            source,
            image_tag,
            env,
        } => {
            let decrypted_env = decrypt_build_secrets(&env, owner_id);
            let build_source = match source {
                McpBuildSourcePayload::Zip { zip_path } => {
                    crate::mcp::build::BuildSource::Zip(std::path::PathBuf::from(zip_path))
                }
                McpBuildSourcePayload::Github { url } => {
                    crate::mcp::build::BuildSource::Github { url }
                }
            };
            crate::mcp::build::execute_mcp_server_build(
                state.runtime.clone(),
                state.db.clone(),
                state.http_client.clone(),
                build_id,
                connector_id,
                owner_id,
                name,
                build_source,
                image_tag,
                decrypted_env,
                state.config.mcp_servers_network.clone(),
                state.config.mcp_upload_default_port,
                state.config.git_clone_allowed_hosts.clone(),
                state.config.agent_runtime.clone(),
                state.config.agent_image_registry.clone(),
                state.config.mcp_upload_max_replicas,
                state.mcp.llm.clone(),
                state.config.mcp_description_model.clone(),
            )
            .await;
            // Rebuild search index so newly synced tools are discoverable.
            if let Err(e) = state.mcp.search_index.rebuild(&state.db).await {
                tracing::warn!(%e, "search index rebuild after MCP build failed");
            }
        }
    }

    // Infer success/failure from the *_builds status written by the execute function.
    let build_status = infer_build_status(&state.db, build_id, job.connector_id.is_some()).await;

    let (status, err) = match build_status.as_deref() {
        Some("success") => {
            tracing::info!(
                job_id = %job.id,
                agent_id = ?job.agent_id,
                connector_id = ?job.connector_id,
                duration_ms = start.elapsed().as_millis(),
                "build worker: job completed"
            );
            ("done", None)
        }
        _ => {
            tracing::error!(job_id = %job.id, agent_id = ?job.agent_id, connector_id = ?job.connector_id, "build worker: job failed");
            (
                "failed",
                Some(
                    "build or deploy step failed — see the relevant *_builds row for details"
                        .to_string(),
                ),
            )
        }
    };

    if status == "failed" {
        fail_job(
            &state.db,
            state.signals.as_ref(),
            job.id,
            target,
            err.as_deref().unwrap_or_default(),
        )
        .await;
    } else {
        mark_job(&state.db, job.id, status, err.as_deref()).await;
    }
    if let (Some(agent_id), "done") = (job.agent_id, status) {
        super::sandbox_smoke::smoke_after_build(&state, agent_id, build_id).await;
    }
    // If the agent was deleted mid-build, the cascade will have deleted this build_jobs row —
    // the UPDATE above is a no-op (0 rows affected) and that's fine.
}

/// Immediately reset a panicked job rather than waiting for the `STUCK_JOB_MINS` sweep.
///
/// `old_attempt` is the pre-increment value from the claim. The DB now holds `old_attempt + 1`.
/// If that value is at or above `MAX_ATTEMPTS`, the job is permanently failed;
/// otherwise it is reset to `pending` for immediate retry.
async fn reset_panicked_job(
    db: &PgPool,
    signals: &dyn SignalSink,
    job_id: Uuid,
    target: JobTarget,
    old_attempt: i32,
    deletion_hook: &Arc<SwappableAgentDeletionHook>,
) {
    if old_attempt >= MAX_ATTEMPTS {
        fail_job(db, signals, job_id, target, "job panicked during execution").await;
        // Also terminalize the agent/connector so any waiting SSE/poll stops (RUN-4,
        // extended to MCP connectors).
        if let Some(agent_id) = target.agent_id {
            fail_agent_terminal(db, agent_id, deletion_hook).await;
        } else if let Some(connector_id) = target.connector_id {
            crate::mcp::build::fail_mcp_connector_terminal(db, connector_id).await;
        }
    } else if let Err(e) =
        sqlx::query("UPDATE build_jobs SET status = 'pending', picked_at = NULL WHERE id = $1")
            .bind(job_id)
            .execute(db)
            .await
    {
        tracing::error!(job_id = %job_id, %e, "build worker: failed to reset panicked job — will recover via periodic sweep");
    } else {
        tracing::warn!(job_id = %job_id, attempt = old_attempt + 1, "build worker: panicked job reset to pending");
    }
}

/// Drive an agent to a terminal state after its build job is permanently failed
/// (exhaustion or panic), so the deploy-status SSE terminates (RUN-4). The normal
/// per-job failure path already marks `agent_builds` via the execute functions;
/// this covers the paths where execution never completed and left the build stuck
/// `building` / the agent `deploying`. Idempotent + status-guarded.
///
/// For first-time deploys (no prior successful builds) the agents row is deleted
/// rather than set to `status='failed'`, so no orphaned record is left. For existing
/// agents that exceeded max attempts on an update/rollback the row is kept (the caller
/// may still want to redeploy or inspect history).
async fn fail_agent_terminal(
    db: &PgPool,
    agent_id: Uuid,
    deletion_hook: &Arc<SwappableAgentDeletionHook>,
) {
    let _ = sqlx::query(
        "UPDATE agent_builds SET status = 'failed', updated_at = now() \
         WHERE agent_id = $1 AND status = 'building'",
    )
    .bind(agent_id)
    .execute(db)
    .await;
    super::utils::delete_agent_or_mark_failed(db, agent_id, deletion_hook).await;
}

/// Reads the terminal status of `build_id` from whichever `*_builds` table
/// actually owns it — `mcp_connector_builds` for an MCP job, `agent_builds`
/// otherwise. `pub` (not `pub(crate)`) so it's directly testable from an
/// integration test without needing to drive a job through the full worker
/// loop just to exercise this branch.
pub async fn infer_build_status(db: &PgPool, build_id: Uuid, is_mcp_job: bool) -> Option<String> {
    if is_mcp_job {
        sqlx::query_scalar("SELECT status FROM mcp_connector_builds WHERE id = $1")
            .bind(build_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
    } else {
        sqlx::query_scalar("SELECT status::text FROM agent_builds WHERE id = $1")
            .bind(build_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten()
    }
}

async fn mark_job(db: &PgPool, id: Uuid, status: &str, error: Option<&str>) {
    if let Err(e) = sqlx::query(
        "UPDATE build_jobs SET status = $2, error_msg = $3, completed_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(status)
    .bind(error)
    .execute(db)
    .await
    {
        tracing::error!(job_id = %id, %e, "build worker: failed to update job status");
    }
}

/// What a build job builds: an agent or an MCP connector, never both.
#[derive(Debug, Clone, Copy)]
struct JobTarget {
    agent_id: Option<Uuid>,
    connector_id: Option<Uuid>,
}

impl JobTarget {
    fn of(job: &BuildJob) -> Self {
        Self {
            agent_id: job.agent_id,
            connector_id: job.connector_id,
        }
    }
}

/// Marks a job `failed` and counts the failure against what it built. Counted from the job the
/// worker holds, not from the row: a failed first deploy deletes its agent, and the cascade
/// takes the job row with it before this runs.
async fn fail_job(db: &PgPool, signals: &dyn SignalSink, id: Uuid, target: JobTarget, error: &str) {
    mark_job(db, id, "failed", Some(error)).await;
    record_build_failure(signals, target);
}

/// Counts one failed build job against what it built.
fn record_build_failure(signals: &dyn SignalSink, target: JobTarget) {
    let entity = match (target.agent_id, target.connector_id) {
        (Some(agent_id), _) => SignalEntity::Agent(agent_id),
        (None, Some(connector_id)) => SignalEntity::Connector(connector_id),
        (None, None) => return,
    };
    signals.record(entity, Signal::BuildFailure, 1);
}

/// Decrypts a `BuildJobPayload::McpServerUpload` job's `env` map — encrypted
/// with the owner's per-user key before being persisted in `build_jobs.payload`
/// JSONB, never plaintext at rest. Mirrors the "inject secrets at execution,
/// not persisted in the payload" precedent (RUN-5) already used for agent LLM
/// secrets. A value that fails to decrypt is dropped, not surfaced as an error
/// — matches the existing silent-drop precedent in
/// `catalog::agent_secrets::resolve_agent_env`.
fn decrypt_build_secrets(env: &HashMap<String, String>, owner_id: Uuid) -> HashMap<String, String> {
    let crypto = nasiko_secrets::SecretsCrypto::for_user(owner_id);
    env.iter()
        .filter_map(|(k, v)| crypto.decrypt(v).ok().map(|dv| (k.clone(), dv)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::upload::McpBuildSourcePayload;
    use super::*;
    use serial_test::serial;
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordedSignals(Mutex<Vec<(SignalEntity, Signal, u64)>>);

    impl SignalSink for RecordedSignals {
        fn record(&self, entity: SignalEntity, signal: Signal, value: u64) {
            self.0
                .lock()
                .expect("recorded signals poisoned")
                .push((entity, signal, value));
        }
    }

    #[test]
    fn a_failed_build_counts_once_against_what_it_built() {
        let (agent, connector) = (Uuid::new_v4(), Uuid::new_v4());
        let signals = RecordedSignals::default();

        for (agent_id, connector_id) in [(Some(agent), None), (None, Some(connector)), (None, None)]
        {
            record_build_failure(
                &signals,
                JobTarget {
                    agent_id,
                    connector_id,
                },
            );
        }

        assert_eq!(
            *signals.0.lock().expect("recorded signals poisoned"),
            vec![
                (SignalEntity::Agent(agent), Signal::BuildFailure, 1),
                (SignalEntity::Connector(connector), Signal::BuildFailure, 1),
            ]
        );
    }

    #[test]
    fn mcp_server_upload_payload_round_trips_through_json() {
        let payload = BuildJobPayload::McpServerUpload {
            build_id: Uuid::new_v4(),
            connector_id: Uuid::new_v4(),
            owner_id: Uuid::new_v4(),
            name: "test-connector".to_string(),
            source: McpBuildSourcePayload::Github {
                url: "https://github.com/example/repo".to_string(),
            },
            image_tag: "test:v1".to_string(),
            env: HashMap::from([("KEY".to_string(), "encrypted-value".to_string())]),
        };
        let json = serde_json::to_value(&payload).unwrap();
        let restored: BuildJobPayload = serde_json::from_value(json).unwrap();
        assert_eq!(payload.build_id(), restored.build_id());
        assert_eq!(payload.label(), restored.label());
    }

    /// Mutates process environment, so it must not overlap another test in
    /// this binary that sets the same variable.
    #[test]
    #[serial]
    fn decrypt_build_secrets_recovers_encrypted_values_and_drops_bad_ones() {
        // 32 bytes of 0x41 ('A'), base64-encoded — same fixture value used by
        // oss/server/tests/common/mod.rs's test harness.
        unsafe {
            std::env::set_var(
                "SECRETS_ENCRYPTION_KEY",
                "QUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUE=",
            );
        }
        let owner_id = Uuid::new_v4();
        let crypto = nasiko_secrets::SecretsCrypto::for_user(owner_id);
        let encrypted = HashMap::from([
            ("STRIPE_KEY".to_string(), crypto.encrypt("sk_live_secret")),
            ("BAD".to_string(), "not-valid-ciphertext".to_string()),
        ]);

        let decrypted = decrypt_build_secrets(&encrypted, owner_id);
        assert_eq!(
            decrypted.get("STRIPE_KEY").map(String::as_str),
            Some("sk_live_secret")
        );
        assert!(
            !decrypted.contains_key("BAD"),
            "undecryptable values must be dropped, not surfaced as garbage"
        );
    }
}
