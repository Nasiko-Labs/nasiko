//! Admin API for custom LLM providers (`custom_providers` table).
//!
//! An admin registers an endpoint by Base URL + API key, plus the wire dialect it
//! speaks (`kind`: plain OpenAI-compatible, or Azure OpenAI). On create the server
//! fetches its model list into `provider_models` (reusing the LLM router's catalog
//! sync — no second fetcher), and the background catalog-sync loop keeps it fresh. The
//! discovered models then flow into the LLM config screen exactly like the built-in
//! providers'. The endpoint can be chat-tested before registering via
//! `POST /custom-providers/test`, which stores nothing.
//!
//! Every URL and credential header here comes from
//! [`ProviderDialect`](nasiko_llm_router::providers::ProviderDialect), the same seam
//! the dispatch path uses — so what the probe reaches at registration is exactly what
//! a call will reach later.
//!
//! - `GET    /api/custom-providers`            — list (key masked): the ones the caller may use.
//! - `GET    /api/custom-providers/{id}/models`— discovered models for the provider.
//! - `POST   /api/custom-providers`            — register. Any authenticated user.
//! - `POST   /api/custom-providers/test`       — probe an endpoint without storing. Any authenticated user.
//! - `PATCH  /api/custom-providers/{id}`       — update (creator or a workspace manager).
//! - `DELETE /api/custom-providers/{id}`       — soft delete, blocked if referenced (creator or a workspace manager).
//! - `POST   /api/custom-providers/{id}/sync`  — refresh the model list now (creator or a workspace manager).
//!
//! Only a superuser may point a provider at a private address: the server calls the
//! endpoint itself (probe, sync, every dispatch) and returns what it answers, so a
//! private one from any user would reach internal services through it.
//!
//! A provider is its creator's alone: a call through it spends the key they registered,
//! so no one else sees it or can name it in a config ([`usable_by`]), and the router
//! refuses a config that names someone else's. Superusers share theirs among themselves,
//! so the platform's agents (seed agents run on a superuser's config) work whichever
//! superuser registered the provider. A member's endpoint is reached, at dispatch and
//! catalog sync too, only through the router's public-only client.
//!
//! Encryption uses `SecretsCrypto::for_platform_settings()` — the same scope the LLM
//! router's resolver decrypts with — so a key stored here is readable on the dispatch
//! path with no key handoff.

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use nasiko_llm_router::providers::{
    KIND_AZURE_OPENAI, KIND_BEDROCK_CONVERSE, KIND_OPENAI, ProviderDialect,
};
use nasiko_secrets::SecretsCrypto;
use serde::{Deserialize, Serialize};
use serde_json::json;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::activity;
use crate::auth::Claims;
use crate::llm_router::chat_models;
use crate::mcp::ApiResponse;
use crate::state::AppState;

/// Built-in provider labels a custom provider may never shadow — they route through
/// dedicated clients, so a custom row under one of these names would be unreachable,
/// would collide with the built-in dispatch path, and its catalog sync would replace the
/// built-in's shared model list. Every name the router treats as built-in.
const RESERVED_LABELS: &[&str] = &["openai", "anthropic", "gemini", "vertex", "openrouter"];

/// Upper bound on the chat-test probe so a slow/hung endpoint can't stall the request.
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

pub fn router() -> Router<AppState> {
    // Any user may register; changing a provider is gated per row in `managed`.
    Router::new()
        .route("/custom-providers", get(list).post(create))
        .route("/custom-providers/test", post(test_endpoint))
        .route(
            "/custom-providers/{id}",
            axum::routing::patch(update).delete(delete_provider),
        )
        .route("/custom-providers/{id}/models", get(list_models))
        .route("/custom-providers/{id}/sync", post(sync_now))
        .route("/custom-providers/{id}/key", post(replace_key_from_device))
}

/// A provider row as returned to clients — never carries the api key.
#[derive(Serialize, sqlx::FromRow, ToSchema)]
pub(crate) struct ProviderView {
    pub id: Uuid,
    pub label: String,
    pub display_name: String,
    pub base_url: String,
    /// Wire dialect: `openai` or `azure-openai`.
    pub kind: String,
    /// Azure `api-version`; `None` for plain OpenAI-compatible endpoints.
    pub api_version: Option<String>,
    pub default_model: Option<String>,
    pub catalog_sync_enabled: bool,
    /// Whether an encrypted key is stored (the key itself is never returned).
    pub api_key_set: bool,
    pub last_sync_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_sync_status: Option<String>,
    pub last_sync_error: Option<String>,
    /// Latest pricing sync (Portkey price book → `model_pricing`), the counterpart of
    /// `last_sync_*` for the model catalog. Status is `ok` or `failed`; a sync that found
    /// no prices to change is still `ok`. All null until a sync has recorded an outcome.
    pub last_pricing_sync_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_pricing_sync_status: Option<String>,
    pub last_pricing_sync_error: Option<String>,
    /// When a price book was last applied and how many models it priced. Unlike the
    /// fields above they survive a later failure: they describe the last good sync.
    pub last_pricing_success_at: Option<chrono::DateTime<chrono::Utc>>,
    pub last_pricing_success_models: Option<i32>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    /// Who registered it.
    pub created_by: Uuid,
    /// Who registered it, by username; only in `?scope=managed`.
    #[sqlx(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    /// The caller may rename, sync, rekey and delete it.
    pub can_manage: bool,
}

