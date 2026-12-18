//! Custom MCP connector registration, probe, sharing, and deletion — pure logic
//! behind `/api/mcp/connectors*`.

use std::collections::{HashMap, HashSet};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use reqwest::StatusCode;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::builtin_catalog::{self, BuiltinMcp};
use crate::error::{McpError, Result};
use crate::net::{OutboundClient, UrlNetwork};
use crate::oauth::ClientOnboarding;
use crate::permissions;
use crate::provider::first_str;
use crate::provider::generic::MCP_PROTOCOL_VERSION;
use crate::repo::{self, McpConnector, NewConnector};
use crate::state::McpState;
use crate::types::{AccessReason, GrantType, PUBLIC_GRANTEE};

pub const AUTH_TYPES: [&str; 5] = ["none", "bearer", "basic", "oauth2", "url_param"];

/// Longest connector description accepted. A description is untrusted text that
/// other users read on a connector card (and a shared connector reaches people
/// who did not write it), so it is bounded like any user input.
pub const MAX_DESCRIPTION_CHARS: usize = 1000;
/// Longest connector display name accepted.
pub const MAX_DISPLAY_NAME_CHARS: usize = 80;

/// Refuse a caller-supplied display name or description over its limit.
fn check_text_limits(display_name: Option<&str>, description: Option<&str>) -> Result<()> {
    if display_name.is_some_and(|d| d.chars().count() > MAX_DISPLAY_NAME_CHARS) {
        return Err(McpError::BadRequest(format!(
            "display_name must be at most {MAX_DISPLAY_NAME_CHARS} characters"
        )));
    }
    if description.is_some_and(|d| d.chars().count() > MAX_DESCRIPTION_CHARS) {
        return Err(McpError::BadRequest(format!(
            "description must be at most {MAX_DESCRIPTION_CHARS} characters"
        )));
    }
    Ok(())
}

/// Whether an update changes what an admin reviewed when making a connector
/// public: the server it points at, and the text users read on its card.
fn changes_reviewed_fields(connector: &McpConnector, input: &UpdateConnectorInput) -> bool {
    fn differs(new: Option<&String>, old: Option<&String>) -> bool {
        new.is_some_and(|n| Some(n) != old)
    }
    differs(input.url.as_ref(), connector.url.as_ref())
        || differs(input.description.as_ref(), connector.description.as_ref())
        || differs(input.display_name.as_ref(), connector.display_name.as_ref())
        || differs(input.logo_url.as_ref(), connector.logo_url.as_ref())
}

/// Longest tool description passed on from a third-party server. Tool
/// descriptions are the text that reaches the model, written by whoever runs
/// the server, so they are bounded like its `instructions`.
pub const MAX_TOOL_DESCRIPTION_BYTES: usize = 4 * 1024;

/// `text` cut to at most `max` bytes, at a char boundary.
fn truncate_bytes(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A tool description bounded to [`MAX_TOOL_DESCRIPTION_BYTES`].
pub fn cap_tool_description(description: &str) -> &str {
    truncate_bytes(description, MAX_TOOL_DESCRIPTION_BYTES)
}

/// Cut a description the server or a model wrote to the same limit, so a
/// fallback cannot carry more than a caller could have typed.
fn bounded_description(description: Option<String>) -> Option<String> {
    description.map(|d| match d.char_indices().nth(MAX_DESCRIPTION_CHARS) {
        Some((cut, _)) => d[..cut].to_string(),
        None => d,
    })
}

/// The built-in a server stands for: an `mcp_server` at a built-in's URL.
fn builtin_of(c: &McpConnector) -> Option<&'static BuiltinMcp> {
    (c.provider_type == "mcp_server")
        .then(|| c.url.as_deref().and_then(builtin_catalog::for_url))
        .flatten()
}

pub fn connector_dto(c: &McpConnector) -> Value {
    // A server with no logo of its own takes the built-in's when it points at the same URL, so a
    // hand-added Linear looks like the shipped one.
    let logo_url = c
        .logo_url
        .clone()
        .or_else(|| builtin_of(c).map(|b| b.logo.to_string()));
    json!({
        "connector_id": c.id,
        "provider_type": c.provider_type,
        "owner_id": c.owner_id,
        "name": c.name,
        "url": c.url,
        "transport": c.transport,
        "auth_type": c.auth_type,
        "url_param_name": c.url_param_name,
        "credential_header_name": c.credential_header_name,
        "description": c.description,
        "display_name": c.display_name,
        "logo_url": logo_url,
        "is_active": c.active(),
        "oauth_configured": c.oauth_configured(),
        "oauth_scopes": c.oauth_scopes,
        "oauth_send_resource": c.oauth_send_resource,
        "source_kind": c.source_kind,
        "private_network": c.private_network,
        "build_status": c.build_status,
        "setup_status": c.setup_status,
        "setup_error": c.setup_error,
        "created_at": c.created_at,
        "updated_at": c.updated_at,
    })
}

// ─── Probe (pure classification, unchanged from v1) ─────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectedAuthType {
    None,
    OAuth2,
    Bearer,
}

impl DetectedAuthType {
    pub fn as_str(self) -> &'static str {
        match self {
            DetectedAuthType::None => "none",
            DetectedAuthType::OAuth2 => "oauth2",
            DetectedAuthType::Bearer => "bearer",
        }
    }
}

fn classify_response(status: StatusCode, www_authenticate: &str) -> DetectedAuthType {
    if status.is_success() {
        return DetectedAuthType::None;
    }
    if status == StatusCode::UNAUTHORIZED {
        return if www_authenticate.contains("resource_metadata") {
            DetectedAuthType::OAuth2
        } else {
            DetectedAuthType::Bearer
        };
    }
    DetectedAuthType::Bearer
}

/// What a bare `initialize` probe found in a successful response body, kept
/// as two separate signals rather than one merged value: `instructions` is
/// the server's own top-level self-description (MCP spec), stored verbatim
/// in `mcp_connectors.instructions` and later forwarded by the gateway's own
/// `initialize` — it must never be contaminated by `serverInfo.description`,
/// a different field some servers set instead (confirmed live: Apify sets
/// both, with different content). `server_description` is used only as a
/// registration-time description *fallback*, never stored or forwarded on
/// its own. Both `None` for an unsuccessful or unparsable response — this is
/// enrichment, never something a caller should fail over.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ProbedMetadata {
    pub instructions: Option<String>,
    pub server_description: Option<String>,
}

impl ProbedMetadata {
    /// The pre-split combined value (`instructions` preferred, else
    /// `server_description`) — what `probe_initialize` used to return as a
    /// single field, and what the probe endpoint's response still reports
    /// under `"instructions"` for the caller's benefit (a preview, not
    /// something stored).
    fn description_fallback(&self) -> Option<String> {
        self.instructions
            .clone()
            .or_else(|| self.server_description.clone())
    }
}

/// Harvested-instructions cap: this text is forwarded verbatim into every
/// agent's `initialize` response and, from there, straight into the agent's
/// own system prompt (`protocol.rs::connector_instructions`) — a third-party
/// server is otherwise free to inject an unbounded amount of untrusted text
/// there. 8 KiB is generous for a real `instructions` field (a sentence or
/// two, per the MCP spec's intent) while bounding the worst case.
const MAX_INSTRUCTIONS_BYTES: usize = 8 * 1024;

/// Truncate `instructions` to [`MAX_INSTRUCTIONS_BYTES`] at a char boundary,
/// warning when it actually cuts something — called once, at harvest time
/// (`probe_initialize`), so every caller of `ProbedMetadata` downstream
/// (registration, re-probe) gets an already-bounded value without having to
/// remember to cap it themselves.
fn cap_instructions(instructions: String) -> String {
    if instructions.len() <= MAX_INSTRUCTIONS_BYTES {
        return instructions;
    }
    let end = truncate_bytes(&instructions, MAX_INSTRUCTIONS_BYTES).len();
    tracing::warn!(
        original_bytes = instructions.len(),
        capped_bytes = end,
        "harvested MCP `instructions` exceeded the cap — truncating before it reaches any agent's system prompt"
    );
    instructions[..end].to_string()
}

/// POST a bare `initialize` and classify the response into an auth type + status.
pub(crate) async fn probe_initialize(
    http_client: &reqwest::Client,
    url: &str,
) -> std::result::Result<(DetectedAuthType, u16, ProbedMetadata), reqwest::Error> {
    let resp = http_client
        .post(url)
        .timeout(std::time::Duration::from_secs(10))
        .header("Content-Type", "application/json")
        // Required by the MCP Streamable HTTP transport spec — a spec-compliant
        // no-auth server (e.g. mcp.deepwiki.com) responds 406 without this and
        // gets misclassified as requiring a bearer token, for a reason that has
        // nothing to do with authentication.
        .header("Accept", "application/json, text/event-stream")
        .body(
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": {"protocolVersion": MCP_PROTOCOL_VERSION, "capabilities": {},
                           "clientInfo": {"name": "mcp-gateway-probe", "version": "1.0"}},
            })
            .to_string(),
        )
        .send()
        .await?;

    let status = resp.status();
    let www = resp
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let auth_type = classify_response(status, &www);

    // Best-effort: a real `initialize` result may carry a top-level
    // `instructions` field (distinct from `serverInfo.name`/`version`) — the
    // server's own self-description, per the MCP spec (confirmed live:
    // Firecrawl and Apify both populate this, over an SSE-formatted response —
    // hence reusing `parse_jsonrpc` rather than a bare `serde_json::from_str`,
    // which would silently fail to find it in that shape) — and separately,
    // `serverInfo.description`, a second self-description field some servers
    // set instead (confirmed live: Apify sets both, with different content —
    // these must stay two distinct values, not merged here; see
    // `ProbedMetadata`'s own doc comment for why). Only present on a
    // successful response body; absent/unparsable bodies just yield
    // `ProbedMetadata::default()`, never an error — this is enrichment, not
    // something registration should ever fail over.
    let metadata = if status.is_success() {
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        resp.text()
            .await
            .ok()
            .and_then(|body| {
                crate::provider::generic::parse_jsonrpc(&content_type, &body, "probe").ok()
            })
            .and_then(|v| v.get("result").cloned())
            .map(|result| ProbedMetadata {
                instructions: first_str(&result, &["instructions"]).map(cap_instructions),
                server_description: result
                    .get("serverInfo")
                    .and_then(|si| first_str(si, &["description"])),
            })
            .unwrap_or_default()
    } else {
        ProbedMetadata::default()
    };

    Ok((auth_type, status.as_u16(), metadata))
}

