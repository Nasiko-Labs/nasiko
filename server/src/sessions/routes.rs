//! `/api/harnesses` and `/api/sessions`: list harnesses, open a session on one (which creates the
//! user's harness agent for it if they have none and starts the session's sandbox, `super::start`),
//! read it back, list them, suspend a sandbox or wake it again, delete a session, browse and
//! edit its workspace from the Files panel ([`workspace`]), read a subagent's whole transcript
//! ([`transcript`]) or stop one ([`subagent_stop`]), add a message to the running turn
//! ([`steer`]), and open the apps it serves as previews ([`preview`]).
//!
//! A session is owner-only. Anyone else gets the same 404 as for a session that does not
//! exist, so ids cannot be probed. Bodies follow `docs/API_CONVENTIONS.md`: `{"data": ...}`
//! envelopes and `{"error", "code"}` failures.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use base64::Engine;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use super::admission::refuse_session;
use super::background;
use super::catalog::{Harness, HarnessCatalog};
use super::delete::Deleted;
use super::model::{
    HarnessSession, ListedSession, RecordedTurnMode, SessionFilter, SessionRow,
    SessionRuntimeState, SessionStore,
};
use super::modes::{self, HarnessModeView, ModeContext, ModeError, ViewInputs};
use super::own_agent;
use super::suspend::{ReapError, Suspend, claim_suspend, claim_unaccounted};
use crate::auth::Claims;
use crate::coding::commands::{self, SessionCommand};
use crate::coding::modes::harness_modes::HarnessModes;
use crate::coding::proxy::{AgentTarget, load_agent_target, stored_ceiling};
use crate::state::AppState;
use nasiko_types::session_mode::SessionMode;

mod preview;
mod steer;
pub(crate) mod subagent_stop;
mod transcript;
mod workspace;

pub(crate) use workspace::{file_activity_period, record_file_activity};

const MAX_REPO_LEN: usize = 2048;
const DEFAULT_LIST_LIMIT: i64 = 50;
const MAX_LIST_LIMIT: i64 = 200;

/// The session routes; `subagent_stops` limits each caller's requests to stop a subagent or to
/// steer a turn, both of which go to every replica.
pub fn router(subagent_stops: crate::rate_limit::RateLimiter) -> Router<AppState> {
    Router::new()
        .route("/harnesses", get(list_harnesses))
        .route("/sessions", post(create_session).get(list_sessions))
        .route("/sessions/{id}", get(get_session).delete(delete_session))
        .route("/sessions/{id}/suspend", post(suspend_session))
        .route("/sessions/{id}/wake", post(wake_session))
        .route("/sessions/{id}/tools/{tool_id}/diff", get(get_tool_diff))
        .route("/sessions/{id}/modes", get(get_session_modes))
        .route("/sessions/{id}/mode", put(put_session_mode))
        .route("/harness-agents/{id}/modes", get(get_new_session_modes))
        .merge(workspace::router())
        .merge(transcript::router())
        .merge(steer::router(subagent_stops.clone()))
        .merge(subagent_stop::router(subagent_stops))
        .merge(preview::router())
}

/// A failed request: status, stable machine slug, human message.
///
/// TODO NAS-1098: replace with the shared `dto::ApiError` once that crate exists.
struct ApiError(StatusCode, &'static str, &'static str);

impl ApiError {
    const NOT_FOUND: Self = Self(
        StatusCode::NOT_FOUND,
        "session_not_found",
        "session not found",
    );

    const AGENT_NOT_FOUND: Self = Self(
        StatusCode::NOT_FOUND,
        "agent_not_found",
        "harness agent not found",
    );

    /// A 5xx whose cause is logged, never echoed.
    fn internal(context: &str, cause: impl std::fmt::Display) -> Self {
        tracing::error!(%cause, "{context}");
        Self(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "internal error",
        )
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.2, "code": self.1 }))).into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

#[derive(Serialize)]
struct HarnessView {
    id: String,
    name: String,
    image: String,
    protocol_version: i32,
    enabled: bool,
    /// The harness's own modes a session can be opened in or picked into (`mode`), with the level
    /// each counts as and the one a session that picks none runs in.
    modes: Vec<HarnessModeView>,
}

impl From<Harness> for HarnessView {
    fn from(h: Harness) -> Self {
        Self {
            modes: HarnessModes::for_harness(&h.id)
                .map(modes::harness_mode_views)
                .unwrap_or_default(),
            id: h.id,
            name: h.name,
            image: h.image,
            protocol_version: h.protocol_version,
            enabled: h.enabled,
        }
    }
}

/// The harnesses a session can be opened on: none while coding sessions are switched off or
/// cannot run on this server (`sessions::readiness`).
async fn list_harnesses(State(state): State<AppState>, _claims: Claims) -> ApiResult<Response> {
    let harnesses = if state.config.harness_sessions_enabled
        && super::readiness::unavailable(&state).is_none()
    {
        HarnessCatalog::new(state.db.clone())
            .list_enabled()
            .await
            .map_err(|e| ApiError::internal("list harnesses", e))?
    } else {
        Vec::new()
    };
    let data: Vec<HarnessView> = harnesses.into_iter().map(Into::into).collect();
    Ok(Json(json!({
        "data": data, "has_more": false, "next_cursor": null, "prev_cursor": null
    }))
    .into_response())
}

#[derive(Deserialize)]
struct CreateSession {
    harness: String,
    repo: Option<String>,
    /// The session's mode from the start: one of the harness's own modes (`agent:<id>` or its id,
    /// as `GET /harnesses` lists them) or a level name (`plan`, `ask`, `auto_edit`, `auto`), so the
    /// sandbox the open starts is set up for it; the same as picking it with
    /// `PUT /sessions/{id}/mode` before the first message, without the sandbox being made again on
    /// that message.
    mode: Option<String>,
}

#[derive(Serialize)]
struct SessionView {
    session_id: String,
    harness: Option<String>,
    agent_id: Option<Uuid>,
    runtime_state: String,
    sandbox_ref: Option<String>,
    last_turn_at: Option<DateTime<Utc>>,
    suspended_at: Option<DateTime<Utc>>,
    workspace_repo: Option<String>,
    /// The mode the user picked (`agent:<id>` for one of the harness's own modes, or a level name:
    /// `plan`, `ask`, `auto_edit`, `auto`); null until they pick one. `GET /sessions/{id}/modes`
    /// has the rest.
    desired_mode: Option<String>,
    /// The A2A task id of the turn running now, for `tasks/resubscribe` and `tasks/cancel` after a
    /// reload; null when no turn runs (starting a new session's sandbox is not a turn).
    running_turn_id: Option<String>,
    /// The session's chat title: its first message, or `Coding session` until it has one.
    title: Option<String>,
    /// The `/` commands the session's agent last listed (`{name, description, hint}`); empty until
    /// it lists any. A turn's stream sends the same list as a `commands` event when it arrives.
    available_commands: Vec<SessionCommand>,
    /// How the last finished turn ended: `completed`, `failed` or `canceled`; null before any.
    last_turn_state: Option<String>,
    /// Why the last start of the sandbox (opening or waking the session) failed: a turn's stream
    /// error code; null when it did not, or once a later start or turn has begun.
    last_start_error: Option<String>,
    /// When the session was opened.
    created_at: DateTime<Utc>,
    /// The background phase running now (`{task_id, since, subagents}`), `null` while none runs.
    /// Read for one session (`GET /sessions/{id}`) only: absent from the other views.
    #[serde(skip_serializing_if = "Option::is_none")]
    background: Option<Option<background::status::RunningPhase>>,
}

