//! OTLP/HTTP ingest for agents that run outside Nasiko (`POST /api/otlp/v1/{traces,logs}`).
//!
//! A deployed agent exports to the collector on its own node; an external agent cannot reach
//! it, so it exports here with the environment `POST /api/agents/{id}/connect` hands out
//! (`OTEL_EXPORTER_OTLP_ENDPOINT={server}/api/otlp`, its gateway credential in
//! `OTEL_EXPORTER_OTLP_HEADERS`). The request is authenticated, its resource is stamped with the
//! agent's identity from the credential (an agent cannot report as another), and it is
//! forwarded to the collector's OTLP/HTTP endpoint, from where it reaches Tempo and Loki like any
//! deployed agent's telemetry.
//!
//! Mounted outside `require_auth`: the caller is an agent holding its own credential, never a
//! user session.

mod wire;

use std::io::Read;
use std::time::Duration;

use axum::{
    Extension, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::post,
};
use uuid::Uuid;

use crate::rate_limit::{RateLimitStore, RateLimiter};
use crate::refusal::Refusal;
use crate::state::AppState;

const PROTOBUF: &str = "application/x-protobuf";
const JSON: &str = "application/json";
/// What a client over its per-minute budget is told to wait.
const RETRY_AFTER_SECS: u64 = 60;

pub fn router(state: &AppState) -> Router<AppState> {
    let limiter = OtlpLimiter(RateLimiter::new(
        &RateLimitStore::Redis(state.redis.clone()),
        "otlp",
        state.config.otlp_ingest_rate_limit_per_minute,
        Duration::from_secs(60),
    ));
    Router::new()
        .route("/otlp/v1/{signal}", post(ingest))
        .layer(Extension(limiter))
}

#[derive(Clone)]
struct OtlpLimiter(RateLimiter);

/// The signals accepted: the collector's OTLP/HTTP receiver serves each at `/v1/{signal}`.
fn known_signal(signal: &str) -> bool {
    matches!(signal, "traces" | "logs")
}

/// The body is read here rather than by an extractor, so an oversized one is refused with the
/// standard error body, like every other refusal of this route.
async fn ingest(
    State(state): State<AppState>,
    Extension(OtlpLimiter(limiter)): Extension<OtlpLimiter>,
    Path(signal): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    match ingest_inner(&state, &limiter, &signal, &headers, body).await {
        Ok(response) => response,
        Err(refusal) => refusal.into_response(),
    }
}

async fn ingest_inner(
    state: &AppState,
    limiter: &RateLimiter,
    signal: &str,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, Refusal> {
    if !known_signal(signal) {
        return Err(Refusal::new(
            StatusCode::NOT_FOUND,
            "unknown_signal",
            "OTLP signals accepted here: traces, logs",
        ));
    }
    let (agent_id, agent_name) = authenticate(state, headers).await?;
    if !limiter.allow(&agent_id.to_string()).await {
        return Err(Refusal::rate_limited(
            "otlp_rate_limited",
            "OTLP export rate limit reached",
            RETRY_AFTER_SECS,
        ));
    }
    let collector = state
        .config
        .coding_agent_otlp_endpoint
        .as_deref()
        .ok_or_else(|| {
            Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "otlp_ingest_not_configured",
                "OTLP ingest is not configured on this server",
            )
        })?;

    let max = state.config.otlp_ingest_max_body_bytes;
    // On the wire as well as inflated (`decompress`): a compressed body is never larger.
    let body = axum::body::to_bytes(body, max)
        .await
        .map_err(|_| too_large())?;
    let body = decompress(headers, &body, max)?;
    let uuid = agent_id.to_string();
    let attrs = [
        ("service.name", agent_name.as_str()),
        ("agent.id", agent_name.as_str()),
        (
            nasiko_observability::injector::AGENT_UUID_RESOURCE_ATTR,
            uuid.as_str(),
        ),
    ];
    let content_type = media_type(headers);
    let stamped = match content_type.as_str() {
        PROTOBUF => wire::stamp_protobuf(&body, &attrs),
        JSON => wire::stamp_json(&body, &attrs),
        _ => {
            return Err(Refusal::new(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "unsupported_media_type",
                "OTLP body must be application/x-protobuf or application/json",
            ));
        }
    }
    .map_err(|reason| Refusal::new(StatusCode::BAD_REQUEST, "invalid_otlp", reason))?;

    forward(state, collector, signal, &content_type, stamped).await
}

