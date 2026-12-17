use axum::{
    Json, Router,
    extract::{Multipart, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Claims;
use crate::build::{download_repo_tarball, extract_tar_gzip, is_valid_repo_name};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/upload", post(import_upload))
        .route("/github", post(import_github))
        .route("/registry", post(import_registry))
}

// ─── Response ───────────────────────────────────────────────────────────────

#[derive(Serialize, ToSchema)]
pub(crate) struct ImportResult {
    pub(crate) agent_id: Uuid,
    pub(crate) build_id: Option<Uuid>,
    pub(crate) container_name: Option<String>,
    pub(crate) status: String,
}

/// Multipart form for `POST /api/import/upload` — a single `package` file
/// field holding a zip/tar.gz with `AgentCard.json` + `Dockerfile` at its root.
#[derive(ToSchema)]
#[allow(dead_code)]
pub(crate) struct ImportUploadForm {
    #[schema(value_type = String, format = Binary)]
    package: Vec<u8>,
}

// ─── Shared Pipeline ────────────────────────────────────────────────────────

pub(crate) struct AgentMetadata {
    name: String,
    display_name: Option<String>,
    description: Option<String>,
    version: String,
    skills: serde_json::Value,
    capabilities: serde_json::Value,
    /// Flattened `skills[].tags`, deduplicated. Feeds `agents.tags`, which the
    /// generated `search_vector` column indexes — an agent with no tags is
    /// findable by name and description only.
    tags: Vec<String>,
    /// `writable` / `writablePath` from the card: deploy the agent with a
    /// persistent, private `/workspace` volume (the `--writable` flag's effect),
    /// which some agents (e.g. an opencode harness whose `$HOME` is `/workspace`)
    /// need to start at all under the read-only root filesystem. Absent = false =
    /// read-only, so a card that doesn't ask for it deploys exactly as before.
    writable: bool,
    /// Container mount target for that volume; `None` = the default `/workspace`.
    writable_path: Option<String>,
}

pub(crate) fn read_agent_card(dir: &std::path::Path) -> Result<AgentMetadata, String> {
    let card_path = dir.join("AgentCard.json");
    let content = std::fs::read_to_string(&card_path)
        .map_err(|e| format!("cannot read AgentCard.json: {e}"))?;
    let card: serde_json::Value =
        serde_json::from_str(&content).map_err(|e| format!("invalid AgentCard.json: {e}"))?;
    Ok(agent_metadata_from_card(&card))
}

/// Map a parsed AgentCard onto the catalog columns. Shared by the source
/// import, which reads the card off disk, and the image import, which reads it
/// out of the pushed manifest — so an agent describes itself identically in the
/// catalog however it was published.
pub(crate) fn agent_metadata_from_card(card: &serde_json::Value) -> AgentMetadata {
    // Optional deploy hint: a card that needs a persistent writable workspace sets
    // `writable` (and optionally `writablePath`). Accept the snake-case spelling too, so
    // a hand-written card isn't silently ignored. Absent = read-only (unchanged behavior).
    let writable_path = card
        .get("writablePath")
        .or_else(|| card.get("writable_path"))
        .and_then(|v| v.as_str())
        .map(String::from);
    // A path implies writable, matching the CLI's `--writable-path` (agents/deploy.rs).
    let writable = card
        .get("writable")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || writable_path.is_some();
    AgentMetadata {
        // Slugified, because this feeds `build_image_tag` and an OCI repository
        // name may not contain spaces or uppercase. A card naming itself
        // "Infrastructure Manager" otherwise produced the tag
        // `nasiko/Infrastructure Manager:1.0.0`, which docker rejects — the
        // import 500'd after the agent row had already committed. Matches the
        // slug rule registry publishers apply, so a round-trip through the
        // registry keeps one stable name.
        name: crate::agents::image_name_slug(
            card.get("name").and_then(|v| v.as_str()).unwrap_or("agent"),
        ),
        // (`build_image_tag` slugifies the image reference's own name segment
        // too; the catalog row is slugified here so the stored name and the
        // image it resolves to never drift apart.)
        // The human-readable original is preserved here for the UI.
        display_name: card.get("name").and_then(|v| v.as_str()).map(String::from),
        description: card
            .get("description")
            .and_then(|v| v.as_str())
            .map(String::from),
        // Normalize a single leading "v" so "v2.0.0" and "2.0.0" compare equal,
        // matching Python's store-time strip (registry_repository.py) and its
        // version-equality/rollback checks (agent_update_service.py).
        version: {
            let raw = card
                .get("version")
                .and_then(|v| v.as_str())
                .unwrap_or("1.0.0");
            raw.strip_prefix('v').unwrap_or(raw).to_string()
        },
        skills: card.get("skills").cloned().unwrap_or(serde_json::json!([])),
        capabilities: card
            .get("capabilities")
            .cloned()
            .unwrap_or(serde_json::json!({
                "streaming": false,
                "pushNotifications": false,
                "stateTransitionHistory": false,
            })),
        // Same derivation registry publishers use for `org.nasiko.tags`, so a
        // round trip through the registry keeps one set of tags.
        tags: {
            let mut seen: Vec<String> = Vec::new();
            for tag in card
                .get("skills")
                .and_then(|s| s.as_array())
                .into_iter()
                .flatten()
                .filter_map(|s| s.get("tags").and_then(|t| t.as_array()))
                .flatten()
                .filter_map(|t| t.as_str())
            {
                if !seen.iter().any(|existing| existing == tag) {
                    seen.push(tag.to_string());
                }
            }
            seen
        },
        writable,
        writable_path,
    }
}

/// Manifest annotation an agent's AgentCard travels in. A registry that doesn't
/// know the convention stores and serves it untouched, so this stays a plain
/// OCI pull.
const AGENT_CARD_ANNOTATION: &str = "org.nasiko.agent_card";

/// Media types the manifest fetch accepts. The index types come first so a
/// multi-platform tag resolves to its *index* rather than one platform's
/// manifest: the index is where a publisher puts the `org.nasiko.*` annotations,
/// because child manifests are referenced by digest and cannot be rewritten.
pub(crate) const MANIFEST_ACCEPT: &str = "application/vnd.oci.image.index.v1+json, \
     application/vnd.docker.distribution.manifest.list.v2+json, \
     application/vnd.oci.image.manifest.v1+json, \
     application/vnd.docker.distribution.manifest.v2+json";

/// Read the AgentCard a publisher embedded in an image's manifest annotations.
///
/// Reads the manifest the import already fetched — no second request, and no
/// second HTTP client to keep SSRF-hardened. Uses only what the OCI
/// Distribution spec guarantees, so an image published to any registry carries
/// its card, not just one published to ours.
///
/// `None` whenever the card is absent or unusable: an image is perfectly
/// deployable without one, so this never fails an import.
fn agent_card_from_manifest(manifest: &serde_json::Value) -> Option<serde_json::Value> {
    let raw = manifest
        .pointer("/annotations")?
        .get(AGENT_CARD_ANNOTATION)?
        .as_str()?;
    match serde_json::from_str::<serde_json::Value>(raw) {
        Ok(card) if card.is_object() => Some(card),
        _ => {
            tracing::warn!("import: agent card annotation is not a JSON object — ignoring");
            None
        }
    }
}

/// Run a blocking archive/filesystem closure on Tokio's blocking pool so a large
/// zip/tar never stalls an async worker thread. The `JoinError` is flattened into
/// the `String` error channel the import handlers already use.
async fn run_blocking<T, F>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).await.map_err(|e| {
        tracing::error!(%e, "run_blocking: background task join failed");
        "background task failed".to_string()
    })?
}

