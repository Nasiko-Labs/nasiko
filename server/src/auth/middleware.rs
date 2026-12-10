use axum::{
    Json,
    extract::{FromRequestParts, Request, State},
    http::{StatusCode, header, request::Parts},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;

use super::Claims;
use crate::state::AppState;

/// A 401 rejection that returns the standard JSON envelope instead of plain text.
pub struct AuthRejection(pub StatusCode, pub &'static str);

impl IntoResponse for AuthRejection {
    fn into_response(self) -> Response {
        let code = self.0.as_u16();
        (
            self.0,
            Json(json!({
                "data": serde_json::Value::Null,
                "status_code": code,
                "message": self.1,
            })),
        )
            .into_response()
    }
}

/// Auth middleware — validates the JWT from Authorization: Bearer or access_token cookie.
///
/// No gateway required: the server validates tokens directly via AuthService.
/// Revocation is enforced via an O(1) indexed lookup on auth_tokens.token_hash.
pub async fn require_auth(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    // A delegated token (ui/docs/adr/0001a) takes its own path: it is only
    // ever a Bearer header, it is verified against THIS control plane's
    // audience, it goes through the same revocation and caller-exists checks,
    // and then it must pass the method/route gate before any handler runs.
    // Session tokens are untouched by this branch.
    let bearer = bearer_token(req.headers());
    if let Some(token) = bearer.as_deref()
        && nasiko_auth::jwt::peek_token_type(token).as_deref() == Some("delegated")
    {
        let delegated = match state
            .auth
            .validate_delegated_token(token, &state.config.delegation_audience)
            .await
        {
            Ok(d) => d,
            Err(nasiko_auth::AuthError::Expired) => {
                return AuthRejection(StatusCode::UNAUTHORIZED, "delegated token expired")
                    .into_response();
            }
            Err(nasiko_auth::AuthError::Revoked) => {
                return AuthRejection(StatusCode::UNAUTHORIZED, "delegated token revoked")
                    .into_response();
            }
            Err(_) => {
                return AuthRejection(StatusCode::UNAUTHORIZED, "invalid delegated token")
                    .into_response();
            }
        };
        if !super::delegate::request_allowed(req.method(), req.uri().path(), &delegated.scopes) {
            tracing::warn!(
                user = %delegated.identity.user_id,
                jti = %delegated.jti,
                method = %req.method(),
                path = %req.uri().path(),
                scopes = ?delegated.scopes,
                "delegated token refused by the route gate"
            );
            return AuthRejection(
                StatusCode::FORBIDDEN,
                "delegated token not allowed for this request",
            )
            .into_response();
        }
        crate::error_reporting::identify(&delegated.identity.user_id.to_string());
        req.extensions_mut()
            .insert(Claims::from(delegated.identity.clone()));
        req.extensions_mut().insert(super::delegate::Delegation {
            scopes: delegated.scopes,
            jti: delegated.jti,
            parent_jti: delegated.parent_jti,
        });
        return next.run(req).await;
    }

    if is_cross_origin_cookie_write(&state, req.method(), req.headers()) {
        return cross_origin_refused();
    }
    let claims = match validate_bearer(&state, req.headers()).await {
        Ok(c) => c,
        Err((status, message)) => return AuthRejection(status, message).into_response(),
    };
    // The session's jti, for `delegate` to record as the token's parent.
    if let Some(jti) = extract_token(req.headers()).and_then(|t| nasiko_auth::jwt::extract_jti(&t))
    {
        req.extensions_mut()
            .insert(super::delegate::SessionJti(jti));
    }
    // When this session's person signed in, for a handler that needs a recent sign-in
    // (`router::devices`): the token is the one `validate_bearer` just verified.
    if let Some(signed_in_at) =
        extract_token(req.headers()).and_then(|t| nasiko_auth::jwt::extract_sign_in_time(&t))
    {
        req.extensions_mut().insert(SessionSignedInAt(signed_in_at));
    }
    crate::error_reporting::identify(&claims.sub);
    req.extensions_mut().insert(claims);
    next.run(req).await
}

/// When the caller signed in (seconds since the epoch): the session token's
/// `auth_time` where it has one (a session entered from a dashboard), else its
/// `iat`. Absent for a delegated token and for a
/// token without the claim, which a recency check reads as "not recent".
#[derive(Debug, Clone, Copy)]
pub struct SessionSignedInAt(pub u64);

/// True for a state-changing request that is authenticated only by the
/// session cookie and that another origin started (NAS-1239).
///
/// Every workspace runs at `<sub>.<platform domain>`, so all workspaces are
/// the same *site*, and `SameSite=Strict` still sends one workspace's cookie on
/// a request a page on another workspace started. A form POST, or a `fetch`
/// with no JSON body, skips CORS preflight, so without this check a page on
/// any workspace could write to every other workspace the user is signed in
/// to. Origins in `CORS_ALLOWED_ORIGINS` are trusted: a front end on another
/// origin (the multi-tenant dashboard) that this server already lets read its
/// responses. A request with an `Authorization: Bearer` header is never
/// refused: the browser does not attach that on its own.
///
/// `pub` for the same reason as [`validate_bearer`]: a mount that
/// authenticates a session itself instead of going through [`require_auth`]
/// must apply this too.
pub fn is_cross_origin_cookie_write(
    state: &AppState,
    method: &axum::http::Method,
    headers: &axum::http::HeaderMap,
) -> bool {
    bearer_token(headers).is_none()
        && extract_token(headers).is_some()
        && nasiko_auth::csrf::is_cross_origin_write(
            method,
            headers,
            &state.config.cors_allowed_origins,
        )
}

/// The response for a request [`is_cross_origin_cookie_write`] refuses.
pub fn cross_origin_refused() -> Response {
    AuthRejection(StatusCode::FORBIDDEN, "cross-origin request refused").into_response()
}

/// Only the `Authorization: Bearer` form — delegated tokens are never cookies.
pub(crate) fn bearer_token(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_owned)
}

/// A frontend served under a path prefix, with its own login behavior.
///
/// The page gate ([`require_page_auth`]) redirects unauthenticated page
/// navigations to the login page of the mount that owns the requested path,
/// so each frontend keeps its own sign-in flow. Mounts are wired once at the
/// composition root (`AppState.ui_mounts`); both editions currently serve
/// only [`UiMount::ROOT`], and the slice exists so an additional frontend can
/// be mounted under its own prefix without touching the gate.
#[derive(Clone, Copy, Debug)]
pub struct UiMount {
    /// Path prefix owning the mount, with a trailing slash (`"/"`, `"/app/"`).
    /// The bare prefix without the slash (`/app`) belongs to the mount too.
    pub prefix: &'static str,
    /// The mount's login page — its one ungated page and the redirect target.
    ///
    /// `None` means the mount's pages are never gated server-side. Use this
    /// for a SPA that enforces auth client-side: its HTML shell is a static
    /// bootloader with no user data, and its SSO flows land on it with the
    /// session token in the URL (`?token=` / `#token=`), a handoff a
    /// server-side redirect would destroy.
    pub login_path: Option<&'static str>,
}

impl UiMount {
    /// The new SPA document contains no principal or protected data. Browser session bootstrap
    /// gates protected components; API authorization is still enforced by require_auth.
    pub const BROWSER_SPA: UiMount = UiMount {
        prefix: "/",
        login_path: None,
    };

    pub fn for_bundle(browser_spa: bool) -> &'static [UiMount] {
        if browser_spa {
            &[Self::BROWSER_SPA]
        } else {
            &[Self::ROOT]
        }
    }
    /// The React SPA at `/` — every edition serves it. `/login` is a router
    /// path, not a document: the build emits one `index.html` for every route.
    pub const ROOT: UiMount = UiMount {
        prefix: "/",
        login_path: Some("/login"),
    };
}

