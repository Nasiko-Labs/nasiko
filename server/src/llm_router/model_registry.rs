//! Admin API for the tier→model registry (`model_registry` table).
//!
//! The smart router's `PgTierRegistry` resolves `(provider, tier)` → model in two
//! steps: rows in this table first (explicit operator overrides, always honored), then
//! a mapping derived from the provider's live model catalog (`provider_models`, synced
//! from the provider's `GET /models`) ranked by price. There is no hardcoded model
//! list — with neither an override nor a catalog, the router passes the request's own
//! model through rather than guess names the upstream might not serve.
//!
//! - `GET  /api/model-registry` — list all configured mappings (any authenticated user).
//! - `PUT  /api/model-registry` — upsert one `(provider, tier)` → model mapping (superuser).

use axum::{
    Json, Router, extract::State, http::StatusCode, middleware, response::IntoResponse,
    routing::get,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;

use crate::auth::Claims;
use crate::auth::rbac::require_workspace_admin;
use crate::llm_router::chat_models;
use crate::mcp::ApiResponse;
use crate::state::AppState;

pub fn router(state: &AppState) -> Router<AppState> {
    // Mutations are workspace-admin only (platform-wide config).
    let write = Router::new()
        .route("/model-registry", axum::routing::put(upsert_mapping))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            require_workspace_admin,
        ));

    Router::new()
        .route("/model-registry", get(list_mappings))
        .merge(write)
}

/// A single `(provider, tier)` → model row.
#[derive(Debug, Serialize, sqlx::FromRow, ToSchema)]
pub struct ModelMapping {
    pub provider: String,
    /// Model strength tier: 1 = strongest … 3 = smallest.
    pub tier: i16,
    pub model: String,
}

#[derive(Debug, Deserialize, ToSchema)]
pub struct UpsertMappingRequest {
    pub provider: String,
    /// Model strength tier: 1 = strongest … 3 = smallest.
    pub tier: i16,
    pub model: String,
}

/// `crate::mcp::ApiResponse` envelope around a list of [`ModelMapping`] rows.
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct ModelMappingListEnvelope {
    data: Vec<ModelMapping>,
    status_code: u16,
    message: String,
}

/// `crate::mcp::ApiResponse` envelope around one [`ModelMapping`].
#[derive(Serialize, ToSchema)]
#[allow(dead_code)]
pub(crate) struct ModelMappingEnvelope {
    data: ModelMapping,
    status_code: u16,
    message: String,
}

/// List every configured tier→model mapping, ordered by provider and tier.
#[utoipa::path(
    get,
    path = "/api/model-registry",
    tag = "llm-router",
    responses(
        (status = 200, description = "All configured mappings", body = ModelMappingListEnvelope),
        (status = 401, description = "Missing or invalid session"),
    ),
)]
pub(crate) async fn list_mappings(
    State(state): State<AppState>,
    _claims: Claims,
) -> impl IntoResponse {
    let rows = sqlx::query_as::<_, ModelMapping>(
        "SELECT provider, tier, model FROM model_registry ORDER BY provider, tier",
    )
    .fetch_all(&state.db)
    .await;

    match rows {
        Ok(r) => ApiResponse::ok(json!(r), "Model registry retrieved successfully").into_response(),
        Err(e) => {
            tracing::error!(%e, "list_mappings: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}

/// Upsert one `(provider, tier)` → model mapping. Superuser only.
#[utoipa::path(
    put,
    path = "/api/model-registry",
    tag = "llm-router",
    request_body = UpsertMappingRequest,
    responses(
        (status = 200, description = "The stored mapping", body = ModelMappingEnvelope),
        (status = 400, description = "Missing provider/model, or tier outside 1..=3"),
        (status = 401, description = "Missing or invalid session"),
        (status = 403, description = "Caller is not a superuser"),
    ),
)]
pub(crate) async fn upsert_mapping(
    State(state): State<AppState>,
    _claims: Claims,
    Json(body): Json<UpsertMappingRequest>,
) -> impl IntoResponse {
    // Match the DB CHECK constraint so callers get a clean 400 instead of a 500.
    if !(1..=3).contains(&body.tier) {
        return (StatusCode::BAD_REQUEST, "tier must be 1, 2, or 3").into_response();
    }
    // Provider is stored lowercased so it matches PgTierRegistry's case-insensitive lookup.
    let provider = body.provider.trim().to_ascii_lowercase();
    if provider.is_empty() {
        return (StatusCode::BAD_REQUEST, "provider is required").into_response();
    }
    let model = body.model.trim();
    if model.is_empty() {
        return (StatusCode::BAD_REQUEST, "model is required").into_response();
    }
    // An override is honored without any catalog check at routing time, so a model the provider
    // lists as not serving chat would be sent every request of that tier.
    let refusals = chat_models::refusals(&state.db, &provider, &[model]).await;
    if !refusals.is_empty() {
        return (StatusCode::BAD_REQUEST, refusals.join("; ")).into_response();
    }

    let result = sqlx::query_as::<_, ModelMapping>(
        r#"INSERT INTO model_registry (provider, tier, model)
           VALUES ($1, $2, $3)
           ON CONFLICT (provider, tier) DO UPDATE SET model = EXCLUDED.model
           RETURNING provider, tier, model"#,
    )
    .bind(&provider)
    .bind(body.tier)
    .bind(model)
    .fetch_one(&state.db)
    .await;

    match result {
        Ok(m) => ApiResponse::ok(json!(m), "Model mapping upserted successfully").into_response(),
        Err(e) => {
            tracing::error!(%e, "upsert_mapping: db error");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}