const VIEW_COLS: &str = "id, label, display_name, base_url, kind, api_version, default_model, \
     catalog_sync_enabled, (encrypted_api_key <> '') AS api_key_set, \
     last_sync_at, last_sync_status, last_sync_error, \
     last_pricing_sync_at, last_pricing_sync_status, last_pricing_sync_error, \
     last_pricing_success_at, last_pricing_success_models, created_at, created_by";

/// `can_manage` for the caller: `$1` the caller, `$2` superuser, `$3` workspace manager.
fn can_manage_sql() -> String {
    format!(
        "(created_by = $1 OR $2 OR ($3 AND {})) AS can_manage",
        nasiko_llm_router::resolver::PUBLIC_ONLY_SQL
    )
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct CreateRequest {
    pub display_name: String,
    pub base_url: String,
    /// Wire dialect: `openai` (default) or `azure-openai`.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// Azure `api-version` (e.g. `2024-10-21`). Required when `kind` is
    /// `azure-openai`, ignored otherwise.
    #[serde(default)]
    pub api_version: Option<String>,
    pub api_key: String,
    #[serde(default = "default_true")]
    pub catalog_sync_enabled: bool,
}

fn default_true() -> bool {
    true
}

fn default_kind() -> String {
    KIND_OPENAI.to_string()
}

/// The `api_version` column value for a dialect — `None` for anything but Azure, so
/// the column stays null wherever it is meaningless.
fn azure_api_version(dialect: &ProviderDialect) -> Option<&str> {
    match dialect {
        ProviderDialect::AzureOpenAi { api_version } => Some(api_version),
        ProviderDialect::OpenAi | ProviderDialect::BedrockConverse => None,
    }
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct UpdateRequest {
    pub display_name: Option<String>,
    pub base_url: Option<String>,
    /// Azure `api-version`. The dialect (`kind`) itself is immutable — switching it
    /// would silently repoint every config on this label at a different URL shape.
    pub api_version: Option<String>,
    /// A new key rotates the stored credential; omitted ⇒ the existing key is kept.
    pub api_key: Option<String>,
    pub default_model: Option<String>,
    pub catalog_sync_enabled: Option<bool>,
}

/// Refuse an update that supplies a field but leaves it blank. Omitting a field keeps its
/// stored value; a blank one would store an empty name, URL, key or default model, which
/// `create` refuses and which leaves the provider unreachable. `base_url` is the normalized
/// value, so a URL that normalizes to nothing counts as blank.
fn validate_update(body: &UpdateRequest, base_url: Option<&str>) -> Result<(), String> {
    let supplied = [
        ("display_name", body.display_name.as_deref()),
        ("base_url", base_url),
        ("api_key", body.api_key.as_deref()),
        ("default_model", body.default_model.as_deref()),
    ];
    match supplied
        .into_iter()
        .find(|(_, value)| value.is_some_and(|v| v.trim().is_empty()))
    {
        Some((field, _)) => Err(format!(
            "{field} cannot be blank; omit it to keep the current value"
        )),
        None => Ok(()),
    }
}

fn err(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, msg.into()).into_response()
}

fn internal(context: &str, e: impl std::fmt::Display) -> Response {
    tracing::error!(%e, "custom_providers: {context}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error")
}

/// SQL over `custom_providers`: whether the user bound at `$n` (`NULL` = the platform)
/// may see the provider and route through it. The router enforces the same rule at call
/// time ([`nasiko_llm_router::resolver::usable_by_sql`]).
// ponytail: reads the superuser flags live, so demoting a superuser takes their providers
// away from the other superusers' configs; store a `shared` column if that ever matters.
pub(crate) fn usable_by(n: u8) -> String {
    nasiko_llm_router::resolver::usable_by_sql(n)
}

/// A non-superuser's endpoint must be public (see the module docs).
async fn check_endpoint(claims: &Claims, base_url: &str) -> Result<(), Response> {
    if claims.is_superuser {
        return Ok(());
    }
    nasiko_mcp_gateway::net::check_public_url(base_url)
        .await
        .map_err(|reason| {
            err(
                StatusCode::BAD_REQUEST,
                format!("base_url refused: {reason}. A private endpoint needs a superuser."),
            )
        })
}

/// A provider the caller may change.
struct Managed {
    label: String,
    kind: String,
    base_url: String,
    created_by: Uuid,
}

/// The provider when the caller may change it: its creator, a superuser, or a workspace
/// manager on a provider no superuser created. Anyone else gets a 403, because every config
/// that names the provider shares it, so an edit would send their calls, and the stored
/// key, to a new URL.
async fn managed(state: &AppState, claims: &Claims, id: Uuid) -> Result<Managed, Response> {
    let row: Option<(String, String, String, Uuid, bool)> = sqlx::query_as(&format!(
        "SELECT label, kind, base_url, created_by, NOT {} \
           FROM custom_providers WHERE id = $1 AND deleted_at IS NULL",
        nasiko_llm_router::resolver::PUBLIC_ONLY_SQL
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| internal("provider lookup", e))?;
    let Some((label, kind, base_url, created_by, by_superuser)) = row else {
        return Err(err(StatusCode::NOT_FOUND, "no such custom provider"));
    };
    let allowed = claims.is_superuser
        || claims.user_uuid().ok() == Some(created_by)
        || (!by_superuser && crate::acl::manages_all(state, claims).await);
    if !allowed {
        return Err(err(
            StatusCode::FORBIDDEN,
            "only the provider's creator or a workspace admin can change it",
        ));
    }
    Ok(Managed {
        label,
        kind,
        base_url,
        created_by,
    })
}

async fn audit(state: &AppState, claims: &Claims, id: Uuid, owner: Uuid, action: &'static str) {
    crate::acl::audit_change(
        state,
        claims,
        crate::resource_audit::ResourceKind::CustomProvider,
        id,
        Some(owner),
        action,
    )
    .await;
}

/// Auto-generate an internal label (slug) from a display name. The label is the
/// join key across `provider_models`, `model_registry`, `token_usage`, etc. — it
/// must be lowercase alphanumeric with internal hyphens, 2–40 chars.
fn slugify(name: &str) -> String {
    let slug: String = name
        .trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    // Collapse runs of hyphens.
    let mut collapsed = String::with_capacity(slug.len());
    let mut prev_dash = false;
    for c in slug.chars() {
        if c == '-' {
            if !prev_dash {
                collapsed.push(c);
            }
            prev_dash = true;
        } else {
            collapsed.push(c);
            prev_dash = false;
        }
    }
    // Trim leading/trailing hyphens and truncate to 40 chars.
    let trimmed = collapsed.trim_matches('-');
    let truncated = if trimmed.len() > 40 {
        &trimmed[..40]
    } else {
        trimmed
    };
    let truncated = truncated.trim_end_matches('-');
    if truncated.len() < 2 {
        // Fallback for very short or all-special-char names.
        format!("custom-{}", &Uuid::new_v4().to_string()[..8])
    } else {
        truncated.to_string()
    }
}

/// The dialect for a create/test request, or a client-facing reason why not. An
/// unknown kind and a missing Azure `api-version` are both 400s here rather than a
/// constraint violation surfacing as a 500 from the insert.
fn validate_dialect(kind: &str, api_version: Option<&str>) -> Result<ProviderDialect, String> {
    let api_version = api_version.map(str::trim).filter(|v| !v.is_empty());
    match kind.trim() {
        KIND_OPENAI => Ok(ProviderDialect::OpenAi),
        KIND_AZURE_OPENAI => match api_version {
            Some(v) => Ok(ProviderDialect::AzureOpenAi {
                api_version: v.to_string(),
            }),
            None => Err(format!(
                "api_version is required for kind '{KIND_AZURE_OPENAI}' (e.g. 2024-10-21)"
            )),
        },
        KIND_BEDROCK_CONVERSE => Ok(ProviderDialect::BedrockConverse),
        other => Err(format!(
            "unknown kind '{other}' (expected '{KIND_OPENAI}', '{KIND_AZURE_OPENAI}', or '{KIND_BEDROCK_CONVERSE}')"
        )),
    }
}

#[derive(Deserialize, ToSchema)]
pub(crate) struct TestRequest {
    pub base_url: String,
    pub api_key: String,
    /// Wire dialect: `openai` (default) or `azure-openai`.
    #[serde(default = "default_kind")]
    pub kind: String,
    /// Azure `api-version`; required when `kind` is `azure-openai`.
    #[serde(default)]
    pub api_version: Option<String>,
    /// Optional model to chat-test. When absent, only the model list is fetched.
    #[serde(default)]
    pub model: Option<String>,
}

/// Test a custom provider endpoint without storing anything. Probes chat (if a model
/// is given) and fetches the model list.
pub(crate) async fn test_endpoint(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<TestRequest>,
) -> Response {
    let dialect = match validate_dialect(&body.kind, body.api_version.as_deref()) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let base_url = dialect.normalize_base(&body.base_url);
    if base_url.is_empty() || body.api_key.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "base_url and api_key are required");
    }
    if let Err(r) = check_endpoint(&claims, &base_url).await {
        return r;
    }
    // The check above runs once; a member's probe must also stay public at connect time
    // and through redirects, as their calls will.
    let http = if claims.is_superuser {
        state.http_client.clone()
    } else {
        nasiko_llm_router::public_only_client()
    };

    // Chat test (optional — only when a model is provided).
    let chat_ok = if let Some(ref model) = body.model {
        match probe_chat(&http, &dialect, &base_url, &body.api_key, model).await {
            Ok(()) => true,
            Err(reason) => {
                return ApiResponse::ok(
                    json!({ "chat_ok": false, "chat_error": reason, "models": [] }),
                    "Chat test failed",
                )
                .into_response();
            }
        }
    } else {
        false // not tested
    };

    // Fetch model list.
    let models = fetch_model_list(&http, &dialect, &base_url, &body.api_key).await;

    ApiResponse::ok(
        json!({ "chat_ok": chat_ok, "models": models }),
        "Endpoint test complete",
    )
    .into_response()
}

