//! Paired mobile devices end to end over HTTP (`oss/server/src/router/devices.rs`) and the
//! signed resolve path (`router/hitl.rs`): pairing, the device-bound token, bearer-only, signed
//! refresh, revocation, signed decisions bound to `request_hash`, and the approval-chain reads.
//!
//!   cargo test -p nasiko-server --test mobile_devices -- --test-threads=1

mod common;

use base64::prelude::*;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::pkcs8::EncodePublicKey;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

/// A phone's key pair: fixed bytes, so the test is hermetic; the public half is the SPKI DER a
/// phone registers.
fn phone_key(seed: u8) -> SigningKey {
    let mut bytes = [0u8; 32];
    for (i, b) in bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(13).wrapping_add(seed);
    }
    SigningKey::from_slice(&bytes).expect("valid scalar")
}

fn spki_b64(key: &SigningKey) -> String {
    BASE64_STANDARD.encode(key.verifying_key().to_public_key_der().unwrap().as_bytes())
}

fn sign_b64(key: &SigningKey, message: &[u8]) -> String {
    let sig: Signature = key.sign(message);
    BASE64_STANDARD.encode(sig.to_der())
}

/// Canonical JSON (sorted keys, compact) of a string-valued object — what the phone signs.
fn canonical(v: &Value) -> Vec<u8> {
    fn write(v: &Value, out: &mut String) {
        match v {
            Value::Object(m) => {
                let mut keys: Vec<&String> = m.keys().collect();
                keys.sort();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    out.push_str(&Value::String((*k).clone()).to_string());
                    out.push(':');
                    write(&m[*k], out);
                }
                out.push('}');
            }
            Value::Array(a) => {
                out.push('[');
                for (i, x) in a.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write(x, out);
                }
                out.push(']');
            }
            s => out.push_str(&s.to_string()),
        }
    }
    let mut s = String::new();
    write(v, &mut s);
    s.into_bytes()
}

/// Seconds precision with a literal `Z`: what a phone would send as `signed_at`.
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

async fn seed_user(server: &common::TestServer, username: &str) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(username)
        .bind(format!("{username}@test.local"))
        .execute(&server.db)
        .await
        .unwrap();
    id
}

async fn seed_agent(server: &common::TestServer, owner_id: Uuid, name: &str) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO agents (id, name, owner_id) VALUES (gen_random_uuid(), $1, $2) RETURNING id",
    )
    .bind(name)
    .bind(owner_id)
    .fetch_one(&server.db)
    .await
    .unwrap()
}

async fn seed_pending_tool_approval(
    server: &common::TestServer,
    agent_id: Uuid,
    owner_user_id: Uuid,
    tool_name: &str,
) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO hitl_requests
            (kind, origin, agent_id, owner_user_id, connector_id, tool_name, context_id, question)
         VALUES ('tool_approval', 'mcp_tool', $1, $2, $3, $4, $5, $6)
         RETURNING id",
    )
    .bind(agent_id)
    .bind(owner_user_id)
    .bind(Uuid::new_v4())
    .bind(tool_name)
    .bind(format!("ctx-{}", Uuid::new_v4()))
    .bind(json!({"tool_name": tool_name, "args": {"amount": 10}}))
    .fetch_one(&server.db)
    .await
    .unwrap()
}

/// Runs the whole pairing handshake and returns `(device_id, device token)`.
async fn pair(
    server: &common::TestServer,
    user: Uuid,
    username: &str,
    key: &SigningKey,
) -> (Uuid, String) {
    let start = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({
            "platform": "ios",
            "name": "Test iPhone",
            "pubkey_spki": spki_b64(key),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 201);
    let start = start.json::<Value>().await.unwrap();
    let pairing_id = start["pairing_id"].as_str().unwrap().to_owned();
    let code = start["code"].as_str().unwrap().to_owned();
    assert_eq!(code.len(), 8);

    let poll = server
        .client
        .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(poll.status(), 200);
    assert_eq!(poll.json::<Value>().await.unwrap()["status"], "pending");

    let confirm = common::as_member(
        server.client.post(server.url("/api/devices/pair/confirm")),
        &user.to_string(),
        username,
    )
    .json(&json!({ "code": code.to_lowercase() }))
    .send()
    .await
    .unwrap();
    assert_eq!(confirm.status(), 200, "{}", confirm.text().await.unwrap());

    let poll = server
        .client
        .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(poll.status(), 200);
    let body = poll.json::<Value>().await.unwrap();
    assert_eq!(body["status"], "confirmed");
    assert_eq!(body["user"]["sub"], user.to_string());
    // The test server sets no APP_BASE_URL: the phone links to the server it paired with.
    assert!(body["dashboard_origin"].is_null(), "{body}");
    let device_id: Uuid = body["device_id"].as_str().unwrap().parse().unwrap();
    let token = body["token"].as_str().unwrap().to_owned();

    // Handed out once: the pairing row is gone.
    let again = server
        .client
        .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(again.status(), 404);
    (device_id, token)
}

/// The confirming session sees what a code would pair before it pairs it, and looking binds nothing.
#[tokio::test]
#[serial]
async fn a_code_can_be_previewed_before_it_is_confirmed() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-user-preview").await;
    let start = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({
            "platform": "android",
            "name": "Pixel 9",
            "pubkey_spki": spki_b64(&phone_key(8)),
            "biometrics_enrolled": true,
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 201);
    let start = start.json::<Value>().await.unwrap();
    let code = start["code"].as_str().unwrap().to_owned();
    let pairing_id = start["pairing_id"].as_str().unwrap().to_owned();
    let preview = |code: String| {
        common::as_member(
            server.client.post(server.url("/api/devices/pair/preview")),
            &user.to_string(),
            "mobile-user-preview",
        )
        .json(&json!({ "code": code }))
        .send()
    };

    // Unauthenticated: the preview is the session's half, like confirm.
    let anonymous = server
        .client
        .post(server.url("/api/devices/pair/preview"))
        .json(&json!({ "code": code }))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);

    let seen = preview(format!("{}-{}", code[..4].to_lowercase(), &code[4..]))
        .await
        .unwrap();
    assert_eq!(seen.status(), 200, "{}", seen.text().await.unwrap());
    let seen = seen.json::<Value>().await.unwrap();
    assert_eq!(seen["name"], "Pixel 9");
    assert_eq!(seen["platform"], "android");
    assert_eq!(seen["biometrics_enrolled"], true);
    assert!(seen["expires_in"].as_i64().unwrap() > 0);
    // The one fact the server adds to the phone's own claims: when the code was asked for.
    let requested =
        chrono::DateTime::parse_from_rfc3339(seen["requested_at"].as_str().unwrap()).unwrap();
    let age = chrono::Utc::now() - requested.with_timezone(&chrono::Utc);
    assert!(age.num_seconds().abs() < 60);

    // Looking changed nothing: the phone is still waiting, and the user has no device.
    let poll = server
        .client
        .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(poll.json::<Value>().await.unwrap()["status"], "pending");
    let devices: i64 = sqlx::query_scalar("SELECT count(*) FROM user_devices WHERE user_id = $1")
        .bind(user)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(devices, 0);

    assert_eq!(preview("ZZZZZZZZ".to_owned()).await.unwrap().status(), 404);

    let confirm = common::as_member(
        server.client.post(server.url("/api/devices/pair/confirm")),
        &user.to_string(),
        "mobile-user-preview",
    )
    .json(&json!({ "code": code }))
    .send()
    .await
    .unwrap();
    assert_eq!(confirm.status(), 200);
    assert_eq!(preview(code).await.unwrap().status(), 409);
}