/// Whether a caller may point a connector at a private network the operator opened
/// (`MCP_PRIVATE_NETWORKS`): an admin may, and the platform's own boot-time registrations
/// (`SEED_CONNECTORS`, the built-in catalog), which the operator configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrivateNetworkAccess {
    Allowed,
    Denied,
}

/// Where `url` is, refusing a private one to a caller without [`PrivateNetworkAccess`]. The
/// refusal is the one an address outside every opened range gets, so a caller who may not add a
/// private connector can't use the probe to learn which internal hosts and ports are opened.
async fn connector_url_network(
    state: &McpState,
    url: &str,
    access: PrivateNetworkAccess,
) -> Result<UrlNetwork> {
    let network = crate::net::classify_connector_url(&state.egress, url).await?;
    if network == UrlNetwork::Private && access == PrivateNetworkAccess::Denied {
        return Err(McpError::BadRequest(
            "url resolves to a disallowed (private/internal) address".into(),
        ));
    }
    Ok(network)
}

/// `POST /connectors/probe` — detect a server's auth type without storing anything.
pub async fn probe_connector_view(
    state: &McpState,
    url: &str,
    access: PrivateNetworkAccess,
) -> Result<Value> {
    let url = url.trim_end_matches('/').to_string();
    let private = connector_url_network(state, &url, access).await? == UrlNetwork::Private;
    // The classification is a one-shot pre-check; the probe itself goes through
    // the client whose resolver enforces the same rules, so a rebinding DNS
    // can't point it elsewhere between the two resolutions.
    let mut view = probe_server(&state.outbound(private), &url).await?;
    view["private_network"] = json!(private);
    Ok(view)
}

/// How the probe tells the user to onboard an OAuth client, from what the
/// authorization server's metadata says (`None`: none could be found).
fn oauth_hint(onboarding: Option<ClientOnboarding>) -> &'static str {
    match onboarding {
        Some(o) if o.supports_dcr => {
            "This server supports OAuth 2.1 with automatic client registration - \
             no client credentials needed."
        }
        Some(ClientOnboarding {
            public_client: Some(true),
            ..
        }) => {
            "This server uses OAuth 2.1 without automatic registration: supply the client ID \
             of an app registered with its identity provider. It accepts public clients, so no \
             client secret is needed."
        }
        Some(_) => {
            "This server uses OAuth 2.1 without automatic registration: supply your own OAuth \
             client ID, and the client secret if the app is registered as a confidential client."
        }
        None => {
            "This server uses OAuth 2.1 but does not publish discovery metadata: supply your own \
             OAuth client ID, and the client secret if the app is registered as a confidential \
             client."
        }
    }
}

fn oauth_probe_view(url: &str, onboarding: Option<ClientOnboarding>) -> Value {
    json!({
        "url": url,
        "auth_type": "oauth2",
        "requires": "oauth_flow",
        "supports_dcr": onboarding.is_some_and(|o| o.supports_dcr),
        "public_client": onboarding.and_then(|o| o.public_client),
        "hint": oauth_hint(onboarding),
    })
}

async fn probe_server(outbound: &OutboundClient, url: &str) -> Result<Value> {
    // Primary: RFC 9728 direct discovery — the MCP spec's own recommended
    // method, and deterministic when a server implements it (unlike guessing
    // from a bare unauthenticated response, which is a real, verified source
    // of false classifications — see classify_response's doc comment).
    if let Some(rm) = crate::oauth::fetch_protected_resource_metadata(outbound, url).await {
        // One extra hop: check the authorization-server metadata so the
        // frontend knows whether client credentials are required or can be
        // obtained via DCR (RFC 7591), and whether a secret is needed.
        let onboarding = crate::oauth::as_client_onboarding(outbound, &rm).await;
        return Ok(oauth_probe_view(url, onboarding));
    }

    // Fallback: no well-known metadata found (either the server doesn't
    // support OAuth, or — confirmed live for at least one real server,
    // Atlassian — it does but doesn't publish RFC 9728 metadata at all).
    let (detected, status, metadata) = probe_initialize(outbound.http(), url)
        .await
        .map_err(|e| McpError::Backend(format!("could not reach MCP server: {e}")))?;

    if detected == DetectedAuthType::OAuth2 {
        // Some servers (Entra ID behind API Management) publish authorization
        // server metadata at their own origin instead of RFC 9728 documents.
        let onboarding = crate::oauth::origin_client_onboarding(outbound, url).await;
        let mut resp = oauth_probe_view(url, onboarding);
        resp["instructions"] = json!(metadata.description_fallback());
        return Ok(resp);
    }

    if detected == DetectedAuthType::Bearer && status == StatusCode::UNAUTHORIZED.as_u16() {
        // A plain Bearer challenge can still front a server that is its own
        // authorization server (MCP 2025-03-26 style, e.g. Atlassian); agree
        // with discovery, which would authorize it through the origin.
        if let Some(onboarding) = crate::oauth::origin_client_onboarding(outbound, url).await {
            let mut resp = oauth_probe_view(url, Some(onboarding));
            resp["instructions"] = json!(metadata.description_fallback());
            return Ok(resp);
        }
    }

    let (requires, hint) = match detected {
        DetectedAuthType::None => (
            "nothing",
            "This server requires no authentication.".to_string(),
        ),
        DetectedAuthType::Bearer if status == StatusCode::UNAUTHORIZED.as_u16() => (
            "api_key_input",
            "This server requires a Bearer token or API key.".to_string(),
        ),
        // `OAuth2` was returned above; it is grouped here only for exhaustiveness.
        DetectedAuthType::Bearer | DetectedAuthType::OAuth2 => (
            "api_key_input",
            format!("Server returned HTTP {status}. It may require an API key."),
        ),
    };
    // Reports the same combined value the probe endpoint always has — this is
    // a caller-facing preview, not what gets stored (see
    // `ProbedMetadata::description_fallback`'s own doc comment).
    Ok(json!({
        "url": url,
        "auth_type": detected.as_str(),
        "requires": requires,
        "hint": hint,
        "instructions": metadata.description_fallback(),
    }))
}

// ─── Registration ─────────────────────────────────────────────────────────────

/// Inputs for registering a custom MCP connector (always owner-scoped).
pub struct NewConnectorInput {
    pub name: String,
    pub url: String,
    pub transport: String,
    pub auth_type: String,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub basic_username: Option<String>,
    pub basic_password: Option<String>,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub oauth_client_id: Option<String>,
    pub oauth_client_secret: Option<String>,
    pub oauth_scopes: Option<String>,
    pub oauth_send_resource: Option<bool>,
}