/// Fetch the model list from the dialect's listing endpoint.
async fn fetch_model_list(
    http: &reqwest::Client,
    dialect: &ProviderDialect,
    base_url: &str,
    api_key: &str,
) -> Vec<String> {
    let url = dialect.models_url(base_url);
    let resp = match dialect
        .authorize(http.get(&url), api_key)
        .timeout(PROBE_TIMEOUT)
        .send()
        .await
    {
        Ok(r) if r.status().is_success() => r,
        _ => return Vec::new(),
    };
    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    match dialect {
        // Bedrock control-plane: {"modelSummaries": [{"modelId": …, …}]}
        // Only include ACTIVE models that support the Converse API.
        ProviderDialect::BedrockConverse => body
            .get("modelSummaries")
            .and_then(|s| s.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|m| {
                        let active = m.pointer("/modelLifecycle/status").and_then(|s| s.as_str())
                            == Some("ACTIVE");
                        let converse_sync = m
                            .pointer("/inferenceAPIsSupported/converse/sync")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        let converse_stream = m
                            .pointer("/inferenceAPIsSupported/converse/streaming")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        active && (converse_sync || converse_stream)
                    })
                    .filter_map(|m| {
                        m.get("modelId")
                            .and_then(|id| id.as_str())
                            .map(String::from)
                    })
                    .collect()
            })
            .unwrap_or_default(),
        // OpenAI-compatible / Azure: {"data": [{"id": …}]} (or a bare array)
        _ => nasiko_llm_router::routing::catalog::model_ids(&body),
    }
}

