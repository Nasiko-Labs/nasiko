use std::collections::HashMap;
use std::convert::Infallible;
use std::path::PathBuf;
use std::time::Duration;

use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Multipart, Path, Query, State},
    http::StatusCode,
    response::{
        IntoResponse,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use nasiko_runtime::DeploymentStatus;

use crate::agent_scaling::{ParkingPolicy, save_parking_policy};
use crate::auth::Claims;
use crate::build::routes::extract_zip_from_file;
use crate::build::{self, BuildStatus};
use crate::state::AppState;

use super::utils::{
    record_failed_build_output, set_build_status, set_upload_status, store_build_logs,
};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/upload", post(upload_and_deploy))
        .layer(DefaultBodyLimit::max(MAX_UPLOAD_BYTES as usize))
}

/// Mounted separately from `router()`, under `require_auth` only — each
/// handler checks `can_deploy` itself (matching who could reach these
/// before) and returns `crate::unavailable()` (200) instead of a
/// blanket 403.
pub fn degradable_router() -> Router<AppState> {
    Router::new()
        .route("/uploads", get(list_upload_status))
        .route("/uploads/{upload_id}", get(get_upload_status))
        .route("/deploys/{build_id}/stream", get(deploy_status_sse))
}

pub fn user_routes() -> Router<AppState> {
    Router::new().route("/my-uploads", get(list_upload_agents))
}