/// Server-side gate for UI **page navigations** (the static-asset fallback).
///
/// HTML documents (and extensionless paths, which the static handler resolves
/// to HTML) are only served to callers with a valid session — everyone else
/// gets a redirect to the owning mount's login page, so unauthenticated users
/// never see a page render at all. Subresource assets (js/css/fonts/svg) stay
/// public: login pages need them, and they contain no user data.
pub async fn require_page_auth(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    match login_redirect_target(state.ui_mounts, req.uri().path()) {
        Some(login) if validate_bearer(&state, req.headers()).await.is_err() => {
            axum::response::Redirect::to(login).into_response()
        }
        _ => next.run(req).await,
    }
}

/// The login page to redirect `path` to when the caller has no session —
/// `None` when the request needs no session (an asset, a login page, or any
/// path under an ungated mount).
fn login_redirect_target(mounts: &'static [UiMount], path: &str) -> Option<&'static str> {
    let login = mount_for(mounts, path).login_path?;
    if path == login || !is_gated_page(path) {
        return None;
    }
    Some(login)
}

/// The mount owning `path`: the longest matching prefix, falling back to the
/// root mount. `/app` (no trailing slash) belongs to the `/app/` mount.
fn mount_for(mounts: &'static [UiMount], path: &str) -> UiMount {
    mounts
        .iter()
        .filter(|m| path.starts_with(m.prefix) || m.prefix.strip_suffix('/') == Some(path))
        .max_by_key(|m| m.prefix.len())
        .copied()
        .unwrap_or(UiMount::ROOT)
}

/// Extensions a browser only ever requests as a subresource. A path ending in
/// one of these is an asset; anything else is a page.
///
/// Listing them is the point. The rule this replaced asked whether the last
/// segment contained a dot at all, which made every id with a dot in it an
/// "asset" — see [`is_gated_page`]. `.html` is absent deliberately: a document
/// is a page.
const ASSET_EXTENSIONS: &[&str] = &[
    "css",
    "js",
    "mjs",
    "map",
    "json",
    "svg",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "txt",
    "xml",
    "webmanifest",
    "wasm",
];

/// A path is a gated page when it serves an HTML document.
///
/// This cannot key on "the last segment has no dot", the way it did while the
/// UI was unbundled source. The React router owns routes whose final segment
/// is a user-supplied id, and ids contain dots — `/agents/my.agent` is a page,
/// and under the old rule it skipped the gate and rendered the shell to a
/// signed-out visitor instead of redirecting to login. (The same heuristic in
/// the static handler sent it to the 404 page; see `nasiko_server::spa`.)
///
/// So invert it: a request is an asset only if it is one the build actually
/// emits. Anything else is a page, which is also the safe direction — a new
/// asset path that is wrongly treated as a page costs one redirect, while a
/// page wrongly treated as an asset silently bypasses the gate.
/// Login pages are exempted by [`login_redirect_target`], not here.
fn is_gated_page(path: &str) -> bool {
    if path.trim_start_matches('/').starts_with("assets/") {
        return false;
    }
    let last_segment = path.rsplit('/').next().unwrap_or("");
    match last_segment.rsplit_once('.') {
        Some((_, ext)) => !ASSET_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()),
        None => true,
    }
}