/// Run an import on its own task and wait for it. An import builds and deploys
/// inside its request, for minutes, and a client that leaves part way (a closed
/// tab, a reload) drops the request: on the request's own task the import would
/// stop wherever it was, its agent left `deploying` for good. Here only the wait
/// is dropped, and the import still ends `running` or `failed`.
async fn detached(work: impl Future<Output = Response> + Send + 'static) -> Response {
    tokio::spawn(work).await.unwrap_or_else(|e| {
        tracing::error!(%e, "import: task failed");
        (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
    })
}

/// The response body for an install whose image build failed: a plain-language reason the
/// UI shows directly, plus the `build_id` so it can fetch the full log from
/// `GET /api/builds/{id}/logs`. JSON (parsed by the client's error handler) rather than the
/// bare `"internal error"` this path used to return, which told the user nothing.
fn build_failed_body(build_id: Uuid) -> String {
    serde_json::json!({
        "error": "The agent's image failed to build. See the build logs for details.",
        "build_id": build_id,
    })
    .to_string()
}

/// An import that stopped after registering its agent `deploying` leaves it `failed`.
async fn mark_agent_failed(db: &sqlx::PgPool, agent_id: Uuid) {
    let _ = sqlx::query("UPDATE agents SET status = 'failed', updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .execute(db)
        .await;
}

/// Find the caller's own agent by name, if any.
///
/// Scoped to `owner_id` — agent names are only unique **per owner**, per migration
/// 015's partial unique index `(owner_id, name) WHERE deleted_at IS NULL`. Without
/// this scope, importing a name another owner already uses would match THEIR row,
/// and the caller's subsequent `UPDATE` would silently rewrite that owner's agent's
/// version/image, redeploying it under the importer's build (cross-owner takeover).
async fn find_owned_agent<'e, E>(
    executor: E,
    name: &str,
    owner_id: Uuid,
) -> Result<Option<Uuid>, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT id FROM agents WHERE name = $1 AND owner_id = $2 AND deleted_at IS NULL",
    )
    .bind(name)
    .bind(owner_id)
    .fetch_optional(executor)
    .await
}

pub(crate) async fn build_and_deploy(
    source_dir: &std::path::Path,
    meta: &AgentMetadata,
    owner_id: Uuid,
    way_in: crate::agents::xray::WayIn,
    state: &AppState,
) -> Result<ImportResult, (StatusCode, String)> {
    let image_tag = crate::agents::build_image_tag(
        &state.config.agent_image_registry,
        owner_id,
        &meta.name,
        &meta.version,
    );

    // Validate image namespace
    crate::agents::validate_image_ref(
        &state.db,
        &state.config.agent_image_registry,
        &state.config.agent_image_registry_aliases,
        &image_tag,
        owner_id,
        false, // Import is deployer-gated, but still validate non-superusers
    )
    .await?;

    // Verify Dockerfile exists
    if !source_dir.join("Dockerfile").exists() {
        return Err((
            StatusCode::BAD_REQUEST,
            "no Dockerfile found in source".into(),
        ));
    }

    // Register agent in catalog and sync skills projection atomically.
    let mut tx = state.db.begin().await.map_err(|e| {
        tracing::error!(%e, agent_name = %meta.name, %owner_id, "build_and_deploy: begin tx");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_string(),
        )
    })?;
    // Run the existence check and the update on the SAME transaction as the
    // INSERT/skills/build-record writes — otherwise a later commit failure leaves
    // the agent pointing at a rolled-back build (CAT-1), and two concurrent
    // same-name imports both read None and race.
    let existing_id = find_owned_agent(&mut *tx, &meta.name, owner_id).await
        .map_err(|e| {
            tracing::error!(%e, agent_name = %meta.name, %owner_id, "build_and_deploy: lookup agent");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string())
        })?;

    // `deploying` until it runs or fails, as every other deploy path writes it
    // (agents/upload.rs): left at the column's `registered` default, the agent
    // read as never deployed for the whole build.
    let agent_id: Uuid = if let Some(id) = existing_id {
        sqlx::query("UPDATE agents SET version = $1, image = $2, status = 'deploying', updated_at = now() WHERE id = $3 AND owner_id = $4")
            .bind(&meta.version)
            .bind(&image_tag)
            .bind(id)
            .bind(owner_id)
            .execute(&mut *tx)
            .await
            .map_err(|e| {
                tracing::error!(%e, agent_id = %id, "build_and_deploy: update agent");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string())
            })?;
        id
    } else {
        state
            .agent_admission
            .admit(&mut tx, owner_id, &meta.name)
            .await
            .map_err(|(status, body)| (status, body.0.to_string()))?;
        sqlx::query_scalar(
            r#"INSERT INTO agents (name, display_name, description, owner_id, version, image, skills, capabilities, tags, status)
               VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'deploying')
               RETURNING id"#,
        )
        .bind(&meta.name)
        .bind(&meta.display_name)
        .bind(&meta.description)
        .bind(owner_id)
        .bind(&meta.version)
        .bind(&image_tag)
        .bind(&meta.skills)
        .bind(&meta.capabilities)
        .bind(&meta.tags)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| {
            tracing::error!(%e, agent_name = %meta.name, %owner_id, "build_and_deploy: register agent");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error".to_string())
        })?
        .ok_or_else(|| (StatusCode::CONFLICT, "agent name already in use by another owner".into()))?
    };

    let skills: Vec<crate::catalog::models::Skill> = serde_json::from_value(meta.skills.clone())
        .map_err(|_| {
            (
                StatusCode::BAD_REQUEST,
                "skills must be an array of skill objects".into(),
            )
        })?;
    crate::catalog::skills::sync_agent_skills(&mut tx, agent_id, &skills)
        .await
        .map_err(|e| {
            tracing::error!(%e, %agent_id, "build_and_deploy: sync skills");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string(),
            )
        })?;

    // Create the build record inside the same transaction so the agent row
    // and its first build record are always committed together.
    let build_id: Uuid = sqlx::query_scalar(
        r#"INSERT INTO agent_builds (agent_id, version_tag, image_reference, status)
           VALUES ($1, $2, $3, 'building')
           RETURNING id"#,
    )
    .bind(agent_id)
    .bind(&meta.version)
    .bind(&image_tag)
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| {
        tracing::error!(%e, %agent_id, "build_and_deploy: create build record");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_string(),
        )
    })?;

    // Reject a version already recorded in this agent's history instead of
    // silently redeploying it — the same guard `agents/upload.rs` and
    // `agents/update.rs` apply. This is only a fail-fast check, not the
    // activation itself: recording the version as active happens further
    // down, only after the build and deploy below actually succeed. Doing
    // it here and committing would let a build/deploy failure leave a
    // version marked "active" in history despite never actually running.
    if crate::agents::versions::parse_plain_version(&meta.version).is_none() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!(
                "version {} must be in x.y.z format (e.g. 1.2.3)",
                meta.version
            ),
        ));
    }
    let version_already_used =
        crate::agents::versions::version_exists(&mut *tx, agent_id, &meta.version)
            .await
            .map_err(|e| {
                tracing::error!(%e, %agent_id, "build_and_deploy: check version history");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error".to_string(),
                )
            })?;
    if version_already_used {
        return Err((
            StatusCode::CONFLICT,
            format!(
                "version {} already exists in this agent's history — choose a new version",
                meta.version
            ),
        ));
    }

    tx.commit().await.map_err(|e| {
        tracing::error!(%e, %agent_id, %build_id, "build_and_deploy: commit tx");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error".to_string(),
        )
    })?;

    // Before the image build, so the build has its report. The catalog carries no env or ports of
    // its own: the deploy below uses the platform's.
    let doctor = crate::agents::xray::check_source(
        state,
        crate::agents::xray::SourceCheck {
            agent_id,
            build_id,
            actor_id: Some(owner_id),
            way_in,
            source_dir,
            caller_env_names: Vec::new(),
            ports: Vec::new(),
        },
    )
    .await;

    // Build image, with Doctor working on the folder meanwhile: the build never waits for it.
    // TODO: migrate to new runtime API — build() now takes tar bytes, not a directory path.
    // For now, read the directory into a tar archive in-memory.
    let source_dir_owned = source_dir.to_path_buf();
    let built = doctor
        .alongside(async {
            match run_blocking(move || crate::build::tar_directory(&source_dir_owned)).await {
                Ok(tar_bytes) => state
                    .runtime
                    .build(&tar_bytes, &image_tag)
                    .await
                    .map_err(|e| e.to_string()),
                Err(e) => Err(e),
            }
        })
        .await;
    match built {
        Err(log) => {
            // The build log (Docker's step output / the BuildKit runner's log, or the
            // single failing line) is the only record of *why* an install failed — persist
            // it on the build row and hand it back so the user sees it instead of a bare
            // 500. Without this the real reason reached nobody but the server log.
            tracing::error!(%log, %agent_id, %build_id, "build_and_deploy: build failed");
            let _ = sqlx::query(
                "UPDATE agent_builds SET status = 'failed', updated_at = now() WHERE id = $1",
            )
            .bind(build_id)
            .execute(&state.db)
            .await;
            crate::agents::utils::store_build_logs(
                &state.db,
                state.oci_storage.as_ref(),
                build_id,
                &log,
            )
            .await;
            mark_agent_failed(&state.db, agent_id).await;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                build_failed_body(build_id),
            ));
        }
        Ok(report) => {
            // Keep the successful build's output too, so the Builds view can show what ran.
            let _ = sqlx::query(
                "UPDATE agent_builds SET status = 'success', updated_at = now() WHERE id = $1",
            )
            .bind(build_id)
            .execute(&state.db)
            .await;
            crate::agents::utils::store_build_logs(
                &state.db,
                state.oci_storage.as_ref(),
                build_id,
                &report.logs,
            )
            .await;
        }
    }

    let scaling = state.agent_scaling.begin_deploy(agent_id).await;
    let plan = match scaling.plan().await {
        Ok(plan) => plan,
        Err(e) => {
            tracing::error!(%e, %agent_id, "build_and_deploy: read the deploy plan");
            mark_agent_failed(&state.db, agent_id).await;
            return Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string(),
            ));
        }
    };
    // Deploy container — UUID-keyed (see build_agent_spec) so import re-targets the
    // existing workload on re-import and can't collide cross-team on the name.
    // Seed from agent_env (per-agent secrets + platform OPENAI_*/PORT fallback) like
    // every other deploy path (agents/upload.rs, deployments.rs::restart) — this path
    // used to start from an empty map, so imported agents booted with no LLM env at
    // all and failed on their first call with a 401.
    let env_vars = crate::agents::deploy_env::build(
        state,
        agent_id,
        owner_id,
        Default::default(),
        crate::agents::deploy_env::StateModeOnDeploy::Reset,
    )
    .await;
    let mut spec = crate::agents::build_agent_spec(
        agent_id,
        &meta.name,
        image_tag.clone(),
        vec![],
        env_vars,
        &state.config.agent_default_memory,
        plan,
        // Honor the card's writable hint (default read-only): an agent that declares it
        // needs a persistent /workspace (e.g. an opencode harness) installs working from
        // one click, instead of deploying read-only and failing to start.
        meta.writable,
        meta.writable_path.clone(),
        owner_id,
    );
    crate::agents::attach_pull_credential(
        &state.db,
        &state.config.agent_runtime,
        &state.config.agent_image_registry,
        &mut spec,
        agent_id,
    )
    .await;

    let container_name = match scaling.deploy(&spec).await {
        Ok(status) => {
            // Sibling deploy paths (agents/upload.rs, agents/update.rs) all mark
            // the agent `running` with its resolved URL immediately after a
            // successful deploy — this path never did, so the agent stayed
            // `status:"registered"`/`url:null` forever even though its
            // container was genuinely up (CAT-9).
            let agent_url = crate::agents::resolve_agent_url(
                &state.runtime,
                &status,
                &nasiko_runtime::ContainerId::from_uuid(agent_id),
            )
            .await;
            let _ = sqlx::query(
                "UPDATE agents SET status = 'running', url = $2, updated_at = now() WHERE id = $1",
            )
            .bind(agent_id)
            .bind(&agent_url)
            .execute(&state.db)
            .await;
            crate::agents::xray::spawn_live_check(state, agent_id, build_id, agent_url);
            // Only now does the version actually become "active" in history —
            // the build and deploy above both genuinely succeeded.
            crate::agents::versions::record_version_change_with_retry(&state.db, || {
                crate::agents::versions::VersionChange {
                    agent_id,
                    build_id: Some(build_id),
                    version: &meta.version,
                    image_tag: &image_tag,
                    changelog: None,
                }
            })
            .await;
            Some(status.container_id.to_string())
        }
        Err(e) => {
            tracing::warn!(agent_id = %agent_id, %e, "deploy after build failed");
            mark_agent_failed(&state.db, agent_id).await;
            None
        }
    };

    Ok(ImportResult {
        agent_id,
        build_id: Some(build_id),
        container_name,
        status: "success".into(),
    })
}

