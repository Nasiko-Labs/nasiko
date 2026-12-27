use std::sync::Arc;

use nasiko_runtime::RuntimeError;
use uuid::Uuid;

use crate::agent_lifecycle::SwappableAgentDeletionHook;
use crate::build::BuildStatus;

/// What a build that failed to deploy tells its user: the message of a deploy the runtime
/// declined, which the refusing layer worded for the user, and `None` for any other failure,
/// whose detail stays in the logs.
pub(crate) fn declined_message(error: &RuntimeError) -> Option<String> {
    match error {
        RuntimeError::Declined { message, .. } => Some(message.clone()),
        _ => None,
    }
}

/// How long [`answers_http`] waits for one answer.
const ANSWER_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Where an agent at `agent_url` serves its card: the current well-known name, then the older one.
pub(crate) fn agent_card_urls(agent_url: &str) -> [String; 2] {
    let base = agent_url.trim_end_matches('/');
    [
        format!("{base}/.well-known/agent-card.json"),
        format!("{base}/.well-known/agent.json"),
    ]
}

/// Whether the agent at `agent_url` is serving: it answers a card request with any HTTP status.
/// An error status still proves its server is listening, which is all a caller about to forward
/// to it needs to know; a refused or timed-out connection means it is not up yet. HTTP rather than
/// a bare TCP connect, because a port mapped by a container runtime's proxy accepts connections
/// before the agent inside listens.
pub(crate) async fn answers_http(http: &reqwest::Client, agent_url: &str) -> bool {
    let [card_url, _] = agent_card_urls(agent_url);
    http.get(card_url)
        .timeout(ANSWER_PROBE_TIMEOUT)
        .send()
        .await
        .is_ok()
}

/// Fetch the agent's card from its runtime endpoint and persist the fields
/// clients depend on: display_name, description, skills, tags, capabilities,
/// and `transport_path` (see [`nasiko_types::a2a::extract_transport_path`]).
///
/// Returns true if a card was fetched and applied. Every deploy path
/// (seed / upload / update / rollback) must go through this so `nasiko ps`
/// and the UI can surface a chat URL that actually works.
pub(crate) async fn fetch_and_apply_agent_card(
    db: &sqlx::PgPool,
    http: &reqwest::Client,
    backend: Option<&nasiko_orchestrator::llm_backend::SharedLlmBackend>,
    agent_id: Uuid,
    agent_url: &str,
) -> bool {
    if agent_url.is_empty() {
        return false;
    }

    let urls = agent_card_urls(agent_url);

    let mut card: Option<serde_json::Value> = None;
    for url in &urls {
        if let Ok(resp) = http.get(url).send().await
            && resp.status().is_success()
            && let Ok(v) = resp.json::<serde_json::Value>().await
        {
            card = Some(v);
            break;
        }
    }

    let card = match card {
        Some(c) => c,
        None => return false,
    };

    if !apply_agent_card(db, agent_id, &card).await {
        return false;
    }
    embed_updated_agent(db, backend, agent_id).await;

    true
}

/// Persist the card fields clients depend on (display_name, description, skills, tags,
/// capabilities, `transport_path`) and the agent's skill rows. Returns false when the
/// write failed. Shared by the deploy-time fetch above and the registration of agents the
/// CLI discovered, whose cards arrive in the request instead of being fetched.
pub(crate) async fn apply_agent_card(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    card: &serde_json::Value,
) -> bool {
    if let Err(e) = sqlx::query(
        r#"UPDATE agents SET
             display_name = COALESCE($2, display_name),
             description = COALESCE($3, description),
             skills = COALESCE($4, skills),
             tags = COALESCE($5, tags),
             capabilities = COALESCE($6, capabilities),
             transport_path = COALESCE($7, transport_path),
             updated_at = now()
           WHERE id = $1"#,
    )
    .bind(agent_id)
    .bind(card.get("name").and_then(|v| v.as_str()))
    .bind(card.get("description").and_then(|v| v.as_str()))
    .bind(card.get("skills"))
    .bind({
        let mut tags: Vec<String> = card
            .get("tags")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(skills) = card.get("skills").and_then(|v| v.as_array()) {
            for skill in skills {
                if let Some(skill_tags) = skill.get("tags").and_then(|v| v.as_array()) {
                    for t in skill_tags.iter().filter_map(|v| v.as_str()) {
                        if !tags.contains(&t.to_string()) {
                            tags.push(t.to_string());
                        }
                    }
                }
            }
        }
        if tags.is_empty() { None } else { Some(tags) }
    })
    .bind(card.get("capabilities"))
    .bind(nasiko_types::a2a::extract_transport_path(card))
    .execute(db)
    .await
    {
        tracing::error!(%agent_id, %e, "failed to apply agent card fields to DB");
        return false;
    }

    if let Some(skills_json) = card.get("skills") {
        crate::catalog::skills::sync_agent_skills_json(db, agent_id, skills_json).await;
    }

    true
}

