use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{AppendHeaders, IntoResponse, Redirect},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use tracing::warn;
use uuid::Uuid;

use std::collections::HashMap;

use crate::agent_scaling::{ParkingPolicy, save_parking_policy};
use crate::agents::upload::BuildJobPayload;
use crate::agents::utils::set_upload_status;
use crate::auth::login::request_is_https;
use nasiko_secrets::SecretsCrypto;

use crate::{auth::Claims, state::AppState};

/// Public routes — no auth required (GitHub redirects the browser here).
/// Merged at the root level in `lib.rs` so the callback URL is reachable
/// without a bearer token.
pub fn public_router() -> Router<AppState> {
    Router::new()
        .route("/api/auth/github/callback", get(github_callback))
        // Unauthenticated SSO login: returns {"auth_url": "..."} so the client
        // can open GitHub consent in a new tab without holding a session token.
        .route("/api/auth/github/login-user", get(github_login_user))
        .route("/api/auth/github/status", get(github_login_configured))
        .route(GITHUB_START_PATH, get(github_start))
}

/// Protected routes — served under /api/v1 with require_auth middleware.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/github/login", get(github_login))
        .route("/github/login-link", get(github_login_link))
        .route("/auth/github/token", get(github_token))
        .route("/github/user", get(github_status))
        .route("/github/repositories", get(github_repos))
        .route("/github/logout", delete(github_logout))
        .route("/github/clone", post(github_clone))
}

// ── Helpers ───────────────────────────────────────────────────────────────────

pub(crate) async fn load_github_token(db: &PgPool, user_id: Uuid) -> Option<String> {
    let row: Option<(serde_json::Value,)> = match sqlx::query_as(
        "SELECT provider_metadata FROM user_identities \
         WHERE user_id = $1 AND provider = 'github'",
    )
    .bind(user_id)
    .fetch_optional(db)
    .await
    {
        Ok(r) => r,
        Err(e) => {
            warn!(user_id = %user_id, %e, "DB error reading GitHub token");
            return None;
        }
    };

    let encrypted = row.and_then(|(meta,)| {
        meta.get("access_token")
            .and_then(|t| t.as_str())
            .map(|s| s.to_string())
    })?;

    match SecretsCrypto::for_user(user_id).decrypt(&encrypted) {
        Ok(token) => Some(token),
        Err(e) => {
            warn!(user_id = %user_id, %e, "GitHub token decryption failed — re-auth required");
            None
        }
    }
}

/// Mirrors `oss/github`'s own `OAUTH_STATE_MAX_AGE_SECS` — the Redis single-use
/// marker never needs to outlive the window during which the signed state is
/// itself still considered valid.
const OAUTH_STATE_TTL_SECS: i64 = 600;

/// Atomically mark an OAuth `state` value as consumed so a captured/replayed
/// `state` cannot be used a second time even though it is still a validly
/// signed, non-expired token (the HMAC + expiry checks in
/// `GitHubService::verify_state` only prove the state hasn't been *tampered
/// with*, not that it hasn't been *reused*).
///
/// Uses a single `SET key 1 NX EX ttl` Redis command — atomic across
/// concurrent callback requests racing on the same `state`, so two requests
/// replaying one captured value cannot both win. The key is the SHA-256 of the
/// raw state string (bounded length, safe charset) rather than the state
/// itself, to keep Redis keys short and avoid depending on the state's own
/// encoding.
///
/// Returns `Ok(true)` on first use (proceed), `Ok(false)` if already consumed
/// (reject as a replay).
async fn consume_oauth_state(
    redis: &nasiko_redis::SharedRedis,
    raw_state: &str,
) -> redis::RedisResult<bool> {
    let mut hasher = Sha256::new();
    hasher.update(raw_state.as_bytes());
    let key = format!(
        "oauth:github:state:used:{}",
        URL_SAFE_NO_PAD.encode(hasher.finalize())
    );

    let mut conn = redis.connection().await?;
    let set: Option<String> = redis::cmd("SET")
        .arg(&key)
        .arg("1")
        .arg("NX")
        .arg("EX")
        .arg(OAUTH_STATE_TTL_SECS)
        .query_async(&mut conn)
        .await?;

    Ok(set.is_some())
}

/// The cookie that binds an OAuth `state` to the browser that asked for it.
/// GitHub's callback carries the state, so without this anyone can hand their
/// own consent link to someone else: the victim's GitHub token would then be
/// stored on the attacker's account (connect), or the victim signed in as the
/// attacker (login). The value is only ever set in a response to the browser
/// that started the flow, and the callback refuses a state it does not match.
const OAUTH_BINDING_COOKIE: &str = "github_oauth";

/// `__Host-` over https, so a sibling host cannot plant the cookie.
fn binding_cookie_name(secure: bool) -> String {
    if secure {
        format!("__Host-{OAUTH_BINDING_COOKIE}")
    } else {
        OAUTH_BINDING_COOKIE.to_owned()
    }
}

/// Host-only, `HttpOnly`, and `Lax` so it rides the top-level navigation back
/// from GitHub (and the relay's redirect), which a `Strict` cookie does not.
fn binding_cookie(value: &str, secure: bool, max_age_secs: i64) -> String {
    let secure_attr = if secure { " Secure;" } else { "" };
    format!(
        "{}={value}; HttpOnly;{secure_attr} Path=/; SameSite=Lax; Max-Age={max_age_secs}",
        binding_cookie_name(secure)
    )
}

/// 32 random bytes as URL-safe base64.
fn new_browser_nonce() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn binding_cookie_value(headers: &HeaderMap, secure: bool) -> Option<&str> {
    let name = binding_cookie_name(secure);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|part| part.trim().strip_prefix(name.as_str())?.strip_prefix('='))
        .filter(|v| !v.is_empty())
}

