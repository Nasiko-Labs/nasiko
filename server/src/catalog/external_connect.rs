//! `POST /api/agents/{id}/connect`: the environment an external agent runs with to use Nasiko's
//! LLM router, MCP gateway and OpenTelemetry ingest.
//!
//! A deployed agent gets these at deploy time from the platform's injectors; an external agent
//! runs somewhere Nasiko cannot reach into, so its owner is handed the same variables to set.
//! They are built by the same injectors (`nasiko_llm_router::inject_llm_env`, `McpInjector`,
//! `OtelInjector`), pointed at the server's public address, so the two can never disagree.
//!
//! Each call mints fresh credentials and shows them once: the router key (a new agent JWT) and
//! the agent's MCP gateway credential, which is rotated. The gateway credential also
//! authenticates OTLP export (`otlp_ingest.rs`), so an agent has one credential to keep.

use std::collections::{BTreeMap, HashMap};

use axum::{
    Router,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use nasiko_mcp_gateway::McpInjector;
use nasiko_observability::{AgentContext, InstrumentationInjector, OtelInjector};
use serde::Serialize;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::agent_resolver::EXTERNAL_KIND;
use crate::agents::deploy_env::server_public_base;
use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// Where the server ingests OTLP, under its public base. The OTel SDKs append `/v1/traces`
/// and `/v1/logs`.
pub(crate) const OTLP_INGEST_PATH: &str = "/api/otlp";
/// The OTLP protocol external agents export with. HTTP, since the ingest is an HTTP route.
const OTLP_PROTOCOL: &str = "http/protobuf";
/// The env var the OTel SDKs read extra export headers from (`key=value`, URL-encoded).
const OTLP_HEADERS_VAR: &str = "OTEL_EXPORTER_OTLP_HEADERS";
const GATEWAY_TOKEN_VAR: &str = "MCP_GATEWAY_TOKEN";

pub fn router() -> Router<AppState> {
    Router::new().route("/agents/{id}/connect", post(connect_external_agent))
}

/// `{ "data": ConnectResponse }`, the standard envelope.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ConnectEnvelope {
    data: ConnectResponse,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ConnectResponse {
    agent_id: Uuid,
    /// Every variable to set on the agent, by name.
    env: BTreeMap<String, String>,
    /// The same variables as `NAME=value` lines, ready to save as a `.env` file.
    env_file: String,
}

#[utoipa::path(
    post,
    path = "/api/agents/{id}/connect",
    tag = "catalog",
    params(("id" = Uuid, Path, description = "External agent id")),
    responses(
        (status = 200, description = "The agent's environment; its credentials are shown only now", body = ConnectEnvelope),
        (status = 404, description = "`agent_not_found`: no such agent, or not the caller's (the same answer, so ownership is not probed)"),
        (status = 409, description = "`not_external`: a deployed agent gets its environment at deploy"),
        (status = 503, description = "`public_url_not_configured` or `llm_router_not_configured`"),
    ),
)]
pub(crate) async fn connect_external_agent(
    State(state): State<AppState>,
    claims: Claims,
    Path(agent_id): Path<String>,
) -> Response {
    let Ok(agent_id) = agent_id.parse::<Uuid>() else {
        return not_found().into_response();
    };
    match connect(&state, &claims, agent_id).await {
        Ok(response) => data(StatusCode::OK, response),
        Err(refusal) => refusal.into_response(),
    }
}

fn not_found() -> Refusal {
    Refusal::new(StatusCode::NOT_FOUND, "agent_not_found", "agent not found")
}

#[derive(sqlx::FromRow)]
struct AgentRow {
    owner_id: Uuid,
    name: String,
    workload_kind: String,
    version: Option<String>,
}

async fn connect(
    state: &AppState,
    claims: &Claims,
    agent_id: Uuid,
) -> Result<ConnectResponse, Refusal> {
    let caller = claims.user_uuid().map_err(|_| {
        Refusal::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "a user session is required",
        )
    })?;
    let agent: AgentRow = sqlx::query_as(
        "SELECT owner_id, name, workload_kind, version FROM agents \
         WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_error)?
    .ok_or_else(not_found)?;
    if agent.owner_id != caller && !claims.is_superuser {
        return Err(not_found());
    }
    if agent.workload_kind != EXTERNAL_KIND {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "not_external",
            "only an external agent is connected this way; a deployed agent gets its \
             environment at deploy",
        ));
    }
    let gateway_url = state
        .config
        .mcp_gateway_public_url
        .as_deref()
        .filter(|url| server_public_base(url).is_some())
        .ok_or_else(|| {
            tracing::warn!(
                "external agent connect: MCP_GATEWAY_PUBLIC_URL must be the server's public \
                 /api/mcp URL"
            );
            Refusal::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "public_url_not_configured",
                "this server has no public address configured for agents",
            )
        })?;
    let base = server_public_base(gateway_url).unwrap_or_default();

    let mut env = HashMap::new();
    llm_env(&mut env, base, agent_id, agent.owner_id)?;
    let token = nasiko_mcp_gateway::agent_tokens::mint(&state.db, agent_id)
        .await
        .map_err(db_error)?;
    env.insert(GATEWAY_TOKEN_VAR.into(), token.clone());
    let ctx = AgentContext {
        agent_id: agent.name,
        agent_uuid: Some(agent_id.to_string()),
        tenant_id: None,
        version: agent.version,
        capture_content: state.config.otel_capture_content,
        otel_collector_endpoint: format!("{base}{OTLP_INGEST_PATH}"),
        otel_protocol: OTLP_PROTOCOL.into(),
    };
    McpInjector {
        gateway_public_url: Some(gateway_url.to_owned()),
    }
    .inject(&mut env, &ctx);
    OtelInjector.inject(&mut env, &ctx);
    env.insert(OTLP_HEADERS_VAR.into(), otlp_headers(&token));

    let env: BTreeMap<String, String> = env.into_iter().collect();
    let env_file = env
        .iter()
        .map(|(name, value)| format!("{name}={value}\n"))
        .collect();
    Ok(ConnectResponse {
        agent_id,
        env,
        env_file,
    })
}

/// The router's base URLs and a fresh key for every SDK it serves, as a deploy writes them,
/// with the server's public address in place of the in-cluster one.
fn llm_env(
    env: &mut HashMap<String, String>,
    base: &str,
    agent_id: Uuid,
    owner_id: Uuid,
) -> Result<(), Refusal> {
    let mut cfg = nasiko_llm_router::GatewayConfig::from_env();
    cfg.llm_gateway_base_url = base.to_owned();
    let ctx = nasiko_llm_router::LlmInjectCtx {
        agent_id: agent_id.to_string(),
        owner_id: owner_id.to_string(),
    };
    nasiko_llm_router::inject_llm_env(env, &ctx, &cfg).map_err(|error| {
        tracing::warn!(%error, "external agent connect: the LLM router is not configured");
        Refusal::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "llm_router_not_configured",
            "the LLM router is not configured on this server",
        )
    })
}

/// `OTEL_EXPORTER_OTLP_HEADERS` carrying the gateway credential. The SDKs URL-decode values,
/// so the space after `Bearer` is written `%20`.
fn otlp_headers(token: &str) -> String {
    format!("Authorization=Bearer%20{token}")
}

fn db_error(error: sqlx::Error) -> Refusal {
    Refusal::internal("external agent connect: database error", error)
}
