//! The credential Nasiko sends an external agent, when its card asks callers for one.
//!
//! An A2A card declares how callers authenticate in `securitySchemes`. Nasiko supports the two
//! that are a single header: an API key in a header, and an HTTP bearer token. The scheme is read
//! from the card at registration and sync (`metadata->'auth'`: which header, and whether the value
//! takes a `Bearer ` prefix); the owner sets the value with `PUT /api/agents/{id}/credential`, and
//! it is stored encrypted (`agents.external_credential`). The resolver adds the header to every
//! forward (`agent_resolver.rs`), so the proxy, direct dispatch, routed legs, MAF and HITL resume
//! all send it. The value is never returned.

use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::put,
};
use nasiko_secrets::SecretsCrypto;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;
use uuid::Uuid;

use crate::auth::Claims;
use crate::refusal::{Refusal, data};
use crate::state::AppState;

/// Longest credential accepted; it becomes a request header.
const MAX_CREDENTIAL_CHARS: usize = 4096;

pub fn router() -> Router<AppState> {
    Router::new().route(
        "/agents/{id}/credential",
        put(set_credential).delete(clear_credential),
    )
}

/// How the agent's card asks to be called: stored in `metadata->'auth'`, shown to the owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
pub struct AuthScheme {
    /// The scheme's name in the card's `securitySchemes`.
    pub scheme: String,
    /// `api_key` (the value is sent as is) or `bearer` (sent as `Bearer <value>`).
    pub kind: AuthKind,
    /// The request header the value goes in.
    pub header: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum AuthKind {
    ApiKey,
    Bearer,
}

impl AuthScheme {
    /// The header to send for `credential`.
    pub fn header_for(&self, credential: &str) -> (String, String) {
        let value = match self.kind {
            AuthKind::ApiKey => credential.to_owned(),
            AuthKind::Bearer => format!("Bearer {credential}"),
        };
        (self.header.clone(), value)
    }
}

/// What the card declares, as far as Nasiko can act on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardAuth {
    /// The card declares no scheme: calls go without a credential.
    None,
    /// A scheme Nasiko can send.
    Supported(AuthScheme),
    /// Schemes Nasiko cannot send (OAuth 2, OpenID Connect, mutual TLS, a key in a query or a
    /// cookie). The agent is registered, but calls that need the credential will be refused by it.
    Unsupported(Vec<String>),
}

/// The scheme to use from a card. A scheme the card requires (`security`, or 1.0's
/// `securityRequirements`) wins over one it only declares; among equals, the first by name.
/// Reads both the 0.3 shape (`{"type": "apiKey", "in": "header", "name": …}`,
/// `{"type": "http", "scheme": "bearer"}`) and the 1.0 shape (`{"apiKeySecurityScheme": …}`,
/// `{"httpAuthSecurityScheme": …}`).
pub fn card_auth(card: &Value) -> CardAuth {
    let Some(schemes) = card.get("securitySchemes").and_then(Value::as_object) else {
        return CardAuth::None;
    };
    if schemes.is_empty() {
        return CardAuth::None;
    }
    let required = required_scheme_names(card);
    let mut names: Vec<&String> = schemes.keys().collect();
    names.sort_by_key(|name| (!required.contains(name.as_str()), name.as_str()));
    for name in &names {
        if let Some(scheme) = supported_scheme(name, &schemes[name.as_str()]) {
            return CardAuth::Supported(scheme);
        }
    }
    CardAuth::Unsupported(names.into_iter().cloned().collect())
}

fn required_scheme_names(card: &Value) -> std::collections::HashSet<&str> {
    let mut names = std::collections::HashSet::new();
    // 0.3: `security: [{ "<scheme>": [scopes] }]`.
    for requirement in card
        .get("security")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        names.extend(
            requirement
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
                .map(String::as_str),
        );
    }
    // 1.0: `securityRequirements: [{ "schemes": { "<scheme>": { "list": [scopes] } } }]`.
    for requirement in card
        .get("securityRequirements")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let schemes = requirement.get("schemes").unwrap_or(requirement);
        names.extend(
            schemes
                .as_object()
                .into_iter()
                .flat_map(|m| m.keys())
                .map(String::as_str),
        );
    }
    names
}