/// Whether the browser presenting the callback is the one the state was
/// minted for. Compares digests, so there is no byte-by-byte early exit.
fn browser_matches_state(headers: &HeaderMap, state_nonce: &str) -> bool {
    binding_cookie_value(headers, request_is_https(headers))
        .is_some_and(|cookie| Sha256::digest(cookie) == Sha256::digest(state_nonce))
}

/// A fresh browser binding for a GitHub OAuth flow: the nonce to put in the
/// state, and the `Set-Cookie` value that hands it to the browser starting the
/// flow. For a flow started by a redirect rather than the JSON routes here (EE's
/// `/api/auth/github` and `/api/auth/github/connect`); the callback is this one.
pub fn new_oauth_binding(headers: &HeaderMap) -> (String, String) {
    let nonce = new_browser_nonce();
    let cookie = binding_cookie(&nonce, request_is_https(headers), OAUTH_STATE_TTL_SECS);
    (nonce, cookie)
}

/// The JSON `{auth_url}` answer that also sets the binding cookie.
fn auth_url_response(url: String, nonce: &str, headers: &HeaderMap) -> axum::response::Response {
    let cookie = binding_cookie(nonce, request_is_https(headers), OAUTH_STATE_TTL_SECS);
    (
        AppendHeaders([(header::SET_COOKIE, cookie)]),
        Json(serde_json::json!({"auth_url": url})),
    )
        .into_response()
}

/// Where a start link opens: it sets the binding cookie in whichever browser
/// opens it, then continues to GitHub.
const GITHUB_START_PATH: &str = "/api/auth/github/start";

/// How long a start link stays usable. It is single-use too.
const START_LINK_TTL_SECS: u64 = 300;

fn start_link_key(code: &str) -> String {
    format!(
        "oauth:github:start:{}",
        URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
    )
}

/// Records a one-time start code for `user_id`.
async fn issue_start_code(
    redis: &nasiko_redis::SharedRedis,
    user_id: &str,
) -> redis::RedisResult<String> {
    let code = new_browser_nonce();
    let mut conn = redis.connection().await?;
    let () = redis::cmd("SET")
        .arg(start_link_key(&code))
        .arg(user_id)
        .arg("EX")
        .arg(START_LINK_TTL_SECS)
        .query_async(&mut conn)
        .await?;
    Ok(code)
}

/// What opening a start code as a signed-in user did to it.
#[derive(Debug, PartialEq, Eq)]
enum StartCode {
    /// Issued to this user: consumed.
    Taken,
    /// Expired, already used, or never issued.
    Unknown,
    /// Issued to someone else: left for its own user.
    OtherUser,
}

/// Consumes a start code only when it was issued to `user_id`, in one step,
/// so a browser signed in as someone else (or a link preview) cannot spend it.
async fn take_start_code(
    redis: &nasiko_redis::SharedRedis,
    code: &str,
    user_id: &str,
) -> redis::RedisResult<StartCode> {
    const TAKE_IF_OWNED: &str = "local v = redis.call('GET', KEYS[1]) \
        if not v then return 0 end \
        if v ~= ARGV[1] then return 2 end \
        redis.call('DEL', KEYS[1]) return 1";
    let mut conn = redis.connection().await?;
    let outcome: i64 = redis::cmd("EVAL")
        .arg(TAKE_IF_OWNED)
        .arg(1)
        .arg(start_link_key(code))
        .arg(user_id)
        .query_async(&mut conn)
        .await?;
    Ok(match outcome {
        1 => StartCode::Taken,
        2 => StartCode::OtherUser,
        _ => StartCode::Unknown,
    })
}

// ── Handlers ──────────────────────────────────────────────────────────────────

/// `GET /api/github/login`
///
/// What a caller is told when this server has no GitHub OAuth app configured.
const GITHUB_NOT_CONFIGURED: &str =
    "GitHub OAuth is not configured on this server (set GITHUB_CLIENT_ID and GITHUB_CLIENT_SECRET)";

/// What a caller is told when GitHub refuses this server's OAuth app credentials.
const GITHUB_CREDENTIALS_REJECTED: &str = "GitHub rejected this server's OAuth client credentials. \
     Ask your admin to check GITHUB_CLIENT_ID / GITHUB_CLIENT_SECRET.";

/// Returns the GitHub OAuth authorization URL as JSON so the client can open
/// it in a new tab/popup for the connect flow.
async fn github_login(
    State(state): State<AppState>,
    headers: HeaderMap,
    claims: Claims,
) -> impl IntoResponse {
    let Some(svc) = state.github_svc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": GITHUB_NOT_CONFIGURED})),
        )
            .into_response();
    };

    let nonce = new_browser_nonce();
    match svc.authorization_url(&claims.sub, &nonce) {
        Ok(url) => auth_url_response(url, &nonce, &headers),
        Err(e) => {
            warn!(user = %claims.sub, %e, "failed to build GitHub authorization URL");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "failed to generate authorization URL"})),
            )
                .into_response()
        }
    }
}

/// `GET /api/github/login-link`
///
/// For a client that opens the consent page in a browser other than its own,
/// such as the CLI: a one-time link to this server that, opened in a browser
/// signed in as the caller, sets the binding cookie there and continues to
/// GitHub. `/github/login`'s cookie would land on the client, not the browser.
async fn github_login_link(State(state): State<AppState>, claims: Claims) -> impl IntoResponse {
    let Some(svc) = state.github_svc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": GITHUB_NOT_CONFIGURED})),
        )
            .into_response();
    };
    let origin = match svc.callback_origin() {
        Ok(origin) => origin,
        Err(e) => {
            warn!(%e, "GitHub callback URL unusable for a start link");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "failed to generate authorization URL"})),
            )
                .into_response();
        }
    };
    match issue_start_code(&state.redis, &claims.sub).await {
        Ok(code) => Json(serde_json::json!({
            "auth_url": format!("{origin}{GITHUB_START_PATH}?code={code}"),
            "expires_in": START_LINK_TTL_SECS,
        }))
        .into_response(),
        Err(e) => {
            warn!(user = %claims.sub, %e, "could not record a GitHub start link");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({"error": "could not start GitHub sign-in, please retry"})),
            )
                .into_response()
        }
    }
}