/// Pairing needs a sign-in from the last few minutes: an old session cannot confirm, a fresh one can,
/// and the phone keeps waiting in between.
#[tokio::test]
#[serial]
async fn only_a_recent_sign_in_can_pair_a_phone() {
    let server =
        common::TestServer::start_with(|c| c.device_pairing_max_session_age_secs = 1).await;
    let user = seed_user(&server, "mobile-user-stale").await;
    let start = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({
            "platform": "ios",
            "name": "iPhone",
            "pubkey_spki": spki_b64(&phone_key(41)),
            "biometrics_enrolled": true,
        }))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let code = start["code"].as_str().unwrap().to_owned();
    let pairing_id = start["pairing_id"].as_str().unwrap().to_owned();

    // A session from before the window: signed now, used after the window has passed.
    let old_session = common::sign_token(&user.to_string(), "mobile-user-stale", false, "member");
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let with = |token: &str, path: &str| {
        server
            .client
            .post(server.url(path))
            .bearer_auth(token)
            .json(&json!({ "code": code }))
            .send()
    };

    // The preview says so before the person decides.
    let seen = with(&old_session, "/api/devices/pair/preview")
        .await
        .unwrap();
    assert_eq!(seen.status(), 200);
    assert_eq!(
        seen.json::<Value>().await.unwrap()["sign_in_required"],
        true
    );

    let refused = with(&old_session, "/api/devices/pair/confirm")
        .await
        .unwrap();
    assert_eq!(refused.status(), 403);
    let body = refused.json::<Value>().await.unwrap();
    assert_eq!(body["error"], "recent_sign_in_required");
    assert_eq!(body["max_age_secs"], 1);

    // Nothing was bound: the phone is still waiting, and the code still works.
    let poll = server
        .client
        .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
        .send()
        .await
        .unwrap();
    assert_eq!(poll.json::<Value>().await.unwrap()["status"], "pending");

    let fresh = common::sign_token(&user.to_string(), "mobile-user-stale", false, "member");
    let seen = with(&fresh, "/api/devices/pair/preview").await.unwrap();
    assert_eq!(
        seen.json::<Value>().await.unwrap()["sign_in_required"],
        false
    );
    let ok = with(&fresh, "/api/devices/pair/confirm").await.unwrap();
    assert_eq!(ok.status(), 200, "{}", ok.text().await.unwrap());
}

/// The device list tells the page, before any code, whether this session may pair a phone now and for
/// how long: an old session must sign in again first, a fresh one has the rest of its window.
#[tokio::test]
#[serial]
async fn the_device_list_says_up_front_whether_a_sign_in_is_needed_to_pair() {
    let server =
        common::TestServer::start_with(|c| c.device_pairing_max_session_age_secs = 60).await;
    let user = seed_user(&server, "mobile-user-window").await;
    let list = |token: String| {
        let request = server
            .client
            .get(server.url("/api/devices"))
            .bearer_auth(token);
        async move { request.send().await.unwrap().json::<Value>().await.unwrap() }
    };

    let fresh = common::sign_token(&user.to_string(), "mobile-user-window", false, "member");
    let pairing = list(fresh).await["pairing"].clone();
    assert_eq!(pairing["sign_in_required"], false);
    let left = pairing["expires_in"]
        .as_u64()
        .expect("seconds left in the window");
    assert!((55..=60).contains(&left), "{left}");
    assert_eq!(pairing["max_age_secs"], 60);

    let server_short =
        common::TestServer::start_with(|c| c.device_pairing_max_session_age_secs = 1).await;
    let user_short = seed_user(&server_short, "mobile-user-window-old").await;
    let old = common::sign_token(
        &user_short.to_string(),
        "mobile-user-window-old",
        false,
        "member",
    );
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let body = server_short
        .client
        .get(server_short.url("/api/devices"))
        .bearer_auth(old)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(body["pairing"]["sign_in_required"], true);
    assert!(body["pairing"]["expires_in"].is_null());
}