/// Register a custom MCP connector owned by `owner_id` (private until shared). A URL on a
/// private network the operator opened needs [`PrivateNetworkAccess::Allowed`].
pub async fn register_connector(
    state: &McpState,
    owner_id: Uuid,
    input: NewConnectorInput,
    access: PrivateNetworkAccess,
) -> Result<McpConnector> {
    if !AUTH_TYPES.contains(&input.auth_type.as_str()) {
        return Err(McpError::BadRequest(format!(
            "auth_type must be one of {AUTH_TYPES:?}"
        )));
    }
    if input.auth_type == "url_param" && input.url_param_name.is_none() {
        return Err(McpError::BadRequest(
            "url_param_name is required when auth_type='url_param'".into(),
        ));
    }
    check_text_limits(input.display_name.as_deref(), input.description.as_deref())?;
    let private_network =
        connector_url_network(state, &input.url, access).await? == UrlNetwork::Private;
    crate::net::validate_connector_headers(
        input
            .headers
            .iter()
            .flat_map(|h| h.keys().map(String::as_str))
            .chain(input.credential_header_name.as_deref()),
    )?;
    // Same normalisation the SQL applies, so the returned row matches storage.
    let oauth_scopes = input
        .oauth_scopes
        .as_deref()
        .map(str::trim)
        .filter(|scopes| !scopes.is_empty())
        .map(str::to_string);

    if repo::get_owned_connector_by_name(&state.db, owner_id, &input.name)
        .await?
        .is_some()
    {
        return Err(McpError::Conflict(format!(
            "you already have a connector named '{}'",
            input.name
        )));
    }

    // `none` needs nothing further; every other auth_type still needs a
    // credential registered (bearer/basic/url_param) or a browser OAuth
    // round-trip (oauth2) before the connector is actually usable. `basic`
    // supplied here at registration time is the one exception — it becomes
    // immediately verifiable, handled below once the connector row exists.
    let initial_setup_status = if input.auth_type == "none" {
        "active"
    } else {
        "pending"
    };

    // For basic auth, precompute the Authorization: Basic header into static headers.
    let mut headers = input.headers.clone().unwrap_or_default();
    let basic_ready = input.auth_type == "basic"
        && input.basic_username.is_some()
        && input.basic_password.is_some();
    if input.auth_type == "basic"
        && let (Some(u), Some(p)) = (&input.basic_username, &input.basic_password)
    {
        let encoded = B64.encode(format!("{u}:{p}"));
        headers.insert("Authorization".to_string(), format!("Basic {encoded}"));
    }
    let headers_json = if headers.is_empty() {
        None
    } else {
        Some(serde_json::to_value(&headers).unwrap_or(Value::Null))
    };

    // Always probe the server's own `initialize` response — `instructions` is
    // stored verbatim as its own column (0054_workspace.sql) regardless of
    // whether the caller supplied a description, since it's a distinct value
    // the gateway's own `initialize` forwards later, not a description
    // substitute. The description itself: the caller's own always wins; a
    // missing one falls back to `serverInfo.description`, never to
    // `instructions` — those are written for the model (Firecrawl's tell it
    // what to do when a limit is reached), and shown on a connector card they
    // read as a leaked prompt (user feedback, 2026-11-18).
    // Never blocks or fails registration — a server requiring auth even for
    // `initialize` (e.g. Notion) or one that simply doesn't set `instructions`
    // just leaves both `None`, same as before this existed.
    let probed = probe_initialize(state.outbound(private_network).http(), &input.url)
        .await
        .map(|(_, _, metadata)| metadata)
        .unwrap_or_default();
    let instructions = probed.instructions.clone();
    let mut description = input
        .description
        .or_else(|| probed.server_description.clone());

    // LLM fallback — only reached when the server's own `initialize` response
    // (just above) didn't publish a description either. No tool list is
    // fetched here (that only happens lazily in `sync_connector_tools`), so
    // this call has nothing to backfill but the server-level description.
    if crate::description_backfill::is_missing(&description) {
        let result = crate::description_backfill::backfill(
            &state.llm,
            &state.config.description_model,
            &input.name,
            "external",
            &[],
            true,
            &[],
        )
        .await;
        description = result.server_description;
    }
    let description = bounded_description(description);

    let connector = repo::create_connector(
        &state.db,
        &NewConnector {
            provider_type: "mcp_server".to_string(),
            owner_id: Some(owner_id),
            name: input.name,
            display_name: input.display_name,
            logo_url: input.logo_url,
            description,
            instructions,
            url: Some(input.url),
            transport: Some(input.transport),
            auth_type: Some(input.auth_type),
            url_param_name: input.url_param_name,
            credential_header_name: input.credential_header_name,
            headers: headers_json,
            is_active: Some(true),
            source_kind: repo::SourceKind::ExternalUrl,
            build_status: None,
            oauth_scopes: oauth_scopes.clone(),
            oauth_send_resource: input.oauth_send_resource,
            private_network,
            ..Default::default()
        },
    )
    .await?;

    // If the caller supplied an OAuth client_id (for providers that don't
    // support Dynamic Client Registration, e.g. Notion), persist it now so
    // the connect flow can skip DCR entirely.
    if let Some(ref cid) = input.oauth_client_id {
        let secret_enc = input
            .oauth_client_secret
            .as_deref()
            .map(|s| nasiko_secrets::SecretsCrypto::for_user(owner_id).encrypt(s));
        sqlx::query(
            "UPDATE mcp_connectors SET oauth_client_id = $2, oauth_client_secret = $3 WHERE id = $1",
        )
        .bind(connector.id)
        .bind(cid)
        .bind(secret_enc)
        .execute(&state.db)
        .await
        .map_err(McpError::Database)?;
    }

    // `basic` supplied at registration is immediately verifiable — prove it
    // actually works instead of leaving it marked `pending` indefinitely.
    let (final_status, final_error) = if basic_ready {
        let outcome = crate::credentials::verify_connector_live(state, owner_id, &connector).await;
        if outcome.verified {
            ("active".to_string(), None)
        } else {
            ("failed".to_string(), outcome.error)
        }
    } else {
        (initial_setup_status.to_string(), None)
    };
    repo::set_connector_setup_status(
        &state.db,
        connector.id,
        &final_status,
        final_error.as_deref(),
    )
    .await?;
    tracing::info!(name = %connector.name, %owner_id, setup_status = %final_status, "registered mcp connector");
    Ok(McpConnector {
        setup_status: Some(final_status),
        setup_error: final_error,
        oauth_scopes,
        oauth_send_resource: input.oauth_send_resource,
        ..connector
    })
}

/// Partial-update input for [`update_connector`]. `None` fields are unchanged.
#[derive(Default)]
pub struct UpdateConnectorInput {
    pub name: Option<String>,
    pub url: Option<String>,
    pub transport: Option<String>,
    pub auth_type: Option<String>,
    pub url_param_name: Option<String>,
    pub credential_header_name: Option<String>,
    pub headers: Option<HashMap<String, String>>,
    pub description: Option<String>,
    pub display_name: Option<String>,
    pub logo_url: Option<String>,
    pub is_active: Option<bool>,
    /// An empty string clears the override.
    pub oauth_scopes: Option<String>,
    /// `None` leaves it unchanged; `Some(None)` returns to automatic.
    pub oauth_send_resource: Option<Option<bool>>,
}

/// What a caller may do with connectors beyond owning them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareRights {
    /// Act on a connector someone else owns.
    pub bypass_ownership: bool,
    /// With `bypass_ownership`, also act on a connector a superuser owns.
    pub reaches_superuser_owned: bool,
    /// Change the URL of a connector someone else owns.
    pub may_change_url: bool,
    /// Share a connector with everyone, and edit the reviewed fields of a public one it owns.
    pub may_publish: bool,
}

impl ShareRights {
    /// Every right, or none.
    pub const fn all(granted: bool) -> Self {
        Self {
            bypass_ownership: granted,
            reaches_superuser_owned: granted,
            may_change_url: granted,
            may_publish: granted,
        }
    }

    /// Whether `caller` may manage a connector owned by `owner_id`: its owner, or someone
    /// whose rights reach it. A failed owner lookup is an error, never a yes.
    pub async fn may_act_on(
        self,
        db: &sqlx::PgPool,
        caller: Uuid,
        owner_id: Option<Uuid>,
    ) -> Result<bool> {
        if owner_id == Some(caller) {
            return Ok(true);
        }
        if !self.bypass_ownership {
            return Ok(false);
        }
        if self.reaches_superuser_owned {
            return Ok(true);
        }
        let Some(owner_id) = owner_id else {
            return Ok(true);
        };
        let superuser_owned: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id = $1 AND is_superuser)")
                .bind(owner_id)
                .fetch_one(db)
                .await
                .map_err(McpError::Database)?;
        Ok(!superuser_owned)
    }
}

/// Update an owned custom connector (owner or admin). Avoids the destructive
/// delete+recreate that would CASCADE away every connected user's credentials.
/// A new URL is classified again, so moving a connector onto (or keeping it on) a
/// private network needs [`PrivateNetworkAccess::Allowed`]; other changes don't.
pub async fn update_connector(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    id: Uuid,
    input: UpdateConnectorInput,
    access: PrivateNetworkAccess,
) -> Result<McpConnector> {
    let connector = repo::get_connector_by_id(&state.db, id)
        .await?
        .ok_or_else(|| McpError::NotFound(format!("connector '{id}' not found")))?;
    if !connector.is_mcp_server() {
        return Err(McpError::BadRequest(
            "only custom MCP connectors can be updated here".into(),
        ));
    }
    let owner = connector.owner_id == Some(caller);
    if !rights
        .may_act_on(&state.db, caller, connector.owner_id)
        .await?
    {
        return Err(McpError::Forbidden(
            "this connector does not belong to you".into(),
        ));
    }
    if !owner
        && !rights.may_change_url
        && input
            .url
            .as_ref()
            .is_some_and(|url| Some(url) != connector.url.as_ref())
    {
        return Err(McpError::Forbidden(
            "only the connector's owner can change its URL".into(),
        ));
    }
    // An admin approved a public connector's server and card text for every
    // user. The owner may not swap them afterwards: an admin can, or the owner
    // can stop sharing it publicly first.
    if !(rights.bypass_ownership || (rights.may_publish && owner))
        && changes_reviewed_fields(&connector, &input)
        && repo::is_public_connector(&state.db, id).await?
    {
        return Err(McpError::Forbidden(
            "this connector is shared with everyone: ask an admin to change its URL, name, \
             description or logo, or stop sharing it publicly first"
                .into(),
        ));
    }

    if let Some(at) = &input.auth_type
        && !AUTH_TYPES.contains(&at.as_str())
    {
        return Err(McpError::BadRequest(format!(
            "auth_type must be one of {AUTH_TYPES:?}"
        )));
    }
    // url_param needs a param name (using the post-update effective values).
    let effective_auth = input
        .auth_type
        .clone()
        .or_else(|| connector.auth_type.clone())
        .unwrap_or_default();
    let effective_param = input
        .url_param_name
        .clone()
        .or_else(|| connector.url_param_name.clone());
    if effective_auth == "url_param" && effective_param.is_none() {
        return Err(McpError::BadRequest(
            "url_param_name is required when auth_type='url_param'".into(),
        ));
    }
    check_text_limits(input.display_name.as_deref(), input.description.as_deref())?;
    let private_network = match &input.url {
        Some(url) => Some(connector_url_network(state, url, access).await? == UrlNetwork::Private),
        None => None,
    };
    crate::net::validate_connector_headers(
        input
            .headers
            .iter()
            .flat_map(|h| h.keys().map(String::as_str))
            .chain(input.credential_header_name.as_deref()),
    )?;
    // Name-collision check within the owner's scope.
    let owner = connector.owner_id.unwrap_or(caller);
    if let Some(name) = &input.name
        && name != &connector.name
        && let Some(existing) = repo::get_owned_connector_by_name(&state.db, owner, name).await?
        && existing.id != connector.id
    {
        return Err(McpError::Conflict(format!(
            "you already have a connector named '{name}'"
        )));
    }

    let headers_json = input
        .headers
        .as_ref()
        .map(|h| serde_json::to_value(h).unwrap_or(Value::Null));
    let updated = repo::update_connector(
        &state.db,
        id,
        &repo::UpdateConnector {
            name: input.name,
            url: input.url,
            transport: input.transport,
            auth_type: input.auth_type,
            url_param_name: input.url_param_name,
            credential_header_name: input.credential_header_name,
            headers: headers_json,
            description: input.description,
            display_name: input.display_name,
            logo_url: input.logo_url,
            is_active: input.is_active,
            oauth_scopes: input.oauth_scopes,
            oauth_send_resource: input.oauth_send_resource,
            private_network,
        },
    )
    .await?;
    tracing::info!(name = %updated.name, "updated mcp connector");
    Ok(updated)
}

