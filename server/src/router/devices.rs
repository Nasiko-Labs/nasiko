//! Paired mobile devices: pairing, device-bound sessions, listing and revocation.
//!
//! Pairing is a two-party handshake with no mobile sign-in of its own. The
//! phone generates a P-256 key in its secure hardware and calls `pair/start`
//! with the public key; it shows the short code it gets back and polls
//! `pair/{id}`. A signed-in session (browser, desktop) calls `pair/confirm`
//! with that code, which binds the device to *that* user. The phone's next
//! poll returns its device-bound session token — the only time it is handed
//! out. From then on the phone renews with `token/refresh`, a proof signed by
//! the same key, so a copied bearer token alone cannot extend itself.
//!
//! Revoking a device (`DELETE /devices/{id}`) ends every one of its tokens on
//! the next request: `auth::middleware::validate_session_token` checks
//! `user_devices.revoked_at` for every device-bound token.

use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use base64::prelude::*;
use chrono::{DateTime, Duration, Utc};
use nasiko_hitl::attest::{self, RefreshPayload};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::auth::Claims;
use crate::auth::middleware::SessionSignedInAt;
use crate::rate_limit::RateLimiter;
use crate::state::AppState;

/// Unauthenticated: the phone's half of pairing, under two global windows.
///
/// A start mints a code, so it keeps a tight budget. A poll is a lookup by an
/// unguessable id that every waiting phone repeats until a person confirms on
/// another device (up to the pairing TTL), so it has a budget of its own: on a
/// shared one, a single waiting phone used the whole window and was then
/// refused, and took every other phone's pairing down with it.
pub fn public_router(start_limiter: RateLimiter, poll_limiter: RateLimiter) -> Router<AppState> {
    let start = Router::new()
        .route("/api/devices/pair/start", post(pair_start))
        .layer(axum::middleware::from_fn_with_state(
            start_limiter,
            crate::rate_limit::limit_globally,
        ));
    let poll = Router::new()
        .route("/api/devices/pair/{pairing_id}", get(pair_poll))
        .layer(axum::middleware::from_fn_with_state(
            poll_limiter,
            crate::rate_limit::limit_globally,
        ));
    start.merge(poll)
}

/// Behind `require_auth`: the session's half of pairing, and the device's own
/// management calls.
///
/// Preview and confirm both answer "is this code live?", so they share one
/// per-caller budget: without it a signed-in account could walk the code space
/// looking for somebody else's waiting phone. A person pairing a phone makes
/// two calls, plus one per typo.
pub fn router(code_limiter: RateLimiter) -> Router<AppState> {
    let code_routes = Router::new()
        .route("/devices/pair/preview", post(pair_preview))
        .route("/devices/pair/confirm", post(pair_confirm))
        .layer(axum::middleware::from_fn_with_state(
            code_limiter,
            crate::rate_limit::limit_by_user,
        ));
    Router::new()
        .merge(code_routes)
        .route("/devices", get(list_devices))
        .route("/devices/{device_id}", delete(revoke_device))
        .route("/devices/token/refresh", post(refresh_token))
        .route("/devices/push", put(set_push_address))
}

/// Alphabet of a pairing code: Crockford base32 minus the letters that read as
/// digits or spell things — 8 symbols of 28 is ~38 bits, plenty for a code
/// that lives five minutes and is rate-limited at the door.
const CODE_ALPHABET: &[u8] = b"23456789BCDFGHJKLMNPQRSTVWXZ";
const CODE_LEN: usize = 8;

fn new_pairing_code() -> String {
    use rand::Rng;
    let mut rng = rand::rng();
    (0..CODE_LEN)
        .map(|_| CODE_ALPHABET[rng.random_range(0..CODE_ALPHABET.len())] as char)
        .collect()
}

/// Codes are stored hashed: a database read must not be enough to confirm a
/// pairing as someone else. Normalized so a person can type lower-case or
/// with separators.
fn code_hash(code: &str) -> String {
    let normalized: String = code
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    format!("{:x}", Sha256::digest(normalized.as_bytes()))
}

#[derive(Deserialize)]
pub(crate) struct PairStartRequest {
    platform: String,
    name: String,
    /// base64 (standard) of the P-256 SubjectPublicKeyInfo, DER.
    pubkey_spki: String,
    /// Platform attestation material, recorded as submitted (not yet verified).
    #[serde(default)]
    attestation: Option<Value>,
    /// Whether the phone has a biometric enrolled that can unlock the key. A device without
    /// one still pairs; it just cannot decide a `signature_required` request.
    #[serde(default)]
    biometrics_enrolled: bool,
}