fn supported_scheme(name: &str, scheme: &Value) -> Option<AuthScheme> {
    let str_field = |value: &Value, key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    let make = |kind, header: String| {
        Some(AuthScheme {
            scheme: name.to_owned(),
            kind,
            header,
        })
    };
    // 1.0 wraps each scheme in a one-key object named for its type.
    if let Some(api_key) = scheme.get("apiKeySecurityScheme") {
        let location = str_field(api_key, "location").or_else(|| str_field(api_key, "in"));
        return match location.as_deref().map(str::to_ascii_lowercase).as_deref() {
            Some("header") => make(
                AuthKind::ApiKey,
                sendable_header(str_field(api_key, "name")?)?,
            ),
            _ => None,
        };
    }
    if let Some(http) = scheme.get("httpAuthSecurityScheme") {
        return is_bearer(str_field(http, "scheme"))
            .then(|| make(AuthKind::Bearer, "Authorization".into()))
            .flatten();
    }
    match str_field(scheme, "type").as_deref() {
        Some("apiKey") => match str_field(scheme, "in").as_deref() {
            Some("header") => make(
                AuthKind::ApiKey,
                sendable_header(str_field(scheme, "name")?)?,
            ),
            _ => None,
        },
        Some("http") => is_bearer(str_field(scheme, "scheme"))
            .then(|| make(AuthKind::Bearer, "Authorization".into()))
            .flatten(),
        _ => None,
    }
}

/// Headers the platform sets on a forward itself, or that describe the request rather than the
/// caller. A card cannot ask for its credential under one of these.
const RESERVED_HEADERS: &[&str] = &[
    "host",
    "content-type",
    "content-length",
    "content-encoding",
    "transfer-encoding",
    "connection",
    "upgrade",
    "te",
    "trailer",
    "expect",
    "accept",
    "accept-encoding",
    "user-agent",
    "cookie",
    "proxy-authorization",
    "forwarded",
    "traceparent",
    "tracestate",
    "baggage",
];

/// The card's API-key header name, when it is a valid header name that is not one of
/// [`RESERVED_HEADERS`]. Otherwise the scheme is one Nasiko cannot send, and the card's response
/// lists it as unsupported.
fn sendable_header(name: String) -> Option<String> {
    let parsed = axum::http::HeaderName::from_bytes(name.as_bytes()).ok()?;
    let reserved = RESERVED_HEADERS.contains(&parsed.as_str())
        || parsed.as_str().starts_with("x-forwarded-")
        || parsed.as_str().starts_with("x-nasiko-");
    (!reserved).then_some(name)
}

fn is_bearer(scheme: Option<String>) -> bool {
    scheme.is_some_and(|s| s.eq_ignore_ascii_case("bearer"))
}

/// The header the resolver adds for an external agent: the stored credential in the card's
/// scheme. `None` when the card asks for none, or no credential is set. A credential that cannot
/// be decrypted is logged and left off: the agent then refuses the call, which says what is wrong.
pub fn outbound_header(
    agent_id: Uuid,
    auth: Option<&Value>,
    credential: Option<&str>,
) -> Option<(String, String)> {
    let scheme: AuthScheme = serde_json::from_value(auth?.clone()).ok()?;
    let encrypted = credential?;
    match SecretsCrypto::for_agent(agent_id).decrypt(encrypted) {
        Ok(value) => Some(scheme.header_for(&value)),
        Err(error) => {
            tracing::warn!(%agent_id, %error, "external agent: the stored credential does not decrypt");
            None
        }
    }
}

// ─── Routes ──────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize, ToSchema)]
pub(crate) struct SetCredentialRequest {
    /// The API key or bearer token, without a `Bearer ` prefix.
    value: String,
}

/// `{ "data": CredentialResponse }`, the standard envelope.
#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CredentialEnvelope {
    data: CredentialResponse,
}