impl SessionView {
    fn new(row: SessionRow, harness: Option<String>) -> Self {
        Self {
            background: None,
            running_turn_id: super::start::running_turn_id(&row).map(Into::into),
            title: None,
            available_commands: commands::stored(row.available_commands.as_ref()),
            last_turn_state: row.last_turn_state,
            last_start_error: row.last_start_error,
            created_at: row.created_at,
            session_id: row.session_id,
            harness,
            agent_id: row.agent_id,
            runtime_state: row.runtime_state,
            sandbox_ref: row.sandbox_ref,
            last_turn_at: row.last_turn_at,
            suspended_at: row.suspended_at,
            workspace_repo: row.workspace_repo,
            desired_mode: row.desired_mode,
        }
    }

    /// With its chat title.
    fn titled(self, title: Option<String>) -> Self {
        Self { title, ..self }
    }

    /// With the background phase running on it, `None` while none does.
    fn with_background(self, running: Option<background::status::RunningPhase>) -> Self {
        Self {
            background: Some(running),
            ..self
        }
    }

    /// The view another user's session gets in a superuser's listing: its state, without its
    /// repository, its title (its first message), the running turn's id (only its owner may
    /// follow or stop the turn) or its agent's commands (what its owner works with, not state).
    fn state_only(self) -> Self {
        Self {
            workspace_repo: None,
            running_turn_id: None,
            title: None,
            available_commands: Vec::new(),
            ..self
        }
    }
}

async fn create_session(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<CreateSession>,
) -> ApiResult<Response> {
    let user_id = claims.user_uuid().map_err(unauthorized)?;
    let repo = valid_repo(body.repo.as_deref(), &state.config.git_clone_allowed_hosts)?;
    let harness = enabled_harness(&state, &body.harness).await?;
    if let Some(refusal) = refuse_session(&state, user_id, &harness.id).await {
        return Ok(refusal.into_response());
    }
    if super::readiness::unavailable(&state).is_some() {
        return Err(ApiError(
            StatusCode::SERVICE_UNAVAILABLE,
            "harness_not_ready",
            "coding sessions are not set up on this server",
        ));
    }
    // Checked before anything is written: a mode the session cannot have creates neither the
    // user's harness agent nor a session.
    let pick = match body.mode.as_deref() {
        Some(mode) => Some(open_mode(&state, user_id, &harness, mode).await?),
        None => None,
    };
    let agent_id = own_harness_agent(&state, user_id, &harness).await?;

    let store = SessionStore::new(state.db.clone());
    // One statement, so a session never exists without the mode it was opened in; the start below
    // reads it, so the sandbox is set up for the mode from the outset.
    let created = match &pick {
        Some(pick) => store.create_in_mode(agent_id, user_id, repo, pick).await,
        None => store.create(agent_id, user_id, repo).await,
    };
    let mut row = created
        .map_err(|e| ApiError::internal("create harness session", e))?
        .ok_or(ApiError(
            StatusCode::CONFLICT,
            "harness_agent_deleted",
            "your agent for this harness was deleted while the session opened; try again",
        ))?;
    // The click that opened the session starts its sandbox; the row is answered as the start
    // left it (`starting`, or `running` if it was quick).
    if super::start::begin(&state, &row.session_id, agent_id).await
        && let Ok(Some(started)) = store.get(&row.session_id).await
    {
        row = started;
    }
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "data": SessionView::new(row, Some(harness.id))
                .titled(Some(crate::coding_agent_telemetry::CODING_SESSION_PLACEHOLDER.into()))
        })),
    )
        .into_response())
}

fn unauthorized((status, message): (StatusCode, &'static str)) -> ApiError {
    ApiError(status, "unauthorized", message)
}

/// A repo the workspace may be cloned from: a URL (https or ssh) on an allowed git host, with
/// no embedded credentials (a password, or a username on anything but ssh, would land in
/// logs and the stored row). Absent or blank means no repo. The host list is the same
/// `GIT_CLONE_ALLOWED_HOSTS` the build paths use; their guard is https-only, so it is not
/// reused as is.
fn valid_repo<'a>(repo: Option<&'a str>, allowed_hosts: &[String]) -> ApiResult<Option<&'a str>> {
    let invalid = |msg| ApiError(StatusCode::BAD_REQUEST, "invalid_repo", msg);
    let Some(repo) = repo.map(str::trim).filter(|r| !r.is_empty()) else {
        return Ok(None);
    };
    if repo.len() > MAX_REPO_LEN {
        return Err(invalid("repo is too long"));
    }
    let Ok(url) = reqwest::Url::parse(repo) else {
        return Err(if repo.contains('@') && !repo.contains("://") {
            invalid("use ssh://git@host/org/repo.git")
        } else {
            invalid("repo must be a URL")
        });
    };
    if !matches!(url.scheme(), "https" | "ssh") {
        return Err(invalid("repo scheme must be https or ssh"));
    }
    if url.password().is_some() || (!url.username().is_empty() && url.scheme() != "ssh") {
        return Err(invalid("repo URL must not embed credentials"));
    }
    match url.host_str() {
        Some(host) if allowed_hosts.iter().any(|h| h == host) => Ok(Some(repo)),
        _ => Err(invalid("repo host is not in the allowed list")),
    }
}

async fn enabled_harness(state: &AppState, id: &str) -> ApiResult<Harness> {
    let found = HarnessCatalog::new(state.db.clone())
        .get(id)
        .await
        .map_err(|e| ApiError::internal("get harness", e))?;
    found.filter(|h| h.enabled).ok_or(ApiError(
        StatusCode::BAD_REQUEST,
        "unknown_harness",
        "unknown or disabled harness",
    ))
}

/// The mode a new session of `harness` is opened in, checked against the user's harness agent for
/// it without creating that agent: one that does not exist yet is judged as it will be created.
async fn open_mode(
    state: &AppState,
    user_id: Uuid,
    harness: &Harness,
    mode: &str,
) -> ApiResult<String> {
    let existing = own_agent::find(&state.db, user_id, &harness.id)
        .await
        .map_err(|e| ApiError::internal("find the user's harness agent", e))?;
    let context = match existing {
        Some(agent_id) => agent_mode_context(state, agent_id, harness).await?,
        None => ModeContext::for_new_agent(harness),
    };
    Ok(modes::validate_pick(mode, &context)?.to_string())
}