// ─── POST /import/upload ────────────────────────────────────────────────────

/// Upload a source archive and synchronously build + deploy it as an agent.
///
/// Meant to be quick and direct, not production-grade robust: unlike its
/// sibling `/api/agents/upload` (`oss/server/src/agents/upload.rs`), which is
/// asynchronous, tracked via `upload_status`, and retried on failure through
/// a real job queue, this runs the whole build-and-deploy pipeline
/// synchronously inside the request handler, with no progress tracking and
/// no retry — you get a response once the build either finishes or fails,
/// and that's it.
#[utoipa::path(
    post,
    path = "/api/import/upload",
    tag = "catalog",
    request_body(content = ImportUploadForm, content_type = "multipart/form-data"),
    responses(
        (status = 201, description = "Agent registered, built, and deployed", body = ImportResult),
        (status = 400, description = "Missing package file or invalid archive"),
        (status = 413, description = "Upload exceeds 200 MB limit"),
    ),
)]
pub(crate) async fn import_upload(
    State(state): State<AppState>,
    claims: Claims,
    multipart: Multipart,
) -> Response {
    detached(upload_import(state, claims, multipart)).await
}

async fn upload_import(state: AppState, claims: Claims, mut multipart: Multipart) -> Response {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    const MAX_UPLOAD_BYTES: usize = 200 * 1024 * 1024;
    let mut package_data: Option<Vec<u8>> = None;
    while let Ok(Some(field)) = multipart.next_field().await {
        if field.name() == Some("package") {
            let data = match field.bytes().await {
                Ok(d) if !d.is_empty() => d,
                _ => {
                    continue;
                }
            };
            if data.len() > MAX_UPLOAD_BYTES {
                return (StatusCode::PAYLOAD_TOO_LARGE, "upload exceeds 200 MB limit")
                    .into_response();
            }
            package_data = Some(data.to_vec());
        }
    }

    let data = match package_data {
        Some(d) => d,
        None => {
            return (StatusCode::BAD_REQUEST, "no package file provided").into_response();
        }
    };

    let tmp_dir = std::env::temp_dir().join(format!("nasiko-upload-{}", Uuid::new_v4()));

    // Extract + parse on the blocking pool — a 100 MiB zip must not stall a worker.
    let meta = {
        let tmp = tmp_dir.clone();
        match run_blocking(move || {
            crate::build::routes::extract_zip_to_dir(&data, &tmp)?;
            read_agent_card(&tmp)
        })
        .await
        {
            Ok(m) => m,
            Err(e) => {
                tracing::warn!(%e, %owner_id, "import_upload: invalid package");
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                return (StatusCode::BAD_REQUEST, "invalid package").into_response();
            }
        }
    };

    let result = build_and_deploy(
        &tmp_dir,
        &meta,
        owner_id,
        crate::agents::xray::WayIn::Catalog,
        &state,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    match result {
        Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
        Err((code, msg)) => (code, msg).into_response(),
    }
}

// ─── POST /import/github ────────────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub(crate) struct GithubImportRequest {
    /// `"owner/repo"` — the caller's GitHub connection must already be authorized for it.
    repository: String,
}

/// Clone a GitHub repo (via the caller's stored OAuth token), then build and deploy it.
#[utoipa::path(
    post,
    path = "/api/import/github",
    tag = "catalog",
    request_body = GithubImportRequest,
    responses(
        (status = 201, description = "Agent registered, built, and deployed", body = ImportResult),
        (status = 400, description = "Invalid repository format or archive"),
        (status = 403, description = "GitHub not connected"),
        (status = 502, description = "Failed to download the repository archive"),
    ),
)]
pub(crate) async fn import_github(
    State(state): State<AppState>,
    claims: Claims,
    Json(req): Json<GithubImportRequest>,
) -> Response {
    detached(github_import(state, claims, req)).await
}