#[derive(Debug, Serialize, ToSchema)]
pub(crate) struct CredentialResponse {
    agent_id: Uuid,
    /// The scheme the credential is sent in.
    auth: AuthScheme,
    /// Whether a credential is now stored.
    credential_set: bool,
}

#[utoipa::path(
    put,
    path = "/api/agents/{id}/credential",
    tag = "catalog",
    params(("id" = Uuid, Path, description = "External agent id")),
    request_body = SetCredentialRequest,
    responses(
        (status = 200, description = "Stored; sent on every call from now on", body = CredentialEnvelope),
        (status = 400, description = "`invalid_credential`: empty, too long or not a header value"),
        (status = 404, description = "`agent_not_found`: no such agent, or not yours"),
        (status = 409, description = "`not_external`, or `no_auth_scheme`: the card declares no scheme Nasiko can send"),
        (status = 422, description = "`invalid_body`"),
    ),
)]
pub(crate) async fn set_credential(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
    body: Bytes,
) -> Response {
    let result = async {
        let body: SetCredentialRequest = serde_json::from_slice(&body).map_err(|error| {
            Refusal::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_body",
                format!("expected {{\"value\": string}}: {error}"),
            )
        })?;
        let value = body.value.trim();
        if value.is_empty()
            || value.chars().count() > MAX_CREDENTIAL_CHARS
            || reqwest::header::HeaderValue::from_str(value).is_err()
        {
            return Err(Refusal::new(
                StatusCode::BAD_REQUEST,
                "invalid_credential",
                "the credential must be 1-4096 characters usable in a request header",
            ));
        }
        let (agent_id, auth) = owned_external_scheme(&state, &claims, &id).await?;
        let encrypted = SecretsCrypto::for_agent(agent_id).encrypt(value);
        store(&state, agent_id, Some(&encrypted)).await?;
        Ok::<_, Refusal>(CredentialResponse {
            agent_id,
            auth,
            credential_set: true,
        })
    }
    .await;
    match result {
        Ok(response) => data(StatusCode::OK, response),
        Err(refusal) => refusal.into_response(),
    }
}

#[utoipa::path(
    delete,
    path = "/api/agents/{id}/credential",
    tag = "catalog",
    params(("id" = Uuid, Path, description = "External agent id")),
    responses(
        (status = 200, description = "Removed; calls go without it", body = CredentialEnvelope),
        (status = 404, description = "`agent_not_found`"),
        (status = 409, description = "`not_external` or `no_auth_scheme`"),
    ),
)]
pub(crate) async fn clear_credential(
    State(state): State<AppState>,
    claims: Claims,
    Path(id): Path<String>,
) -> Response {
    let result = async {
        let (agent_id, auth) = owned_external_scheme(&state, &claims, &id).await?;
        store(&state, agent_id, None).await?;
        Ok::<_, Refusal>(CredentialResponse {
            agent_id,
            auth,
            credential_set: false,
        })
    }
    .await;
    match result {
        Ok(response) => data(StatusCode::OK, response),
        Err(refusal) => refusal.into_response(),
    }
}