/// The user's own harness agent for `harness` (`own_agent`), created if they have none.
async fn own_harness_agent(state: &AppState, user_id: Uuid, harness: &Harness) -> ApiResult<Uuid> {
    own_agent::ensure(
        &state.db,
        user_id,
        harness,
        &state.config.harness_image_prefix,
    )
    .await
    .map_err(|e| match e {
        own_agent::OwnAgentError::NameTaken(_) => ApiError(
            StatusCode::CONFLICT,
            "harness_agent_name_taken",
            "you already have an agent named after this harness's agent \
                 (harness-<harness id>); rename it to open a session of this harness",
        ),
        own_agent::OwnAgentError::Db(e) => ApiError::internal("create the user's harness agent", e),
    })
}

/// The caller's own harness session, with its harness id and title, or the not-found response.
async fn owned_session(state: &AppState, claims: &Claims, id: &str) -> ApiResult<HarnessSession> {
    let user_id = claims.user_uuid().map_err(unauthorized)?;
    let found = SessionStore::new(state.db.clone())
        .get_with_harness(id)
        .await
        .map_err(|e| ApiError::internal("get harness session", e))?;
    found
        .filter(|found| found.row.user_id == user_id)
        .ok_or(ApiError::NOT_FOUND)
}

async fn get_session(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let found = owned_session(&state, &claims, &id).await?;
    let running = background::status::running_phase(&state.db, &found.row)
        .await
        .map_err(|e| ApiError::internal("read the session's background phase", e))?;
    let view = SessionView::new(found.row, found.harness_id)
        .titled(found.title)
        .with_background(running);
    Ok(Json(json!({ "data": view })).into_response())
}

impl From<ModeError> for ApiError {
    fn from(error: ModeError) -> Self {
        match error {
            ModeError::Unknown => Self(
                StatusCode::BAD_REQUEST,
                "unknown_mode",
                "unknown session mode; use one of the harness's modes (agent:<id>) \
                 or plan, ask, auto_edit, auto",
            ),
            ModeError::UnknownAgentMode => Self(
                StatusCode::BAD_REQUEST,
                "unknown_agent_mode",
                "the harness has no mode with that id",
            ),
            ModeError::UnsupportedHarness => Self(
                StatusCode::BAD_REQUEST,
                "mode_unsupported_harness",
                "this harness cannot be held to that session mode",
            ),
            ModeError::AboveCeiling { .. } => Self(
                StatusCode::FORBIDDEN,
                "mode_above_ceiling",
                "that mode is above what this agent allows",
            ),
        }
    }
}

/// What a session's mode is decided from: its agent's cap and HITL flag, and its harness's own
/// modes. A session whose agent or harness is gone is not found, like one that is someone else's.
async fn mode_context(state: &AppState, row: &SessionRow) -> ApiResult<ModeContext> {
    let agent_id = row.agent_id.ok_or(ApiError::NOT_FOUND)?;
    let target = harness_target(state, agent_id).await?;
    let harness = HarnessCatalog::new(state.db.clone())
        .get(&target.harness_id)
        .await
        .map_err(|e| ApiError::internal("get harness", e))?
        .ok_or(ApiError::NOT_FOUND)?;
    Ok(ModeContext::new(&target, &harness))
}

/// What a new session on `agent_id`, a harness agent of `harness`, has its mode decided from.
async fn agent_mode_context(
    state: &AppState,
    agent_id: Uuid,
    harness: &Harness,
) -> ApiResult<ModeContext> {
    let target = harness_target(state, agent_id).await?;
    Ok(ModeContext::new(&target, harness))
}

/// What a new session on the caller's own harness agent `agent_id` has its mode decided from. An
/// agent that is someone else's, gone, or not a harness agent is the same 404, so ids cannot be
/// probed.
async fn owned_agent_mode_context(
    state: &AppState,
    user_id: Uuid,
    agent_id: Uuid,
) -> ApiResult<ModeContext> {
    let target = harness_target(state, agent_id).await.map_err(|e| {
        if e.0 == StatusCode::NOT_FOUND {
            ApiError::AGENT_NOT_FOUND
        } else {
            e
        }
    })?;
    if target.owner_id != user_id {
        return Err(ApiError::AGENT_NOT_FOUND);
    }
    let harness = HarnessCatalog::new(state.db.clone())
        .get(&target.harness_id)
        .await
        .map_err(|e| ApiError::internal("get harness", e))?
        .ok_or(ApiError::AGENT_NOT_FOUND)?;
    Ok(ModeContext::new(&target, &harness))
}

/// `GET /api/harness-agents/{id}/modes`: the modes a new session on the caller's own harness agent
/// would offer, before any session exists (the web's New chat picker). The same view as
/// `GET /api/sessions/{id}/modes` for a session that has picked nothing and run no turn.
async fn get_new_session_modes(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let user_id = claims.user_uuid().map_err(unauthorized)?;
    let agent_id = id.parse::<Uuid>().map_err(|_| ApiError::AGENT_NOT_FOUND)?;
    let context = owned_agent_mode_context(&state, user_id, agent_id).await?;
    let view = modes::view(
        &ViewInputs {
            stored_pick: None,
            current_agent_mode_id: None,
        },
        &context,
    );
    Ok(Json(json!({ "data": view })).into_response())
}

/// `mode` checked as the first pick of a new chat on the caller's own harness agent `agent_id`
/// (`POST /api/chat/sessions` with a `mode`). The error is the response to send.
pub(crate) async fn first_pick(
    state: &AppState,
    user_id: Uuid,
    agent_id: Uuid,
    mode: &str,
) -> Result<String, Response> {
    let context = owned_agent_mode_context(state, user_id, agent_id)
        .await
        .map_err(IntoResponse::into_response)?;
    modes::validate_pick(mode, &context)
        .map(|pick| pick.to_string())
        .map_err(|e| ApiError::from(e).into_response())
}

/// The harness agent `agent_id`; not found when it is gone or not a harness agent.
async fn harness_target(
    state: &AppState,
    agent_id: Uuid,
) -> ApiResult<crate::coding::proxy::HarnessTarget> {
    match load_agent_target(&state.db, agent_id)
        .await
        .map_err(|e| ApiError::internal("load the session's agent", e))?
    {
        Some(AgentTarget::Harness(target)) => Ok(target),
        _ => Err(ApiError::NOT_FOUND),
    }
}