/// The bearer-token validation core of [`require_auth`], extracted so other
/// mount points that need to accept a bearer token as ONE of several auth
/// methods (e.g. the OCI registry's Basic-auth-or-bearer mount, see
/// `lib.rs`'s `authenticate_oci_request`) can reuse it without going through
/// the all-or-nothing `middleware::from_fn` wrapper.
///
/// `pub`, not `pub(crate)`: this is the seam for out-of-crate mounts that sit in
/// front of OSS routes and must authenticate before OSS middleware would.
/// EE's catalog interceptor is one, and it used to
/// carry its own transcription of this function — which then silently missed
/// every rule added here, the caller-still-exists check below being the case
/// that exposed it. Any new mount calls this; nothing re-implements it.
pub async fn validate_bearer(
    state: &AppState,
    headers: &axum::http::HeaderMap,
) -> Result<Claims, (StatusCode, &'static str)> {
    let Some(token) = extract_token(headers) else {
        return Err((StatusCode::UNAUTHORIZED, "missing or invalid token"));
    };
    let claims = validate_session_token(state, &token).await?;
    // A device-bound token is only ever sent by the app itself, as a header. In
    // a cookie it would ride on cross-site requests like any session cookie,
    // which is exactly the exposure the phone's token must not have.
    if claims.device_id.is_some() && bearer_token(headers).is_none() {
        return Err((StatusCode::UNAUTHORIZED, "device tokens are bearer-only"));
    }
    Ok(claims)
}

