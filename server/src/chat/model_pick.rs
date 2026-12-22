//! The model and effort a chat's owner picked, and what they may pick from.
//!
//! What may be picked comes from the key-grant seam (`AppState::key_grants`); this module only
//! stores the pick on the chat and holds it to that answer. It never asks who is billed: a read
//! route must not reach a payer that counts calls. A pick applies from the chat's next
//! turn.

use axum::{
    Json,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use nasiko_llm_router::grants::{GrantChoices, GrantSummary};
use serde::{Deserialize, Serialize};
use serde_json::json;
use uuid::Uuid;

use crate::auth::Claims;
use crate::coding::proxy::CodingAgentKind;
use crate::sessions::profile::{dialect, takes_effort};
use crate::state::AppState;

const EFFORTS: [&str; 3] = ["low", "medium", "high"];

// ─── Errors ──────────────────────────────────────────────────────────────────

/// A refusal: status, stable machine slug, human message (`API_CONVENTIONS.md` section 2).
fn refusal(status: StatusCode, code: &'static str, message: &'static str) -> Response {
    (status, Json(json!({ "error": message, "code": code }))).into_response()
}

fn not_found() -> Response {
    refusal(
        StatusCode::NOT_FOUND,
        "session_not_found",
        "session not found",
    )
}

/// A 5xx whose cause is logged, never echoed.
fn internal(context: &str, cause: impl std::fmt::Display) -> Response {
    tracing::error!(%cause, "{context}");
    refusal(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal_error",
        "internal error",
    )
}

fn caller_id(claims: &Claims) -> Result<Uuid, Response> {
    claims.user_uuid().map_err(IntoResponse::into_response)
}

// ─── What may be picked ──────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum DecidedBy {
    /// The caller picks from `models`.
    You,
    /// The agent's own grant decides the model.
    Agent,
    /// No grant covers the calls: nothing to pick.
    #[serde(rename = "none")]
    Nobody,
}

#[derive(Serialize)]
struct ModelRef {
    provider: String,
    model: String,
}

impl From<GrantSummary> for ModelRef {
    fn from(summary: GrantSummary) -> Self {
        Self {
            provider: summary.provider,
            model: summary.model,
        }
    }
}

struct Choices {
    decided_by: DecidedBy,
    models: Vec<ModelRef>,
    default: Option<ModelRef>,
    /// What the chat's harness can be told to spend; empty for any other chat.
    efforts: Vec<&'static str>,
}

impl Choices {
    fn without_models(decided_by: DecidedBy) -> Self {
        Self {
            decided_by,
            models: Vec::new(),
            default: None,
            efforts: Vec::new(),
        }
    }

    /// A coding session can run only models on its harness's provider dialect: offer just those,
    /// and the efforts when the harness has a setting for one.
    fn for_harness(mut self, kind: CodingAgentKind) -> Self {
        let dialect = dialect(kind);
        self.models.retain(|m| m.provider == dialect);
        if takes_effort(kind) {
            self.efforts = EFFORTS.to_vec();
        }
        self
    }

    /// Whether `model` may be set for this chat.
    fn admit(&self, model: &str) -> Result<(), Response> {
        if self.decided_by != DecidedBy::You {
            return Err(refusal(
                StatusCode::CONFLICT,
                "model_decided_elsewhere",
                "the model for this chat is not yours to pick",
            ));
        }
        if !self.models.iter().any(|m| m.model == model) {
            return Err(refusal(
                StatusCode::CONFLICT,
                "model_not_allowed",
                "that model is not one you may pick",
            ));
        }
        Ok(())
    }
}

/// What `caller` may pick for a chat with `agent_id` (`None`: no agent chosen yet).
async fn choices(
    state: &AppState,
    caller: Uuid,
    agent_id: Option<Uuid>,
) -> Result<Choices, Response> {
    let answer = state
        .key_grants
        .choices_for(agent_id, caller)
        .await
        .map_err(IntoResponse::into_response)?;
    let choices = match answer {
        GrantChoices::None => Choices::without_models(DecidedBy::Nobody),
        GrantChoices::Open { models, default } => Choices {
            decided_by: DecidedBy::You,
            models: models.into_iter().map(ModelRef::from).collect(),
            default: Some(default.into()),
            efforts: Vec::new(),
        },
        GrantChoices::AgentDecides { model } => Choices {
            decided_by: DecidedBy::Agent,
            models: Vec::new(),
            default: Some(model.into()),
            efforts: Vec::new(),
        },
    };
    Ok(match harness_kind(state, agent_id).await? {
        Some(kind) => choices.for_harness(kind),
        None => choices,
    })
}