/// The mode a harness session's MCP calls are held to (TECH-2026-019 §6): the mode the session's
/// turn runs in, as the turn recorded it after taking its lease, so the agent's MCP calls and its
/// own tools are held to the same mode and a pick reaches both at the next turn (§10). Held to the
/// agent's ceiling as it is now as well: an administrator who lowers the cap takes effect on a
/// turn already running, not at its next one. A session no turn has recorded a mode for yet is held
/// to what its pick (or, with none, its harness's default) resolves to now. `None` only when the token's agent is an exec-based coding agent, which has no
/// modes: a harness session is always held to one.
///
/// An error, so the gateway refuses rather than run unheld, whenever a harness session's mode
/// cannot be worked out: the store cannot be read, the token's agent does not exist or was
/// deleted, its session is gone, the recorded mode is not one Nasiko knows, or (with nothing
/// recorded) its harness is gone.
pub async fn enforced_mode(
    state: &AppState,
    session_id: &str,
    agent_id: Uuid,
) -> Result<Option<SessionMode>, String> {
    let inputs = mode_inputs(&state.db, agent_id, session_id)
        .await
        .map_err(|e| e.to_string())?;
    let (ceiling, recorded) = match inputs {
        None => return Err("the session token's agent does not exist".to_owned()),
        // The exec-based coding agents mint session tokens too, with or without a session row;
        // they have no session modes.
        Some(ModeInputs { harness: false, .. }) => return Ok(None),
        Some(ModeInputs { deleted: true, .. }) => {
            return Err("the session's harness agent was deleted".to_owned());
        }
        Some(inputs) => (inputs.ceiling, inputs.recorded),
    };
    match recorded.ok_or("the harness session no longer exists")? {
        RecordedTurnMode::Held(mode) => mode
            .parse::<SessionMode>()
            .map(|held| Some(held.min(ceiling)))
            .map_err(|_| format!("the session's turn mode {mode:?} is unknown")),
        RecordedTurnMode::NotYet => {
            let store = SessionStore::new(state.db.clone());
            picked_mode(state, &store, session_id).await.map(Some)
        }
    }
}

/// The mode a session's pick (or its harness's default) resolves to now, for a session no turn has
/// recorded a mode for.
async fn picked_mode(
    state: &AppState,
    store: &SessionStore,
    session_id: &str,
) -> Result<SessionMode, String> {
    let row = store
        .get(session_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("the harness session no longer exists")?;
    let context = mode_context(state, &row)
        .await
        .map_err(|ApiError(_, _, message)| format!("the session's mode is unknown: {message}"))?;
    Ok(modes::resolve(row.desired_mode.as_deref(), &context).effective)
}

/// What [`enforced_mode`] needs to know of a session token's agent and its session.
struct ModeInputs {
    harness: bool,
    deleted: bool,
    /// What the agent's settings allow a session now (`modes::ceiling_of`).
    ceiling: SessionMode,
    /// The mode the session's turns were last held to; `None` when there is no such session.
    recorded: Option<RecordedTurnMode>,
}

/// Whether `agent_id` is a harness agent and whether it was deleted (a deleted harness agent's
/// token must be refused, not taken for an agent with no modes), its ceiling, and the turn mode
/// `session_id` recorded: one round trip on every gateway call a harness session makes. `None`
/// when there is no such agent.
async fn mode_inputs(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    session_id: &str,
) -> sqlx::Result<Option<ModeInputs>> {
    type Row = (bool, bool, bool, Option<String>, bool, Option<String>);
    let row: Option<Row> = sqlx::query_as(
        "SELECT a.workload_kind = 'harness', a.deleted_at IS NOT NULL, a.hitl_enabled, \
                a.max_session_mode, s.session_id IS NOT NULL, s.turn_mode \
         FROM agents a \
         LEFT JOIN chat_sessions s ON s.session_id = $2 AND s.deleted_at IS NULL \
         WHERE a.id = $1",
    )
    .bind(agent_id)
    .bind(session_id)
    .fetch_optional(db)
    .await?;
    Ok(row.map(
        |(harness, deleted, hitl_enabled, max_mode, has_session, turn_mode)| ModeInputs {
            harness,
            deleted,
            // An unreadable cap reads as the strictest mode, never as no cap.
            ceiling: modes::ceiling_of(hitl_enabled, stored_ceiling(max_mode.as_deref(), agent_id)),
            recorded: has_session.then_some(match turn_mode {
                Some(mode) => RecordedTurnMode::Held(mode),
                None => RecordedTurnMode::NotYet,
            }),
        },
    ))
}

/// `GET /api/sessions/{id}/modes`: the harness's own modes, which of them can be picked, the one
/// the session runs in, and the cap on it.
async fn get_session_modes(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let row = owned_session(&state, &claims, &id).await?.row;
    let context = mode_context(&state, &row).await?;
    let view = modes::view(
        &ViewInputs {
            stored_pick: row.desired_mode.as_deref(),
            current_agent_mode_id: row.current_agent_mode_id.as_deref(),
        },
        &context,
    );
    Ok(Json(json!({ "data": view })).into_response())
}

#[derive(Deserialize)]
struct SetMode {
    /// One of the harness's own modes (`agent:<id>`, or its bare id) or a level name (`plan`,
    /// `ask`, `auto_edit`, `auto`), which stands for the harness's mode at that level. A bare name
    /// is a level name first: Codex's own `auto` mode is `agent:auto`.
    mode: String,
}

/// `PUT /api/sessions/{id}/mode`: pick the session's mode. It takes effect at the session's next
/// turn; a turn already running keeps the mode it started in.
async fn put_session_mode(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    Json(body): Json<SetMode>,
) -> ApiResult<Response> {
    let row = owned_session(&state, &claims, &id).await?.row;
    let context = mode_context(&state, &row).await?;
    let pick = modes::validate_pick(&body.mode, &context)?.to_string();
    refuse_a_tightening_restart(
        &state,
        &row,
        &modes::resolve(Some(&pick), &context),
        &context,
    )
    .await?;
    let stored = SessionStore::new(state.db.clone())
        .set_desired_mode(&id, &pick)
        .await
        .map_err(|e| ApiError::internal("set the session's mode", e))?;
    if !stored {
        return Err(ApiError::NOT_FOUND);
    }
    let resolved = modes::resolve(Some(&pick), &context);
    Ok(Json(json!({ "data": {
        "desired": pick,
        "mode_id": resolved.harness_mode.map(|mode| mode.id),
        "effective": resolved.effective,
        "applies": "next_turn",
        "warnings": resolved.warnings,
    }}))
    .into_response())
}

/// A pick that forces the agent to ask before it acts needs the harness restarted when its sandbox
/// was not started asking; while background agents work in it, that would stop them, so the pick
/// is refused (`409 background_running`) rather than put off. One that applies live, or loosens
/// what the agent asks about, is not.
async fn refuse_a_tightening_restart(
    state: &AppState,
    row: &SessionRow,
    resolved: &modes::ResolvedMode,
    context: &modes::ModeContext,
) -> ApiResult<()> {
    if !modes::needs_ask_posture(context.hitl_enabled, resolved) {
        return Ok(());
    }
    let refused = super::background::refuses_tightening(&state.db, row)
        .await
        .map_err(|e| ApiError::internal("read the session's background work", e))?;
    if refused {
        return Err(background_running());
    }
    Ok(())
}

/// What a change refused while background agents work says (`background::restarts`).
fn background_running() -> ApiError {
    ApiError(
        StatusCode::CONFLICT,
        "background_running",
        super::background::TIGHTENING_REFUSED,
    )
}

#[derive(Deserialize)]
struct ListParams {
    harness: Option<String>,
    state: Option<String>,
    limit: Option<i64>,
    cursor: Option<String>,
    user_id: Option<Uuid>,
}

/// The caller's harness sessions, newest activity first. A superuser may pass `user_id` to list
/// someone else's, as state only: each row's `workspace_repo` is left out, since a superuser sees
/// other users' spend, never their conversations or what they work on. For anyone else that
/// parameter is a 403.
async fn list_sessions(
    State(state): State<AppState>,
    claims: Claims,
    Query(params): Query<ListParams>,
) -> ApiResult<Response> {
    let caller = claims.user_uuid().map_err(unauthorized)?;
    let user_id = match params.user_id {
        Some(other) if other != caller && !claims.is_superuser => {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "forbidden",
                "only a superuser may list another user's sessions",
            ));
        }
        Some(other) => other,
        None => caller,
    };
    let limit = list_limit(params.limit)?;
    let state_filter = valid_state(params.state.as_deref())?;
    let after = params.cursor.as_deref().map(decode_cursor).transpose()?;
    let filter = SessionFilter {
        harness: params.harness.as_deref(),
        state: state_filter,
    };
    let mut rows = SessionStore::new(state.db.clone())
        .list_for_user(user_id, &filter, after.as_ref(), limit)
        .await
        .map_err(|e| ApiError::internal("list harness sessions", e))?;
    let has_more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_cursor = rows.last().filter(|_| has_more).map(encode_cursor);
    let data: Vec<SessionView> = rows
        .into_iter()
        .map(|l| SessionView::new(l.row, l.harness_id).titled(l.title))
        .map(|view| {
            if user_id == caller {
                view
            } else {
                view.state_only()
            }
        })
        .collect();
    Ok(Json(json!({
        "data": data, "has_more": has_more, "next_cursor": next_cursor, "prev_cursor": null
    }))
    .into_response())
}