/// Chat-test the endpoint with one tiny chat completion. A model listing answering
/// proves nothing about chat, and a later parse error is non-retryable (hard 500), so
/// a failed test is a 400. Returns a client-facing reason on failure.
///
/// No token cap is sent: `max_tokens` is rejected outright by reasoning models, and
/// `max_completion_tokens` by older Azure api-versions, so either one would fail
/// endpoints that chat perfectly well. A single-word prompt is cheap uncapped.
async fn probe_chat(
    http: &reqwest::Client,
    dialect: &ProviderDialect,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<(), String> {
    match dialect {
        ProviderDialect::BedrockConverse => {
            probe_chat_converse(http, base_url, api_key, model).await
        }
        _ => probe_chat_openai(http, dialect, base_url, api_key, model).await,
    }
}

/// Probe an OpenAI-compatible chat endpoint.
async fn probe_chat_openai(
    http: &reqwest::Client,
    dialect: &ProviderDialect,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<(), String> {
    let url = dialect.chat_url(base_url, model);
    let resp = dialect
        .authorize(http.post(&url), api_key)
        .timeout(PROBE_TIMEOUT)
        .json(&json!({
            "model": model,
            "messages": [{ "role": "user", "content": "ping" }],
        }))
        .send()
        .await
        .map_err(|e| format!("chat test request failed: {e}"))?;
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "chat test returned {status}: {}",
            body_snippet(&body)
        ));
    }
    match serde_json::from_str::<serde_json::Value>(&body) {
        Ok(v) if v.get("choices").is_some() => Ok(()),
        Ok(_) => Err("chat test reply did not contain `choices` (not OpenAI-compatible)".into()),
        Err(e) => Err(format!("chat test reply was not valid JSON: {e}")),
    }
}

/// Probe a Bedrock Converse endpoint. Tries the raw model ID first; if Bedrock
/// rejects it (INFERENCE_PROFILE model), retries with the region prefix.
async fn probe_chat_converse(
    http: &reqwest::Client,
    base_url: &str,
    api_key: &str,
    model: &str,
) -> Result<(), String> {
    use nasiko_llm_router::providers::bedrock_converse::{converse_model_id, prefixed_model_id};

    let model_id = converse_model_id(model, base_url);
    let converse_body = json!({
        "messages": [{ "role": "user", "content": [{ "text": "ping" }] }],
        "inferenceConfig": { "maxTokens": 20 }
    });

    let url = format!(
        "{}/model/{}/converse",
        base_url.trim_end_matches('/'),
        model_id
    );
    let resp = http
        .post(&url)
        .bearer_auth(api_key)
        .timeout(PROBE_TIMEOUT)
        .json(&converse_body)
        .send()
        .await
        .map_err(|e| format!("chat test request failed: {e}"))?;

    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();

    if !status.is_success() {
        // Retry with region prefix for INFERENCE_PROFILE models.
        let prefixed = prefixed_model_id(model, base_url);
        if prefixed != model_id {
            let url2 = format!(
                "{}/model/{}/converse",
                base_url.trim_end_matches('/'),
                prefixed
            );
            let resp2 = http
                .post(&url2)
                .bearer_auth(api_key)
                .timeout(PROBE_TIMEOUT)
                .json(&converse_body)
                .send()
                .await
                .map_err(|e| format!("chat test request failed (prefixed): {e}"))?;
            let status2 = resp2.status();
            let body2 = resp2.text().await.unwrap_or_default();
            if !status2.is_success() {
                return Err(format!(
                    "chat test returned {status2}: {}",
                    body_snippet(&body2)
                ));
            }
            return validate_converse_response(&body2);
        }
        return Err(format!(
            "chat test returned {status}: {}",
            body_snippet(&body)
        ));
    }
    validate_converse_response(&body)
}

fn validate_converse_response(body: &str) -> Result<(), String> {
    match serde_json::from_str::<serde_json::Value>(body) {
        Ok(v) if v.pointer("/output/message").is_some() => Ok(()),
        Ok(_) => Err(
            "chat test reply did not contain `output.message` (not Bedrock Converse shape)".into(),
        ),
        Err(e) => Err(format!("chat test reply was not valid JSON: {e}")),
    }
}

/// First 200 chars of an upstream error body, for a client-facing message.
fn body_snippet(body: &str) -> String {
    body.chars().take(200).collect()
}

#[derive(Deserialize)]
pub(crate) struct ListQuery {
    /// `managed`: every provider the caller manages, with its owner (workspace managers only).
    scope: Option<String>,
}