/// What a pairing keeps until it is confirmed.
#[derive(Serialize, Deserialize)]
struct DeviceDraft {
    platform: String,
    name: String,
    pubkey_spki: String,
    attestation: Option<Value>,
    #[serde(default)]
    biometrics_enrolled: bool,
}

const MAX_NAME_LEN: usize = 120;

async fn pair_start(State(state): State<AppState>, Json(req): Json<PairStartRequest>) -> Response {
    if !matches!(req.platform.as_str(), "ios" | "android") {
        return (
            StatusCode::BAD_REQUEST,
            "platform must be \"ios\" or \"android\"",
        )
            .into_response();
    }
    let name = req.name.trim();
    if name.is_empty() || name.len() > MAX_NAME_LEN {
        return (
            StatusCode::BAD_REQUEST,
            "name is required (at most 120 bytes)",
        )
            .into_response();
    }
    let Ok(spki) = BASE64_STANDARD.decode(&req.pubkey_spki) else {
        return (StatusCode::BAD_REQUEST, "pubkey_spki must be base64").into_response();
    };
    if attest::parse_pubkey_spki(&spki).is_err() {
        return (
            StatusCode::BAD_REQUEST,
            "pubkey_spki is not a P-256 public key",
        )
            .into_response();
    }
    // A key that is already paired must not start another pairing: the
    // existing device is the one to revoke first.
    let fpr = attest::key_fingerprint(&spki);
    let already: bool = match sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM user_devices WHERE pubkey_fpr = $1 AND revoked_at IS NULL)",
    )
    .bind(&fpr)
    .fetch_one(&state.db)
    .await
    {
        Ok(v) => v,
        Err(e) => return internal_error("pair_start: key lookup", e),
    };
    if already {
        return (StatusCode::CONFLICT, "this device key is already paired").into_response();
    }

    let pairing_id = Uuid::new_v4();
    let code = new_pairing_code();
    let draft = DeviceDraft {
        platform: req.platform,
        name: name.to_owned(),
        pubkey_spki: req.pubkey_spki,
        attestation: req.attestation,
        biometrics_enrolled: req.biometrics_enrolled,
    };
    let ttl = state.config.device_pairing_ttl_secs;
    let expires_at = Utc::now() + Duration::seconds(ttl);
    let draft = match serde_json::to_value(&draft) {
        Ok(v) => v,
        Err(e) => return internal_error("pair_start: draft", e),
    };
    if let Err(e) = sqlx::query(
        "INSERT INTO device_pairings (id, code_hash, device_draft, expires_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(pairing_id)
    .bind(code_hash(&code))
    .bind(draft)
    .bind(expires_at)
    .execute(&state.db)
    .await
    {
        return internal_error("pair_start: insert", e);
    }
    (
        StatusCode::CREATED,
        Json(json!({ "pairing_id": pairing_id, "code": code, "expires_in": ttl })),
    )
        .into_response()
}

/// How long after its code runs out a pairing that was confirmed in time can still be collected by
/// the phone. The phone polls every few seconds, so a confirm in the code's last seconds is only
/// collected after it. Without this the poll threw the pairing away while the web showed the phone
/// as paired (NAS-2068). The token is still handed out once.
const CONFIRMED_PAIRING_GRACE_SECS: i64 = 120;

/// The columns of [`PairingRow`], in one place: every query that reads one selects exactly these.
/// `sqlx` matches columns to fields only when the query runs, so a field added to the struct but
/// missing from one `SELECT` fails that query at runtime, not at compile time.
const PAIRING_COLS: &str = "id, device_draft, confirmed_user, device_id, expires_at, previewed_at";

#[derive(sqlx::FromRow)]
struct PairingRow {
    id: Uuid,
    device_draft: Value,
    confirmed_user: Option<Uuid>,
    device_id: Option<Uuid>,
    expires_at: DateTime<Utc>,
    previewed_at: Option<DateTime<Utc>>,
}