fn invalid_param(message: &'static str) -> ApiError {
    ApiError(StatusCode::BAD_REQUEST, "invalid_parameter", message)
}

fn list_limit(limit: Option<i64>) -> ApiResult<i64> {
    match limit {
        None => Ok(DEFAULT_LIST_LIMIT),
        Some(n) if (1..=MAX_LIST_LIMIT).contains(&n) => Ok(n),
        Some(_) => Err(invalid_param("limit must be between 1 and 200")),
    }
}

/// The `state` filter, if it names a runtime state.
fn valid_state(state: Option<&str>) -> ApiResult<Option<&'static str>> {
    let Some(state) = state else { return Ok(None) };
    [
        SessionRuntimeState::Parked,
        SessionRuntimeState::Starting,
        SessionRuntimeState::Running,
        SessionRuntimeState::Stopping,
    ]
    .into_iter()
    .map(SessionRuntimeState::as_str)
    .find(|s| *s == state)
    .map(Some)
    .ok_or_else(|| invalid_param("state must be parked, starting, running or stopping"))
}

/// An opaque cursor: the last row's sort key and id.
fn encode_cursor(last: &ListedSession) -> String {
    let raw = format!(
        "{}|{}",
        last.sort_at
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true),
        last.row.session_id
    );
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

fn decode_cursor(cursor: &str) -> ApiResult<(DateTime<Utc>, String)> {
    let bad = || invalid_param("cursor is not valid");
    let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .map_err(|_| bad())?;
    let raw = String::from_utf8(raw).map_err(|_| bad())?;
    let (at, id) = raw.split_once('|').ok_or_else(bad)?;
    let at = DateTime::parse_from_rfc3339(at).map_err(|_| bad())?;
    Ok((at.with_timezone(&Utc), id.to_owned()))
}

/// Delete a session with its attachments and archived messages: its sandbox is released and its
/// sandbox token revoked (`delete::delete_session`). Only its owner may, superusers included;
/// anyone else, and an unknown id, gets 404. A session a turn (or a suspend) holds is 409
/// `session_busy`: a running turn is not killed, the caller suspends first. A session whose
/// sandbox is still starting is deleted once the start ends, and one whose background phase works
/// on once the phase has stopped its subagents (`delete::delete_session`).
async fn delete_session(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let caller = claims.user_uuid().map_err(unauthorized)?;
    let row = SessionStore::new(state.db.clone())
        .get(&id)
        .await
        .map_err(|e| ApiError::internal("get harness session", e))?
        .filter(|row| row.user_id == caller)
        .ok_or(ApiError::NOT_FOUND)?;
    match super::delete::delete_session(&state, row)
        .await
        .map_err(|e| ApiError::internal("delete harness session", e))?
    {
        Deleted::Done => Ok(StatusCode::NO_CONTENT.into_response()),
        Deleted::Busy => Err(busy_error()),
        Deleted::NotFound => Err(ApiError::NOT_FOUND),
    }
}

#[derive(Deserialize)]
struct DiffParams {
    /// The file to diff; absent, every changed file in the workspace.
    path: Option<String>,
    /// The path a moved file had, so git sees both sides of the move.
    old_path: Option<String>,
}

/// The whole diff behind a diff the turn's stream cut (TECH-2026-019 §7), as the session's
/// workspace holds it: git's diff against `HEAD` of `?path=` (and `old_path`), or of every changed
/// file without one. It is what a cut diff's `full_url` points at. Owner-only, like the session.
/// `{"data": {"tool_id", "basis", "as_of", "turn_running", "files"}}`.
///
/// What this is not: a record of the call. The server keeps nothing of a past call, so `tool_id`
/// is not looked up (an id it never saw is answered like any other) and only names the event the
/// link came from. The answer is the workspace's change now (`basis: "workspace"`): it holds what
/// later calls and earlier turns did to the file, and nothing of a proposal not yet applied. Past
/// the sandbox's own 1 MB cap the last file is marked `truncated`, with no link: that is all there
/// is. A suspended session is not woken to answer (`409 sandbox_not_running`).
async fn get_tool_diff(
    State(state): State<AppState>,
    claims: Claims,
    Path((id, tool_id)): Path<(String, String)>,
    Query(params): Query<DiffParams>,
) -> ApiResult<Response> {
    use crate::coding::files::SessionFiles;
    let row = owned_session(&state, &claims, &id).await?.row;
    let workspace = super::files::attach_running(&state, &row)
        .await
        .map_err(|e| workspace_error(e, &id))?;
    let paths: Vec<String> = params.path.into_iter().chain(params.old_path).collect();
    let files = workspace_diff(workspace.git_diff(&paths).await)?;
    Ok(Json(json!({ "data": tool_diff_body(&tool_id, &row, files) })).into_response())
}

/// Why the session's workspace could not be reached.
fn workspace_error(error: super::files::Unreachable, session_id: &str) -> ApiError {
    use super::files::Unreachable;
    match error {
        Unreachable::NotRunning => ApiError(
            StatusCode::CONFLICT,
            "sandbox_not_running",
            "the session's sandbox is suspended and is not woken to read a diff; send the session a message to start it again",
        ),
        Unreachable::Failed(cause) => {
            tracing::warn!(%session_id, %cause, "could not reach the session's workspace");
            ApiError(
                StatusCode::BAD_GATEWAY,
                "sandbox_error",
                "could not reach the session's sandbox",
            )
        }
    }
}

