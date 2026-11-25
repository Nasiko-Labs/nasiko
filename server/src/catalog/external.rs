//! Registration of external agents: A2A agents that run somewhere else, added by the URL of their
//! card or of the agent itself.
//!
//! `POST /api/agents/external` fetches the card, finds the agent's endpoint in it, and upserts the
//! agent as `workload_kind = 'external'`, `status = 'running'`. Nasiko never deploys these agents;
//! the resolver (`agent_resolver.rs`) sends their requests to the stored endpoint, so routing,
//! direct dispatch, MAF and the agent proxy reach them like any running agent.
//!
//! **Identity.** One agent per owner, endpoint and card name. The endpoint is the one the card
//! names, canonicalised and hashed into `metadata->>'endpoint_key'`, so a card URL and a base URL
//! for the same agent land on the same row, and registering it again keeps its id, tokens and
//! history. A new card name at the same endpoint is a new agent; any other card change updates
//! the row (`metadata->>'card_hash'` records which card was applied).

use std::sync::LazyLock;
use std::time::Duration;

use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use utoipa::ToSchema;
use uuid::Uuid;

use super::discovered::candidate_names;
use crate::agent_resolver::EXTERNAL_KIND;
use crate::agents::utils::apply_agent_card;
use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// Longest card name accepted; it ends up in indexed columns.
const MAX_NAME_CHARS: usize = 255;
/// Largest card accepted.
const MAX_CARD_BYTES: usize = 1024 * 1024;
/// Where a base URL's card is looked for, in order: the A2A 0.3+ name, then the older one.
const WELL_KNOWN_CARD_PATHS: [&str; 2] =
    ["/.well-known/agent-card.json", "/.well-known/agent.json"];
/// The refusal code for a card Nasiko cannot register an agent from.
const INVALID_CARD: &str = "invalid_card";
/// Hex characters of the endpoint hash kept as the identity key.
const ENDPOINT_KEY_CHARS: usize = 16;

/// Fetches cards. Redirects are not followed: the address check covers only the host it was
/// given, so a redirect could otherwise lead the server to a private address.
static CARD_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(|| {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .expect("card client")
});

pub fn router() -> Router<AppState> {
    Router::new().route("/agents/external", post(register_external_agent))
}

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct RegisterExternalRequest {
    /// The agent's card URL, or its base URL (the card is then looked for under `/.well-known/`).
    url: String,
    /// Read and check the card, and say which agent it would be, without writing anything.
    #[serde(default)]
    dry_run: bool,
}

/// `{ "data": RegisterExternalResponse }`, the standard envelope.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RegisterExternalEnvelope {
    data: RegisterExternalResponse,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct RegisterExternalResponse {
    /// The agent's id; on a dry run, the existing agent's id, or `null` for a new one.
    agent_id: Option<Uuid>,
    /// The catalog name; `null` on a dry run for a new agent.
    name: Option<String>,
    /// Whether this call added the agent.
    created: bool,
    /// The A2A endpoint Nasiko calls, as found in the card.
    endpoint: String,
    /// Where the card was read from.
    card_url: String,
    /// The card as the agent serves it.
    card: serde_json::Value,
}

#[utoipa::path(
    post,
    path = "/api/agents/external",
    tag = "catalog",
    request_body = RegisterExternalRequest,
    responses(
        (status = 201, description = "External agent added", body = RegisterExternalEnvelope),
        (status = 200, description = "Already registered (card refreshed), or a dry run", body = RegisterExternalEnvelope),
        (status = 400, description = "`invalid_url`, `private_address` or `invalid_card` (no usable name or endpoint)"),
        (status = 409, description = "`name_unavailable`: no free catalog name for the agent"),
        (status = 422, description = "`invalid_body`: the request is not the expected JSON"),
        (status = 502, description = "`card_unreachable`: no card could be read from the URL"),
    ),
)]
pub(crate) async fn register_external_agent(
    State(state): State<AppState>,
    claims: Claims,
    body: Bytes,
) -> Response {
    let owner_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(error) => return error.into_response(),
    };
    let body: RegisterExternalRequest = match serde_json::from_slice(&body) {
        Ok(body) => body,
        Err(error) => {
            return Refusal::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_body",
                format!("expected {{\"url\": string, \"dry_run\"?: bool}}: {error}"),
            )
            .into_response();
        }
    };
    match register(&state, owner_id, &body).await {
        Ok((status, response)) => data(status, response),
        Err(refusal) => refusal.into_response(),
    }
}