/// List the active custom providers the caller may use (keys masked), so the LLM
/// config screen can populate its provider selector. `?scope=managed` lists instead every
/// provider the caller may change; an admin cannot route through a member's provider, so
/// the default list does not widen.
pub(crate) async fn list(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<ListQuery>,
) -> Response {
    let caller = match claims.user_uuid() {
        Ok(u) => u,
        Err((status, msg)) => return err(status, msg),
    };
    let manages = crate::acl::manages_all(&state, &claims).await;
    let sql = match q.scope.as_deref() {
        None => format!(
            "SELECT {VIEW_COLS}, {} FROM custom_providers WHERE deleted_at IS NULL AND {} \
             ORDER BY display_name",
            can_manage_sql(),
            usable_by(1)
        ),
        Some("managed") if manages => format!(
            "SELECT {VIEW_COLS}, {}, \
                    (SELECT username FROM users o WHERE o.id = custom_providers.created_by) AS owner_name \
               FROM custom_providers WHERE deleted_at IS NULL \
                AND (created_by = $1 OR $2 OR {}) \
              ORDER BY display_name",
            can_manage_sql(),
            nasiko_llm_router::resolver::PUBLIC_ONLY_SQL
        ),
        Some("managed") => {
            return err(
                StatusCode::FORBIDDEN,
                "only a workspace admin can list every provider",
            );
        }
        Some(other) => return err(StatusCode::BAD_REQUEST, format!("unknown scope '{other}'")),
    };
    let rows = sqlx::query_as::<_, ProviderView>(&sql)
        .bind(caller)
        .bind(claims.is_superuser)
        .bind(manages)
        .fetch_all(&state.db)
        .await;
    match rows {
        Ok(r) => ApiResponse::ok(json!(r), "Custom providers retrieved").into_response(),
        Err(e) => internal("list", e),
    }
}

/// The discovered models for one provider (from `provider_models`, keyed by label).
pub(crate) async fn list_models(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> Response {
    let caller = match claims.user_uuid() {
        Ok(u) => u,
        Err((status, msg)) => return err(status, msg),
    };
    let label: Option<(String,)> = match sqlx::query_as(&format!(
        "SELECT label FROM custom_providers WHERE id = $2 AND deleted_at IS NULL AND {}",
        usable_by(1)
    ))
    .bind(caller)
    .bind(id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal("list_models label lookup", e),
    };
    let Some((label,)) = label else {
        return err(StatusCode::NOT_FOUND, "no such custom provider");
    };
    let models: Result<Vec<(String,)>, _> =
        sqlx::query_as("SELECT model FROM provider_models WHERE provider = $1 ORDER BY model")
            .bind(&label)
            .fetch_all(&state.db)
            .await;
    match models {
        Ok(rows) => {
            let models: Vec<String> = rows.into_iter().map(|(m,)| m).collect();
            ApiResponse::ok(json!({ "models": models }), "Models retrieved").into_response()
        }
        Err(e) => internal("list_models", e),
    }
}

/// Register a custom provider. The internal label is auto-generated
/// from the display name; the model list is discovered by catalog sync (and can also
/// be probed first via `POST /custom-providers/test`), so no model is required here.
pub(crate) async fn create(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<CreateRequest>,
) -> Response {
    let dialect = match validate_dialect(&body.kind, body.api_version.as_deref()) {
        Ok(d) => d,
        Err(msg) => return err(StatusCode::BAD_REQUEST, msg),
    };
    let display_name = body.display_name.trim();
    // The dialect owns URL normalization (Azure accepts both portal forms of the
    // resource URL), so what is stored is what dispatch will address.
    let base_url = dialect.normalize_base(&body.base_url);
    if display_name.is_empty() || base_url.is_empty() {
        return err(
            StatusCode::BAD_REQUEST,
            "display_name and base_url are required",
        );
    }
    if body.api_key.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "api_key is required");
    }
    if let Err(r) = check_endpoint(&claims, &base_url).await {
        return r;
    }

    // Auto-generate internal label from display name.
    let mut label = slugify(display_name);
    if RESERVED_LABELS.contains(&label.as_str()) {
        label = format!("{label}-custom");
    }

    let encrypted = SecretsCrypto::for_platform_settings().encrypt(body.api_key.trim());
    let created_by = match claims.user_uuid() {
        Ok(u) => u,
        Err((status, msg)) => return err(status, msg),
    };

    // Try insert; on label collision, append a suffix.
    let mut id: Option<Uuid> = None;
    for suffix in 0..10 {
        let candidate = if suffix == 0 {
            label.clone()
        } else {
            format!("{label}-{suffix}")
        };
        match sqlx::query_as::<_, (Uuid,)>(
            "INSERT INTO custom_providers \
               (label, display_name, base_url, kind, api_version, encrypted_api_key, \
                catalog_sync_enabled, created_by) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) RETURNING id",
        )
        .bind(&candidate)
        .bind(display_name)
        .bind(&base_url)
        .bind(dialect.kind())
        .bind(azure_api_version(&dialect))
        .bind(&encrypted)
        .bind(body.catalog_sync_enabled)
        .bind(created_by)
        .fetch_one(&state.db)
        .await
        {
            Ok((new_id,)) => {
                label = candidate;
                id = Some(new_id);
                break;
            }
            Err(sqlx::Error::Database(dbe)) if dbe.is_unique_violation() => continue,
            Err(e) => return internal("create insert", e),
        }
    }

    let Some(id) = id else {
        return err(
            StatusCode::CONFLICT,
            format!("could not generate a unique label for '{display_name}'"),
        );
    };

    // Sync the model catalog.
    let discovered =
        match nasiko_llm_router::routing::catalog::sync_one(&state.db, &state.http_client, &label)
            .await
        {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(%e, %label, "custom_providers: initial catalog sync failed");
                0
            }
        };

    // Sync pricing from Portkey so the new provider has cost data immediately
    // (the background loop runs every 24h — too long to wait).
    let priced = nasiko_llm_router::routing::pricing_sync::sync_one_provider(
        &state.db,
        &state.http_client,
        &label,
        &base_url,
    )
    .await;

    ApiResponse::created(
        json!({ "id": id, "label": label, "discovered_models": discovered, "priced_models": priced }),
        "Custom provider registered",
    )
    .into_response()
}

