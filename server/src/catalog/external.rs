//! Registration of external agents: A2A agents that run somewhere else, added by the URL of their
//! card or of the agent itself.
//!
//! `POST /api/agents/external` fetches the card, finds the agent's endpoint in it, and upserts the
//! agent as `workload_kind = 'external'`. Nasiko never deploys these agents;
//! the resolver (`agent_resolver.rs`) sends their requests to the stored endpoint, so routing,
//! direct dispatch, MAF and the agent proxy reach them like any running agent.
//!
//! **Identity.** One agent per owner, endpoint and card name. The endpoint is the one the card
//! names, canonicalised and hashed into `metadata->>'endpoint_key'`, so a card URL and a base URL
//! for the same agent land on the same row, and registering it again keeps its id, tokens and
//! history. A new card name at the same endpoint is a new agent; any other card change updates
//! the row (`metadata->>'card_hash'` records which card was applied). Registering under a new
//! name marks the owner's old agent at that endpoint `unreachable`, with the reason.
//!
//! **Reachability.** The endpoint is probed when the agent is registered or synced
//! (`external_sync.rs`): `running` when it answers, `unreachable` (not routable) when it does not.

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
use super::external_auth::{AuthScheme, CardAuth, card_auth};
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
/// The status of an external agent Nasiko cannot reach (OSS migration `0127`).
pub(crate) const UNREACHABLE: &str = "unreachable";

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

/// `{ "data": ExternalAgentResponse }`, the standard envelope.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ExternalAgentEnvelope {
    data: ExternalAgentResponse,
}

/// An external agent as registration and sync leave it.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct ExternalAgentResponse {
    /// The agent's id; on a dry run, the existing agent's id, or `null` for a new one.
    pub(super) agent_id: Option<Uuid>,
    /// The catalog name; `null` on a dry run for a new agent.
    pub(super) name: Option<String>,
    /// Whether this call added the agent.
    pub(super) created: bool,
    /// `running` when the endpoint answered, `unreachable` when it did not (routing skips it
    /// until a sync finds it answering).
    pub(super) status: &'static str,
    /// The A2A endpoint Nasiko calls, as found in the card.
    pub(super) endpoint: String,
    /// Where the card was read from.
    pub(super) card_url: String,
    /// Whether the card differs from the one applied before (always `false` for a new agent).
    pub(super) card_changed: bool,
    /// The scheme the card asks callers to authenticate with, when Nasiko can send it; set its
    /// value with `PUT /api/agents/{id}/credential`.
    pub(super) auth: Option<AuthScheme>,
    /// Schemes the card declares that Nasiko cannot send (OAuth 2, OpenID Connect, mutual TLS, a
    /// key outside a header). Empty when there are none.
    pub(super) auth_unsupported: Vec<String>,
    /// Whether a credential is stored for the agent.
    pub(super) credential_set: bool,
    /// The card as the agent serves it.
    pub(super) card: serde_json::Value,
}