async fn github_import(state: AppState, claims: Claims, req: GithubImportRequest) -> Response {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Validate repository name: must be "owner/repo" with safe characters only.
    // Prevents path traversal and ensures git-clone-equivalent safety.
    if !is_valid_repo_name(&req.repository) {
        return (
            StatusCode::BAD_REQUEST,
            "invalid repository format — expected 'owner/repo'",
        )
            .into_response();
    }

    // Load and decrypt the user's stored GitHub access token.
    let access_token = match crate::github::load_github_token(&state.db, owner_id).await {
        Some(t) => t,
        None => {
            return (
                StatusCode::FORBIDDEN,
                "GitHub not connected — visit /agents.html?view=import to connect",
            )
                .into_response();
        }
    };

    let tmp_dir = std::env::temp_dir().join(format!("nasiko-github-{}", Uuid::new_v4()));

    let tarball_bytes = match download_repo_tarball(
        &state.http_client,
        &access_token,
        &req.repository,
    )
    .await
    {
        Ok(b) => b,
        Err(e) => {
            tracing::error!(%e, %owner_id, repository = %req.repository, "import_github: download tarball failed");
            return (
                StatusCode::BAD_GATEWAY,
                "failed to download repository archive",
            )
                .into_response();
        }
    };

    if let Err(e) = tokio::fs::create_dir_all(&tmp_dir).await {
        tracing::warn!(%e, "failed to create extraction directory");
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    {
        let bytes = tarball_bytes;
        let tmp = tmp_dir.clone();
        if let Err(e) = run_blocking(move || extract_tar_gzip(&bytes, &tmp)).await {
            tracing::warn!(%e, %owner_id, "import_github: failed to extract repository archive");
            let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
            return (
                StatusCode::BAD_REQUEST,
                "failed to extract repository archive",
            )
                .into_response();
        }
    }
    let actual_root = (match tokio::fs::read_dir(&tmp_dir).await {
        Ok(mut rd) => rd.next_entry().await.ok().flatten().map(|e| e.path()),
        Err(_) => None,
    })
    .unwrap_or_else(|| tmp_dir.clone());

    let meta = {
        let root = actual_root.clone();
        match run_blocking(move || read_agent_card(&root)).await {
            Ok(m) => m,
            Err(e) => {
                let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                return (StatusCode::BAD_REQUEST, e).into_response();
            }
        }
    };

    let result = build_and_deploy(
        &actual_root,
        &meta,
        owner_id,
        crate::agents::xray::WayIn::Clone,
        &state,
    )
    .await;
    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

    match result {
        Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
        Err((code, msg)) => (code, msg).into_response(),
    }
}

// ─── POST /import/registry ──────────────────────────────────────────────────

#[derive(Deserialize, ToSchema)]
pub(crate) struct RegistryImportRequest {
    /// OCI reference: `"registry.host/owner/name[:tag]"`. The host must be
    /// allowed: a built-in default, the settings-page registry URL, or
    /// `REGISTRY_IMPORT_ALLOWED_HOSTS`.
    reference: String,
    /// A credential for the reference's registry, so a private artifact can be
    /// pulled. Used for this request only — never stored, never logged.
    #[serde(default)]
    credential: Option<RegistryCredential>,
}

/// Username and token for an OCI registry, presented as HTTP Basic the way
/// `docker login` does. Deliberately no `Debug`: this carries a secret, and a
/// derived `Debug` is one `tracing` field away from a log line.
#[derive(Deserialize, ToSchema)]
pub(crate) struct RegistryCredential {
    username: String,
    token: String,
}

impl RegistryCredential {
    fn basic(&self) -> String {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .encode(format!("{}:{}", self.username, self.token))
    }
}

/// The registry's base URL: `https`, except for a registry on this machine,
/// which is reached over plain `http` so a local registry can be imported from
/// during development. Only loopback names qualify — never a LAN address.
fn registry_base_url(host: &str) -> String {
    let name = match host.rsplit_once(':') {
        Some((name, port)) if !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()) => name,
        _ => host,
    };
    if matches!(name, "localhost" | "127.0.0.1" | "[::1]") {
        format!("http://{host}")
    } else {
        format!("https://{host}")
    }
}

/// An OCI manifest's digest: the sha256 of its exact bytes.
fn manifest_digest(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    format!("sha256:{}", hex::encode(Sha256::digest(bytes)))
}

/// The tag the copy gets in this control plane's registry: the imported tag
/// plus the start of the digest.
///
/// That registry names images `nasiko/<name>:<tag>` for every owner, so two
/// owners importing `…/bot:latest` would otherwise overwrite each other's copy
/// and one agent would restart into the other's image. With the digest in the
/// tag, two imports share a tag only when they are the same image.
fn copy_tag(tag: &str, digest: &str) -> String {
    let hex = digest.strip_prefix("sha256:").unwrap_or(digest);
    format!("{tag}-{}", &hex[..12.min(hex.len())])
}

/// A build context whose whole Dockerfile is `FROM <pinned>`: building it
/// pulls that exact image and tags it unchanged — entrypoint, environment and
/// ports all come from the image itself.
fn pinned_image_context(pinned: &str) -> Result<Vec<u8>, String> {
    let dockerfile = format!("FROM {pinned}\n");
    let mut header = tar::Header::new_gnu();
    header.set_size(dockerfile.len() as u64);
    header.set_mode(0o644);
    header.set_cksum();
    let mut archive = tar::Builder::new(Vec::new());
    archive
        .append_data(&mut header, "Dockerfile", dockerfile.as_bytes())
        .map_err(|e| format!("tar append Dockerfile: {e}"))?;
    archive
        .into_inner()
        .map_err(|e| format!("tar finalize: {e}"))
}

/// The response for a failed image copy. A pull the registry refused is the
/// caller's to fix — a wrong reference, a missing token, an image with no
/// build for this cluster's platform — so it says so; anything else is ours.
fn copy_failure(e: &nasiko_runtime::RuntimeError) -> (StatusCode, &'static str) {
    match e {
        nasiko_runtime::RuntimeError::ImageNotFound(_) => (
            StatusCode::BAD_GATEWAY,
            "the image could not be pulled: check the reference, pass a token for a \
             private image, and make sure it is built for this cluster's platform",
        ),
        nasiko_runtime::RuntimeError::Timeout(_) => {
            (StatusCode::GATEWAY_TIMEOUT, "copying the image timed out")
        }
        _ => (
            StatusCode::BAD_GATEWAY,
            "the image could not be copied into this control plane's registry",
        ),
    }
}

const SOURCE_MEDIA_TYPE: &str = "application/vnd.nasiko.agent.v1.tar+gzip";

/// Registry hosts always allowed for import, independent of any env var or the
/// settings-page registry — Nasiko's own registry works out of the box.
const BUILTIN_ALLOWED_REGISTRY_HOSTS: &[&str] = &["registry.nasiko.com"];

/// Extract the bare host from a configured registry URL such as
/// `https://registry.nasiko.com` or `registry.nasiko.com:5000/path`: scheme and
/// path are stripped; any port is left for `validate_registry_host` to normalize.
fn registry_url_host(url: &str) -> Option<String> {
    let s = url.trim();
    let s = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .unwrap_or(s);
    let s = s.split('/').next().unwrap_or(s).trim();
    if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    }
}

/// The effective import allowlist: built-in defaults ∪ `REGISTRY_IMPORT_ALLOWED_HOSTS`
/// ∪ the settings-page registry URL (read live from the DB, so saving it in the UI
/// takes effect immediately with no restart and no env var required).
async fn effective_allowed_hosts(state: &AppState) -> Vec<String> {
    let mut allowed: Vec<String> = BUILTIN_ALLOWED_REGISTRY_HOSTS
        .iter()
        .map(|h| (*h).to_string())
        .collect();
    allowed.extend(state.config.registry_import_allowed_hosts.iter().cloned());

    let configured: Option<String> =
        match sqlx::query_scalar::<_, Option<String>>("SELECT registry_url FROM settings LIMIT 1")
            .fetch_optional(&state.db)
            .await
        {
            Ok(Some(url)) => url,
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(%e, "effective_allowed_hosts: could not read settings.registry_url");
                None
            }
        };
    if let Some(host) = configured.as_deref().and_then(registry_url_host) {
        allowed.push(host);
    }
    allowed
}

/// Split an OCI reference into `(repo_with_host, tag)`, defaulting the tag to
/// `latest`.
///
/// The tag separator is the `:` *after* the last `/`. A naive
/// `rsplit_once(':')` mis-parses a ported registry host with no tag —
/// `localhost:5000/nasiko/a` becomes repo `localhost` + tag `5000/nasiko/a`,
/// which then fails host validation for the wrong reason.
fn split_reference_tag(reference: &str) -> (String, String) {
    let last_slash = reference.rfind('/').map_or(0, |i| i + 1);
    match reference[last_slash..].find(':') {
        Some(rel) => {
            let at = last_slash + rel;
            (reference[..at].to_string(), reference[at + 1..].to_string())
        }
        None => (reference.to_string(), "latest".to_string()),
    }
}

