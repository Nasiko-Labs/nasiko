use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{get, post},
};
use serde::Serialize;
use std::collections::HashMap;
use utoipa::ToSchema;
use uuid::Uuid;

use nasiko_runtime::{ContainerId, DeploymentSpec};

use crate::auth::Claims;
use crate::state::AppState;

/// Marks the agent's newest `agent_deployments` row `status`, and no other. The table is
/// append-only history (every restart, update and upload stops the current row and inserts a new
/// one), so bringing an agent up must touch only the newest row: resurrecting an old one as
/// `running` gives a crash watcher that probes every `starting`/`running` row a phantom
/// deployment to probe and mark crashed. Taking an agent down sweeps every row instead.
pub(crate) async fn record_newest_deployment_status<'e>(
    db: impl sqlx::PgExecutor<'e>,
    agent_id: Uuid,
    status: &str,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE agent_deployments SET status = $2::deployment_status, updated_at = now()
         WHERE id = (
             SELECT id FROM agent_deployments
             WHERE agent_id = $1
             ORDER BY created_at DESC
             LIMIT 1
         ) AND status != $2::deployment_status",
    )
    .bind(agent_id)
    .bind(status)
    .execute(db)
    .await?;
    Ok(())
}

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/deployment/{deployment_id}/restart",
            post(restart_deployment),
        )
        .route("/dev-env", get(dev_env))
}

#[derive(Serialize, ToSchema)]
pub(crate) struct DevEnvResponse {
    env: HashMap<String, String>,
}

/// The platform fallback env vars the CP injects into every deployment
/// (OPENAI_* today). Consumed by `nasiko run` so a local container starts
/// with the same defaults a CP deployment would get. Deployer-gated: anyone
/// who can deploy already receives these values inside the containers they deploy.
#[utoipa::path(
    get,
    path = "/api/agents/dev-env",
    tag = "agents",
    responses(
        (status = 200, description = "Platform fallback env vars", body = DevEnvResponse),
    ),
)]
pub(crate) async fn dev_env(State(state): State<AppState>, _claims: Claims) -> impl IntoResponse {
    axum::Json(serde_json::json!({ "env": state.platform_fallback_env() }))
}

/// Mounted separately from `router()`, under `require_auth` only — each
/// handler checks `can_deploy` (and, for the single-agent lookup, agent
/// access) itself and returns `crate::unavailable()` (200) instead
/// of a blanket 403.
pub fn degradable_router() -> Router<AppState> {
    Router::new()
        .route("/deployments", get(list_deployments))
        .route("/{id}/deployment", get(get_agent_deployment))
}

#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub(crate) struct DeploymentRow {
    id: Uuid,
    agent_id: Uuid,
    build_id: Uuid,
    namespace: String,
    replicas: i16,
    status: String,
    service_url: Option<String>,
    owner_id: Option<Uuid>,
    agent_name: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    crash_reason: Option<String>,
    crashed_at: Option<chrono::DateTime<chrono::Utc>>,
    last_logs: Option<String>,
    restart_count: i32,
    k8s_deployment_name: Option<String>,
}

#[derive(sqlx::FromRow)]
struct AgentDeployInfo {
    name: String,
    image: String,
    agent_id: Uuid,
    build_id: Option<Uuid>,
    /// The agent's real current owner (`agents.owner_id`, never null) — not
    /// `agent_deployments.owner_id`, which is a nullable audit column that can
    /// go stale/null (`ON DELETE SET NULL`) independent of who owns the agent
    /// today. Used both for the new `agent_deployments` row below and to
    /// namespace the `--writable` memory subpath (`DeploymentSpec::owner_id`).
    owner_id: Uuid,
    /// DB-recorded deployment status — used to guard restart against already-live agents.
    status: String,
    /// Stored ports from migration 013 — None for agents deployed before the migration.
    spec_ports: Option<Vec<i32>>,
    /// Stored image from migration 013 — None falls back to agents.image.
    spec_image: Option<String>,
    /// K8s deployment name when running on Kubernetes. None for Docker agents.
    k8s_deployment_name: Option<String>,
    /// `agents.writable` — carried forward so a restart doesn't drop the agent's
    /// persistent-storage mount (same reasoning as update/rollback).
    writable: bool,
    /// `agents.writable_path` — same carry-forward reasoning as `writable`.
    writable_path: Option<String>,
}

