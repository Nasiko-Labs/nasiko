use axum::{
    Json, Router,
    extract::{Multipart, Path, State, multipart::MultipartError},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{post, put},
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use nasiko_runtime::DeploymentStatus;

use crate::agent_scaling::{ParkingPolicy, save_parking_policy};
use crate::agents::upload::BuildJobPayload;
use crate::auth::Claims;
use crate::build::{self, BuildStatus, download_repo_tarball, routes::extract_zip_to_dir};
use crate::github::load_github_token;
use crate::state::AppState;

use super::utils::{
    record_failed_build_output, set_build_status, set_upload_status, store_build_logs,
};

/// Max multipart body for an agent update (mirrors the upload router). Without
/// this the update route inherited axum's 2 MiB default, and `field.bytes()`
/// buffering was otherwise unbounded (SRV-4).
const MAX_UPDATE_BYTES: usize = 100 * 1024 * 1024; // 100 MiB

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/{id}/update", put(update_agent))
        .route("/{id}/rollback", post(rollback_agent))
        .layer(axum::extract::DefaultBodyLimit::max(MAX_UPDATE_BYTES))
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct UpdateAgentResponse {
    build_id: Uuid,
    agent_id: Uuid,
    new_version: String,
    previous_version: String,
    status: &'static str,
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct RollbackRequest {
    target_version: Option<String>,
    reason: Option<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RollbackResponse {
    build_id: Uuid,
    agent_id: Uuid,
    rolled_back_to: String,
    rolled_back_from: String,
    status: &'static str,
}

#[derive(Debug, sqlx::FromRow)]
pub struct AgentVersionRow {
    pub version: String,
    pub image_tag: String,
    pub can_rollback: bool,
}

/// Multipart form for `PUT /{id}/update` — a `.zip` `source` file plus optional
/// `version` (a strategy keyword `auto`/`patch`/`minor`/`major`, or an explicit
/// semver string greater than the current version), `changelog` and `parking_policy`
/// fields.
#[derive(ToSchema)]
#[allow(dead_code)]
pub(crate) struct UpdateAgentForm {
    #[schema(value_type = String, format = Binary)]
    source: Vec<u8>,
    version: Option<String>,
    changelog: Option<String>,
    /// `auto` | `resident`. Omit to keep the agent's stored policy.
    parking_policy: Option<String>,
}

// ─── PUT /{id}/update ─────────────────────────────────────────────────────────

/// Rebuild and redeploy an agent from a new source archive, bumping its
/// version. Runs the build asynchronously (poll via `/uploads/{id}` SSE or
/// `/deploys/{build_id}/stream`). Owner-or-superuser only.
#[utoipa::path(
    put,
    path = "/api/agents/{id}/update",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    request_body(content = UpdateAgentForm, content_type = "multipart/form-data"),
    responses(
        (status = 202, description = "Build queued", body = UpdateAgentResponse),
        (status = 400, description = "Invalid version/strategy or parking_policy, non-.zip or empty source, or an unreadable upload"),
        (status = 403, description = "Caller cannot manage this agent, or `code_change_not_allowed`: only the owner or a superuser changes its code"),
        (status = 404, description = "No such agent"),
        (status = 409, description = "Version already exists or is not greater than current"),
        (status = 413, description = "Upload larger than 100 MiB"),
    ),
)]
pub(crate) async fn update_agent(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
    mut multipart: Multipart,
) -> impl IntoResponse {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Fetch agent — verify it exists and capture state we need for the update.
    // Include `image` so we can roll it back if the build fails. Include `writable`
    // so an in-place code update doesn't silently drop the agent's persistent
    // storage mount — there is no `--writable` flag on this endpoint; it only ever
    // carries forward whatever the agent's most recent upload/deploy set.
    #[derive(sqlx::FromRow)]
    struct UpdateAgentRow {
        name: String,
        version: String,
        image: Option<String>,
        status: String,
        owner_id: Uuid,
        writable: bool,
        writable_path: Option<String>,
    }

    let agent: Option<UpdateAgentRow> = match sqlx::query_as(
        "SELECT name, version, image, status, owner_id, writable, writable_path FROM agents WHERE id = $1",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(%e, %agent_id, "update_agent: db error fetching agent");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let Some(UpdateAgentRow {
        name: agent_name,
        version: current_version,
        image: prev_image,
        status: prev_status,
        owner_id: agent_owner_id,
        writable,
        writable_path,
    }) = agent
    else {
        return StatusCode::NOT_FOUND.into_response();
    };

    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !crate::acl::can_change_agent_code(&state, &claims, agent_id).await {
        return crate::acl::code_change_not_allowed();
    }

    // Parse multipart fields.
    let mut source_data: Option<Vec<u8>> = None;
    let mut requested_version: Option<String> = None;
    let mut changelog: Option<String> = None;
    let mut parking_policy: Option<String> = None;

    loop {
        let field = match multipart.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(e) => return unreadable_upload(&e, agent_id),
        };
        match field.name().unwrap_or("") {
            "source" => {
                // Validate file extension before buffering the entire payload.
                let fname = field.file_name().unwrap_or("").to_string();
                if !fname.is_empty() && !fname.ends_with(".zip") {
                    return (StatusCode::BAD_REQUEST, "source must be a .zip file").into_response();
                }
                let data = match field.bytes().await {
                    Ok(data) => data,
                    Err(e) => return unreadable_upload(&e, agent_id),
                };
                if data.is_empty() {
                    return (StatusCode::BAD_REQUEST, "source zip is empty").into_response();
                }
                source_data = Some(data.to_vec());
            }
            "version" => match field.text().await {
                Ok(text) => requested_version = Some(text).filter(|s| !s.is_empty()),
                Err(e) => return unreadable_upload(&e, agent_id),
            },
            "changelog" => match field.text().await {
                Ok(text) => changelog = Some(text).filter(|s| !s.is_empty()),
                Err(e) => return unreadable_upload(&e, agent_id),
            },
            "parking_policy" => match field.text().await {
                Ok(text) => parking_policy = Some(text),
                Err(e) => return unreadable_upload(&e, agent_id),
            },
            _ => {}
        }
    }
    let parking_policy = match ParkingPolicy::from_request_field(parking_policy.as_deref()) {
        Ok(policy) => policy,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    // Determine new version.
    // Accepts strategy keywords (auto, patch, minor, major) or an explicit semver string (e.g. "1.2.3").
    let new_version = match requested_version.as_deref() {
        None | Some("auto") | Some("patch") => {
            if semver::Version::parse(&current_version).is_err() {
                return (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "current version '{current_version}' is not valid semver — \
                         supply an explicit version (e.g. 1.0.0)"
                    ),
                )
                    .into_response();
            }
            bump_patch_version(&current_version)
        }
        Some("minor") => {
            if semver::Version::parse(&current_version).is_err() {
                return (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "current version '{current_version}' is not valid semver — \
                         supply an explicit version (e.g. 1.0.0)"
                    ),
                )
                    .into_response();
            }
            bump_minor_version(&current_version)
        }
        Some("major") => {
            if semver::Version::parse(&current_version).is_err() {
                return (
                    StatusCode::BAD_REQUEST,
                    format!(
                        "current version '{current_version}' is not valid semver — \
                         supply an explicit version (e.g. 1.0.0)"
                    ),
                )
                    .into_response();
            }
            bump_major_version(&current_version)
        }
        Some(v) => {
            // Must be a plain `x.y.z` — the same rule `record_version_change` enforces
            // below. Accepting a fuller SemVer here (e.g. a prerelease like `1.2.3-beta`)
            // would let the deploy go through while history-recording later rejects it,
            // leaving the running agent on a version with no history row.
            let new_sv = match super::versions::parse_plain_version(v) {
                Some(sv) => sv,
                None => {
                    return (
                        StatusCode::BAD_REQUEST,
                        "version must be in x.y.z format (e.g. 1.2.3) or a strategy keyword: auto, patch, minor, major",
                    )
                        .into_response()
                }
            };
            // Enforce strictly-greater-than only when current is valid semver too.
            if let Ok(cur) = semver::Version::parse(&current_version)
                && new_sv <= cur
            {
                return (
                    StatusCode::CONFLICT,
                    format!("version {v} must be greater than current {current_version}"),
                )
                    .into_response();
            }
            v.to_string()
        }
    };

    // 409 if this exact version was already successfully built.
    let version_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_versions WHERE agent_id = $1 AND version = $2)",
    )
    .bind(agent_id)
    .bind(&new_version)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);

    if version_exists {
        return (
            StatusCode::CONFLICT,
            format!("version {new_version} already exists for this agent"),
        )
            .into_response();
    }

    let image_tag = crate::agents::build_image_tag(
        &state.config.agent_image_registry,
        agent_owner_id,
        &agent_name,
        &new_version,
    );

    // Validate image namespace
    if let Err((code, msg)) = crate::agents::validate_image_ref(
        &state.db,
        &state.config.agent_image_registry,
        &state.config.agent_image_registry_aliases,
        &image_tag,
        agent_owner_id,
        claims.is_superuser,
    )
    .await
    {
        return (code, msg).into_response();
    }

    // Stored before the build is queued, so the worker's deploy reads it from the row. Not in
    // one transaction with the queueing below (this handler writes each row on its own): an
    // update whose job then fails to queue keeps the new policy, which takes effect at the
    // agent's next deploy, as one saved through `PUT /api/agents/{id}` would.
    if let Some(policy) = parking_policy
        && let Err(e) = save_parking_policy(&state.db, agent_id, policy).await
    {
        tracing::error!(%e, %agent_id, "update_agent: save parking policy");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    // Optimistic write — lets the UI show "deploying to <image_tag>".
    // On failure the background task rolls both version and image back.
    let _ = sqlx::query(
        "UPDATE agents SET status = 'deploying', version = $2, image = $3, updated_at = now() \
         WHERE id = $1",
    )
    .bind(agent_id)
    .bind(&new_version)
    .bind(&image_tag)
    .execute(&state.db)
    .await;

    // Create a build record.
    let build_id = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference, triggered_by) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(agent_id)
    .bind(&new_version)
    .bind(&image_tag)
    .bind(owner_id)
    .fetch_one(&state.db)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(%e, %agent_id, "update_agent: create build record");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // Write zip to disk so the worker has a durable path after this request completes.
    let zip_path = if let Some(ref data) = source_data {
        let zip_dir = std::env::temp_dir().join(format!("nasiko-update-{build_id}"));
        if let Err(e) = tokio::fs::create_dir_all(&zip_dir).await {
            tracing::error!(%e, %agent_id, "update: create update dir failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
        let path = zip_dir.join("upload.zip");
        if let Err(e) = tokio::fs::write(&path, data).await {
            tracing::error!(%e, %agent_id, "update: write update zip failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
        Some(path.to_string_lossy().into_owned())
    } else {
        None
    };

    let payload = BuildJobPayload::Update {
        build_id,
        agent_id,
        owner_id,
        agent_owner_id,
        name: agent_name.clone(),
        zip_path,
        image_tag: image_tag.clone(),
        new_version: new_version.clone(),
        prev_version: current_version.clone(),
        prev_image,
        prev_status: Some(prev_status),
        changelog,
        writable,
        writable_path,
    };
    if let Err(e) =
        sqlx::query("INSERT INTO build_jobs (agent_id, owner_id, payload) VALUES ($1, $2, $3)")
            .bind(agent_id)
            .bind(owner_id)
            .bind(serde_json::to_value(&payload).expect("serialize update payload"))
            .execute(&state.db)
            .await
    {
        tracing::error!(%e, %agent_id, "update: queue build_jobs db error");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }
    state.wake_build_worker().await;
    crate::acl::audit_change(
        &state,
        &claims,
        crate::resource_audit::ResourceKind::Agent,
        agent_id,
        Some(agent_owner_id),
        "agent.code.update",
    )
    .await;

    (
        StatusCode::ACCEPTED,
        Json(UpdateAgentResponse {
            build_id,
            agent_id,
            new_version,
            previous_version: current_version,
            status: "queued",
        }),
    )
        .into_response()
}

/// The answer to an update body that could not be read: `413` when it is over
/// [`MAX_UPDATE_BYTES`], `400` for anything else (malformed, or the client hung
/// up mid-upload). Never treated as "no source": that queues a rebuild from
/// GitHub, so the caller would get a `202` and a build without their upload.
fn unreadable_upload(e: &MultipartError, agent_id: Uuid) -> Response {
    tracing::warn!(error = %e, %agent_id, "update: could not read the multipart body");
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        let limit_mib = MAX_UPDATE_BYTES / (1024 * 1024);
        (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("upload is larger than {limit_mib} MiB"),
        )
            .into_response()
    } else {
        (StatusCode::BAD_REQUEST, "could not read the upload").into_response()
    }
}

fn bump_patch_version(current: &str) -> String {
    semver::Version::parse(current)
        .map(|mut v| {
            v.patch += 1;
            v.to_string()
        })
        .unwrap_or_else(|_| format!("{current}.1"))
}

fn bump_minor_version(current: &str) -> String {
    semver::Version::parse(current)
        .map(|mut v| {
            v.minor += 1;
            v.patch = 0;
            v.to_string()
        })
        .unwrap_or_else(|_| format!("{current}.1"))
}

fn bump_major_version(current: &str) -> String {
    semver::Version::parse(current)
        .map(|mut v| {
            v.major += 1;
            v.minor = 0;
            v.patch = 0;
            v.to_string()
        })
        .unwrap_or_else(|_| format!("{current}.1"))
}

/// Look up the stored GitHub source for an agent and decrypt the owner's token.
/// Returns `(full_repo, token)` where `full_repo` is `"owner/repo"`.
async fn resolve_agent_github_source(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    owner_id: Uuid,
) -> Option<(String, String)> {
    let github_url: String = sqlx::query_scalar(
        "SELECT github_url FROM agent_builds \
         WHERE agent_id = $1 AND github_url IS NOT NULL \
         ORDER BY created_at DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten()?;

    // Normalise the stored URL to "owner/repo":
    // handles https://github.com/owner/repo, https://github.com/owner/repo.git,
    // git@github.com:owner/repo, and bare owner/repo strings.
    let normalised = github_url.trim_end_matches('/');
    let bare = normalised
        .strip_prefix("git@github.com:")
        .unwrap_or(normalised)
        .trim_start_matches("https://github.com/")
        .trim_start_matches("http://github.com/");
    let bare = bare.strip_suffix(".git").unwrap_or(bare);

    if !build::is_valid_repo_name(bare) {
        tracing::warn!(agent_id = %agent_id, raw_url = %github_url, "stored github_url is not a valid owner/repo");
        return None;
    }

    let token = load_github_token(db, owner_id).await?;
    Some((bare.to_string(), token))
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_agent_update(
    state: AppState,
    build_id: Uuid,
    agent_id: Uuid,
    owner_id: Uuid,
    agent_owner_id: Uuid,
    name: String,
    source_data: Option<Vec<u8>>,
    image_tag: String,
    new_version: String,
    prev_version: String,
    prev_image: Option<String>,
    prev_status: Option<String>,
    changelog: Option<String>,
    writable: bool,
    writable_path: Option<String>,
) {
    let db = &state.db;
    let upload_id = build_id.to_string();
    // Before anything resets the agent's state mode for the new image.
    let scaling = state.agent_scaling.begin_deploy(agent_id).await;

    set_build_status(db, build_id, BuildStatus::Building).await;
    set_upload_status(db, &upload_id, &name, owner_id, "initiated", None, None).await;

    let tmp_dir = std::env::temp_dir().join(format!("nasiko-update-{build_id}"));

    // The image build's captured output, filled once the build runs so the Builds tab can show it.
    let mut build_logs = String::new();
    // Set when the runtime declines the deploy, so the user is told why instead of a generic reason.
    let mut declined = None;

    let result: Result<(DeploymentStatus, Vec<i32>), String> = async {
        // Resolve the source directory — either from a zip or a GitHub re-deploy.
        let agent_source_dir = if let Some(zip_data) = source_data {
            let tmp = tmp_dir.clone();
            tokio::task::spawn_blocking(move || extract_zip_to_dir(&zip_data, &tmp))
                .await
                .map_err(|e| format!("extract task failed: {e}"))??;
            tmp_dir.clone()
        } else {
            // GitHub re-deploy: download the tarball and find the inner top-level dir.
            let (full_repo, token) = resolve_agent_github_source(db, agent_id, owner_id)
                .await
                .ok_or_else(|| "no source provided and no GitHub source on record".to_string())?;

            let tarball = download_repo_tarball(&state.http_client, &token, &full_repo).await?;

            let tmp = tmp_dir.clone();
            tokio::task::spawn_blocking(move || build::extract_tar_gzip(&tarball, &tmp))
                .await
                .map_err(|e| format!("extract task failed: {e}"))??;

            // GitHub archives unpack into a single top-level dir (e.g. owner-repo-<sha>/).
            // Find it so we can look for the Dockerfile there.
            let inner = tokio::fs::read_dir(&tmp_dir)
                .await
                .map_err(|e| format!("read extracted dir: {e}"))?
                .next_entry()
                .await
                .map_err(|e| format!("read inner dir entry: {e}"))?
                .map(|e| e.path());

            match inner {
                Some(p) if p.is_dir() => p,
                _ => tmp_dir.clone(),
            }
        };

        set_upload_status(db, &upload_id, &name, owner_id, "processing", None, None).await;

        // Before the Dockerfile check below, so a source that fails it still gets a report. An
        // update carries no env or ports of its own: the agent keeps its stored ones.
        let doctor = super::xray::check_source(
            &state,
            super::xray::SourceCheck {
                agent_id,
                build_id,
                actor_id: Some(owner_id),
                way_in: super::xray::WayIn::Update,
                source_dir: &agent_source_dir,
                caller_env_names: Vec::new(),
                ports: super::xray::deployed_ports(db, agent_id).await,
            },
        )
        .await;

        // Doctor works on the folder while the image builds; the build never waits for it.
        build_logs = doctor
            .alongside(async {
                let dockerfile_path = agent_source_dir.join("Dockerfile");
                if !dockerfile_path.exists() {
                    return Err("no Dockerfile found in source".to_string());
                }

                let src = agent_source_dir.clone();
                let tar_bytes = tokio::task::spawn_blocking(move || build::tar_directory(&src))
                    .await
                    .map_err(|e| format!("tar task failed: {e}"))??;
                Ok(state
                    .runtime
                    .build(&tar_bytes, &image_tag)
                    .await
                    .map_err(|e| format!("build: {e}"))?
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
        // Built with agent_owner_id (the agent's real owner), NOT owner_id (the caller) -
        // a superuser/ACL-grantee updating someone else's agent must not cause that
        // agent to resolve the caller's secrets/llm_config instead of its own owner's.
        // Nothing below can fail before `scaling.deploy` (spec building and the pull
        // credential attach are infallible; the latter logs its errors), so the durable state
        // mode the build above may have reset needs no restoring on an early exit.
        let env = crate::agents::deploy_env::build(
            &state,
            agent_id,
            agent_owner_id,
            Default::default(),
            crate::agents::deploy_env::StateModeOnDeploy::Reset,
        )
        .await;
        // Key on the agent UUID (not name) so the update re-targets the existing
        // workload instead of spawning an orphaned name-keyed duplicate (RUN-2/7).
        let mut spec = crate::agents::build_agent_spec(
            agent_id,
            &name,
            image_tag.clone(),
            vec![],
            env,
            &state.config.agent_default_memory,
            plan,
            writable,
            writable_path.clone(),
            agent_owner_id,
        );
        crate::agents::attach_pull_credential(
            &state.db,
            &state.config.agent_runtime,
            &state.config.agent_image_registry,
            &mut spec,
            agent_id,
        )
        .await;
        // Capture the ports build_agent_spec actually resolved (defaults empty -> 8000)
        // so they can be persisted below (RUN-3b) — restart reads this back.
        let spec_ports: Vec<i32> = spec.ports.iter().map(|&p| p as i32).collect();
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
        Ok((deploy_status, spec_ports))
    }
    .await;

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    match result {
        Ok((deploy_status, spec_ports)) => {
            // Record the new version (archives the old one, enables rollback).
            // No overwrite here — a reused version was already rejected earlier.
            super::versions::record_version_change_with_retry(db, || {
                super::versions::VersionChange {
                    agent_id,
                    build_id: Some(build_id),
                    version: &new_version,
                    image_tag: &image_tag,
                    changelog: changelog.as_deref(),
                }
            })
            .await;

            let agent_url = crate::agents::resolve_agent_url(
                &state.runtime,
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
            // Refresh card-derived fields (skills, description, transport_path)
            // for the newly deployed version.
            tokio::spawn(super::utils::fetch_agent_card_with_retry(
                state.db.clone(),
                state.http_client.clone(),
                state.runtime.clone(),
                state.llm_backend.clone(),
                agent_id,
                agent_url.clone(),
            ));
            super::xray::spawn_live_check(&state, agent_id, build_id, agent_url.clone());

            // Persist k8s_deployment_name (= agent UUID string) + spec_image + spec_ports
            // so the crash guardian and restart can find/rebuild this workload after an
            // update (RUN-3/RUN-3b); without spec_ports, restart_deployment falls back
            // to a hardcoded port 8000 guess instead of the port this deploy actually used.
            // owner_id here must be the agent's real owner (agent_owner_id), not the
            // caller who triggered this update — restart_deployment reads this exact
            // column and re-injects LLM wiring from it, so a wrong value here would
            // corrupt every future restart's wiring too, not just this one.
            let _ = sqlx::query(
                "INSERT INTO agent_deployments (agent_id, build_id, status, owner_id, k8s_deployment_name, spec_image, spec_ports) \
                 VALUES ($1, $2, 'running', $3, $4, $5, $6)",
            )
            .bind(agent_id)
            .bind(build_id)
            .bind(agent_owner_id)
            .bind(agent_id.to_string())
            .bind(&image_tag)
            .bind(&spec_ports)
            .execute(db)
            .await;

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
            tracing::info!(build_id = %build_id, %agent_id, %new_version, "agent update succeeded");
        }
        Err(e) => {
            // Roll back both version and image so the row stays consistent with
            // what is actually running. prev_image is None only for the very first
            // deploy, in which case NULL is the correct fallback anyway.
            // A deploy the runtime declined is no failure of the agent, which keeps the status it
            // had (a stopped or parked agent stays so); a job queued before the status was carried
            // has none to restore and ends `failed`, as does one that read another update's
            // `deploying` placeholder.
            let status = match (&declined, &prev_status) {
                (Some(_), Some(prev)) if prev != "deploying" => prev.as_str(),
                _ => "failed",
            };
            // The status moves only while the row still says `deploying`: one someone set during
            // the build (a stop) is not overwritten.
            let _ = sqlx::query(
                "UPDATE agents SET \
                 status = CASE WHEN status = 'deploying' THEN $4 ELSE status END, \
                 version = $2, image = $3, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&prev_version)
            .bind(&prev_image)
            .bind(status)
            .execute(db)
            .await;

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
                Some(declined.as_deref().unwrap_or("agent update failed")),
            )
            .await;
            tracing::error!(build_id = %build_id, %agent_id, %e, "agent update failed");
        }
    }
}

// ─── POST /{id}/rollback ──────────────────────────────────────────────────────

/// Roll back to a previous rollback-eligible version (defaults to the most
/// recent one) — a synthetic build record so the same SSE polling path works,
/// no image rebuild. Owner-or-superuser only.
#[utoipa::path(
    post,
    path = "/api/agents/{id}/rollback",
    tag = "agents",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    request_body(content = RollbackRequest, description = "Optional; omit or send an empty body to use defaults"),
    responses(
        (status = 202, description = "Rollback queued", body = RollbackResponse),
        (status = 400, description = "Target version is not rollback-eligible"),
        (status = 403, description = "Caller cannot manage this agent, or `code_change_not_allowed`: only the owner or a superuser changes its code"),
        (status = 404, description = "No such agent, or no such target version"),
        (status = 409, description = "No eligible rollback version"),
        (status = 422, description = "Invalid JSON body"),
    ),
)]
pub(crate) async fn rollback_agent(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<Uuid>,
    // Use raw bytes so malformed JSON returns 422 instead of silently defaulting
    // to "no body" (which Option<Json<T>> does in Axum 0.8).
    body: axum::body::Bytes,
) -> impl IntoResponse {
    let caller_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Parse optional JSON body — empty body is valid (use defaults).
    let req: Option<RollbackRequest> = if body.is_empty() {
        None
    } else {
        match serde_json::from_slice(&body) {
            Ok(r) => Some(r),
            Err(_) => {
                return (StatusCode::UNPROCESSABLE_ENTITY, "invalid JSON body").into_response();
            }
        }
    };

    // Fetch agent — verify exists. Include `writable` so a rollback carries forward
    // the agent's persistent-storage mount (same reasoning as update_agent above).
    let agent: Option<(String, String, Uuid, bool, Option<String>)> = match sqlx::query_as(
        "SELECT name, version, owner_id, writable, writable_path FROM agents WHERE id = $1",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            tracing::error!(%e, %agent_id, "rollback_agent: db error");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let (agent_name, current_version, agent_owner_id, writable, writable_path) = match agent {
        Some(r) => r,
        None => return StatusCode::NOT_FOUND.into_response(),
    };

    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !crate::acl::can_change_agent_code(&state, &claims, agent_id).await {
        return crate::acl::code_change_not_allowed();
    }

    let reason = req.as_ref().and_then(|b| b.reason.clone());
    let target_version_req = req.and_then(|b| b.target_version);

    // Resolve the target version.
    let target: AgentVersionRow = match &target_version_req {
        Some(v) => {
            let row: Option<AgentVersionRow> = match sqlx::query_as(
                "SELECT version, image_tag, can_rollback \
                 FROM agent_versions WHERE agent_id = $1 AND version = $2",
            )
            .bind(agent_id)
            .bind(v)
            .fetch_optional(&state.db)
            .await
            {
                Ok(r) => r,
                Err(e) => {
                    tracing::error!(%e, %agent_id, "rollback_agent: fetch target version");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            };

            match row {
                None => {
                    return (StatusCode::NOT_FOUND, format!("version {v} not found"))
                        .into_response();
                }
                Some(r) if !r.can_rollback => {
                    return (
                        StatusCode::BAD_REQUEST,
                        format!("version {v} is not rollback-eligible"),
                    )
                        .into_response();
                }
                Some(r) => r,
            }
        }
        None => {
            // Default: most recent can_rollback=true, is_active=false version.
            match sqlx::query_as::<_, AgentVersionRow>(
                "SELECT version, image_tag, can_rollback \
                 FROM agent_versions \
                 WHERE agent_id = $1 AND can_rollback = true AND is_active = false \
                 ORDER BY created_at DESC LIMIT 1",
            )
            .bind(agent_id)
            .fetch_optional(&state.db)
            .await
            {
                Ok(Some(r)) => r,
                Ok(None) => {
                    return (
                        StatusCode::CONFLICT,
                        "no eligible rollback version — agent has only one version",
                    )
                        .into_response();
                }
                Err(e) => {
                    tracing::error!(%e, %agent_id, "rollback_agent: find rollback version");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
    };

    // Create a synthetic build record (no Docker build) so SSE polling works.
    let rollback_build_id = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference, triggered_by) \
         VALUES ($1, $2, $3, $4) RETURNING id",
    )
    .bind(agent_id)
    .bind(&target.version)
    .bind(&target.image_tag)
    .bind(caller_id)
    .fetch_one(&state.db)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(%e, %agent_id, "rollback_agent: create rollback record");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let rolled_back_to = target.version.clone();

    let payload = BuildJobPayload::Rollback {
        rollback_build_id,
        agent_id,
        caller_id,
        agent_owner_id,
        agent_name: agent_name.clone(),
        target_version: target.version,
        target_image_tag: target.image_tag,
        reason,
        writable,
        writable_path,
    };
    if let Err(e) =
        sqlx::query("INSERT INTO build_jobs (agent_id, owner_id, payload) VALUES ($1, $2, $3)")
            .bind(agent_id)
            .bind(caller_id)
            .bind(serde_json::to_value(&payload).expect("serialize rollback payload"))
            .execute(&state.db)
            .await
    {
        tracing::error!(%e, %agent_id, "rollback: queue build_jobs db error");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }
    state.wake_build_worker().await;
    crate::acl::audit_change(
        &state,
        &claims,
        crate::resource_audit::ResourceKind::Agent,
        agent_id,
        Some(agent_owner_id),
        "agent.code.rollback",
    )
    .await;

    (
        StatusCode::ACCEPTED,
        Json(RollbackResponse {
            build_id: rollback_build_id,
            agent_id,
            rolled_back_to,
            rolled_back_from: current_version,
            status: "queued",
        }),
    )
        .into_response()
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_agent_rollback(
    state: AppState,
    rollback_build_id: Uuid,
    agent_id: Uuid,
    caller_id: Uuid,
    agent_owner_id: Uuid,
    agent_name: String,
    target: AgentVersionRow,
    reason: Option<String>,
    writable: bool,
    writable_path: Option<String>,
) {
    let db = &state.db;
    // Before anything resets the agent's state mode for the rolled-back image.
    let scaling = state.agent_scaling.begin_deploy(agent_id).await;

    tracing::info!(
        build_id = %rollback_build_id,
        %agent_id,
        %caller_id,
        %agent_owner_id,
        reason = reason.as_deref().unwrap_or("none"),
        "agent rollback initiated"
    );

    set_build_status(db, rollback_build_id, BuildStatus::Building).await;

    let _ = sqlx::query("UPDATE agents SET status = 'deploying', updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .execute(db)
        .await;

    // `agent_versions.image_tag` for OCI-push deploys stores the registry-relative
    // `nasiko/{name}:{tag}` as-is, which pulls from docker.io if applied unqualified
    // — qualify exactly as the ad-hoc deploy and restart paths do (no-op for refs
    // outside the `nasiko/` convention, e.g. upload/reupload's already-qualified tags).
    let image =
        crate::agents::qualify_deploy_image(&state.config.agent_image_registry, &target.image_tag);
    // Read before the deploy env is built: a failed read must not rotate the running
    // agent's credentials or reset its state mode for a deploy that never happens.
    let plan = match scaling.plan().await {
        Ok(plan) => plan,
        Err(e) => {
            fail_rollback(
                db,
                rollback_build_id,
                agent_id,
                &format!("read the deploy plan: {e}"),
            )
            .await;
            return;
        }
    };
    // Built with agent_owner_id (the agent's real owner), NOT caller_id - a superuser/
    // ACL-grantee rolling back someone else's agent must not cause that agent to
    // resolve the caller's secrets/llm_config instead of its own owner's.
    // Nothing below can fail before `scaling.deploy` (spec building and the pull credential
    // attach are infallible; the latter logs its errors), so the durable state mode the build
    // may have reset needs no restoring on an early exit.
    let env = crate::agents::deploy_env::build(
        &state,
        agent_id,
        agent_owner_id,
        Default::default(),
        crate::agents::deploy_env::StateModeOnDeploy::Reset,
    )
    .await;
    // UUID-keyed (see build_agent_spec) so rollback re-targets the live workload.
    let mut spec = crate::agents::build_agent_spec(
        agent_id,
        &agent_name,
        image.clone(),
        vec![],
        env,
        &state.config.agent_default_memory,
        plan,
        writable,
        writable_path.clone(),
        agent_owner_id,
    );
    crate::agents::attach_pull_credential(
        &state.db,
        &state.config.agent_runtime,
        &state.config.agent_image_registry,
        &mut spec,
        agent_id,
    )
    .await;
    // Capture the resolved ports so they can be persisted below (RUN-3b).
    let spec_ports: Vec<i32> = spec.ports.iter().map(|&p| p as i32).collect();

    match scaling.deploy(&spec).await {
        Ok(deploy_status) => {
            activate_rollback_target(db, agent_id, &target.version).await;

            let agent_url = crate::agents::resolve_agent_url(
                &state.runtime,
                &deploy_status,
                &nasiko_runtime::ContainerId::from_uuid(agent_id),
            )
            .await;
            let _ = sqlx::query(
                "UPDATE agents SET status = 'running', url = $2, version = $3, image = $4, updated_at = now() \
                 WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&agent_url)
            .bind(&target.version)
            .bind(&image)
            .execute(db)
            .await;
            // Refresh card-derived fields (skills, description, transport_path)
            // for the rolled-back version.
            tokio::spawn(super::utils::fetch_agent_card_with_retry(
                state.db.clone(),
                state.http_client.clone(),
                state.runtime.clone(),
                state.llm_backend.clone(),
                agent_id,
                agent_url.clone(),
            ));

            // Persist identity + image + ports for guardian/restart (RUN-3/RUN-3b), as on update.
            // owner_id here must be the agent's real owner (agent_owner_id), not
            // caller_id — see the identical note on the update path above.
            let _ = sqlx::query(
                "INSERT INTO agent_deployments (agent_id, build_id, status, owner_id, k8s_deployment_name, spec_image, spec_ports) \
                 VALUES ($1, $2, 'running', $3, $4, $5, $6)",
            )
            .bind(agent_id)
            .bind(rollback_build_id)
            .bind(agent_owner_id)
            .bind(agent_id.to_string())
            .bind(&image)
            .bind(&spec_ports)
            .execute(db)
            .await;

            set_build_status(db, rollback_build_id, BuildStatus::Success).await;
            tracing::info!(build_id = %rollback_build_id, %agent_id, version = %target.version, "agent rollback succeeded");
        }
        Err(e) => fail_rollback(db, rollback_build_id, agent_id, &e.to_string()).await,
    }
}

/// Deactivates the current version and activates the rollback target.
async fn activate_rollback_target(db: &sqlx::PgPool, agent_id: Uuid, version: &str) {
    let _ = sqlx::query(
        "UPDATE agent_versions SET is_active = false, status = 'archived' \
         WHERE agent_id = $1 AND is_active = true",
    )
    .bind(agent_id)
    .execute(db)
    .await;

    let _ = sqlx::query(
        "UPDATE agent_versions SET is_active = true, status = 'active' \
         WHERE agent_id = $1 AND version = $2",
    )
    .bind(agent_id)
    .bind(version)
    .execute(db)
    .await;
}

/// Marks a rollback that could not deploy, and its agent, failed.
async fn fail_rollback(db: &sqlx::PgPool, rollback_build_id: Uuid, agent_id: Uuid, error: &str) {
    let _ = sqlx::query("UPDATE agents SET status = 'failed', updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .execute(db)
        .await;

    set_build_status(db, rollback_build_id, BuildStatus::Failed).await;
    tracing::error!(build_id = %rollback_build_id, %agent_id, error, "agent rollback failed");
}