/// The tools to show on a card: the ones a sync found, else what a built-in offered when the
/// catalog was written, since a server that wants a sign-in has none to read until someone connects.
fn shown_tool_count(synced: i64, c: &McpConnector) -> i64 {
    if synced > 0 {
        return synced;
    }
    builtin_of(c).map_or(0, |b| i64::from(b.tool_count))
}

/// `GET /api/mcp/connectors` — custom connectors visible to the caller,
/// grouped into "created_by_you" and "shared_with_you" with per-card
/// metadata (tool count, connection status, version, author).
pub async fn list_connectors_view(state: &McpState, user_id: Uuid) -> Result<Value> {
    let connectors = state
        .authorizer
        .list_accessible_mcp_connectors(&state.db, user_id)
        .await?;

    let ids: Vec<Uuid> = connectors.iter().map(|c| c.id).collect();

    // Batch-fetch tool counts.
    let tool_counts: HashMap<Uuid, i64> = if ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, i64)>(
            "SELECT connector_id, COUNT(*) FROM mcp_connector_tools \
             WHERE connector_id = ANY($1) GROUP BY connector_id",
        )
        .bind(&ids)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
    };

    // Batch-fetch caller's connection status.
    let connected_set: HashSet<Uuid> = if ids.is_empty() {
        HashSet::new()
    } else {
        sqlx::query_scalar::<_, Uuid>(
            "SELECT connector_id FROM mcp_user_connections \
             WHERE connector_id = ANY($1) AND user_id = $2 AND status = 'ACTIVE'",
        )
        .bind(&ids)
        .bind(user_id)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
    };

    // Batch-fetch version tags for uploaded connectors.
    let version_map: HashMap<Uuid, String> = if ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, String)>(
            "SELECT DISTINCT ON (connector_id) connector_id, version_tag \
             FROM mcp_connector_builds WHERE connector_id = ANY($1) \
             ORDER BY connector_id, created_at DESC",
        )
        .bind(&ids)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .collect()
    };

    // Batch-fetch owner usernames.
    let owner_ids: Vec<Uuid> = connectors
        .iter()
        .filter_map(|c| c.owner_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    // `(username, is_superuser)` per owner. A connector a superuser owns is
    // the platform's own (`official`); any other is community-made, and the
    // card says so — its name, logo and description are the owner's words.
    let owners: HashMap<Uuid, (String, bool)> = if owner_ids.is_empty() {
        HashMap::new()
    } else {
        sqlx::query_as::<_, (Uuid, String, bool)>(
            "SELECT id, username, is_superuser FROM users WHERE id = ANY($1)",
        )
        .bind(&owner_ids)
        .fetch_all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|(id, username, is_superuser)| (id, (username, is_superuser)))
        .collect()
    };

    // The platform's own copies of built-in servers (`mcp_builtin_connectors`); a hand-added server at
    // the same URL, or an admin's own of the same name, is not one.
    let builtins: HashSet<Uuid> = if ids.is_empty() {
        HashSet::new()
    } else {
        repo::builtin_connector_ids(&state.db, &ids)
            .await
            .unwrap_or_default()
    };

    let mut created_by_you = Vec::new();
    let mut shared_with_you = Vec::new();

    for c in &connectors {
        let is_owner = c.owner_id == Some(user_id);
        let owner = c.owner_id.and_then(|oid| owners.get(&oid));
        let owner_username = owner.map(|(username, _)| username);
        let mut dto = connector_dto(c);
        let official = owner.is_some_and(|(_, is_superuser)| *is_superuser);
        dto["official"] = json!(official);
        dto["builtin"] = json!(builtins.contains(&c.id));
        dto["is_owner"] = json!(is_owner);
        dto["version"] = json!(version_map.get(&c.id));
        dto["tool_count"] = json!(shown_tool_count(
            tool_counts.get(&c.id).copied().unwrap_or(0),
            c
        ));
        dto["is_connected"] = json!(connected_set.contains(&c.id));
        dto["owner_username"] = json!(owner_username);

        if is_owner {
            created_by_you.push(dto);
        } else {
            shared_with_you.push(dto);
        }
    }

    let total = created_by_you.len() + shared_with_you.len();
    Ok(json!({
        "created_by_you": created_by_you,
        "shared_with_you": shared_with_you,
        "total": total,
    }))
}

/// `GET /api/mcp/connectors?scope=managed` — every custom connector the caller manages, with
/// its owner. `Forbidden` for a caller whose rights reach only their own.
pub async fn list_managed_connectors_view(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
) -> Result<Value> {
    if !rights.bypass_ownership {
        return Err(McpError::Forbidden(
            "only a workspace admin can list every connector".into(),
        ));
    }
    let connectors = sqlx::query_as::<_, McpConnector>(
        "SELECT c.* FROM mcp_connectors c LEFT JOIN users u ON u.id = c.owner_id \
          WHERE c.provider_type = 'mcp_server' \
            AND ($1 OR c.owner_id = $2 OR NOT COALESCE(u.is_superuser, false)) \
          ORDER BY c.name",
    )
    .bind(rights.reaches_superuser_owned)
    .bind(caller)
    .fetch_all(&state.db)
    .await
    .map_err(McpError::Database)?;
    let owner_ids: Vec<Uuid> = connectors.iter().filter_map(|c| c.owner_id).collect();
    let owners: std::collections::HashMap<Uuid, String> =
        sqlx::query_as::<_, (Uuid, String)>("SELECT id, username FROM users WHERE id = ANY($1)")
            .bind(&owner_ids)
            .fetch_all(&state.db)
            .await
            .map_err(McpError::Database)?
            .into_iter()
            .collect();
    let rows: Vec<Value> = connectors
        .iter()
        .map(|c| {
            let mut dto = connector_dto(c);
            dto["owner_id"] = json!(c.owner_id);
            dto["owner_name"] = json!(c.owner_id.and_then(|id| owners.get(&id)));
            dto["is_owner"] = json!(c.owner_id == Some(caller));
            dto["can_manage"] = json!(true);
            dto["can_change_url"] = json!(c.owner_id == Some(caller) || rights.may_change_url);
            dto
        })
        .collect();
    Ok(json!({ "connectors": rows, "total": rows.len() }))
}