#[derive(Deserialize)]
struct StartQuery {
    code: String,
}

/// `GET /api/auth/github/start?code=…` (public)
///
/// Opens a start link from `/github/login-link`. The browser must be signed in
/// to Nasiko as the user the link was issued to: otherwise someone could hand
/// their link to another person, whose GitHub account would then be connected
/// to theirs. The session cookie is `SameSite=Strict`, so it rides a link
/// opened from a terminal or typed in, but not one followed from another site.
/// The session is checked before the link is spent, so opening it in the wrong
/// browser (or a link preview fetching it) leaves it usable by its own user.
async fn github_start(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(query): Query<StartQuery>,
) -> axum::response::Response {
    const WRONG_BROWSER: &str = "sign in to Nasiko in this browser as the user who ran \
         `nasiko github connect`, then open the link again";
    let Some(svc) = state.github_svc.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, GITHUB_NOT_CONFIGURED).into_response();
    };
    let Ok(claims) = crate::auth::middleware::validate_bearer(&state, &headers).await else {
        warn!("GitHub start link opened without a session — refusing, link kept");
        return (StatusCode::FORBIDDEN, WRONG_BROWSER).into_response();
    };
    let user = claims.sub;
    match take_start_code(&state.redis, &query.code, &user).await {
        Ok(StartCode::Taken) => {}
        Ok(StartCode::Unknown) => {
            return (
                StatusCode::BAD_REQUEST,
                "this link has expired or was already used; run `nasiko github connect` again",
            )
                .into_response();
        }
        Ok(StartCode::OtherUser) => {
            warn!(user = %user, "GitHub start link opened by another user's session — refusing, link kept");
            return (StatusCode::FORBIDDEN, WRONG_BROWSER).into_response();
        }
        Err(e) => {
            warn!(%e, "could not read a GitHub start link");
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "GitHub sign-in is temporarily unavailable, please retry",
            )
                .into_response();
        }
    }
    let (nonce, cookie) = new_oauth_binding(&headers);
    match svc.authorization_url(&user, &nonce) {
        Ok(url) => (
            AppendHeaders([(header::SET_COOKIE, cookie)]),
            Redirect::to(&url),
        )
            .into_response(),
        Err(e) => {
            warn!(user = %user, %e, "failed to build GitHub authorization URL");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to generate authorization URL",
            )
                .into_response()
        }
    }
}

/// `GET /api/auth/github/status`  (public — no auth required)
///
/// Reports whether GitHub OAuth is configured at all, so the login page can
/// hide a sign-in button whose route would only answer `503`. Without this the
/// button renders on every deployment, including the ones that never set
/// `GITHUB_CLIENT_ID` — it looks like an enabled login method to anyone
/// auditing the page, and fails on click. Mirrors `/api/auth/oidc/status`.
async fn github_login_configured(State(state): State<AppState>) -> impl IntoResponse {
    Json(serde_json::json!({ "configured": state.github_svc.is_some() }))
}

/// `GET /api/v1/auth/github/login-user`  (public — no auth required)
///
/// Returns the GitHub OAuth authorization URL as JSON so the client can open
/// it in a new tab for SSO login. Uses `flow="login"` in the state so the
/// callback handler knows to find/create a user rather than linking an
/// existing one.
async fn github_login_user(State(state): State<AppState>, headers: HeaderMap) -> impl IntoResponse {
    let Some(svc) = state.github_svc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"error": GITHUB_NOT_CONFIGURED})),
        )
            .into_response();
    };

    let nonce = new_browser_nonce();
    match svc.login_authorization_url(&nonce) {
        Ok(url) => auth_url_response(url, &nonce, &headers),
        Err(e) => {
            warn!(%e, "failed to build GitHub login authorization URL");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(serde_json::json!({"error": "failed to generate authorization URL"})),
            )
                .into_response()
        }
    }
}

/// `GET /api/v1/auth/github/token`
///
/// Polls whether the current user's GitHub OAuth flow has completed.
/// Returns `{connected: bool, valid: bool, login?: string}`.
/// The raw access token is never returned — callers check `connected` + `valid`
/// to determine whether GitHub features are available.
async fn github_token(State(state): State<AppState>, claims: Claims) -> impl IntoResponse {
    let user_id: Uuid = match claims.sub.parse() {
        Ok(id) => id,
        Err(_) => return (StatusCode::UNAUTHORIZED, "invalid user identity").into_response(),
    };

    let Some(svc) = state.github_svc.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({"success": false, "message": GITHUB_NOT_CONFIGURED, "status": "disconnected"})),
        ).into_response();
    };

    let Some(token) = load_github_token(&state.db, user_id).await else {
        return (
            StatusCode::ACCEPTED,
            Json(serde_json::json!({"success": false, "message": "GitHub not connected", "status": "disconnected"})),
        ).into_response();
    };

    // Fetch the GitHub login name from the stored identity row.
    let login: Option<String> = sqlx::query_scalar(
        "SELECT provider_username FROM user_identities WHERE user_id = $1 AND provider = 'github'",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();

    let valid = svc.verify_token(&token).await.unwrap_or(false);
    let (success, status, message) = if valid {
        (true, "connected", "GitHub token is valid")
    } else {
        (false, "invalid", "GitHub token is invalid or expired")
    };
    Json(serde_json::json!({
        "success": success,
        "message": message,
        "status": status,
        "username": login,
    }))
    .into_response()
}

/// `GET /api/github/callback`  (public — registered in `public_router`)
///
/// GitHub redirects the browser here after the user grants access.
/// Verifies the HMAC-signed state (extracts `user_id` without needing
/// the auth header), exchanges the code, encrypts the token, and upserts
/// it into `user_identities`.  On success, answers a page that closes the
/// consent window (`connected_page`).
#[derive(Deserialize)]
struct CallbackQuery {
    code: String,
    state: String,
}