/// Update a custom provider (whoever may change it, see [`managed`]). A provided `api_key` rotates the stored
/// credential; the resolver reads the row per request, so a rotation takes effect on
/// the next call with no restart. `kind` is deliberately not updatable — changing the
/// dialect repoints every config on this label at a different URL shape, which is a
/// delete-and-re-register, not an edit.
pub(crate) async fn update(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
    Json(body): Json<UpdateRequest>,
) -> Response {
    // The dialect is immutable, but normalizing an updated base URL needs it, so read
    // the stored kind first.
    let provider = match managed(&state, &claims, id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    let (label, kind) = (provider.label.as_str(), provider.kind.as_str());
    // `api_version` is validated against the stored kind: supplying one for a plain
    // OpenAI endpoint is a no-op, and blanking Azure's would violate the DB CHECK.
    let api_version = body
        .api_version
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if kind == KIND_AZURE_OPENAI && body.api_version.is_some() && api_version.is_none() {
        return err(
            StatusCode::BAD_REQUEST,
            format!("api_version cannot be cleared for kind '{KIND_AZURE_OPENAI}'"),
        );
    }
    let dialect = ProviderDialect::from_kind(kind, api_version);

    // COALESCE keeps the existing value for any field left null; the key is
    // re-encrypted only when a new one is supplied.
    let encrypted = body
        .api_key
        .as_deref()
        .map(|k| SecretsCrypto::for_platform_settings().encrypt(k.trim()));
    let base_url = body.base_url.as_deref().map(|b| dialect.normalize_base(b));
    if let Err(msg) = validate_update(&body, base_url.as_deref()) {
        return err(StatusCode::BAD_REQUEST, msg);
    }
    // The stored key must not follow a new URL someone else chose.
    if base_url
        .as_deref()
        .is_some_and(|url| url != provider.base_url)
        && body.api_key.is_none()
        && claims.user_uuid().ok() != Some(provider.created_by)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({
                "error": "send the provider's API key with a new base_url",
                "code": "api_key_required",
            })),
        )
            .into_response();
    }
    if let Some(url) = &base_url
        && let Err(r) = check_endpoint(&claims, url).await
    {
        return r;
    }
    // The default model answers every request that names none, so it must be a chat model.
    if let Some(default_model) = body.default_model.as_deref() {
        let refusals = chat_models::refusals(&state.db, label, &[default_model]).await;
        if !refusals.is_empty() {
            return err(StatusCode::BAD_REQUEST, refusals.join("; "));
        }
    }
    let result = sqlx::query(
        "UPDATE custom_providers SET \
           display_name = COALESCE($2, display_name), \
           base_url = COALESCE($3, base_url), \
           encrypted_api_key = COALESCE($4, encrypted_api_key), \
           default_model = COALESCE($5, default_model), \
           catalog_sync_enabled = COALESCE($6, catalog_sync_enabled), \
           api_version = COALESCE($7, api_version) \
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(body.display_name.as_deref().map(str::trim))
    .bind(base_url)
    .bind(encrypted)
    .bind(body.default_model.as_deref().map(str::trim))
    .bind(body.catalog_sync_enabled)
    .bind(api_version)
    .execute(&state.db)
    .await;
    match result {
        Ok(r) if r.rows_affected() == 0 => err(StatusCode::NOT_FOUND, "no such custom provider"),
        Ok(_) => {
            audit(
                &state,
                &claims,
                id,
                provider.created_by,
                "custom_provider.update",
            )
            .await;
            ApiResponse::ok(json!({ "id": id }), "Custom provider updated").into_response()
        }
        Err(e) => internal("update", e),
    }
}

/// Soft-delete a custom provider. Blocked (409) while any `llm_configs` row still
/// names it — a dangling provider name would make the resolver fail on the next call.
pub(crate) async fn delete_provider(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> Response {
    let Managed {
        label, created_by, ..
    } = match managed(&state, &claims, id).await {
        Ok(p) => p,
        Err(r) => return r,
    };

    // Referential block: list the configs that still point at this provider.
    let refs: Vec<(String,)> = match sqlx::query_as(
        "SELECT name FROM llm_configs WHERE provider = $1 AND deleted_at IS NULL ORDER BY name",
    )
    .bind(&label)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal("delete ref check", e),
    };
    if !refs.is_empty() {
        let names: Vec<String> = refs.into_iter().map(|(n,)| n).collect();
        return (
            StatusCode::CONFLICT,
            Json(json!({
                "message": "provider is still referenced by LLM configs; repoint them first",
                "referencing_configs": names,
            })),
        )
            .into_response();
    }

    // Soft-delete the row and drop its catalog rows so the label stops appearing as a
    // phantom provider in the model dropdown.
    if let Err(e) = sqlx::query("UPDATE custom_providers SET deleted_at = now() WHERE id = $1")
        .bind(id)
        .execute(&state.db)
        .await
    {
        return internal("delete soft-delete", e);
    }
    let _ = sqlx::query("DELETE FROM provider_models WHERE provider = $1")
        .bind(&label)
        .execute(&state.db)
        .await;
    audit(&state, &claims, id, created_by, "custom_provider.delete").await;
    ApiResponse::ok(json!({ "id": id }), "Custom provider deleted").into_response()
}

/// A new API key from a paired phone, signed by the phone's key (ADR-0002: the phone may
/// replace a key, never a provider's address, kind or region).
#[derive(Deserialize)]
pub(crate) struct DeviceKeyRequest {
    api_key: String,
    payload: nasiko_hitl::attest::ProviderKeyPayload,
    /// Base64 DER ECDSA-SHA256 over `payload`'s canonical bytes.
    signature: String,
}