fn too_large() -> Refusal {
    Refusal::new(
        StatusCode::PAYLOAD_TOO_LARGE,
        "payload_too_large",
        "OTLP body is larger than this server accepts",
    )
}

/// The agent the bearer credential belongs to: its MCP gateway credential, the one an external
/// agent is given for every Nasiko service.
async fn authenticate(state: &AppState, headers: &HeaderMap) -> Result<(Uuid, String), Refusal> {
    let unauthorized = || {
        Refusal::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "missing or invalid agent credential",
        )
    };
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(unauthorized)?;
    let agent_id = nasiko_mcp_gateway::agent_tokens::authenticate(&state.db, token)
        .await
        .map_err(internal)?
        .ok_or_else(unauthorized)?;
    let name: String =
        sqlx::query_scalar("SELECT name FROM agents WHERE id = $1 AND deleted_at IS NULL")
            .bind(agent_id)
            .fetch_optional(&state.db)
            .await
            .map_err(internal)?
            .ok_or_else(unauthorized)?;
    Ok((agent_id, name))
}

/// The body as sent, or inflated when gzip-encoded (the OTLP exporters' one compression).
fn decompress(headers: &HeaderMap, body: &[u8], max: usize) -> Result<Vec<u8>, Refusal> {
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("identity")
        .trim()
        .to_ascii_lowercase();
    match encoding.as_str() {
        "identity" | "" => Ok(body.to_vec()),
        "gzip" => {
            let mut inflated = Vec::new();
            flate2::read::GzDecoder::new(body)
                .take(max as u64 + 1)
                .read_to_end(&mut inflated)
                .map_err(|e| {
                    Refusal::new(
                        StatusCode::BAD_REQUEST,
                        "invalid_otlp",
                        format!("bad gzip body: {e}"),
                    )
                })?;
            if inflated.len() > max {
                return Err(too_large());
            }
            Ok(inflated)
        }
        other => Err(Refusal::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_encoding",
            format!("unsupported content-encoding '{other}'; use gzip or none"),
        )),
    }
}

fn media_type(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Sends the stamped request to the collector. A success relays the collector's answer, which is
/// the OTLP response the exporter expects; a refusal is turned into this route's error body.
async fn forward(
    state: &AppState,
    collector: &str,
    signal: &str,
    content_type: &str,
    body: Vec<u8>,
) -> Result<Response, Refusal> {
    let url = format!("{}/v1/{signal}", collector.trim_end_matches('/'));
    let unavailable = || {
        Refusal::new(
            StatusCode::BAD_GATEWAY,
            "collector_unavailable",
            "the telemetry collector is unavailable",
        )
    };
    let upstream = state
        .http_client
        .post(&url)
        .header(header::CONTENT_TYPE, content_type)
        .body(body)
        .send()
        .await
        .map_err(|error| {
            tracing::warn!(%error, %url, "OTLP ingest: collector unreachable");
            unavailable()
        })?;
    let status = upstream.status();
    if !status.is_success() {
        let detail = upstream.text().await.unwrap_or_default();
        tracing::warn!(%status, %url, %detail, "OTLP ingest: the collector refused an export");
        return Err(if status.is_client_error() && status.as_u16() != 429 {
            Refusal::new(
                StatusCode::BAD_REQUEST,
                "invalid_otlp",
                "the telemetry collector rejected the export",
            )
        } else {
            unavailable()
        });
    }
    let upstream_type = upstream.headers().get(header::CONTENT_TYPE).cloned();
    let bytes = upstream.bytes().await.unwrap_or_default();
    let mut response = (StatusCode::OK, bytes).into_response();
    if let Some(value) = upstream_type {
        response.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    Ok(response)
}

fn internal(error: sqlx::Error) -> Refusal {
    Refusal::internal("OTLP ingest: database error", error)
}