/// The harness `agent_id` runs when it is a harness agent; `None` for no agent or a framework
/// agent.
async fn harness_kind(
    state: &AppState,
    agent_id: Option<Uuid>,
) -> Result<Option<CodingAgentKind>, Response> {
    let Some(agent_id) = agent_id else {
        return Ok(None);
    };
    let harness_id: Option<String> =
        sqlx::query_scalar("SELECT harness_id FROM agents WHERE id = $1 AND deleted_at IS NULL")
            .bind(agent_id)
            .fetch_optional(&state.db)
            .await
            .map_err(|e| internal("model pick: read the agent's harness", e))?
            .flatten();
    Ok(harness_id
        .as_deref()
        .and_then(|id| CodingAgentKind::from_harness_id(id).ok()))
}

fn check_effort(effort: &str) -> Result<(), Response> {
    if EFFORTS.contains(&effort) {
        return Ok(());
    }
    Err(refusal(
        StatusCode::BAD_REQUEST,
        "invalid_effort",
        "effort must be low, medium or high",
    ))
}

/// A pick made while creating a chat: the effort is one of the three, the model one the caller
/// may pick for `agent_id`. The seam is asked only when a model is given.
pub(super) async fn validate_new(
    state: &AppState,
    caller: Uuid,
    agent_id: Option<Uuid>,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<(), Response> {
    if let Some(effort) = effort {
        check_effort(effort)?;
    }
    if let Some(model) = model {
        choices(state, caller, agent_id).await?.admit(model)?;
    }
    Ok(())
}

// ─── The view ────────────────────────────────────────────────────────────────

#[derive(Serialize)]
struct Pick {
    model: Option<String>,
    effort: Option<String>,
    /// False when the stored model is no longer one the caller may pick.
    model_available: bool,
}

#[derive(Serialize)]
struct PickView {
    decided_by: DecidedBy,
    models: Vec<ModelRef>,
    default: Option<ModelRef>,
    efforts: Vec<&'static str>,
    pick: Pick,
}

#[derive(Serialize)]
struct Envelope {
    data: PickView,
}

fn view(choices: Choices, model: Option<String>, effort: Option<String>) -> Response {
    let model_available = model
        .as_deref()
        .is_none_or(|m| choices.models.iter().any(|c| c.model == m));
    Json(Envelope {
        data: PickView {
            decided_by: choices.decided_by,
            models: choices.models,
            default: choices.default,
            efforts: choices.efforts,
            pick: Pick {
                model,
                effort,
                model_available,
            },
        },
    })
    .into_response()
}

// ─── Stored pick ─────────────────────────────────────────────────────────────

#[derive(sqlx::FromRow)]
struct Stored {
    agent_id: Option<Uuid>,
    desired_model: Option<String>,
    desired_effort: Option<String>,
}

/// The chat `session_id` if `caller` owns it. Anyone else, a superuser included, gets `404`.
async fn owned(state: &AppState, caller: Uuid, session_id: &str) -> Result<Stored, Response> {
    sqlx::query_as::<_, Stored>(
        "SELECT agent_id, desired_model, desired_effort FROM chat_sessions \
         WHERE session_id = $1 AND user_id = $2 AND deleted_at IS NULL",
    )
    .bind(session_id)
    .bind(caller)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| internal("model pick: read the chat", e))?
    .ok_or_else(not_found)
}

// ─── Routes ──────────────────────────────────────────────────────────────────

/// `GET /api/chat/sessions/{id}/model`: what the chat's owner may pick, and what they picked.
pub(super) async fn get_model(
    State(state): State<AppState>,
    claims: Claims,
    Path(session_id): Path<String>,
) -> Response {
    let caller = match caller_id(&claims) {
        Ok(id) => id,
        Err(e) => return e,
    };
    let stored = match owned(&state, caller, &session_id).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    match choices(&state, caller, stored.agent_id).await {
        Ok(c) => view(c, stored.desired_model, stored.desired_effort),
        Err(e) => e,
    }
}