fn validate_registry_host(host: &str, allowed: &[String]) -> Result<(), (StatusCode, String)> {
    if allowed.is_empty() {
        return Err((
            StatusCode::FORBIDDEN,
            "registry import is disabled — set REGISTRY_IMPORT_ALLOWED_HOSTS to enable it"
                .to_string(),
        ));
    }
    // Strip port before comparing (ghcr.io:443 → ghcr.io)
    let host_no_port = host.split(':').next().unwrap_or(host);
    if !allowed
        .iter()
        .any(|h| h.split(':').next().unwrap_or(h) == host_no_port)
    {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("registry host '{host_no_port}' is not in the allowed list"),
        ));
    }
    Ok(())
}

/// Import an agent from an OCI registry: a source-tarball layer is built and
/// deployed like `/import/upload`; a plain container image is copied, pinned to
/// its digest, into this control plane's registry and deployed from there.
#[utoipa::path(
    post,
    path = "/api/import/registry",
    tag = "catalog",
    request_body = RegistryImportRequest,
    responses(
        (status = 201, description = "Agent registered and deployed", body = ImportResult),
        (status = 400, description = "Invalid reference or oversized blob"),
        (status = 403, description = "Registry import disabled or host not allowed"),
        (status = 422, description = "Registry host not in the allowed list"),
        (status = 502, description = "Registry unreachable or returned an error"),
        (status = 504, description = "Copying the image timed out"),
    ),
)]
pub(crate) async fn import_registry(
    State(state): State<AppState>,
    claims: Claims,
    Json(req): Json<RegistryImportRequest>,
) -> Response {
    detached(registry_import(state, claims, req)).await
}

/// `/import/registry` for in-process callers (the control-plane MCP tools):
/// same host vetting, build and deploy, run detached like the route.
pub(crate) async fn import_registry_reference(
    state: AppState,
    claims: Claims,
    reference: String,
) -> Response {
    detached(registry_import(
        state,
        claims,
        RegistryImportRequest {
            reference,
            credential: None,
        },
    ))
    .await
}