/// The files git reported, the last marked `truncated` when git's output hit the sandbox's cap, or
/// why there are none.
fn workspace_diff(
    diff: crate::coding::files::GitDiff,
) -> ApiResult<Vec<crate::coding::args::FileDiff>> {
    use crate::coding::files::GitDiff;
    match diff {
        GitDiff::Patch { patch, truncated } => {
            let mut files = crate::coding::args::parse_patch(&patch);
            if truncated && let Some(last) = files.last_mut() {
                last.truncated = Some(true);
            }
            Ok(files)
        }
        GitDiff::NoRepo => Err(ApiError(
            StatusCode::CONFLICT,
            "no_git_repo",
            "the workspace is not a git repository, so there is no diff",
        )),
        GitDiff::Unavailable => Err(ApiError(
            StatusCode::BAD_GATEWAY,
            "sandbox_error",
            "the session's sandbox could not diff its workspace",
        )),
    }
}

/// The route's answer. The workspace holds the real text; what leaves the server is masked.
fn tool_diff_body(
    tool_id: &str,
    row: &SessionRow,
    files: Vec<crate::coding::args::FileDiff>,
) -> serde_json::Value {
    json!({
        "tool_id": tool_id,
        "basis": "workspace",
        "as_of": Utc::now(),
        "turn_running": turn_running(row),
        "files": crate::coding::args::mask_files(&files),
    })
}

/// Whether a turn (not the start of the sandbox) holds the session: its lease is live.
fn turn_running(row: &SessionRow) -> bool {
    lease_held(row) && !super::start::is_starting(row)
}

/// Whether a turn or a start holds the session: its lease is live.
fn lease_held(row: &SessionRow) -> bool {
    row.turn_owner.is_some() && row.lease_is_live()
}

/// Suspend the session's sandbox. A session with no sandbox, or one parked whose sandbox the
/// provider agrees is not running, has nothing to do (204), unless a turn is mid-start (409). A session a turn is using is `409`:
/// the claim is fenced on the turn counter, so a turn that starts meanwhile wins. A session
/// already being suspended is `202` while that claim's deadline holds; once it has lapsed the
/// claim is taken over and finished. A session whose sandbox is still starting is suspended once
/// the start ends (`start::wait_out`). A session whose last turn's subagents work on in a
/// background phase is suspended once the phase has stopped them and made way
/// (`background::preempt`, bounded; `409` when it does not in time).
async fn suspend_session(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let row = owned_session(&state, &claims, &id).await?.row;
    let row = super::start::wait_out(&state, row)
        .await
        .map_err(|e| ApiError::internal("get harness session", e))?
        .ok_or(ApiError::NOT_FOUND)?;
    let row = super::background::preempt(&state, row)
        .await
        .map_err(|e| ApiError::internal("get harness session", e))?
        .ok_or(ApiError::NOT_FOUND)?;
    if let Some(done) = nothing_to_suspend(&row) {
        return Ok(done);
    }
    let handle = row
        .handle(state.sandbox.kind())
        .map_err(|e| ApiError::internal("session sandbox_ref", e))?;
    let store = SessionStore::new(state.db.clone());
    let claim = if row.runtime_state == "stopping" {
        store.reclaim_suspend(&id, row.turn_fence).await
    } else if row.runtime_state == "parked" {
        // Parked says nothing is running; only act if the provider says otherwise.
        if !sandbox_is_live(&state, &handle).await? {
            return Ok(StatusCode::NO_CONTENT.into_response());
        }
        claim_unaccounted(&store, &row, &handle).await
    } else {
        claim_suspend(&store, &row).await
    }
    .map_err(|e| ApiError::internal("claim suspend", e))?;
    let Some(claim) = claim else {
        return lost_claim_response(&store, &id).await;
    };
    let settled = Suspend::new(&state, &store, &row, &handle)
        .finish(claim)
        .await
        .map_err(|e| suspend_error(e, &id))?;
    Ok(if settled {
        StatusCode::NO_CONTENT.into_response()
    } else {
        suspending_response()
    })
}

/// The answer for a session with no sandbox to suspend: 409 while a turn is mid-start, else 204.
/// `None` when there is a sandbox to act on (or, for a parked row, to check).
fn nothing_to_suspend(row: &SessionRow) -> Option<Response> {
    if row.sandbox_ref.is_some() {
        return None;
    }
    Some(
        if row.runtime_state == "starting" && row.turn_owner.is_some() {
            busy()
        } else {
            StatusCode::NO_CONTENT.into_response()
        },
    )
}

/// How a failed suspend is reported: a settle (database) failure is ours, 500; a provider
/// failure is 502, with the cause logged and not echoed.
fn suspend_error(error: ReapError, session_id: &str) -> ApiError {
    match error {
        ReapError::Db(cause) => ApiError::internal("settle suspended session", cause),
        other => {
            tracing::error!(error = %other, %session_id, "suspend sandbox failed");
            ApiError(
                StatusCode::BAD_GATEWAY,
                "sandbox_error",
                "sandbox provider failed",
            )
        }
    }
}

/// Whether the provider reports the session's sandbox running or starting.
async fn sandbox_is_live(
    state: &AppState,
    handle: &nasiko_runtime::SandboxHandle,
) -> ApiResult<bool> {
    let status = state.sandbox.status(handle).await.map_err(|e| {
        tracing::error!(error = %e, "sandbox status failed");
        ApiError(
            StatusCode::BAD_GATEWAY,
            "sandbox_error",
            "sandbox provider failed",
        )
    })?;
    Ok(matches!(
        status,
        nasiko_runtime::SandboxState::Running | nasiko_runtime::SandboxState::Starting
    ))
}

/// The answer after losing the claim, from the row as it is now: another claimant is
/// suspending it (202), it is already parked (204), or a turn holds it (409).
async fn lost_claim_response(store: &SessionStore, id: &str) -> ApiResult<Response> {
    let fresh = store
        .get(id)
        .await
        .map_err(|e| ApiError::internal("re-read session", e))?;
    Ok(match fresh.as_ref().map(|r| r.runtime_state.as_str()) {
        Some("stopping") => suspending_response(),
        Some("parked") | None => StatusCode::NO_CONTENT.into_response(),
        Some(_) => busy(),
    })
}

fn busy_error() -> ApiError {
    ApiError(
        StatusCode::CONFLICT,
        "session_busy",
        "a turn is using this session",
    )
}

fn busy() -> Response {
    busy_error().into_response()
}

fn suspending_response() -> Response {
    (
        StatusCode::ACCEPTED,
        Json(json!({ "data": { "status": "suspending" } })),
    )
        .into_response()
}