async fn register(
    state: &AppState,
    owner_id: Uuid,
    body: &RegisterExternalRequest,
) -> Result<(StatusCode, RegisterExternalResponse), Refusal> {
    let given = parse_http_url(body.url.trim(), "invalid_url")?;
    check_address(state, &given).await?;
    let (card_url, card) = fetch_card(&given).await?;
    let card_name = card_name(&card)?;
    let endpoint = card_endpoint(&card, &card_url)?;
    check_address(state, &endpoint).await?;
    let identity = Identity {
        owner_id,
        endpoint_key: endpoint_key(&endpoint),
        card_name,
    };

    let existing = find(&state.db, &identity).await.map_err(db_error)?;
    let (agent_id, name, created) = if body.dry_run {
        match existing {
            Some((id, name)) => (Some(id), Some(name), false),
            None => (None, None, false),
        }
    } else {
        let (id, name, created) = upsert(state, &identity, &endpoint, &card_url, &card, existing)
            .await
            .map_err(db_error)?
            .ok_or_else(|| {
                Refusal::new(
                    StatusCode::CONFLICT,
                    "name_unavailable",
                    format!("no free catalog name for agent '{}'", identity.card_name),
                )
            })?;
        // Card fields go through the same path as a deployed agent's card. A failure is logged
        // there and leaves the previous card, which registering again retries.
        apply_agent_card(&state.db, id, &card).await;
        (Some(id), Some(name), created)
    };

    let status = if created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        status,
        RegisterExternalResponse {
            agent_id,
            name,
            created,
            endpoint: canonical(&endpoint),
            card_url: card_url.to_string(),
            card,
        },
    ))
}

fn db_error(error: sqlx::Error) -> Refusal {
    Refusal::internal("external agent registration: database error", error)
}

// ─── URLs ────────────────────────────────────────────────────────────────────

/// `raw` as an http(s) URL with a host; refused with `code` otherwise.
fn parse_http_url(raw: &str, code: &'static str) -> Result<Url, Refusal> {
    let url = Url::parse(raw)
        .map_err(|e| Refusal::new(StatusCode::BAD_REQUEST, code, format!("invalid url: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            code,
            "url must be an http or https URL with a host",
        ));
    }
    Ok(url)
}

/// Refuses a private or internal address unless the server allows them, as for any agent
/// registered by URL (`AGENT_ALLOW_PRIVATE_URLS`).
async fn check_address(state: &AppState, url: &Url) -> Result<(), Refusal> {
    if state.config.agent_allow_private_urls {
        return Ok(());
    }
    nasiko_mcp_gateway::net::check_public_url(url.as_str())
        .await
        .map_err(|reason| {
            Refusal::new(
                StatusCode::BAD_REQUEST,
                "private_address",
                format!(
                    "agent url refused: {reason}. An agent on a private address needs \
                     AGENT_ALLOW_PRIVATE_URLS=true on the server."
                ),
            )
        })
}

/// Scheme, host, a port other than the scheme's default, and the path without a trailing `/`.
/// Query and fragment are dropped. Two spellings of one endpoint give one string.
fn canonical(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = url.path().trim_end_matches('/');
    format!("{}://{host}{port}{path}", url.scheme())
}

/// The endpoint without its path: what `agents.url` stores (the path is the card's
/// `transport_path`, which the resolver appends).
fn origin(url: &Url) -> String {
    let host = url.host_str().unwrap_or_default();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    format!("{}://{host}{port}", url.scheme())
}

fn endpoint_key(endpoint: &Url) -> String {
    let digest = hex::encode(Sha256::digest(canonical(endpoint).as_bytes()));
    digest[..ENDPOINT_KEY_CHARS].to_owned()
}

fn card_hash(card: &serde_json::Value) -> String {
    hex::encode(Sha256::digest(sorted_keys(card).to_string().as_bytes()))
}

/// The value with every object's keys in sorted order. `serde_json` keeps insertion order in
/// this workspace (a dependency enables `preserve_order`), so the same card served with its keys
/// in another order would otherwise hash differently.
fn sorted_keys(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            keys.into_iter()
                .map(|key| (key.clone(), sorted_keys(&map[key])))
                .collect::<serde_json::Map<_, _>>()
                .into()
        }
        serde_json::Value::Array(items) => items.iter().map(sorted_keys).collect(),
        other => other.clone(),
    }
}