/// Whether a superuser owns the connector — the platform's own, shown as
/// official. An unreadable owner reads as not official.
async fn owned_by_superuser(state: &McpState, owner_id: Option<Uuid>) -> bool {
    let Some(owner_id) = owner_id else {
        return false;
    };
    sqlx::query_scalar::<_, bool>("SELECT is_superuser FROM users WHERE id = $1")
        .bind(owner_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// `GET /api/mcp/connectors/{id}` — a single connector. 404s (not 403) when the
/// caller can't reach it, so the response never leaks whether the id exists.
pub async fn get_connector_view(
    state: &McpState,
    user_id: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
) -> Result<Value> {
    let not_found = || McpError::NotFound(format!("connector '{connector_id}' not found"));
    let connector = repo::get_connector_by_id(&state.db, connector_id)
        .await?
        .ok_or_else(not_found)?;
    let is_owner = connector.owner_id == Some(user_id);
    let can_manage = connector.is_mcp_server()
        && rights
            .may_act_on(&state.db, user_id, connector.owner_id)
            .await?;
    if !can_manage
        && !state
            .authorizer
            .can_access_connector(&state.db, user_id, connector_id)
            .await?
    {
        return Err(not_found());
    }
    let mut dto = connector_dto(&connector);
    dto["is_owner"] = json!(is_owner);
    dto["can_manage"] = json!(can_manage);
    dto["can_change_url"] = json!(can_manage && (is_owner || rights.may_change_url));
    dto["official"] = json!(owned_by_superuser(state, connector.owner_id).await);
    dto["builtin"] = json!(
        repo::builtin_connector_ids(&state.db, &[connector_id])
            .await
            .is_ok_and(|ids| ids.contains(&connector_id))
    );

    // Tools — full list with names and UI-summarized descriptions (see
    // `permissions::summarize_description`'s doc for why this is shared).
    let tools = repo::list_connector_tools(&state.db, connector_id)
        .await
        .unwrap_or_default();
    let tools_json: Vec<Value> = tools
        .iter()
        .map(|t| {
            json!({
                "name": t.tool_name,
                "description": t.description.as_deref().map(|d| {
                    permissions::summarize_description(d, permissions::DESCRIPTION_SUMMARY_MAX_CHARS)
                }),
            })
        })
        .collect();
    dto["tools"] = json!(tools_json);
    dto["tool_count"] = json!(tools.len());

    // Connection count
    let connection_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mcp_user_connections WHERE connector_id = $1")
            .bind(connector_id)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);
    dto["connection_count"] = json!(connection_count);

    // Is public
    let is_public: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mcp_connector_grants WHERE connector_id = $1 AND grant_type = 'public')",
    )
    .bind(connector_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);
    dto["is_public"] = json!(is_public);

    // Upload info — build status, version, image tag, error (uploaded builds only).
    if connector.source_kind == repo::SourceKind::UploadedBuild {
        type BuildRow = (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let build_row: Option<BuildRow> = sqlx::query_as(
            "SELECT version_tag, image_tag, status, error_msg \
                 FROM mcp_connector_builds WHERE connector_id = $1 \
                 ORDER BY created_at DESC LIMIT 1",
        )
        .bind(connector_id)
        .fetch_optional(&state.db)
        .await
        .ok()
        .flatten();
        let (version, image_tag, _build_row_status, error_msg) = build_row.unwrap_or_default();
        dto["upload_info"] = json!({
            "upload_type": connector.source_kind,
            "build_status": connector.build_status,
            "version": version,
            "image_tag": image_tag.or(connector.container_image_tag.clone()),
            "error_msg": error_msg,
        });
    }

    // Owner username
    if let Some(owner_id) = connector.owner_id {
        let owner_name: Option<String> =
            sqlx::query_scalar("SELECT username FROM users WHERE id = $1")
                .bind(owner_id)
                .fetch_optional(&state.db)
                .await
                .ok()
                .flatten();
        dto["owner_username"] = json!(owner_name);
    }

    // Caller's connection + credential status
    let is_connected: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mcp_user_connections \
         WHERE connector_id = $1 AND user_id = $2 AND status = 'ACTIVE')",
    )
    .bind(connector_id)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);
    dto["is_connected"] = json!(is_connected);

    let has_credential: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM mcp_user_connections \
         WHERE connector_id = $1 AND user_id = $2 AND encrypted_credential IS NOT NULL)",
    )
    .bind(connector_id)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(false);
    dto["has_credential"] = json!(has_credential);

    // Agent grant count (how many agents have access)
    let agent_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM mcp_connector_grants WHERE connector_id = $1 AND grant_type = 'agent'",
    )
    .bind(connector_id)
    .fetch_one(&state.db)
    .await
    .unwrap_or(0);
    dto["agent_count"] = json!(agent_count);

    Ok(dto)
}

/// Load a connector for a pending delete (authorization done by the caller).
pub async fn get_connector_for_deletion(state: &McpState, id: Uuid) -> Result<McpConnector> {
    repo::get_connector_by_id(&state.db, id)
        .await?
        .ok_or_else(|| McpError::NotFound(format!("connector '{id}' not found")))
}

/// `DELETE /api/mcp/connectors/{id}` — owner/admin-gated. Ownership is enforced
/// here (in the crate), but the delete itself is left to the caller: returns
/// the authorized connector so `oss/server`'s `service::connectors::delete` can
/// destroy an `uploaded_build` connector's container (needs `ContainerRuntime`,
/// which this crate deliberately never depends on) BEFORE removing the DB row
/// — so an interruption mid-delete leaves a retryable DB row, never an
/// orphaned container with no DB trace pointing at it.
pub async fn authorize_delete(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    id: Uuid,
) -> Result<McpConnector> {
    let connector = get_connector_for_deletion(state, id).await?;
    if !rights
        .may_act_on(&state.db, caller, connector.owner_id)
        .await?
    {
        return Err(McpError::Forbidden(
            "this connector does not belong to you".into(),
        ));
    }
    Ok(connector)
}

/// Delete a connector (already authorized) + invalidate affected permission caches.
/// CASCADE removes its grants, tools, connections, and access rows.
pub async fn delete_connector(state: &McpState, connector: &McpConnector) -> Result<()> {
    let agent_ids = repo::get_agents_for_connector(&state.db, connector.id).await?;
    repo::delete_connector(&state.db, connector.id).await?;
    for aid in agent_ids {
        permissions::invalidate_permission_cache(state, aid).await;
    }
    // The cascade removed its tool rows; drop them from the in-memory index too.
    permissions::refresh_search_index(state.search_index.as_ref(), &state.db).await;
    tracing::info!(name = %connector.name, "deleted mcp connector");
    Ok(())
}

// ─── Sharing ────────────────────────────────────────────────────────────────

/// Who a connector is being shared with.
pub enum ShareTarget {
    /// A specific user by ID.
    User(Uuid),
    /// Everyone (`'*'`).
    Public,
}

/// Load a connector and confirm `caller` may share it (owner or admin).
async fn owned_shareable(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
) -> Result<McpConnector> {
    let connector = repo::get_connector_by_id(&state.db, connector_id)
        .await?
        .ok_or_else(|| McpError::NotFound(format!("connector '{connector_id}' not found")))?;
    if !connector.is_mcp_server() {
        return Err(McpError::BadRequest(
            "only custom MCP connectors can be shared".into(),
        ));
    }
    if !rights
        .may_act_on(&state.db, caller, connector.owner_id)
        .await?
    {
        return Err(McpError::Forbidden(
            "only the owner can share this connector".into(),
        ));
    }
    Ok(connector)
}

/// Load a connector and confirm `caller` may attach it to `agent_id`.
///
/// Two distinct rights, not one: the connector's own owner (or admin) may
/// attach it to ANY agent, unrestricted — this is the original, pre-existing
/// behavior ("push my connector wherever I like"), left untouched. Anyone
/// else who merely has Layer-1 reachability to the connector (owner,
/// composio, user/public grant — EE additionally: team/department) — someone
/// it was merely *shared* with, not its owner — may only attach it to an
/// agent they themselves manage (own, or admin). Without this second half, a
/// connector reachable via a PUBLIC grant (reachable by literally every
/// user) could be pushed onto a total stranger's agent by anyone, with zero
/// relationship to that agent at all — being able to merely USE an agent
/// (it's public, or invoke-shared to you) does not count here; only actually
/// managing it does, the same distinction `can_access_agent` vs
/// `can_manage_agent` already draws elsewhere in this codebase.
///
/// Used only for the "agent" grant kind: attaching a connector you can
/// already use yourself to an agent you manage is a much narrower act than
/// sharing it with a new person/team/department (which stays owner-only via
/// [`owned_shareable`]) — it only makes the connector reachable *from* that
/// agent, exactly as if the agent's own owner had used `connect` to reach
/// the same connector. The agent's owner (or, per the agent-scoped
/// permission fix, the connector's own owner) still has to separately
/// `agent-tools enable` it before it does anything — this only creates the
/// grant, never turns it on.
async fn reachable_shareable(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
    agent_id: Uuid,
) -> Result<McpConnector> {
    let connector = repo::get_connector_by_id(&state.db, connector_id)
        .await?
        .ok_or_else(|| McpError::NotFound(format!("connector '{connector_id}' not found")))?;
    if !connector.is_mcp_server() {
        return Err(McpError::BadRequest(
            "only custom MCP connectors can be shared".into(),
        ));
    }
    if connector.owner_id != Some(caller)
        && is_others_harness_agent(state, caller, agent_id).await?
    {
        return Err(McpError::Forbidden(
            "a connector you don't own cannot be attached to someone else's harness agent".into(),
        ));
    }
    if rights
        .may_act_on(&state.db, caller, connector.owner_id)
        .await?
    {
        return Ok(connector);
    }
    if !state
        .authorizer
        .can_access_connector(&state.db, caller, connector_id)
        .await?
    {
        return Err(McpError::NotFound(format!(
            "connector '{connector_id}' not found"
        )));
    }
    let manages_agent: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = $1 AND owner_id = $2 AND deleted_at IS NULL)",
    )
    .bind(agent_id)
    .bind(caller)
    .fetch_one(&state.db)
    .await
    .map_err(McpError::Database)?;
    if !manages_agent {
        return Err(McpError::Forbidden(
            "you must manage the target agent to attach a connector you don't own".into(),
        ));
    }
    Ok(connector)
}

/// Whether `agent_id` is a harness agent `caller` does not own.
async fn is_others_harness_agent(state: &McpState, caller: Uuid, agent_id: Uuid) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM agents WHERE id = $1 AND workload_kind = 'harness' \
           AND owner_id <> $2)",
    )
    .bind(agent_id)
    .bind(caller)
    .fetch_one(&state.db)
    .await
    .map_err(McpError::Database)
}