#[utoipa::path(
    post,
    path = "/api/agents/external",
    tag = "catalog",
    request_body = RegisterExternalRequest,
    responses(
        (status = 201, description = "External agent added", body = ExternalAgentEnvelope),
        (status = 200, description = "Already registered (card refreshed), or a dry run", body = ExternalAgentEnvelope),
        (status = 400, description = "`invalid_url`, `private_address`, `invalid_card` (no usable name or endpoint) or `unsupported_protocol`"),
        (status = 402, description = "The distribution's agent limit refuses a new agent (re-registering an existing one is allowed)"),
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

/// A card read from an agent, checked, with what Nasiko derives from it.
pub(super) struct ReadCard {
    pub(super) card_url: Url,
    pub(super) card: serde_json::Value,
    pub(super) card_name: String,
    pub(super) endpoint: Url,
    pub(super) auth: CardAuth,
}

impl ReadCard {
    /// What `agents.metadata` records about the card (merged into the row's metadata).
    pub(super) fn metadata(&self, status_reason: Option<&str>) -> serde_json::Value {
        let auth = match &self.auth {
            CardAuth::Supported(scheme) => serde_json::to_value(scheme).unwrap_or_default(),
            _ => serde_json::Value::Null,
        };
        serde_json::json!({
            "source": "external",
            "card_name": self.card_name,
            "endpoint_key": endpoint_key(&self.endpoint),
            "card_url": self.card_url.as_str(),
            "card_hash": card_hash(&self.card),
            "auth": auth,
            "status_reason": status_reason,
        })
    }

    pub(super) fn response(
        self,
        agent: Option<(Uuid, String)>,
        created: bool,
        reachable: bool,
        card_changed: bool,
        credential_set: bool,
    ) -> ExternalAgentResponse {
        let (auth, auth_unsupported) = match self.auth {
            CardAuth::Supported(scheme) => (Some(scheme), Vec::new()),
            CardAuth::Unsupported(names) => (None, names),
            CardAuth::None => (None, Vec::new()),
        };
        let (agent_id, name) = agent.unzip();
        ExternalAgentResponse {
            agent_id,
            name,
            created,
            status: status_for(reachable),
            endpoint: canonical(&self.endpoint),
            card_url: self.card_url.to_string(),
            card_changed,
            auth,
            auth_unsupported,
            credential_set,
            card: self.card,
        }
    }
}

/// Reads and checks the card at `given` (a card URL or the agent's base URL): its address and the
/// endpoint's are public (unless the server allows private ones), it has a name and an endpoint,
/// and it speaks an A2A version Nasiko does.
pub(super) async fn read_card(state: &AppState, given: &Url) -> Result<ReadCard, Refusal> {
    check_address(state, given).await?;
    let (card_url, card) = fetch_card(given).await?;
    let card_name = card_name(&card)?;
    check_protocol(&card)?;
    let endpoint = card_endpoint(&card, &card_url)?;
    check_address(state, &endpoint).await?;
    let auth = card_auth(&card);
    Ok(ReadCard {
        card_url,
        card,
        card_name,
        endpoint,
        auth,
    })
}

pub(super) fn status_for(reachable: bool) -> &'static str {
    if reachable { "running" } else { UNREACHABLE }
}

/// Why registering stopped: a refusal of ours, or the agent admission's own answer (the
/// distribution's agent limit), passed on as it is.
enum Refused {
    Refusal(Refusal),
    Admission(Response),
}

impl From<Refusal> for Refused {
    fn from(refusal: Refusal) -> Self {
        Self::Refusal(refusal)
    }
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::Refusal(refusal) => refusal.into_response(),
            Self::Admission(response) => response,
        }
    }
}

async fn register(
    state: &AppState,
    owner_id: Uuid,
    body: &RegisterExternalRequest,
) -> Result<(StatusCode, ExternalAgentResponse), Refused> {
    let given = parse_http_url(body.url.trim(), "invalid_url")?;
    let read = read_card(state, &given).await?;
    let identity = Identity {
        owner_id,
        endpoint_key: endpoint_key(&read.endpoint),
        card_name: read.card_name.clone(),
    };
    let existing = find(&state.db, &identity).await.map_err(db_error)?;
    let hash = card_hash(&read.card);
    let card_changed = existing
        .as_ref()
        .is_some_and(|found| found.card_hash.as_deref() != Some(hash.as_str()));

    if body.dry_run {
        let credential_set = existing.as_ref().is_some_and(|f| f.credential_set);
        let agent = existing.map(|found| (found.id, found.name));
        let reachable = probe(&read.endpoint).await;
        return Ok((
            StatusCode::OK,
            read.response(agent, false, reachable, card_changed, credential_set),
        ));
    }

    let reachable = probe(&read.endpoint).await;
    let metadata = read.metadata(None);
    let status = status_for(reachable);
    let saved = upsert(
        state,
        &identity,
        &read.endpoint,
        &metadata,
        status,
        existing,
    )
    .await?
    .ok_or_else(|| {
        Refusal::new(
            StatusCode::CONFLICT,
            "name_unavailable",
            format!("no free catalog name for agent '{}'", identity.card_name),
        )
    })?;
    if saved.created {
        mark_renamed(&state.db, &identity, saved.id)
            .await
            .map_err(db_error)?;
    }
    // Card fields go through the same path as a deployed agent's card. A failure is logged
    // there and leaves the previous card, which registering again retries.
    apply_agent_card(&state.db, saved.id, &read.card).await;
    store_transport_path(&state.db, saved.id, &read.endpoint)
        .await
        .map_err(db_error)?;
    record_xray(state, saved.id, owner_id, &read, reachable).await;

    let http_status = if saved.created {
        StatusCode::CREATED
    } else {
        StatusCode::OK
    };
    Ok((
        http_status,
        read.response(
            Some((saved.id, saved.name)),
            saved.created,
            reachable,
            card_changed,
            saved.credential_set,
        ),
    ))
}