/// [`validate_bearer`] minus the header extraction, for the one caller that
/// receives a session token somewhere other than a header: the marketplace SSO
/// landing endpoint (`login::sso_session`), which is handed one in the URL.
/// Split out rather than duplicated so both paths keep applying the same
/// revocation and caller-still-exists rules — the exact drift `validate_bearer`
/// was consolidated to prevent.
pub async fn validate_session_token(
    state: &AppState,
    token: &str,
) -> Result<Claims, (StatusCode, &'static str)> {
    let identity = match state.auth.validate_token(token).await {
        Ok(id) => id,
        Err(_) => return Err((StatusCode::UNAUTHORIZED, "invalid token")),
    };

    // Revocation check — O(1) indexed lookup on token_hash.
    // Fail CLOSED (AUTH-5): if the lookup errors we cannot prove the token is
    // still valid, so we deny rather than let a possibly-revoked token through.
    //
    // A missing/empty `jti` must ALSO fail closed rather than silently skip
    // the check — every token this codebase issues (`jwt::encode_jwt`) always
    // sets a real UUID jti, so a signature-valid token with none is either a
    // legacy/malformed token or one crafted outside the normal issuance path;
    // either way it must not bypass revocation entirely.
    let jti = nasiko_auth::jwt::extract_jti(token).filter(|j| !j.is_empty());
    let Some(jti) = jti else {
        return Err((StatusCode::UNAUTHORIZED, "token missing jti"));
    };

    // The caller's own row is checked in the same round trip. A token can be
    // signature-valid, unexpired and unrevoked while naming a user that no
    // longer exists — the database was recreated under it (a squashed migration
    // set, a restored dump), or the row was hard-deleted. Every handler that
    // then looks the caller up fails at a different depth: `fetch_one` on
    // `users` is a 500, and an insert into anything with a `user_id` foreign key
    // (chat_sessions) is a 500 too, so the app reads as broken rather than as
    // logged out. Rejecting here turns all of that into the one thing the
    // frontend already knows how to handle — a 401 sends it to /login
    // through the single funnel in common/services/api.js.
    //
    // `is_active` is deliberately NOT part of this: deactivating a user would
    // then kill their live sessions, which is a policy change, not a fix.
    let caller_id = identity.user_id.parse::<uuid::Uuid>().ok();
    let hash = nasiko_auth::jwt::hash_jti(&jti);
    // A device-bound token names its device; the device must still be paired
    // (not revoked) and belong to this very user. Same round trip, same
    // fail-closed rule as the jti check. A `device` token whose `dev` claim is
    // not a UUID is malformed and treated as a revoked device.
    let device_claim = nasiko_auth::jwt::extract_device_id(token);
    let device_id = device_claim
        .as_deref()
        .map(|d| d.parse::<uuid::Uuid>().unwrap_or(uuid::Uuid::nil()));
    let (revoked, caller_exists, device_ok): (bool, bool, bool) = match sqlx::query_as(
        "SELECT
            EXISTS(
                SELECT 1 FROM auth_tokens
                WHERE token_hash = $1 AND revoked_at IS NOT NULL
            ),
            EXISTS(
                SELECT 1 FROM users
                WHERE id = $2 AND deleted_at IS NULL
            ),
            $3::uuid IS NULL OR EXISTS(
                SELECT 1 FROM user_devices
                WHERE id = $3 AND user_id = $2 AND revoked_at IS NULL
            )",
    )
    .bind(&hash)
    .bind(caller_id)
    .bind(device_id)
    .fetch_one(&state.db)
    .await
    {
        Ok(row) => row,
        Err(e) => {
            tracing::error!(%e, "revocation lookup failed; failing closed");
            return Err((StatusCode::UNAUTHORIZED, "token validation unavailable"));
        }
    };

    if revoked {
        return Err((StatusCode::UNAUTHORIZED, "token revoked"));
    }
    if !device_ok {
        return Err((StatusCode::UNAUTHORIZED, "device revoked"));
    }

    // Only enforced for an identity that names a UUID user: `caller_exists` is
    // false whenever the bind was NULL, and an identity whose `user_id` is not a
    // UUID has no row to find in the first place.
    if caller_id.is_some() && !caller_exists {
        tracing::warn!(
            user_id = %identity.user_id,
            "session token names a user that no longer exists; treating as logged out"
        );
        return Err((StatusCode::UNAUTHORIZED, "session user no longer exists"));
    }

    // Agent-typed tokens (minted by `issue_agent_token`) never reach this
    // point at all — `state.auth.validate_token` above already rejects them
    // via `decode_jwt`/`decode_jwt_with_jti`'s `token_type` check (AUTH-3), so
    // every `identity` here is guaranteed to be a real user session.
    let mut claims = Claims::from(identity);
    claims.device_id = device_id;
    Ok(claims)
}

pub(crate) fn extract_token(headers: &axum::http::HeaderMap) -> Option<String> {
    // Prefer Authorization: Bearer <token>
    if let Some(auth) = headers.get(header::AUTHORIZATION)
        && let Ok(value) = auth.to_str()
        && let Some(token) = value.strip_prefix("Bearer ")
    {
        return Some(token.to_string());
    }

    // Fallback: Cookie: access_token=<token>
    if let Some(cookie) = headers.get(header::COOKIE)
        && let Ok(value) = cookie.to_str()
    {
        for part in value.split(';') {
            if let Some(token) = part.trim().strip_prefix("access_token=") {
                return Some(token.to_string());
            }
        }
    }

    None
}