async fn github_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(params): Query<CallbackQuery>,
) -> impl IntoResponse {
    // The binding cookie is single-use like the state: cleared on every outcome.
    let clear = binding_cookie("", request_is_https(&headers), 0);
    let mut response = complete_github_callback(state, &headers, params).await;
    if let Ok(value) = header::HeaderValue::from_str(&clear) {
        response.headers_mut().append(header::SET_COOKIE, value);
    }
    response
}

async fn complete_github_callback(
    state: AppState,
    headers: &HeaderMap,
    params: CallbackQuery,
) -> axum::response::Response {
    let Some(svc) = state.github_svc.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, GITHUB_NOT_CONFIGURED).into_response();
    };

    // Verify the HMAC-signed state — gives us the user_id without auth headers.
    let oauth_claims = match svc.verify_state(&params.state) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(%e, "invalid oauth state");
            return (StatusCode::BAD_REQUEST, "invalid oauth state").into_response();
        }
    };

    let user_id: Uuid = match oauth_claims.user_id.parse() {
        Ok(id) => id,
        Err(_) => return (StatusCode::BAD_REQUEST, "invalid user_id in state").into_response(),
    };

    // Checked before the state is consumed, so a link opened in the wrong
    // browser cannot burn the owner's still-pending attempt.
    if !browser_matches_state(headers, &oauth_claims.nonce) {
        warn!(user_id = %user_id, "GitHub OAuth callback: state not started in this browser — rejecting");
        return (
            StatusCode::BAD_REQUEST,
            "this GitHub sign-in was started in a different browser; start it again from Nasiko",
        )
            .into_response();
    }

    // Single-use enforcement: a validly signed, non-expired `state` must still
    // only be usable ONCE. Without this, a captured `state` (e.g. via referrer
    // leakage or a logged URL) could be replayed to re-trigger the callback
    // flow for up to 10 minutes. Fail OPEN on a Redis error (log + continue) —
    // this is defense-in-depth on top of the HMAC + expiry checks already
    // performed by `verify_state`, not the only line of defense.
    match consume_oauth_state(&state.redis, &params.state).await {
        Ok(true) => {}
        Ok(false) => {
            warn!(user_id = %user_id, "GitHub OAuth callback: state replay detected — rejecting");
            return (StatusCode::BAD_REQUEST, "oauth state already used").into_response();
        }
        Err(e) => {
            // Fail CLOSED in multi-tenant mode (docs/MULTITENANT.md §4.3): a
            // captured valid `state` must not become replayable just because
            // Redis is unavailable. Single-tenant keeps the fail-open behavior
            // (availability over strict replay protection — the HMAC signature +
            // expiry still hold), so its login is unaffected by a Redis blip.
            if state.config.multi_tenant_mode {
                warn!(%e, user_id = %user_id, "GitHub OAuth state single-use check failed (redis error) — rejecting (multi-tenant fail-closed)");
                return (
                    StatusCode::SERVICE_UNAVAILABLE,
                    "login temporarily unavailable, please retry",
                )
                    .into_response();
            }
            warn!(%e, user_id = %user_id, "oauth state single-use check failed (redis error) — proceeding without replay protection");
        }
    }

    // Exchange the authorization code for an access token + user profile.
    let (token, github_user) = match svc.exchange_code(&params.code).await {
        Ok(t) => t,
        Err(nasiko_github::Error::ClientCredentialsRejected) => {
            warn!("GitHub code exchange: GitHub rejected this server's OAuth client credentials");
            return (StatusCode::BAD_GATEWAY, GITHUB_CREDENTIALS_REJECTED).into_response();
        }
        Err(e) => {
            warn!(%e, "GitHub code exchange failed");
            return (StatusCode::BAD_GATEWAY, "GitHub OAuth failed").into_response();
        }
    };

    // Dispatch on flow: "login" = SSO sign-in, anything else = connect existing account.
    let flow = oauth_claims.flow.as_deref().unwrap_or("connect");
    if flow == "login" {
        return github_callback_login(state, token, github_user, headers).await;
    }

    // ── connect flow ─────────────────────────────────────────────────────────
    //
    // Encrypt before storing — provider_metadata is not encrypted at rest
    // by default, so we apply per-user AES-256-GCM here.
    let encrypted = SecretsCrypto::for_user(user_id).encrypt(&token.access_token);
    let meta = serde_json::json!({
        "access_token": encrypted,
        "login": github_user.login,
        "avatar_url": github_user.avatar_url,
    });

    // Upsert: ON CONFLICT on (provider, provider_id) so reconnecting the same
    // GitHub account refreshes the stored token — but ONLY when the existing
    // row already belongs to this same `user_id`. Without the `WHERE` guard,
    // a SECOND user linking a GitHub account already linked to a FIRST user
    // would silently overwrite provider_metadata (and thus the encrypted
    // access token) on the FIRST user's row while leaving `user_id` untouched
    // — leaving a row whose token is encrypted under user B's per-user key
    // (see `SecretsCrypto::for_user`) but keyed to user A's `user_id`, and
    // silently reassigning a GitHub identity to a different Nasiko account
    // with no audit trail. We reject that silently (rows_affected() == 0)
    // rather than reassigning, since reassignment is a bigger decision than a
    // token-refresh upsert should make implicitly.
    match sqlx::query(
        r#"INSERT INTO user_identities
               (user_id, provider, provider_id, provider_username, provider_metadata)
           VALUES ($1, 'github', $2, $3, $4)
           ON CONFLICT (provider, provider_id) DO UPDATE
               SET provider_metadata = EXCLUDED.provider_metadata,
                   provider_username  = EXCLUDED.provider_username
               WHERE user_identities.user_id = EXCLUDED.user_id"#,
    )
    .bind(user_id)
    .bind(github_user.id.to_string())
    .bind(&github_user.login)
    .bind(&meta)
    .execute(&state.db)
    .await
    {
        Ok(r) if r.rows_affected() > 0 => connected_page(),
        Ok(_) => {
            warn!(
                user_id = %user_id,
                github_login = %github_user.login,
                "GitHub account already linked to a different Nasiko user — refusing to reassign"
            );
            (
                StatusCode::CONFLICT,
                "this GitHub account is already linked to a different Nasiko account",
            )
                .into_response()
        }
        Err(e) => {
            warn!(%e, user_id = %user_id, "failed to persist GitHub token");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to save GitHub credentials",
            )
                .into_response()
        }
    }
}