/// Owner/admin-gated grant write, generic over `grant_type`/`grantee_id` (raw
/// strings) so an edition can add grant kinds without this crate knowing them.
/// `grantee_id` must already be resolved (a target id, or '*' for public).
/// The "agent" kind is the one exception to "owner/admin-gated" — see
/// [`reachable_shareable`].
pub async fn create_share_grant(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
    grant_type: &str,
    grantee_id: &str,
) -> Result<Value> {
    // Making a connector public lists it, with its owner's name, logo and
    // description, for every user of the deployment; on a shared plane that is
    // a way to put text in front of strangers and their models. Only an admin
    // may do it; owners still share with named users and agents.
    if grant_type == GrantType::Public.as_str() && !rights.may_publish {
        return Err(McpError::Forbidden(
            "only an administrator can make a connector public".into(),
        ));
    }
    let connector = if grant_type == "agent" {
        let agent_id = Uuid::parse_str(grantee_id)
            .map_err(|_| McpError::BadRequest("invalid agent id".into()))?;
        reachable_shareable(state, caller, rights, connector_id, agent_id).await?
    } else {
        owned_shareable(state, caller, rights, connector_id).await?
    };
    // Managing someone else's connector is not publishing it.
    if grant_type == GrantType::Public.as_str()
        && connector.owner_id != Some(caller)
        && !rights.reaches_superuser_owned
    {
        return Err(McpError::Forbidden(
            "only the connector's owner can make it public".into(),
        ));
    }
    let (grant, was_new) =
        repo::create_grant(&state.db, connector.id, grant_type, grantee_id, caller).await?;
    // When granting an agent, also create the access row so the agent
    // appears in consumers and gets tool access immediately. Preserve any
    // existing enabled/tool_rules state for this (agent, connector) pair —
    // a repeat grant (this is an upsert; `create_grant` above never errors on
    // one) must not silently re-enable a connector someone disabled, or wipe
    // block/ask rules they configured. Only a genuinely first-time grant
    // (no existing row) gets the enabled-by-default, no-rules starting state.
    if grant_type == "agent"
        && let Ok(agent_id) = Uuid::parse_str(grantee_id)
    {
        let existing = repo::get_agent_connector_access_row(&state.db, agent_id, connector.id)
            .await
            .ok()
            .flatten();
        let enabled = existing.as_ref().map(|r| r.enabled).unwrap_or(true);
        let tool_rules = existing
            .map(|r| r.tool_rules)
            .unwrap_or_else(|| serde_json::json!([]));
        let _ = repo::upsert_agent_connector_access(
            &state.db,
            agent_id,
            connector.id,
            enabled,
            &tool_rules,
        )
        .await;
    }
    tracing::info!(connector_id = %connector.id, grant_type, grantee = %grantee_id, was_new, "shared connector");
    Ok(json!({
        "id": grant.id,
        "grant_type": grant.grant_type,
        "grantee_id": grant.grantee_id,
        "was_new": was_new,
    }))
}

/// Owner/admin-gated grant revoke — deletes the grant AND the grantee's
/// connection (fix #2), then drops affected permission caches. Generic over
/// `grant_type`/`grantee_id`. Invalidates every pair referencing the connector
/// (a safe superset — covers multi-user grant kinds without resolving members;
/// access itself is a live DB read, so this only keeps caches fresh). Same
/// "agent" exception as [`create_share_grant`] — see [`reachable_shareable`].
pub async fn revoke_share_grant(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
    grant_type: &str,
    grantee_id: &str,
) -> Result<()> {
    let connector = if grant_type == "agent" {
        let agent_id = Uuid::parse_str(grantee_id)
            .map_err(|_| McpError::BadRequest("invalid agent id".into()))?;
        reachable_shareable(state, caller, rights, connector_id, agent_id).await?
    } else {
        owned_shareable(state, caller, rights, connector_id).await?
    };
    let removed =
        repo::revoke_grant_and_connection(&state.db, connector.id, grant_type, grantee_id).await?;
    if !removed {
        return Err(McpError::NotFound("no matching share to revoke".into()));
    }
    // If revoking an agent grant, also remove its connector access row so
    // it disappears from consumers and loses tool access.
    if grant_type == "agent"
        && let Ok(agent_id) = Uuid::parse_str(grantee_id)
    {
        let _ = repo::delete_agent_connector_access(&state.db, agent_id, connector.id).await;
    }
    for aid in repo::get_agents_for_connector(&state.db, connector.id).await? {
        permissions::invalidate_permission_cache(state, aid).await;
    }
    tracing::info!(connector_id = %connector.id, grant_type, grantee = %grantee_id, "revoked share");
    Ok(())
}

/// Resolve a [`ShareTarget`] to `(grant_type, grantee_id, grantee_user)`.
async fn resolve_target(
    state: &McpState,
    target: ShareTarget,
) -> Result<(&'static str, String, Option<Uuid>)> {
    match target {
        ShareTarget::Public => Ok((GrantType::Public.as_str(), PUBLIC_GRANTEE.to_string(), None)),
        ShareTarget::User(user_id) => {
            // Verify the user exists.
            let exists: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM users WHERE id = $1 AND deleted_at IS NULL)",
            )
            .bind(user_id)
            .fetch_one(&state.db)
            .await
            .map_err(McpError::Database)?;
            if !exists {
                return Err(McpError::NotFound(format!("user '{user_id}' not found")));
            }
            Ok((GrantType::User.as_str(), user_id.to_string(), Some(user_id)))
        }
    }
}

/// Share a connector with a user (by username) or everyone.
pub async fn share_connector(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
    target: ShareTarget,
) -> Result<Value> {
    let (grant_type, grantee_id, grantee_user) = resolve_target(state, target).await?;
    let view =
        create_share_grant(state, caller, rights, connector_id, grant_type, &grantee_id).await?;
    if let Some(uid) = grantee_user {
        crate::session::invalidate_session_cache(state, uid).await;
    }
    Ok(view)
}

/// Revoke a share — deletes the grant AND the grantee's connection (fix #2).
pub async fn revoke_share(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
    target: ShareTarget,
) -> Result<()> {
    let (grant_type, grantee_id, grantee_user) = resolve_target(state, target).await?;
    revoke_share_grant(state, caller, rights, connector_id, grant_type, &grantee_id).await?;
    if let Some(uid) = grantee_user {
        crate::session::invalidate_session_cache(state, uid).await;
    }
    Ok(())
}

/// `GET /api/mcp/connectors/{id}/grants` — list a connector's grants, plus who
/// has access and why (`access_reasons`, EE-aware via the authorizer seam)
/// and whether it's public (a flag, not a per-person reason). Email addresses
/// only when `shows_emails` (the caller can manage users).
pub async fn list_shares_view(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    shows_emails: bool,
    connector_id: Uuid,
) -> Result<Value> {
    let connector = owned_shareable(state, caller, rights, connector_id).await?;
    let grants = repo::list_grants_for_connector(&state.db, connector.id).await?;
    let is_public = grants.iter().any(|g| g.grant_type == "public");
    let mut access_reasons = state
        .authorizer
        .list_access_reasons(&state.db, &connector)
        .await?;
    if !shows_emails {
        access_reasons
            .iter_mut()
            .for_each(AccessReason::hide_address);
    }
    let data: Vec<Value> = grants
        .into_iter()
        .map(|g| {
            json!({
                "id": g.id,
                "grant_type": g.grant_type,
                "grantee_id": g.grantee_id,
                "granted_by": g.granted_by,
                "created_at": g.created_at,
            })
        })
        .collect();
    Ok(json!({ "grants": data, "is_public": is_public, "access_reasons": access_reasons }))
}

/// `GET /api/mcp/share-targets?q=` — search users to share a connector with.
/// Open to any authenticated user (any owner may need to share), NOT admin-gated
/// like the platform's general user directory — capped and username-only so
/// that openness doesn't become a directory-enumeration/email-leak risk.
///
/// `visible_ids` is the org-visibility allowlist resolved by the server via
/// `AuthService::org_visible_user_ids`: `None` = unscoped (OSS, or an EE role
/// that sees everyone), `Some(ids)` = restrict to those users (EE members only
/// find users in their own team/department). `Some(empty)` matches no one.
pub async fn search_share_targets_view(
    state: &McpState,
    q: &str,
    visible_ids: Option<Vec<Uuid>>,
) -> Result<Value> {
    let q = q.trim();
    if q.chars().count() < 2 {
        return Err(McpError::BadRequest(
            "q must be at least 2 characters".into(),
        ));
    }
    let rows = repo::search_users_for_share(&state.db, q, 20, visible_ids.as_deref()).await?;
    let data: Vec<Value> = rows
        .into_iter()
        .map(|(id, username, display_name)| json!({ "user_id": id, "username": username, "display_name": display_name }))
        .collect();
    Ok(json!({ "users": data }))
}