impl<S: Send + Sync> FromRequestParts<S> for Claims {
    type Rejection = AuthRejection;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        parts
            .extensions
            .get::<Claims>()
            .cloned()
            .ok_or(AuthRejection(StatusCode::UNAUTHORIZED, "not authenticated"))
    }
}

#[cfg(test)]
mod tests {
    use super::{UiMount, is_gated_page, login_redirect_target};

    /// OSS wiring: the root mount only.
    const ROOT_ONLY: &[UiMount] = &[UiMount::ROOT];

    /// A second frontend mounted under its own prefix and left ungated, so
    /// the mount-resolution logic stays covered even though no edition wires
    /// one today.
    const WITH_APP: &[UiMount] = &[
        UiMount::ROOT,
        UiMount {
            prefix: "/app/",
            login_path: None,
        },
    ];

    #[test]
    fn browser_spa_shell_is_public_but_legacy_page_gate_is_preserved() {
        for path in ["/", "/foundation", "/agents/my.agent", "/login", "/harness"] {
            assert_eq!(login_redirect_target(UiMount::for_bundle(true), path), None);
        }
        assert_eq!(
            login_redirect_target(UiMount::for_bundle(false), "/agents/my.agent"),
            Some("/login")
        );
        assert_eq!(UiMount::for_bundle(true)[0].prefix, "/");
    }

    #[test]
    fn gates_html_documents_and_router_paths() {
        assert!(is_gated_page("/"));
        assert!(is_gated_page("/index.html"));
        assert!(is_gated_page("/app/"));
        assert!(is_gated_page("/unknown-route"));
        assert!(is_gated_page("/sessions/abc"));
    }

    /// The regression this rule exists for: a router path whose final segment
    /// is a user-supplied id containing a dot. Under the old "any dot means
    /// asset" rule these skipped the gate and rendered the shell to a
    /// signed-out visitor.
    #[test]
    fn gates_router_paths_whose_ids_contain_dots() {
        assert!(is_gated_page("/agents/my.agent"));
        assert!(is_gated_page("/agents/v1.2.3"));
        assert!(is_gated_page("/mcp/some.connector"));
    }

    #[test]
    fn passes_subresource_assets() {
        assert!(!is_gated_page("/assets/index-a1b2c3.js"));
        assert!(!is_gated_page("/assets/index-a1b2c3.css"));
        assert!(!is_gated_page("/mark-nasiko.svg"));
        assert!(!is_gated_page("/mockServiceWorker.js"));
        assert!(!is_gated_page("/routes.json"));
        assert!(!is_gated_page("/assets/hanken-grotesk-latin.woff2"));
    }

    #[test]
    fn root_mount_redirects_pages_to_the_login_route() {
        assert_eq!(login_redirect_target(ROOT_ONLY, "/"), Some("/login"));
        assert_eq!(login_redirect_target(ROOT_ONLY, "/agents"), Some("/login"));
        assert_eq!(
            login_redirect_target(ROOT_ONLY, "/agents/my.agent"),
            Some("/login")
        );
        assert_eq!(login_redirect_target(ROOT_ONLY, "/login"), None);
        assert_eq!(
            login_redirect_target(ROOT_ONLY, "/assets/index-a1b2c3.css"),
            None
        );
        // Without an /app/ mount, its pages belong to the root mount.
        assert_eq!(login_redirect_target(ROOT_ONLY, "/app/"), Some("/login"));
    }

    #[test]
    fn ungated_app_mount_serves_pages_without_a_session() {
        // An ungated mount gates itself client-side, and its SSO callbacks
        // land here with the token in the URL — no server-side redirect.
        assert_eq!(login_redirect_target(WITH_APP, "/app/"), None);
        assert_eq!(login_redirect_target(WITH_APP, "/app"), None);
        assert_eq!(login_redirect_target(WITH_APP, "/app/login"), None);
        assert_eq!(login_redirect_target(WITH_APP, "/app/auth/callback"), None);
        assert_eq!(
            login_redirect_target(WITH_APP, "/app/agents/some-uuid"),
            None
        );
        assert_eq!(login_redirect_target(WITH_APP, "/app/bundle.js"), None);
        // Root-mount pages still go to the root mount's login route.
        assert_eq!(login_redirect_target(WITH_APP, "/agents"), Some("/login"));
        assert_eq!(login_redirect_target(WITH_APP, "/login"), None);
    }
}