/// Login flow callback: find or create the Nasiko user from the GitHub identity,
/// issue a JWT, and redirect with the token in query params.
async fn github_callback_login(
    state: AppState,
    token: nasiko_github::AccessToken,
    github_user: nasiko_github::GitHubUser,
    headers: &HeaderMap,
) -> axum::response::Response {
    let provider_id = github_user.id.to_string();

    // Fetch the account's primary verified email so a GitHub login links to the
    // same CP user as a Google login with that address (see
    // AuthService::upsert_oauth_user). Best-effort: a failure here degrades to no
    // linking rather than failing the login, and the unverified `/user` profile
    // email is deliberately never used as a fallback.
    let verified_email = match state.github_svc.as_ref() {
        Some(svc) => svc
            .primary_verified_email(&token.access_token)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(%e, github_login = %github_user.login, "GitHub SSO login: could not fetch verified email; proceeding without cross-provider linking");
                None
            }),
        None => None,
    };

    // Corporate-only admission (multi-tenant mode), BEFORE any user is created,
    // so a rejected personal login provisions nothing. GitHub has no
    // hosted-domain claim, so the decision rests on the verified email's domain.
    // Inert outside multi-tenant mode (single-tenant behavior is unchanged).
    if crate::admission::check(
        state.config.multi_tenant_mode,
        state.config.allow_personal_emails,
        verified_email.as_deref(),
        None,
    ) == crate::admission::Admission::RejectPersonal
    {
        tracing::info!(
            github_login = %github_user.login,
            "GitHub SSO login rejected: personal email not allowed in corporate-only mode"
        );
        return login_error_redirect(&state, "personal_email_not_allowed");
    }

    let result = match state
        .auth
        .upsert_oauth_user(
            "github",
            &provider_id,
            &github_user.login,
            verified_email.as_deref(),
        )
        .await
    {
        Ok(r) => r,
        // A capacity gate declined to provision a new user. `reason` is a
        // caller-facing code, not raw internal detail, so it's safe to carry
        // straight into the redirect the same way OIDC's own preflight does
        // for the identical condition.
        Err(nasiko_auth::AuthError::Forbidden(reason)) => {
            tracing::info!(
                github_login = %github_user.login,
                reason,
                "GitHub SSO login refused by a capacity gate"
            );
            return login_error_redirect(&state, &reason);
        }
        // Deactivated or deprovisioned: an expected rejection, so 403 and a
        // message the person can act on — not the 500 that every other failure
        // here gets. The password login does not do this: it answers a deactivated
        // account like any other refusal, so a name cannot be probed.
        Err(nasiko_auth::AuthError::Disabled) => {
            tracing::warn!(github_login = %github_user.login, "GitHub SSO login rejected: account deactivated");
            return (StatusCode::FORBIDDEN, "account deactivated").into_response();
        }
        // Members-only workspace: only pre-existing users may sign in.
        Err(nasiko_auth::AuthError::NotInvited) => {
            tracing::info!(github_login = %github_user.login, "GitHub SSO login rejected: account not invited");
            return login_error_redirect(&state, "not_invited");
        }
        Err(e) => {
            tracing::error!(%e, github_login = %github_user.login, "GitHub SSO login: upsert_oauth_user failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to complete GitHub login",
            )
                .into_response();
        }
    };

    // Store the access token so the user appears as GitHub-connected for repo imports.
    let user_id: Uuid = match result.user_id.parse() {
        Ok(id) => id,
        Err(_) => {
            tracing::error!(user_id = %result.user_id, "GitHub SSO login: invalid user_id UUID");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to complete GitHub login",
            )
                .into_response();
        }
    };
    let encrypted = SecretsCrypto::for_user(user_id).encrypt(&token.access_token);
    let meta = serde_json::json!({
        "access_token": encrypted,
        "login": github_user.login,
        "avatar_url": github_user.avatar_url,
    });
    if let Err(e) = sqlx::query(
        "UPDATE user_identities SET provider_metadata = $1 \
         WHERE user_id = $2 AND provider = 'github'",
    )
    .bind(&meta)
    .bind(user_id)
    .execute(&state.db)
    .await
    {
        tracing::warn!(%e, %user_id, "GitHub SSO login: failed to store access token");
    }

    // Multi-tenant: the dashboard authenticates to this control plane by its
    // host-only session cookie — `app.nasiko.com` and `<sub>.app.nasiko.com` are
    // same-site, so the `SameSite=Strict` host-only cookie rides the dashboard's
    // credentialed cross-origin fetch — NOT a URL token. Set the cookie on this
    // CP-origin response (the browser is on `<sub>` here, having been 302'd by
    // the fleet relay) and redirect to the BFF clean. Single-tenant keeps the
    // `?token=` handoff below, which the embedded SPA captures from the URL.
    if state.config.multi_tenant_mode {
        let target = if state.config.app_base_url.is_empty() {
            "/".to_string()
        } else {
            format!("{}/", state.config.app_base_url.trim_end_matches('/'))
        };
        let cookie = crate::auth::login::set_token_cookie(
            &result.token,
            crate::auth::login::request_is_https(headers),
        );
        return (
            AppendHeaders([(header::SET_COOKIE, cookie)]),
            Redirect::temporary(&target),
        )
            .into_response();
    }

    // Set the session cookie so the browser is authenticated on arrival —
    // previously the token was only passed as a query param, but no frontend
    // code consumed it, so the user landed on `/` without a session.
    let cookie = crate::auth::login::set_token_cookie(
        &result.token,
        crate::auth::login::request_is_https(headers),
    );

    // Redirect to the app root (APP_BASE_URL override for split-origin dev).
    let redirect_target = if state.config.app_base_url.is_empty() {
        "/".to_string()
    } else {
        format!("{}/", state.config.app_base_url.trim_end_matches('/'))
    };

    (
        AppendHeaders([(header::SET_COOKIE, cookie)]),
        Redirect::temporary(&redirect_target),
    )
        .into_response()
}