async fn pair_poll(State(state): State<AppState>, Path(pairing_id): Path<Uuid>) -> Response {
    let row: Option<PairingRow> = match sqlx::query_as(&format!(
        "SELECT {PAIRING_COLS} FROM device_pairings WHERE id = $1"
    ))
    .bind(pairing_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("pair_poll: lookup", e),
    };
    let Some(row) = row else {
        return (StatusCode::NOT_FOUND, "no such pairing").into_response();
    };
    // Confirmed in time: the phone may still collect it for a short while. Unconfirmed: it ends
    // with its code, as before.
    let confirmed = row.confirmed_user.is_some() && row.device_id.is_some();
    let collect_by = if confirmed {
        row.expires_at + Duration::seconds(CONFIRMED_PAIRING_GRACE_SECS)
    } else {
        row.expires_at
    };
    if collect_by < Utc::now() {
        let _ = sqlx::query("DELETE FROM device_pairings WHERE id = $1")
            .bind(row.id)
            .execute(&state.db)
            .await;
        return (StatusCode::GONE, "pairing expired").into_response();
    }
    let (Some(user_id), Some(device_id)) = (row.confirmed_user, row.device_id) else {
        // `previewed`: a signed-in session has looked the code up, so the phone can say it was
        // found and is waiting for the confirm there.
        return Json(json!({ "status": "pending", "previewed": row.previewed_at.is_some() }))
            .into_response();
    };

    let identity = match state.auth.lookup_user(&user_id.to_string()).await {
        Ok(i) => i,
        Err(e) => return internal_error("pair_poll: user lookup", e),
    };
    let ttl_secs = state.config.device_token_ttl_days * 24 * 60 * 60;
    let token = match state
        .auth
        .issue_device_token(&identity, &device_id.to_string(), ttl_secs)
        .await
    {
        Ok(t) => t,
        Err(e) => return internal_error("pair_poll: issue token", e),
    };
    // Exactly one poll gets the token: whoever deletes the row. A loser's
    // freshly minted token is retired before it is ever returned. No
    // transaction is held across the calls above — the request pool may be
    // small, and a lock held while issuing would wait on itself.
    let consumed = sqlx::query("DELETE FROM device_pairings WHERE id = $1 AND device_id = $2")
        .bind(row.id)
        .bind(device_id)
        .execute(&state.db)
        .await
        .map(|r| r.rows_affected() == 1);
    match consumed {
        Ok(true) => {}
        Ok(false) | Err(_) => {
            if let Some(jti) = nasiko_auth::jwt::extract_jti(&token) {
                let _ = state.auth.revoke_token(&jti).await;
            }
            return match consumed {
                Err(e) => internal_error("pair_poll: consume", e),
                _ => (StatusCode::NOT_FOUND, "no such pairing").into_response(),
            };
        }
    }
    Json(json!({
        "status": "confirmed",
        "device_id": device_id,
        "user": { "sub": identity.user_id, "username": identity.username },
        "token": token,
        "expires_in": ttl_secs,
        "dashboard_origin": dashboard_origin(&state.config.app_base_url),
    }))
    .into_response()
}

/// Where a person opens the web app, for the phone's "open on desktop" links: the origin of
/// `APP_BASE_URL` when it is set. On a cloud workspace that is the dashboard (the BFF), not the
/// workspace API the phone talks to; a self-hosted server leaves it unset and the phone links to
/// the server it paired with.
fn dashboard_origin(app_base_url: &str) -> Option<String> {
    let (scheme, rest) = app_base_url.trim().split_once("://")?;
    if scheme != "https" && scheme != "http" {
        return None;
    }
    let host = rest.split(['/', '?', '#']).next()?.trim();
    (!host.is_empty()).then(|| format!("{scheme}://{host}"))
}

#[derive(Deserialize)]
pub(crate) struct PairPreviewRequest {
    code: String,
}