#[derive(Deserialize)]
pub(super) struct OptionsParams {
    agent_id: Option<String>,
}

/// `GET /api/chat/model-options?agent_id=`: the same view for a chat that does not exist yet.
pub(super) async fn get_options(
    State(state): State<AppState>,
    claims: Claims,
    Query(params): Query<OptionsParams>,
) -> Response {
    let caller = match caller_id(&claims) {
        Ok(id) => id,
        Err(e) => return e,
    };
    let agent_id = match &params.agent_id {
        None => None,
        Some(raw) => match usable_agent(&state, &claims, raw).await {
            Ok(id) => Some(id),
            Err(e) => return e,
        },
    };
    match choices(&state, caller, agent_id).await {
        Ok(c) => view(c, None, None),
        Err(e) => e,
    }
}

/// The agent `raw` names, answered as `POST /api/chat/sessions` answers one: `400` when there is
/// no such live agent, `403` when the caller may not use it.
async fn usable_agent(state: &AppState, claims: &Claims, raw: &str) -> Result<Uuid, Response> {
    let no_agent = || {
        refusal(
            StatusCode::BAD_REQUEST,
            "agent_not_found",
            "agent not found",
        )
    };
    let id: Uuid = raw.parse().map_err(|_| no_agent())?;
    let live = sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = $1 AND deleted_at IS NULL)",
    )
    .bind(id)
    .fetch_one(&state.db)
    .await
    .map_err(|e| internal("model pick: agent lookup", e))?;
    if !live {
        return Err(no_agent());
    }
    if !crate::acl::can_access_agent(state, claims, id).await {
        return Err(refusal(StatusCode::FORBIDDEN, "forbidden", "forbidden"));
    }
    Ok(id)
}

/// A field that is present, even as `null`, is `Some`; only an absent one is `None` (with
/// `#[serde(default)]`), so `null` can mean "clear" and absence "leave as it is".
fn present<'de, T, D>(deserializer: D) -> Result<Option<T>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    T::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
pub(super) struct PutPick {
    #[serde(default, deserialize_with = "present")]
    model: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    effort: Option<Option<String>>,
}

/// `PUT /api/chat/sessions/{id}/model`: set or clear the model and effort, applied from the next
/// turn. A field left out is left alone; `null` clears it.
pub(super) async fn put_model(
    State(state): State<AppState>,
    claims: Claims,
    Path(session_id): Path<String>,
    Json(body): Json<PutPick>,
) -> Response {
    let caller = match caller_id(&claims) {
        Ok(id) => id,
        Err(e) => return e,
    };
    let stored = match owned(&state, caller, &session_id).await {
        Ok(s) => s,
        Err(e) => return e,
    };
    if let Some(Some(effort)) = &body.effort
        && let Err(e) = check_effort(effort)
    {
        return e;
    }
    let allowed = match choices(&state, caller, stored.agent_id).await {
        Ok(c) => c,
        Err(e) => return e,
    };
    // Clearing the model is always allowed.
    if let Some(Some(model)) = &body.model
        && let Err(e) = allowed.admit(model)
    {
        return e;
    }

    let model = body.model.clone().flatten();
    let effort = body.effort.clone().flatten();
    let updated = sqlx::query_as::<_, Stored>(
        "UPDATE chat_sessions SET \
             desired_model = CASE WHEN $3::bool THEN $4::text ELSE desired_model END, \
             desired_effort = CASE WHEN $5::bool THEN $6::text ELSE desired_effort END \
         WHERE session_id = $1 AND user_id = $2 AND deleted_at IS NULL \
         RETURNING agent_id, desired_model, desired_effort",
    )
    .bind(&session_id)
    .bind(caller)
    .bind(body.model.is_some())
    .bind(model)
    .bind(body.effort.is_some())
    .bind(effort)
    .fetch_optional(&state.db)
    .await;
    match updated {
        Ok(Some(s)) => view(allowed, s.desired_model, s.desired_effort),
        Ok(None) => not_found(),
        Err(e) => internal("model pick: write the pick", e),
    }
}