/// Agent X-ray's report of an external agent: the card just read, and whether its endpoint
/// answered. Nothing is asked of the agent again.
pub(super) async fn record_xray(
    state: &AppState,
    agent_id: Uuid,
    actor_id: Uuid,
    read: &ReadCard,
    reachable: bool,
) {
    let seen = crate::agents::xray::Seen {
        reachable,
        endpoint: canonical(&read.endpoint),
        card: &read.card,
    };
    crate::agents::xray::record_external(state, agent_id, actor_id, seen).await;
}

/// Whether the agent's endpoint answers at all. Any HTTP response counts (an A2A endpoint may
/// well answer a `GET` with `405`, or `401` without a credential); only no answer does not.
/// Redirects are not followed, for the reason [`CARD_CLIENT`] gives.
pub(super) async fn probe(endpoint: &Url) -> bool {
    match CARD_CLIENT.get(endpoint.clone()).send().await {
        Ok(_) => true,
        Err(error) => {
            tracing::info!(error = %error.without_url(), %endpoint, "external agent: endpoint did not answer");
            false
        }
    }
}

/// The A2A versions Nasiko speaks: 0.3.x and 1.x. A card that names versions, none of them one of
/// these, is refused; a card that names none is taken as speaking one.
fn check_protocol(card: &serde_json::Value) -> Result<(), Refusal> {
    let interfaces = card
        .get("supportedInterfaces")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten();
    let versions: Vec<&str> = std::iter::once(card)
        .chain(interfaces)
        .filter_map(|v| v.get("protocolVersion").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .collect();
    let spoken = |v: &&str| v.starts_with("0.3") || v.starts_with("1.") || *v == "1";
    if versions.is_empty() || versions.iter().any(spoken) {
        return Ok(());
    }
    Err(Refusal::new(
        StatusCode::BAD_REQUEST,
        "unsupported_protocol",
        format!(
            "the card speaks A2A {}; Nasiko speaks 0.3.x and 1.x",
            versions.join(", ")
        ),
    ))
}

// ─── Ownership ───────────────────────────────────────────────────────────────

/// An external agent as the owner-only routes (`connect`, `sync`, `credential`) read it.
#[derive(sqlx::FromRow)]
pub(super) struct OwnedExternal {
    pub(super) id: Uuid,
    pub(super) owner_id: Uuid,
    pub(super) name: String,
    pub(super) workload_kind: String,
    pub(super) version: Option<String>,
    pub(super) metadata: serde_json::Value,
}

pub(super) fn agent_not_found() -> Refusal {
    Refusal::new(StatusCode::NOT_FOUND, "agent_not_found", "agent not found")
}

/// The agent `raw_id` names, for its owner only. Not for a superuser either: Sync can point the
/// agent at another host, which then receives the owner's messages and stored credential, and
/// Connect mints keys that act as the agent, while superusers see other users' spend but never
/// their conversations (DECISIONS #45). A bad id, a deleted agent and someone else's agent are the
/// same `404`, so these routes do not reveal which agents exist; an agent that is not external is
/// `409 not_external`.
pub(super) async fn owned_external_agent(
    state: &AppState,
    claims: &Claims,
    raw_id: &str,
) -> Result<OwnedExternal, Refusal> {
    let caller = claims.user_uuid().map_err(|_| {
        Refusal::new(
            StatusCode::UNAUTHORIZED,
            "unauthenticated",
            "a user session is required",
        )
    })?;
    let id: Uuid = raw_id.parse().map_err(|_| agent_not_found())?;
    let agent: OwnedExternal = sqlx::query_as(
        "SELECT id, owner_id, name, workload_kind, version, metadata \
         FROM agents WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await
    .map_err(db_error)?
    .ok_or_else(agent_not_found)?;
    if agent.owner_id != caller {
        return Err(agent_not_found());
    }
    if agent.workload_kind != EXTERNAL_KIND {
        return Err(Refusal::new(
            StatusCode::CONFLICT,
            "not_external",
            "this route is for external agents; a deployed agent is managed through its deploy",
        ));
    }
    Ok(agent)
}

pub(super) fn db_error(error: sqlx::Error) -> Refusal {
    Refusal::internal("external agent registration: database error", error)
}

// ─── URLs ────────────────────────────────────────────────────────────────────

/// `raw` as an http(s) URL with a host; refused with `code` otherwise.
pub(super) fn parse_http_url(raw: &str, code: &'static str) -> Result<Url, Refusal> {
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

pub(super) fn endpoint_key(endpoint: &Url) -> String {
    let digest = hex::encode(Sha256::digest(canonical(endpoint).as_bytes()));
    digest[..ENDPOINT_KEY_CHARS].to_owned()
}

pub(super) fn card_hash(card: &serde_json::Value) -> String {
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
        rebased.set_path(&format!("{}{}", card_prefix(card_url), endpoint.path()));
        rebased.set_query(None);
        rebased.set_fragment(None);
        return Ok(rebased);
    }
    Ok(endpoint)
}

/// Where the agent is mounted, from its card's address: the path before `/.well-known/`, else the
/// card file's folder, without a trailing `/`. Two agents behind one proxy (`/a/…`, `/b/…`) whose
/// cards both say `http://localhost:8000/` are then at `/a/` and `/b/`.
fn card_prefix(card_url: &Url) -> &str {
    let path = card_url.path();
    let folder = match path.find("/.well-known/") {
        Some(at) => &path[..at],
        None => path.rsplit_once('/').map_or("", |(folder, _)| folder),
    };
    folder.trim_end_matches('/')
}

/// The path calls go to: the resolved endpoint's, so a relative card `url` and a rebased loopback
/// one are called where they were probed. Stored after the card is applied, which derives its own
/// from the raw card and cannot resolve either.
pub(super) async fn store_transport_path(
    db: &sqlx::PgPool,
    id: Uuid,
    endpoint: &Url,
) -> sqlx::Result<()> {
    let trimmed = endpoint.path().trim_end_matches('/');
    let path = if trimmed.is_empty() { "/" } else { trimmed };
    sqlx::query("UPDATE agents SET transport_path = $2 WHERE id = $1")
        .bind(id)
        .bind(path)
        .execute(db)
        .await
        .map(|_| ())
}

// ─── Catalog ─────────────────────────────────────────────────────────────────

pub(super) struct Identity {
    pub(super) owner_id: Uuid,
    pub(super) endpoint_key: String,
    pub(super) card_name: String,
}

#[derive(sqlx::FromRow)]
pub(super) struct Found {
    pub(super) id: Uuid,
    pub(super) name: String,
    card_hash: Option<String>,
    credential_set: bool,
}

/// The owner's live external agent with this identity.
pub(super) async fn find(db: &sqlx::PgPool, identity: &Identity) -> sqlx::Result<Option<Found>> {
    sqlx::query_as(
        "SELECT id, name, metadata->>'card_hash' AS card_hash, \
                external_credential IS NOT NULL AS credential_set \
         FROM agents \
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

struct Saved {
    id: Uuid,
    name: String,
    created: bool,
    credential_set: bool,
}

/// The saved agent. `None` when every candidate name is taken. A known agent is pointed at the
/// endpoint again with the card's metadata and the probe's status; a new one is first put to the
/// agent admission (the distribution's agent limit), in the transaction that inserts it.
async fn upsert(
    state: &AppState,
    identity: &Identity,
    endpoint: &Url,
    metadata: &serde_json::Value,
    status: &str,
    existing: Option<Found>,
) -> Result<Option<Saved>, Refused> {
    if let Some(found) = existing {
        let credential_set = refresh(&state.db, found.id, endpoint, metadata, status)
            .await
            .map_err(db_error)?;
        return Ok(Some(Saved {
            id: found.id,
            name: found.name,
            created: false,
            credential_set,
        }));
    }
    let host = endpoint.host_str().unwrap_or_default();
    for name in candidate_names(&identity.card_name, host, None, false) {
        let mut tx = state.db.begin().await.map_err(db_error)?;
        state
            .agent_admission
            .admit(&mut tx, identity.owner_id, &name)
            .await
            .map_err(|refusal| Refused::Admission(refusal.into_response()))?;
        let inserted: Option<(Uuid, String)> = sqlx::query_as(
            "INSERT INTO agents (name, display_name, owner_id, url, status, workload_kind, \
                                 tags, metadata) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT DO NOTHING \
             RETURNING id, name",
        )
        .bind(&name)
        .bind(&identity.card_name)
        .bind(identity.owner_id)
        .bind(origin(endpoint))
        .bind(status)
        .bind(EXTERNAL_KIND)
        .bind(vec!["external", "a2a"])
        .bind(metadata)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        if let Some((id, name)) = inserted {
            return Ok(Some(Saved {
                id,
                name,
                created: true,
                credential_set: false,
            }));
        }
    }
    // A concurrent registration of the same agent took the identity first: that row is this one.
    match find(&state.db, identity).await.map_err(db_error)? {
        Some(found) => {
            let credential_set = refresh(&state.db, found.id, endpoint, metadata, status)
                .await
                .map_err(db_error)?;
            Ok(Some(Saved {
                id: found.id,
                name: found.name,
                created: false,
                credential_set,
            }))
        }
        None => Ok(None),
    }
}

/// Points the agent at `endpoint` with the card's metadata and `status`. Returns whether a
/// credential is stored for it.
pub(super) async fn refresh(
    db: &sqlx::PgPool,
    id: Uuid,
    endpoint: &Url,
    metadata: &serde_json::Value,
    status: &str,
) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "UPDATE agents SET url = $2, status = $3, metadata = metadata || $4, \
                updated_at = now() \
         WHERE id = $1 \
         RETURNING external_credential IS NOT NULL",
    )
    .bind(id)
    .bind(origin(endpoint))
    .bind(status)
    .bind(metadata)
    .fetch_one(db)
    .await
}

/// The status reason left on an agent whose endpoint now serves a card with another name.
pub(super) const RENAMED_REASON: &str =
    "the card at this endpoint now has another name; that is a new agent: register it";

/// A card renamed at the same endpoint is a new agent (`new_id`); the owner's agents still holding
/// the old name there are marked `unreachable`, saying why, and routing stops offering them.
async fn mark_renamed(db: &sqlx::PgPool, identity: &Identity, new_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE agents SET status = $5, \
                metadata = metadata || jsonb_build_object('status_reason', $6::text), \
                updated_at = now() \
         WHERE owner_id = $1 AND workload_kind = $2 AND deleted_at IS NULL \
           AND metadata->>'endpoint_key' = $3 AND id <> $4 \
           AND metadata->>'card_name' IS DISTINCT FROM $7",
    )
    .bind(identity.owner_id)
    .bind(EXTERNAL_KIND)
    .bind(&identity.endpoint_key)
    .bind(new_id)
    .bind(UNREACHABLE)
    .bind(RENAMED_REASON)
    .bind(&identity.card_name)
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
    fn a_rebased_loopback_endpoint_keeps_the_path_the_card_is_served_under() {
        let card = json!({"name": "a", "url": "http://localhost:8000/"});
        let at = |card_url: &str| card_endpoint(&card, &url(card_url)).unwrap();
        let a = at("https://host.example.com/a/.well-known/agent-card.json");
        let b = at("https://host.example.com/b/.well-known/agent-card.json");
        assert_eq!(a.as_str(), "https://host.example.com/a/");
        assert_eq!(b.as_str(), "https://host.example.com/b/");
        assert_ne!(endpoint_key(&a), endpoint_key(&b));
        assert_eq!(
            at("https://host.example.com/c/card.json").as_str(),
            "https://host.example.com/c/"
        );
        assert_eq!(
            at("https://host.example.com/.well-known/agent.json").as_str(),
            "https://host.example.com/"
        );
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
    fn only_a2a_0_3_and_1_x_cards_are_accepted() {
        assert!(check_protocol(&json!({"protocolVersion": "0.3.0"})).is_ok());
        assert!(
            check_protocol(&json!({"supportedInterfaces": [{"protocolVersion": "1.0"}]})).is_ok()
        );
        assert!(check_protocol(&json!({"name": "no version named"})).is_ok());
        assert!(
            check_protocol(&json!({
                "protocolVersion": "0.2.5",
                "supportedInterfaces": [{"protocolVersion": "1.0"}],
            }))
            .is_ok()
        );
        let refused = check_protocol(&json!({"protocolVersion": "0.2.5"})).unwrap_err();
        assert_eq!(refused.code, "unsupported_protocol");
    }

    #[test]
    fn the_card_hash_ignores_key_order() {
        let a: serde_json::Value = serde_json::from_str(r#"{"name":"a","url":"u"}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"url":"u","name":"a"}"#).unwrap();
        assert_eq!(card_hash(&a), card_hash(&b));
    }
}