/// What a code would pair, without pairing it: the phone's own description of
/// itself and how long the code still lives. The confirming session shows this
/// before it binds anything, so a person approving a code someone sent them
/// sees a phone that is not theirs (the device-code phishing a one-step
/// confirm invites). Same refusals as `pair_confirm`, and nothing is written.
async fn pair_preview(
    State(state): State<AppState>,
    claims: Claims,
    signed_in_at: Option<Extension<SessionSignedInAt>>,
    Json(req): Json<PairPreviewRequest>,
) -> Response {
    if claims.device_id.is_some() {
        return (
            StatusCode::FORBIDDEN,
            "confirm a pairing from a signed-in browser or desktop session",
        )
            .into_response();
    }
    // (draft, confirmed by, expires, requested)
    type Preview = (Value, Option<Uuid>, DateTime<Utc>, DateTime<Utc>);
    let row: Option<Preview> = match sqlx::query_as(
        "SELECT device_draft, confirmed_user, expires_at, created_at
           FROM device_pairings WHERE code_hash = $1",
    )
    .bind(code_hash(&req.code))
    .fetch_optional(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("pair_preview: lookup", e),
    };
    let Some((device_draft, confirmed_user, expires_at, requested_at)) = row else {
        return (StatusCode::NOT_FOUND, "no pairing with that code").into_response();
    };
    let remaining = expires_at - Utc::now();
    if remaining <= chrono::Duration::zero() {
        return (StatusCode::GONE, "pairing expired").into_response();
    }
    if confirmed_user.is_some() {
        return (StatusCode::CONFLICT, "this code was already confirmed").into_response();
    }
    let draft: DeviceDraft = match serde_json::from_value(device_draft) {
        Ok(d) => d,
        Err(e) => return internal_error("pair_preview: draft", e),
    };
    // The waiting phone shows that its code was found. The first look is kept; a failure to note
    // it only costs the phone that line, so the preview still answers.
    if let Err(e) = sqlx::query(
        "UPDATE device_pairings SET previewed_at = COALESCE(previewed_at, now()) \
          WHERE code_hash = $1",
    )
    .bind(code_hash(&req.code))
    .execute(&state.db)
    .await
    {
        tracing::warn!(error = %e, "pair_preview: could not note the preview");
    }
    // Everything about the phone here is the phone's own claim; `requested_at`
    // is the one fact the server adds, so a person can tell a code they just
    // asked for from one somebody sent them.
    Json(json!({
        "name": draft.name,
        "platform": draft.platform,
        "biometrics_enrolled": draft.biometrics_enrolled,
        "expires_in": remaining.num_seconds(),
        "requested_at": requested_at.to_rfc3339(),
        // Told here, before the person decides, so the page can ask for the
        // sign-in first instead of failing the confirm.
        "sign_in_required": !signed_in_recently(&state, signed_in_at.map(|e| e.0)),
    }))
    .into_response()
}

/// The stable code of the refusal below; the page offers a sign-in on it.
const RECENT_SIGN_IN_REQUIRED: &str = "recent_sign_in_required";

/// Whether the session that is confirming signed in recently enough to pair a
/// phone (`DEVICE_PAIRING_MAX_SESSION_AGE_SECS`; `0` = not checked).
///
/// Pairing turns this session into something stronger than itself: a phone
/// that answers and approves as the person for `DEVICE_TOKEN_TTL_DAYS`, renews
/// its own token, and outlives the session's sign-out. A session that has been
/// open in a browser for days is not proof the person is at the keyboard, so
/// the confirm needs a sign-in from the last few minutes, as approving a
/// desktop sign-in does. The time is the sign-in's, not the token's: a session
/// entered from a dashboard is as old as the sign-in there. A session with no
/// readable sign-in time is not recent.
fn signed_in_recently(state: &AppState, signed_in_at: Option<SessionSignedInAt>) -> bool {
    pairing_window_secs(state, signed_in_at) != Some(0)
}

/// How many more seconds this session may confirm a pairing before it must sign in again: `Some(0)`
/// when it already must, `None` when the age is not checked (`DEVICE_PAIRING_MAX_SESSION_AGE_SECS`
/// = 0). A session with no readable sign-in time has none left.
fn pairing_window_secs(state: &AppState, signed_in_at: Option<SessionSignedInAt>) -> Option<u64> {
    let max_age = state.config.device_pairing_max_session_age_secs;
    if max_age == 0 {
        return None;
    }
    let Some(SessionSignedInAt(signed_in_at)) = signed_in_at else {
        return Some(0);
    };
    let now = Utc::now().timestamp().max(0) as u64;
    // A sign-in dated in the future (a signer's fast clock) counts as just made.
    let age = now.saturating_sub(signed_in_at);
    // The last second of the window still counts, as `age <= max_age` did: a window that ends this
    // second reports 1, never 0.
    Some(if age <= max_age {
        (max_age - age).max(1)
    } else {
        0
    })
}

fn recent_sign_in_required(state: &AppState) -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({
            "error": RECENT_SIGN_IN_REQUIRED,
            "message": "sign in again to pair a phone",
            "max_age_secs": state.config.device_pairing_max_session_age_secs,
        })),
    )
        .into_response()
}