async fn registry_import(state: AppState, claims: Claims, req: RegistryImportRequest) -> Response {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Parse OCI reference: "registry.host/owner/name:tag"
    let (repo_with_host, tag) = split_reference_tag(&req.reference);

    // Split host from repo path: "registry.nasiko.com/nasiko/agent" → ("registry.nasiko.com", "nasiko/agent")
    let (host, repo) = match repo_with_host.split_once('/') {
        Some((h, r)) => (h, r.to_string()),
        None => {
            return (
                StatusCode::BAD_REQUEST,
                "invalid reference: expected registry.host/owner/name[:tag]".to_string(),
            )
                .into_response();
        }
    };

    let allowed_hosts = effective_allowed_hosts(&state).await;
    if let Err((code, msg)) = validate_registry_host(host, &allowed_hosts) {
        return (code, msg).into_response();
    }

    let registry_url = registry_base_url(host);

    // Use a no-redirect client for registry fetches: `validate_registry_host`
    // only vets the initial host, so following a 3xx to an internal address would
    // reopen SSRF. With redirects disabled a 3xx fails the `is_success()` guards
    // below and is reported as an error rather than silently followed.
    let registry_client = match reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(60))
        .build()
    {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(%e, "import_registry: failed to build http client");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // Every registry request carries the caller's credential when they sent
    // one; without it only public artifacts are reachable.
    let authorization = req
        .credential
        .as_ref()
        .map(|c| format!("Basic {}", c.basic()));
    let authorized = |builder: reqwest::RequestBuilder| match &authorization {
        Some(value) => builder.header(reqwest::header::AUTHORIZATION, value),
        None => builder,
    };

    // Fetch manifest from artifact registry
    let manifest_url = format!("{}/v2/{}/manifests/{}", registry_url, repo, tag);
    let manifest_res = authorized(registry_client.get(&manifest_url))
        .header("Accept", MANIFEST_ACCEPT)
        .send()
        .await;

    let manifest_res = match manifest_res {
        Ok(r) if r.status().is_success() => r,
        Ok(r) => {
            let status = r.status();
            let body = r.text().await.unwrap_or_default();
            return (
                StatusCode::BAD_REQUEST,
                format!("registry returned {status}: {body}"),
            )
                .into_response();
        }
        Err(e) => {
            tracing::error!(%e, %registry_url, "import_registry: cannot reach registry");
            return (StatusCode::BAD_GATEWAY, "cannot reach registry").into_response();
        }
    };

    // The digest the registry claims, checked below against the bytes
    // themselves: an image import deploys exactly this digest.
    let claimed_digest = manifest_res
        .headers()
        .get("docker-content-digest")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let manifest_bytes = match manifest_res.bytes().await {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(%e, %registry_url, "import_registry: manifest read failed");
            return (
                StatusCode::BAD_GATEWAY,
                "failed to read the registry manifest",
            )
                .into_response();
        }
    };
    let manifest: serde_json::Value = match serde_json::from_slice(&manifest_bytes) {
        Ok(m) => m,
        Err(e) => {
            tracing::warn!(%e, %registry_url, "import_registry: invalid manifest response");
            return (
                StatusCode::BAD_GATEWAY,
                "registry returned an invalid manifest",
            )
                .into_response();
        }
    };

    // Check if this is a source artifact or a container image
    let layers = manifest.get("layers").and_then(|l| l.as_array());
    let is_source = layers
        .and_then(|l| l.first())
        .and_then(|layer| layer.get("mediaType"))
        .and_then(|mt| mt.as_str())
        .map(|mt| mt == SOURCE_MEDIA_TYPE)
        .unwrap_or(false);

    if is_source {
        // Source artifact: download, extract, build, deploy
        let blob_digest = match layers
            .and_then(|l| l.first())
            .and_then(|layer| layer.get("digest"))
            .and_then(|d| d.as_str())
        {
            Some(d) => d.to_string(),
            None => {
                return (
                    StatusCode::BAD_GATEWAY,
                    "manifest has no layer digest".to_string(),
                )
                    .into_response();
            }
        };

        let blob_url = format!("{}/v2/{}/blobs/{}", registry_url, repo, blob_digest);
        let blob_res = match authorized(registry_client.get(&blob_url)).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("blob fetch failed: {}", r.status()),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::error!(%e, %blob_url, "import_registry: blob fetch error");
                return (StatusCode::BAD_GATEWAY, "failed to fetch registry blob").into_response();
            }
        };

        let blob_data = {
            use bytes::BufMut;
            use futures::StreamExt;
            const MAX_BLOB_BYTES: usize = 100 * 1024 * 1024;
            let mut buf = bytes::BytesMut::with_capacity(64 * 1024);
            let mut stream = blob_res.bytes_stream();
            loop {
                match stream.next().await {
                    None => {
                        break;
                    }
                    Some(Err(e)) => {
                        tracing::error!(%e, %blob_url, "import_registry: blob read error");
                        return (StatusCode::BAD_GATEWAY, "failed to read registry blob")
                            .into_response();
                    }
                    Some(Ok(chunk)) => {
                        if buf.len() + chunk.len() > MAX_BLOB_BYTES {
                            return (
                                StatusCode::BAD_REQUEST,
                                "registry blob exceeds 100 MB limit",
                            )
                                .into_response();
                        }
                        buf.put(chunk);
                    }
                }
            }
            buf.freeze()
        };

        // Decompress gzip + extract tar + parse on the blocking pool.
        let tmp_dir = std::env::temp_dir().join(format!("nasiko-registry-{}", Uuid::new_v4()));
        let meta = {
            let bytes = blob_data;
            let tmp = tmp_dir.clone();
            match run_blocking(move || {
                extract_tar_gzip(&bytes, &tmp)?;
                read_agent_card(&tmp)
            })
            .await
            {
                Ok(m) => m,
                Err(e) => {
                    tracing::warn!(%e, %owner_id, "import_registry: extract source failed");
                    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
                    return (StatusCode::BAD_REQUEST, "invalid source artifact").into_response();
                }
            }
        };

        let result = build_and_deploy(
            &tmp_dir,
            &meta,
            owner_id,
            crate::agents::xray::WayIn::Registry,
            &state,
        )
        .await;
        let _ = tokio::fs::remove_dir_all(&tmp_dir).await;

        match result {
            Ok(r) => (StatusCode::CREATED, Json(r)).into_response(),
            Err((code, msg)) => (code, msg).into_response(),
        }
    } else {
        // Container image: copied into this control plane's own registry by the
        // same runtime build every source upload goes through, then deployed
        // from there. The server runs no `docker` of its own (the EE image is
        // FROM scratch), and a node can pull the copy with the credential the
        // control plane already hands every agent — which it could not do for
        // the caller's registry, whose token is never stored.
        let digest = manifest_digest(&manifest_bytes);
        if let Some(claimed) = &claimed_digest
            && claimed != &digest
        {
            tracing::warn!(%claimed, %digest, %repo, "import_registry: manifest digest mismatch");
            return (
                StatusCode::BAD_GATEWAY,
                "registry returned a manifest that does not match its digest",
            )
                .into_response();
        }
        let pinned = format!("{host}/{repo}@{digest}");

        // Derive agent name from repo
        let agent_name = repo.rsplit('/').next().unwrap_or("agent").to_string();
        let image_with_tag = crate::agents::build_image_tag(
            &state.config.agent_image_registry,
            owner_id,
            &agent_name,
            &copy_tag(&tag, &digest),
        );

        let context = match pinned_image_context(&pinned) {
            Ok(c) => c,
            Err(e) => {
                tracing::error!(%e, "import_registry: build context");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };
        // The caller's token serves this one build's pull and is dropped.
        let pull_auth: Vec<nasiko_runtime::RegistryAuth> = req
            .credential
            .as_ref()
            .map(|c| nasiko_runtime::RegistryAuth {
                host: host.to_string(),
                username: c.username.clone(),
                password: c.token.clone(),
            })
            .into_iter()
            .collect();
        let copied = match state
            .runtime
            .build_with_pull_auth(&context, &image_with_tag, &pull_auth)
            .await
        {
            Ok(report) => report,
            Err(e) => {
                tracing::error!(%e, %pinned, %image_with_tag, "import_registry: image copy failed");
                return copy_failure(&e).into_response();
            }
        };

        // Describe the agent from the card the publisher embedded in the
        // manifest. Without this an image import registered a bare name and
        // version — no description, no skills — and skills are what the routing
        // engine shortlists on, so an image-imported agent was effectively
        // invisible to routing next to a source-imported one.
        //
        // Name and version deliberately keep coming from the image reference,
        // not the card: the reference is what the caller asked to deploy, and
        // taking the name from the card here would resurrect the split where
        // one agent lands under two names depending on how it was published.
        let described = agent_card_from_manifest(&manifest)
            .as_ref()
            .map(agent_metadata_from_card);
        let (display_name, description, skills, capabilities, tags) = match &described {
            Some(m) => (
                m.display_name.clone(),
                m.description.clone(),
                Some(&m.skills),
                Some(&m.capabilities),
                Some(&m.tags),
            ),
            None => (None, None, None, None, None),
        };

        // Register agent in catalog — only update if this caller owns the existing entry.
        let mut tx = match state.db.begin().await {
            Ok(tx) => tx,
            Err(e) => {
                tracing::error!(%e, %agent_name, %owner_id, "import_registry: begin tx");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };
        if let Err(refusal) = state
            .agent_admission
            .admit(&mut tx, owner_id, &agent_name)
            .await
        {
            return refusal.into_response();
        }
        let agent_id: Uuid = match sqlx::query_scalar(
            // Conflict target is the (owner_id, name) partial unique index
            // (migration 015); the owner is part of the key, so a conflict
            // only ever updates the same owner's row (no cross-owner takeover).
            // COALESCE, not EXCLUDED, for the card-derived columns: an import
            // with no card must leave whatever a previous one established
            // rather than blanking it.
            //
            // `skills`/`capabilities` are NOT NULL, so the insert side spells
            // out the same fallbacks the column defaults use — `DEFAULT` is not
            // an expression and cannot appear inside COALESCE.
            //
            // `deploying` until the pull and deploy settle, as `build_and_deploy` writes it.
            r#"INSERT INTO agents (name, display_name, owner_id, version, image,
                                   description, skills, capabilities, tags, status)
               VALUES ($1, COALESCE($5, $1), $2, $3, $4, $6,
                       COALESCE($7, '[]'::jsonb),
                       COALESCE($8, '{"streaming": false, "chat_agent": false,
                                      "pushNotifications": false,
                                      "stateTransitionHistory": false}'::jsonb),
                       COALESCE($9, '{}'::text[]), 'deploying')
               ON CONFLICT (owner_id, name) WHERE deleted_at IS NULL DO UPDATE
                 SET version = EXCLUDED.version,
                     image = EXCLUDED.image,
                     status = 'deploying',
                     display_name = COALESCE($5, agents.display_name),
                     description = COALESCE($6, agents.description),
                     skills = COALESCE($7, agents.skills),
                     capabilities = COALESCE($8, agents.capabilities),
                     tags = COALESCE($9, agents.tags),
                     updated_at = now()
                 WHERE agents.workload_kind <> 'harness'
               RETURNING id"#,
        )
        .bind(&agent_name)
        .bind(owner_id)
        // Store the logical version with a single leading "v" stripped
        // (parity with read_agent_card / Python), while the image ref
        // below keeps the original OCI tag for pulls.
        .bind(tag.strip_prefix('v').unwrap_or(&tag))
        .bind(&image_with_tag)
        .bind(&display_name)
        .bind(&description)
        .bind(skills)
        .bind(capabilities)
        .bind(tags)
        .fetch_optional(&mut *tx)
        .await
        {
            Ok(Some(id)) => id,
            Ok(None) => {
                return (
                    StatusCode::CONFLICT,
                    "agent name already in use by another owner, or by a harness agent",
                )
                    .into_response();
            }
            Err(e) => {
                tracing::error!(%e, %agent_name, %owner_id, "import_registry: register agent");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };
        if let Err(e) = tx.commit().await {
            tracing::error!(%e, %agent_id, "import_registry: commit tx");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }

        // Recorded once the copy exists, so a failed copy leaves the agent as
        // it was rather than pointing at an image that was never built.
        let build_id: Option<Uuid> = match sqlx::query_scalar(
            r#"INSERT INTO agent_builds (agent_id, version_tag, image_reference, status, triggered_by, logs)
               VALUES ($1, $2, $3, 'success', $4, $5)
               RETURNING id"#,
        )
        .bind(agent_id)
        .bind(tag.strip_prefix('v').unwrap_or(&tag))
        .bind(&pinned)
        .bind(owner_id)
        .bind(&copied.logs)
        .fetch_one(&state.db)
        .await
        {
            Ok(id) => Some(id),
            Err(e) => {
                tracing::warn!(%e, %agent_id, "import_registry: build record not written");
                None
            }
        };

        let scaling = state.agent_scaling.begin_deploy(agent_id).await;
        let plan = match scaling.plan().await {
            Ok(plan) => plan,
            Err(e) => {
                tracing::error!(%e, %agent_id, "import_registry: read the deploy plan");
                mark_agent_failed(&state.db, agent_id).await;
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
            }
        };
        // Deploy — UUID-keyed (see build_agent_spec).
        // Seed from agent_env (per-agent secrets + platform OPENAI_*/PORT fallback) like
        // every other deploy path (agents/upload.rs, deployments.rs::restart) — this path
        // used to start from an empty map, so imported agents booted with no LLM env at
        // all and failed on their first call with a 401.
        let env_vars = crate::agents::deploy_env::build(
            &state,
            agent_id,
            owner_id,
            Default::default(),
            crate::agents::deploy_env::StateModeOnDeploy::Reset,
        )
        .await;
        // Honor the writable hint from the card the publisher embedded in the manifest
        // (default read-only), the same as the source path above.
        let (writable, writable_path) = match &described {
            Some(m) => (m.writable, m.writable_path.clone()),
            None => (false, None),
        };
        let mut spec = crate::agents::build_agent_spec(
            agent_id,
            &agent_name,
            image_with_tag,
            vec![],
            env_vars,
            &state.config.agent_default_memory,
            plan,
            writable,
            writable_path,
            owner_id,
        );
        crate::agents::attach_pull_credential(
            &state.db,
            &state.config.agent_runtime,
            &state.config.agent_image_registry,
            &mut spec,
            agent_id,
        )
        .await;

        let env_names: Vec<String> = spec.env_vars.keys().cloned().collect();
        let (container_name, deployed) = match scaling.deploy(&spec).await {
            Ok(status) => {
                let agent_url = crate::agents::resolve_agent_url(
                    &state.runtime,
                    &status,
                    &nasiko_runtime::ContainerId::from_uuid(agent_id),
                )
                .await;
                let _ = sqlx::query("UPDATE agents SET status = 'running', url = $2, updated_at = now() WHERE id = $1")
                    .bind(agent_id)
                    .bind(&agent_url)
                    .execute(&state.db)
                    .await;
                let deployed = crate::agents::xray_image::Deployed::now(agent_url);
                (Some(status.container_id.to_string()), Some(deployed))
            }
            Err(e) => {
                tracing::warn!(agent_id = %agent_id, %e, "deploy after image copy failed");
                mark_agent_failed(&state.db, agent_id).await;
                (None, None)
            }
        };

        // Checked from the registry the import already vetted, in the background. A failed
        // deploy still gets the image check: it may say why.
        let check = crate::agents::xray_image::ImageCheck {
            agent_id,
            actor_id: Some(owner_id),
            way_in: crate::agents::xray::WayIn::Registry,
            image: crate::agents::xray_image::ImageAt::Remote {
                client: registry_client,
                base: format!("{registry_url}/v2/{repo}"),
                manifest,
            },
            caller_env_names: env_names,
            ports: Vec::new(),
        };
        crate::agents::xray_image::spawn_image_check(&state, check, deployed);

        (
            StatusCode::CREATED,
            Json(ImportResult {
                agent_id,
                build_id,
                container_name,
                status: "success".into(),
            }),
        )
            .into_response()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BUILTIN_ALLOWED_REGISTRY_HOSTS, agent_card_from_manifest, agent_metadata_from_card,
        find_owned_agent, read_agent_card, registry_url_host, split_reference_tag,
        validate_registry_host,
    };

    /// A manifest shaped like the one a multi-platform publish produces: the
    /// `org.nasiko.*` annotations sit on the index, since child manifests are
    /// referenced by digest and cannot be rewritten.
    fn index_with_card(card: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [],
            "annotations": {
                "org.nasiko.type": "agent",
                "org.nasiko.agent_card": serde_json::to_string(card).unwrap(),
            }
        })
    }

    #[test]
    fn an_image_import_describes_itself_from_the_embedded_card() {
        // The bug this locks out: the image branch registered only name and
        // version, so an image-imported agent had no skills — and skills are
        // what the routing engine shortlists on, making it invisible to routing
        // next to a source-imported agent.
        let card = serde_json::json!({
            "name": "DevOps Engineer",
            "description": "CI/CD pipelines and incident response",
            "version": "1.0.0",
            "capabilities": {"streaming": true},
            "skills": [{"id": "ci", "tags": ["ci-cd"]}],
        });
        let found = agent_card_from_manifest(&index_with_card(&card)).expect("card");
        let meta = agent_metadata_from_card(&found);

        assert_eq!(
            meta.description.as_deref(),
            Some("CI/CD pipelines and incident response")
        );
        assert_eq!(meta.display_name.as_deref(), Some("DevOps Engineer"));
        assert_eq!(meta.skills[0]["id"], "ci");
        assert_eq!(meta.capabilities["streaming"], true);
        assert_eq!(meta.tags, vec!["ci-cd"]);
    }

    #[test]
    fn tags_flatten_across_skills_and_deduplicate() {
        // `agents.tags` feeds the generated search_vector, so a repeated tag
        // would weight search without adding anything, and the same list has to
        // come out however many skills mention it.
        let card = serde_json::json!({
            "skills": [
                {"id": "a", "tags": ["infra", "dns"]},
                {"id": "b", "tags": ["dns", "tls"]},
                {"id": "c"},
            ],
        });
        let meta = agent_metadata_from_card(&card);
        assert_eq!(meta.tags, vec!["infra", "dns", "tls"]);
    }

    #[test]
    fn a_card_with_no_skills_yields_no_tags_not_a_panic() {
        let meta = agent_metadata_from_card(&serde_json::json!({"name": "bare"}));
        assert!(meta.tags.is_empty());
        assert_eq!(meta.skills, serde_json::json!([]));
        // Slug and display name still come through, so the agent is nameable.
        assert_eq!(meta.name, "bare");
    }

    #[test]
    fn writable_hint_is_read_off_the_card_and_defaults_off() {
        // Default: a card that says nothing deploys read-only, as before.
        let plain = agent_metadata_from_card(&serde_json::json!({"name": "a"}));
        assert!(!plain.writable);
        assert_eq!(plain.writable_path, None);

        // Explicit opt-in.
        let yes = agent_metadata_from_card(&serde_json::json!({"name": "a", "writable": true}));
        assert!(yes.writable);
        assert_eq!(yes.writable_path, None);

        // Explicit opt-out stays off.
        assert!(!agent_metadata_from_card(&serde_json::json!({"writable": false})).writable);

        // A path implies writable and is carried through; snake_case is accepted too.
        let path = agent_metadata_from_card(&serde_json::json!({"writablePath": "/data"}));
        assert!(path.writable);
        assert_eq!(path.writable_path.as_deref(), Some("/data"));
        let snake = agent_metadata_from_card(&serde_json::json!({"writable_path": "/data"}));
        assert!(snake.writable);
        assert_eq!(snake.writable_path.as_deref(), Some("/data"));
    }

    #[test]
    fn a_manifest_with_no_usable_card_yields_none() {
        // Each of these must leave the import running with whatever metadata it
        // already had, never fail it.
        let no_annotations = serde_json::json!({"schemaVersion": 2, "layers": []});
        assert!(agent_card_from_manifest(&no_annotations).is_none());

        let other_annotations = serde_json::json!({"annotations": {"org.nasiko.type": "agent"}});
        assert!(agent_card_from_manifest(&other_annotations).is_none());

        let malformed = serde_json::json!({"annotations": {"org.nasiko.agent_card": "{not json"}});
        assert!(agent_card_from_manifest(&malformed).is_none());

        // A non-object would be mapped onto agent columns as if it were a card.
        let not_an_object =
            serde_json::json!({"annotations": {"org.nasiko.agent_card": "[1,2,3]"}});
        assert!(agent_card_from_manifest(&not_an_object).is_none());
    }

    #[test]
    fn registry_url_host_strips_scheme_and_path() {
        assert_eq!(
            registry_url_host("https://registry.nasiko.com"),
            Some("registry.nasiko.com".to_string())
        );
        assert_eq!(
            registry_url_host("http://registry.nasiko.com/nasiko/foo"),
            Some("registry.nasiko.com".to_string())
        );
        assert_eq!(
            registry_url_host("registry.nasiko.com:5000/foo"),
            Some("registry.nasiko.com:5000".to_string())
        );
        assert_eq!(registry_url_host("   "), None);
        assert_eq!(registry_url_host(""), None);
    }

    #[test]
    fn builtin_host_allowed_without_env_or_settings() {
        // Empty env/settings allowlist, but the built-in default still authorizes
        // Nasiko's own registry (port-normalized comparison).
        let allowed: Vec<String> = BUILTIN_ALLOWED_REGISTRY_HOSTS
            .iter()
            .map(|h| (*h).to_string())
            .collect();
        assert!(validate_registry_host("registry.nasiko.com", &allowed).is_ok());
        assert!(validate_registry_host("registry.nasiko.com:443", &allowed).is_ok());
        assert!(validate_registry_host("evil.example.com", &allowed).is_err());
    }

    /// `find_owned_agent` must never see another owner's agent, even when the
    /// name collides — otherwise `build_and_deploy`'s subsequent UPDATE would
    /// silently rewrite a different owner's agent (cross-owner takeover).
    ///
    /// Requires a live Postgres reachable via `DATABASE_URL` (same convention
    /// as `oss/server/tests/*`); skipped if unset so `cargo test --lib` still
    /// runs everywhere else in this module without infra.
    #[tokio::test]
    async fn find_owned_agent_never_matches_a_different_owner() {
        let Ok(database_url) = std::env::var("DATABASE_URL") else {
            eprintln!("skipping: DATABASE_URL not set");
            return;
        };
        let pool = sqlx::PgPool::connect(&database_url)
            .await
            .expect("connect to test DB");

        let owner_a = uuid::Uuid::new_v4();
        let owner_b = uuid::Uuid::new_v4();
        let shared_name = format!("takeover-test-{}", uuid::Uuid::new_v4());

        for owner in [owner_a, owner_b] {
            sqlx::query(
                "INSERT INTO users (id, username, email, is_superuser) VALUES ($1, $2, $3, false)",
            )
            .bind(owner)
            .bind(format!("takeover-test-user-{owner}"))
            .bind(format!("takeover-test-{owner}@example.com"))
            .execute(&pool)
            .await
            .expect("insert test user");
        }

        let agent_a: uuid::Uuid = sqlx::query_scalar(
            "INSERT INTO agents (name, owner_id, version, image) VALUES ($1, $2, '1.0.0', 'img:1') RETURNING id",
        )
        .bind(&shared_name)
        .bind(owner_a)
        .fetch_one(&pool)
        .await
        .expect("insert owner A's agent");

        // Owner B imports the SAME name — must find nothing of Owner A's.
        let found_by_b = find_owned_agent(&pool, &shared_name, owner_b)
            .await
            .unwrap();
        assert_eq!(
            found_by_b, None,
            "owner B must not see owner A's agent by name collision"
        );

        // Owner A re-importing the same name must still find their own row.
        let found_by_a = find_owned_agent(&pool, &shared_name, owner_a)
            .await
            .unwrap();
        assert_eq!(
            found_by_a,
            Some(agent_a),
            "owner A must find their own existing agent"
        );

        let _ = sqlx::query("DELETE FROM agents WHERE id = $1")
            .bind(agent_a)
            .execute(&pool)
            .await;
        for owner in [owner_a, owner_b] {
            let _ = sqlx::query("DELETE FROM users WHERE id = $1")
                .bind(owner)
                .execute(&pool)
                .await;
        }
    }

    fn write_card(dir: &std::path::Path, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let body =
            format!(r#"{{"name":"demo","description":"d","version":"{version}","skills":[]}}"#);
        std::fs::write(dir.join("AgentCard.json"), body).unwrap();
    }

    #[test]
    fn strips_single_leading_v_from_version() {
        let dir = std::env::temp_dir().join(format!("nasiko-card-test-{}", uuid::Uuid::new_v4()));
        write_card(&dir, "v2.0.0");
        let meta = read_agent_card(&dir).unwrap();
        assert_eq!(meta.version, "2.0.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn leaves_plain_version_untouched() {
        let dir = std::env::temp_dir().join(format!("nasiko-card-test-{}", uuid::Uuid::new_v4()));
        write_card(&dir, "2.0.0");
        let meta = read_agent_card(&dir).unwrap();
        assert_eq!(meta.version, "2.0.0");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ─── Reference parsing ──────────────────────────────────────────────────

    #[test]
    fn reference_tag_defaults_to_latest() {
        let (repo, tag) = split_reference_tag("registry.nasiko.com/nasiko/a");
        assert_eq!(repo, "registry.nasiko.com/nasiko/a");
        assert_eq!(tag, "latest");
    }

    #[test]
    fn reference_tag_is_split_after_the_last_slash() {
        let (repo, tag) = split_reference_tag("registry.nasiko.com/nasiko/a:1.0.1");
        assert_eq!(repo, "registry.nasiko.com/nasiko/a");
        assert_eq!(tag, "1.0.1");
    }

    #[test]
    fn a_ported_host_is_not_mistaken_for_a_tag() {
        // The bug this guards: rsplit_once(':') split "localhost:5000/nasiko/a"
        // into repo "localhost" + tag "5000/nasiko/a", so host validation then
        // failed for entirely the wrong reason.
        let (repo, tag) = split_reference_tag("localhost:5000/nasiko/a");
        assert_eq!(repo, "localhost:5000/nasiko/a");
        assert_eq!(tag, "latest");

        let (repo, tag) = split_reference_tag("localhost:5000/nasiko/a:2.0.0");
        assert_eq!(repo, "localhost:5000/nasiko/a");
        assert_eq!(tag, "2.0.0");
    }

    // ─── Card name slugification ────────────────────────────────────────────
    // The rule itself is `agents::image_name_slug` and is tested there; this
    // covers only that the card's name reaches the catalog row through it.

    #[test]
    fn card_display_name_lands_in_the_catalog_slugified() {
        let meta = agent_metadata_from_card(&serde_json::json!({
            "name": "Infrastructure Manager",
            "version": "1.0.0",
        }));
        assert_eq!(meta.name, "infrastructure-manager");
        // The human-readable original survives for the UI.
        assert_eq!(meta.display_name.as_deref(), Some("Infrastructure Manager"));
    }

    #[test]
    fn only_a_loopback_registry_is_reached_over_http() {
        use super::registry_base_url;
        assert_eq!(registry_base_url("localhost:3000"), "http://localhost:3000");
        assert_eq!(registry_base_url("localhost"), "http://localhost");
        assert_eq!(registry_base_url("127.0.0.1:5000"), "http://127.0.0.1:5000");
        assert_eq!(
            registry_base_url("registry.nasiko.dev"),
            "https://registry.nasiko.dev"
        );
        // Not loopback, however it is spelled.
        assert_eq!(
            registry_base_url("192.168.1.5:3000"),
            "https://192.168.1.5:3000"
        );
        assert_eq!(
            registry_base_url("localhost.example.com"),
            "https://localhost.example.com"
        );
    }

    #[test]
    fn a_copy_is_tagged_by_its_content() {
        use super::copy_tag;
        let a = "sha256:3f2a9c0d1e2b4a5c6d7e8f901234567890abcdef1234567890abcdef12345678";
        let b = "sha256:9999990d1e2b4a5c6d7e8f901234567890abcdef1234567890abcdef12345678";
        assert_eq!(copy_tag("latest", a), "latest-3f2a9c0d1e2b");
        assert_eq!(copy_tag("1.2.0", a), "1.2.0-3f2a9c0d1e2b");
        // The same tag with different content never shares a copy.
        assert_ne!(copy_tag("latest", a), copy_tag("latest", b));
    }

    #[test]
    fn a_manifest_digest_is_the_sha256_of_its_bytes() {
        // sha256("") — the well-known empty digest.
        assert_eq!(
            super::manifest_digest(b""),
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    /// The copy is a build whose only instruction pulls the exact digest, so
    /// nothing is added to the image and a moved tag cannot change what runs.
    #[test]
    fn an_image_import_builds_only_a_pinned_from() {
        let pinned = "registry.example.com/maya/bot@sha256:abc";
        let context = super::pinned_image_context(pinned).unwrap();
        let mut archive = tar::Archive::new(context.as_slice());
        let entries: Vec<(String, String)> = archive
            .entries()
            .unwrap()
            .map(|e| {
                let mut e = e.unwrap();
                let path = e.path().unwrap().to_string_lossy().into_owned();
                let mut body = String::new();
                std::io::Read::read_to_string(&mut e, &mut body).unwrap();
                (path, body)
            })
            .collect();
        assert_eq!(
            entries,
            vec![("Dockerfile".to_owned(), format!("FROM {pinned}\n"))]
        );
    }

    #[test]
    fn a_refused_pull_is_reported_as_the_callers_to_fix() {
        use super::copy_failure;
        use nasiko_runtime::RuntimeError;
        let (status, message) =
            copy_failure(&RuntimeError::ImageNotFound("pull access denied".into()));
        assert_eq!(status, axum::http::StatusCode::BAD_GATEWAY);
        assert!(message.contains("token"), "{message}");
        let (status, _) = copy_failure(&RuntimeError::Timeout("image build".into()));
        assert_eq!(status, axum::http::StatusCode::GATEWAY_TIMEOUT);
        // The backend's own text never reaches the caller.
        let (_, message) = copy_failure(&RuntimeError::Internal("job nasiko-build-x".into()));
        assert!(!message.contains("nasiko-build-x"));
    }
}