/// Start a suspended session's sandbox again, as opening a session starts it (`start::begin`), so
/// its files can be browsed without sending it a message. `202` with the session as the start
/// left it (`starting`, or `running` when it was quick); `200` with it as it is when its sandbox is
/// running already; `409 session_busy` with its `runtime_state` while its sandbox is being started
/// (by a start or a turn) or suspended. Refused as a turn is while sessions are switched off.
///
/// A wake is file activity (`workspace::record_file_activity`): the woken session's idle clock
/// starts now, and browsing keeps it from the reaper as a turn would.
async fn wake_session(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let found = owned_session(&state, &claims, &id).await?;
    if let Some(refusal) = super::admission::refuse_turn(&state) {
        return Ok(refusal.into_response());
    }
    workspace::record_file_activity(&state, &id).await;
    match wake_plan(&state, &found.row).await? {
        Wake::AlreadyRunning => Ok(session_response(StatusCode::OK, found)),
        Wake::Busy => Ok(busy_in(&found.row.runtime_state)),
        Wake::Start => start_again(&state, &claims, found).await,
    }
}

/// What a wake does for a session.
#[derive(Debug, PartialEq, Eq)]
enum Wake {
    /// Nothing: its sandbox is running.
    AlreadyRunning,
    /// Nothing yet: its sandbox is being started or suspended.
    Busy,
    /// Start its sandbox.
    Start,
}

/// [`recorded_wake`], with a sandbox the row calls running asked of the provider too: one that is
/// not (gone with its host, say) is started again rather than answered as running.
async fn wake_plan(state: &AppState, row: &SessionRow) -> ApiResult<Wake> {
    let recorded = recorded_wake(row);
    if recorded != Wake::AlreadyRunning {
        return Ok(recorded);
    }
    let handle = row
        .handle(state.sandbox.kind())
        .map_err(|e| ApiError::internal("session sandbox_ref", e))?;
    Ok(if sandbox_is_live(state, &handle).await? {
        Wake::AlreadyRunning
    } else {
        Wake::Start
    })
}

/// What a wake does for `row`, from the row alone.
fn recorded_wake(row: &SessionRow) -> Wake {
    match row.runtime_state.as_str() {
        "running" if row.sandbox_ref.is_some() => Wake::AlreadyRunning,
        "stopping" => Wake::Busy,
        _ if lease_held(row) => Wake::Busy,
        _ => Wake::Start,
    }
}

/// Start the session's sandbox and answer with the session as the start left it. A start that
/// did not begin is answered from the session as it is now: running (a turn started it
/// meanwhile), busy, or a failure the start logged.
async fn start_again(
    state: &AppState,
    claims: &Claims,
    found: HarnessSession,
) -> ApiResult<Response> {
    let id = found.row.session_id;
    let agent_id = found.row.agent_id.ok_or(ApiError::NOT_FOUND)?;
    let began = super::start::begin(state, &id, agent_id).await;
    let now = owned_session(state, claims, &id).await?;
    if began {
        return Ok(session_response(StatusCode::ACCEPTED, now));
    }
    match recorded_wake(&now.row) {
        Wake::AlreadyRunning => Ok(session_response(StatusCode::OK, now)),
        Wake::Busy => Ok(busy_in(&now.row.runtime_state)),
        Wake::Start => Err(ApiError(
            StatusCode::BAD_GATEWAY,
            "sandbox_error",
            "could not start the session's sandbox",
        )),
    }
}

/// `{"data": <the session>}` with `status`, as `GET /sessions/{id}` shows it.
fn session_response(status: StatusCode, found: HarnessSession) -> Response {
    let view = SessionView::new(found.row, found.harness_id).titled(found.title);
    (status, Json(json!({ "data": view }))).into_response()
}