/// Re-reads the agent's current name/description/tags and embeds+persists
/// them via `nasiko_orchestrator::embed_and_store_agent`, so routing's Stage 1
/// doesn't have to do it lazily on the next `route()` call. Best-effort —
/// failures are logged and never block the deploy/update flow.
///
/// Reads `OPENAI_BASE_URL`/`EMBEDDING_MODEL` straight from the environment
/// rather than threading `Config` through every deploy path (seed / upload /
/// update / rollback) that reaches this function — same env-driven approach
/// `nasiko_config::Config` itself uses for these fields. The key is the
/// owner's saved one, else `OPENAI_API_KEY`.
///
/// `backend` is the caller's `AppState::llm_backend` (the in-process router); it is
/// passed explicitly so each server instance (and each test) uses its own router.
async fn embed_updated_agent(
    db: &sqlx::PgPool,
    backend: Option<&nasiko_orchestrator::llm_backend::SharedLlmBackend>,
    agent_id: Uuid,
) {
    let base_url =
        std::env::var("OPENAI_BASE_URL").unwrap_or_else(|_| "https://api.openai.com".into());
    let model =
        std::env::var("EMBEDDING_MODEL").unwrap_or_else(|_| "text-embedding-3-small".into());

    let row: Option<(String, Option<String>, Vec<String>, Uuid)> =
        sqlx::query_as("SELECT name, description, tags, owner_id FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(db)
            .await
            .unwrap_or(None);

    let Some((name, description, tags, owner_id)) = row else {
        return;
    };
    let saved_key: Option<String> =
        nasiko_orchestrator::user_key::saved_openai_key(db, owner_id).await;

    let agent = nasiko_orchestrator::AgentCard {
        id: agent_id,
        name,
        description: description.unwrap_or_default(),
        skills: vec![],
        tags,
        url: None,
        embedding: None,
        embedding_content_hash: None,
    };

    let result = match (saved_key, backend) {
        // The owner's own key, behind the same embedding fallback as platform calls.
        (Some(key), Some(backend)) => {
            let direct_model: String =
                nasiko_orchestrator::providers::direct_embedding_model(&model, &base_url);
            let direct: nasiko_orchestrator::llm_backend::SharedLlmBackend = std::sync::Arc::new(
                nasiko_orchestrator::direct_backend::DirectOpenAiBackend::new(
                    reqwest::Client::new(),
                    key,
                    base_url,
                ),
            );
            let routed = nasiko_orchestrator::vector_store::RoutedEmbedder {
                backend: backend.wrap_embeddings(direct),
                call: nasiko_orchestrator::llm_backend::LlmCallContext {
                    user_id: owner_id,
                    component: nasiko_orchestrator::llm_backend::PlatformComponent::AgentEmbedding
                        .to_string(),
                    session_id: None,
                },
            };
            nasiko_orchestrator::vector_store::embed_and_store_agent_routed(
                db,
                &agent,
                &routed,
                &direct_model,
            )
            .await
        }
        (Some(key), None) => {
            let direct_model: String =
                nasiko_orchestrator::providers::direct_embedding_model(&model, &base_url);
            nasiko_orchestrator::embed_and_store_agent(db, &agent, &key, &base_url, &direct_model)
                .await
        }
        (None, Some(backend)) => {
            let routed = nasiko_orchestrator::vector_store::RoutedEmbedder {
                backend: std::sync::Arc::clone(backend),
                call: nasiko_orchestrator::llm_backend::LlmCallContext {
                    user_id: owner_id,
                    component: nasiko_orchestrator::llm_backend::PlatformComponent::AgentEmbedding
                        .to_string(),
                    session_id: None,
                },
            };
            nasiko_orchestrator::vector_store::embed_and_store_agent_routed(
                db, &agent, &routed, &model,
            )
            .await
        }
        // A blank key is no key (an install with no platform key writes "").
        (None, None) => match std::env::var("OPENAI_API_KEY")
            .ok()
            .filter(|key| !key.trim().is_empty())
        {
            Some(key) => {
                nasiko_orchestrator::embed_and_store_agent(db, &agent, &key, &base_url, &model)
                    .await
            }
            None => return,
        },
    };
    if let Err(e) = result {
        tracing::warn!(%agent_id, error = %e, "proactive agent embedding failed (non-fatal, will be computed lazily on next route())");
    }
}

/// Ensure a successful `runtime.deploy()` is visible to the crash-loop
/// guardian (EE) by guaranteeing an `agent_deployments` row exists for this
/// agent. `agent_deployments.build_id` is a NOT NULL FK to `agent_builds`, so
/// a deploy path with no real build job (`seed.rs`, or a first-time
/// deploy-by-image with no prior `agent_builds` row) has nothing to
/// reference — this synthesizes a minimal `agent_builds` row (status
/// 'success', no real build artifact) rather than skipping the insert, which
/// previously left those agents with zero crash-loop protection and no
/// indication anywhere that this was the case (see
/// docs/CRASH_GUARDIAN_REPORT.md §5.1/§5.3).
pub(crate) async fn ensure_deployment_tracked(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    owner_id: Option<Uuid>,
    image: &str,
) {
    let existing_build_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM agent_builds WHERE agent_id = $1 ORDER BY created_at DESC LIMIT 1",
    )
    .bind(agent_id)
    .fetch_optional(db)
    .await
    .ok()
    .flatten();

    let build_id = match existing_build_id {
        Some(id) => id,
        None => {
            let version_tag = image
                .rsplit('/')
                .next()
                .unwrap_or(image)
                .rsplit_once(':')
                .map(|(_, tag)| tag.to_string())
                .unwrap_or_else(|| "latest".to_string());

            let synthesized: Result<Uuid, sqlx::Error> = sqlx::query_scalar(
                "INSERT INTO agent_builds (agent_id, version_tag, image_reference, status)
                 VALUES ($1, $2, $3, 'success')
                 RETURNING id",
            )
            .bind(agent_id)
            .bind(version_tag)
            .bind(image)
            .fetch_one(db)
            .await;

            match synthesized {
                Ok(id) => id,
                Err(e) => {
                    tracing::error!(%e, %agent_id, "failed to synthesize agent_builds row for deployment tracking");
                    return;
                }
            }
        }
    };

    let _ = sqlx::query(
        "INSERT INTO agent_deployments (agent_id, build_id, owner_id, status, k8s_deployment_name)
         VALUES ($1, $2, $3, 'running', $4)",
    )
    .bind(agent_id)
    .bind(build_id)
    .bind(owner_id)
    .bind(agent_id.to_string())
    .execute(db)
    .await;
}