/// Redirect back to the app with an `error` query code, for a login rejected
/// before any session is issued (e.g. the corporate-only admission gate).
/// Mirrors the success redirect's `APP_BASE_URL` handling.
fn login_error_redirect(state: &AppState, code: &str) -> axum::response::Response {
    let base = if state.config.app_base_url.is_empty() {
        "http://placeholder".to_string()
    } else {
        state.config.app_base_url.trim_end_matches('/').to_string()
    };
    let mut url = reqwest::Url::parse(&format!("{base}/")).expect("valid base URL");
    url.query_pairs_mut().append_pair("error", code);
    let target = if state.config.app_base_url.is_empty() {
        format!("/?{}", url.query().unwrap_or_default())
    } else {
        url.to_string()
    };
    Redirect::temporary(&target).into_response()
}

async fn github_status(State(state): State<AppState>, claims: Claims) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    let Some(svc) = state.github_svc.as_ref() else {
        return (
            StatusCode::OK,
            Json(serde_json::json!({"connected": false, "configured": false})),
        )
            .into_response();
    };

    let Some(token) = load_github_token(&state.db, user_id).await else {
        return (
            StatusCode::OK,
            Json(serde_json::json!({"connected": false, "valid": false})),
        )
            .into_response();
    };

    let login: Option<String> = sqlx::query_scalar(
        "SELECT provider_username FROM user_identities WHERE user_id = $1 AND provider = 'github'",
    )
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .ok()
    .flatten();

    let valid = svc.verify_token(&token).await.unwrap_or(false);
    (
        StatusCode::OK,
        Json(serde_json::json!({"connected": true, "valid": valid, "login": login})),
    )
        .into_response()
}

async fn github_repos(State(state): State<AppState>, claims: Claims) -> impl IntoResponse {
    let Some(svc) = state.github_svc.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, GITHUB_NOT_CONFIGURED).into_response();
    };

    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    let Some(token) = load_github_token(&state.db, user_id).await else {
        return (
            StatusCode::FORBIDDEN,
            "GitHub not connected — visit /agents.html?view=import to connect",
        )
            .into_response();
    };

    match svc.list_repos(&token).await {
        Ok(repos) => {
            let total = repos.len();
            (
                StatusCode::OK,
                Json(serde_json::json!({"repositories": repos, "total": total})),
            )
                .into_response()
        }
        Err(e) => {
            warn!(%e, "failed to list GitHub repositories");
            (
                StatusCode::BAD_GATEWAY,
                "failed to list GitHub repositories",
            )
                .into_response()
        }
    }
}

async fn github_logout(State(state): State<AppState>, claims: Claims) -> impl IntoResponse {
    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    match sqlx::query("DELETE FROM user_identities WHERE user_id = $1 AND provider = 'github'")
        .bind(user_id)
        .execute(&state.db)
        .await
    {
        Ok(_) => (
            StatusCode::OK,
            Json(serde_json::json!({"message": "GitHub credentials cleared"})),
        )
            .into_response(),
        Err(e) => {
            warn!(%e, user_id = %user_id, "failed to delete GitHub token from DB");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "failed to clear GitHub credentials",
            )
                .into_response()
        }
    }
}

/// `POST /api/github/clone`
///
/// Shallow-clones a GitHub repo using the user's stored OAuth token,
/// uploads the resulting `tar.gz` archive to S3 for future reference,
/// extracts it, reads `AgentCard.json`, and runs the full build+deploy
/// pipeline — the same pipeline as `POST /import/github` but using an
/// actual `git clone` instead of the GitHub API tarball endpoint.
#[derive(Deserialize)]
struct CloneBody {
    /// `"owner/repo"` identifier, e.g. `"acme/my-agent"`.
    repository_full_name: String,
    /// Branch to clone; defaults to `"main"`.
    branch: Option<String>,
    /// Override agent name; defaults to the repo name portion of `repository_full_name`.
    agent_name: Option<String>,
    /// User-chosen version overriding whatever the cloned source declares
    /// (e.g. the UI's auto-suggested patch bump after a conflict).
    #[serde(default)]
    version_override: Option<String>,
    /// `auto` (the platform parks the agent when idle) or `resident` (always running).
    /// Omitted keeps an existing agent's stored policy; a new agent gets `auto`.
    #[serde(default)]
    parking_policy: Option<String>,
}

#[derive(Serialize)]
struct CloneResult {
    success: bool,
    message: String,
    agent_name: Option<String>,
    upload_id: Option<String>,
}