/// A signed-in account cannot walk the code space: ten tries a minute, then a 429, and only for that caller.
#[tokio::test]
#[serial]
async fn guessing_codes_is_stopped_per_caller() {
    let server = common::TestServer::start().await;
    let guesser = seed_user(&server, "mobile-user-guesser").await;
    let other = seed_user(&server, "mobile-user-bystander").await;
    let guess = |user: Uuid, name: &'static str, path: &'static str| {
        common::as_member(
            server.client.post(server.url(path)),
            &user.to_string(),
            name,
        )
        .json(&json!({ "code": "ZZZZZZZZ" }))
        .send()
    };

    // Preview and confirm draw on one budget: ten wrong codes, whichever route.
    for n in 0..10 {
        let path = if n % 2 == 0 {
            "/api/devices/pair/preview"
        } else {
            "/api/devices/pair/confirm"
        };
        let res = guess(guesser, "mobile-user-guesser", path).await.unwrap();
        assert_eq!(res.status(), 404, "guess {n}");
    }
    let refused = guess(guesser, "mobile-user-guesser", "/api/devices/pair/preview")
        .await
        .unwrap();
    assert_eq!(refused.status(), 429);
    assert!(refused.headers().contains_key("retry-after"));

    // Somebody else pairing their own phone is not affected.
    let bystander = guess(other, "mobile-user-bystander", "/api/devices/pair/preview")
        .await
        .unwrap();
    assert_eq!(bystander.status(), 404);
}

/// A phone waits for a person to confirm on another device, polling as it waits. A minute of polls
/// at more than the app's rate (one every 3 s) must not be refused: polls once shared the 30-a-minute
/// window that guards `pair/start`, so a waiting phone locked itself, and every other phone, out.
#[tokio::test]
#[serial]
async fn a_waiting_phone_can_keep_polling() {
    let server = common::TestServer::start().await;
    let start = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({
            "platform": "ios",
            "name": "Waiting iPhone",
            "pubkey_spki": spki_b64(&phone_key(7)),
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(start.status(), 201);
    let pairing_id = start.json::<Value>().await.unwrap()["pairing_id"]
        .as_str()
        .unwrap()
        .to_owned();

    for poll in 1..=40 {
        let res = server
            .client
            .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 200, "poll {poll} was refused");
    }
}

#[tokio::test]
#[serial]
async fn pairing_issues_a_device_bound_session_that_is_bearer_only() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-user-1").await;
    let key = phone_key(1);
    let (device_id, token) = pair(&server, user, "mobile-user-1", &key).await;

    let me = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), 200);

    let devices = server
        .client
        .get(server.url("/api/devices"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(devices["this_device"], device_id.to_string());
    assert_eq!(devices["data"].as_array().unwrap().len(), 1);
    assert_eq!(devices["data"][0]["platform"], "ios");

    // The same token as a cookie is refused: it must never ride on a cross-site request.
    let as_cookie = server
        .client
        .get(server.url("/api/me"))
        .header("Cookie", format!("access_token={token}"))
        .send()
        .await
        .unwrap();
    assert_eq!(as_cookie.status(), 401);

    // A phone cannot pair further phones.
    let confirm = server
        .client
        .post(server.url("/api/devices/pair/confirm"))
        .bearer_auth(&token)
        .json(&json!({ "code": "ABCDEFGH" }))
        .send()
        .await
        .unwrap();
    assert_eq!(confirm.status(), 403);

    // The same key cannot start a second pairing while paired.
    let dup = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({ "platform": "ios", "name": "Again", "pubkey_spki": spki_b64(&key) }))
        .send()
        .await
        .unwrap();
    assert_eq!(dup.status(), 409);

    // An unknown or malformed code confirms nothing.
    let bad = common::as_member(
        server.client.post(server.url("/api/devices/pair/confirm")),
        &user.to_string(),
        "mobile-user-1",
    )
    .json(&json!({ "code": "ZZZZZZZZ" }))
    .send()
    .await
    .unwrap();
    assert_eq!(bad.status(), 404);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn signed_refresh_rotates_the_token_and_revocation_ends_the_session() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-user-2").await;
    let key = phone_key(2);
    let (device_id, token) = pair(&server, user, "mobile-user-2", &key).await;

    // A proof signed by another key is refused.
    let payload = json!({
        "v": "1", "purpose": "device.refresh", "device_id": device_id, "signed_at": now_rfc3339(),
    });
    let forged = server
        .client
        .post(server.url("/api/devices/token/refresh"))
        .bearer_auth(&token)
        .json(&json!({ "payload": payload, "signature": sign_b64(&phone_key(9), &canonical(&payload)) }))
        .send()
        .await
        .unwrap();
    assert_eq!(forged.status(), 401);

    // A stale proof is refused.
    let stale = json!({
        "v": "1", "purpose": "device.refresh", "device_id": device_id, "signed_at": "2020-01-01T00:00:00Z",
    });
    let stale_res = server
        .client
        .post(server.url("/api/devices/token/refresh"))
        .bearer_auth(&token)
        .json(&json!({ "payload": stale, "signature": sign_b64(&key, &canonical(&stale)) }))
        .send()
        .await
        .unwrap();
    assert_eq!(stale_res.status(), 401);

    // The device's own fresh proof rotates the token …
    let ok = server
        .client
        .post(server.url("/api/devices/token/refresh"))
        .bearer_auth(&token)
        .json(&json!({ "payload": payload, "signature": sign_b64(&key, &canonical(&payload)) }))
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "{}", ok.text().await.unwrap());
    let new_token = ok.json::<Value>().await.unwrap()["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(new_token, token);

    // … the old one is dead, the new one works.
    let old = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(old.status(), 401);
    let fresh = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&new_token)
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), 200);

    // A browser session cannot refresh.
    let web = common::as_member(
        server.client.post(server.url("/api/devices/token/refresh")),
        &user.to_string(),
        "mobile-user-2",
    )
    .json(&json!({ "payload": payload, "signature": "x" }))
    .send()
    .await
    .unwrap();
    assert_eq!(web.status(), 403);

    // Another user cannot revoke this device; the owner can, and the session ends at once.
    let other = seed_user(&server, "mobile-user-2b").await;
    let forbidden = common::as_member(
        server
            .client
            .delete(server.url(&format!("/api/devices/{device_id}"))),
        &other.to_string(),
        "mobile-user-2b",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(forbidden.status(), 403);
    let revoked = common::as_member(
        server
            .client
            .delete(server.url(&format!("/api/devices/{device_id}"))),
        &user.to_string(),
        "mobile-user-2",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(revoked.status(), 204);
    let after = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&new_token)
        .send()
        .await
        .unwrap();
    assert_eq!(after.status(), 401);
    assert_eq!(
        after.json::<Value>().await.unwrap()["message"],
        "device revoked"
    );

    server.cleanup().await;
}