/// How long a card fetch waits for a freshly deployed agent to become reachable. A bulk
/// deploy queues an agent's pod behind thousands of others on Kubernetes: at 15,000 agents
/// the last pods started over an hour after their deploy was accepted.
pub(crate) const CARD_ROUTABLE_WAIT: std::time::Duration =
    std::time::Duration::from_secs(2 * 60 * 60);

/// Retry wrapper around [`fetch_and_apply_agent_card`] for freshly deployed
/// containers that need a few seconds to become healthy. With no `agent_url` (an agent
/// with no address until it runs, such as a Kubernetes agent reached at its pod's IP), it
/// first waits for the runtime to report one.
pub(crate) async fn fetch_agent_card_with_retry(
    db: sqlx::PgPool,
    http: reqwest::Client,
    runtime: Arc<dyn nasiko_runtime::ContainerRuntime>,
    backend: nasiko_orchestrator::llm_backend::SharedLlmBackend,
    agent_id: Uuid,
    agent_url: String,
) {
    let agent_url = if agent_url.is_empty() {
        let container_id = nasiko_runtime::ContainerId::from_uuid(agent_id);
        match runtime
            .wait_routable(&container_id, CARD_ROUTABLE_WAIT)
            .await
        {
            Ok(url) => url,
            Err(e) => {
                tracing::warn!(%agent_id, %e, "agent card fetch: the agent never became reachable");
                return;
            }
        }
    } else {
        agent_url
    };
    // A fixed handful of tries gave up on agents that start slowly (a large Python image takes
    // well over a minute to listen), leaving the previous version's card stored; back off up to
    // `CARD_FETCH_WAIT` instead.
    let deadline = tokio::time::Instant::now() + CARD_FETCH_WAIT;
    let mut pause = CARD_FETCH_FIRST_PAUSE;
    let mut attempt = 0u32;
    while tokio::time::Instant::now() < deadline {
        tokio::time::sleep(pause).await;
        attempt += 1;
        if fetch_and_apply_agent_card(&db, &http, Some(&backend), agent_id, &agent_url).await {
            return;
        }
        tracing::debug!(%agent_id, attempt, "agent card fetch attempt failed");
        pause = (pause * 2).min(CARD_FETCH_MAX_PAUSE);
    }
    tracing::warn!(%agent_id, url = %agent_url, attempt, "agent card fetch: giving up after retries");
}

