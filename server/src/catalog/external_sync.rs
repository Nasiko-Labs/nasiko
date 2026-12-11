//! `POST /api/agents/{id}/sync`: read an external agent's card again, from its stored card URL or,
//! when the agent moved, from a new one.
//!
//! Nasiko never re-reads a card or re-resolves an address on its own: the address is checked when
//! the agent is registered and at every sync, and nothing changes in between. An owner whose agent
//! moved (a new host, a DNS change) or whose card changed runs Sync. It keeps the row, so the
//! agent's id, credentials and history stay; it re-runs the public-address check, re-applies the
//! card, re-derives the endpoint key and the auth scheme, and probes the endpoint (`running` or
//! `unreachable`).
//!
//! Two syncs are refused rather than done: a card with another name is a new agent (register it),
//! and an address where the owner already has this agent registered would make two rows one.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Deserialize;
use utoipa::ToSchema;

use super::external::{
    ExternalAgentResponse, Identity, card_hash, db_error, endpoint_key, find, owned_external_agent,
    parse_http_url, probe, read_card, refresh, status_for, store_transport_path,
};
use crate::agents::utils::apply_agent_card;
use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

pub fn router() -> Router<AppState> {
    Router::new().route("/agents/{id}/sync", post(sync_external_agent))
}

#[derive(Debug, Default, Deserialize, ToSchema)]
pub(crate) struct SyncExternalRequest {
    /// Where the agent is now: its card URL or base URL. Omitted, the stored card URL is read again.
    #[serde(default)]
    url: Option<String>,
}

#[utoipa::path(
    post,
    path = "/api/agents/{id}/sync",
    tag = "catalog",
    params(("id" = uuid::Uuid, Path, description = "External agent id")),
    request_body(content = SyncExternalRequest, description = "Optional; an empty body reads the stored card URL again"),
    responses(
        (status = 200, description = "Card applied; `status` says whether the endpoint answered", body = super::external::ExternalAgentEnvelope),
        (status = 400, description = "`invalid_url`, `private_address`, `invalid_card` or `unsupported_protocol`"),
        (status = 404, description = "`agent_not_found`: no such agent, or not yours"),
        (status = 409, description = "`not_external`; `card_name_changed` (a new agent: register it); or `identity_taken` (you already have this agent at that address)"),
        (status = 422, description = "`invalid_body`"),
        (status = 502, description = "`card_unreachable`"),
    ),
)]
pub(crate) async fn sync_external_agent(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    match sync(&state, &claims, &id, &body).await {
        Ok(response) => data(StatusCode::OK, response),
        Err(refusal) => refusal.into_response(),
    }
}

async fn sync(
    state: &AppState,
    claims: &Claims,
    raw_id: &str,
    body: &[u8],
) -> Result<ExternalAgentResponse, Refusal> {
    let request: SyncExternalRequest = if body.iter().all(u8::is_ascii_whitespace) {
        SyncExternalRequest::default()
    } else {
        serde_json::from_slice(body).map_err(|error| {
            Refusal::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_body",
                format!("expected {{\"url\"?: string}}: {error}"),
            )
        })?
    };
    let agent = owned_external_agent(state, claims, raw_id).await?;
    let stored = |key: &str| {
        agent
            .metadata
            .get(key)
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let source = match request.url.as_deref().map(str::trim) {
        Some(url) => parse_http_url(url, "invalid_url")?,
        None => {
            let card_url = stored("card_url").ok_or_else(|| {
                Refusal::new(
                    StatusCode::BAD_REQUEST,
                    "invalid_url",
                    "this agent has no stored card URL; pass the URL it is at now",
                )
            })?;
            parse_http_url(&card_url, "invalid_url")?
        }
    };

    let read = read_card(state, &source).await?;
    let registered_name = stored("card_name").unwrap_or_default();
    if read.card_name != registered_name {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "card_name_changed",
            format!(
                "the card is now named '{}', not '{registered_name}'; a renamed card is a new \
                 agent, so register it",
                read.card_name
            ),
        ));
    }
    let identity = Identity {
        owner_id: agent.owner_id,
        endpoint_key: endpoint_key(&read.endpoint),
        card_name: read.card_name.clone(),
    };
    if let Some(other) = find(&state.db, &identity).await.map_err(db_error)?
        && other.id != agent.id
    {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "identity_taken",
            format!(
                "you already have this agent registered at that address, as '{}'",
                other.name
            ),
        ));
    }

    let card_changed = stored("card_hash").as_deref() != Some(card_hash(&read.card).as_str());
    let reachable = probe(&read.endpoint).await;
    let metadata = read.metadata(None);
    let credential_set = refresh(
        &state.db,
        agent.id,
        &read.endpoint,
        &metadata,
        status_for(reachable),
    )
    .await
    .map_err(|error| match &error {
        // A concurrent registration took the identity between the check and the write.
        sqlx::Error::Database(db) if db.is_unique_violation() => Refusal::new(
            StatusCode::CONFLICT,
            "identity_taken",
            "you already have this agent registered at that address",
        ),
        _ => db_error(error),
    })?;
    apply_agent_card(&state.db, agent.id, &read.card).await;
    store_transport_path(&state.db, agent.id, &read.endpoint)
        .await
        .map_err(db_error)?;
    let actor_id = claims.user_uuid().unwrap_or(agent.owner_id);
    super::external::record_xray(state, agent.id, actor_id, &read, reachable).await;
    Ok(read.response(
        Some((agent.id, agent.name)),
        false,
        reachable,
        card_changed,
        credential_set,
    ))
}