fn decision_payload(
    request: &Value,
    decision: &str,
    scope: Option<&str>,
    user: Uuid,
    device_id: Uuid,
) -> Value {
    let mut p = json!({
        "v": "1",
        "purpose": "hitl.resolve",
        "request_id": request["id"],
        "request_hash": request["request_hash"],
        "decision": decision,
        "user_id": user,
        "device_id": device_id,
        "signed_at": now_rfc3339(),
    });
    if let Some(scope) = scope {
        p["scope"] = json!(scope);
    }
    p
}

#[tokio::test]
#[serial]
async fn a_signed_decision_resolves_once_and_is_recorded_in_the_chain() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-user-3").await;
    let agent_id = seed_agent(&server, user, "mobile-agent-3").await;
    let key = phone_key(3);
    let (device_id, token) = pair(&server, user, "mobile-user-3", &key).await;
    let request_id =
        seed_pending_tool_approval(&server, agent_id, user, "send_wire_transfer").await;

    let pending = server
        .client
        .get(server.url("/api/hitl/pending"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let request = pending["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == request_id.to_string())
        .cloned()
        .unwrap();
    let request_hash = request["request_hash"].as_str().unwrap().to_owned();
    assert!(!request_hash.is_empty());

    // A signature from a browser session is refused: nothing to bind it to.
    let payload = decision_payload(&request, "approve", Some("once"), user, device_id);
    let signed = json!({ "payload": payload, "signature": sign_b64(&key, &canonical(&payload)) });
    let web = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/hitl/{request_id}/resolve"))),
        &user.to_string(),
        "mobile-user-3",
    )
    .json(&json!({ "decision": "approve", "scope": "once", "signature": signed }))
    .send()
    .await
    .unwrap();
    assert_eq!(web.status(), 400);

    // A payload over a different request hash (the request changed, or another request) is refused.
    let mut wrong = payload.clone();
    wrong["request_hash"] = json!("not-the-hash");
    let wrong_signed = json!({ "payload": wrong, "signature": sign_b64(&key, &canonical(&wrong)) });
    let res = server
        .client
        .post(server.url(&format!("/api/hitl/{request_id}/resolve")))
        .bearer_auth(&token)
        .json(&json!({ "decision": "approve", "scope": "once", "signature": wrong_signed }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    assert_eq!(
        res.json::<Value>().await.unwrap()["error"],
        "signature_rejected"
    );

    // A body that disagrees with what was signed is refused before anything resolves.
    let res = server
        .client
        .post(server.url(&format!("/api/hitl/{request_id}/resolve")))
        .bearer_auth(&token)
        .json(&json!({ "decision": "reject", "signature": signed }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 400);
    let still_pending: String =
        sqlx::query_scalar("SELECT status FROM hitl_requests WHERE id = $1")
            .bind(request_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(still_pending, "pending");

    // The genuine one resolves.
    let res = server
        .client
        .post(server.url(&format!("/api/hitl/{request_id}/resolve")))
        .bearer_auth(&token)
        .json(&json!({ "decision": "approve", "scope": "once", "signature": signed }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());
    let body = res.json::<Value>().await.unwrap();
    assert_eq!(body["status"], "resolved");
    assert_eq!(body["already_resolved"], false);

    // A second decision — from the browser — finds it already resolved and records nothing new.
    let again = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/hitl/{request_id}/resolve"))),
        &user.to_string(),
        "mobile-user-3",
    )
    .json(&json!({ "decision": "reject" }))
    .send()
    .await
    .unwrap();
    assert_eq!(again.status(), 200);
    assert_eq!(
        again.json::<Value>().await.unwrap()["already_resolved"],
        true
    );

    let decision = server
        .client
        .get(server.url(&format!("/api/hitl/{request_id}/decision")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(decision.status(), 200);
    let decision = decision.json::<Value>().await.unwrap();
    assert_eq!(decision["surface"], "mobile");
    assert_eq!(decision["decision"], "approve");
    assert_eq!(decision["scope"], "once");
    assert_eq!(decision["device_id"], device_id.to_string());
    assert_eq!(decision["request_hash"], request_hash);
    assert_eq!(decision["signed_payload"], payload);
    assert!(decision["signature"].as_str().unwrap().len() > 40);
    assert_eq!(decision["seq"], 1);

    let approvals = server
        .client
        .get(server.url(&format!("/api/hitl/agents/{agent_id}/approvals")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(approvals["data"].as_array().unwrap().len(), 1);

    let report = server
        .client
        .get(server.url(&format!("/api/hitl/agents/{agent_id}/approvals/verify")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(report["intact"], true);
    assert_eq!(report["rows"], 1);

    // Someone who cannot see the agent cannot read its chain.
    let stranger = seed_user(&server, "mobile-user-3b").await;
    let denied = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/hitl/agents/{agent_id}/approvals"))),
        &stranger.to_string(),
        "mobile-user-3b",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(denied.status(), 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_unsigned_web_decision_still_resolves_and_is_recorded_as_web() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-user-4").await;
    let agent_id = seed_agent(&server, user, "mobile-agent-4").await;
    let request_id =
        seed_pending_tool_approval(&server, agent_id, user, "GITHUB_DELETE_REPO").await;

    let res = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/hitl/{request_id}/resolve"))),
        &user.to_string(),
        "mobile-user-4",
    )
    .json(&json!({ "decision": "reject" }))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);

    let decision = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/hitl/{request_id}/decision"))),
        &user.to_string(),
        "mobile-user-4",
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(decision["surface"], "web");
    assert_eq!(decision["decision"], "reject");
    assert!(decision["signature"].is_null());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_signing_rule_refuses_every_unsigned_decision_until_removed() {
    let server = common::TestServer::start().await;
    let admin = seed_user(&server, "mobile-admin-5").await;
    let user = seed_user(&server, "mobile-user-5").await;
    let agent_id = seed_agent(&server, user, "mobile-agent-5").await;
    let key = phone_key(5);
    let (device_id, token) = pair(&server, user, "mobile-user-5", &key).await;

    // Members cannot set policy; a superuser can, idempotently.
    let denied = common::as_member(
        server.client.put(server.url("/api/hitl/signing-rules")),
        &user.to_string(),
        "mobile-user-5",
    )
    .json(&json!({ "target_kind": "agent", "target_key": agent_id }))
    .send()
    .await
    .unwrap();
    assert_eq!(denied.status(), 403);
    let bad = common::as_superuser(
        server.client.put(server.url("/api/hitl/signing-rules")),
        &admin.to_string(),
        "mobile-admin-5",
    )
    .json(&json!({ "target_kind": "agent", "target_key": "not-a-uuid" }))
    .send()
    .await
    .unwrap();
    assert_eq!(bad.status(), 400);
    let mut rule_id = String::new();
    for _ in 0..2 {
        let put = common::as_superuser(
            server.client.put(server.url("/api/hitl/signing-rules")),
            &admin.to_string(),
            "mobile-admin-5",
        )
        .json(&json!({ "target_kind": "agent", "target_key": agent_id }))
        .send()
        .await
        .unwrap();
        assert_eq!(put.status(), 200);
        rule_id = put.json::<Value>().await.unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
    }
    let listed = common::as_superuser(
        server.client.get(server.url("/api/hitl/signing-rules")),
        &admin.to_string(),
        "mobile-admin-5",
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(listed["data"].as_array().unwrap().len(), 1);

    let request_id =
        seed_pending_tool_approval(&server, agent_id, user, "send_wire_transfer").await;
    let pending = server
        .client
        .get(server.url("/api/hitl/pending"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    let request = pending["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == request_id.to_string())
        .cloned()
        .unwrap();
    assert_eq!(request["signature_required"], true);

    // Neither a browser click nor a bare device token decides it.
    for (label, rb) in [
        (
            "web",
            common::as_member(
                server
                    .client
                    .post(server.url(&format!("/api/hitl/{request_id}/resolve"))),
                &user.to_string(),
                "mobile-user-5",
            ),
        ),
        (
            "device, unsigned",
            server
                .client
                .post(server.url(&format!("/api/hitl/{request_id}/resolve")))
                .bearer_auth(&token),
        ),
    ] {
        let res = rb
            .json(&json!({ "decision": "approve" }))
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 403, "{label}");
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "signature_required",
            "{label}"
        );
    }
    let status: String = sqlx::query_scalar("SELECT status FROM hitl_requests WHERE id = $1")
        .bind(request_id)
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(status, "pending");

    // A signed decision does.
    let payload = decision_payload(&request, "approve", Some("once"), user, device_id);
    let signed = json!({ "payload": payload, "signature": sign_b64(&key, &canonical(&payload)) });
    let res = server
        .client
        .post(server.url(&format!("/api/hitl/{request_id}/resolve")))
        .bearer_auth(&token)
        .json(&json!({ "decision": "approve", "scope": "once", "signature": signed }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200, "{}", res.text().await.unwrap());

    // Removing the rule lifts the requirement for the next request.
    let removed = common::as_superuser(
        server
            .client
            .delete(server.url(&format!("/api/hitl/signing-rules/{rule_id}"))),
        &admin.to_string(),
        "mobile-admin-5",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(removed.status(), 204);
    let next = seed_pending_tool_approval(&server, agent_id, user, "send_wire_transfer").await;
    let shown = common::as_member(
        server.client.get(server.url(&format!("/api/hitl/{next}"))),
        &user.to_string(),
        "mobile-user-5",
    )
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap();
    assert_eq!(shown["signature_required"], false);

    server.cleanup().await;
}

/// A phone may replace the API key of a provider its person added, and only with a signature from
/// its own key over this provider and this key. A key the provider refuses is not stored. The web
/// session has no such path (it edits the provider with PATCH).
#[tokio::test]
#[serial]
async fn a_phone_replaces_a_provider_key_only_signed_and_only_when_it_works() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-key-owner").await;
    let key = phone_key(41);
    let (device_id, token) = pair(&server, user, "mobile-key-owner", &key).await;
    let label = format!("cp-{}", &Uuid::new_v4().simple().to_string()[..8]);
    // A closed local port: the member's public-only client refuses it, so the key never works.
    let provider: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_providers (label, display_name, base_url, encrypted_api_key, created_by) \
         VALUES ($1, 'Bedrock Test', 'http://127.0.0.1:9/v1', 'old-ciphertext', $2) RETURNING id",
    )
    .bind(&label)
    .bind(user)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let url = server.url(&format!("/api/custom-providers/{provider}/key"));
    let body = |signer: &SigningKey, api_key: &str, signed_key: &str| {
        let payload = json!({
            "v": "1",
            "purpose": "provider.key",
            "provider_id": provider,
            "key_hash": nasiko_hitl::attest::key_hash(signed_key),
            "user_id": user,
            "device_id": device_id,
            "signed_at": now_rfc3339(),
        });
        let signature = sign_b64(signer, &canonical(&payload));
        json!({ "api_key": api_key, "payload": payload, "signature": signature })
    };
    let stored = || async {
        sqlx::query_scalar::<_, String>(
            "SELECT encrypted_api_key FROM custom_providers WHERE id = $1",
        )
        .bind(provider)
        .fetch_one(&server.db)
        .await
        .unwrap()
    };

    // Signed by another key, or signed for another key: refused before anything is tried.
    for b in [
        body(&phone_key(42), "sk-new", "sk-new"),
        body(&key, "sk-new", "sk-other"),
    ] {
        let res = server
            .client
            .post(&url)
            .bearer_auth(&token)
            .json(&b)
            .send()
            .await
            .unwrap();
        assert_eq!(res.status(), 400);
        assert_eq!(
            res.json::<Value>().await.unwrap()["error"],
            "signature_rejected"
        );
    }

    // A web session cannot use this path at all.
    let res = common::as_member(
        server.client.post(&url),
        &user.to_string(),
        "mobile-key-owner",
    )
    .json(&body(&key, "sk-new", "sk-new"))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 400);

    // Correctly signed, but the provider does not answer with it: nothing is stored.
    let res = server
        .client
        .post(&url)
        .bearer_auth(&token)
        .json(&body(&key, "sk-new", "sk-new"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 422);
    assert_eq!(res.json::<Value>().await.unwrap()["error"], "key_rejected");
    assert_eq!(stored().await, "old-ciphertext");

    // Someone else's phone may not touch it.
    let other = seed_user(&server, "mobile-key-other").await;
    let other_key = phone_key(43);
    let (_, other_token) = pair(&server, other, "mobile-key-other", &other_key).await;
    let res = server
        .client
        .post(&url)
        .bearer_auth(&other_token)
        .json(&body(&other_key, "sk-new", "sk-new"))
        .send()
        .await
        .unwrap();
    assert!(
        matches!(res.status().as_u16(), 403 | 404),
        "{}",
        res.status()
    );
    assert_eq!(stored().await, "old-ciphertext");

    server.cleanup().await;
}

/// The path the refusals above guard: a phone sends a key the provider accepts, and the server
/// tries it, stores it encrypted in place of the old one and syncs the model list, so the
/// "can't reach" problem clears.
#[tokio::test]
#[serial]
async fn a_working_key_from_a_phone_is_stored_and_the_models_sync() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-key-works").await;
    // The fake provider runs on loopback, which only a superuser's requests may reach.
    sqlx::query("UPDATE users SET is_superuser = true WHERE id = $1")
        .bind(user)
        .execute(&server.db)
        .await
        .unwrap();
    let key = phone_key(44);
    let (device_id, token) = pair(&server, user, "mobile-key-works", &key).await;

    // A provider that answers only the new key (mockito answers anything else with 501).
    let mut fake = mockito::Server::new_async().await;
    let probe = fake
        .mock("POST", "/v1/chat/completions")
        .match_header("authorization", "Bearer sk-good")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"choices":[{"message":{"role":"assistant","content":"pong"}}]}"#)
        .expect(1)
        .create_async()
        .await;
    let listing = fake
        .mock("GET", "/v1/models")
        .match_header("authorization", "Bearer sk-good")
        .with_status(200)
        .with_header("content-type", "application/json")
        .with_body(r#"{"object":"list","data":[{"id":"gpt-test","object":"model"}]}"#)
        .expect_at_least(1)
        .create_async()
        .await;

    let label = format!("cp-{}", &Uuid::new_v4().simple().to_string()[..8]);
    let old = nasiko_secrets::SecretsCrypto::for_platform_settings().encrypt("sk-old");
    let provider: Uuid = sqlx::query_scalar(
        "INSERT INTO custom_providers \
           (label, display_name, base_url, encrypted_api_key, default_model, created_by, \
            last_sync_status, last_sync_error) \
         VALUES ($1, 'Works Test', $2, $3, 'gpt-test', $4, 'failed', 'HTTP 401') RETURNING id",
    )
    .bind(&label)
    .bind(format!("{}/v1", fake.url()))
    .bind(&old)
    .bind(user)
    .fetch_one(&server.db)
    .await
    .unwrap();

    let payload = json!({
        "v": "1",
        "purpose": "provider.key",
        "provider_id": provider,
        "key_hash": nasiko_hitl::attest::key_hash("sk-good"),
        "user_id": user,
        "device_id": device_id,
        "signed_at": now_rfc3339(),
    });
    let signature = sign_b64(&key, &canonical(&payload));
    let res = server
        .client
        .post(server.url(&format!("/api/custom-providers/{provider}/key")))
        .bearer_auth(&token)
        // Pasted with a stray space: the server trims it, as the signature's digest does.
        .json(&json!({ "api_key": " sk-good ", "payload": payload, "signature": signature }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    let body = res.json::<Value>().await.unwrap();
    assert_eq!(body["data"]["key_replaced"], true, "{body}");
    assert_eq!(body["data"]["discovered_models"], 1, "{body}");
    assert!(body["data"].get("sync_error").is_none(), "{body}");

    // Stored encrypted, the new key in place of the old.
    let (stored, status, error): (String, Option<String>, Option<String>) = sqlx::query_as(
        "SELECT encrypted_api_key, last_sync_status, last_sync_error \
           FROM custom_providers WHERE id = $1",
    )
    .bind(provider)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_ne!(stored, old);
    assert!(!stored.contains("sk-good"), "the key is stored encrypted");
    assert_eq!(
        nasiko_secrets::SecretsCrypto::for_platform_settings()
            .decrypt(&stored)
            .unwrap(),
        "sk-good"
    );
    // The sync ran with it and cleared the failure the problem was raised from.
    assert_eq!(status.as_deref(), Some("ok"));
    assert_eq!(error, None);

    probe.assert_async().await;
    listing.assert_async().await;
    server.cleanup().await;
}

/// Starts a pairing for `key`; returns its id and code.
async fn start_pairing(server: &common::TestServer, key: &SigningKey) -> (String, String) {
    let res = server
        .client
        .post(server.url("/api/devices/pair/start"))
        .json(&json!({ "platform": "android", "name": "Test Pixel", "pubkey_spki": spki_b64(key) }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let body = res.json::<Value>().await.unwrap();
    (
        body["pairing_id"].as_str().unwrap().to_owned(),
        body["code"].as_str().unwrap().to_owned(),
    )
}

/// Moves a pairing's code expiry `secs` into the past, as if the clock had run on.
async fn expire_pairing(server: &common::TestServer, pairing_id: &str, secs: f64) {
    sqlx::query(
        "UPDATE device_pairings SET expires_at = now() - make_interval(secs => $2) WHERE id = $1",
    )
    .bind(pairing_id.parse::<Uuid>().unwrap())
    .bind(secs)
    .execute(&server.db)
    .await
    .unwrap();
}

/// A confirm in the code's last seconds still pairs the phone: its next poll, a moment after the
/// code ran out, gets the token (NAS-2068). Long after, or never confirmed, the pairing is gone.
#[tokio::test]
#[serial]
async fn a_pairing_confirmed_in_its_last_seconds_still_reaches_the_phone() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-late-confirm").await;
    let confirm = |code: String| {
        common::as_member(
            server.client.post(server.url("/api/devices/pair/confirm")),
            &user.to_string(),
            "mobile-late-confirm",
        )
        .json(&json!({ "code": code }))
        .send()
    };
    let poll = |pairing_id: &str| {
        server
            .client
            .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
            .send()
    };

    // Confirmed in time, polled 5 s after the code ran out: the phone is paired.
    let (late, code) = start_pairing(&server, &phone_key(51)).await;
    assert_eq!(confirm(code).await.unwrap().status(), 200);
    expire_pairing(&server, &late, 5.0).await;
    let res = poll(&late).await.unwrap();
    assert_eq!(res.status(), 200);
    let body = res.json::<Value>().await.unwrap();
    assert_eq!(body["status"], "confirmed", "{body}");
    assert!(
        body["token"].as_str().is_some_and(|t| !t.is_empty()),
        "{body}"
    );
    // Still handed out once.
    assert_eq!(poll(&late).await.unwrap().status(), 404);

    // Confirmed, but collected ten minutes later: gone.
    let (stale, code) = start_pairing(&server, &phone_key(52)).await;
    assert_eq!(confirm(code).await.unwrap().status(), 200);
    expire_pairing(&server, &stale, 600.0).await;
    assert_eq!(poll(&stale).await.unwrap().status(), 410);

    // Never confirmed: it ends with its code, as before.
    let (unconfirmed, _) = start_pairing(&server, &phone_key(53)).await;
    expire_pairing(&server, &unconfirmed, 5.0).await;
    assert_eq!(poll(&unconfirmed).await.unwrap().status(), 410);

    server.cleanup().await;
}

/// The waiting phone learns that its code was found: once a signed-in session has looked it up,
/// the poll says `previewed`, so the phone can tell the person to confirm on the computer.
#[tokio::test]
#[serial]
async fn the_waiting_phone_learns_that_its_code_was_found() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-previewed").await;
    let (pairing_id, code) = start_pairing(&server, &phone_key(54)).await;
    let poll = || {
        server
            .client
            .get(server.url(&format!("/api/devices/pair/{pairing_id}")))
            .send()
    };

    let before = poll().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(before["status"], "pending");
    assert_eq!(before["previewed"], false, "{before}");

    let preview = common::as_member(
        server.client.post(server.url("/api/devices/pair/preview")),
        &user.to_string(),
        "mobile-previewed",
    )
    .json(&json!({ "code": code }))
    .send()
    .await
    .unwrap();
    assert_eq!(preview.status(), 200, "{}", preview.text().await.unwrap());

    let after = poll().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(after["status"], "pending");
    assert_eq!(after["previewed"], true, "{after}");

    server.cleanup().await;
}

/// Records every push the sweeper hands on, in place of a relay.
#[derive(Default)]
struct RecordedPushes(std::sync::Mutex<Vec<nasiko_server::push::PushMessage>>);

#[async_trait::async_trait]
impl nasiko_server::push::PushSender for RecordedPushes {
    fn enabled(&self) -> bool {
        true
    }

    async fn send(
        &self,
        _db: &sqlx::PgPool,
        message: &nasiko_server::push::PushMessage,
    ) -> Result<(), sqlx::Error> {
        self.0.lock().unwrap().push(message.clone());
        Ok(())
    }
}

impl RecordedPushes {
    fn take(&self) -> Vec<nasiko_server::push::PushMessage> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }
}

async fn sweep(server: &common::TestServer, pushes: &RecordedPushes) {
    nasiko_server::push::sweep(&server.db, pushes, nasiko_config::PushContent::Full)
        .await
        .unwrap();
}

async fn push_address(
    server: &common::TestServer,
    device_id: Uuid,
) -> (Option<String>, Option<String>) {
    sqlx::query_as("SELECT push_token, push_service FROM user_devices WHERE id = $1")
        .bind(device_id)
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// `PUT /api/devices/push` as the phone, answering the status.
async fn set_push(server: &common::TestServer, token: &str, body: Value) -> u16 {
    server
        .client
        .put(server.url("/api/devices/push"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// Only the phone itself sets its push address, and only to something that looks like one.
#[tokio::test]
#[serial]
async fn a_phone_sets_its_own_push_address_and_removing_it_forgets_it() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-push-1").await;
    let key = phone_key(41);
    let (device_id, token) = pair(&server, user, "mobile-push-1", &key).await;
    // A browser session has no phone to register.
    let web = common::as_member(
        server.client.put(server.url("/api/devices/push")),
        &user.to_string(),
        "mobile-push-1",
    )
    .json(&json!({ "token": "abc123", "service": "apns" }))
    .send()
    .await
    .unwrap();
    assert_eq!(web.status(), 403);

    // An unknown service, or a token with spaces in it, is refused and nothing is stored.
    assert_eq!(
        set_push(
            &server,
            &token,
            json!({ "token": "abc123", "service": "sms" })
        )
        .await,
        400
    );
    assert_eq!(
        set_push(
            &server,
            &token,
            json!({ "token": "abc 123", "service": "fcm" })
        )
        .await,
        400
    );
    assert_eq!(push_address(&server, device_id).await, (None, None));

    // The phone's own session stores it …
    assert_eq!(
        set_push(
            &server,
            &token,
            json!({ "token": "abc123", "service": "apns" })
        )
        .await,
        204
    );
    assert_eq!(
        push_address(&server, device_id).await,
        (Some("abc123".into()), Some("apns".into()))
    );
    // … and clears it with an empty token.
    assert_eq!(
        set_push(&server, &token, json!({ "token": null })).await,
        204
    );
    assert_eq!(push_address(&server, device_id).await, (None, None));

    // Removing the phone forgets its address with it.
    assert_eq!(
        set_push(
            &server,
            &token,
            json!({ "token": "def456", "service": "fcm" })
        )
        .await,
        204
    );
    let revoked = common::as_member(
        server
            .client
            .delete(server.url(&format!("/api/devices/{device_id}"))),
        &user.to_string(),
        "mobile-push-1",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(revoked.status(), 204);
    assert_eq!(push_address(&server, device_id).await, (None, None));

    server.cleanup().await;
}

/// A new request is announced once to its owner's phone, and taken down once it is answered.
/// After the phone is removed, nothing more is sent.
#[tokio::test]
#[serial]
async fn the_sweeper_announces_a_request_once_and_takes_it_down_when_answered() {
    use nasiko_server::push::PushKind;

    let server = common::TestServer::start().await;
    let user = seed_user(&server, "mobile-push-2").await;
    let agent_id = seed_agent(&server, user, "deploy-bot").await;
    let key = phone_key(42);
    let (device_id, token) = pair(&server, user, "mobile-push-2", &key).await;
    let registered = server
        .client
        .put(server.url("/api/devices/push"))
        .bearer_auth(&token)
        .json(&json!({ "token": "phone-token-42", "service": "apns_sandbox" }))
        .send()
        .await
        .unwrap();
    assert_eq!(registered.status(), 204);
    let pushes = RecordedPushes::default();

    // Announced once: the agent, what it asks, the badge, the phone.
    let request_id =
        seed_pending_tool_approval(&server, agent_id, user, "GITHUB_DELETE_REPO").await;
    sweep(&server, &pushes).await;
    let sent = pushes.take();
    assert_eq!(sent.len(), 1, "{sent:?}");
    let message = &sent[0];
    assert_eq!(message.kind, PushKind::Request);
    assert_eq!(message.request_id, request_id);
    assert_eq!(message.title.as_deref(), Some("deploy-bot"));
    assert!(
        message
            .body
            .as_deref()
            .unwrap_or_default()
            .contains("GITHUB_DELETE_REPO"),
        "{message:?}"
    );
    assert_eq!(message.badge, 1);
    assert_eq!(message.targets.len(), 1);
    assert_eq!(message.targets[0].device_id, device_id);
    assert_eq!(message.targets[0].service, "apns_sandbox");
    assert_eq!(message.targets[0].token, "phone-token-42");
    sweep(&server, &pushes).await;
    assert!(pushes.take().is_empty(), "announced twice");

    // Answered on the web: one silent push takes it down, with the badge back to zero.
    let resolved = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/hitl/{request_id}/resolve"))),
        &user.to_string(),
        "mobile-push-2",
    )
    .json(&json!({ "decision": "reject" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resolved.status(), 200);
    sweep(&server, &pushes).await;
    let sent = pushes.take();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert_eq!(sent[0].kind, PushKind::Cleared);
    assert_eq!(sent[0].request_id, request_id);
    assert!(sent[0].title.is_none() && sent[0].body.is_none());
    assert_eq!(sent[0].badge, 0);
    sweep(&server, &pushes).await;
    assert!(pushes.take().is_empty(), "taken down twice");

    // A removed phone is sent nothing, and the request is not held back for it.
    let revoked = common::as_member(
        server
            .client
            .delete(server.url(&format!("/api/devices/{device_id}"))),
        &user.to_string(),
        "mobile-push-2",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(revoked.status(), 204);
    let later = seed_pending_tool_approval(&server, agent_id, user, "GITHUB_DELETE_REPO").await;
    sweep(&server, &pushes).await;
    assert!(pushes.take().is_empty());
    let stamped: (bool, bool) = sqlx::query_as(
        "SELECT pushed_at IS NOT NULL, push_cleared_at IS NOT NULL FROM hitl_requests WHERE id = $1",
    )
    .bind(later)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(stamped, (true, true));

    server.cleanup().await;
}