/// How long a deploy keeps trying to read a reachable agent's card.
const CARD_FETCH_WAIT: std::time::Duration = std::time::Duration::from_secs(10 * 60);
/// The pause before the first card read; it doubles after each miss, up to
/// [`CARD_FETCH_MAX_PAUSE`].
const CARD_FETCH_FIRST_PAUSE: std::time::Duration = std::time::Duration::from_secs(3);
/// The longest pause between card reads.
const CARD_FETCH_MAX_PAUSE: std::time::Duration = std::time::Duration::from_secs(30);
/// Card reads a refresh tries before giving up: the agent is already up when it asks for one.
const CARD_REFRESH_ATTEMPTS: u32 = 5;
/// The pause between a refresh's card reads.
const CARD_REFRESH_PAUSE: std::time::Duration = std::time::Duration::from_secs(2);

/// Re-reads the card `agent_id` serves now and stores it. Called when the agent's own new process
/// registers its task store: the deploy-time fetch ([`fetch_agent_card_with_retry`]) can miss a
/// slow start or read the previous version's pod mid-rollout, and keeps the old card when it
/// does, which leaves durable recovery off for an agent whose current card opts in. The agent is
/// reached the way the agent proxy reaches it: the runtime's live address, else the stored URL.
pub(crate) async fn refresh_agent_card(state: crate::state::AppState, agent_id: Uuid) {
    let container_id = nasiko_runtime::ContainerId::from_uuid(agent_id);
    let url = match state.runtime.endpoint(&container_id).await {
        Ok(url) if !url.is_empty() => url,
        _ => {
            let stored: Option<Option<String>> =
                sqlx::query_scalar("SELECT url FROM agents WHERE id = $1")
                    .bind(agent_id)
                    .fetch_optional(&state.db)
                    .await
                    .unwrap_or_default();
            match stored.flatten().filter(|url| !url.is_empty()) {
                Some(url) => url,
                None => {
                    tracing::warn!(%agent_id, "agent card refresh: the agent has no address");
                    return;
                }
            }
        }
    };
    for attempt in 1..=CARD_REFRESH_ATTEMPTS {
        let backend = Some(&state.llm_backend);
        if fetch_and_apply_agent_card(&state.db, &state.http_client, backend, agent_id, &url).await
        {
            tracing::info!(%agent_id, attempt, "agent card refreshed from the running agent");
            return;
        }
        tokio::time::sleep(CARD_REFRESH_PAUSE).await;
    }
    tracing::warn!(%agent_id, %url, "agent card refresh: the agent's card could not be read");
}