/// Replace a provider's API key from a paired phone (whoever may change it).
///
/// Only a device-bound session may call it, and the body must be signed by that device's
/// registered key over this provider, a digest of this key, this person and this device.
/// The key is tried against the provider's default model first; one that doesn't work is
/// refused with the provider's answer and nothing is stored. A working key is stored
/// encrypted, together with an account notice for the phone's person and the provider's
/// creator ([`crate::account_notices::ProviderKeyReplaced`]), then the model list is synced,
/// so the "can't reach" problem clears.
pub(crate) async fn replace_key_from_device(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
    Json(body): Json<DeviceKeyRequest>,
) -> Response {
    let Some(device_id) = claims.device_id else {
        return err(
            StatusCode::BAD_REQUEST,
            "a key from a phone must come from a paired device; the web app edits the provider",
        );
    };
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err((status, msg)) => return err(status, msg),
    };
    let api_key = body.api_key.trim();
    if api_key.is_empty() {
        return err(StatusCode::BAD_REQUEST, "api_key is required");
    }
    let label = match managed(&state, &claims, id).await {
        Ok(p) => p.label,
        Err(r) => return r,
    };
    let device: Option<(Vec<u8>, String, String)> = match sqlx::query_as(
        "SELECT pubkey_spki, name, platform FROM user_devices \
          WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(device_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(k) => k,
        Err(e) => return internal("device key lookup", e),
    };
    let Some((spki, device_name, platform)) = device else {
        return err(StatusCode::UNAUTHORIZED, "device revoked");
    };
    let skew = chrono::Duration::seconds(state.config.device_signature_skew_secs);
    if let Err(e) = nasiko_hitl::attest::verify_provider_key(
        &body.payload,
        &body.signature,
        id,
        api_key,
        user_id,
        device_id,
        &spki,
        chrono::Utc::now(),
        skew,
    ) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "signature_rejected", "reason": e.to_string() })),
        )
            .into_response();
    }

    // Try the key before storing it: the address, kind and model are the stored ones.
    // base_url, kind, api_version, default_model, display_name, created_by
    type ProviderRow = (String, String, Option<String>, Option<String>, String, Uuid);
    let row: Option<ProviderRow> = match sqlx::query_as(
        "SELECT base_url, kind, api_version, default_model, display_name, created_by \
           FROM custom_providers WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal("provider lookup", e),
    };
    let Some((base_url, kind, api_version, default_model, provider_name, provider_owner)) = row
    else {
        return err(StatusCode::NOT_FOUND, "no such custom provider");
    };
    let dialect = ProviderDialect::from_kind(&kind, api_version.as_deref());
    let http = if claims.is_superuser {
        state.http_client.clone()
    } else {
        nasiko_llm_router::public_only_client()
    };
    let tried = match default_model.as_deref() {
        Some(model) => probe_chat(&http, &dialect, &base_url, api_key, model).await,
        // No default model to call: a key that lists none is treated as one that doesn't work.
        None if fetch_model_list(&http, &dialect, &base_url, api_key)
            .await
            .is_empty() =>
        {
            Err("the provider listed no models with this key".to_owned())
        }
        None => Ok(()),
    };
    if let Err(reason) = tried {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({ "error": "key_rejected", "reason": reason })),
        )
            .into_response();
    }

    // The new key and the notice that tells the person commit together: a key is never
    // replaced from a phone without its notice.
    let encrypted = SecretsCrypto::for_platform_settings().encrypt(api_key);
    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(e) => return internal("replace key: begin", e),
    };
    match sqlx::query(
        "UPDATE custom_providers SET encrypted_api_key = $2 \
          WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .bind(&encrypted)
    .execute(&mut *tx)
    .await
    {
        Ok(done) if done.rows_affected() == 1 => {}
        // Deleted between the probe and now.
        Ok(_) => return err(StatusCode::NOT_FOUND, "no such custom provider"),
        Err(e) => return internal("replace key", e),
    }
    let replaced = crate::account_notices::ProviderKeyReplaced {
        user_id,
        device_id,
        device_name,
        platform,
        provider_id: id,
        provider_name,
        provider_owner,
    };
    if let Err(e) = state
        .account_notices
        .provider_key_replaced(&mut tx, &replaced)
        .await
    {
        return internal("replace key: notice", e);
    }
    if let Err(e) = tx.commit().await {
        return internal("replace key: commit", e);
    }
    tracing::info!(
        provider_id = %id,
        user_id = %user_id,
        device_id = %device_id,
        "custom provider key replaced from a paired device"
    );
    // After the commit: the key is in, whatever happens to this record.
    let entry = activity::Entry {
        kind: activity::Kind::ProviderKeyReplaced,
        subject_id: &id.to_string(),
        subject: &replaced.provider_name,
    };
    activity::record(&state.db, &claims, entry).await;
    audit(
        &state,
        &claims,
        id,
        provider_owner,
        "custom_provider.key_replace",
    )
    .await;
    match nasiko_llm_router::routing::catalog::sync_one(&state.db, &state.http_client, &label).await
    {
        Ok(n) => ApiResponse::ok(
            json!({ "discovered_models": n, "key_replaced": true }),
            "Key replaced",
        )
        .into_response(),
        // The key works (the probe answered); a sync that still fails is reported, the key stays.
        Err(e) => ApiResponse::ok(
            json!({ "discovered_models": 0, "key_replaced": true, "sync_error": e.to_string() }),
            "Key replaced; the model sync failed",
        )
        .into_response(),
    }
}