/// `GET /api/mcp/connectors/{id}/consumers` — which agents, users, teams, and
/// departments actually use this connector. Owner/admin-gated, same as
/// sharing — a management view.
///
/// Agents are read off `mcp_agent_connector_access` (an explicit per-agent
/// override row) — correct for public connectors too, since it keys off the
/// override row, not owner reachability, so a public-only user's configured
/// agent still shows up. Users/teams/departments are read off the grant rows
/// directly (entity-level, not exploded per team member — that's
/// `list_access_reasons`'s job for the Share tab); team/department grants are
/// always empty in OSS via the authorizer seam.
pub async fn list_consumers_view(
    state: &McpState,
    caller: Uuid,
    rights: ShareRights,
    connector_id: Uuid,
) -> Result<Value> {
    let connector = owned_shareable(state, caller, rights, connector_id).await?;
    let agents = repo::list_configured_agent_consumers(&state.db, connector.id).await?;

    // Total tools for this connector (for "X of Y" display).
    let total_tools: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM mcp_connector_tools WHERE connector_id = $1")
            .bind(connector_id)
            .fetch_one(&state.db)
            .await
            .unwrap_or(0);

    let agents_json: Vec<Value> = agents
        .into_iter()
        .map(|a| {
            // A connector disabled outright for this agent (Layer-2 toggle) makes
            // every tool unusable, regardless of per-tool block rules.
            let tools_used = if !a.enabled {
                0
            } else {
                let blocked_count = a
                    .tool_rules
                    .as_array()
                    .map(|rules| {
                        rules
                            .iter()
                            .filter(|r| r.get("stance").and_then(|s| s.as_str()) == Some("block"))
                            .count() as i64
                    })
                    .unwrap_or(0);
                (total_tools - blocked_count).max(0)
            };

            json!({
                "agent_id": a.agent_id,
                "agent_name": a.agent_name,
                "agent_display_name": a.agent_display_name,
                "agent_owner_id": a.agent_owner_id,
                "owner_username": a.owner_username,
                "enabled": a.enabled,
                "tools_used": tools_used,
                "total_tools": total_tools,
                "tool_rules": a.tool_rules,
            })
        })
        .collect();

    let grants = repo::list_grants_for_connector(&state.db, connector.id).await?;

    // Resolve labels for user grants and granted_by fields.
    let mut all_user_ids: Vec<Uuid> = grants
        .iter()
        .filter(|g| g.grant_type == "user")
        .filter_map(|g| Uuid::parse_str(&g.grantee_id).ok())
        .collect();
    all_user_ids.extend(grants.iter().filter_map(|g| g.granted_by));
    all_user_ids.sort_unstable();
    all_user_ids.dedup();
    let labels = repo::resolve_user_labels(&state.db, &all_user_ids).await?;

    let users_json: Vec<Value> = grants
        .iter()
        .filter(|g| g.grant_type == "user")
        .filter_map(|g| {
            let user_id = Uuid::parse_str(&g.grantee_id).ok()?;
            let (username, display_name) = labels.get(&user_id)?;
            let granted_by_name = g
                .granted_by
                .and_then(|id| labels.get(&id).map(|(u, _)| u.clone()));
            Some(json!({
                "user_id": user_id,
                "username": username,
                "display_name": display_name,
                "granted_by": g.granted_by,
                "granted_by_username": granted_by_name,
                "created_at": g.created_at,
            }))
        })
        .collect();

    let (teams, departments) = state
        .authorizer
        .list_org_grant_consumers(&state.db, connector.id)
        .await?;

    Ok(
        json!({ "agents": agents_json, "users": users_json, "teams": teams, "departments": departments }),
    )
}

/// `POST /api/mcp/connectors/{id}/pin` — pin a connector for quick access.
/// Requires the connector be reachable (Layer 1) — pinning something you
/// can't use would be a pointless, confusing shortlist entry.
pub async fn pin_connector_view(state: &McpState, user_id: Uuid, connector_id: Uuid) -> Result<()> {
    if !state
        .authorizer
        .can_access_connector(&state.db, user_id, connector_id)
        .await?
    {
        return Err(McpError::NotFound(format!(
            "connector '{connector_id}' not found"
        )));
    }
    repo::pin_connector(&state.db, user_id, connector_id).await
}

/// `DELETE /api/mcp/connectors/{id}/pin` — unpin.
pub async fn unpin_connector_view(
    state: &McpState,
    user_id: Uuid,
    connector_id: Uuid,
) -> Result<()> {
    repo::unpin_connector(&state.db, user_id, connector_id).await?;
    Ok(())
}

/// `GET /api/mcp/connectors/pinned` — the caller's pinned connectors, filtered
/// to ones still reachable (a stale pin on a since-revoked connector must not
/// leak it), most recently pinned first.
pub async fn list_pinned_view(state: &McpState, user_id: Uuid) -> Result<Value> {
    let pinned_ids = repo::list_pinned_connector_ids(&state.db, user_id).await?;
    Ok(json!({ "connectors": connectors_reachable_in_order(state, user_id, &pinned_ids).await? }))
}

/// `GET /api/mcp/connectors/recent` — the caller's recently-used connectors
/// (derived from real connect activity, not a page-view tracker), filtered to
/// ones still reachable, most recent first.
pub async fn list_recent_view(state: &McpState, user_id: Uuid) -> Result<Value> {
    let recent_ids = repo::list_recent_connector_ids(&state.db, user_id, 10).await?;
    Ok(json!({ "connectors": connectors_reachable_in_order(state, user_id, &recent_ids).await? }))
}