/// On failure of a first-time deploy (no prior successful `agent_builds`), delete
/// the agents row so no orphaned `status='failed'` record is left in the catalog.
///
/// For re-uploads of an existing, previously-working agent, the row is kept and
/// set to `status='failed'` so the agent's history and grants are preserved.
///
/// Cascade effects of the DELETE path (all intentional):
/// - `agent_builds`      ON DELETE CASCADE  → failed build records removed
/// - `build_jobs`        ON DELETE CASCADE  → orphaned job rows removed
/// - `agent_deployments` ON DELETE CASCADE  → deployment rows removed
/// - `agent_versions`    ON DELETE CASCADE  → version history removed
/// - `upload_status`     ON DELETE SET NULL → row survives; agent_id becomes NULL
///
/// This is a real `DELETE`, not the soft-delete `oss/server/src/catalog/routes.rs::delete()`
/// uses — so it never goes through that handler's own `agent_deletion_hook` call. It must fire
/// the hook itself here, or enterprise-only, agent-keyed state with no FK to `agents` (e.g. an
/// L1A domain set on this brand-new agent before its first build ever finished) would be left
/// permanently orphaned with nothing left to clean it up.
pub(crate) async fn delete_agent_or_mark_failed(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    deletion_hook: &Arc<SwappableAgentDeletionHook>,
) {
    let has_prior_success: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_builds WHERE agent_id = $1 AND status = 'success')",
    )
    .bind(agent_id)
    .fetch_one(db)
    .await
    .unwrap_or(false);

    if has_prior_success {
        let _ =
            sqlx::query("UPDATE agents SET status = 'failed', updated_at = now() WHERE id = $1")
                .bind(agent_id)
                .execute(db)
                .await;
    } else {
        // Deleting the agent nulls `agent_id` on its sessions, which hides them from everything
        // that would later clean up after them. Their sandbox credentials are revoked now; a
        // sandbox itself is released only where a provider is at hand (the user and session
        // delete paths), and an agent that failed its build has none.
        crate::sessions::teardown::revoke_tokens_of_agent(db, agent_id).await;
        let deleted = sqlx::query("DELETE FROM agents WHERE id = $1")
            .bind(agent_id)
            .execute(db)
            .await
            .map(|r| r.rows_affected() > 0)
            .unwrap_or(false);
        // Only fire the hook if the row was actually removed — a transient DB error on the
        // DELETE above must not free enterprise-only, agent-keyed state (e.g. an L1A domain
        // name) for an agent that still exists. Mirrors `catalog/routes.rs::delete()`'s
        // `RETURNING` + existence check for the same reason.
        if deleted {
            deletion_hook.on_agent_deleted(agent_id).await;
            tracing::info!(%agent_id, "deleted new-agent row after build failure (no prior successful builds)");
        }
    }
}

pub(crate) async fn set_build_status(db: &sqlx::PgPool, build_id: Uuid, status: BuildStatus) {
    if let Err(e) =
        sqlx::query("UPDATE agent_builds SET status = $2, updated_at = now() WHERE id = $1")
            .bind(build_id)
            .bind(status)
            .execute(db)
            .await
    {
        tracing::error!(build_id = %build_id, ?status, %e, "failed to update build status");
    }
}

/// Persist a build's captured output on its `agent_builds` row, so the Builds tab and
/// `GET /api/builds/{id}/logs` can show what the build did (success) or why it failed. Best effort:
/// a write failure is logged, never fatal — the build result stands on its own. Empty logs are
/// skipped so a runtime that keeps none leaves the column untouched rather than blanking it.
pub(crate) async fn set_build_logs(db: &sqlx::PgPool, build_id: Uuid, logs: &str) {
    if logs.trim().is_empty() {
        return;
    }
    if let Err(e) =
        sqlx::query("UPDATE agent_builds SET logs = $2, updated_at = now() WHERE id = $1")
            .bind(build_id)
            .bind(logs)
            .execute(db)
            .await
    {
        tracing::error!(build_id = %build_id, %e, "failed to persist build logs");
    }
}

/// The object-storage key a build's logs live under. One object per build attempt,
/// keyed by the build id (so a retry of the same build overwrites, never piles up).
pub(crate) fn build_logs_key(build_id: Uuid) -> String {
    format!("build-logs/{build_id}")
}