async fn github_clone(
    State(state): State<AppState>,
    claims: Claims,
    Json(body): Json<CloneBody>,
) -> impl IntoResponse {
    // GitHub service must be configured (needed by the build worker later).
    if state.github_svc.is_none() {
        return (StatusCode::SERVICE_UNAVAILABLE, GITHUB_NOT_CONFIGURED).into_response();
    };

    let user_id = match claims.user_uuid() {
        Ok(id) => id,
        Err(e) => return e.into_response(),
    };

    // Verify the user has GitHub connected before queuing — avoids queuing a job
    // that would immediately fail in the worker.
    if load_github_token(&state.db, user_id).await.is_none() {
        return (
            StatusCode::FORBIDDEN,
            "GitHub not connected — visit /agents.html?view=import to connect",
        )
            .into_response();
    }

    let branch = body.branch.as_deref().unwrap_or("main");

    // Validate request format (no network/filesystem access).
    if let Err(e) =
        nasiko_github::GitHubService::validate_clone_request(&body.repository_full_name, branch)
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid request: {e}"),
        )
            .into_response();
    }

    if let Some(ref ver) = body.version_override
        && crate::agents::versions::parse_plain_version(ver).is_none()
    {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            format!("invalid version_override {ver}: must be in x.y.z format, e.g. 1.2.3"),
        )
            .into_response();
    }
    let parking_policy = match ParkingPolicy::from_request_field(body.parking_policy.as_deref()) {
        Ok(policy) => policy,
        Err(e) => return (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
    };

    // Determine agent name: explicit override → repo name.
    let agent_name = body.agent_name.clone().unwrap_or_else(|| {
        body.repository_full_name
            .split('/')
            .next_back()
            .unwrap_or(&body.repository_full_name)
            .to_string()
    });

    if let Err(e) = crate::build::routes::validate_version_tag(&agent_name) {
        return (StatusCode::BAD_REQUEST, format!("invalid agent name: {e}")).into_response();
    }

    let version_tag = "latest".to_string();
    let image_tag = crate::agents::build_image_tag(
        &state.config.agent_image_registry,
        user_id,
        &agent_name,
        &version_tag,
    );

    // Validate image namespace
    if let Err((code, msg)) = crate::agents::validate_image_ref(
        &state.db,
        &state.config.agent_image_registry,
        &state.config.agent_image_registry_aliases,
        &image_tag,
        user_id,
        false,
    )
    .await
    {
        return (code, msg).into_response();
    }

    // ── DB transaction: upsert agent + build record + job ────────────────────
    let mut tx = match state.db.begin().await {
        Ok(t) => t,
        Err(e) => {
            tracing::error!(%e, agent_name = %agent_name, "github_clone: begin transaction failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    // Snapshot whatever this agent was before the UPSERT below optimistically
    // overwrites it with the "latest" placeholder — if the version this
    // clone resolves to collides with history, `execute_github_clone_and_deploy`
    // restores this snapshot instead of leaving the row pointing at the
    // placeholder (or permanently stuck in "deploying").
    let prior: Option<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT version, image, status FROM agents \
         WHERE name = $1 AND owner_id = $2 AND deleted_at IS NULL",
    )
    .bind(&agent_name)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await
    .ok()
    .flatten();
    let (prior_version, prior_image, prior_status) = match prior {
        Some((v, i, s)) => (Some(v), i, Some(s)),
        None => (None, None, None),
    };

    if let Err(refusal) = state
        .agent_admission
        .admit(&mut tx, user_id, &agent_name)
        .await
    {
        return refusal.into_response();
    }

    let agent_id = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agents (name, owner_id, version, image, status) \
         VALUES ($1, $2, $3, $4, 'deploying') \
         ON CONFLICT (owner_id, name) WHERE deleted_at IS NULL \
         DO UPDATE SET version = EXCLUDED.version, image = EXCLUDED.image, \
                       status = 'deploying', updated_at = now() \
         WHERE agents.workload_kind <> 'harness' \
         RETURNING id",
    )
    .bind(&agent_name)
    .bind(user_id)
    .bind(&version_tag)
    .bind(&image_tag)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(id)) => id,
        // The name is the caller's harness agent, which only the platform deploys.
        Ok(None) => {
            return (StatusCode::CONFLICT, crate::agents::HARNESS_AGENT_MANAGED).into_response();
        }
        Err(e) => {
            tracing::error!(%e, agent_name = %agent_name, "github_clone: register agent db error");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };
    // Stored before the build is queued: the worker's deploy reads it from the row.
    if let Some(policy) = parking_policy
        && let Err(e) = save_parking_policy(&mut *tx, agent_id, policy).await
    {
        tracing::error!(%e, %agent_id, "github_clone: save parking policy db error");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    let build_id = match sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agent_builds (agent_id, version_tag, image_reference) \
         VALUES ($1, $2, $3) RETURNING id",
    )
    .bind(agent_id)
    .bind(&version_tag)
    .bind(&image_tag)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(id) => id,
        Err(e) => {
            tracing::error!(%e, %agent_id, "github_clone: create build record db error");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    let upload_id = build_id.to_string();
    let payload = BuildJobPayload::GithubClone {
        build_id,
        agent_id,
        owner_id: user_id,
        upload_id: upload_id.clone(),
        name: agent_name.clone(),
        repo_full_name: body.repository_full_name.clone(),
        branch: branch.to_string(),
        image_tag,
        ports: vec![crate::agents::DEFAULT_AGENT_PORT],
        env: HashMap::new(),
        version_override: body.version_override.clone(),
        prior_version,
        prior_image,
        prior_status,
    };

    let payload_value = match serde_json::to_value(&payload) {
        Ok(v) => v,
        Err(e) => {
            tracing::error!(%e, %agent_id, "github_clone: serialize build payload failed");
            return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
        }
    };

    if let Err(e) =
        sqlx::query("INSERT INTO build_jobs (agent_id, owner_id, payload) VALUES ($1, $2, $3)")
            .bind(agent_id)
            .bind(user_id)
            .bind(&payload_value)
            .execute(&mut *tx)
            .await
    {
        tracing::error!(%e, %agent_id, "github_clone: queue build_jobs db error");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    if let Err(e) = tx.commit().await {
        tracing::error!(%e, %agent_id, "github_clone: commit transaction failed");
        return (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response();
    }

    // Notify build worker and seed upload_status with the real agent_id immediately.
    state.wake_build_worker().await;
    set_upload_status(
        &state.db,
        &upload_id,
        &agent_name,
        user_id,
        "initiated",
        Some(agent_id),
        None,
    )
    .await;

    // Tag this upload as a GitHub clone so the UI can show the source type.
    let _ = sqlx::query(
        "UPDATE upload_status SET metadata = jsonb_set(metadata, '{upload_type}', '\"github\"') WHERE upload_id = $1",
    )
    .bind(&upload_id)
    .execute(&state.db)
    .await;

    tracing::info!(%build_id, %agent_id, agent_name = %agent_name, "github clone-and-deploy queued");

    (
        StatusCode::ACCEPTED,
        Json(CloneResult {
            success: true,
            message: format!("Agent '{}' clone queued", agent_name),
            agent_name: Some(agent_name),
            upload_id: Some(upload_id),
        }),
    )
        .into_response()
}

/// Closes the window the connect flow opened. The page that started it (Deploy's GitHub tab,
/// Evals) stays where it was and polls `/api/github/user` until the connection shows up.
const CONNECTED_SCRIPT: &str = "window.close();";

/// What the browser sees once GitHub is connected: the consent ran in a popup or a new tab,
/// so close it, or, where the browser refuses to (a tab it did not open by script), say so.
fn connected_page() -> axum::response::Response {
    let hash = base64::engine::general_purpose::STANDARD.encode(Sha256::digest(CONNECTED_SCRIPT));
    let csp = format!("default-src 'none'; script-src 'sha256-{hash}'; style-src 'unsafe-inline'");
    let body = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>GitHub connected</title></head>\
         <body style=\"font-family:system-ui,sans-serif;margin:3rem;text-align:center\">\
         <p>GitHub is connected. You can close this tab and go back to Nasiko.</p>\
         <p><a href=\"/\">Open Nasiko</a></p>\
         <script>{CONNECTED_SCRIPT}</script></body></html>"
    );
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8".to_string()),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::CACHE_CONTROL, "no-store".to_string()),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(cookie: Option<&str>, https: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        if let Some(c) = cookie {
            h.insert(header::COOKIE, c.parse().unwrap());
        }
        if https {
            h.insert("x-forwarded-proto", "https".parse().unwrap());
        }
        h
    }

    #[test]
    fn the_callback_accepts_only_the_browser_that_started_the_flow() {
        // The browser that asked for the link carries the nonce the state names.
        let own = headers(Some("other=1; github_oauth=nonce-a"), false);
        assert!(browser_matches_state(&own, "nonce-a"));
        // Someone else's browser has no cookie, or the cookie of its own attempt.
        assert!(!browser_matches_state(&headers(None, false), "nonce-a"));
        assert!(!browser_matches_state(
            &headers(Some("github_oauth=nonce-b"), false),
            "nonce-a"
        ));
        assert!(!browser_matches_state(
            &headers(Some("github_oauth="), false),
            ""
        ));
    }

    #[test]
    fn over_https_only_the_host_prefixed_cookie_counts() {
        let secure = headers(Some("__Host-github_oauth=nonce-a"), true);
        assert!(browser_matches_state(&secure, "nonce-a"));
        // A plain-named cookie a sibling host could plant is ignored over https.
        let planted = headers(Some("github_oauth=nonce-a"), true);
        assert!(!browser_matches_state(&planted, "nonce-a"));
    }

    #[test]
    fn the_binding_cookie_is_host_only_http_only_and_lax() {
        let (nonce, cookie) = new_oauth_binding(&headers(None, true));
        assert_eq!(nonce.len(), 43);
        assert!(
            cookie.starts_with(&format!("__Host-github_oauth={nonce};")),
            "{cookie}"
        );
        for attr in [
            "HttpOnly",
            "Secure",
            "Path=/",
            "SameSite=Lax",
            "Max-Age=600",
        ] {
            assert!(cookie.contains(attr), "{cookie} lacks {attr}");
        }
        assert!(!cookie.contains("Domain"), "{cookie}");
        let (_, plain) = new_oauth_binding(&headers(None, false));
        assert!(
            plain.starts_with("github_oauth=") && !plain.contains("Secure"),
            "{plain}"
        );
    }

    #[tokio::test]
    async fn connected_page_closes_itself_under_its_own_policy() {
        let response = connected_page();
        assert_eq!(response.status(), StatusCode::OK);
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_string();
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body = String::from_utf8(body.to_vec()).unwrap();
        assert!(body.contains(&format!("<script>{CONNECTED_SCRIPT}</script>")));
        // The hash the policy allows is the hash of the script the page runs.
        let hash =
            base64::engine::general_purpose::STANDARD.encode(Sha256::digest(CONNECTED_SCRIPT));
        assert!(csp.contains(&format!("'sha256-{hash}'")), "{csp}");
        assert!(!body.contains("agents.html"));
    }

    /// Requires a live Redis (see module-level test infra requirements in
    /// oss/server/tests/*). Verifies the OAuth `state` single-use marker
    /// (SEC fix #5): a fresh state may be consumed exactly once, and a second
    /// consumption attempt of the SAME state must be rejected as a replay.
    #[tokio::test]
    async fn oauth_state_is_single_use() {
        let redis_url =
            std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379".into());
        let client =
            nasiko_redis::SharedRedis::new(redis::Client::open(redis_url).expect("redis client"));
        let state_value = format!("test-replay-{}", Uuid::new_v4());

        let first = consume_oauth_state(&client, &state_value)
            .await
            .expect("redis reachable");
        assert!(first, "first use of a fresh state must succeed");

        let second = consume_oauth_state(&client, &state_value)
            .await
            .expect("redis reachable");
        assert!(!second, "replaying the same state must be rejected");

        // A different state value must be independent (not accidentally
        // sharing a key with the first).
        let other_state_value = format!("test-replay-{}", Uuid::new_v4());
        let third = consume_oauth_state(&client, &other_state_value)
            .await
            .expect("redis reachable");
        assert!(
            third,
            "a distinct state value must not be affected by another's use"
        );
    }
}
