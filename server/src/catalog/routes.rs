use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use utoipa::{IntoParams, ToSchema};
use uuid::Uuid;

use nasiko_runtime::ContainerId;

use crate::auth::Claims;
use crate::sessions::delete::AgentSessions;
use crate::state::AppState;

use super::models::{Agent, AgentSummary, AgentVersion, CreateAgent, UpdateAgent};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/agents", post(create))
        .route("/agents", get(list))
        .route("/agents/coding-integrations", post(register_coding_agent))
        .route("/agents/{id}", get(get_one))
        .route("/agents/{id}", put(update))
        .route("/agents/{id}", axum::routing::delete(delete))
        .route("/agents/{id}/versions", get(list_versions))
        .route(
            "/agents/{id}/versions/{version}",
            axum::routing::delete(delete_version),
        )
        .route("/agents/by-skill", get(by_skill))
        .route("/search/agents", get(search))
        .route("/search/users", get(search_users))
        .route("/registry/user/agents", get(registry_user_agents))
        .route("/registries/{id}", get(get_by_registry_id))
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct RegisterCodingAgentRequest {
    integration_id: String,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RegisterCodingAgentResponse {
    id: Uuid,
    name: String,
    owner_id: Uuid,
    coding_agent_integration_id: String,
    created: bool,
}

pub(crate) fn coding_agent_spec(integration_id: &str) -> Option<(&'static str, &'static str)> {
    match integration_id {
        "claude" => Some(("claude-code", "Claude Code")),
        "opencode" => Some(("opencode", "OpenCode")),
        "codex" => Some(("codex", "Codex")),
        "cursor" => Some(("cursor", "Cursor")),
        // The replay-eval runner's own identity: its calls may carry an attempt tag
        // (`x-nasiko-eval-attempt`), which the router keeps for this integration only.
        "eval" => Some(("nasiko-eval", "Nasiko Eval")),
        _ => None,
    }
}

pub(crate) fn coding_agent_name(username: &str, base_name: &str) -> Option<String> {
    let mut normalized = String::new();
    let mut pending_separator = false;
    for character in username.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            if pending_separator && !normalized.is_empty() {
                normalized.push('-');
            }
            normalized.push(character);
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }
    (!normalized.is_empty()).then(|| format!("{normalized}-{base_name}"))
}

#[utoipa::path(
    post,
    path = "/api/agents/coding-integrations",
    tag = "catalog",
    request_body = RegisterCodingAgentRequest,
    responses(
        (status = 200, description = "Existing coding-agent registration", body = RegisterCodingAgentResponse),
        (status = 201, description = "Coding-agent registration created", body = RegisterCodingAgentResponse),
        (status = 409, description = "Canonical name or integration identity conflict"),
    ),
)]
pub(crate) async fn register_coding_agent(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<RegisterCodingAgentRequest>,
) -> impl IntoResponse {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(error) => return error.into_response(),
    };
    let integration_id = body.integration_id.trim();
    let Some((base_name, display_name)) = coding_agent_spec(integration_id) else {
        return (
            StatusCode::BAD_REQUEST,
            "unsupported coding-agent integration",
        )
            .into_response();
    };
    let profile =
        sqlx::query_as::<_, (String, String)>("SELECT username, email FROM users WHERE id = $1")
            .bind(owner_id)
            .fetch_optional(&state.db)
            .await;
    let (username, email) = match profile {
        Ok(Some(profile)) => profile,
        Ok(None) => return StatusCode::UNAUTHORIZED.into_response(),
        Err(error) => {
            tracing::error!(%error, %owner_id, "coding-agent profile lookup failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let Some(name) = coding_agent_name(&username, base_name) else {
        return (
            StatusCode::CONFLICT,
            "account username cannot form an agent name",
        )
            .into_response();
    };
    let label = format!("{display_name} ({email})");
    let description = format!("Local {display_name} sessions and LLM traffic managed by Nasiko");
    let metadata = serde_json::json!({
        "source": "nasiko-cli-integration",
        "integration_id": integration_id,
    });

    #[derive(sqlx::FromRow)]
    struct RegistrationRow {
        id: Uuid,
        name: String,
        owner_id: Uuid,
        coding_agent_integration_id: Option<String>,
    }

    let inserted = sqlx::query_as::<_, RegistrationRow>(
        r#"INSERT INTO agents
               (name, display_name, description, owner_id, tags, metadata,
                coding_agent_integration_id)
           VALUES ($1, $2, $3, $4, $5, $6, $7)
           ON CONFLICT DO NOTHING
           RETURNING id, name, owner_id, coding_agent_integration_id"#,
    )
    .bind(&name)
    .bind(&label)
    .bind(&description)
    .bind(owner_id)
    .bind(vec!["local", "coding-agent"])
    .bind(metadata)
    .bind(integration_id)
    .fetch_optional(&state.db)
    .await;

    let (row, created) = match inserted {
        Ok(Some(row)) => (row, true),
        Ok(None) => {
            let existing = sqlx::query_as::<_, RegistrationRow>(
                r#"SELECT id, name, owner_id, coding_agent_integration_id
                   FROM agents
                   WHERE owner_id = $1 AND name = $2 AND deleted_at IS NULL"#,
            )
            .bind(owner_id)
            .bind(&name)
            .fetch_optional(&state.db)
            .await;
            match existing {
                Ok(Some(row))
                    if row.coding_agent_integration_id.as_deref() == Some(integration_id) =>
                {
                    (row, false)
                }
                Ok(Some(_)) => {
                    return (
                        StatusCode::CONFLICT,
                        "agent name is already used by an unrelated agent",
                    )
                        .into_response();
                }
                Ok(None) => {
                    return (
                        StatusCode::CONFLICT,
                        "coding-agent integration is already registered under another name",
                    )
                        .into_response();
                }
                Err(error) => {
                    tracing::error!(%error, %owner_id, %name, "coding-agent conflict lookup failed");
                    return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                }
            }
        }
        Err(error) => {
            tracing::error!(%error, %owner_id, %name, "coding-agent registration failed");
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };

    let Some(coding_agent_integration_id) = row.coding_agent_integration_id else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    (
        if created {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        },
        Json(RegisterCodingAgentResponse {
            id: row.id,
            name: row.name,
            owner_id: row.owner_id,
            coding_agent_integration_id,
            created,
        }),
    )
        .into_response()
}

/// WHERE-clause fragment implementing the baseline catalog access predicate —
/// owner ∪ public ∪ user-grant — used to scope the `list`/`by_skill`/`search`
/// listing endpoints so a discoverable agent (public, or shared to the caller via
/// a user grant) actually shows up in listings rather than only being fetchable
/// directly by id via `get_one` (which uses `crate::acl::can_access_agent`) (CAT-3).
///
/// Mirrors the OSS `AuthServiceImpl::can_access_agent` SQL (oss/auth/src/service.rs).
///
/// `user_bind` is the positional bind parameter carrying the caller's user id as
/// `Option<Uuid>` — `NULL` short-circuits the whole predicate to "match everything",
/// which is how each call site already encodes the superuser bypass (see
/// `owner_filter` at each call site: `None` for superusers, `Some(user_id)`
/// otherwise). `table_ref` is however the `agents` table is referenced at the call
/// site (bare table name or a query alias) and must resolve unambiguously from
/// within the correlated `EXISTS` subquery.
///
/// `org_bind` carries the ids of agents reachable through an org-hierarchy grant
/// (`team`/`department`/`organization`), as resolved by
/// `AuthService::org_granted_agent_ids`. `EeAuthService::can_access_agent`
/// (the EE auth service) grants access via team/department membership by joining on
/// `users.team_id` / `users.department_id` — columns that only exist after the EE
/// `1002_org_hierarchy` migration. This file is compiled into and shared by both
/// the OSS and EE server binaries (the EE server wraps this crate's router rather
/// than forking it — see `nasiko_server::build_app_with_user_router`), so a single
/// static SQL string here cannot reference those EE-only columns; the trait
/// resolves them per edition and hands back plain ids instead, which is what
/// closes the gap this comment used to describe. OSS returns an empty list, so
/// the extra disjunct never matches there.
///
/// A soft-deleted agent matches for nobody, the superuser included: `DELETE /api/agents/{id}`
/// leaves the row in place for history, so a listing that relied on each call site to add its
/// own `deleted_at IS NULL` (`search` and `by_skill` did not) kept offering a removed agent.
///
/// Neither grant disjunct reaches a harness agent (`nasiko_auth::sharing`): a
/// non-superuser sees one only as its owner, or when it is public (the platform's
/// catalog rows).
///
/// `manages` (the caller passes [`crate::acl::manages_all`]) adds every agent the caller may
/// manage as a workspace manager ([`crate::acl::workspace_reach_sql`]).
pub(crate) fn agent_access_predicate(
    user_bind: &str,
    org_bind: &str,
    table_ref: &str,
    manages: bool,
) -> String {
    let grants_reach = nasiko_auth::sharing::grants_reach_sql(table_ref);
    let managed = if manages {
        format!("OR {}", crate::acl::workspace_reach_sql(table_ref))
    } else {
        String::new()
    };
    format!(
        r#"({table_ref}.deleted_at IS NULL
           AND ({user_bind}::uuid IS NULL
             OR {table_ref}.owner_id = {user_bind}
             OR {table_ref}.is_public = TRUE
             {managed}
             OR ({grants_reach} AND (
                 {table_ref}.id::text = ANY({org_bind})
                 OR EXISTS (
                     SELECT 1 FROM agent_grants ag
                     WHERE ag.agent_id = {table_ref}.id
                       AND ((ag.grant_type = 'public' AND ag.grantee_id = '*')
                         OR (ag.grant_type = 'user'   AND ag.grantee_id = {user_bind}::text))
                 )))))"#
    )
}

/// The caller's id for scoping purposes, and the agents an org grant opens up.
///
/// `None` is the superuser bypass — [`agent_access_predicate`] short-circuits on
/// it, which is what the helper has always documented but never actually did:
/// every call site passed `Some(user_id)` unconditionally, so an admin saw
/// exactly what a `member` saw.
#[allow(clippy::result_large_err)]
pub(crate) async fn listing_scope(
    state: &AppState,
    claims: &Claims,
) -> Result<ListingScope, Response> {
    if claims.is_superuser {
        return Ok(ListingScope {
            user: None,
            org_granted: Vec::new(),
            manages: true,
        });
    }
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return Err(e.into_response()),
    };
    let identity: nasiko_auth::Identity = claims.clone().into();
    Ok(ListingScope {
        user: Some(user_id),
        org_granted: state.auth.org_granted_agent_ids(&identity).await,
        manages: crate::acl::manages_all(state, claims).await,
    })
}