/// Refresh one provider's model list on demand (whoever may change it).
pub(crate) async fn sync_now(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<Uuid>,
) -> Response {
    let Managed {
        label, created_by, ..
    } = match managed(&state, &claims, id).await {
        Ok(p) => p,
        Err(r) => return r,
    };
    match nasiko_llm_router::routing::catalog::sync_one(&state.db, &state.http_client, &label).await
    {
        Ok(n) => {
            audit(&state, &claims, id, created_by, "custom_provider.sync").await;
            let entry = activity::Entry {
                kind: activity::Kind::ProviderSynced,
                subject_id: &id.to_string(),
                subject: &label,
            };
            activity::record(&state.db, &claims, entry).await;
            ApiResponse::ok(json!({ "discovered_models": n }), "Sync complete").into_response()
        }
        Err(e) => internal("sync", e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect_validation_rejects_unknown_kinds_and_missing_azure_version() {
        assert_eq!(
            validate_dialect(KIND_OPENAI, None),
            Ok(ProviderDialect::OpenAi)
        );
        // An api_version supplied for a plain endpoint is simply ignored.
        assert_eq!(
            validate_dialect(KIND_OPENAI, Some("2024-10-21")),
            Ok(ProviderDialect::OpenAi)
        );
        assert_eq!(
            validate_dialect(KIND_AZURE_OPENAI, Some(" 2024-10-21 ")),
            Ok(ProviderDialect::AzureOpenAi {
                api_version: "2024-10-21".into()
            })
        );
        // Azure without a version is a 400 here, not a constraint violation later.
        assert!(validate_dialect(KIND_AZURE_OPENAI, None).is_err());
        assert!(validate_dialect(KIND_AZURE_OPENAI, Some("   ")).is_err());
        assert_eq!(
            validate_dialect(KIND_BEDROCK_CONVERSE, None),
            Ok(ProviderDialect::BedrockConverse)
        );
        assert!(validate_dialect("bedrock", None).is_err());
    }

    fn update_request() -> UpdateRequest {
        UpdateRequest {
            display_name: None,
            base_url: None,
            api_version: None,
            api_key: None,
            default_model: None,
            catalog_sync_enabled: None,
        }
    }

    #[test]
    fn update_validation_refuses_blank_fields_but_not_omitted_ones() {
        // Nothing supplied keeps every stored value.
        assert_eq!(validate_update(&update_request(), None), Ok(()));
        let filled = UpdateRequest {
            display_name: Some("Together".into()),
            api_key: Some("sk-new".into()),
            default_model: Some("meta-llama/Llama-3-8b".into()),
            ..update_request()
        };
        assert_eq!(
            validate_update(&filled, Some("https://api.together.xyz/v1")),
            Ok(())
        );

        let blank_name = UpdateRequest {
            display_name: Some("   ".into()),
            ..update_request()
        };
        assert!(
            validate_update(&blank_name, None)
                .unwrap_err()
                .starts_with("display_name cannot be blank")
        );
        let blank_key = UpdateRequest {
            api_key: Some("".into()),
            ..update_request()
        };
        assert!(
            validate_update(&blank_key, None)
                .unwrap_err()
                .starts_with("api_key cannot be blank")
        );
        let blank_default = UpdateRequest {
            default_model: Some(" ".into()),
            ..update_request()
        };
        assert!(
            validate_update(&blank_default, None)
                .unwrap_err()
                .starts_with("default_model cannot be blank")
        );
        // The URL is judged after normalization: one that normalizes to nothing is blank.
        assert!(
            validate_update(&update_request(), Some(""))
                .unwrap_err()
                .starts_with("base_url cannot be blank")
        );
    }

    /// Serve `body` from `GET /v1/models` behind a bearer check and run the endpoint
    /// test's model fetch against it, the way an admin's registered base URL ends in `/v1`.
    async fn fetch_listed_models(body: serde_json::Value) -> Vec<String> {
        let mut server = mockito::Server::new_async().await;
        let listing = server
            .mock("GET", "/v1/models")
            .match_header("authorization", "Bearer test-key")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body.to_string())
            .create_async()
            .await;
        let models = fetch_model_list(
            &reqwest::Client::new(),
            &ProviderDialect::OpenAi,
            &format!("{}/v1", server.url()),
            "test-key",
        )
        .await;
        listing.assert_async().await;
        models
    }

    #[tokio::test]
    async fn model_list_reads_a_bare_array_listing_in_order() {
        // Together's shape: the model objects as the whole body, with no `data` wrapper.
        let models = fetch_listed_models(json!([
            {"id": "deepseek-ai/DeepSeek-V4.1-Flash", "object": "model", "type": "chat"},
            {"id": "BAAI/bge-base-en-v1.5", "object": "model", "type": "embedding"}
        ]))
        .await;
        assert_eq!(
            models,
            vec!["deepseek-ai/DeepSeek-V4.1-Flash", "BAAI/bge-base-en-v1.5"]
        );
    }

    #[tokio::test]
    async fn model_list_still_reads_the_data_envelope() {
        let models = fetch_listed_models(json!({
            "object": "list",
            "data": [{"id": "gpt-5.4", "object": "model"}, {"id": "gpt-5.4-mini", "object": "model"}]
        }))
        .await;
        assert_eq!(models, vec!["gpt-5.4", "gpt-5.4-mini"]);
    }

    #[test]
    fn only_azure_rows_store_an_api_version() {
        assert_eq!(azure_api_version(&ProviderDialect::OpenAi), None);
        assert_eq!(
            azure_api_version(&ProviderDialect::AzureOpenAi {
                api_version: "2024-10-21".into()
            }),
            Some("2024-10-21")
        );
    }
}