async fn store(state: &AppState, agent_id: Uuid, encrypted: Option<&str>) -> Result<(), Refusal> {
    sqlx::query("UPDATE agents SET external_credential = $2, updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .bind(encrypted)
        .execute(&state.db)
        .await
        .map(|_| ())
        .map_err(|e| Refusal::internal("external agent credential: database error", e))
}

/// The agent and its card's scheme, for its owner (or a superuser); see
/// `external::owned_external_agent` for the refusals.
async fn owned_external_scheme(
    state: &AppState,
    claims: &Claims,
    raw_id: &str,
) -> Result<(Uuid, AuthScheme), Refusal> {
    let agent = super::external::owned_external_agent(state, claims, raw_id).await?;
    let agent_id = agent.id;
    let auth = agent
        .metadata
        .get("auth")
        .and_then(|auth| serde_json::from_value::<AuthScheme>(auth.clone()).ok())
        .ok_or_else(|| {
            Refusal::new(
                StatusCode::CONFLICT,
                "no_auth_scheme",
                "this agent's card declares no API-key or bearer scheme; calls go without a \
                 credential",
            )
        })?;
    Ok((agent_id, auth))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn supported(card: Value) -> AuthScheme {
        match card_auth(&card) {
            CardAuth::Supported(scheme) => scheme,
            other => panic!("expected a supported scheme, got {other:?}"),
        }
    }

    #[test]
    fn a_header_name_that_cannot_or_must_not_be_sent_is_unsupported() {
        for name in [
            "X Api Key",
            "traceparent",
            "Host",
            "Content-Type",
            "X-Forwarded-For",
        ] {
            let card = json!({
                "securitySchemes": { "key": { "type": "apiKey", "in": "header", "name": name } }
            });
            assert!(
                matches!(card_auth(&card), CardAuth::Unsupported(ref s) if s == &["key"]),
                "{name}"
            );
        }
        let card = json!({
            "securitySchemes": {
                "key": { "apiKeySecurityScheme": { "location": "header", "name": "tracestate" } }
            }
        });
        assert!(matches!(card_auth(&card), CardAuth::Unsupported(_)));
    }

    #[test]
    fn a_0_3_header_api_key_is_sent_as_is() {
        let scheme = supported(json!({"securitySchemes": {
            "key": {"type": "apiKey", "in": "header", "name": "X-API-Key"}
        }}));
        assert_eq!(scheme.kind, AuthKind::ApiKey);
        assert_eq!(
            scheme.header_for("s3cret"),
            ("X-API-Key".into(), "s3cret".into())
        );
    }

    #[test]
    fn a_0_3_bearer_scheme_goes_in_authorization() {
        let scheme = supported(json!({"securitySchemes": {
            "jwt": {"type": "http", "scheme": "Bearer", "bearerFormat": "JWT"}
        }}));
        assert_eq!(
            scheme.header_for("t"),
            ("Authorization".into(), "Bearer t".into())
        );
    }

    #[test]
    fn the_1_0_shapes_are_read() {
        let key = supported(json!({"securitySchemes": {
            "k": {"apiKeySecurityScheme": {"location": "header", "name": "X-Key"}}
        }}));
        assert_eq!(key.header, "X-Key");
        let bearer = supported(json!({"securitySchemes": {
            "b": {"httpAuthSecurityScheme": {"scheme": "bearer"}}
        }}));
        assert_eq!(bearer.kind, AuthKind::Bearer);
    }

    #[test]
    fn a_required_scheme_wins_over_one_only_declared() {
        let card = json!({
            "securitySchemes": {
                "a_key": {"type": "apiKey", "in": "header", "name": "X-A"},
                "b_bearer": {"type": "http", "scheme": "bearer"},
            },
            "security": [{"b_bearer": []}],
        });
        assert_eq!(supported(card).scheme, "b_bearer");
        let card_1_0 = json!({
            "securitySchemes": {
                "a_key": {"apiKeySecurityScheme": {"location": "header", "name": "X-A"}},
                "b_bearer": {"httpAuthSecurityScheme": {"scheme": "bearer"}},
            },
            "securityRequirements": [{"schemes": {"b_bearer": {"list": []}}}],
        });
        assert_eq!(supported(card_1_0).scheme, "b_bearer");
    }

    #[test]
    fn schemes_nasiko_cannot_send_are_reported_not_used() {
        let card = json!({"securitySchemes": {
            "oauth": {"type": "oauth2", "flows": {}},
            "query": {"type": "apiKey", "in": "query", "name": "key"},
        }});
        assert_eq!(
            card_auth(&card),
            CardAuth::Unsupported(vec!["oauth".into(), "query".into()])
        );
        assert_eq!(card_auth(&json!({"name": "a"})), CardAuth::None);
        assert_eq!(card_auth(&json!({"securitySchemes": {}})), CardAuth::None);
    }
}