/// Routes mounted at the top-level `/api` — not nested under `/agents`.
pub fn status_router() -> Router<AppState> {
    Router::new().route("/upload-status", get(list_upload_status))
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UploadQueuedData {
    pub success: bool,
    pub agent_name: String,
    pub agent_id: String,
    pub build_id: String,
    pub status: &'static str,
    pub capabilities_generated: bool,
    pub orchestration_triggered: bool,
    pub validation_errors: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct UploadAndDeployResponse {
    pub data: UploadQueuedData,
    pub status_code: u16,
    pub message: String,
}

/// Multipart form for `POST /agents/upload` — a `.zip` `source`/`file` field
/// (an `AgentCard.json` + `Dockerfile` package) plus agent metadata fields.
#[derive(ToSchema)]
#[allow(dead_code)]
pub(crate) struct UploadAndDeployForm {
    #[schema(value_type = String, format = Binary)]
    source: Vec<u8>,
    name: String,
    version_tag: Option<String>,
    /// `openai` (default) | `anthropic` | `gemini` — which SDK the agent's code speaks.
    inbound_format: Option<String>,
    /// Comma-separated container ports (defaults to `8000`).
    ports: Option<String>,
    /// JSON object of extra env vars, e.g. `{"FOO":"bar"}`.
    env: Option<String>,
    /// `"true"`/`"false"` to mount / not mount a persistent, private-per-agent
    /// directory at `/workspace`. Tri-state: omit the field to keep an existing
    /// agent's stored setting (false for a new agent) — the CLI only sends it
    /// when `--writable` was passed.
    writable: Option<String>,
    /// Container-side mount target for the writable volume (`--writable-path`).
    /// Absolute path; implies `writable`. Omit to keep an existing agent's
    /// stored path (`/workspace` for a new agent).
    writable_path: Option<String>,
    /// `agent` (default) | `mcp_connector` | `acp_coding_agent` — the workload
    /// kind. `acp_coding_agent` registers an ACP coding agent, deployed port-less
    /// and driven over a stdio turn. Tri-state like `writable`: omit to keep an
    /// existing agent's stored kind (`agent` for a new agent) — the CLI only
    /// sends it when `--coding-agent` (or an AgentCard `workloadKind`) applies.
    workload_kind: Option<String>,
    /// `auto` (default: the platform parks the agent when idle) | `resident` (always
    /// running). Omit to keep an existing agent's stored policy.
    parking_policy: Option<String>,
    /// `"true"`/`"false"` — human-in-the-loop approval for a coding agent's tool
    /// use. Tri-state like `writable`: omit to take the default for the kind on a
    /// new agent (ON for `acp_coding_agent`, OFF otherwise) and to keep an existing
    /// agent's stored setting — the CLI only sends it when `--hitl`/`--no-hitl`
    /// was passed.
    hitl: Option<String>,
}

#[derive(Debug, Serialize, ToSchema, sqlx::FromRow)]
pub(crate) struct UploadStatusRow {
    id: Uuid,
    upload_id: String,
    agent_id: Option<Uuid>,
    agent_name: String,
    status: String,
    owner_id: Option<Uuid>,
    error_message: Option<String>,
    agent_url: Option<String>,
    created_at: chrono::DateTime<chrono::Utc>,
    updated_at: chrono::DateTime<chrono::Utc>,
    /// The last lines of a failed build's output ([`super::utils::record_failed_build_output`]).
    build_log_tail: Option<String>,
    /// Why a failed upload failed ([`super::failure::FailureCode`]).
    failure_code: Option<String>,
}

/// The columns of an [`UploadStatusRow`], over `upload_status us`.
const UPLOAD_STATUS_COLUMNS: &str = "us.id, us.upload_id, us.agent_id, us.agent_name, \
     us.status::text as status, us.owner_id, us.error_message, a.url as agent_url, \
     us.created_at, us.updated_at, us.metadata->>'build_log_tail' AS build_log_tail, \
     us.metadata->>'failure_code' AS failure_code";

/// [`UPLOAD_STATUS_COLUMNS`] for a listing: the same shape with no build output, which can be
/// 8 KiB an upload; a client reads one upload's status for it.
const UPLOAD_LIST_COLUMNS: &str = "us.id, us.upload_id, us.agent_id, us.agent_name, \
     us.status::text as status, us.owner_id, us.error_message, a.url as agent_url, \
     us.created_at, us.updated_at, NULL::text AS build_log_tail, \
     us.metadata->>'failure_code' AS failure_code";

#[derive(Debug, sqlx::FromRow)]
struct BuildStatusRow {
    status: BuildStatus,
}

/// Payload stored in build_jobs.payload JSONB. The `kind` tag selects the dispatch path in
/// `build_worker`. All variants must include everything the worker needs — no DB re-reads.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum BuildJobPayload {
    /// Initial upload-and-deploy (POST /api/agents/upload-and-deploy).
    Upload {
        build_id: Uuid,
        agent_id: Uuid,
        owner_id: Uuid,
        upload_id: String,
        name: String,
        /// Absolute path to the zip file on disk (streamed there by the upload handler).
        zip_path: String,
        image_tag: String,
        ports: Vec<u16>,
        /// The caller's own `env` field. Values are sealed (`seal_job_env`) when
        /// `env_encrypted` is set; rows queued before sealing existed carry plaintext and no
        /// flag, and are still read (`open_job_env`).
        env: HashMap<String, String>,
        #[serde(default)]
        env_encrypted: bool,
        writable: bool,
        /// `--writable-path`; `None` = `/workspace`. `#[serde(default)]` so
        /// job rows queued before this field existed still deserialize.
        #[serde(default)]
        writable_path: Option<String>,
        /// The agent's workload kind as its `agents.workload_kind` token. Empty
        /// (`#[serde(default)]`) for job rows queued before this field existed —
        /// those deserialize to `""`, which the worker reads as the default
        /// `agent` (an HTTP agent), preserving their behavior.
        #[serde(default)]
        workload_kind: String,
        /// The agent's `version`/`image`/`status` before this upload overwrote them with the
        /// placeholder, `None` for a new agent: put back if the runtime declines the deploy.
        /// `#[serde(default)]` so job rows queued before these fields existed still
        /// deserialize (a declined deploy then ends as it always did).
        #[serde(default)]
        prior_version: Option<String>,
        #[serde(default)]
        prior_image: Option<String>,
        #[serde(default)]
        prior_status: Option<String>,
    },
    /// In-place agent update (PUT /api/agents/{id}/update).
    Update {
        build_id: Uuid,
        agent_id: Uuid,
        /// The caller who triggered this update (may differ from the agent's owner —
        /// a superuser or ACL-grantee can update another user's agent). Used only for
        /// status/audit tracking (`set_upload_status`, `build_jobs.owner_id`).
        owner_id: Uuid,
        /// The agent's actual `agents.owner_id` — always the true owner, regardless of
        /// who triggered the update. This is what must be injected into the LLM router
        /// JWT and persisted to `agent_deployments.owner_id`, so the agent keeps
        /// resolving its real owner's secrets/llm_config, not the caller's.
        agent_owner_id: Uuid,
        name: String,
        /// Path to uploaded zip on disk, or `None` for a GitHub re-deploy.
        zip_path: Option<String>,
        image_tag: String,
        new_version: String,
        prev_version: String,
        prev_image: Option<String>,
        /// The agent's `status` before the update marked it deploying: put back if the runtime
        /// declines the deploy. `#[serde(default)]` for job rows queued before this field existed.
        #[serde(default)]
        prev_status: Option<String>,
        changelog: Option<String>,
        /// Carried forward from `agents.writable` — this endpoint has no flag of
        /// its own to set it (see `update_agent`'s fetch of the agent row).
        writable: bool,
        /// Carried forward from `agents.writable_path`, same reasoning.
        #[serde(default)]
        writable_path: Option<String>,
    },
    /// Rollback to a prior version (POST /api/agents/{id}/rollback).
    Rollback {
        rollback_build_id: Uuid,
        agent_id: Uuid,
        /// Whoever triggered the rollback (may differ from the agent's owner — a
        /// superuser or ACL-grantee can roll back another user's agent). Used only
        /// for status/audit tracking (`agent_builds.triggered_by`).
        caller_id: Uuid,
        /// The agent's actual `agents.owner_id` — see the identical field on
        /// `Update` for why this must be kept separate from `caller_id`.
        agent_owner_id: Uuid,
        agent_name: String,
        target_version: String,
        target_image_tag: String,
        reason: Option<String>,
        /// Carried forward from `agents.writable` — same reasoning as
        /// `Update::writable`.
        writable: bool,
        /// Carried forward from `agents.writable_path`, same reasoning.
        #[serde(default)]
        writable_path: Option<String>,
    },
    /// Standalone image build without deploy (POST /api/build/builds).
    StandaloneBuild {
        build_id: Uuid,
        agent_id: Uuid,
        agent_name: String,
        github_url: Option<String>,
        source_key: Option<String>,
        version_tag: String,
        /// Who asked for the build. Absent on jobs queued before it was recorded.
        #[serde(default)]
        requested_by: Option<Uuid>,
    },
    /// GitHub clone-and-deploy (POST /api/github/clone).
    Clone {
        build_id: Uuid,
        agent_id: Uuid,
        owner_id: Uuid,
        upload_id: String,
        name: String,
        /// Absolute path to the `.tar.gz` archive on disk.
        tar_gz_path: String,
        image_tag: String,
        ports: Vec<u16>,
        env: HashMap<String, String>,
    },
    /// GitHub clone-and-deploy via build worker (POST /api/github/clone).
    ///
    /// Unlike `Clone`, the git clone runs inside the build worker rather than the
    /// HTTP handler — the handler returns 202 immediately and the worker retries
    /// on transient failures.
    GithubClone {
        build_id: Uuid,
        agent_id: Uuid,
        owner_id: Uuid,
        upload_id: String,
        name: String,
        repo_full_name: String,
        branch: String,
        image_tag: String,
        ports: Vec<u16>,
        env: HashMap<String, String>,
        /// User-chosen version overriding whatever the cloned source
        /// declares (e.g. an auto-suggested patch bump after a conflict).
        /// Versions are immutable, so there's no overwrite option.
        #[serde(default)]
        version_override: Option<String>,
        /// This agent's `version`/`image`/`status` before the queueing
        /// handler optimistically overwrote them with a placeholder —
        /// `None` for a brand-new agent. Restored verbatim if this clone is
        /// rejected for a version conflict before any build/deploy runs.
        #[serde(default)]
        prior_version: Option<String>,
        #[serde(default)]
        prior_image: Option<String>,
        #[serde(default)]
        prior_status: Option<String>,
    },
    /// MCP-server-upload build+deploy (POST /api/mcp/connectors/upload or
    /// /upload-github). `env` is encrypted (owner-scoped) at rest in this
    /// JSONB payload — see `build_worker::decrypt_build_secrets`, which
    /// decrypts it immediately before use and never persists the plaintext.
    McpServerUpload {
        build_id: Uuid,
        connector_id: Uuid,
        owner_id: Uuid,
        name: String,
        source: McpBuildSourcePayload,
        image_tag: String,
        env: HashMap<String, String>,
    },
}

/// Seals the values of a job's `env` with the owner's key, so a user's secrets are never
/// plaintext in `build_jobs.payload`. The same scheme MCP connector builds use.
pub fn seal_job_env(owner_id: Uuid, env: HashMap<String, String>) -> HashMap<String, String> {
    let crypto = nasiko_secrets::SecretsCrypto::for_user(owner_id);
    env.into_iter()
        .map(|(key, value)| (key, crypto.encrypt(&value)))
        .collect()
}

/// Reverses [`seal_job_env`]; plaintext (`encrypted == false`, a row queued before sealing
/// existed) passes through. A sealed value that does not open is an error, not a dropped key:
/// deploying without a variable the user set would fail later and more confusingly.
pub fn open_job_env(
    owner_id: Uuid,
    env: HashMap<String, String>,
    encrypted: bool,
) -> Result<HashMap<String, String>, nasiko_secrets::SecretsError> {
    if !encrypted {
        return Ok(env);
    }
    let crypto = nasiko_secrets::SecretsCrypto::for_user(owner_id);
    env.into_iter()
        .map(|(key, value)| Ok((key, crypto.decrypt(&value)?)))
        .collect()
}

/// Source payload for `BuildJobPayload::McpServerUpload` — mirrors
/// `crate::mcp::build::BuildSource`, but serializable (that type is
/// constructed fresh per build and never itself persisted).
#[derive(Debug, Serialize, Deserialize)]
pub enum McpBuildSourcePayload {
    Zip { zip_path: String },
    Github { url: String },
}

impl BuildJobPayload {
    pub fn build_id(&self) -> Uuid {
        match self {
            Self::Upload { build_id, .. }
            | Self::Update { build_id, .. }
            | Self::StandaloneBuild { build_id, .. }
            | Self::Clone { build_id, .. }
            | Self::GithubClone { build_id, .. }
            | Self::McpServerUpload { build_id, .. } => *build_id,
            Self::Rollback {
                rollback_build_id, ..
            } => *rollback_build_id,
        }
    }

    pub fn label(&self) -> &str {
        match self {
            Self::Upload { name, .. }
            | Self::Update { name, .. }
            | Self::Clone { name, .. }
            | Self::GithubClone { name, .. }
            | Self::McpServerUpload { name, .. } => name,
            Self::Rollback { agent_name, .. } | Self::StandaloneBuild { agent_name, .. } => {
                agent_name
            }
        }
    }
}

const MAX_UPLOAD_BYTES: u64 = 100 * 1024 * 1024; // 100 MiB

// ─── POST /upload-and-deploy ─────────────────────────────────────────────────

/// Register a new agent from a source zip and queue an asynchronous
/// build-and-deploy job (poll via `/uploads/{upload_id}` or
/// `/deploys/{build_id}/stream`). Deployer role required.
#[utoipa::path(
    post,
    path = "/api/agents/upload",
    tag = "agents",
    request_body(content = UploadAndDeployForm, content_type = "multipart/form-data"),
    responses(
        (status = 202, description = "Build queued", body = UploadAndDeployResponse),
        (status = 400, description = "Missing/invalid name, version_tag, parking_policy, or source zip"),
        (status = 413, description = "Upload exceeds 100 MiB limit"),
    ),
)]
pub(crate) async fn upload_and_deploy(
    State(state): State<AppState>,
    claims: Claims,
    mut multipart: Multipart,
) -> impl IntoResponse {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    let mut name: Option<String> = None;
    let mut version_tag: Option<String> = None;
    let mut zip_path: Option<PathBuf> = None;
    let mut ports: Vec<u16> = vec![];
    let mut env: HashMap<String, String> = HashMap::new();
    // Which LLM SDK the agent's code speaks (drives gateway env injection). Default openai.
    let mut inbound_format: Option<String> = None;
    // Mounts a persistent, private-per-agent directory at /workspace (see
    // DeploymentSpec::writable's doc comment). Tri-state: the CLI omits the
    // field entirely unless `--writable` was passed, and for an existing agent
    // "not specified" must mean "keep the stored value" — collapsing it to
    // false would silently detach the agent from its volume on every plain
    // re-upload of a new version. None = carry forward (false for a new agent).
    let mut writable: Option<bool> = None;
    // Container-side mount target (--writable-path); implies `writable`.
    // Tri-state for the same reason: an unspecified path must not move an
    // existing agent's mount back to /workspace.
    let mut writable_path: Option<String> = None;
    // Workload kind (`acp_coding_agent` for a coding agent). Tri-state like
    // `writable`: None = keep the stored kind (`agent` for a new agent), so a
    // plain re-upload never silently demotes a coding agent back to HTTP.
    let mut workload_kind: Option<String> = None;
    // `auto`/`resident`. Tri-state like `writable`: None = keep the stored policy (`auto`
    // for a new agent).
    let mut parking_policy: Option<String> = None;
    // Human-in-the-loop approval for a coding agent. Tri-state like `writable`:
    // None = take the kind's default on a new agent (on for a coding agent, off
    // otherwise) and keep the stored value on a re-upload. The CLI only sends it
    // when `--hitl`/`--no-hitl` was passed.
    let mut hitl: Option<bool> = None;

    while let Ok(Some(field)) = multipart.next_field().await {
        match field.name().unwrap_or("") {
            "name" | "agent_name" => name = field.text().await.ok(),
            "version_tag" => version_tag = field.text().await.ok(),
            "inbound_format" => inbound_format = field.text().await.ok(),
            "writable" => {
                // Anything other than an explicit true/false (unreadable field,
                // junk value) counts as "not specified", not as false.
                writable = match field.text().await.ok().as_deref() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                };
            }
            "writable_path" => {
                writable_path = field.text().await.ok().filter(|s| !s.is_empty());
            }
            "workload_kind" => {
                workload_kind = field.text().await.ok().filter(|s| !s.is_empty());
            }
            "parking_policy" => parking_policy = field.text().await.ok(),
            "hitl" => {
                // Tri-state like `writable`: only an explicit true/false counts;
                // anything else is "not specified".
                hitl = match field.text().await.ok().as_deref() {
                    Some("true") => Some(true),
                    Some("false") => Some(false),
                    _ => None,
                };
            }
            "source" | "file" => {
                use crate::multipart_util::{StreamUploadError, stream_field_to_fresh_temp_file};
                match stream_field_to_fresh_temp_file(
                    "nasiko-upload",
                    "upload.zip",
                    field,
                    MAX_UPLOAD_BYTES,
                )
                .await
                {
                    Ok(path) => zip_path = Some(path),
                    Err(StreamUploadError::TooLarge) => {
                        tracing::warn!(
                            limit = MAX_UPLOAD_BYTES,
                            "upload rejected: size limit exceeded"
                        );
                        return (StatusCode::PAYLOAD_TOO_LARGE, "upload exceeds 100 MiB")
                            .into_response();
                    }
                    Err(StreamUploadError::ReadFailed(e)) => {
                        tracing::warn!(%e, "upload: read multipart chunk failed");
                        return (StatusCode::BAD_REQUEST, "failed to read upload stream")
                            .into_response();
                    }
                    Err(StreamUploadError::Io(e)) => {
                        tracing::error!(%e, "upload: stream to disk failed");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                            .into_response();
                    }
                }
            }
            "ports" => {
                if let Ok(text) = field.text().await {
                    ports = text
                        .split(',')
                        .filter_map(|p| p.trim().parse().ok())
                        .collect();
                }
            }
            "env" => {
                if let Ok(text) = field.text().await
                    && let Ok(map) = serde_json::from_str::<HashMap<String, String>>(&text)
                {
                    env = map;
                }
            }
            _ => {}
        }
    }

    // A path implies the mount (`--writable-path X` alone must not silently
    // deploy without storage), and a bad path is a caller error — reject now
    // with a 400 instead of surfacing it minutes later as a failed deploy.
    if let Some(path) = &writable_path {
        writable = Some(true);
        if let Err(e) = nasiko_runtime::validate_writable_path(path) {
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
    }

    let name = match name {
        Some(n) if !n.is_empty() => n,
        _ => return (StatusCode::BAD_REQUEST, "name is required").into_response(),
    };
    // `version_tag` isn't resolved here — it may still come from the zip's
    // AgentCard.json/pyproject.toml/Cargo.toml, discovered during validation
    // below. Resolved and validated as a plain x.y.z once that's known (no
    // default to `"latest"` — that's the whole bug this PR exists to prevent).
    // Accept only the supported SDK formats; anything else falls back to openai.
    let inbound_format = match inbound_format.as_deref() {
        Some("anthropic") => "anthropic",
        Some("gemini") => "gemini",
        _ => "openai",
    };

    // Validate the workload kind at the edge (clean 400 vs a DB CHECK violation).
    // `None` keeps the stored kind via the COALESCE upsert below.
    let workload_kind: Option<String> = match workload_kind.as_deref() {
        None => None,
        Some(raw) => match nasiko_runtime::WorkloadKind::from_db_str(raw) {
            Some(_) => Some(raw.to_owned()),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    "workload_kind must be one of: agent, mcp_connector, acp_coding_agent",
                )
                    .into_response();
            }
        },
    };
    let parking_policy = match ParkingPolicy::from_request_field(parking_policy.as_deref()) {
        Ok(policy) => policy,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    // Validate name charset (RUN-10): flows into the OCI image reference.
    if let Err(e) = crate::build::routes::validate_version_tag(&name) {
        return (StatusCode::BAD_REQUEST, format!("invalid name: {e}")).into_response();
    }
    let zip_path = match zip_path {
        Some(p) => p,
        None => return (StatusCode::BAD_REQUEST, "source zip is required").into_response(),
    };

    // ── Agent structure validation ────────────────────────────────────────────
    // Extract to a temp dir, validate, then clean up (the zip stays for the worker).
    let validation_dir = zip_path
        .parent()
        .unwrap_or(&std::env::temp_dir().join("nasiko-val"))
        .join("validate");

    if let Err(e) = std::fs::create_dir_all(&validation_dir) {
        tracing::error!(%e, "upload: create validation dir failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    let zip_path_clone = zip_path.clone();
    let validation_dir_clone = validation_dir.clone();
    let validation_result = tokio::task::spawn_blocking(move || {
        validate_agent_zip(&zip_path_clone, &validation_dir_clone)
    })
    .await;

    // Clean up validation dir regardless of outcome
    let _ = tokio::fs::remove_dir_all(&validation_dir).await;

    let zip_meta = match validation_result {
        Ok(Ok(meta)) => meta,
        Ok(Err(msg)) => {
            let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
            return (StatusCode::BAD_REQUEST, msg).into_response();
        }
        Err(e) => {
            tracing::error!(%e, "upload: validation task join error");
            let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // Version priority: explicit multipart field → extracted from the zip's
    // AgentCard.json/pyproject.toml/Cargo.toml. No default here (used to be
    // "latest", which broke version history) — the caller must end up with a
    // real x.y.z version, whether they typed it or the zip declared it.
    let version_tag = match version_tag.or(zip_meta.version) {
        Some(v) if super::versions::parse_plain_version(&v).is_some() => v,
        _ => {
            return (
                StatusCode::BAD_REQUEST,
                "version_tag is required and must be in x.y.z format (e.g. 1.2.3) — pass it \
                 explicitly or declare a \"version\" in AgentCard.json/pyproject.toml/Cargo.toml",
            )
                .into_response();
        }
    };

    let image_tag = crate::agents::build_image_tag(
        &state.config.agent_image_registry,
        owner_id,
        &name,
        &version_tag,
    );

    // Validate image namespace before persisting
    if let Err((code, msg)) = crate::agents::validate_image_ref(
        &state.db,
        &state.config.agent_image_registry,
        &state.config.agent_image_registry_aliases,
        &image_tag,
        owner_id,
        false, // Non-superusers validated here; superusers skip this path via deployer gate
    )
    .await
    {
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return (code, msg).into_response();
    }

    // Empty → canonical default is applied by build_agent_spec (8000, matching the
    // agent images' EXPOSE); never default to 5000 here.

    // ── Upsert agent + build record + job (one transaction — SRV-5) ───────────
    // These 3 writes must succeed or fail together: if the build_jobs insert
    // failed after the agent/build rows committed separately, the agent was
    // left stuck in "deploying" with no job that would ever move it out of
    // that state. A single transaction, committed only after the job row is
    // queued, closes that gap.
    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(%e, agent_name = %name, "upload: begin transaction failed");
            let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    let ports = if ports.is_empty() {
        vec![crate::agents::DEFAULT_AGENT_PORT]
    } else {
        ports
    };

    // Asked in the transaction that inserts, so a limit on agents is counted under its own lock.
    if let Err(refusal) = state.agent_admission.admit(&mut tx, owner_id, &name).await {
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return refusal.into_response();
    }

    // What an existing agent is before the upsert below overwrites it, so a deploy the runtime
    // declines can put it back.
    let (prior_version, prior_image, prior_status) =
        match sqlx::query_as::<_, (String, Option<String>, String)>(
            "SELECT version, image, status FROM agents \
         WHERE name = $1 AND owner_id = $2 AND deleted_at IS NULL",
        )
        .bind(&name)
        .bind(owner_id)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(Some((version, image, status))) => (Some(version), image, Some(status)),
            Ok(None) => (None, None, None),
            Err(e) => {
                tracing::error!(%e, agent_name = %name, "upload: read prior agent state db error");
                let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };

    // Atomic INSERT ... ON CONFLICT against the (owner_id, name) partial unique
    // index (migration 015) — closes the SELECT-then-INSERT TOCTOU that let two
    // concurrent same-name uploads create duplicate rows (SRV-2).
    //
    // `writable`/`writable_path` COALESCE on conflict, not overwrite: a NULL
    // bind means the caller didn't specify them (the CLI omits both fields
    // unless the flags were passed), and an unconditional `EXCLUDED.writable`
    // would reset the flag to false on every plain re-upload — silently
    // detaching a `--writable` agent from its volume, the exact drop the
    // update/rollback/restart paths already guard against. RETURNING hands
    // back the effective values so the deploy uses the DB's truth. (There is
    // deliberately no way to clear a stored writable_path back to NULL here —
    // pass an explicit new path instead; clearing would move the mount.)
    // HITL default for a NEW agent follows the resolved kind: on for a coding
    // agent, off otherwise (mirrors `push`/`deploy`, whose CLI sends HITL on by
    // default for `--coding-agent`). A caller-sent value ($9) always wins; None
    // takes this default on insert and keeps the stored value on conflict. The
    // kind is `COALESCE($8, 'agent')` for a new row, so a plain upload declaring
    // `workloadKind: acp_coding_agent` in its card gets HITL too, not just `--coding-agent`.
    let hitl_default_new = workload_kind.as_deref() == Some("acp_coding_agent");
    let (agent_id, writable, writable_path, workload_kind) = {
        match sqlx::query_as::<_, (Uuid, bool, Option<String>, String)>(
            "INSERT INTO agents (name, owner_id, version, image, status, inbound_format, writable, writable_path, workload_kind, hitl_enabled) \
             VALUES ($1, $2, $3, $4, 'deploying', $5, COALESCE($6, false), $7, COALESCE($8, 'agent'), COALESCE($9, $10)) \
             ON CONFLICT (owner_id, name) WHERE deleted_at IS NULL \
             DO UPDATE SET version = EXCLUDED.version, image = EXCLUDED.image, \
                           inbound_format = EXCLUDED.inbound_format, \
                           writable = COALESCE($6, agents.writable), \
                           writable_path = COALESCE($7, agents.writable_path), \
                           workload_kind = COALESCE($8, agents.workload_kind), \
                           hitl_enabled = COALESCE($9, agents.hitl_enabled), \
                           status = 'deploying', updated_at = now() \
             WHERE agents.workload_kind <> 'harness' \
             RETURNING id, writable, writable_path, workload_kind",
        )
        .bind(&name)
        .bind(owner_id)
        .bind(&version_tag)
        .bind(&image_tag)
        .bind(inbound_format)
        .bind(writable)
        .bind(&writable_path)
        .bind(&workload_kind)
        .bind(hitl)
        .bind(hitl_default_new)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(Some(row)) => row,
            // The name is the caller's harness agent, which only the platform deploys.
            Ok(None) => {
                let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
                return (StatusCode::CONFLICT, crate::agents::HARNESS_AGENT_MANAGED)
                    .into_response();
            }
            Err(e) => {
                tracing::error!(%e, agent_name = %name, "upload: register agent db error");
                let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        }
    };
    // Stored before the build is queued: the worker's deploy reads it from the row.
    if let Some(policy) = parking_policy
        && let Err(e) = save_parking_policy(&mut *tx, agent_id, policy).await
    {
        tracing::error!(%e, %agent_id, "upload: save parking policy db error");
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    // Reject a version already recorded in this agent's history — otherwise the
    // post-build write (below) silently overwrites that row via `ON CONFLICT`,
    // the same collapse this PR fixes. Checked here (before the build even
    // starts) rather than after, so a doomed upload fails fast.
    let version_already_used: bool = match sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_versions WHERE agent_id = $1 AND version = $2)",
    )
    .bind(agent_id)
    .bind(&version_tag)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(exists) => exists,
        Err(e) => {
            tracing::error!(%e, %agent_id, "upload: version history check db error");
            let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    if version_already_used {
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return (
            StatusCode::CONFLICT,
            format!(
                "version {version_tag} already exists in this agent's history — choose a new version"
            ),
        )
            .into_response();
    }

    // ── Persist build record ──────────────────────────────────────────────────
    let build_id = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(agent_id)
    .bind(&version_tag)
    .bind(&image_tag)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(%e, %agent_id, "upload: create build record db error");
            let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // The platform's own env (LLM router wiring, gateway and state credentials) is NOT
    // built here: the worker assembles it through `deploy_env` when it claims the job, so no
    // credential is ever written into `build_jobs.payload`. What is queued is only the
    // caller's own `env` field, sealed below because it may carry the user's secrets.
    let upload_id = build_id.to_string();

    // Server-level secrets (OPENAI_API_KEY / OPENAI_BASE_URL) are likewise left to the
    // worker (see execute_upload_and_deploy) so they are never persisted (RUN-5).

    // ── Insert build job (worker picks this up via SKIP LOCKED) ──────────────
    let payload = BuildJobPayload::Upload {
        build_id,
        agent_id,
        owner_id,
        upload_id: upload_id.clone(),
        name: name.clone(),
        zip_path: zip_path.to_string_lossy().into_owned(),
        image_tag: image_tag.clone(),
        ports,
        env: seal_job_env(owner_id, env),
        env_encrypted: true,
        writable,
        writable_path: writable_path.clone(),
        workload_kind: workload_kind.clone(),
        prior_version,
        prior_image,
        prior_status,
    };

    let payload_value = match serde_json::to_value(&payload) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(%e, %agent_id, "upload: serialize build payload failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    if let Err(e) =
        sqlx::query("INSERT INTO build_jobs (agent_id, owner_id, payload) VALUES ($1, $2, $3)")
            .bind(agent_id)
            .bind(owner_id)
            .bind(&payload_value)
            .execute(&mut *tx)
            .await
    {
        tracing::error!(%e, %agent_id, "upload: queue build_jobs db error");
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    if let Err(e) = tx.commit().await {
        tracing::error!(%e, %agent_id, "upload: commit transaction failed");
        let _ = tokio::fs::remove_dir_all(zip_path.parent().unwrap_or(&zip_path)).await;
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    // Notify the build worker immediately so it doesn't wait for the 5s poll interval.
    state.wake_build_worker().await;

    // Seed the upload_status row now (with the real agent_id) so that
    // GET /api/agents/my-uploads returns the correct agent_id immediately.
    // The build worker's first set_upload_status call will hit the ON CONFLICT
    // path and preserve agent_id via COALESCE.
    set_upload_status(
        &state.db,
        &upload_id,
        &name,
        owner_id,
        "initiated",
        Some(agent_id),
        None,
    )
    .await;

    // Tag this upload so the UI can show the source type.
    let _ = sqlx::query(
        "UPDATE upload_status SET metadata = jsonb_set(metadata, '{upload_type}', '\"zip\"') WHERE upload_id = $1",
    )
    .bind(&upload_id)
    .execute(&state.db)
    .await;

    tracing::info!(
        %build_id,
        %agent_id,
        %name,
        "upload-and-deploy queued"
    );

    (
        StatusCode::ACCEPTED,
        Json(UploadAndDeployResponse {
            data: UploadQueuedData {
                success: true,
                agent_name: name,
                agent_id: agent_id.to_string(),
                build_id: build_id.to_string(),
                status: "queued",
                capabilities_generated: false,
                orchestration_triggered: false,
                validation_errors: vec![],
            },
            status_code: 202,
            message: "Agent upload queued successfully".to_string(),
        }),
    )
        .into_response()
}

/// Validate the agent zip structure synchronously (blocking, run in spawn_blocking).
/// Metadata extracted from the zip during validation.
struct ZipMeta {
    /// Version from AgentCard.json / pyproject.toml / Cargo.toml (if found).
    version: Option<String>,
}

fn validate_agent_zip(
    zip_path: &std::path::Path,
    dest: &std::path::Path,
) -> Result<ZipMeta, String> {
    extract_zip_from_file(zip_path, dest)?;

    // Dockerfile must exist in root and have at least one FROM line
    let dockerfile = dest.join("Dockerfile");
    if !dockerfile.exists() {
        tracing::warn!(zip_path = %zip_path.display(), reason = "missing Dockerfile", "upload rejected: invalid agent structure");
        return Err("no Dockerfile found in root of zip".into());
    }
    let contents =
        std::fs::read_to_string(&dockerfile).map_err(|e| format!("read Dockerfile: {e}"))?;
    if !contents
        .lines()
        .any(|l| l.trim_start().starts_with("FROM "))
    {
        tracing::warn!(zip_path = %zip_path.display(), reason = "Dockerfile missing FROM", "upload rejected: invalid agent structure");
        return Err("Dockerfile has no FROM instruction".into());
    }

    // The agent must declare how it starts — in a language-agnostic way. Either
    // the Dockerfile carries its own CMD/ENTRYPOINT (any runtime: Node, Rust, Go,
    // a prebuilt binary), or a conventional Python entrypoint file is present
    // (kept for Python agents whose Dockerfile relies on the base image's CMD).
    //
    // This replaced a Python-only `main.py` requirement that was coupled to a
    // long-removed Dockerfile OTel-patching step (`patch_dockerfile_for_otel`,
    // deleted 2026-08-01) and wrongly rejected every non-Python agent even though
    // the rest of the pipeline builds from the Dockerfile alone.
    let dockerfile_declares_start = contents.lines().any(|l| {
        let u = l.trim_start().to_ascii_uppercase();
        u.starts_with("CMD ")
            || u.starts_with("CMD[")
            || u.starts_with("ENTRYPOINT ")
            || u.starts_with("ENTRYPOINT[")
    });
    let entrypoints = ["main.py", "src/main.py", "src/__main__.py", "__main__.py"];
    let has_entrypoint_file = entrypoints.iter().any(|p| dest.join(p).exists());
    if !dockerfile_declares_start && !has_entrypoint_file {
        tracing::warn!(zip_path = %zip_path.display(), reason = "no startup command", "upload rejected: invalid agent structure");
        return Err(
            "no startup command found — add a CMD or ENTRYPOINT to your Dockerfile, or include \
             a Python entrypoint (main.py, src/main.py, __main__.py, or src/__main__.py)"
                .into(),
        );
    }

    // ── Extract version from project files ───────────────────────────────────
    // Resolution order mirrors the CLI: AgentCard.json → pyproject.toml → Cargo.toml.
    let version = detect_version_from_dir(dest);

    Ok(ZipMeta { version })
}

/// Read a version string from common project files in a directory.
///
/// Resolution order:
///   1. AgentCard.json → `version`
///   2. pyproject.toml → `[project] version` or `[tool.poetry] version`
///   3. Cargo.toml     → `[package] version`
fn detect_version_from_dir(dir: &std::path::Path) -> Option<String> {
    // 1. AgentCard.json
    let card_path = dir.join("AgentCard.json");
    if card_path.exists()
        && let Ok(s) = std::fs::read_to_string(&card_path)
        && let Ok(v) = serde_json::from_str::<serde_json::Value>(&s)
        && let Some(ver) = v.get("version").and_then(|v| v.as_str())
    {
        return Some(ver.strip_prefix('v').unwrap_or(ver).to_string());
    }

    // 2. pyproject.toml — [project] version or [tool.poetry] version
    let pyproject_path = dir.join("pyproject.toml");
    if pyproject_path.exists()
        && let Ok(s) = std::fs::read_to_string(&pyproject_path)
        && let Some(ver) = parse_toml_version(&s, &["project", "tool.poetry"])
    {
        return Some(ver);
    }

    // 3. Cargo.toml — [package] version
    let cargo_path = dir.join("Cargo.toml");
    if cargo_path.exists()
        && let Ok(s) = std::fs::read_to_string(&cargo_path)
        && let Some(ver) = parse_toml_version(&s, &["package"])
    {
        return Some(ver);
    }

    None
}

/// Minimal TOML version extractor: scans for `version = "..."` under any of the
/// given section headers. No TOML parser dependency.
fn parse_toml_version(content: &str, sections: &[&str]) -> Option<String> {
    let mut in_section = false;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            let header = trimmed.trim_start_matches('[').trim_end_matches(']').trim();
            in_section = sections.contains(&header);
            continue;
        }
        if in_section
            && let Some(rest) = trimmed.strip_prefix("version")
            && let Some(rest) = rest.trim().strip_prefix('=')
        {
            let ver = rest.trim().trim_matches('"').trim_matches('\'');
            if !ver.is_empty() {
                return Some(ver.to_string());
            }
        }
    }
    None
}

/// Records a just-deployed build's version in history through the shared
/// recorder — activates it, archiving whatever was running before and
/// marking it rollback-eligible. Shared by `execute_upload_and_deploy` and
/// `execute_clone_and_deploy`, whose build pipelines are otherwise
/// identical from this point on.
///
/// `agent_builds.version_tag` (not the `image_tag` parameter callers already
/// have) is the actual `x.y.z` version string `record_version_change` needs.
async fn record_uploaded_version(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    build_id: Uuid,
    image_tag: &str,
) {
    let version_tag: Option<String> =
        sqlx::query_scalar("SELECT version_tag FROM agent_builds WHERE id = $1")
            .bind(build_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();

    let Some(version_tag) = version_tag else {
        tracing::error!(
            %agent_id, %build_id,
            "upload: no version_tag found for build — version not recorded in history"
        );
        return;
    };

    super::versions::record_version_change_with_retry(db, || super::versions::VersionChange {
        agent_id,
        build_id: Some(build_id),
        version: &version_tag,
        image_tag,
        changelog: None,
    })
    .await;
}

/// Bumps `base`'s patch number until it finds a version not already used —
/// server-side mirror of the CLI's `suggest_unused_version`.
pub(crate) async fn suggest_next_version(db: &sqlx::PgPool, agent_id: Uuid, base: &str) -> String {
    let used: Vec<String> =
        sqlx::query_scalar("SELECT version FROM agent_versions WHERE agent_id = $1")
            .bind(agent_id)
            .fetch_all(db)
            .await
            .unwrap_or_default();

    let bump = |v: &str| {
        super::versions::parse_plain_version(v)
            .map(|mut sv| {
                sv.patch += 1;
                sv.to_string()
            })
            .unwrap_or_else(|| "0.1.0".to_string())
    };
    let mut candidate = bump(base);
    while used.iter().any(|u| u == &candidate) {
        candidate = bump(&candidate);
    }
    candidate
}

/// Execute the full upload-and-deploy pipeline: extract, OTel patch, docker build, deploy.
/// Called by the build worker.
#[allow(clippy::too_many_arguments)]
pub async fn execute_upload_and_deploy(
    state: &AppState,
    build_id: Uuid,
    agent_id: Uuid,
    owner_id: Uuid,
    upload_id: String,
    name: String,
    zip_path: PathBuf,
    image_tag: String,
    ports: Vec<u16>,
    // The caller's own `env` field, opened. The platform's env is assembled only once the image
    // has built (below), so a failed build never rotates the running agent's credentials.
    job_env: HashMap<String, String>,
    writable: bool,
    writable_path: Option<String>,
    workload_kind: nasiko_runtime::WorkloadKind,
    // What an existing agent was before this upload overwrote it, `None` for a new one.
    prior_version: Option<String>,
    prior_image: Option<String>,
    prior_status: Option<String>,
) {
    let db = &state.db;
    let runtime = &state.runtime;
    // Before the deploy env, which may reset the agent's state mode for the new image.
    let scaling = state.agent_scaling.begin_deploy(agent_id).await;
    set_build_status(db, build_id, BuildStatus::Building).await;
    set_upload_status(db, &upload_id, &name, owner_id, "initiated", None, None).await;

    let tmp_dir = std::env::temp_dir().join(format!("nasiko-agent-{build_id}"));

    // The image build's captured output, filled once the build runs so the Builds tab can show it.
    let mut build_logs = String::new();
    // Set when the runtime declines the deploy, so the user is told why instead of a generic reason.
    let mut declined = None;
    let result: Result<DeploymentStatus, String> = async {
        // Extract zip (with guards — re-run here so the worker is self-contained).
        let zp = zip_path.clone();
        let td = tmp_dir.clone();
        tokio::task::spawn_blocking(move || extract_zip_from_file(&zp, &td))
            .await
            .map_err(|e| format!("spawn_blocking extract: {e}"))??;

        set_upload_status(db, &upload_id, &name, owner_id, "processing", None, None).await;

        // Before the Dockerfile check below, so a source that fails it still gets a report.
        let doctor = super::xray::check_source(
            state,
            super::xray::SourceCheck {
                agent_id,
                build_id,
                actor_id: Some(owner_id),
                way_in: super::xray::WayIn::Upload,
                source_dir: &tmp_dir,
                caller_env_names: job_env.keys().cloned().collect(),
                ports: ports.clone(),
            },
        )
        .await;

        // Doctor works on the folder while the image builds; the build never waits for it.
        build_logs = doctor
            .alongside(async {
                let dockerfile_path = tmp_dir.join("Dockerfile");
                if !dockerfile_path.exists() {
                    return Err("no Dockerfile found in source zip".to_string());
                }

                // Build Docker image. tar_directory walks the whole source tree and
                // builds the archive in memory — synchronous CPU + IO, so it goes on the
                // blocking pool. With build_concurrency > 1 running it inline would block
                // one runtime thread per in-flight build, on the same runtime serving the
                // HTTP API.
                let src = tmp_dir.clone();
                let tar_bytes = tokio::task::spawn_blocking(move || build::tar_directory(&src))
                    .await
                    .map_err(|e| format!("spawn_blocking tar: {e}"))?
                    .map_err(|e| format!("tar source: {e}"))?;
                Ok(runtime
                    .build(&tar_bytes, &image_tag)
                    .await
                    .map_err(|e| format!("docker build: {e}"))?
                    .logs)
            })
            .await?;

        set_upload_status(
            db,
            &upload_id,
            &name,
            owner_id,
            "orchestration_triggered",
            None,
            None,
        )
        .await;

        // Read before the deploy env is built: a failed read must not rotate the running
        // agent's credentials or reset its state mode for a deploy that never happens.
        let plan = scaling
            .plan()
            .await
            .map_err(|e| format!("read the deploy plan: {e}"))?;
        // Minted only now that the image exists: this rotates the agent's gateway and state
        // credentials, and a build that failed must leave the running pods' credentials alone.
        // Nothing below can fail before `scaling.deploy` (spec building and the pull
        // credential attach are infallible; the latter logs its errors), so the durable state
        // mode the build above may have reset needs no restoring on an early exit.
        let env = crate::agents::deploy_env::build(
            state,
            agent_id,
            owner_id,
            job_env,
            crate::agents::deploy_env::StateModeOnDeploy::Reset,
        )
        .await;

        // Deploy container keyed on agent UUID (not name) — see build_agent_spec.
        let mut spec = crate::agents::build_agent_spec(
            agent_id,
            &name,
            image_tag.clone(),
            ports,
            env,
            &state.config.agent_default_memory,
            plan.for_kind(workload_kind),
            writable,
            writable_path.clone(),
            owner_id,
        );
        // An ACP coding agent is driven over a stdio turn, not reverse-proxied:
        // tag the workload and strip the inbound port (and the PORT env
        // `build_agent_spec` injects for it) so it deploys port-less, matching the
        // spec the coding-turn path builds (`coding::proxy::build_spec`).
        spec.workload_kind = workload_kind;
        if workload_kind == nasiko_runtime::WorkloadKind::AcpCodingAgent {
            spec.ports.clear();
            spec.env_vars.remove("PORT");
            spec.writable = true;
        }
        crate::agents::attach_pull_credential(
            db,
            &state.config.agent_runtime,
            &state.config.agent_image_registry,
            &mut spec,
            agent_id,
        )
        .await;
        let deploy_status = scaling.deploy(&spec).await.map_err(|e| {
            declined = super::utils::declined_message(&e);
            format!("deploy: {e}")
        })?;

        set_upload_status(
            db,
            &upload_id,
            &name,
            owner_id,
            "orchestration_processing",
            None,
            None,
        )
        .await;

        Ok(deploy_status)
    }
    .await;

    // Clean up both the extracted dir and the original zip directory.
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    if let Some(zip_dir) = zip_path.parent() {
        let _ = tokio::fs::remove_dir_all(zip_dir).await;
    }

    match result {
        Ok(deploy_status) => {
            set_build_status(db, build_id, BuildStatus::Success).await;
            store_build_logs(db, state.oci_storage.as_ref(), build_id, &build_logs).await;
            set_upload_status(
                db,
                &upload_id,
                &name,
                owner_id,
                "completed",
                Some(agent_id),
                None,
            )
            .await;
            // `upload` upserts by (owner_id, name) — a second `upload` against an
            // already-deployed agent must land here too, which this activates and
            // archives whatever was previously running for (mirroring `update.rs`'s
            // redeploy path). A genuinely first upload has nothing to archive yet.
            record_uploaded_version(db, agent_id, build_id, &image_tag).await;
            let agent_url = crate::agents::resolve_agent_url(
                runtime,
                &deploy_status,
                &nasiko_runtime::ContainerId::from_uuid(agent_id),
            )
            .await;
            let _ = sqlx::query(
                "UPDATE agents SET status = 'running', url = $2, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&agent_url)
            .execute(db)
            .await;
            // Fetch the agent's card in the background to persist skills,
            // description and the advertised transport_path (chat URL).
            tokio::spawn(super::utils::fetch_agent_card_with_retry(
                db.clone(),
                state.http_client.clone(),
                state.runtime.clone(),
                state.llm_backend.clone(),
                agent_id,
                agent_url.clone(),
            ));
            super::xray::spawn_live_check(state, agent_id, build_id, agent_url.clone());
            // Record the deployment. k8s_deployment_name stores the ContainerId value
            // (agent UUID string) so that restart and crash guardian can reconstruct
            // the same ContainerId. The runtime derives the actual K8s/Docker name via
            // object_name() — do not pre-compute the prefix here.
            let _ = sqlx::query(
                "INSERT INTO agent_deployments (agent_id, build_id, owner_id, status, k8s_deployment_name) \
                 VALUES ($1, $2, $3, 'running', $4)",
            )
            .bind(agent_id)
            .bind(build_id)
            .bind(owner_id)
            .bind(agent_id.to_string())
            .execute(db)
            .await;
            tracing::info!(build_id = %build_id, agent_id = %agent_id, "upload-and-deploy succeeded");
        }
        Err(e) => {
            set_build_status(db, build_id, BuildStatus::Failed).await;
            // Persist what explains the failure on the build row and its last lines on the upload
            // (`record_failed_build_output`). `upload_status.error_message` stays a generic reason;
            // the detail is the upload's `build_log_tail` and the build logs. A deploy the runtime
            // declined is the exception: its message is the reason, worded for the user.
            record_failed_build_output(
                db,
                state.oci_storage.as_ref(),
                build_id,
                &upload_id,
                &build_logs,
                &e,
                declined.is_some(),
            )
            .await;
            set_upload_status(
                db,
                &upload_id,
                &name,
                owner_id,
                "failed",
                None,
                Some(declined.as_deref().unwrap_or("upload and deploy failed")),
            )
            .await;
            if declined.is_some() {
                // The agent is fine, the runtime only declined to start it for now: an existing
                // one is put back as it was, not marked failed or deleted.
                restore_prior_state_or_clean_up(
                    db,
                    agent_id,
                    &prior_version,
                    &prior_image,
                    &prior_status,
                    &state.agent_deletion_hook,
                )
                .await;
            } else {
                super::utils::delete_agent_or_mark_failed(db, agent_id, &state.agent_deletion_hook)
                    .await;
            }
            tracing::error!(build_id = %build_id, %e, "upload-and-deploy failed");
        }
    }
}

/// Restores this agent to `prior_version`/`prior_image`/`prior_status` — what
/// it was before the queueing handler optimistically overwrote it with a
/// placeholder — for any rejection that happened before a build/deploy ever
/// ran. A brand-new agent has nothing to restore to, so it's cleaned up like
/// any other pre-build rejection instead.
async fn restore_prior_state_or_clean_up(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    prior_version: &Option<String>,
    prior_image: &Option<String>,
    prior_status: &Option<String>,
    deletion_hook: &std::sync::Arc<crate::agent_lifecycle::SwappableAgentDeletionHook>,
) {
    match (prior_version, prior_status) {
        // A snapshot taken while another submission's placeholder was in the row is no state to
        // return to: the agent fails, unless that submission's own end already moved it on.
        (Some(_), Some(ps)) if ps == "deploying" => {
            let _ = sqlx::query(
                "UPDATE agents SET status = 'failed', updated_at = now() \
                 WHERE id = $1 AND status = 'deploying'",
            )
            .bind(agent_id)
            .execute(db)
            .await;
        }
        (Some(pv), Some(ps)) => {
            // The status moves only while the row still says `deploying`: one someone set during
            // the build (a stop) is not overwritten with what it was at submission.
            let _ = sqlx::query(
                "UPDATE agents SET version = $2, image = $3, \
                 status = CASE WHEN status = 'deploying' THEN $4 ELSE status END, \
                 updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(pv)
            .bind(prior_image)
            .bind(ps)
            .execute(db)
            .await;
        }
        _ => {
            super::utils::delete_agent_or_mark_failed(db, agent_id, deletion_hook).await;
        }
    }
}

/// Execute the full clone-and-deploy pipeline: extract tar.gz, OTel patch, docker build, deploy.
/// Called by the build worker for `BuildJobPayload::Clone` jobs, and internally
/// by [`execute_github_clone_and_deploy`] once its git-clone step succeeds.
///
/// `prior_version`/`prior_image`/`prior_status` are `Some` only if this
/// pipeline overwrote a pre-existing agent — see
/// [`restore_prior_state_or_clean_up`], which decides whether a failure here
/// restores that snapshot or cleans up a genuinely brand-new agent.
#[allow(clippy::too_many_arguments)]
pub async fn execute_clone_and_deploy(
    state: &AppState,
    build_id: Uuid,
    agent_id: Uuid,
    owner_id: Uuid,
    upload_id: String,
    name: String,
    tar_gz_path: PathBuf,
    ports: Vec<u16>,
    // The caller's own `env` field. The platform's env is assembled only once the image has
    // built (below), so a failed clone or build never rotates the running agent's credentials.
    job_env: HashMap<String, String>,
    version_override: Option<String>,
    // What this agent's `version`/`image`/`status` were before the queueing
    // handler optimistically overwrote them with a placeholder — `None` for
    // a brand-new agent with nothing to restore. Used to put the row back
    // exactly as it was if this attempt is rejected for a version conflict
    // before any build/deploy runs (see the `VERSION_CONFLICT` branch below).
    prior_version: Option<String>,
    prior_image: Option<String>,
    prior_status: Option<String>,
) {
    let db = &state.db;
    let runtime = &state.runtime;
    // Before the deploy env, which may reset the agent's state mode for the new image.
    let scaling = state.agent_scaling.begin_deploy(agent_id).await;
    let agent_image_registry = &state.config.agent_image_registry;
    set_build_status(db, build_id, BuildStatus::Building).await;
    set_upload_status(db, &upload_id, &name, owner_id, "initiated", None, None).await;

    let tmp_dir = std::env::temp_dir().join(format!("nasiko-clone-{build_id}"));

    // Set once `reserve_version` below actually claims a version — lets the
    // success/failure handling finalize or release that exact reservation
    // without needing to thread the version string through every error
    // variant.
    let mut claimed_version: Option<String> = None;

    // The image build's captured output, filled once the build runs so the Builds tab can show it.
    let mut build_logs = String::new();
    // Set when the runtime declines the deploy, so the user is told why instead of a generic reason.
    let mut declined = None;

    let result: Result<(DeploymentStatus, String), String> = async {
        // Read tar.gz bytes then extract on the blocking pool.
        let tp = tar_gz_path.clone();
        let td = tmp_dir.clone();
        tokio::task::spawn_blocking(move || {
            let bytes = std::fs::read(&tp).map_err(|e| format!("read tar.gz: {e}"))?;
            build::extract_tar_gzip(&bytes, &td)
        })
        .await
        .map_err(|e| format!("spawn_blocking extract: {e}"))??;

        set_upload_status(db, &upload_id, &name, owner_id, "processing", None, None).await;

        // ── Extract version from project files (same logic as zip upload) ────
        // Resolution order: AgentCard.json → pyproject.toml → Cargo.toml.
        // If a valid x.y.z version is found, update the image tag and DB records
        // so the clone path doesn't default everything to "latest".
        let image_tag = {
            // An explicit override (the UI's "deploy as vX.Y.Z" suggestion)
            // takes precedence over whatever the source repo declares.
            let detected = version_override.clone().or_else(|| detect_version_from_dir(&tmp_dir));
            // No default here (used to be the placeholder "latest", which
            // broke version history) — the caller must end up with a real
            // x.y.z version, whether the repo declares one or the UI's
            // version-bump override supplied it.
            let ver = match detected
                .as_deref()
                .filter(|v| super::versions::parse_plain_version(v).is_some())
            {
                Some(v) => v.to_string(),
                None => {
                    return Err(
                        "no valid version found — add an x.y.z \"version\" field to \
                         AgentCard.json (or pyproject.toml/Cargo.toml) before importing"
                            .to_string(),
                    );
                }
            };

            let new_tag = crate::agents::build_image_tag(agent_image_registry, owner_id, &name, &ver);

            // Validate image namespace
            if let Err((_, msg)) = crate::agents::validate_image_ref(
                db,
                agent_image_registry,
                &state.config.agent_image_registry_aliases,
                &new_tag,
                owner_id,
                false,
            )
            .await
            {
                return Err(msg);
            }

            // Atomically claim this version before any build/deploy work
            // starts, via the real `UNIQUE(agent_id, version)` constraint —
            // two concurrent imports racing for the same version can no
            // longer both build and deploy before either one notices; only
            // one `reserve_version` call can win. Released on failure below
            // (see the `Err(e)` match), or finalized into the real active
            // record on success.
            super::versions::reserve_version(db, agent_id, build_id, &ver, &new_tag)
                .await
                .map_err(|e| match e {
                    super::versions::VersionChangeError::VersionAlreadyExists(_) => {
                        format!("VERSION_CONFLICT:{ver}")
                    }
                    e => format!("reserve version: {e}"),
                })?;
            claimed_version = Some(ver.clone());

            // Update agents.version + agent_builds.version_tag/image_reference
            // to reflect the real version instead of the placeholder.
            let _ = sqlx::query(
                "UPDATE agents SET version = $2, image = $3, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&ver)
            .bind(&new_tag)
            .execute(db)
            .await;
            let _ = sqlx::query(
                "UPDATE agent_builds SET version_tag = $2, image_reference = $3 WHERE id = $1",
            )
            .bind(build_id)
            .bind(&ver)
            .bind(&new_tag)
            .execute(db)
            .await;
            tracing::info!(%build_id, %agent_id, version = %ver, "clone: detected version from source");
            new_tag
        };

        // Before the Dockerfile check below, so a source that fails it still gets a report.
        let doctor = super::xray::check_source(
            state,
            super::xray::SourceCheck {
                agent_id,
                build_id,
                actor_id: Some(owner_id),
                way_in: super::xray::WayIn::Clone,
                source_dir: &tmp_dir,
                caller_env_names: job_env.keys().cloned().collect(),
                ports: ports.clone(),
            },
        )
        .await;

        // Doctor works on the folder while the image builds; the build never waits for it.
        build_logs = doctor
            .alongside(async {
                let dockerfile_path = tmp_dir.join("Dockerfile");
                if !dockerfile_path.exists() {
                    return Err("no Dockerfile found in cloned repository".to_string());
                }

                // Build Docker image. Prefixed so the failure handler below can tell
                // a real build was attempted here — everything before this point is
                // a pre-build rejection instead (see the `Err(e)` match below).
                // tar_directory is synchronous CPU + IO over the whole source tree, so
                // it goes on the blocking pool: with build_concurrency > 1, running it
                // inline would block one runtime thread per in-flight build, on the
                // same runtime serving the HTTP API.
                let src = tmp_dir.clone();
                let tar_bytes = tokio::task::spawn_blocking(move || build::tar_directory(&src))
                    .await
                    .map_err(|e| format!("spawn_blocking tar: {e}"))?
                    .map_err(|e| format!("tar source: {e}"))?;
                Ok(runtime
                    .build(&tar_bytes, &image_tag)
                    .await
                    .map_err(|e| format!("BUILD_FAILED:docker build: {e}"))?
                    .logs)
            })
            .await?;

        set_upload_status(
            db,
            &upload_id,
            &name,
            owner_id,
            "orchestration_triggered",
            None,
            None,
        )
        .await;

        // Read before the deploy env is built: a failed read must not rotate the running
        // agent's credentials or reset its state mode for a deploy that never happens.
        let plan = scaling
            .plan()
            .await
            .map_err(|e| format!("BUILD_FAILED:read the deploy plan: {e}"))?;
        // Minted only now that the image exists: this rotates the agent's gateway and state
        // credentials, and a clone or build that failed must leave the running pods alone.
        // Nothing below can fail before `scaling.deploy` (spec building and the pull
        // credential attach are infallible; the latter logs its errors), so the durable state
        // mode the build above may have reset needs no restoring on an early exit.
        let env = crate::agents::deploy_env::build(
            state,
            agent_id,
            owner_id,
            job_env,
            crate::agents::deploy_env::StateModeOnDeploy::Reset,
        )
        .await;

        // Deploy container keyed on agent UUID.
        let mut spec = crate::agents::build_agent_spec(
            agent_id,
            &name,
            image_tag.clone(),
            ports,
            env,
            &state.config.agent_default_memory,
            plan,
            // GitHub-clone deploys don't expose a --writable flag yet.
            false,
            None,
            owner_id,
        );
        crate::agents::attach_pull_credential(
            db,
            &state.config.agent_runtime,
            agent_image_registry,
            &mut spec,
            agent_id,
        )
        .await;
        let deploy_status = scaling.deploy(&spec).await.map_err(|e| {
            declined = super::utils::declined_message(&e);
            format!("BUILD_FAILED:deploy: {e}")
        })?;

        set_upload_status(
            db,
            &upload_id,
            &name,
            owner_id,
            "orchestration_processing",
            None,
            None,
        )
        .await;

        Ok((deploy_status, image_tag))
    }
    .await;

    // Clean up extracted dir and the tar.gz file.
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    if let Some(tar_dir) = tar_gz_path.parent() {
        let _ = tokio::fs::remove_dir_all(tar_dir).await;
    }

    match result {
        Ok((deploy_status, _final_image_tag)) => {
            set_build_status(db, build_id, BuildStatus::Success).await;
            store_build_logs(db, state.oci_storage.as_ref(), build_id, &build_logs).await;
            set_upload_status(
                db,
                &upload_id,
                &name,
                owner_id,
                "completed",
                Some(agent_id),
                None,
            )
            .await;
            // The version was already atomically claimed by `reserve_version`
            // before the build started — this just promotes that reservation
            // into the real active record, archiving whatever was previously
            // running (mirroring `update.rs`'s redeploy path). A genuinely
            // first deploy has nothing to archive yet.
            if let Some(ver) = &claimed_version {
                super::versions::finalize_reserved_version_with_retry(db, agent_id, ver).await;
            }
            let agent_url = crate::agents::resolve_agent_url(
                runtime,
                &deploy_status,
                &nasiko_runtime::ContainerId::from_uuid(agent_id),
            )
            .await;
            let _ = sqlx::query(
                "UPDATE agents SET status = 'running', url = $2, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&agent_url)
            .execute(db)
            .await;
            tokio::spawn(super::utils::fetch_agent_card_with_retry(
                db.clone(),
                state.http_client.clone(),
                state.runtime.clone(),
                state.llm_backend.clone(),
                agent_id,
                agent_url.clone(),
            ));
            super::xray::spawn_live_check(state, agent_id, build_id, agent_url.clone());
            let _ = sqlx::query(
                "INSERT INTO agent_deployments (agent_id, build_id, owner_id, status, k8s_deployment_name) \
                 VALUES ($1, $2, $3, 'running', $4)",
            )
            .bind(agent_id)
            .bind(build_id)
            .bind(owner_id)
            .bind(agent_id.to_string())
            .execute(db)
            .await;
            tracing::info!(build_id = %build_id, agent_id = %agent_id, "clone-and-deploy succeeded");
        }
        Err(e) => {
            set_build_status(db, build_id, BuildStatus::Failed).await;
            // Persist what explains the failure on the build row and its last lines on the upload
            // (`record_failed_build_output`; the `BUILD_FAILED:` prefix is stripped only for the
            // user-facing message below).
            record_failed_build_output(
                db,
                state.oci_storage.as_ref(),
                build_id,
                &upload_id,
                &build_logs,
                &e,
                declined.is_some(),
            )
            .await;
            // Free a version this attempt claimed via `reserve_version` but
            // never finished deploying, so the same version can be retried.
            // A no-op if nothing was ever claimed (e.g. rejected before a
            // version was even determined).
            if let Some(ver) = &claimed_version {
                super::versions::release_reserved_version(db, agent_id, ver).await;
            }
            if let Some(ver) = e.strip_prefix("VERSION_CONFLICT:") {
                restore_prior_state_or_clean_up(
                    db,
                    agent_id,
                    &prior_version,
                    &prior_image,
                    &prior_status,
                    &state.agent_deletion_hook,
                )
                .await;
                // Prefixed so the client can offer "deploy as vX" instead of
                // a dead-end error. See `add-agent-github-page.js`.
                let suggested = suggest_next_version(db, agent_id, ver).await;
                set_upload_status(
                    db,
                    &upload_id,
                    &name,
                    owner_id,
                    "failed",
                    None,
                    Some(&format!(
                        "VERSION_CONFLICT:{ver}:{suggested}:{name} version {ver} already \
                         exists and versions are immutable"
                    )),
                )
                .await;
                tracing::warn!(build_id = %build_id, %agent_id, version = %ver, "clone-and-deploy rejected: version already exists");
            } else if let Some(reason) = e.strip_prefix("BUILD_FAILED:") {
                // A real build/deploy was attempted and failed. Whether that
                // means "clean up" or "restore" depends on whether *this
                // import* created the agent — not on whether it has ever
                // been built by our own build worker before, which is wrong
                // for a CLI-deployed agent (never built that way, yet very
                // much pre-existing). `prior_version`/`prior_status` already
                // answer the right question: they're `Some` only if this
                // agent existed before this import touched it.
                set_upload_status(
                    db,
                    &upload_id,
                    &name,
                    owner_id,
                    "failed",
                    None,
                    Some(declined.as_deref().unwrap_or("clone and deploy failed")),
                )
                .await;
                restore_prior_state_or_clean_up(
                    db,
                    agent_id,
                    &prior_version,
                    &prior_image,
                    &prior_status,
                    &state.agent_deletion_hook,
                )
                .await;
                tracing::error!(build_id = %build_id, %reason, "clone-and-deploy failed");
            } else {
                // Any other pre-build rejection (invalid/missing version, no
                // Dockerfile, a history-check DB error, ...) — nothing was
                // ever built or deployed, so restore exactly like a version
                // conflict instead of wiping an existing agent.
                restore_prior_state_or_clean_up(
                    db,
                    agent_id,
                    &prior_version,
                    &prior_image,
                    &prior_status,
                    &state.agent_deletion_hook,
                )
                .await;
                set_upload_status(db, &upload_id, &name, owner_id, "failed", None, Some(&e)).await;
                tracing::warn!(build_id = %build_id, %agent_id, %e, "clone-and-deploy rejected before any build ran");
            }
        }
    }
}

/// Execute the GitHub clone-and-deploy pipeline from inside the build worker.
///
/// Loads the owner's stored GitHub token, runs `git clone` via `GitHubService`,
/// writes the resulting archive to disk, then hands off to [`execute_clone_and_deploy`].
/// Because this runs in the build worker (not the HTTP handler), transient failures
/// are automatically retried up to `MAX_ATTEMPTS` times and the caller sees an
/// async 202 rather than a 502.
#[allow(clippy::too_many_arguments)]
pub async fn execute_github_clone_and_deploy(
    state: crate::state::AppState,
    build_id: Uuid,
    agent_id: Uuid,
    owner_id: Uuid,
    upload_id: String,
    name: String,
    repo_full_name: String,
    branch: String,
    ports: Vec<u16>,
    env: HashMap<String, String>,
    version_override: Option<String>,
    prior_version: Option<String>,
    prior_image: Option<String>,
    prior_status: Option<String>,
) {
    // GitHub service must be configured for cloning to work.
    let github_svc = match state.github_svc.as_ref() {
        Some(svc) => svc.clone(),
        None => {
            tracing::error!(%build_id, "github_clone_and_deploy: GitHub OAuth not configured");
            fail_github_clone_terminal(
                &state.db,
                build_id,
                agent_id,
                &upload_id,
                &name,
                owner_id,
                "GitHub OAuth not configured",
                &prior_version,
                &prior_image,
                &prior_status,
                &state.agent_deletion_hook,
            )
            .await;
            return;
        }
    };

    // Load the owner's GitHub access token from the DB.
    let token = github_token_of(&state.db, owner_id).await;

    let token = match token {
        Some(t) => t,
        None => {
            tracing::error!(%build_id, %owner_id, "github_clone_and_deploy: no GitHub token for owner");
            fail_github_clone_terminal(
                &state.db,
                build_id,
                agent_id,
                &upload_id,
                &name,
                owner_id,
                "GitHub not connected",
                &prior_version,
                &prior_image,
                &prior_status,
                &state.agent_deletion_hook,
            )
            .await;
            return;
        }
    };

    // Shallow-clone the repository into an in-memory tar.gz archive.
    let archive = match github_svc
        .clone_to_archive(&token, &repo_full_name, &branch)
        .await
    {
        Ok(a) => a,
        Err(e) => {
            tracing::error!(%build_id, %e, repo = %repo_full_name, "github_clone_and_deploy: git clone failed");
            fail_github_clone_terminal(
                &state.db,
                build_id,
                agent_id,
                &upload_id,
                &name,
                owner_id,
                "git clone failed",
                &prior_version,
                &prior_image,
                &prior_status,
                &state.agent_deletion_hook,
            )
            .await;
            return;
        }
    };

    // Where the files came from, before the check below runs: Doctor keeps a GitHub import's files
    // for a choice, and its pull request starts at this commit.
    if let Err(e) = sqlx::query(
        "INSERT INTO agent_doctor_github_sources (build_id, repo, branch, base_sha) \
         VALUES ($1, $2, $3, $4) ON CONFLICT (build_id) DO UPDATE \
         SET repo = EXCLUDED.repo, branch = EXCLUDED.branch, base_sha = EXCLUDED.base_sha",
    )
    .bind(build_id)
    .bind(&repo_full_name)
    .bind(&branch)
    .bind(&archive.commit_sha)
    .execute(&state.db)
    .await
    {
        tracing::warn!(%build_id, %e, "github_clone_and_deploy: could not record the cloned commit");
    }

    // Persist the archive to disk so execute_clone_and_deploy can read it.
    let tar_dir = std::env::temp_dir().join(format!("nasiko-ghclone-src-{build_id}"));
    let tar_gz_path = tar_dir.join("source.tar.gz");
    let write_ok = tokio::fs::create_dir_all(&tar_dir)
        .await
        .and(tokio::fs::write(&tar_gz_path, &archive.archive_bytes).await);

    if let Err(e) = write_ok {
        tracing::error!(%build_id, %e, "github_clone_and_deploy: write archive failed");
        let _ = tokio::fs::remove_dir_all(&tar_dir).await;
        fail_github_clone_terminal(
            &state.db,
            build_id,
            agent_id,
            &upload_id,
            &name,
            owner_id,
            "internal error saving archive",
            &prior_version,
            &prior_image,
            &prior_status,
            &state.agent_deletion_hook,
        )
        .await;
        return;
    }

    // The image tag is derived inside `execute_clone_and_deploy` from
    // `version_override`, not built here and passed down — and the prior_*
    // values are consumed there to restore the row on a version conflict, so
    // neither the tag nor a placeholder binding for them belongs in this
    // function any more.
    execute_clone_and_deploy(
        &state,
        build_id,
        agent_id,
        owner_id,
        upload_id,
        name,
        tar_gz_path,
        ports,
        env,
        version_override,
        prior_version,
        prior_image,
        prior_status,
    )
    .await;
}

/// The user's GitHub access token, decrypted; `None` when they have not connected GitHub (or it
/// cannot be read).
pub(crate) async fn github_token_of(db: &sqlx::PgPool, user_id: Uuid) -> Option<String> {
    use nasiko_secrets::SecretsCrypto;
    let row: Option<(serde_json::Value,)> = sqlx::query_as(
        "SELECT provider_metadata FROM user_identities \
         WHERE user_id = $1 AND provider = 'github'",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();
    row.and_then(|(meta,)| {
        meta.get("access_token")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
    })
    .and_then(|encrypted| SecretsCrypto::for_user(user_id).decrypt(&encrypted).ok())
}

/// Drive the agent and build to a terminal failed state when the clone step
/// fails before `execute_clone_and_deploy` can take over status management —
/// restoring `prior_*` on a pre-existing agent rather than deleting it, same
/// as every other rejection branch (see `restore_prior_state_or_clean_up`).
#[allow(clippy::too_many_arguments)]
async fn fail_github_clone_terminal(
    db: &sqlx::PgPool,
    build_id: Uuid,
    agent_id: Uuid,
    upload_id: &str,
    name: &str,
    owner_id: Uuid,
    reason: &str,
    prior_version: &Option<String>,
    prior_image: &Option<String>,
    prior_status: &Option<String>,
    deletion_hook: &std::sync::Arc<crate::agent_lifecycle::SwappableAgentDeletionHook>,
) {
    set_build_status(db, build_id, BuildStatus::Failed).await;
    set_upload_status(db, upload_id, name, owner_id, "failed", None, Some(reason)).await;
    restore_prior_state_or_clean_up(
        db,
        agent_id,
        prior_version,
        prior_image,
        prior_status,
        deletion_hook,
    )
    .await;
}

// ─── GET /deploy-status/{build_id} (SSE) ─────────────────────────────────────

/// Server-Sent Events stream of `{"status": ..., "build_id": ...}` on each
/// status change, polling every 3s until the build reaches `success`/`failed`
/// (or `{"status": "not_found"}` once, if the build id doesn't exist or the
/// caller neither owns its agent nor is a superuser).
/// Callers below deployer role get `200 {"available": false}` instead.
#[utoipa::path(
    get,
    path = "/api/agents/deploys/{build_id}/stream",
    tag = "agents",
    params(
        ("build_id" = Uuid, Path, description = "Build id"),
    ),
    responses(
        (status = 200, description = "`text/event-stream` of build status updates, or `{\"available\": false}`", content_type = "text/event-stream"),
    ),
)]
pub(crate) async fn deploy_status_sse(
    State(state): State<AppState>,
    claims: Claims,
    Path(build_id): Path<Uuid>,
) -> axum::response::Response {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return crate::unavailable();
    }
    match build::routes::may_read_build(&state.db, &claims, build_id).await {
        Ok(true) => {}
        Ok(false) => return build::routes::build_not_found_stream(),
        Err(e) => return build::routes::build_check_failed(&e, build_id),
    }
    let db = state.db.clone();

    let stream = async_stream::stream! {
        let mut last_status: Option<BuildStatus> = None;

        loop {
            let row: Option<BuildStatusRow> = sqlx::query_as(
                "SELECT status FROM agent_builds WHERE id = $1"
            )
            .bind(build_id)
            .fetch_optional(&db)
            .await
            .ok()
            .flatten();

            let Some(row) = row else {
                yield Ok::<_, Infallible>(Event::default().data(
                    serde_json::json!({"status": "not_found"}).to_string()
                ));
                break;
            };

            if Some(row.status) != last_status {
                last_status = Some(row.status);
                yield Ok(Event::default().data(
                    serde_json::json!({
                        "status": row.status,
                        "build_id": build_id,
                    })
                    .to_string(),
                ));
            }

            if matches!(row.status, BuildStatus::Success | BuildStatus::Failed) {
                break;
            }

            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    };

    Sse::new(stream)
        .keep_alive(KeepAlive::default())
        .into_response()
}

// ─── Upload status helpers ────────────────────────────────────────────────────

fn status_progress(status: &str) -> i32 {
    match status {
        "initiated" => 10,
        "processing" => 30,
        "capabilities_generated" => 50,
        "orchestration_triggered" => 60,
        "orchestration_processing" => 80,
        "completed" => 100,
        _ => 0,
    }
}

fn status_message_str(status: &str, agent_name: &str) -> String {
    match status {
        "initiated" => format!("Upload initiated for '{agent_name}'"),
        "processing" => "Processing agent source...".to_string(),
        "capabilities_generated" => "Agent capabilities generated".to_string(),
        "orchestration_triggered" => "Deployment triggered".to_string(),
        "orchestration_processing" => "Agent is being deployed...".to_string(),
        "completed" => format!("Agent '{agent_name}' deployed successfully"),
        "failed" => "Deployment failed".to_string(),
        _ => status.to_string(),
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct SourceInfoJson {
    filename: String,
    content_type: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct UploadStatusItem {
    upload_id: String,
    agent_name: String,
    status: String,
    progress_percentage: i32,
    source_info: SourceInfoJson,
    file_size: i64,
    capabilities_generated: bool,
    orchestration_triggered: bool,
    registry_updated: bool,
    agent_url: Option<String>,
    registry_id: Option<String>,
    status_message: String,
    error_details: Vec<String>,
    /// The last lines of a failed build's output: the compiler or Docker error behind the
    /// one-line `error_details`. Kept with the upload, so it outlives the agent a failed first
    /// upload removes (and its build rows with it).
    build_log_tail: Option<String>,
    /// Why a failed upload failed: one stable code (`dockerfile_missing`, `dependency_install_failed`,
    /// `deploy_declined`, …; `agents/failure.rs`), absent while it hasn't failed. Codes are only
    /// ever added, so a client maps the ones it knows and falls back to `error_details`.
    failure_code: Option<String>,
    validation_errors: Vec<serde_json::Value>,
    created_at: String,
    updated_at: String,
    completed_at: Option<String>,
    processing_duration: f64,
    orchestration_duration: Option<f64>,
}

fn row_to_status_item(row: UploadStatusRow) -> UploadStatusItem {
    let progress = status_progress(&row.status);
    let is_done = matches!(row.status.as_str(), "completed" | "failed");
    let cap_gen = matches!(
        row.status.as_str(),
        "capabilities_generated"
            | "orchestration_triggered"
            | "orchestration_processing"
            | "completed"
    );
    let orch_trig = matches!(
        row.status.as_str(),
        "orchestration_triggered" | "orchestration_processing" | "completed"
    );
    let processing_duration =
        (row.updated_at - row.created_at).num_milliseconds().max(0) as f64 / 1000.0;
    let status_msg = status_message_str(&row.status, &row.agent_name);
    let error_details: Vec<String> = row.error_message.into_iter().collect();
    let filename = format!("{}.zip", row.agent_name);
    UploadStatusItem {
        upload_id: row.upload_id,
        agent_name: row.agent_name.clone(),
        status: row.status,
        progress_percentage: progress,
        source_info: SourceInfoJson {
            filename,
            content_type: "application/zip".to_string(),
        },
        file_size: 0,
        capabilities_generated: cap_gen,
        orchestration_triggered: orch_trig,
        registry_updated: is_done && progress == 100,
        agent_url: row.agent_url,
        registry_id: None,
        status_message: status_msg,
        error_details,
        build_log_tail: row.build_log_tail,
        failure_code: row.failure_code,
        validation_errors: vec![],
        created_at: row.created_at.to_rfc3339(),
        updated_at: row.updated_at.to_rfc3339(),
        completed_at: is_done.then(|| row.updated_at.to_rfc3339()),
        processing_duration,
        orchestration_duration: None,
    }
}

// ─── GET /upload-status/{upload_id} ─────────────────────────────────────────

/// Get the status of a single upload/build (by `upload_id`, i.e. the build id
/// as a string). Callers below deployer role, or a non-owner non-superuser,
/// get `200 {"available": false}` instead of an error.
#[utoipa::path(
    get,
    path = "/api/agents/uploads/{upload_id}",
    tag = "agents",
    params(
        ("upload_id" = String, Path, description = "Upload/build id"),
    ),
    responses(
        (status = 200, description = "Upload status, or `{\"available\": false}`", body = UploadStatusItem),
        (status = 404, description = "No such upload"),
    ),
)]
pub(crate) async fn get_upload_status(
    State(state): State<AppState>,
    claims: Claims,
    Path(upload_id): Path<String>,
) -> impl IntoResponse {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return crate::unavailable();
    }
    let user_id: Uuid = match claims.sub.parse() {
        Ok(id) => id,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };

    let result = if claims.is_superuser {
        sqlx::query_as::<_, UploadStatusRow>(&format!(
            "SELECT {UPLOAD_STATUS_COLUMNS}
             FROM upload_status us
             LEFT JOIN agents a ON a.id = us.agent_id AND a.deleted_at IS NULL
             WHERE us.upload_id = $1"
        ))
        .bind(&upload_id)
        .fetch_optional(&state.db)
        .await
    } else {
        sqlx::query_as::<_, UploadStatusRow>(&format!(
            "SELECT {UPLOAD_STATUS_COLUMNS}
             FROM upload_status us
             LEFT JOIN agents a ON a.id = us.agent_id AND a.deleted_at IS NULL
             WHERE us.upload_id = $1 AND us.owner_id = $2"
        ))
        .bind(&upload_id)
        .bind(user_id)
        .fetch_optional(&state.db)
        .await
    };

    match result {
        Ok(Some(row)) => Json(row_to_status_item(row)).into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(e) => {
            tracing::error!(%e, upload_id, "get_upload_status db error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ─── GET /agents/uploads ─────────────────────────────────────────────────────

#[derive(Debug, Deserialize, IntoParams)]
pub(crate) struct UploadListQuery {
    #[serde(default = "default_upload_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

fn default_upload_limit() -> i64 {
    10
}

/// Response envelope for `GET /upload-status` — documents the shape of the ad
/// hoc `serde_json::json!` object the handler returns.
#[derive(Serialize, ToSchema)]
pub(crate) struct UploadStatusListResponse {
    data: Vec<UploadStatusItem>,
    status_code: u16,
    message: String,
}

/// List the caller's uploads/builds, newest first (superuser → all). Also
/// mounted at the top-level `/api/upload-status` alias (`status_router`).
/// Callers below deployer role get `200 {"available": false}` instead of an error.
#[utoipa::path(
    get,
    path = "/api/agents/uploads",
    tag = "agents",
    params(UploadListQuery),
    responses(
        (status = 200, description = "Upload statuses, or `{\"available\": false}`", body = UploadStatusListResponse),
    ),
)]
pub(crate) async fn list_upload_status(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<UploadListQuery>,
) -> impl IntoResponse {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return crate::unavailable();
    }
    let user_id: Uuid = match claims.sub.parse() {
        Ok(id) => id,
        Err(_) => return StatusCode::UNAUTHORIZED.into_response(),
    };

    let limit = q.limit.clamp(1, 100);
    let offset = q.offset.max(0);

    let rows = if claims.is_superuser {
        sqlx::query_as::<_, UploadStatusRow>(&format!(
            "SELECT {UPLOAD_LIST_COLUMNS}
             FROM upload_status us
             LEFT JOIN agents a ON a.id = us.agent_id AND a.deleted_at IS NULL
             ORDER BY us.created_at DESC LIMIT $1 OFFSET $2"
        ))
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db)
        .await
    } else {
        sqlx::query_as::<_, UploadStatusRow>(&format!(
            "SELECT {UPLOAD_LIST_COLUMNS}
             FROM upload_status us
             LEFT JOIN agents a ON a.id = us.agent_id AND a.deleted_at IS NULL
             WHERE us.owner_id = $1 ORDER BY us.created_at DESC LIMIT $2 OFFSET $3"
        ))
        .bind(user_id)
        .bind(limit)
        .bind(offset)
        .fetch_all(&state.db)
        .await
    };

    match rows {
        Ok(data) => {
            let items: Vec<UploadStatusItem> = data.into_iter().map(row_to_status_item).collect();
            let count = items.len();
            Json(serde_json::json!({
                "data": items,
                "status_code": 200,
                "message": format!("Retrieved {count} upload records"),
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!(%e, "list_upload_status db error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}

// ─── GET /agents/upload-agents ───────────────────────────────────────────────

#[derive(Debug, sqlx::FromRow)]
struct UploadAgentRow {
    agent_id: Option<Uuid>,
    agent_name: String,
    upload_id: String,
    error_message: Option<String>,
    description: Option<String>,
    tags: Vec<String>,
    icon_url: Option<String>,
    version: Option<String>,
    agent_status: Option<String>,
    metadata: sqlx::types::Json<serde_json::Value>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct UploadInfoResponse {
    upload_type: String,
    upload_status: String,
    status_message: Option<String>,
    error_detail: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct UploadAgentResponse {
    agent_id: String,
    agent_name: String,
    icon_url: Option<String>,
    upload_info: UploadInfoResponse,
    tags: Vec<String>,
    description: Option<String>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct UploadAgentsListResponse {
    data: Vec<UploadAgentResponse>,
    status_code: u16,
    message: String,
}

fn agent_display_status(agent_status: Option<&str>) -> &'static str {
    match agent_status {
        Some("running") => "Active",
        Some("parked") => "Parked",
        Some("deploying") | Some("pending") | Some("building") => "Deploying",
        Some("failed") => "Failed",
        Some("stopped") | Some("registered") => "Stopped",
        _ => "Unknown",
    }
}

fn agent_status_message(display_status: &str, version: Option<&str>) -> Option<String> {
    match display_status {
        "Active" => Some(format!(
            "Agent v{} deployed successfully",
            version.unwrap_or("1.0.0")
        )),
        "Deploying" => Some("Agent is being deployed...".to_string()),
        "Failed" => Some("Deployment failed".to_string()),
        "Stopped" => Some("Agent is stopped".to_string()),
        "Parked" => Some("Agent is parked; the first request starts it".to_string()),
        _ => None,
    }
}

/// List agents the caller has uploaded (superuser → all), one row per agent
/// (most recent upload), joined with live catalog metadata.
#[utoipa::path(
    get,
    path = "/api/agents/my-uploads",
    tag = "agents",
    responses(
        (status = 200, description = "Uploaded agents, newest first (max 50)", body = UploadAgentsListResponse),
    ),
)]
pub(crate) async fn list_upload_agents(
    State(state): State<AppState>,
    claims: Claims,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Join with agents to pull live metadata (tags, description, icon_url, version, status).
    // DISTINCT ON keeps the most recent upload row per agent.
    // Always filter by owner_id — even admins should only see their own uploads.
    let rows: Result<Vec<UploadAgentRow>, _> = sqlx::query_as(
        r#"SELECT DISTINCT ON (COALESCE(us.agent_id::text, us.upload_id))
               us.agent_id,
               us.agent_name,
               us.upload_id,
               us.error_message,
               a.description,
               COALESCE(a.tags, '{}') AS tags,
               a.icon_url,
               a.version,
               a.status AS agent_status,
               us.metadata
           FROM upload_status us
           JOIN agents a ON a.id = us.agent_id AND a.deleted_at IS NULL
           WHERE us.owner_id = $1
           ORDER BY COALESCE(us.agent_id::text, us.upload_id), us.created_at DESC
           LIMIT 50"#,
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await;

    match rows {
        Ok(rows) => {
            let count = rows.len();
            let data = rows
                .into_iter()
                .map(|r| {
                    let display_status = agent_display_status(r.agent_status.as_deref());
                    let status_message = agent_status_message(display_status, r.version.as_deref());
                    UploadAgentResponse {
                        agent_id: r
                            .agent_id
                            .map(|id| id.to_string())
                            .unwrap_or_else(|| r.upload_id.clone()),
                        agent_name: r.agent_name,
                        icon_url: r.icon_url,
                        upload_info: UploadInfoResponse {
                            upload_type: r
                                .metadata
                                .get("upload_type")
                                .and_then(|v| v.as_str())
                                .unwrap_or("zip")
                                .to_string(),
                            upload_status: display_status.to_string(),
                            status_message,
                            error_detail: r.error_message,
                        },
                        tags: r.tags,
                        description: r.description,
                    }
                })
                .collect();
            Json(UploadAgentsListResponse {
                data,
                status_code: 200,
                message: format!("Retrieved {count} upload agents for user"),
            })
            .into_response()
        }
        Err(e) => {
            tracing::error!(%e, "list_upload_agents db error");
            StatusCode::INTERNAL_SERVER_ERROR.into_response()
        }
    }
}