#[derive(Deserialize)]
pub(crate) struct PairConfirmRequest {
    code: String,
    /// Overrides the name the phone suggested.
    #[serde(default)]
    name: Option<String>,
}

async fn pair_confirm(
    State(state): State<AppState>,
    claims: Claims,
    signed_in_at: Option<Extension<SessionSignedInAt>>,
    Json(req): Json<PairConfirmRequest>,
) -> Response {
    // Only a person's own session may pair a phone to them — never a phone
    // pairing further phones with its device token.
    if claims.device_id.is_some() {
        return (
            StatusCode::FORBIDDEN,
            "confirm a pairing from a signed-in browser or desktop session",
        )
            .into_response();
    }
    if !signed_in_recently(&state, signed_in_at.map(|e| e.0)) {
        return recent_sign_in_required(&state);
    }
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let mut tx = match state.db.begin().await {
        Ok(tx) => tx,
        Err(e) => return internal_error("pair_confirm: begin", e),
    };
    let row: Option<PairingRow> = match sqlx::query_as(&format!(
        "SELECT {PAIRING_COLS} FROM device_pairings WHERE code_hash = $1 FOR UPDATE"
    ))
    .bind(code_hash(&req.code))
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("pair_confirm: lookup", e),
    };
    let Some(row) = row else {
        return (StatusCode::NOT_FOUND, "no pairing with that code").into_response();
    };
    if row.expires_at < Utc::now() {
        return (StatusCode::GONE, "pairing expired").into_response();
    }
    if row.confirmed_user.is_some() {
        return (StatusCode::CONFLICT, "this code was already confirmed").into_response();
    }
    let draft: DeviceDraft = match serde_json::from_value(row.device_draft) {
        Ok(d) => d,
        Err(e) => return internal_error("pair_confirm: draft", e),
    };
    let Ok(spki) = BASE64_STANDARD.decode(&draft.pubkey_spki) else {
        return internal_error("pair_confirm: stored key", "not base64");
    };
    let name = req
        .name
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty() && n.len() <= MAX_NAME_LEN)
        .unwrap_or(&draft.name)
        .to_owned();
    let device_id: Uuid = match sqlx::query_scalar(
        "INSERT INTO user_devices
            (user_id, name, platform, pubkey_spki, pubkey_fpr, attestation, biometrics_enrolled)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id",
    )
    .bind(user_id)
    .bind(&name)
    .bind(&draft.platform)
    .bind(&spki)
    .bind(attest::key_fingerprint(&spki))
    .bind(&draft.attestation)
    .bind(draft.biometrics_enrolled)
    .fetch_one(&mut *tx)
    .await
    {
        Ok(id) => id,
        Err(sqlx::Error::Database(e)) if e.is_unique_violation() => {
            return (StatusCode::CONFLICT, "this device key is already paired").into_response();
        }
        Err(e) => return internal_error("pair_confirm: insert device", e),
    };
    if let Err(e) =
        sqlx::query("UPDATE device_pairings SET confirmed_user = $2, device_id = $3 WHERE id = $1")
            .bind(row.id)
            .bind(user_id)
            .bind(device_id)
            .execute(&mut *tx)
            .await
    {
        return internal_error("pair_confirm: mark", e);
    }
    let paired = crate::account_notices::DevicePaired {
        user_id,
        device_id,
        device_name: name.clone(),
        platform: draft.platform.clone(),
    };
    if let Err(e) = state.account_notices.device_paired(&mut tx, &paired).await {
        return internal_error("pair_confirm: notice", e);
    }
    if let Err(e) = tx.commit().await {
        return internal_error("pair_confirm: commit", e);
    }
    Json(json!({ "device_id": device_id, "name": name, "platform": draft.platform }))
        .into_response()
}

#[derive(Serialize, sqlx::FromRow)]
struct DeviceView {
    id: Uuid,
    name: String,
    platform: String,
    pubkey_fpr: String,
    biometrics_enrolled: bool,
    created_at: DateTime<Utc>,
    last_seen_at: Option<DateTime<Utc>>,
    revoked_at: Option<DateTime<Utc>>,
}