pub(crate) struct ListingScope {
    pub(crate) user: Option<Uuid>,
    pub(crate) org_granted: Vec<String>,
    /// The caller also sees every agent they may manage ([`agent_access_predicate`]).
    pub(crate) manages: bool,
}

#[derive(Deserialize, IntoParams)]
pub(crate) struct BySkillQuery {
    /// Skill tag to match (case-insensitive).
    tag: String,
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

/// Discover agents that have a skill tagged `tag`. Access-scoped like `list`
/// (superuser → all; otherwise owner ∪ public ∪ user-grant — see
/// `agent_access_predicate`). Uses the GIN `idx_agent_skills_tags` via the `@>`
/// containment operator and `EXISTS` (no join fan-out / DISTINCT).
#[utoipa::path(
    get,
    path = "/api/agents/by-skill",
    tag = "catalog",
    params(BySkillQuery),
    responses(
        (status = 200, description = "Agents with a matching skill tag", body = [AgentSummary]),
        (status = 400, description = "Missing or empty `tag`"),
    ),
)]
pub(crate) async fn by_skill(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<BySkillQuery>,
) -> impl IntoResponse {
    let tag = q.tag.trim();
    if tag.is_empty() {
        return (StatusCode::BAD_REQUEST, "tag is required").into_response();
    }
    let limit = q.limit.clamp(1, 100);
    let offset = q.offset.max(0);

    let scope = match listing_scope(&state, &claims).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    // Normalise to lowercase before the GIN containment check.  Tags are
    // stored lowercase after migration 014, so this ensures the query matches
    // even if the caller passes "Data-Pipeline" instead of "data-pipeline".
    let tag_lower = tag.to_lowercase();

    let sql = format!(
        r#"SELECT a.id, a.name, a.display_name, a.description, a.url, a.icon_url,
                  a.version, a.status, a.tags, a.created_at
           FROM agents a
           WHERE ({access})
             AND (NOT a.is_internal OR a.listed)
             AND EXISTS (
                 SELECT 1 FROM agent_skills s
                 WHERE s.agent_id = a.id AND s.tags @> ARRAY[$1]::text[]
             )
           ORDER BY a.created_at DESC
           LIMIT $2 OFFSET $3"#,
        access = agent_access_predicate("$4", "$5", "a", scope.manages)
    );

    let result = sqlx::query_as::<_, AgentSummary>(&sql)
        .bind(&tag_lower)
        .bind(limit)
        .bind(offset)
        .bind(scope.user)
        .bind(&scope.org_granted)
        .fetch_all(&state.db)
        .await;

    match result {
        Ok(list) => Json(list).into_response(),
        Err(e) => {
            tracing::error!(%e, "by_skill: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

/// Register a new agent in the catalog.
#[utoipa::path(
    post,
    path = "/api/agents",
    tag = "catalog",
    request_body = CreateAgent,
    responses(
        (status = 201, description = "Agent registered", body = Agent),
        (status = 409, description = "An agent with this name already exists"),
    ),
)]
pub(crate) async fn create(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<CreateAgent>,
) -> impl IntoResponse {
    let caps = body.capabilities.unwrap_or(serde_json::json!({
        "streaming": false,
        "pushNotifications": false,
        "stateTransitionHistory": false,
        "chat_agent": false
    }));
    let skills_vec = body.skills.unwrap_or_default();
    // Normalise tags to lowercase at write time for consistent GIN lookup.
    let mut tags: Vec<String> = body
        .tags
        .unwrap_or_default()
        .into_iter()
        .map(|t| t.to_lowercase())
        .collect();
    // Merge unique tags declared on each skill into the agent's tag set.
    // `seen` gives O(1) membership checks so the merge is O(n) overall instead of
    // O(n·m) from repeated `Vec::contains` scans; `tags` still gets pushed in
    // original encounter order.
    let mut seen: HashSet<String> = tags.iter().cloned().collect();
    for skill in &skills_vec {
        for tag in &skill.tags {
            let tag_lower = tag.to_lowercase();
            if seen.insert(tag_lower.clone()) {
                tags.push(tag_lower);
            }
        }
    }
    let skills = serde_json::to_value(&skills_vec).unwrap_or_default();
    // The card decides whether this agent is offered the minimal-code ladder at all, so it may as
    // well decide the starting position too: an agent registered with coding skills comes up with
    // the ladder on. Reversible from the Settings switch, and scoped to *registration* on purpose —
    // nothing here rewrites an existing agent, whose owner may have turned it off deliberately.
    //
    // `has_coding_skills` rather than a local predicate: the dispatch-time gate
    // (`a2a_dispatch.rs`) calls the same function, and the two disagreeing is precisely the drift
    // that produced the `/code/i`-vs-`ILIKE '%code%'` bug this helper was extracted to fix.
    let minimal_code_enabled = super::models::has_coding_skills(&skills_vec);
    let meta = body.metadata.unwrap_or(serde_json::json!({}));
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Validate the workload kind at the edge so a bad value is a clean 400 rather
    // than a database CHECK violation. Omitted = `agent` (every existing on-ramp
    // and caller is unaffected).
    let workload_kind = match body.workload_kind.as_deref() {
        None => nasiko_runtime::WorkloadKind::Agent,
        Some(raw) => match nasiko_runtime::WorkloadKind::from_db_str(raw) {
            Some(kind) => kind,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    "workload_kind must be one of: agent, mcp_connector, acp_coding_agent",
                )
                    .into_response();
            }
        },
    };

    // Canonicalize and validate the image reference before storing - fixes R-123
    let validated_image = if let Some(ref image) = body.image {
        match crate::agents::canonicalize_and_validate_image_ref(
            &state.db,
            &state.config.agent_image_registry,
            &state.config.agent_image_registry_aliases,
            image,
            owner_id,
            claims.is_superuser,
        )
        .await
        {
            Ok(img) => Some(img),
            Err((code, msg)) => return (code, msg).into_response(),
        }
    } else {
        None
    };

    let platform_deployed = body.image.as_deref().is_some_and(|i| !i.is_empty());
    let url = match agent_url_to_store(&state, body.url.as_deref(), platform_deployed).await {
        Ok(url) => url,
        Err(refused) => return refused,
    };

    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(%e, "create agent: begin tx");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
        }
    };

    if let Err(refusal) = state
        .agent_admission
        .admit(&mut tx, owner_id, &body.name)
        .await
    {
        return refusal.into_response();
    }

    let result = sqlx
        ::query_as::<_, Agent>(
            r#"INSERT INTO agents (name, display_name, description, owner_id, url, icon_url, version, documentation_url, capabilities, skills, tags, metadata, image, minimal_code_enabled, workload_kind, hitl_enabled, status)
           VALUES ($1, $2, $3, $4, $5, $6, COALESCE($7, '1.0.0'), $8, $9, $10, $11, $12, $13, $14, $15, COALESCE($16, false), CASE WHEN COALESCE($5, '') <> '' AND COALESCE($13, '') = '' THEN 'running' ELSE 'registered' END)
           RETURNING *"#
        )
        .bind(&body.name)
        .bind(&body.display_name)
        .bind(&body.description)
        .bind(owner_id)
        .bind(&url)
        .bind(&body.icon_url)
        .bind(&body.version)
        .bind(&body.documentation_url)
        .bind(caps)
        .bind(skills)
        .bind(&tags)
        .bind(meta)
        .bind(&validated_image)
        .bind(minimal_code_enabled)
        .bind(workload_kind.as_db_str())
        .bind(body.hitl_enabled)
        .fetch_one(&mut *tx).await;

    let agent = match result {
        Ok(a) => a,
        Err(e) => {
            let is_conflict = e
                .as_database_error()
                .and_then(|d| d.code())
                .map(|c| c == "23505")
                .unwrap_or(false);
            if is_conflict {
                return (StatusCode::CONFLICT, "agent name already exists").into_response();
            }
            tracing::error!(%e, "create agent: insert failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
        }
    };

    // Sync the normalized skills projection atomically with the agent row.
    if let Err(e) = super::skills::sync_agent_skills(&mut tx, agent.id, &agent.skills.0).await {
        tracing::error!(%e, agent_id = %agent.id, "create agent: sync skills failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
    }

    // Seed the version history with this agent's starting version. Without
    // this, `push`/`deploy`-registered agents have zero rows in
    // `agent_versions` until their first `reupload` — which then has nothing
    // active to archive, so `rollback` has no eligible target until a
    // *second* reupload. `nasiko upload`'s build pipeline seeds its own row
    // separately (`agents/upload.rs`, `build/routes.rs`) once the build
    // completes; this covers the `push`/`deploy` path, which registers
    // before any build job exists.
    //
    // Skipped when the version isn't a plain `x.y.z` — the `agents.version`
    // column itself stays free-form (some callers rely on creating an agent
    // with a legacy/non-semver version and then getting a clear error from a
    // later explicit-version-required update, rather than being blocked at
    // creation), but `agent_versions` history must never carry that free-form
    // text, which is the actual bug this seeding step must not reintroduce.
    if crate::agents::versions::parse_plain_version(&agent.version).is_some()
        && let Err(e) = sqlx::query(
            "INSERT INTO agent_versions (agent_id, version, image_tag, is_active, status) \
             VALUES ($1, $2, $3, true, 'active')",
        )
        .bind(agent.id)
        .bind(&agent.version)
        .bind(agent.image.clone().unwrap_or_default())
        .execute(&mut *tx)
        .await
    {
        tracing::error!(%e, agent_id = %agent.id, "create agent: seed initial version failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
    }

    if let Err(e) = tx.commit().await {
        tracing::error!(%e, "create agent: commit failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
    }

    // `nasiko push` registers its image here, already in the platform's registry. The check runs
    // in the background; an image on another host gets no report. The deploy is a later request.
    if let Some(image) = agent.image.as_deref().filter(|image| !image.is_empty()) {
        use crate::agents::xray_image::{ImageAt, ImageCheck, spawn_image_check};
        let check = ImageCheck {
            agent_id: agent.id,
            actor_id: Some(owner_id),
            way_in: crate::agents::xray::WayIn::Push,
            image: ImageAt::Platform(image.to_string()),
            caller_env_names: Vec::new(),
            ports: Vec::new(),
        };
        spawn_image_check(&state, check, None);
    }

    (StatusCode::CREATED, Json(agent)).into_response()
}

#[derive(Deserialize, IntoParams)]
pub(crate) struct ListQuery {
    owner: Option<Uuid>,
    status: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}
fn default_limit() -> i64 {
    50
}

/// The response header carrying how many agents a listing matches across all its pages. The
/// conventions put a list's `total_count` in its envelope (`oss/docs/API_CONVENTIONS.md`,
/// section 1); this list predates the envelope and its body stays the bare array every client
/// reads, so the count rides a header instead. A page shorter than `limit` is still the last one.
pub const TOTAL_COUNT_HEADER: &str = "x-total-count";

/// `response` with [`TOTAL_COUNT_HEADER`] set to `total`: the full filtered count, never the size
/// of the page. Counted by its own statement, so a write between the two can leave it one off the
/// rows; a client pages by short page, not by the total.
pub fn with_total_count(mut response: Response, total: i64) -> Response {
    response.headers_mut().insert(
        axum::http::HeaderName::from_static(TOTAL_COUNT_HEADER),
        axum::http::HeaderValue::from(total),
    );
    response
}

/// List agents visible to the caller (superuser → all; otherwise owner ∪
/// public ∪ user-grant — see `agent_access_predicate`).
#[utoipa::path(
    get,
    path = "/api/agents",
    tag = "catalog",
    params(ListQuery),
    responses(
        (status = 200, description = "One page of the agents visible to the caller", body = [Agent],
            headers(("x-total-count" = i64, description = "How many agents match across all pages"))),
    ),
)]
pub(crate) async fn list(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<ListQuery>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    let manages = crate::acl::manages_all(&state, &claims).await;
    let scope = ListScope::of(&state, user_id, claims.is_superuser, manages).await;
    let status = q.status.as_deref();
    let page = scope.page(&state, q.owner, status, q.limit, q.offset);
    let total = scope.count(&state, q.owner, status);
    match tokio::try_join!(page, total) {
        Ok((list, total)) => with_total_count(Json(list).into_response(), total),
        Err(e) => {
            tracing::error!(%e, "list agents: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

pub async fn list_agents(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    owner: Option<Uuid>,
    status: Option<&str>,
    limit: i64,
    offset: i64,
) -> Result<Vec<Agent>, sqlx::Error> {
    ListScope::of(state, user_id, is_superuser, false)
        .await
        .page(state, owner, status, limit, offset)
        .await
}

/// How many agents [`list_agents`] matches across every page, under the same scope and filter.
pub async fn count_agents(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    owner: Option<Uuid>,
    status: Option<&str>,
) -> Result<i64, sqlx::Error> {
    ListScope::of(state, user_id, is_superuser, false)
        .await
        .count(state, owner, status)
        .await
}

/// Which agents a listing may show: every agent for a superuser, otherwise the caller's own, the
/// public ones, those granted to them and, with `manages`, those they may manage
/// (`agent_access_predicate`).
struct ListScope {
    user: Option<Uuid>,
    org_granted: Vec<String>,
    manages: bool,
}

impl ListScope {
    async fn of(state: &AppState, user_id: Uuid, is_superuser: bool, manages: bool) -> Self {
        if is_superuser {
            return Self {
                user: None,
                org_granted: Vec::new(),
                manages: true,
            };
        }
        let identity = nasiko_auth::Identity {
            user_id: user_id.to_string(),
            username: String::new(),
            is_superuser: false,
        };
        Self {
            user: Some(user_id),
            org_granted: state.auth.org_granted_agent_ids(&identity).await,
            manages,
        }
    }

    /// The listing's `FROM ... WHERE`: `$1` owner, `$2` status, `$3` caller, `$4` org grants.
    fn filter(&self) -> String {
        format!(
            r#"FROM agents
               WHERE deleted_at IS NULL
                 AND (NOT is_internal OR listed)
                 AND ($1::uuid IS NULL OR owner_id = $1)
                 AND ({access})
                 AND ($2::text IS NULL OR status = $2)"#,
            access = agent_access_predicate("$3", "$4", "agents", self.manages)
        )
    }

    async fn page(
        &self,
        state: &AppState,
        owner: Option<Uuid>,
        status: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<Agent>, sqlx::Error> {
        let sql = format!(
            "SELECT * {} ORDER BY created_at DESC LIMIT $5 OFFSET $6",
            self.filter()
        );
        let mut agents = sqlx::query_as::<_, Agent>(&sql)
            .bind(owner)
            .bind(status)
            .bind(self.user)
            .bind(&self.org_granted)
            .bind(limit.clamp(1, 100))
            .bind(offset.max(0))
            .fetch_all(&state.db)
            .await?;
        reconcile_running_status(state, &mut agents).await;
        Ok(agents)
    }

    async fn count(
        &self,
        state: &AppState,
        owner: Option<Uuid>,
        status: Option<&str>,
    ) -> Result<i64, sqlx::Error> {
        let sql = format!("SELECT count(*) {}", self.filter());
        sqlx::query_scalar(&sql)
            .bind(owner)
            .bind(status)
            .bind(self.user)
            .bind(&self.org_granted)
            .fetch_one(&state.db)
            .await
    }
}

/// A container that crashed after its last deploy/restart call still reads
/// `status = 'running'` from the DB — nothing rewrites that column on its own
/// for Docker-backed agents (the EE crash guardian only reconciles K8s
/// deployments). Cheap enough to check on every list call: `nasiko ps`-sized
/// fleets are small, and `runtime.status()` is a single local Docker API call
/// per agent. Read-only override on the response, not persisted — avoids
/// racing the crash guardian's own DB writes on K8s, and a stale read here is
/// harmless where a stale write would linger.
///
/// Public so a build that serves this listing with its own handler applies the
/// same override; otherwise its list shows a stopped agent as running.
pub async fn reconcile_running_status(state: &AppState, agents: &mut [Agent]) {
    for agent in agents.iter_mut() {
        if let Some(live) = live_status(state, agent.id, &agent.status).await {
            agent.status = live;
        }
    }
}

/// The runtime's own word on a row that reads `running`, when it disagrees: `crashed`, `failed`
/// or `stopped`. `None` keeps the stored status (not running, agreed, or the runtime didn't
/// answer). The Overview's estate reads it too, so the map and the catalog never disagree.
pub(crate) async fn live_status(state: &AppState, agent_id: Uuid, status: &str) -> Option<String> {
    if status != "running" {
        return None;
    }
    let container = ContainerId::from_uuid(agent_id);
    // A serving agent is running: `is_serving` is answered from the runtime's own view (the
    // Kubernetes pod watch) where `status` asks the cluster's API, once per agent per listing.
    // Only an agent that isn't serving pays for the full `status`.
    if state.runtime.is_serving(&container).await.unwrap_or(false) {
        return None;
    }
    let live = state.runtime.status(&container).await.ok()?;
    use nasiko_runtime::RuntimeState;
    matches!(
        live.state,
        RuntimeState::Crashed | RuntimeState::Failed | RuntimeState::Stopped
    )
    .then(|| live.state.to_string())
}

#[derive(Serialize, ToSchema)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentDetailResponse {
    id: Uuid,
    name: String,
    #[serde(rename = "display_name")]
    display_name: Option<String>,
    /// Owner's user UUID — lets the UI label the owner row in grant lists.
    #[serde(rename = "owner_id")]
    owner_id: Uuid,
    /// True when the caller may manage this agent (`crate::acl::can_manage_agent`,
    /// the predicate the mutating routes enforce).
    #[serde(rename = "can_manage")]
    can_manage: bool,
    /// True when the caller may change the agent's code (`crate::acl::can_change_agent_code`).
    #[serde(rename = "can_change_code")]
    can_change_code: bool,
    /// True when the caller may call the agent (`crate::acl::can_access_agent`).
    #[serde(rename = "can_invoke")]
    can_invoke: bool,
    #[serde(rename = "is_coding_agent")]
    is_coding_agent: bool,
    #[serde(rename = "coding_agent_integration_id")]
    coding_agent_integration_id: Option<String>,
    /// Per-agent payload-compression opt-in. The Settings toggle renders from this, so a
    /// projection that omits it shows the switch off however the column reads.
    #[serde(rename = "compress_enabled")]
    compress_enabled: bool,
    /// Drives the control plane's minimal-code ladder injection at A2A dispatch
    /// time (a2a_dispatch.rs). Same reasoning as compress_enabled above — omit
    /// it here and the Settings toggle shows off regardless of the real value.
    #[serde(rename = "minimal_code_enabled")]
    minimal_code_enabled: bool,
    /// Whether this coding agent gates its tool use behind human approval
    /// (NAS-842). Served so a client can show and toggle the current state.
    #[serde(rename = "hitl_enabled")]
    hitl_enabled: bool,
    /// The owner's parking choice: `auto` (parked when idle, woken by the next call) or
    /// `resident` (always on). The Settings choice renders from this, for the reason
    /// compress_enabled gives above.
    #[serde(rename = "parking_policy")]
    parking_policy: String,
    /// The highest session mode an administrator allows on this agent (`plan`, `ask`,
    /// `auto_edit` or `auto`); `null` is no cap.
    #[serde(rename = "max_session_mode")]
    max_session_mode: Option<String>,
    /// Whether this agent's owner may choose `resident` and have it kept always on
    /// (`AgentScaling::offers_resident_to`). `false` where their framework agents are parked when
    /// idle whatever they chose, so the UI shows the choice unavailable instead of offering one
    /// that has no effect.
    #[serde(rename = "resident_available")]
    resident_available: bool,
    /// What runs the agent: `agent`, `mcp_connector`, `acp_coding_agent` or `harness` (a user's own
    /// harness agent, which runs their coding sessions and is never shared).
    #[serde(rename = "workload_kind")]
    workload_kind: String,
    /// A harness agent's harness: an id from `GET /api/harnesses`, what `POST /api/sessions`
    /// takes. `None` for every other agent.
    #[serde(rename = "harness_id")]
    harness_id: Option<String>,
    /// Whether this agent's card reads as code work, and so should be offered minimal-code
    /// mode at all. Served rather than re-derived in the browser: the settings page used to
    /// run its own `/code/i` over the skills, mirroring a Postgres `ILIKE '%code%'` in the
    /// dispatch path, and the two could disagree — which is exactly what happened, since both
    /// missed `coding` (no "code" in it) while matching `encode`.
    #[serde(rename = "has_coding_skills")]
    has_coding_skills: bool,
    /// Owner-writable bag, and the home of `features.*` — the flags
    /// `AppState::agent_env` turns into `NASIKO_<KEY>` on the container.
    ///
    /// Third occurrence of the same trap the two fields above warn about, and the worst of
    /// them: the Settings feature switches render from `metadata.features`, and the UI builds
    /// its `PUT` body by spreading the value it read back. Omitted here it was always
    /// `undefined`, so every switch showed off however the column read *and* each save
    /// replaced the whole column with just the one feature it was toggling.
    metadata: serde_json::Value,
    status: String,
    version: String,
    description: String,
    url: String,
    preferred_transport: String,
    protocol_version: String,
    provider: Option<serde_json::Value>,
    icon_url: Option<String>,
    documentation_url: Option<String>,
    capabilities: serde_json::Value,
    security_schemes: serde_json::Value,
    security: Vec<serde_json::Value>,
    default_input_modes: Vec<String>,
    default_output_modes: Vec<String>,
    skills: Vec<serde_json::Value>,
    tags: Vec<String>,
    supports_authenticated_extended_card: bool,
    signatures: Vec<serde_json::Value>,
    additional_interfaces: Option<serde_json::Value>,
    #[serde(rename = "created_at")]
    created_at: DateTime<Utc>,
    #[serde(rename = "updated_at")]
    updated_at: DateTime<Utc>,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct SingleResponse {
    data: AgentDetailResponse,
    status_code: u16,
    message: String,
}

/// Fetch a single agent by UUID or name, rendered as an A2A AgentCard-shaped envelope.
#[utoipa::path(
    get,
    path = "/api/agents/{id}",
    tag = "catalog",
    params(
        ("id" = String, Path, description = "Agent UUID or name"),
    ),
    responses(
        (status = 200, description = "Agent card", body = SingleResponse),
        (status = 403, description = "Caller cannot access this agent"),
        (status = 404, description = "No agent with this id/name"),
    ),
)]
pub(crate) async fn get_one(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> impl IntoResponse {
    // Soft-deleted agents must not resolve here: the `(owner_id, name)` uniqueness
    // constraint is a partial index scoped to `deleted_at IS NULL`
    // (`agents_owner_name_active_uniq`, oss/migrations/0001_schema.sql) — the schema's
    // own intent is that a deleted agent's name is free for a fresh row to reuse.
    // Without this filter, a caller redeploying under a previously-deleted name (e.g.
    // `nasiko deploy` re-checking "does this name already exist") found the old
    // deleted row instead of getting a clean "not found", updated it in place, and
    // left it permanently invisible to `nasiko ps`/`rm` (which do filter deleted_at)
    // even though its container was genuinely running again.
    let result = match id.parse::<Uuid>() {
        Ok(uuid) => {
            sqlx::query_as::<_, Agent>("SELECT * FROM agents WHERE id = $1 AND deleted_at IS NULL")
                .bind(uuid)
                .fetch_optional(&state.db)
                .await
        }
        Err(_) => {
            sqlx::query_as::<_, Agent>(
                "SELECT * FROM agents WHERE name = $1 AND deleted_at IS NULL",
            )
            .bind(&id)
            .fetch_optional(&state.db)
            .await
        }
    };

    let agent = match result {
        Ok(Some(a)) => a,
        Ok(None) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            tracing::error!(%e, "get_one: db error");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let can_invoke = crate::acl::can_access_agent(&state, &claims, agent.id).await;
    let can_manage = crate::acl::can_manage_agent(&state, &claims, agent.id).await;
    if !can_invoke && !can_manage {
        return StatusCode::FORBIDDEN.into_response();
    }
    let can_change_code =
        can_manage && crate::acl::can_change_agent_code(&state, &claims, agent.id).await;
    // Columns the shared `Agent` row does not carry, so every query mapping into it keeps working.
    let (coding_agent_integration_id, parking_policy, max_session_mode) =
        match sqlx::query_as::<_, (Option<String>, String, Option<String>)>(
            "SELECT coding_agent_integration_id, parking_policy, max_session_mode \
             FROM agents WHERE id = $1",
        )
        .bind(agent.id)
        .fetch_one(&state.db)
        .await
        {
            Ok(value) => value,
            Err(error) => {
                tracing::error!(%error, agent_id = %agent.id, "agent detail columns lookup failed");
                return StatusCode::INTERNAL_SERVER_ERROR.into_response();
            }
        };

    let skills: Vec<serde_json::Value> = agent
        .skills
        .0
        .iter()
        .map(|s| serde_json::to_value(s).unwrap_or_default())
        .collect();

    let data = AgentDetailResponse {
        id: agent.id,
        name: agent.name.clone(),
        display_name: agent.display_name.clone(),
        owner_id: agent.owner_id,
        can_manage,
        can_change_code,
        can_invoke,
        is_coding_agent: coding_agent_integration_id.is_some(),
        coding_agent_integration_id,
        compress_enabled: agent.compress_enabled,
        minimal_code_enabled: agent.minimal_code_enabled,
        hitl_enabled: agent.hitl_enabled,
        parking_policy,
        max_session_mode,
        resident_available: state.agent_scaling.offers_resident_to(agent.owner_id).await,
        workload_kind: agent.workload_kind.clone(),
        harness_id: agent.harness_id.clone(),
        has_coding_skills: super::models::has_coding_skills(&agent.skills),
        metadata: agent.metadata.0.clone(),
        status: agent.status.clone(),
        version: agent.version.clone(),
        description: agent.description.unwrap_or_default(),
        url: format!("/api/agents/{}", agent.id),
        preferred_transport: agent.preferred_transport.clone(),
        protocol_version: agent.protocol_version.clone(),
        provider: None,
        icon_url: agent.icon_url.clone(),
        documentation_url: agent.documentation_url.clone(),
        capabilities: agent.capabilities.0.clone(),
        security_schemes: agent.security_schemes.0.clone(),
        security: vec![],
        default_input_modes: agent.default_input_modes.0.clone(),
        default_output_modes: agent.default_output_modes.0.clone(),
        skills,
        tags: agent.tags.clone(),
        supports_authenticated_extended_card: false,
        signatures: vec![],
        additional_interfaces: None,
        created_at: agent.created_at,
        updated_at: agent.updated_at,
    };

    Json(SingleResponse {
        data,
        status_code: 200,
        message: "Registry retrieved successfully".to_string(),
    })
    .into_response()
}

/// Records a version change if `body` includes a new version. This is what
/// `nasiko deploy`/`push` call on every redeploy, so version history and
/// rollback depend on it running here.
///
/// Runs inside the caller's transaction (`tx`) so the version-history write
/// and the catalog `agents` row update below either both commit or both roll
/// back — otherwise a later failure in the same request (e.g. the skills
/// sync, or the commit itself) would leave a new version active in
/// `agent_versions` while the `agents` row never changed to match.
///
/// Returns `Some(response)` to reject the request (bad/reused version, or a
/// DB error) — the caller should return that immediately. Returns `None` to
/// continue as normal.
async fn record_version_change_if_needed(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    agent_id: Uuid,
    body: &UpdateAgent,
) -> Option<axum::response::Response> {
    let new_version = body.version.as_ref()?;

    let current: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT version, image FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&mut **tx)
            .await
            .ok()
            .flatten();
    let (current_version, current_image) = match current {
        Some((v, img)) => (Some(v), img),
        None => (None, None),
    };

    // Same version, same (or no) image requested: a harmless metadata edit,
    // nothing version-related to do.
    //
    // Same version but a *different* image is not harmless — the caller below
    // still applies `image = COALESCE($13, image)` regardless of what we
    // return here, so silently allowing this would let this version's actual
    // content change while its label stays the same. Reject it instead of
    // skipping, the same way any other reuse of this version is rejected.
    if current_version.as_deref() == Some(new_version.as_str()) {
        let image_changed = match body.image.as_deref() {
            Some(img) => Some(img) != current_image.as_deref(),
            None => false,
        };
        if image_changed {
            return Some(
                (
                    StatusCode::CONFLICT,
                    format!(
                        "version {new_version} already exists for this agent and versions are \
                         immutable — its image cannot change without a new version"
                    ),
                )
                    .into_response(),
            );
        }
        return None;
    }

    // A version-only update (no `image`) must keep the agent's current image —
    // an empty image_tag here would leave this history row's rollback target
    // pointing at no image at all.
    let image_tag = match body.image.as_deref() {
        Some(img) => img,
        None => current_image.as_deref().unwrap_or_default(),
    };
    let version_change = crate::agents::versions::VersionChange {
        agent_id,
        build_id: None,
        version: new_version,
        image_tag,
        changelog: None,
    };
    // `nasiko deploy`/`update` activate the version (default); `nasiko push`
    // sets `activate_version: false` — it only registers an image, so it
    // must not claim to be live or archive whatever's genuinely running.
    let result = if body.activate_version {
        crate::agents::versions::record_version_change_in_tx(tx, version_change).await
    } else {
        crate::agents::versions::record_pushed_version_in_tx(tx, version_change).await
    };
    match result {
        Ok(()) => None,
        Err(crate::agents::versions::VersionChangeError::VersionAlreadyExists(v)) => Some(
            (
                StatusCode::CONFLICT,
                format!("version {v} already exists for this agent — choose a distinct version"),
            )
                .into_response(),
        ),
        Err(e @ crate::agents::versions::VersionChangeError::InvalidVersion(_)) => {
            Some((StatusCode::BAD_REQUEST, e.to_string()).into_response())
        }
        Err(e) => {
            tracing::error!(%e, %agent_id, "update agent: record version change failed");
            Some((StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response())
        }
    }
}

/// The `agents.url` to store for a create or update (NAS-1113).
///
/// The agent proxy, A2A dispatch and MAF forward to this address when the
/// runtime does not know the agent, and relay the reply. A user-chosen
/// address is therefore a way to make the server call anything it can reach,
/// so:
/// - an agent this platform deploys (it has an `image`) gets its address from
///   the deploy, never from the caller: the requested `url` is dropped. The
///   CLI sends its card's `url` (usually `http://localhost:8000/`) on create;
///   it was never the address the agent is reached at.
/// - an agent registered by URL must use `http(s)` and a host that resolves
///   only to public addresses, unless the operator set
///   `AGENT_ALLOW_PRIVATE_URLS`.
///
/// Not covered: a public hostname whose DNS later moves to a private address.
/// That needs a connect-time check on the forwarding clients.
async fn agent_url_to_store(
    state: &AppState,
    requested: Option<&str>,
    platform_deployed: bool,
) -> Result<Option<String>, Response> {
    let Some(requested) = requested.filter(|u| !u.is_empty()) else {
        return Ok(requested.map(str::to_owned));
    };
    if platform_deployed {
        tracing::debug!(%requested, "ignoring url for a platform-deployed agent");
        return Ok(None);
    }
    if state.config.agent_allow_private_urls {
        return Ok(Some(requested.to_owned()));
    }
    match nasiko_mcp_gateway::net::check_public_url(requested).await {
        Ok(()) => Ok(Some(requested.to_owned())),
        Err(reason) => Err((
            StatusCode::BAD_REQUEST,
            format!(
                "agent url refused: {reason}. An agent on a private address needs \
                 AGENT_ALLOW_PRIVATE_URLS=true on the server."
            ),
        )
            .into_response()),
    }
}

/// Whether the agent has an image, i.e. this platform deploys it.
async fn has_image(state: &AppState, id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar("SELECT COALESCE(image, '') <> '' FROM agents WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await
        .map(|has| has.unwrap_or(false))
}

/// A `{"error", "code"}` body (`oss/docs/API_CONVENTIONS.md` §2) for a refusal in this module.
fn coded_error(status: StatusCode, code: &str, message: &str) -> Response {
    (
        status,
        Json(serde_json::json!({ "error": message, "code": code })),
    )
        .into_response()
}

/// The `max_session_mode` an update asks for, validated, or the response that refuses it. `None`
/// (field absent) leaves the stored value alone; `Some(None)` (`null`) clears the cap.
///
/// Only a workspace admin may change the cap, even to the value already stored, or clear it: it
/// limits what the agent's owner can do, so a member who owns the agent cannot lift it.
fn requested_session_cap(
    may_set_cap: bool,
    raw: Option<Option<&str>>,
) -> Result<Option<Option<&'static str>>, Response> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    if !may_set_cap {
        return Err(coded_error(
            StatusCode::FORBIDDEN,
            "forbidden",
            "only a workspace admin can set an agent's session mode cap",
        ));
    }
    let Some(raw) = raw else {
        return Ok(Some(None));
    };
    raw.parse::<nasiko_types::session_mode::SessionMode>()
        .map(|mode| Some(Some(mode.as_str())))
        .map_err(|_| {
            coded_error(
                StatusCode::BAD_REQUEST,
                "unknown_mode",
                "max_session_mode must be one of: plan, ask, auto_edit, auto",
            )
        })
}

/// Update an agent's catalog metadata. Owner-or-superuser only.
#[utoipa::path(
    put,
    path = "/api/agents/{id}",
    tag = "catalog",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    request_body = UpdateAgent,
    responses(
        (status = 200, description = "Updated agent", body = Agent),
        (status = 403, description = "Caller cannot manage this agent, or `code_change_not_allowed`: `image`, `version` or `url` from someone other than the owner or a superuser"),
        (status = 404, description = "No agent with this id"),
    ),
)]
pub(crate) async fn update(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateAgent>,
) -> impl IntoResponse {
    // Mutation → manage reach only (an invoke/public grant must not confer edit).
    let Some(reach) = crate::acl::manage_reach(&state, &claims, id).await else {
        return StatusCode::FORBIDDEN.into_response();
    };
    let changes_code = body.image.is_some() || body.version.is_some() || body.url.is_some();
    if changes_code && reach == crate::acl::ManageReach::Workspace {
        return crate::acl::code_change_not_allowed();
    }

    // Validate workload_kind at the edge (clean 400 vs a DB CHECK violation).
    // `None` leaves the column untouched via the COALESCE below, so a plain
    // metadata edit never clears an agent's coding-agent marking.
    let workload_kind = match body.workload_kind.as_deref() {
        None => None,
        Some(raw) => match nasiko_runtime::WorkloadKind::from_db_str(raw) {
            Some(kind) => Some(kind.as_db_str()),
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    "workload_kind must be one of: agent, mcp_connector, acp_coding_agent",
                )
                    .into_response();
            }
        },
    };

    let url = match body.url.as_deref() {
        None | Some("") => body.url.clone(),
        Some(requested) => {
            let deploys_image =
                body.activate_version && body.image.as_deref().is_some_and(|i| !i.is_empty());
            let platform_deployed = if deploys_image {
                true
            } else {
                match has_image(&state, id).await {
                    Ok(has) => has,
                    Err(e) => {
                        tracing::error!(%e, %id, "update agent: image lookup");
                        return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                            .into_response();
                    }
                }
            };
            match agent_url_to_store(&state, Some(requested), platform_deployed).await {
                Ok(url) => url,
                Err(refused) => return refused,
            }
        }
    };

    let parking_policy = match body.parking_policy.as_deref() {
        None => None,
        Some(raw) => match raw.parse::<crate::agent_scaling::ParkingPolicy>() {
            Ok(policy) => Some(policy.as_str()),
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    "parking_policy must be one of: auto, resident",
                )
                    .into_response();
            }
        },
    };

    let requested_cap = body.max_session_mode.as_ref().map(Option::as_deref);
    let may_set_cap =
        requested_cap.is_some() && crate::auth::rbac::is_workspace_admin(&state, &claims).await;
    let (cap_given, max_session_mode) = match requested_session_cap(may_set_cap, requested_cap) {
        Ok(cap) => (cap.is_some(), cap.flatten()),
        Err(refusal) => return refusal,
    };

    if body.hitl_enabled == Some(true) {
        match crate::sessions::background::refuses_approvals_on(&state.db, id).await {
            Ok(false) => {}
            Ok(true) => {
                return (
                    StatusCode::CONFLICT,
                    Json(serde_json::json!({
                        "code": "background_running",
                        "error": crate::sessions::background::TIGHTENING_REFUSED,
                    })),
                )
                    .into_response();
            }
            Err(e) => {
                tracing::error!(%e, %id, "update agent: background work lookup");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                    .into_response();
            }
        }
    }

    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(%e, "update agent: begin tx");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
        }
    };

    if let Some(resp) = record_version_change_if_needed(&mut tx, id, &body).await {
        return resp;
    }

    let skills_changed = body.skills.is_some();

    // When skills are being updated, merge their tags into the provided tag list so
    // the COALESCE write carries all skill-derived tags alongside any explicit ones.
    // All tags are normalised to lowercase for consistent GIN lookup.
    let merged_tags = if let Some(ref skill_list) = body.skills {
        let mut tags: Vec<String> = body
            .tags
            .clone()
            .unwrap_or_default()
            .into_iter()
            .map(|t| t.to_lowercase())
            .collect();
        // O(n) membership check via HashSet — see the analogous comment in `create`.
        let mut seen: HashSet<String> = tags.iter().cloned().collect();
        for skill in skill_list {
            for tag in &skill.tags {
                let tag_lower = tag.to_lowercase();
                if seen.insert(tag_lower.clone()) {
                    tags.push(tag_lower);
                }
            }
        }
        Some(tags)
    } else {
        body.tags
            .as_ref()
            .map(|ts| ts.iter().map(|t| t.to_lowercase()).collect())
    };

    // `push` (activate_version = false) must not move `agents.version`/`image` —
    // those columns mean "what's currently deployed", and push never deploys
    // anything. Only a real deploy/update advances them.
    let (agent_version, agent_image) = if body.activate_version {
        (body.version.clone(), body.image.clone())
    } else {
        (None, None)
    };

    // Canonicalize and validate image namespace when activating a version - fixes R-123
    let validated_image = if let Some(image) = agent_image {
        // Query owner_id inside the transaction - fixes R-123.reply-2 fail-open
        let owner_id: Uuid = match sqlx::query_scalar("SELECT owner_id FROM agents WHERE id = $1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
        {
            Ok(Some(id)) => id,
            Ok(None) => {
                // Agent not found - should not happen since can_manage_agent passed
                return (StatusCode::NOT_FOUND, "agent not found").into_response();
            }
            Err(e) => {
                tracing::error!(%e, %id, "update agent: owner lookup failed");
                return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error")
                    .into_response();
            }
        };

        match crate::agents::canonicalize_and_validate_image_ref(
            &state.db,
            &state.config.agent_image_registry,
            &state.config.agent_image_registry_aliases,
            &image,
            owner_id,
            claims.is_superuser,
        )
        .await
        {
            Ok(qualified) => Some(qualified),
            Err((code, msg)) => return (code, msg).into_response(),
        }
    } else {
        None
    };

    let result = sqlx::query_as::<_, Agent>(
        r#"UPDATE agents SET
             display_name = COALESCE($2, display_name),
             description = COALESCE($3, description),
             url = COALESCE($4, url),
             icon_url = COALESCE($5, icon_url),
             version = COALESCE($6, version),
             documentation_url = COALESCE($7, documentation_url),
             capabilities = COALESCE($8, capabilities),
             skills = COALESCE($9, skills),
             tags = COALESCE($10, tags),
             metadata = COALESCE($11, metadata),
             status = COALESCE($12, status),
             image = COALESCE($13, image),
             minimal_code_enabled = COALESCE($14, minimal_code_enabled),
             compress_enabled = COALESCE($15, compress_enabled),
             workload_kind = COALESCE($16, workload_kind),
             hitl_enabled = COALESCE($17, hitl_enabled),
             parking_policy = COALESCE($18, parking_policy),
             max_session_mode = CASE WHEN $20 THEN $19 ELSE max_session_mode END,
             updated_at = now()
           WHERE id = $1
           RETURNING *"#,
    )
    .bind(id)
    .bind(&body.display_name)
    .bind(&body.description)
    .bind(&url)
    .bind(&body.icon_url)
    .bind(&agent_version)
    .bind(&body.documentation_url)
    .bind(&body.capabilities)
    .bind(
        body.skills
            .as_ref()
            .and_then(|s| serde_json::to_value(s).ok()),
    )
    .bind(&merged_tags)
    .bind(&body.metadata)
    .bind(&body.status)
    .bind(&validated_image)
    .bind(body.minimal_code_enabled)
    .bind(body.compress_enabled)
    .bind(workload_kind)
    .bind(body.hitl_enabled)
    .bind(parking_policy)
    .bind(max_session_mode)
    .bind(cap_given)
    .fetch_optional(&mut *tx)
    .await;

    let agent = match result {
        Ok(Some(agent)) => agent,
        Ok(None) => {
            return StatusCode::NOT_FOUND.into_response();
        }
        Err(e) => {
            tracing::error!(%e, %id, "update agent: db error");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
        }
    };

    // Only re-sync the skills projection when skills were actually in the request body.
    if skills_changed
        && let Err(e) = super::skills::sync_agent_skills(&mut tx, agent.id, &agent.skills.0).await
    {
        tracing::error!(%e, agent_id = %agent.id, "update agent: sync skills failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response();
    }
    match tx.commit().await {
        Ok(()) => {
            if parking_policy.is_some() {
                state.agent_scaling.parking_policy_changed(agent.id);
            }
            crate::acl::audit_change(
                &state,
                &claims,
                crate::resource_audit::ResourceKind::Agent,
                agent.id,
                Some(agent.owner_id),
                "agent.update",
            )
            .await;
            Json(agent).into_response()
        }
        Err(e) => {
            tracing::error!(%e, "update agent: commit failed");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

#[derive(Serialize, ToSchema)]
pub struct DeletedAgent {
    deleted: bool,
    agent_id: Uuid,
    containers_stopped: usize,
    runtime_errors: Vec<String>,
}

pub enum DeleteAgentOutcome {
    Deleted(DeletedAgent),
    Forbidden,
    NotFound,
    /// A harness agent one of whose sessions a turn is using.
    Busy,
    Error(anyhow::Error),
}

pub async fn delete_agent(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    agent_id: Uuid,
) -> DeleteAgentOutcome {
    let claims = Claims {
        sub: user_id.to_string(),
        username: String::new(),
        is_superuser,
        device_id: None,
    };
    if !crate::acl::can_manage_agent(state, &claims, agent_id).await {
        return DeleteAgentOutcome::Forbidden;
    }
    // A harness agent goes with its sessions, and only its owner deletes it, superusers included:
    // its sessions are the owner's conversations. The user's next session of that harness creates
    // a new one.
    let harness = match crate::sessions::delete::check_harness_agent(state, user_id, agent_id).await
    {
        Ok(AgentSessions::NotHarness) => false,
        Ok(AgentSessions::Idle) => true,
        Ok(AgentSessions::NotOwner) => return DeleteAgentOutcome::Forbidden,
        Ok(AgentSessions::Busy) => return DeleteAgentOutcome::Busy,
        Err(e) => return DeleteAgentOutcome::Error(e),
    };

    // Claim the delete up front: one statement is both the existence check and
    // the mutual exclusion, and it hands back the primary container name needed
    // for teardown.
    //
    // This route soft-deletes, so `deleted_at IS NULL` is what makes a repeat
    // delete 404 instead of re-stamping the row and reporting success forever.
    // Doing it as a single `UPDATE ... RETURNING` rather than SELECT-then-UPDATE
    // also means only the caller that actually flipped `deleted_at` proceeds —
    // two concurrent deletes would otherwise both pass a separate SELECT and
    // both run the whole container teardown below before one of them lost.
    //
    // Teardown therefore runs *after* the row is marked. A runtime failure
    // still leaves the agent deleted, which is the pre-existing behavior: the
    // errors are reported in `runtime_errors` rather than rolling the delete
    // back.
    //
    // The status goes to `stopped` in the same statement. Left at `running` or `parked`, the
    // row still read as live to every query that selects agents by status, so the orchestrator
    // kept offering a deleted agent as a routing candidate (and, once its name was reused,
    // dropped both agents as indistinguishable).
    //
    // The status it had is kept so a harness agent's delete can be undone (below).
    let (name, prior_status, owner_id): (String, String, Uuid) = match sqlx::query_as(
        "UPDATE agents a SET deleted_at = NOW(), status = 'stopped' \
         FROM (SELECT id, status FROM agents WHERE id = $1 AND deleted_at IS NULL FOR UPDATE) prior \
         WHERE a.id = prior.id \
         RETURNING a.name, prior.status, a.owner_id",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(Some(claimed)) => claimed,
        Ok(None) => return DeleteAgentOutcome::NotFound,
        Err(e) => return DeleteAgentOutcome::Error(e.into()),
    };

    // A harness agent's sessions go once the claim has stopped new ones opening. A turn that
    // started since the check above leaves its session, so the claim is undone and the delete
    // refused, as it would have been had the turn started first.
    if harness {
        let refusal = match crate::sessions::delete::delete_sessions_of_harness_agent(
            state, agent_id,
        )
        .await
        {
            Ok(true) => None,
            Ok(false) => Some(DeleteAgentOutcome::Busy),
            Err(e) => Some(DeleteAgentOutcome::Error(e)),
        };
        if let Some(refusal) = refusal {
            undo_delete_claim(state, agent_id, &prior_status).await;
            return refusal;
        }
    }

    // Tombstone the agent's credentials - a destroyed agent's leaked env must not
    // keep authenticating at /api/mcp or the agent state API. Best-effort: the soft
    // delete above already stands (both lookups also refuse a deleted agent), and the
    // gateway's flow-participant check still bounds any residual credential to flows
    // actively routed here.
    if let Err(e) = nasiko_mcp_gateway::agent_tokens::revoke(&state.db, agent_id).await {
        tracing::warn!(%e, %agent_id, "delete agent: gateway token revoke failed");
    }
    if let Err(e) = nasiko_mcp_gateway::agent_tokens::revoke_scoped(
        &state.db,
        agent_id,
        nasiko_mcp_gateway::agent_tokens::TokenScope::State,
    )
    .await
    {
        tracing::warn!(%e, %agent_id, "delete agent: state token revoke failed");
    }

    // Let enterprise-only, agent-keyed state clean itself up (e.g. a reserved name that has no
    // FK a soft delete could cascade through) — see `agent_lifecycle` module docs.
    state.agent_deletion_hook.on_agent_deleted(agent_id).await;

    // Every real deploy path keys the running container on the agent's UUID, never the
    // display name (see build_agent_spec's doc comment) — so the UUID-keyed id must always
    // be tried, not just when an `agent_deployments` row happens to confirm it. Relying
    // solely on that join left agents deployed before this row existed (or never tracked
    // for any other reason) permanently un-removable: the name-keyed guess below found
    // nothing, `destroy` no-op'd successfully, and `nasiko rm` reported success while the
    // real container kept running.
    //
    // Collect distinct K8s workload names from non-stopped deployment rows too — for
    // pre-UUID-keying legacy containers, `k8s_deployment_name` may be the only place the
    // real identifier was recorded. `name` is kept as a last-resort fallback for
    // containers created before UUID-keying existed at all.
    let k8s_names: Vec<String> = sqlx::query_scalar(
        "SELECT DISTINCT k8s_deployment_name FROM agent_deployments
         WHERE agent_id = $1 AND status != 'stopped' AND k8s_deployment_name IS NOT NULL",
    )
    .bind(agent_id)
    .fetch_all(&state.db)
    .await
    .unwrap_or_default();

    let mut containers_to_stop: Vec<String> = vec![agent_id.to_string(), name.clone()];
    for kn in k8s_names {
        if !containers_to_stop.contains(&kn) {
            containers_to_stop.push(kn);
        }
    }

    // Tear down all identified containers before deleting DB records (best-effort).
    let mut containers_stopped = 0usize;
    let mut runtime_errors: Vec<String> = vec![];
    for container_name in &containers_to_stop {
        match state
            .runtime
            .destroy(&ContainerId::new(container_name))
            .await
        {
            Ok(()) => {
                containers_stopped += 1;
            }
            Err(e) => {
                // Absent/already-stopped containers are expected; log but don't fail.
                tracing::debug!(%e, %agent_id, container_name, "delete agent: runtime.destroy — absent or already stopped");
                runtime_errors.push(format!("{container_name}: {e}"));
            }
        }
    }

    // Converge the deployment history on reality, the same agent-wide sweep a stop
    // does (`admin::routes::record_lifecycle_status`). Not gated on `runtime_errors`:
    // the name-keyed fallback above is absent for every UUID-keyed agent, so that list
    // is almost never empty, and nothing of a deleted agent should still claim to run.
    // Left alone, these rows list as `running` forever and EE's crash guardian keeps
    // probing workloads that no longer exist.
    if let Err(e) = sqlx::query(
        "UPDATE agent_deployments SET status = 'stopped', updated_at = now()
         WHERE agent_id = $1 AND status != 'stopped'",
    )
    .bind(agent_id)
    .execute(&state.db)
    .await
    {
        tracing::error!(%e, %agent_id, "delete agent: mark deployments stopped");
    }

    crate::acl::audit_change(
        state,
        &claims,
        crate::resource_audit::ResourceKind::Agent,
        agent_id,
        Some(owner_id),
        "agent.delete",
    )
    .await;

    // The row was already marked by the claiming UPDATE above, so reaching here
    // means this caller owns the delete — nothing left to decide.
    DeleteAgentOutcome::Deleted(DeletedAgent {
        deleted: true,
        agent_id,
        containers_stopped,
        runtime_errors,
    })
}

/// Undo a harness agent's delete claim when its sessions could not all be deleted: nothing of the
/// agent was torn down yet, so clearing `deleted_at` and restoring its status leaves it as it was,
/// short the sessions already deleted. It fails only if the owner opened a session of that harness
/// meanwhile, which created a new agent under the same name; the claimed one then stays deleted.
async fn undo_delete_claim(state: &AppState, agent_id: Uuid, prior_status: &str) {
    let undone = sqlx::query(
        "UPDATE agents SET deleted_at = NULL, status = $2 \
         WHERE id = $1 AND deleted_at IS NOT NULL",
    )
    .bind(agent_id)
    .bind(prior_status)
    .execute(&state.db)
    .await;
    if let Err(e) = undone {
        tracing::error!(%e, %agent_id, "delete agent: could not undo the claim of a harness agent whose sessions were not all deleted");
    }
}

/// Delete an agent and tear down its running containers (best-effort).
/// Owner-or-superuser only; a harness agent owner-only, with all its sessions.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}",
    tag = "catalog",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    responses(
        (status = 200, description = "Deleted", body = DeletedAgent),
        (status = 403, description = "Caller cannot manage this agent (a harness agent: not its owner)"),
        (status = 404, description = "No agent with this id"),
        (status = 409, description = "A harness agent one of whose sessions a turn is using (`session_busy`)"),
    ),
)]
pub(crate) async fn delete(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    match delete_agent(&state, user_id, claims.is_superuser, id).await {
        DeleteAgentOutcome::Deleted(deleted) => (StatusCode::OK, Json(deleted)).into_response(),
        DeleteAgentOutcome::Forbidden => StatusCode::FORBIDDEN.into_response(),
        DeleteAgentOutcome::NotFound => StatusCode::NOT_FOUND.into_response(),
        DeleteAgentOutcome::Busy => (
            StatusCode::CONFLICT,
            Json(serde_json::json!({
                "error": "a turn is running in one of this agent's sessions; stop it first",
                "code": "session_busy",
            })),
        )
            .into_response(),
        DeleteAgentOutcome::Error(e) => {
            tracing::error!(%e, %id, "delete agent: claim soft delete");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

/// List an agent's build/version history.
#[utoipa::path(
    get,
    path = "/api/agents/{id}/versions",
    tag = "catalog",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
    ),
    responses(
        (status = 200, description = "Version history, newest first", body = [AgentVersion]),
        (status = 403, description = "Caller cannot access this agent"),
    ),
)]
pub(crate) async fn list_versions(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> impl IntoResponse {
    if !crate::acl::can_access_agent(&state, &claims, id).await {
        return StatusCode::FORBIDDEN.into_response();
    }

    let result = sqlx::query_as::<_, AgentVersion>(
        "SELECT * FROM agent_versions WHERE agent_id = $1 ORDER BY created_at DESC",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await;

    match result {
        Ok(versions) => Json(serde_json::json!({
            "data": versions,
            "status_code": 200,
            "message": "version history retrieved successfully",
        }))
        .into_response(),
        Err(e) => {
            tracing::error!(%e, agent_id = %id, "list_versions: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

// ── DELETE /agents/{id}/versions/{version} ────────────────────────────────────

/// Delete a specific version record. Rejects deleting the currently active
/// version — roll back to another version first. Owner-or-superuser only.
#[utoipa::path(
    delete,
    path = "/api/agents/{id}/versions/{version}",
    tag = "catalog",
    params(
        ("id" = Uuid, Path, description = "Agent id"),
        ("version" = String, Path, description = "Version tag to delete"),
    ),
    responses(
        (status = 204, description = "Version deleted"),
        (status = 403, description = "Caller cannot manage this agent"),
        (status = 404, description = "No such version"),
        (status = 409, description = "Cannot delete the active version"),
    ),
)]
pub(crate) async fn delete_version(
    State(state): State<AppState>,
    claims: Claims,
    Path((agent_id, version)): Path<(Uuid, String)>,
) -> impl IntoResponse {
    // Deleting a version is destructive — owner-or-superuser only (RUN-9). A public
    // agent's viewer or an invoke-grantee must not be able to delete its versions.
    if !crate::acl::can_manage_agent(&state, &claims, agent_id).await {
        return StatusCode::FORBIDDEN.into_response();
    }

    // Prevent deleting the currently active version.
    let is_active: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agent_versions WHERE agent_id = $1 AND version = $2 AND is_active = true)",
    )
    .bind(agent_id)
    .bind(&version)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);

    if is_active {
        return (
            StatusCode::CONFLICT,
            "cannot delete the active version — rollback first",
        )
            .into_response();
    }

    match sqlx::query("DELETE FROM agent_versions WHERE agent_id = $1 AND version = $2")
        .bind(agent_id)
        .bind(&version)
        .execute(&state.db)
        .await
    {
        Ok(r) if r.rows_affected() > 0 => {
            crate::acl::audit_agent_change(&state, &claims, agent_id, "agent.version.delete").await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(_) => (StatusCode::NOT_FOUND, "version not found").into_response(),
        Err(e) => {
            tracing::error!(%e, %agent_id, %version, "delete_version db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

// ── Scoring helpers ───────────────────────────────────────────────────────────
//
//
//   exact match   → 100.0 * boost
//   prefix match  →  90.0 * boost   (text starts with query)
//   contains      →  70.0 * boost   (query appears anywhere in text)
//   no match      →   0.0
//
// Python takes max() across fields — we use GREATEST() in SQL.
//
// Agent field boosts (from redis_search_service.py lines 289-321):
//   name         → 2.8   (exact=280, prefix=252, contains=196)
//   display_name → 2.4   (exact=240, prefix=216, contains=168)
//   description  → 2.0   (exact=200, prefix=180, contains=140)
//   tag exact    → 95.0  (fixed)
//   tag partial  → 70.0  (fixed)
//
// User field boosts (from redis_search_service.py lines 216-226):
//   username     → 3.0  (exact=300, prefix=270, contains=210)
//   display_name → 2.5  (exact=250, prefix=225, contains=175)
//   email        → 1.5  (exact=150, prefix=135, contains=105)

const AGENT_SCORE_SQL: &str = r#"
    GREATEST(
        CASE
            -- ILIKE $1 is case-insensitive and allows the trigram GIN index to
            -- activate.  lower(col) = lower($1) would defeat the GIN index because
            -- the index expression is 'name', not 'lower(name)'.
            WHEN name ILIKE $1                THEN 280.0
            WHEN name ILIKE $1 || '%'         THEN 252.0
            WHEN name ILIKE '%' || $1 || '%'  THEN 196.0
            ELSE 0.0
        END,
        CASE
            WHEN COALESCE(display_name,'') ILIKE $1                        THEN 240.0
            WHEN COALESCE(display_name,'') ILIKE $1 || '%'                 THEN 216.0
            WHEN COALESCE(display_name,'') ILIKE '%' || $1 || '%'          THEN 168.0
            ELSE 0.0
        END,
        CASE
            WHEN COALESCE(description,'') ILIKE $1                        THEN 200.0
            WHEN COALESCE(description,'') ILIKE $1 || '%'                 THEN 180.0
            WHEN COALESCE(description,'') ILIKE '%' || $1 || '%'          THEN 140.0
            ELSE 0.0
        END,
        CASE
            WHEN EXISTS (
                SELECT 1 FROM unnest(tags) t
                WHERE lower(t) = lower($1)
            ) THEN 95.0
            WHEN EXISTS (
                SELECT 1 FROM unnest(tags) t
                WHERE t ILIKE '%' || $1 || '%'
            ) THEN 70.0
            ELSE 0.0
        END
    )
"#;

const USER_SCORE_SQL: &str = r#"
    GREATEST(
        CASE
            WHEN username ILIKE $1                     THEN 300.0
            WHEN username ILIKE $1 || '%'              THEN 270.0
            WHEN username ILIKE '%' || $1 || '%'       THEN 210.0
            ELSE 0.0
        END,
        CASE
            WHEN COALESCE(display_name,'') ILIKE $1                        THEN 250.0
            WHEN COALESCE(display_name,'') ILIKE $1 || '%'                 THEN 225.0
            WHEN COALESCE(display_name,'') ILIKE '%' || $1 || '%'          THEN 175.0
            ELSE 0.0
        END,
        CASE
            WHEN COALESCE(email,'') ILIKE $1           THEN 150.0
            WHEN COALESCE(email,'') ILIKE $1 || '%'    THEN 135.0
            WHEN COALESCE(email,'') ILIKE '%' || $1 || '%' THEN 105.0
            ELSE 0.0
        END
    )
"#;

/// Escape LIKE/ILIKE wildcards in a user-supplied search term so `%`/`_` can't be
/// injected (a bare `%` collapses the scoring CASEs to match-all). Postgres's
/// default LIKE escape character is backslash, so no `ESCAPE` clause is needed.
fn escape_like(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

// ── /agents/search ────────────────────────────────────────────────────────────

#[derive(Deserialize, IntoParams)]
pub(crate) struct SearchQuery {
    /// Search term, minimum 2 characters.
    q: String,
    #[serde(default = "default_search_limit")]
    limit: i64,
}

/// Default page size for agent search — matches Python's `search_agents(limit=10)`.
/// (The `list` endpoint keeps its own larger default via `default_limit`.)
fn default_search_limit() -> i64 {
    10
}

/// One agent search hit: all agent fields plus its computed relevance `score`.
/// `_total` is the pre-limit match count (window function) — carried per row and
/// hoisted into the response envelope, not serialized on each item.
#[derive(Serialize, ToSchema, sqlx::FromRow)]
pub(crate) struct AgentSearchResult {
    #[serde(flatten)]
    #[sqlx(flatten)]
    agent: Agent,
    #[sqlx(rename = "_score")]
    score: f64,
    #[serde(skip)]
    #[sqlx(rename = "_total")]
    total: i64,
}

/// Agent search envelope — mirrors Python's `{agents, total, max_score}` and the
/// existing `UserSearchResponse` shape so both search surfaces are consistent.
#[derive(Serialize, ToSchema)]
pub(crate) struct AgentSearchResponse {
    agents: Vec<AgentSearchResult>,
    total: i64,
    max_score: f64,
}

/// Agent-only search.  Scoring: GREATEST across (name×2.8, description×2.0, tag score) with tiered
/// exact/prefix/contains scoring.  Minimum query length: 2 chars.
#[utoipa::path(
    get,
    path = "/api/search/agents",
    tag = "catalog",
    params(SearchQuery),
    responses(
        (status = 200, description = "Ranked agent search hits", body = AgentSearchResponse),
        (status = 400, description = "`q` shorter than 2 characters"),
    ),
)]
pub(crate) async fn search(
    State(state): State<AppState>,
    claims: Claims,
    Query(sq): Query<SearchQuery>,
) -> impl IntoResponse {
    let q = sq.q.trim().to_string();
    if q.len() < 2 {
        return (StatusCode::BAD_REQUEST, "q must be at least 2 characters").into_response();
    }

    let scope = match listing_scope(&state, &claims).await {
        Ok(s) => s,
        Err(resp) => return resp,
    };

    // `COUNT(*) OVER()` yields the total match count (post-filter, pre-LIMIT) so
    // the envelope reports `total` without a second query.
    // Cast the score to double precision: the CASE/GREATEST numeric literals make
    // Postgres infer `numeric`, which sqlx cannot decode into f64.
    let sql = format!(
        r#"SELECT *, COUNT(*) OVER() AS _total FROM (
               SELECT *, ({AGENT_SCORE_SQL})::double precision AS _score
               FROM agents
               WHERE ({access})
           ) _s
           WHERE _score > 0
           ORDER BY _score DESC, name ASC
           LIMIT $2"#,
        access = agent_access_predicate("$3", "$4", "agents", scope.manages)
    );

    let result = sqlx::query_as::<_, AgentSearchResult>(&sql)
        .bind(escape_like(&q))
        .bind(sq.limit.clamp(1, 50))
        .bind(scope.user)
        .bind(&scope.org_granted)
        .fetch_all(&state.db)
        .await;

    match result {
        Ok(agents) => {
            // Rows are ORDER BY score DESC → first is the max; total is the shared
            // window count (0 when there are no hits).
            let max_score = agents.first().map(|a| a.score).unwrap_or(0.0);
            let total = agents.first().map(|a| a.total).unwrap_or(0);
            Json(AgentSearchResponse {
                agents,
                total,
                max_score,
            })
            .into_response()
        }
        Err(e) => {
            tracing::error!(%e, "agents search: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

// ── /search/users ─────────────────────────────────────────────────────────────

#[derive(Deserialize, IntoParams)]
pub(crate) struct UserSearchQuery {
    /// Search term, minimum 2 characters.
    q: String,
}

/// User search. Field boosts: username×3.0, display_name×2.5, email×1.5.
/// Scoring: exact (100×boost) > prefix (90×boost) > contains (70×boost).
/// Minimum query length: 2 chars. Sort: score DESC, username ASC.
/// Email is returned only for the caller themself (to prevent enumeration).
#[derive(Serialize, ToSchema)]
pub(crate) struct UserSearchResult {
    id: Uuid,
    username: String,
    display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    role: Option<String>,
    score: f64,
}

/// Internal row from the search query, before filtering email.
#[derive(sqlx::FromRow)]
struct UserSearchRow {
    id: Uuid,
    username: String,
    display_name: String,
    email: String,
    role: Option<String>,
    score: f64,
}

/// Response envelope for `/search/users` — documents the shape of the ad hoc
/// `serde_json::json!` object the handler returns.
#[derive(Serialize, ToSchema)]
pub(crate) struct UserSearchResponse {
    data: Vec<UserSearchResult>,
    query: String,
    total_matches: usize,
    showing: usize,
}

/// Search the user directory. The user directory (usernames + emails) is
/// sensitive (CAT-4), so results are scoped via `AuthService::org_visible_user_ids`
/// — OSS returns `None` (unrestricted, no org hierarchy to scope by); EE
/// restricts non-admin callers to their own department/team, same as the MCP
/// share-target picker (`oss/mcp-gateway`'s `search_share_targets_view`).
/// An exact username or display name gets no way around that scope: where
/// usernames are emails, an exact-match hit would confirm that an address has
/// an account and hand back its id, to a caller who may see nobody else.
#[utoipa::path(
    get,
    path = "/api/search/users",
    tag = "catalog",
    params(UserSearchQuery),
    responses(
        (status = 200, description = "Ranked user search hits (max 50)", body = UserSearchResponse),
        (status = 400, description = "`q` shorter than 2 characters"),
    ),
)]
pub(crate) async fn search_users(
    State(state): State<AppState>,
    claims: Claims,
    Query(sq): Query<UserSearchQuery>,
) -> impl IntoResponse {
    let q = sq.q.trim().to_string();
    if q.len() < 2 {
        return (StatusCode::BAD_REQUEST, "q must be at least 2 characters").into_response();
    }

    let identity: nasiko_auth::Identity = claims.clone().into();
    let visible_ids: Option<Vec<Uuid>> = state
        .auth
        .org_visible_user_ids(&identity)
        .await
        .map(|ids| ids.iter().filter_map(|s| Uuid::parse_str(s).ok()).collect());

    // Escaped term + a hard LIMIT so the endpoint can't be turned into a full-table
    // dump via a wildcard. The extra AND clause: unrestricted (superuser/admin),
    // OR in the caller's visible set.
    let sql = format!(
        r#"SELECT id, username,
                  COALESCE(display_name, username) AS display_name,
                  COALESCE(email, '') AS email,
                  role::text AS role,
                  score
           FROM (
               SELECT id, username, display_name, email, role,
                      ({USER_SCORE_SQL})::double precision AS score
               FROM users
               WHERE deleted_at IS NULL
           ) _s
           WHERE score > 0
             AND ($2::uuid[] IS NULL OR id = ANY($2))
           ORDER BY score DESC, username ASC
           LIMIT 50"#
    );

    let result = sqlx::query_as::<_, UserSearchRow>(&sql)
        .bind(escape_like(&q))
        .bind(&visible_ids)
        .fetch_all(&state.db)
        .await;

    match result {
        Ok(rows) => {
            // Filter email: only return it for the caller themself.
            let caller_id = claims.user_uuid().ok();
            let users: Vec<UserSearchResult> = rows
                .into_iter()
                .map(|row| UserSearchResult {
                    id: row.id,
                    username: row.username,
                    display_name: row.display_name,
                    email: if Some(row.id) == caller_id {
                        Some(row.email)
                    } else {
                        None
                    },
                    role: row.role,
                    score: row.score,
                })
                .collect();

            let total = users.len();
            Json(serde_json::json!({
                "data": users,
                "query": q,
                "total_matches": total,
                "showing": total,
            }))
            .into_response()
        }
        Err(e) => {
            tracing::error!(%e, "search_users: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

// ── GET /registry/user/agents ─────────────────────────────────────────────────

#[derive(Deserialize, IntoParams)]
pub(crate) struct RegistryUserAgentsQuery {
    q: Option<String>,
    status: Option<String>,
    #[serde(default = "default_limit")]
    limit: i64,
    #[serde(default)]
    offset: i64,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct RegistryUserAgentSummary {
    agent_id: Uuid,
    name: String,
    icon_url: Option<String>,
    tags: Vec<String>,
    description: Option<String>,
    owner_id: Uuid,
}

#[derive(Serialize, ToSchema)]
pub(crate) struct RegistryUserAgentsResponse {
    data: Vec<RegistryUserAgentSummary>,
    status_code: u16,
    message: String,
}

/// Returns agents accessible to the current user: owned + public + explicitly granted.
/// Supports optional `?q` (name/description search), `?status`, `?limit`, `?offset`.
/// Superusers see all agents.
#[utoipa::path(
    get,
    path = "/api/registry/user/agents",
    tag = "catalog",
    params(RegistryUserAgentsQuery),
    responses(
        (status = 200, description = "Agents accessible to the caller", body = RegistryUserAgentsResponse),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub(crate) async fn registry_user_agents(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<RegistryUserAgentsQuery>,
) -> impl IntoResponse {
    let user_id: Uuid = match claims.sub.parse() {
        Ok(id) => id,
        Err(_) => return (StatusCode::UNAUTHORIZED, "invalid user id").into_response(),
    };

    let limit = q.limit.clamp(1, 100);
    let offset = q.offset.max(0);

    // All users (including admins) see: owned + public + explicitly granted agents. No grant
    // reaches a harness agent (`nasiko_auth::sharing`).
    let pattern = q.q.as_deref().map(|s| format!("%{}%", s));
    let agents = sqlx::query_as::<_, Agent>(&format!(
        r#"SELECT * FROM agents
           WHERE deleted_at IS NULL
             AND (
               owner_id = $1
               OR is_public = true
               OR ({grants_reach} AND EXISTS (
                   SELECT 1 FROM agent_grants ag
                   WHERE ag.agent_id = agents.id
                     AND ((ag.grant_type = 'public' AND ag.grantee_id = '*')
                       OR (ag.grant_type = 'user'   AND ag.grantee_id = $1::text))
               ))
           )
             AND ($2::text IS NULL OR (name ILIKE $2 OR description ILIKE $2))
             AND ($3::text IS NULL OR status = $3)
           ORDER BY created_at DESC
           LIMIT $4 OFFSET $5"#,
        grants_reach = nasiko_auth::sharing::grants_reach_sql("agents"),
    ))
    .bind(user_id)
    .bind(&pattern)
    .bind(&q.status)
    .bind(limit)
    .bind(offset)
    .fetch_all(&state.db)
    .await;

    match agents {
        Ok(list) => {
            let data = list
                .into_iter()
                .map(|a| RegistryUserAgentSummary {
                    agent_id: a.id,
                    name: a.name,
                    icon_url: a.icon_url,
                    tags: a.tags,
                    description: a.description,
                    owner_id: a.owner_id,
                })
                .collect();
            Json(RegistryUserAgentsResponse {
                data,
                status_code: 200,
                message: "success".to_string(),
            })
            .into_response()
        }
        Err(e) => {
            tracing::error!(%e, "registry_user_agents: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal server error").into_response()
        }
    }
}

// ── GET /registries/{id} ──────────────────────────────────────────────────────

/// Look up an agent by its UUID or name (registry-entry lookup).
/// Equivalent to GET /agents/{id} but exposed at the /registries/ path for
/// clients that use the registry-centric URL scheme.
#[utoipa::path(
    get,
    path = "/api/registries/{id}",
    tag = "catalog",
    params(
        ("id" = String, Path, description = "Agent UUID or name"),
    ),
    responses(
        (status = 200, description = "Agent card", body = SingleResponse),
        (status = 403, description = "Caller cannot access this agent"),
        (status = 404, description = "No agent with this id/name"),
    ),
)]
pub(crate) async fn get_by_registry_id(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> impl IntoResponse {
    get_one(State(state), claims, Path(id)).await
}