fn is_loopback_host(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

// ─── Card ────────────────────────────────────────────────────────────────────

/// The URLs a card is looked for at: the given one when it names a JSON file, else the
/// well-known paths under it.
fn card_candidates(given: &Url) -> Vec<Url> {
    if given.path().ends_with(".json") {
        return vec![given.clone()];
    }
    let base = given.path().trim_end_matches('/');
    WELL_KNOWN_CARD_PATHS
        .iter()
        .map(|suffix| {
            let mut url = given.clone();
            url.set_path(&format!("{base}{suffix}"));
            url.set_query(None);
            url.set_fragment(None);
            url
        })
        .collect()
}

async fn fetch_card(given: &Url) -> Result<(Url, serde_json::Value), Refusal> {
    let mut last_error = String::new();
    for url in card_candidates(given) {
        match fetch_json(&url).await {
            Ok(card) => return Ok((url, card)),
            Err(error) => last_error = format!("{url}: {error}"),
        }
    }
    Err(Refusal::new(
        StatusCode::BAD_GATEWAY,
        "card_unreachable",
        format!("no agent card could be read ({last_error})"),
    ))
}

async fn fetch_json(url: &Url) -> Result<serde_json::Value, String> {
    let response = CARD_CLIENT
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "application/json")
        .send()
        .await
        .map_err(|e| e.without_url().to_string())?;
    if !response.status().is_success() {
        return Err(format!("HTTP {}", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_CARD_BYTES as u64)
    {
        return Err("card is too large".into());
    }
    let bytes = response.bytes().await.map_err(|e| e.to_string())?;
    if bytes.len() > MAX_CARD_BYTES {
        return Err("card is too large".into());
    }
    let card: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|e| format!("not JSON: {e}"))?;
    if !card.is_object() {
        return Err("not a JSON object".into());
    }
    Ok(card)
}

fn card_name(card: &serde_json::Value) -> Result<String, Refusal> {
    let name = card
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .unwrap_or_default();
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(Refusal::new(
            StatusCode::BAD_REQUEST,
            INVALID_CARD,
            "the card's name must be a 1-255 character string",
        ));
    }
    Ok(name.to_owned())
}

/// The agent's A2A endpoint, from the card. A bare path is taken against the card's own address.
/// So is an endpoint on a loopback host when the card came from elsewhere: agents behind a proxy
/// commonly keep the `http://localhost:<port>/` they were written with.
fn card_endpoint(card: &serde_json::Value, card_url: &Url) -> Result<Url, Refusal> {
    let written = nasiko_types::a2a::card_endpoint_url(card).ok_or_else(|| {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            INVALID_CARD,
            "the card names no endpoint (`url` or `supportedInterfaces[].url`)",
        )
    })?;
    let endpoint = card_url.join(written).map_err(|e| {
        Refusal::new(
            StatusCode::BAD_REQUEST,
            INVALID_CARD,
            format!("the card's endpoint is not a URL: {e}"),
        )
    })?;
    let endpoint = parse_http_url(endpoint.as_str(), INVALID_CARD)?;
    if is_loopback_host(&endpoint) && !is_loopback_host(card_url) {
        let mut rebased = card_url.clone();
        rebased.set_path(endpoint.path());
        rebased.set_query(None);
        rebased.set_fragment(None);
        return Ok(rebased);
    }
    Ok(endpoint)
}

// ─── Catalog ─────────────────────────────────────────────────────────────────

struct Identity {
    owner_id: Uuid,
    endpoint_key: String,
    card_name: String,
}

async fn find(db: &sqlx::PgPool, identity: &Identity) -> sqlx::Result<Option<(Uuid, String)>> {
    sqlx::query_as(
        "SELECT id, name FROM agents \
         WHERE owner_id = $1 AND workload_kind = $2 AND deleted_at IS NULL \
           AND metadata->>'endpoint_key' = $3 AND metadata->>'card_name' = $4",
    )
    .bind(identity.owner_id)
    .bind(EXTERNAL_KIND)
    .bind(&identity.endpoint_key)
    .bind(&identity.card_name)
    .fetch_optional(db)
    .await
}

/// The agent's id, catalog name and whether it was added. `None` when every candidate name is
/// taken. A known agent is pointed at the endpoint again and marked running.
async fn upsert(
    state: &AppState,
    identity: &Identity,
    endpoint: &Url,
    card_url: &Url,
    card: &serde_json::Value,
    existing: Option<(Uuid, String)>,
) -> sqlx::Result<Option<(Uuid, String, bool)>> {
    let metadata = serde_json::json!({
        "source": "external",
        "card_name": identity.card_name,
        "endpoint_key": identity.endpoint_key,
        "card_url": card_url.as_str(),
        "card_hash": card_hash(card),
    });
    if let Some((id, name)) = existing {
        refresh(&state.db, id, endpoint, &metadata).await?;
        return Ok(Some((id, name, false)));
    }
    let host = endpoint.host_str().unwrap_or_default();
    for name in candidate_names(&identity.card_name, host, None, false) {
        let inserted: Option<(Uuid, String)> = sqlx::query_as(
            "INSERT INTO agents (name, display_name, owner_id, url, status, workload_kind, \
                                 tags, metadata) \
             VALUES ($1, $2, $3, $4, 'running', $5, $6, $7) \
             ON CONFLICT DO NOTHING \
             RETURNING id, name",
        )
        .bind(&name)
        .bind(&identity.card_name)
        .bind(identity.owner_id)
        .bind(origin(endpoint))
        .bind(EXTERNAL_KIND)
        .bind(vec!["external", "a2a"])
        .bind(&metadata)
        .fetch_optional(&state.db)
        .await?;
        if let Some((id, name)) = inserted {
            return Ok(Some((id, name, true)));
        }
    }
    // A concurrent registration of the same agent took the identity first: that row is this one.
    match find(&state.db, identity).await? {
        Some((id, name)) => {
            refresh(&state.db, id, endpoint, &metadata).await?;
            Ok(Some((id, name, false)))
        }
        None => Ok(None),
    }
}