/// Persists build logs to object storage and records only the pointer in
/// `agent_builds.logs_url` (`blob:<key>`), keeping the log bytes out of Postgres.
///
/// The same path serves Docker (S3) and Kubernetes (S3/Azure) builds — `storage`
/// is the shared [`BlobStore`](nasiko_runtime::BlobStore) seam the OCI registry
/// already uses. The object is uploaded **first**; the row is pointed at it only
/// after the upload succeeds, so the database never references an object that was
/// not written. If the upload fails, it falls back to the `logs` column, so a
/// storage hiccup never loses the only record of why a build failed.
/// `get_build_logs` reads either shape back.
pub(crate) async fn store_build_logs(
    db: &sqlx::PgPool,
    storage: &dyn nasiko_runtime::BlobStore,
    build_id: Uuid,
    logs: &str,
) {
    if logs.trim().is_empty() {
        return;
    }
    let key = build_logs_key(build_id);
    match storage
        .put_blob(&key, bytes::Bytes::copy_from_slice(logs.as_bytes()))
        .await
    {
        Ok(_) => {
            // Upload succeeded: point the row at the object and clear any text a
            // fallback left behind, so the reader never serves a stale DB copy.
            if let Err(e) = sqlx::query(
                "UPDATE agent_builds SET logs_url = $2, logs = NULL, updated_at = now() WHERE id = $1",
            )
            .bind(build_id)
            .bind(format!("blob:{key}"))
            .execute(db)
            .await
            {
                tracing::error!(build_id = %build_id, %e, "failed to record build log pointer");
            }
        }
        Err(e) => {
            tracing::warn!(
                build_id = %build_id,
                %e,
                "build log upload to object storage failed; falling back to the logs column"
            );
            set_build_logs(db, build_id, logs).await;
        }
    }
}

/// How many of a failed build's last output lines its upload keeps.
const BUILD_LOG_TAIL_LINES: usize = 50;

/// The most bytes of a failed build's output its upload keeps.
const BUILD_LOG_TAIL_BYTES: usize = 8 * 1024;

/// Records what explains a failed build: on its build row, as every build's output is
/// ([`store_build_logs`]), the build output when the image built (a later step failed), otherwise
/// `error`, which carries the builder's own log for a build failure; and the last lines on the
/// upload's own row (`upload_status.metadata.build_log_tail`), which
/// `GET /api/agents/uploads/{id}` returns, with `error` after the build output when the image built,
/// so a deploy failure is not hidden behind a successful build's last lines. The build row alone is
/// not enough: a failed first upload removes the agent it created, and its build rows with it,
/// while the upload row stays.
///
/// Also keeps why it failed, as a [`super::failure::FailureCode`] (`metadata.failure_code`):
/// `declined` is set when the runtime declined the deploy.
pub(crate) async fn record_failed_build_output(
    db: &sqlx::PgPool,
    storage: &dyn nasiko_runtime::BlobStore,
    build_id: Uuid,
    upload_id: &str,
    build_logs: &str,
    error: &str,
    declined: bool,
) {
    let built = !build_logs.trim().is_empty();
    store_build_logs(
        db,
        storage,
        build_id,
        if built { build_logs } else { error },
    )
    .await;
    let output = if built {
        format!("{}\n{error}", build_logs.trim_end())
    } else {
        error.to_owned()
    };
    let tail = log_tail(&output);
    let code = super::failure::classify(error, build_logs, declined);
    // An empty tail isn't kept (`build_log_tail` stays absent); the code always is.
    if let Err(e) = sqlx::query(
        "UPDATE upload_status \
            SET metadata = CASE WHEN $2 = '' THEN metadata \
                                ELSE jsonb_set(metadata, '{build_log_tail}', to_jsonb($2::text)) END \
                           || jsonb_build_object('failure_code', $3::text) \
          WHERE upload_id = $1",
    )
    .bind(upload_id)
    .bind(tail)
    .bind(code.as_str())
    .execute(db)
    .await
    {
        tracing::warn!(%e, upload_id, "failed to keep the build output's tail on the upload");
    }
    tracing::info!(upload_id, failure_code = code.as_str(), "deploy failed");
}