// ─── GET /deployments ────────────────────────────────────────────────────────

/// List the caller's deployments (superuser → all, newest 50 first), skipping
/// soft-deleted agents — their rows are history, not deployments. Callers
/// below deployer role get `200 {"available": false}` instead of an error —
/// see `nasiko_server::unavailable`.
#[utoipa::path(
    get,
    path = "/api/agents/deployments",
    tag = "agents",
    responses(
        (status = 200, description = "Deployments, or `{\"available\": false}` if the caller can't deploy", body = [DeploymentRow]),
    ),
)]
pub(crate) async fn list_deployments(
    State(state): State<AppState>,
    claims: Claims,
) -> impl IntoResponse {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return crate::unavailable();
    }
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    let manages = !claims.is_superuser && crate::acl::manages_all(&state, &claims).await;
    let rows = if claims.is_superuser {
        sqlx::query_as::<_, DeploymentRow>(
            "SELECT d.id, d.agent_id, d.build_id, d.namespace, d.replicas,
                    d.status::text as status, d.service_url, d.owner_id,
                    a.name as agent_name, d.created_at,
                    d.crash_reason, d.crashed_at, d.last_logs, d.restart_count,
                    d.k8s_deployment_name
             FROM agent_deployments d
             JOIN agents a ON a.id = d.agent_id AND a.deleted_at IS NULL
             ORDER BY d.created_at DESC LIMIT 50",
        )
        .fetch_all(&state.db)
        .await
    } else {
        let reach = if manages {
            format!(" OR {}", crate::acl::workspace_reach_sql("a"))
        } else {
            String::new()
        };
        sqlx::query_as::<_, DeploymentRow>(&format!(
            "SELECT d.id, d.agent_id, d.build_id, d.namespace, d.replicas,
                    d.status::text as status, d.service_url, d.owner_id,
                    a.name as agent_name, d.created_at,
                    d.crash_reason, d.crashed_at, d.last_logs, d.restart_count,
                    d.k8s_deployment_name
             FROM agent_deployments d
             JOIN agents a ON a.id = d.agent_id AND a.deleted_at IS NULL
             WHERE d.owner_id = $1{reach}
             ORDER BY d.created_at DESC LIMIT 50"
        ))
        .bind(user_id)
        .fetch_all(&state.db)
        .await
    };

    match rows {
        Ok(rows) => Json(rows).into_response(),
        Err(e) => {
            tracing::error!(%e, "list_deployments db error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ─── GET /{id}/deployment ────────────────────────────────────────────────────

/// Get an agent's current (non-stopped) deployment. Callers who can't deploy
/// or can't access the agent get `200 {"available": false}` instead of an error.
#[utoipa::path(
    get,
    path = "/api/agents/{id}/deployment",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    responses(
        (status = 200, description = "Deployment, or `{\"available\": false}`", body = DeploymentRow),
        (status = 404, description = "No non-stopped deployment for this agent"),
    ),
)]
pub(crate) async fn get_agent_deployment(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
) -> impl IntoResponse {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return crate::unavailable();
    }

    if !crate::acl::can_access_agent(&state, &claims, agent_id).await {
        return crate::unavailable();
    }

    match sqlx::query_as::<_, DeploymentRow>(
        "SELECT d.id, d.agent_id, d.build_id, d.namespace, d.replicas,
                d.status::text as status, d.service_url, d.owner_id,
                a.name as agent_name, d.created_at,
                d.crash_reason, d.crashed_at, d.last_logs, d.restart_count,
                d.k8s_deployment_name
         FROM agent_deployments d
         LEFT JOIN agents a ON a.id = d.agent_id
         WHERE d.agent_id = $1 AND d.status != 'stopped'
         ORDER BY d.created_at DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(row)) => Json(row).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(%e, %agent_id, "get_agent_deployment db error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

/// Best-effort revert of the `starting` mark applied before a runtime restart
/// attempt, used only when the runtime call itself fails (so the deployment
/// truly is back at its pre-attempt state, not just claimed to be) — never
/// call this once a runtime deploy/restart has actually succeeded.
async fn revert_starting_status(state: &AppState, deployment_id: Uuid, original_status: &str) {
    if let Err(e) =
        sqlx::query("UPDATE agent_deployments SET status = $2::deployment_status, updated_at = now() WHERE id = $1")
            .bind(deployment_id)
            .bind(original_status)
            .execute(&state.db)
            .await
    {
        tracing::error!(%e, %deployment_id, original_status, "restart_deployment: failed to revert starting status after runtime failure");
    }
}

// ─── POST /deployment/{id}/restart ──────────────────────────────────────────

/// Response envelope for `restart_deployment` — documents the shape of the ad
/// hoc `serde_json::json!` object the handler returns. `deployment_id` is
/// omitted if the runtime restart succeeded but bookkeeping failed;
/// `warnings` is omitted entirely when empty.
#[derive(Serialize, ToSchema)]
pub(crate) struct RestartDeploymentResponse {
    deployment_id: Option<Uuid>,
    warnings: Option<Vec<String>>,
}

/// Restart an agent's deployment (K8s: scale-to-1; Docker: destroy + recreate).
/// Owner-or-superuser only.
#[utoipa::path(
    post,
    path = "/api/agents/deployment/{deployment_id}/restart",
    tag = "agents",
    params(
        ("deployment_id" = Uuid, Path, description = "Deployment id"),
    ),
    responses(
        (status = 200, description = "Restarted", body = RestartDeploymentResponse),
        (status = 403, description = "Caller does not own this deployment"),
        (status = 404, description = "No such deployment"),
        (status = 409, description = "Deployment is already running or starting"),
    ),
)]
pub(crate) async fn restart_deployment(
    State(state): State<AppState>,
    claims: Claims,
    Path(deployment_id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Fetch deployment and agent info together, including stored spec columns. A deleted
    // agent's deployment rows are history: restarting one would bring the agent back, and the
    // owner check below lets a superuser through for it.
    let info = match sqlx::query_as::<_, AgentDeployInfo>(
        "SELECT a.name, a.image, a.id as agent_id, a.writable, a.writable_path, a.owner_id,
                d.build_id, d.status::text as status,
                d.spec_ports, d.spec_image, d.k8s_deployment_name
         FROM agent_deployments d
         JOIN agents a ON a.id = d.agent_id AND a.deleted_at IS NULL
         WHERE d.id = $1",
    )
    .bind(deployment_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(r)) => r,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(%e, %deployment_id, "restart_deployment: fetch error");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    // Manage reach only. Deliberately stricter than read access:
    // any deployer-role user can READ a public agent, but only someone who may
    // manage it may restart it — restarting causes destroy + recreate which
    // is a denial-of-service if granted too broadly.
    if info.owner_id != user_id
        && !crate::acl::can_manage_agent(&state, &claims, info.agent_id).await
    {
        return StatusCode::FORBIDDEN.into_response();
    }

    // Atomic mark-starting BEFORE touching the runtime: two concurrent restart
    // calls for the same deployment could both pass a plain read-then-check
    // (both see status='stopped' at fetch time) and then both race to
    // destroy/recreate the same container. This conditional UPDATE is the real
    // guard — the WHERE clause re-checks live DB state at write time, not the
    // possibly-stale value from the SELECT above, so only one caller can win
    // the transition; the other gets 409 immediately, before any runtime call.
    let original_status = info.status.clone();
    let transitioned = match sqlx::query(
        "UPDATE agent_deployments SET status = 'starting', updated_at = now()
         WHERE id = $1 AND status NOT IN ('running', 'starting')",
    )
    .bind(deployment_id)
    .execute(&state.db)
    .await
    {
        Ok(result) => result.rows_affected() > 0,
        Err(e) => {
            tracing::error!(%e, %deployment_id, "restart_deployment: failed to mark deployment starting");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    if !transitioned {
        return (StatusCode::CONFLICT, "agent is already running or starting").into_response();
    }

    // Resolve stored ports; fall back to the default port for pre-migration agents.
    let ports: Vec<u16> = if let Some(stored) = info.spec_ports.filter(|v| !v.is_empty()) {
        tracing::info!(agent_id = %info.agent_id, ports = ?stored, "restart: using stored spec ports");
        stored.into_iter().map(|p| p as u16).collect()
    } else {
        tracing::warn!(agent_id = %info.agent_id, "restart: spec_ports not stored, falling back to the default port");
        vec![crate::agents::DEFAULT_AGENT_PORT]
    };

    // Resolve stored image; fall back to agents.image for pre-migration agents.
    let image = info.spec_image.unwrap_or_else(|| info.image.clone());

    // Resolve agent environment (platform vars + agent-specific secrets).
    // Platform credentials rotate on restart and reach the pod via the K8s secret
    // refresh below, or the Docker recreate's env.
    // Same image comes back, so a durable agent stays durable.
    // Read before the deploy env is built, as on every deploy path.
    let scaling = state.agent_scaling.begin_deploy(info.agent_id).await;
    // Only the Docker branch applies the plan; a failed read is handled there, so the K8s
    // scale-to-1 path is not failed by it.
    let plan = scaling.plan().await;
    let secrets = crate::agents::deploy_env::build(
        &state,
        info.agent_id,
        info.owner_id,
        Default::default(),
        crate::agents::deploy_env::StateModeOnDeploy::Keep,
    )
    .await;

    if let Some(k8s_name) = &info.k8s_deployment_name {
        // ── K8s path: scale-to-1 (avoids tearing down and recreating the Deployment) ──
        // k8s_deployment_name stores the ContainerId value persisted at deploy time.
        // Pre-fix agents have agent_name here; post-fix agents have the UUID.
        // Either way, the stored value is what K8s knows about — use it as-is.
        tracing::info!(agent_id = %info.agent_id, k8s_name, "restart: using K8s scale-to-1 path");
        let k8s_id = ContainerId::new(k8s_name);

        // Refresh the K8s Secret before scaling up so that secrets rotated while
        // the agent was stopped are picked up without requiring a full redeploy.
        // Non-fatal: proceed with scale-to-1 even if the Secret update fails —
        // the pod will start with the previously applied values.
        if let Err(e) = state
            .runtime
            .refresh_secrets(&k8s_id, &info.name, secrets)
            .await
        {
            tracing::warn!(%e, %deployment_id, k8s_name, "restart: failed to refresh K8s secret (using existing values)");
        }

        // Use restart() (not scale(1)) so the KEDA ScaledObject the crash-loop
        // guardian may have deleted before scaling to 0 gets re-applied on the way
        // back up (RUN-8) — calling scale() directly here bypassed that recovery.
        if let Err(e) = state.runtime.restart(&k8s_id).await {
            tracing::error!(%e, %deployment_id, k8s_name, "restart_deployment: restart failed");
            revert_starting_status(&state, deployment_id, &original_status).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    } else {
        // ── Docker path: destroy + recreate (UUID-keyed) ─────────────────────────────
        // Post-fix containers use the agent UUID as ContainerId; pre-fix containers
        // used the agent name. Try UUID first; fall back to name to avoid leaving a
        // stale name-based container running alongside the new UUID-based one.
        let plan = match plan {
            Ok(plan) => plan,
            Err(e) => {
                tracing::error!(%e, %deployment_id, "restart_deployment: could not read the deploy plan");
                revert_starting_status(&state, deployment_id, &original_status).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };
        let uuid_id = ContainerId::from_uuid(info.agent_id);
        let name_id = ContainerId::new(&info.name);
        if state.runtime.destroy(&uuid_id).await.is_err() {
            let _ = state.runtime.destroy(&name_id).await;
        }

        let spec = DeploymentSpec {
            container_id: uuid_id,
            name: info.name.clone(),
            image: image.clone(),
            ports: ports.clone(),
            env_vars: secrets,
            min_replicas: plan.bounds.min,
            max_replicas: plan.bounds.max,
            replica_target: plan.bounds.target,
            // The agent's own CPU and memory (OSS migration 0101), so a restart keeps
            // them. An agent with none keeps the runtime default (0.5 CPU / 512 MiB) this
            // path has always restarted with.
            resources: (!plan.resources.is_default())
                .then(|| plan.resources.limits(&state.config.agent_default_memory)),
            // Docker-only path (see the `if`/`else` above) — these fields are
            // meaningless to DockerRuntime.
            image_pull_secret_name: None,
            image_pull_credential_seed: None,
            harden: false,
            network_override: None,
            workload_kind: Default::default(),
            writable: info.writable,
            writable_path: info.writable_path.clone(),
            owner_id: info.owner_id,
            force_pull: false,
            parkable: plan.parkable,
            overrides: Default::default(),
        };

        match scaling.deploy(&spec).await {
            Ok(status) => {
                let agent_url = status.endpoint.unwrap_or_default();
                if let Err(e) = sqlx::query(
                    "UPDATE agents SET status = 'running', url = $2, updated_at = now() WHERE id = $1",
                )
                .bind(info.agent_id)
                .bind(&agent_url)
                .execute(&state.db)
                .await
                {
                    // Runtime redeploy already succeeded — this only means the catalog
                    // row's status/url is stale until the next reconcile. Surface it in
                    // logs (SRV-5) rather than silently swallowing it.
                    tracing::error!(%e, %deployment_id, agent_id = %info.agent_id, "restart_deployment: failed to update agent status/url after successful redeploy — catalog row stale until next reconcile");
                }
            }
            Err(e) => {
                tracing::error!(%e, %deployment_id, "restart_deployment: deploy failed");
                revert_starting_status(&state, deployment_id, &original_status).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        }
    }

    // Mark old deployment stopped and insert the new deployment row atomically.
    // The runtime-level restart/redeploy above already succeeded at this point,
    // so a failure here must not silently leave the agent running with a stale
    // 'starting'/old row and no live 'running' row for the guardian to find —
    // previously these were two independent writes, so the old row could end
    // up 'stopped' while the new-row insert failed, orphaning the agent
    // (untracked, but actually running). One transaction: either both land or
    // neither does, leaving the row at 'starting' (not silently 'stopped')
    // for the next reconcile to pick up. The new row's crash fields (crash_
    // reason/crashed_at/last_logs/pod_name = NULL, restart_count = 0) come from
    // the table's own column defaults — no separate clearing UPDATE needed for
    // a freshly inserted row.
    let mut warnings: Vec<&'static str> = Vec::new();
    let new_deploy_id: Option<Uuid> = 'bookkeeping: {
        let mut tx = match state.db.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(%e, %deployment_id, "restart_deployment: failed to begin bookkeeping tx");
                warnings.push("failed to record deployment bookkeeping; agent is running but untracked — needs reconciliation");
                break 'bookkeeping None;
            }
        };

        if let Err(e) = sqlx::query(
            "UPDATE agent_deployments SET status = 'stopped', updated_at = now() WHERE id = $1",
        )
        .bind(deployment_id)
        .execute(&mut *tx)
        .await
        {
            tracing::error!(%e, %deployment_id, "restart_deployment: failed to mark previous deployment stopped");
            warnings.push("failed to record deployment bookkeeping; agent is running but untracked — needs reconciliation");
            break 'bookkeeping None;
        }

        // Carry identity + spec forward so the guardian and a subsequent restart
        // keep working after this restart (RUN-3): k8s_deployment_name = agent
        // UUID string, plus the ports/image this deployment actually used.
        let inserted: Option<Uuid> = match sqlx::query_scalar(
            "INSERT INTO agent_deployments (agent_id, build_id, status, owner_id, k8s_deployment_name, spec_ports, spec_image)
             VALUES ($1, $2, 'running', $3, $4, $5, $6)
             RETURNING id",
        )
        .bind(info.agent_id)
        .bind(info.build_id)
        .bind(info.owner_id)
        .bind(info.agent_id.to_string())
        .bind(ports.iter().map(|&p| p as i32).collect::<Vec<i32>>())
        .bind(&image)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(id) => id,
            Err(e) => {
                tracing::error!(%e, %deployment_id, agent_id = %info.agent_id, "restart_deployment: failed to record new deployment row — agent is running but untracked, needs reconciliation");
                warnings.push("failed to record deployment bookkeeping; agent is running but untracked — needs reconciliation");
                break 'bookkeeping None;
            }
        };

        if let Err(e) = tx.commit().await {
            tracing::error!(%e, %deployment_id, "restart_deployment: failed to commit bookkeeping tx");
            warnings.push("failed to record deployment bookkeeping; agent is running but untracked — needs reconciliation");
            break 'bookkeeping None;
        }

        inserted
    };

    let mut body = serde_json::json!({});
    if let Some(id) = new_deploy_id {
        body["deployment_id"] = serde_json::json!(id);
    }
    if !warnings.is_empty() {
        body["warnings"] = serde_json::json!(warnings);
    }
    crate::acl::audit_change(
        &state,
        &claims,
        crate::resource_audit::ResourceKind::Agent,
        info.agent_id,
        Some(info.owner_id),
        "agent.deployment.restart",
    )
    .await;
    (StatusCode::OK, Json(body)).into_response()
}