async fn refresh(
    db: &sqlx::PgPool,
    id: Uuid,
    endpoint: &Url,
    metadata: &serde_json::Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE agents SET url = $2, status = 'running', metadata = metadata || $3, \
                updated_at = now() \
         WHERE id = $1",
    )
    .bind(id)
    .bind(origin(endpoint))
    .bind(metadata)
    .execute(db)
    .await
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    #[test]
    fn two_spellings_of_one_endpoint_share_a_key() {
        let a = url("HTTPS://Agent.Example.com:443/a2a/?x=1#top");
        let b = url("https://agent.example.com/a2a");
        assert_eq!(canonical(&a), "https://agent.example.com/a2a");
        assert_eq!(endpoint_key(&a), endpoint_key(&b));
        assert_eq!(endpoint_key(&a).len(), ENDPOINT_KEY_CHARS);
    }

    #[test]
    fn different_paths_on_one_host_are_different_agents() {
        let a = url("https://agents.example.com/billing");
        let b = url("https://agents.example.com/support");
        assert_ne!(endpoint_key(&a), endpoint_key(&b));
    }

    #[test]
    fn a_base_url_is_searched_under_well_known_and_a_card_url_is_read_as_is() {
        let base = card_candidates(&url("https://a.example.com/agent/"));
        assert_eq!(
            base.iter().map(Url::as_str).collect::<Vec<_>>(),
            [
                "https://a.example.com/agent/.well-known/agent-card.json",
                "https://a.example.com/agent/.well-known/agent.json",
            ]
        );
        let card = card_candidates(&url("https://a.example.com/card.json"));
        assert_eq!(card, [url("https://a.example.com/card.json")]);
    }

    #[test]
    fn a_loopback_endpoint_in_a_card_served_elsewhere_takes_the_cards_host() {
        let card = json!({"name": "a", "url": "http://localhost:8000/rpc"});
        let endpoint = card_endpoint(
            &card,
            &url("https://a.example.com/.well-known/agent-card.json"),
        )
        .unwrap();
        assert_eq!(endpoint.as_str(), "https://a.example.com/rpc");
    }

    #[test]
    fn a_relative_endpoint_is_taken_against_the_card_address() {
        let card = json!({"name": "a", "url": "/a2a"});
        let endpoint =
            card_endpoint(&card, &url("http://10.0.0.5:9000/.well-known/agent.json")).unwrap();
        assert_eq!(endpoint.as_str(), "http://10.0.0.5:9000/a2a");
    }

    #[test]
    fn the_1_0_jsonrpc_interface_wins_over_the_top_level_url() {
        let card = json!({
            "name": "a",
            "url": "https://a.example.com/old",
            "supportedInterfaces": [
                {"protocolBinding": "GRPC", "url": "https://a.example.com/grpc"},
                {"protocolBinding": "JSONRPC", "url": "https://a.example.com/rpc"},
            ],
        });
        let endpoint = card_endpoint(&card, &url("https://a.example.com/c.json")).unwrap();
        assert_eq!(endpoint.path(), "/rpc");
    }

    #[test]
    fn a_card_without_a_name_or_endpoint_is_refused() {
        assert!(card_name(&json!({"url": "https://a.example.com"})).is_err());
        assert!(card_name(&json!({"name": "  "})).is_err());
        assert!(card_endpoint(&json!({"name": "a"}), &url("https://a.example.com")).is_err());
    }

    #[test]
    fn the_card_hash_ignores_key_order() {
        let a: serde_json::Value = serde_json::from_str(r#"{"name":"a","url":"u"}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"url":"u","name":"a"}"#).unwrap();
        assert_eq!(card_hash(&a), card_hash(&b));
    }
}