/// The caller's devices, and whether this session may pair one now. The page asks before the person
/// types a code (`pairing.sign_in_required`), and `pairing.expires_in` says when it will have to ask:
/// it shows "sign in again" up front instead of after a code. `pair/preview` and `pair/confirm` still
/// check on their own. A phone's own session never pairs another, so it gets no `pairing`.
async fn list_devices(
    State(state): State<AppState>,
    claims: Claims,
    signed_in_at: Option<Extension<SessionSignedInAt>>,
) -> Response {
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let rows: Vec<DeviceView> = match sqlx::query_as(
        "SELECT id, name, platform, pubkey_fpr, biometrics_enrolled, created_at, last_seen_at, revoked_at
           FROM user_devices WHERE user_id = $1 ORDER BY created_at DESC",
    )
    .bind(user_id)
    .fetch_all(&state.db)
    .await
    {
        Ok(r) => r,
        Err(e) => return internal_error("list_devices", e),
    };
    let pairing = claims.device_id.is_none().then(|| {
        let window = pairing_window_secs(&state, signed_in_at.map(|e| e.0));
        json!({
            "sign_in_required": window == Some(0),
            "expires_in": window.filter(|&secs| secs > 0),
            "max_age_secs": state.config.device_pairing_max_session_age_secs,
        })
    });
    Json(json!({ "data": rows, "this_device": claims.device_id, "pairing": pairing }))
        .into_response()
}

/// The owner revokes their own device; a user manager may revoke anyone's.
async fn revoke_device(
    State(state): State<AppState>,
    claims: Claims,
    Path(device_id): Path<Uuid>,
) -> Response {
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let owner: Option<Uuid> =
        match sqlx::query_scalar("SELECT user_id FROM user_devices WHERE id = $1")
            .bind(device_id)
            .fetch_optional(&state.db)
            .await
        {
            Ok(o) => o,
            Err(e) => return internal_error("revoke_device: lookup", e),
        };
    let Some(owner) = owner else {
        return (StatusCode::NOT_FOUND, "no such device").into_response();
    };
    if owner != user_id {
        let identity: nasiko_auth::Identity = claims.clone().into();
        if !state.auth.can_manage_users(&identity).await {
            return (StatusCode::FORBIDDEN, "not your device").into_response();
        }
    }
    match revoke(&state, device_id, user_id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(e) => internal_error("revoke_device", e),
    }
}

/// Marks the device revoked. Its tokens die on their next request through the
/// middleware's device check, independent of any jti bookkeeping, so this
/// needs no token enumeration to be complete.
async fn revoke(state: &AppState, device_id: Uuid, by: Uuid) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE user_devices
            SET revoked_at = now(), revoked_by = $2,
                push_token = NULL, push_service = NULL, push_token_updated_at = now()
          WHERE id = $1 AND revoked_at IS NULL",
    )
    .bind(device_id)
    .bind(by)
    .execute(&state.db)
    .await?;
    Ok(())
}

#[derive(Deserialize)]
pub(crate) struct RefreshRequest {
    payload: RefreshPayload,
    /// base64 (standard) of the DER ECDSA-SHA256 signature over the payload's canonical bytes.
    signature: String,
}

/// A device-bound session renews itself with a proof signed by the device
/// key. The old token's jti is revoked once the new one is issued, so a token
/// that leaks is worth at most its remaining lifetime and never a renewal.
async fn refresh_token(
    State(state): State<AppState>,
    claims: Claims,
    headers: axum::http::HeaderMap,
    Json(req): Json<RefreshRequest>,
) -> Response {
    let Some(device_id) = claims.device_id else {
        return (
            StatusCode::FORBIDDEN,
            "only a device-bound session can refresh",
        )
            .into_response();
    };
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let spki: Option<Vec<u8>> = match sqlx::query_scalar(
        "SELECT pubkey_spki FROM user_devices WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(device_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    {
        Ok(k) => k,
        Err(e) => return internal_error("refresh: key lookup", e),
    };
    let Some(spki) = spki else {
        return (StatusCode::UNAUTHORIZED, "device revoked").into_response();
    };
    let skew = Duration::seconds(state.config.device_signature_skew_secs);
    if let Err(e) = attest::verify_refresh(
        &req.payload,
        &req.signature,
        device_id,
        &spki,
        Utc::now(),
        skew,
    ) {
        return (StatusCode::UNAUTHORIZED, e.to_string()).into_response();
    }
    let identity: nasiko_auth::Identity = claims.clone().into();
    let ttl_secs = state.config.device_token_ttl_days * 24 * 60 * 60;
    let token = match state
        .auth
        .issue_device_token(&identity, &device_id.to_string(), ttl_secs)
        .await
    {
        Ok(t) => t,
        Err(e) => return internal_error("refresh: issue", e),
    };
    // Retire the token that made this call. Best-effort: the device check
    // still bounds a token the revoke missed, and the new one is already out.
    if let Some(old) = crate::auth::middleware::bearer_token(&headers)
        && let Some(jti) = nasiko_auth::jwt::extract_jti(&old)
        && let Err(e) = state.auth.revoke_token(&jti).await
    {
        tracing::warn!(%device_id, error = %e, "refresh: could not revoke the previous device token");
    }
    let _ = sqlx::query("UPDATE user_devices SET last_seen_at = now() WHERE id = $1")
        .bind(device_id)
        .execute(&state.db)
        .await;
    Json(json!({ "token": token, "expires_in": ttl_secs })).into_response()
}