/// `409 session_busy` naming the session's `runtime_state`.
fn busy_in(runtime_state: &str) -> Response {
    (
        StatusCode::CONFLICT,
        Json(json!({
            "error": "the session's sandbox is being started or suspended",
            "code": "session_busy",
            "runtime_state": runtime_state,
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["github.com".to_owned()]
    }

    fn code(r: ApiResult<Option<&str>>) -> Option<&'static str> {
        r.err().map(|e| e.1)
    }

    #[test]
    fn repo_on_an_allowed_host_over_https_or_ssh_is_accepted() {
        for url in ["https://github.com/o/r.git", "ssh://git@github.com/o/r.git"] {
            assert_eq!(valid_repo(Some(url), &hosts()).ok(), Some(Some(url)));
        }
        assert!(matches!(valid_repo(None, &hosts()), Ok(None)));
        assert!(matches!(valid_repo(Some("  "), &hosts()), Ok(None)));
    }

    #[test]
    fn repo_with_a_bad_scheme_host_credentials_or_shape_is_rejected() {
        for url in [
            "http://github.com/o/r",
            "git://github.com/o/r.git",
            "file:///etc/passwd",
            "https://evil.example/o/r",
            "https://user@github.com/o/r",
            "https://user:secret@github.com/o/r",
            "ssh://git:secret@github.com/o/r",
            "not a url",
        ] {
            assert_eq!(
                code(valid_repo(Some(url), &hosts())),
                Some("invalid_repo"),
                "{url}"
            );
        }
        let long = format!("https://github.com/{}", "a".repeat(MAX_REPO_LEN));
        assert_eq!(
            code(valid_repo(Some(&long), &hosts())),
            Some("invalid_repo")
        );
    }

    fn session_row(turn_owner: Option<&str>, turn: Option<&str>, lease_in_secs: i64) -> SessionRow {
        SessionRow {
            session_id: "s".into(),
            user_id: Uuid::nil(),
            agent_id: None,
            acp_session_id: None,
            runtime_handle: None,
            runtime_state: "running".into(),
            volume_ref: None,
            turn_owner: turn_owner.map(Into::into),
            lease_expires_at: Some(Utc::now() + chrono::Duration::seconds(lease_in_secs)),
            lease_live: lease_in_secs > 0,
            turn_fence: 1,
            last_turn_at: None,
            active_turn_id: turn.map(Into::into),
            sandbox_ref: None,
            suspended_at: None,
            workspace_repo: None,
            pending_permission: None,
            desired_mode: None,
            current_agent_mode_id: None,
            available_modes: None,
            ask_posture: false,
            sandbox_posture: None,
            available_commands: None,
            last_turn_state: None,
            last_start_error: None,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn the_view_shows_the_agents_commands_and_the_last_outcome_and_state_only_drops_the_commands() {
        let listed = json!([
            { "name": "init", "description": "Create AGENTS.md", "hint": null },
            { "name": "review", "description": "Review changes", "hint": "branch" }
        ]);
        let mut row = session_row(None, None, 30);
        row.available_commands = Some(listed.clone());
        row.last_turn_state = Some("canceled".into());

        let own = serde_json::to_value(SessionView::new(row.clone(), None)).unwrap();
        assert_eq!(own["available_commands"], listed);
        assert_eq!(own["last_turn_state"], "canceled");

        let someone_elses = serde_json::to_value(SessionView::new(row, None).state_only()).unwrap();
        assert_eq!(someone_elses["available_commands"], json!([]));
        assert_eq!(
            someone_elses["last_turn_state"], "canceled",
            "how a turn ended is state"
        );
    }

    #[test]
    fn a_session_whose_agent_listed_no_commands_shows_an_empty_list_and_no_outcome() {
        let view =
            serde_json::to_value(SessionView::new(session_row(None, None, 30), None)).unwrap();
        assert_eq!(view["available_commands"], json!([]));
        assert!(view["last_turn_state"].is_null());
    }

    #[test]
    fn a_turn_is_running_only_while_its_lease_is_live_and_a_start_is_not_a_turn() {
        assert!(turn_running(&session_row(Some("r"), Some("task-1"), 30)));
        assert!(
            !turn_running(&session_row(Some("r"), Some("task-1"), -30)),
            "a dead replica's lease"
        );
        assert!(
            !turn_running(&session_row(Some("r"), Some("start:abc"), 30)),
            "the sandbox starting"
        );
        assert!(
            !turn_running(&session_row(None, None, 30)),
            "nobody holds it"
        );
    }

    fn in_state(state: &str, sandbox: bool, lease: Option<(&str, i64)>) -> SessionRow {
        let (turn, secs) = lease.map_or((None, 30), |(turn, secs)| (Some(turn), secs));
        SessionRow {
            runtime_state: state.into(),
            sandbox_ref: sandbox.then(|| "sb-1".into()),
            ..session_row(turn.map(|_| "replica"), turn, secs)
        }
    }

    #[test]
    fn a_running_sandbox_is_not_woken_and_a_parked_one_is_started() {
        assert_eq!(
            recorded_wake(&in_state("running", true, None)),
            Wake::AlreadyRunning
        );
        assert_eq!(
            recorded_wake(&in_state("running", true, Some(("task-1", 30)))),
            Wake::AlreadyRunning,
            "a turn on a running sandbox leaves its files readable"
        );
        assert_eq!(recorded_wake(&in_state("parked", true, None)), Wake::Start);
        assert_eq!(
            recorded_wake(&in_state("parked", false, None)),
            Wake::Start,
            "never started"
        );
        assert_eq!(
            recorded_wake(&in_state("running", false, None)),
            Wake::Start,
            "running with no sandbox: a start that failed after the lease"
        );
    }

    #[test]
    fn a_sandbox_being_started_or_suspended_is_busy_until_its_lease_lapses() {
        assert_eq!(
            recorded_wake(&in_state("starting", false, Some(("start:abc", 30)))),
            Wake::Busy
        );
        assert_eq!(
            recorded_wake(&in_state("parked", true, Some(("task-1", 30)))),
            Wake::Busy,
            "a turn is starting it"
        );
        assert_eq!(recorded_wake(&in_state("stopping", true, None)), Wake::Busy);
        assert_eq!(
            recorded_wake(&in_state("starting", false, Some(("start:abc", -30)))),
            Wake::Start,
            "a start whose replica died"
        );
    }

    #[test]
    fn git_answers_become_files_or_the_error_that_says_why_there_are_none() {
        use crate::coding::files::GitDiff;
        let patch = "diff --git a/a b/a\n--- a/a\n+++ b/a\n@@ -1,1 +1,1 @@\n-x\n+y\n\
                     diff --git a/b b/b\n--- a/b\n+++ b/b\n@@ -1,1 +1,1 @@\n-x\n+y\n";
        let files = workspace_diff(GitDiff::Patch {
            patch: patch.into(),
            truncated: true,
        })
        .ok()
        .unwrap();
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].truncated, None);
        assert_eq!(
            files[1].truncated,
            Some(true),
            "git's own cut is the last file's"
        );
        assert!(
            files.iter().all(|f| f.full_url.is_none()),
            "this is all there is"
        );
        assert_eq!(
            workspace_diff(GitDiff::NoRepo).err().map(|e| (e.0, e.1)),
            Some((StatusCode::CONFLICT, "no_git_repo"))
        );
        assert_eq!(
            workspace_diff(GitDiff::Unavailable)
                .err()
                .map(|e| (e.0, e.1)),
            Some((StatusCode::BAD_GATEWAY, "sandbox_error"))
        );
    }

    #[test]
    fn the_answer_is_masked_and_names_its_basis() {
        let patch = "diff --git a/.env b/.env\n--- a/.env\n+++ b/.env\n@@ -1,1 +1,2 @@\n HOST=x\n+API_KEY=sk-proj-AbCdEfGhIjKlMnOpQrStUvWx\n".to_owned();
        let files = crate::coding::args::parse_patch(&patch);
        let body = tool_diff_body("toolu_9", &session_row(None, None, 30), files);
        assert_eq!(body["tool_id"], "toolu_9");
        assert_eq!(body["basis"], "workspace");
        assert_eq!(body["turn_running"], false);
        let text = body.to_string();
        assert!(
            !text.contains("AbCdEf") && text.contains("API_KEY=••••"),
            "{text}"
        );
    }

    #[test]
    fn a_suspended_sandbox_says_to_send_a_message_and_is_not_a_failure() {
        use super::super::files::Unreachable;
        let err = workspace_error(Unreachable::NotRunning, "s");
        assert_eq!(
            (err.0, err.1),
            (StatusCode::CONFLICT, "sandbox_not_running")
        );
        assert!(err.2.contains("send the session a message"));
        let err = workspace_error(Unreachable::Failed("boom: secret detail".into()), "s");
        assert_eq!((err.0, err.1), (StatusCode::BAD_GATEWAY, "sandbox_error"));
        assert!(
            !err.2.contains("secret detail"),
            "the cause is logged, not echoed"
        );
    }

    #[test]
    fn a_cut_diffs_link_is_a_request_this_route_reads_back_to_the_same_files() {
        use crate::coding::args::{AcpDiff, DiffLink, bounded, whole_file};
        let mut file = whole_file(&AcpDiff {
            path: "/workspace/src/a b&c=d.rs".into(),
            old_text: None,
            new_text: "x\n".repeat(100_000),
        });
        file.old_path = Some("/workspace/old é.rs".into());
        let link = DiffLink {
            session_id: "sess/1 x",
            tool_id: "toolu 01/a",
        };
        let url = bounded(&[file], Some(link))[0]
            .full_url
            .clone()
            .expect("a cut file links to its whole diff");

        let uri: axum::http::Uri = url.parse().expect("a valid request target");
        let segments: Vec<&str> = uri.path().split('/').collect();
        assert_eq!(segments[..3], ["", "api", "sessions"], "{url}");
        assert_eq!((segments[4], segments[6]), ("tools", "diff"), "{url}");
        let decoded = |s: &str| {
            percent_encoding::percent_decode_str(s)
                .decode_utf8()
                .unwrap()
                .into_owned()
        };
        assert_eq!(decoded(segments[3]), "sess/1 x");
        assert_eq!(decoded(segments[5]), "toolu 01/a");
        let params = axum::extract::Query::<DiffParams>::try_from_uri(&uri)
            .expect("the query is one this route reads")
            .0;
        assert_eq!(params.path.as_deref(), Some("/workspace/src/a b&c=d.rs"));
        assert_eq!(params.old_path.as_deref(), Some("/workspace/old é.rs"));
    }

    #[test]
    fn scp_style_repo_gets_the_ssh_url_hint() {
        let err = valid_repo(Some("git@github.com:o/r.git"), &hosts()).unwrap_err();
        assert_eq!(err.2, "use ssh://git@host/org/repo.git");
    }
}