/// The last [`BUILD_LOG_TAIL_LINES`] lines of `output`, at most [`BUILD_LOG_TAIL_BYTES`] of them
/// (cut at a character boundary, keeping the end, where the error is).
fn log_tail(output: &str) -> &str {
    let output = output.trim_end();
    let from_lines = output
        .rmatch_indices('\n')
        .nth(BUILD_LOG_TAIL_LINES - 1)
        .map_or(0, |(at, _)| at + 1);
    let mut from = from_lines.max(output.len().saturating_sub(BUILD_LOG_TAIL_BYTES));
    while !output.is_char_boundary(from) {
        from += 1;
    }
    &output[from..]
}

pub(crate) async fn set_upload_status(
    db: &sqlx::PgPool,
    upload_id: &str,
    agent_name: &str,
    owner_id: Uuid,
    status: &str,
    agent_id: Option<Uuid>,
    error: Option<&str>,
) {
    // A failure keeps why (`metadata.failure_code`): the code `record_failed_build_output` set from
    // the build's output when it ran first, otherwise one read from `error` alone (a check that
    // failed before any build). Any other status clears it, so a retried upload doesn't keep it.
    let failure_code = (status == "failed")
        .then(|| super::failure::classify(error.unwrap_or_default(), "", false).as_str());
    if let Err(e) = sqlx::query(
        "INSERT INTO upload_status (upload_id, agent_name, owner_id, status, agent_id, error_message, metadata)
         VALUES ($1, $2, $3, $4::upload_pipeline_status, $5, $6,
                 CASE WHEN $7::text IS NULL THEN '{}'::jsonb
                      ELSE jsonb_build_object('failure_code', $7::text) END)
         ON CONFLICT (upload_id) DO UPDATE
           SET status = EXCLUDED.status,
               agent_id = COALESCE(EXCLUDED.agent_id, upload_status.agent_id),
               error_message = EXCLUDED.error_message,
               metadata = CASE
                 WHEN $7::text IS NULL THEN upload_status.metadata - 'failure_code'
                 WHEN upload_status.metadata ? 'failure_code' THEN upload_status.metadata
                 ELSE upload_status.metadata || jsonb_build_object('failure_code', $7::text)
               END",
    )
    .bind(upload_id)
    .bind(agent_name)
    .bind(owner_id)
    .bind(status)
    .bind(agent_id)
    .bind(error)
    .bind(failure_code)
    .execute(db)
    .await
    {
        tracing::warn!(%e, upload_id, "failed to update upload_status");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_build_log_tail_keeps_the_last_lines() {
        let output: String = (1..=80).map(|n| format!("line {n}\n")).collect();

        let tail = log_tail(&output);

        assert!(tail.starts_with("line 31\n"), "{tail}");
        assert!(tail.ends_with("line 80"), "{tail}");
        assert_eq!(tail.lines().count(), BUILD_LOG_TAIL_LINES);
    }

    #[test]
    fn a_build_log_tail_keeps_the_end_of_one_long_line_whole_characters_only() {
        let output = format!("é{}", "x".repeat(BUILD_LOG_TAIL_BYTES - 1));

        let tail = log_tail(&output);

        assert_eq!(tail, "x".repeat(BUILD_LOG_TAIL_BYTES - 1));
        assert_eq!(log_tail("  \n"), "");
    }

    #[test]
    fn build_logs_key_is_stable_and_namespaced() {
        let id = Uuid::parse_str("279f0b99-c789-405b-bd4f-a4ae0bc249a8").unwrap();
        // The key must stay `build-logs/<id>`: it is the object-storage path a build's
        // logs live under, and `get_build_logs` resolves `blob:<key>` back to it, so a
        // change here would orphan every already-stored log.
        assert_eq!(
            build_logs_key(id),
            "build-logs/279f0b99-c789-405b-bd4f-a4ae0bc249a8"
        );
        // Namespaced away from image blobs, and one object per build id.
        assert!(build_logs_key(id).starts_with("build-logs/"));
    }
}