/// Resolve `ids` to full connector DTOs, preserving order, dropping any the
/// caller can no longer reach.
async fn connectors_reachable_in_order(
    state: &McpState,
    user_id: Uuid,
    ids: &[Uuid],
) -> Result<Vec<Value>> {
    let mut out = Vec::with_capacity(ids.len());
    for &id in ids {
        if !state
            .authorizer
            .can_access_connector(&state.db, user_id, id)
            .await?
        {
            continue;
        }
        if let Some(c) = repo::get_connector_by_id(&state.db, id).await? {
            let mut dto = connector_dto(&c);
            dto["is_owner"] = json!(c.owner_id == Some(user_id));
            out.push(dto);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_limits_refuse_an_overlong_display_name_or_description() {
        let long_name = "n".repeat(MAX_DISPLAY_NAME_CHARS + 1);
        let long_description = "d".repeat(MAX_DESCRIPTION_CHARS + 1);
        assert!(check_text_limits(Some("GitHub"), Some("Issues and PRs")).is_ok());
        assert!(check_text_limits(None, None).is_ok());
        assert!(check_text_limits(Some(&long_name), None).is_err());
        assert!(check_text_limits(None, Some(&long_description)).is_err());
    }

    #[test]
    fn a_fallback_description_is_cut_on_a_character_boundary() {
        let long = "é".repeat(MAX_DESCRIPTION_CHARS + 5);
        let cut = bounded_description(Some(long)).unwrap();
        assert_eq!(cut.chars().count(), MAX_DESCRIPTION_CHARS);
        assert_eq!(
            bounded_description(Some("short".into())).as_deref(),
            Some("short")
        );
        assert_eq!(bounded_description(None), None);
    }

    #[tokio::test]
    async fn probe_reads_public_client_support_from_origin_metadata() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(401)
            .with_header(
                "www-authenticate",
                r#"Bearer error="invalid_token", resource_metadata="https://nowhere.invalid/x""#,
            )
            .create_async()
            .await;
        server
            .mock("GET", "/.well-known/oauth-authorization-server")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "authorization_endpoint": "https://host.example/authorize",
                    "token_endpoint": "https://idp.example/token",
                    "token_endpoint_auth_methods_supported": ["none"],
                })
                .to_string(),
            )
            .create_async()
            .await;

        let view = probe_server(
            &OutboundClient::public(reqwest::Client::new()),
            &format!("{}/mcp", server.url()),
        )
        .await
        .expect("probe succeeds");

        assert_eq!(view["auth_type"], "oauth2");
        assert_eq!(view["supports_dcr"], false);
        assert_eq!(view["public_client"], true);
        assert!(
            view["hint"]
                .as_str()
                .unwrap()
                .contains("no client secret is needed")
        );
    }

    async fn mount_plain_bearer_server(server: &mut mockito::ServerGuard) {
        server
            .mock("POST", "/mcp")
            .with_status(401)
            .with_header(
                "www-authenticate",
                r#"Bearer realm="OAuth", error="invalid_token""#,
            )
            .create_async()
            .await;
        for path in [
            "/.well-known/oauth-protected-resource/mcp",
            "/.well-known/oauth-protected-resource",
        ] {
            server
                .mock("GET", path)
                .with_status(404)
                .create_async()
                .await;
        }
    }

    #[tokio::test]
    async fn probe_reports_oauth_for_a_plain_bearer_401_with_origin_metadata() {
        let mut server = mockito::Server::new_async().await;
        mount_plain_bearer_server(&mut server).await;
        server
            .mock("GET", "/.well-known/oauth-authorization-server")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                json!({
                    "issuer": server.url(),
                    "authorization_endpoint": "https://host.example/authorize",
                    "token_endpoint": "https://host.example/token",
                    "registration_endpoint": "https://host.example/register",
                    "token_endpoint_auth_methods_supported": ["none"],
                })
                .to_string(),
            )
            .create_async()
            .await;

        let view = probe_server(
            &OutboundClient::public(reqwest::Client::new()),
            &format!("{}/mcp", server.url()),
        )
        .await
        .expect("probe succeeds");

        assert_eq!(view["auth_type"], "oauth2");
        assert_eq!(view["supports_dcr"], true);
    }

    #[tokio::test]
    async fn probe_keeps_the_api_key_answer_for_a_plain_bearer_401_without_origin_metadata() {
        let mut server = mockito::Server::new_async().await;
        mount_plain_bearer_server(&mut server).await;

        let view = probe_server(
            &OutboundClient::public(reqwest::Client::new()),
            &format!("{}/mcp", server.url()),
        )
        .await
        .expect("probe succeeds");

        assert_eq!(view["auth_type"], "bearer");
        assert_eq!(view["requires"], "api_key_input");
    }

    #[test]
    fn classify_response_cases() {
        assert_eq!(
            classify_response(StatusCode::OK, ""),
            DetectedAuthType::None
        );
        assert_eq!(
            classify_response(StatusCode::CREATED, "Bearer"),
            DetectedAuthType::None
        );
        assert_eq!(
            classify_response(StatusCode::UNAUTHORIZED, "Bearer resource_metadata=\"x\""),
            DetectedAuthType::OAuth2
        );
        assert_eq!(
            classify_response(StatusCode::UNAUTHORIZED, ""),
            DetectedAuthType::Bearer
        );
        assert_eq!(
            classify_response(StatusCode::INTERNAL_SERVER_ERROR, ""),
            DetectedAuthType::Bearer
        );
        assert_eq!(
            classify_response(StatusCode::NOT_FOUND, ""),
            DetectedAuthType::Bearer
        );
    }

    #[test]
    fn detected_auth_type_as_str() {
        assert_eq!(DetectedAuthType::None.as_str(), "none");
        assert_eq!(DetectedAuthType::OAuth2.as_str(), "oauth2");
        assert_eq!(DetectedAuthType::Bearer.as_str(), "bearer");
    }

    #[test]
    fn auth_types_contains_all_five() {
        for kind in ["none", "bearer", "basic", "oauth2", "url_param"] {
            assert!(AUTH_TYPES.contains(&kind));
        }
        assert_eq!(AUTH_TYPES.len(), 5);
    }

    /// A spec-compliant no-auth Streamable HTTP server (e.g. mcp.deepwiki.com)
    /// 406s a bare `initialize` unless the client sends this — without it,
    /// probe misclassified every such server as requiring a bearer token,
    /// for a reason unrelated to authentication.
    #[tokio::test]
    async fn probe_initialize_sends_the_streamable_http_accept_header() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("POST", "/mcp")
            .match_header("accept", "application/json, text/event-stream")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"jsonrpc":"2.0","id":1,"result":{}}"#)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (detected, status, metadata) =
            probe_initialize(&client, &format!("{}/mcp", server.url()))
                .await
                .unwrap();

        mock.assert_async().await;
        assert_eq!(detected, DetectedAuthType::None);
        assert_eq!(status, 200);
        assert_eq!(metadata, ProbedMetadata::default());
    }

    #[tokio::test]
    async fn probe_initialize_captures_instructions_from_plain_json() {
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"x","version":"1"},"instructions":"Use tool X for Y."}}"#,
            )
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        assert_eq!(metadata.instructions.as_deref(), Some("Use tool X for Y."));
        // `serverInfo` here carries no `description` field at all — must not
        // be conflated with `instructions`.
        assert_eq!(metadata.server_description, None);
    }

    /// `cap_instructions`'s char-boundary back-off, exercised directly (not
    /// through `probe_initialize`/mockito): a multi-byte character (a 4-byte
    /// emoji) straddles the `MAX_INSTRUCTIONS_BYTES` cut point — a naive
    /// byte-oriented truncation would slice through the middle of it and
    /// produce invalid UTF-8 (a panic on the `String` indexing, in fact,
    /// since `str` slicing at a non-boundary index panics). Proves the
    /// back-off walks the cut point back to the nearest boundary and the
    /// result is always valid UTF-8, at or under the cap.
    #[test]
    fn cap_instructions_backs_off_to_a_char_boundary_when_a_multi_byte_char_straddles_the_cap() {
        // `MAX_INSTRUCTIONS_BYTES - 1` ASCII bytes, then a 4-byte emoji whose
        // first byte lands exactly one byte before the cap — its remaining
        // three bytes straddle `MAX_INSTRUCTIONS_BYTES`, so a bare
        // `s[..MAX_INSTRUCTIONS_BYTES]` would panic (not just misbehave).
        let prefix = "a".repeat(MAX_INSTRUCTIONS_BYTES - 1);
        let oversized = format!("{prefix}😀 more text after it");

        let capped = cap_instructions(oversized);

        assert!(
            capped.len() <= MAX_INSTRUCTIONS_BYTES,
            "must never exceed the cap: {}",
            capped.len()
        );
        assert!(
            std::str::from_utf8(capped.as_bytes()).is_ok(),
            "must be valid UTF-8"
        );
        // The whole multi-byte char must have been dropped, not sliced —
        // the back-off must land exactly where the prefix ends.
        assert_eq!(capped, prefix);
    }

    /// A third-party server's `instructions` is forwarded verbatim into every
    /// agent's system prompt — an oversized value must be capped at harvest
    /// time (`cap_instructions`), not left for every downstream consumer to
    /// remember to bound.
    #[tokio::test]
    async fn probe_initialize_truncates_oversized_instructions() {
        let oversized = "a".repeat(MAX_INSTRUCTIONS_BYTES + 1024);
        let body = json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"instructions": oversized},
        })
        .to_string();

        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        let instructions = metadata.instructions.expect("instructions must be present");
        assert_eq!(instructions.len(), MAX_INSTRUCTIONS_BYTES);
        assert!(instructions.chars().all(|c| c == 'a'));
    }

    #[tokio::test]
    async fn probe_initialize_captures_instructions_from_sse_response() {
        // Real servers (confirmed live: Firecrawl) answer with an SSE-formatted
        // body even for a plain `initialize` call — must not silently miss
        // `instructions` in that shape.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "text/event-stream")
            .with_body(
                "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"instructions\":\"SSE-delivered description.\"}}\n\n",
            )
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        assert_eq!(
            metadata.instructions.as_deref(),
            Some("SSE-delivered description.")
        );
    }

    #[tokio::test]
    async fn probe_initialize_instructions_is_none_on_error_status() {
        // A 401 (auth-required) response must never be mistaken for a
        // successful body carrying instructions — even if the error body
        // happens to contain the same field name somewhere.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(401)
            .with_header("content-type", "application/json")
            .with_body(r#"{"error":{"instructions":"not a real instructions field"}}"#)
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        assert_eq!(metadata, ProbedMetadata::default());
    }

    #[tokio::test]
    async fn probe_initialize_falls_back_to_server_info_description() {
        // Confirmed live: Apify sets `serverInfo.description` instead of (well,
        // actually alongside) `instructions`. A server that sets ONLY this
        // field must still be captured — as `server_description`, not
        // `instructions` (they are two distinct signals since the
        // instructions/description split; only `description_fallback()`
        // merges them back for the description-fallback/probe-preview use).
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{"serverInfo":{"name":"x","version":"1","description":"Extract data from any website."}}}"#,
            )
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        assert_eq!(metadata.instructions, None);
        assert_eq!(
            metadata.server_description.as_deref(),
            Some("Extract data from any website.")
        );
        assert_eq!(
            metadata.description_fallback().as_deref(),
            Some("Extract data from any website.")
        );
    }

    #[tokio::test]
    async fn probe_initialize_prefers_instructions_over_server_info_description() {
        // When both are present (confirmed live: Apify sets both), each is
        // captured separately — `instructions` is not discarded in favor of
        // `server_description`, nor vice versa — but the combined
        // `description_fallback()` value still prefers `instructions` as the
        // richer, more authoritative field.
        let mut server = mockito::Server::new_async().await;
        server
            .mock("POST", "/mcp")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(
                r#"{"jsonrpc":"2.0","id":1,"result":{"instructions":"Full guide.","serverInfo":{"name":"x","version":"1","description":"Short tagline."}}}"#,
            )
            .create_async()
            .await;

        let client = reqwest::Client::new();
        let (_, _, metadata) = probe_initialize(&client, &format!("{}/mcp", server.url()))
            .await
            .unwrap();

        assert_eq!(metadata.instructions.as_deref(), Some("Full guide."));
        assert_eq!(
            metadata.server_description.as_deref(),
            Some("Short tagline.")
        );
        assert_eq!(
            metadata.description_fallback().as_deref(),
            Some("Full guide.")
        );
    }

    fn server_at(url: &str, logo_url: Option<&str>) -> McpConnector {
        McpConnector {
            id: Uuid::new_v4(),
            provider_type: "mcp_server".into(),
            owner_id: None,
            name: "linear".into(),
            display_name: None,
            logo_url: logo_url.map(str::to_string),
            description: None,
            instructions: None,
            auth_config_id: None,
            auth_scheme: None,
            use_composio_managed: None,
            url: Some(url.into()),
            transport: Some("streamable_http".into()),
            auth_type: Some("oauth2".into()),
            url_param_name: None,
            credential_header_name: None,
            headers: None,
            is_active: Some(true),
            oauth_authorization_endpoint: None,
            oauth_token_endpoint: None,
            oauth_client_id: None,
            oauth_client_secret: None,
            oauth_scopes: None,
            oauth_send_resource: None,
            source_kind: crate::repo::SourceKind::ExternalUrl,
            auto_enable: false,
            build_status: None,
            container_image_tag: None,
            setup_status: None,
            setup_error: None,
            private_network: false,
            created_at: chrono::Utc::now(),
            updated_at: chrono::Utc::now(),
        }
    }

    fn linear() -> &'static BuiltinMcp {
        builtin_catalog::for_url("https://mcp.linear.app/mcp").unwrap()
    }

    #[test]
    fn a_built_in_with_no_synced_tools_shows_the_count_the_catalog_remembers() {
        let at_linear = server_at("https://mcp.linear.app/mcp", None);
        assert_eq!(
            shown_tool_count(0, &at_linear),
            i64::from(linear().tool_count)
        );
        assert_eq!(shown_tool_count(7, &at_linear), 7, "a real sync wins");
        let elsewhere = server_at("https://example.com/mcp", None);
        assert_eq!(shown_tool_count(0, &elsewhere), 0);
    }

    #[test]
    fn a_server_at_a_built_in_url_without_a_logo_gets_the_built_in_logo() {
        for url in ["https://mcp.linear.app/mcp", "https://mcp.linear.app/mcp/"] {
            let dto = connector_dto(&server_at(url, None));
            assert_eq!(dto["logo_url"], linear().logo);
        }
    }

    #[test]
    fn an_explicit_logo_wins_and_an_unknown_url_stays_without_one() {
        let own = connector_dto(&server_at(
            "https://mcp.linear.app/mcp",
            Some("https://x/l.png"),
        ));
        assert_eq!(own["logo_url"], "https://x/l.png");
        let other = connector_dto(&server_at("https://example.com/mcp", None));
        assert!(other["logo_url"].is_null());
    }

    #[test]
    fn a_system_connector_never_takes_a_built_in_logo() {
        let mut system = server_at("https://mcp.linear.app/mcp", None);
        system.provider_type = "system".into();
        assert!(connector_dto(&system)["logo_url"].is_null());
    }
}