fn internal_error(context: &'static str, error: impl std::fmt::Display) -> Response {
    let correlation_id = Uuid::new_v4();
    tracing::error!(%correlation_id, %error, context, "devices: internal error");
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "internal error", "correlation_id": correlation_id })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dashboard_origin_is_app_base_urls_origin_or_nothing() {
        assert_eq!(
            dashboard_origin("https://beta.nasiko.com/app?x=1"),
            Some("https://beta.nasiko.com".to_owned())
        );
        assert_eq!(
            dashboard_origin("http://localhost:5173"),
            Some("http://localhost:5173".to_owned())
        );
        assert_eq!(dashboard_origin(""), None);
        assert_eq!(dashboard_origin("beta.nasiko.com"), None);
        assert_eq!(dashboard_origin("javascript://x"), None);
        assert_eq!(dashboard_origin("https:///app"), None);
    }

    #[test]
    fn pairing_codes_use_only_the_unambiguous_alphabet() {
        for _ in 0..200 {
            let code = new_pairing_code();
            assert_eq!(code.len(), CODE_LEN);
            assert!(code.bytes().all(|b| CODE_ALPHABET.contains(&b)), "{code}");
        }
    }

    #[test]
    fn code_hash_ignores_case_and_separators() {
        assert_eq!(code_hash("ab-cd ef"), code_hash("ABCDEF"));
        assert_ne!(code_hash("ABCDEF"), code_hash("ABCDEG"));
    }
}

/// Longest push address a phone may register. APNs device tokens are 64 hex characters and FCM
/// registration tokens a few hundred; anything near this is not one.
const MAX_PUSH_TOKEN_LEN: usize = 4096;

#[derive(Deserialize)]
struct PushAddress {
    /// The address the phone's push service gave it; `null` stops pushes to this phone.
    token: Option<String>,
    /// `apns` (a TestFlight or App Store build), `apns_sandbox` (an Xcode debug build) or `fcm`.
    service: Option<String>,
}

/// `PUT /api/devices/push`: where to push this phone. Only its own device-bound session may set
/// it, so a browser session cannot point another phone's notifications elsewhere.
async fn set_push_address(
    State(state): State<AppState>,
    claims: Claims,
    Json(req): Json<PushAddress>,
) -> Response {
    let Some(device_id) = claims.device_id else {
        return (
            StatusCode::FORBIDDEN,
            "only a paired phone sets its push address",
        )
            .into_response();
    };
    let user_id = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let (token, service) = match (req.token.as_deref().map(str::trim), req.service.as_deref()) {
        (None, _) | (Some(""), _) => (None, None),
        (Some(token), Some(service @ ("apns" | "apns_sandbox" | "fcm"))) => {
            if token.len() > MAX_PUSH_TOKEN_LEN || !token.chars().all(|c| c.is_ascii_graphic()) {
                return (StatusCode::BAD_REQUEST, "not a push token").into_response();
            }
            (Some(token.to_owned()), Some(service))
        }
        (Some(_), _) => {
            return (
                StatusCode::BAD_REQUEST,
                "service must be apns, apns_sandbox or fcm",
            )
                .into_response();
        }
    };
    match sqlx::query(
        "UPDATE user_devices
            SET push_token = $3, push_service = $4, push_token_updated_at = now()
          WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(device_id)
    .bind(user_id)
    .bind(token.as_deref())
    .bind(service)
    .execute(&state.db)
    .await
    {
        Ok(done) if done.rows_affected() == 1 => StatusCode::NO_CONTENT.into_response(),
        Ok(_) => (StatusCode::UNAUTHORIZED, "device revoked").into_response(),
        Err(e) => internal_error("push address", e),
    }
}
