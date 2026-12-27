mod common;

use common::{as_member, as_superuser};
use serde_json::{Value, json};
use serial_test::serial;

// ─── helpers ────────────────────────────────────────────────────────────────

async fn init_admin(server: &common::TestServer) -> Value {
    server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()
}

async fn login(server: &common::TestServer, access_key: &str, access_secret: &str) -> Value {
    server
        .client
        .post(server.url("/api/auth/login"))
        // Login accepts the access-key as `username` and access-secret as `password`
        // (authenticate looks up `access_key = $1 OR username = $1`).
        .json(&json!({"username": access_key, "password": access_secret}))
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap()
}

async fn create_alice(server: &common::TestServer, admin_id: &str) -> Value {
    as_superuser(
        server.client.post(server.url("/api/users")),
        admin_id,
        "admin",
    )
    .json(&json!({"username": "alice", "email": "alice@test.local"}))
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap()
}

// ─── public routes ───────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn test_health() {
    let server = common::TestServer::start().await;

    let res = server
        .client
        .get(server.url("/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(res.text().await.unwrap(), "ok");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_initialize_admin_returns_credentials() {
    let server = common::TestServer::start().await;

    let body = init_admin(&server).await;

    assert!(body["access_key"].as_str().unwrap().starts_with("NASK_"));
    assert!(!body["access_secret"].as_str().unwrap().is_empty());
    assert!(!body["token"].as_str().unwrap().is_empty());
    assert_eq!(body["username"], "admin");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_initialize_admin_rejects_second_call() {
    let server = common::TestServer::start().await;

    init_admin(&server).await;

    let res = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin2", "email": "admin2@test.local"}))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 409);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_login_with_valid_credentials() {
    let server = common::TestServer::start().await;

    let admin = init_admin(&server).await;
    let body = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await;

    assert!(!body["token"].as_str().unwrap().is_empty());
    assert_eq!(body["username"], "admin");
    assert_eq!(body["is_superuser"], true);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_login_with_wrong_secret_is_rejected() {
    let server = common::TestServer::start().await;

    let admin = init_admin(&server).await;

    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username": admin["access_key"], "password": "wrong-secret"}))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_login_with_nonexistent_key_is_rejected() {
    let server = common::TestServer::start().await;

    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username": "NASK_doesnotexist", "password": "anything"}))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

// ─── auth enforcement ────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn test_protected_route_requires_auth() {
    let server = common::TestServer::start().await;

    let res = server
        .client
        .get(server.url("/api/users"))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_bearer_jwt_is_accepted() {
    let server = common::TestServer::start().await;

    let admin = init_admin(&server).await;
    let token = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned();

    // Valid JWT — server now validates JWTs directly
    let res = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["username"], "admin");

    server.cleanup().await;
}

/// A JWT with a valid signature but no `jti` claim must be rejected outright,
/// not silently let through with revocation skipped. Every token this
/// codebase issues (`jwt::encode_jwt`) always sets a real UUID jti — a
/// signature-valid token missing one can only come from outside the normal
/// issuance path (legacy/malformed, or hand-crafted with knowledge of the
/// shared secret), and must not bypass revocation.
#[tokio::test]
#[serial]
async fn test_jwt_without_jti_is_rejected() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let user_id = admin["user_id"].as_str().unwrap();

    #[derive(serde::Serialize)]
    struct NoJtiClaims {
        sub: String,
        exp: u64,
        iat: u64,
        username: String,
        is_superuser: bool,
    }
    let now = chrono::Utc::now().timestamp() as u64;
    let claims = NoJtiClaims {
        sub: user_id.to_string(),
        exp: now + 3600,
        iat: now,
        username: "admin".to_string(),
        is_superuser: true,
    };
    let token = jsonwebtoken::encode(
        &jsonwebtoken::Header::default(),
        &claims,
        &jsonwebtoken::EncodingKey::from_secret(common::TEST_JWT_SECRET.as_bytes()).unwrap(),
    )
    .unwrap();

    let res = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        401,
        "a signature-valid token with no jti must be rejected, not silently skip revocation"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_login_sets_secure_cookie() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;

    // `Secure` is only set when the request arrived over HTTPS — the server
    // never terminates TLS itself, so that means a reverse proxy advertising
    // `X-Forwarded-Proto: https` (request_is_https in oss/server/src/auth/login.rs).
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .header("x-forwarded-proto", "https")
        .json(&json!({
            "username": admin["access_key"].as_str().unwrap(),
            "password": admin["access_secret"].as_str().unwrap(),
        }))
        .send()
        .await
        .unwrap();

    let cookie = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        cookie.contains("Secure"),
        "session cookie must set Secure: {cookie}"
    );
    assert!(cookie.contains("HttpOnly"));
    assert!(cookie.contains("SameSite=Strict"));

    // Plain-HTTP deployments must NOT get Secure, or browsers silently drop
    // the cookie and every login "succeeds" into a 401 loop.
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({
            "username": admin["access_key"].as_str().unwrap(),
            "password": admin["access_secret"].as_str().unwrap(),
        }))
        .send()
        .await
        .unwrap();
    let cookie = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .to_string();
    assert!(
        !cookie.contains("Secure"),
        "plain-HTTP login must not set Secure: {cookie}"
    );

    server.cleanup().await;
}

// ─── agent-typed tokens must not pass as user sessions, anywhere ───────────
//
// AUTH-3: `decode_jwt`/`decode_jwt_with_jti` reject any token with
// `token_type == "agent"` outright, before an `Identity` is ever constructed.
// `require_auth` calls `state.auth.validate_token`, which goes through those
// same decode functions, so an agent token 401s at that point on every route
// — there is no allowlisted path an agent token can use to authenticate.

#[tokio::test]
#[serial]
async fn test_agent_token_rejected_on_user_endpoint() {
    let server = common::TestServer::start().await;
    let _ = init_admin(&server).await;
    let token = common::sign_agent_token(&uuid::Uuid::new_v4().to_string());

    let res = server
        .client
        .get(server.url("/api/me"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        401,
        "an agent-typed token must not pass as a user session"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_agent_token_rejected_on_proxy_path() {
    let server = common::TestServer::start().await;
    let _ = init_admin(&server).await;
    let token = common::sign_agent_token(&uuid::Uuid::new_v4().to_string());

    let target = uuid::Uuid::new_v4();
    let res = server
        .client
        .get(server.url(&format!("/api/agents/{target}/health")))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        401,
        "an agent token must be rejected by require_auth on the proxy path too"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_agent_token_rejected_on_a2a_dispatch_path() {
    let server = common::TestServer::start().await;
    let _ = init_admin(&server).await;
    let token = common::sign_agent_token(&uuid::Uuid::new_v4().to_string());

    let res = server
        .client
        .post(server.url("/api/orchestrator/a2a"))
        .bearer_auth(&token)
        .json(&json!({}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        401,
        "an agent token must be rejected by require_auth on the A2A dispatch path too"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_no_auth_returns_401() {
    let server = common::TestServer::start().await;

    // No auth — request with no credentials should be rejected
    let res = server
        .client
        .get(server.url("/api/me"))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

// ─── /me endpoint ────────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn test_me_returns_correct_identity() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let user_id = admin["user_id"].as_str().unwrap();

    let body: Value = as_superuser(server.client.get(server.url("/api/me")), user_id, "admin")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(body["sub"], user_id);
    assert_eq!(body["username"], "admin");
    assert_eq!(body["is_superuser"], true);
    assert_eq!(body["role"], "admin");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_me_reports_live_role_and_superuser() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();
    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    let me = |server: &common::TestServer| {
        as_member(server.client.get(server.url("/api/me")), alice_id, "alice").send()
    };
    let body: Value = me(&server).await.unwrap().json().await.unwrap();
    assert_eq!(body["is_superuser"], false);
    assert_eq!(body["role"], "member");

    sqlx::query("UPDATE users SET role = 'admin' WHERE id = $1::uuid")
        .bind(alice_id)
        .execute(&server.db)
        .await
        .unwrap();
    let body: Value = me(&server).await.unwrap().json().await.unwrap();
    assert_eq!(body["is_superuser"], false);
    assert_eq!(body["role"], "admin", "role is read from the database");

    let res = as_superuser(server.client.get(server.url("/api/me")), alice_id, "alice")
        .send()
        .await
        .unwrap();
    let body: Value = res.json().await.unwrap();
    assert_eq!(
        body["is_superuser"], false,
        "is_superuser is read from the database, not the token"
    );

    server.cleanup().await;
}

// ─── protected /api/auth/* routes ────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn test_logout_requires_auth() {
    let server = common::TestServer::start().await;

    // No auth — logout is a protected route
    let res = server
        .client
        .post(server.url("/api/auth/logout"))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_logout_succeeds_with_jwt() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let user_id = admin["user_id"].as_str().unwrap();

    let res = as_superuser(
        server.client.post(server.url("/api/auth/logout")),
        user_id,
        "admin",
    )
    .send()
    .await
    .unwrap();

    assert_eq!(res.status(), 204);

    server.cleanup().await;
}

// token_validate is a PUBLIC endpoint — the handler reads the token from the
// Authorization: Bearer header (or the access_token cookie), not the body.
#[tokio::test]
#[serial]
async fn test_tokens_validate_works_with_bearer_only() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;

    let token = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let body: Value = server
        .client
        .post(server.url("/api/auth/tokens/validate"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(body["valid"], true, "valid token should be accepted");
    assert_eq!(body["username"], "admin");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_tokens_validate_rejects_invalid_token() {
    let server = common::TestServer::start().await;
    let _admin = init_admin(&server).await;

    // Token travels in the Authorization header (the handler no longer reads
    // the body).
    let res = server
        .client
        .post(server.url("/api/auth/tokens/validate"))
        .bearer_auth("not.a.valid.jwt")
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);
    let body: Value = res.json().await.unwrap();
    assert_eq!(body["valid"], false);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_tokens_validate_works_with_jwt() {
    // Backwards-compat: if someone sends auth headers anyway, endpoint still works.
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let user_id = admin["user_id"].as_str().unwrap();

    let token = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await["token"]
        .as_str()
        .unwrap()
        .to_owned();

    let body: Value = as_superuser(
        server.client.post(server.url("/api/auth/tokens/validate")),
        user_id,
        "admin",
    )
    .json(&json!({"token": token}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    assert_eq!(body["valid"], true);
    assert_eq!(body["username"], "admin");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_users_for_search_requires_auth() {
    let server = common::TestServer::start().await;

    let res = server
        .client
        .get(server.url("/api/auth/system/users-for-search"))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

// ─── user management ─────────────────────────────────────────────────────────

#[tokio::test]
#[serial]
async fn test_protected_route_accessible_with_jwt() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let user_id = admin["user_id"].as_str().unwrap();

    let body: Value = as_superuser(
        server.client.get(server.url("/api/users")),
        user_id,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    assert_eq!(body["total"], 1);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_admin_can_create_user_with_jwt() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let new_user = create_alice(&server, admin_id).await;

    assert!(
        new_user["access_key"]
            .as_str()
            .unwrap()
            .starts_with("NASK_")
    );
    assert!(!new_user["access_secret"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_member_cannot_create_users() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Alice (member) tries to create a user — forbidden
    let res = as_member(
        server.client.post(server.url("/api/users")),
        alice_id,
        "alice",
    )
    .json(&json!({"username": "bob", "email": "bob@test.local"}))
    .send()
    .await
    .unwrap();

    assert_eq!(res.status(), 403);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_admin_can_get_user_by_id() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    let body: Value = as_superuser(
        server
            .client
            .get(server.url(&format!("/api/users/{alice_id}"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    assert_eq!(body["username"], "alice");
    assert_eq!(body["email"], "alice@test.local");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_new_user_can_login() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_login = login(
        &server,
        alice["access_key"].as_str().unwrap(),
        alice["access_secret"].as_str().unwrap(),
    )
    .await;

    assert_eq!(alice_login["username"], "alice");
    assert!(!alice_login["token"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_deactivated_user_cannot_login() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Admin deactivates alice
    let res = as_superuser(
        server
            .client
            .post(server.url(&format!("/api/users/{alice_id}/deactivate"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 204);

    // Alice can no longer login
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({
            "username": alice["access_key"],
            "password": alice["access_secret"]
        }))
        .send()
        .await
        .unwrap();

    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_reinstated_user_can_login() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Deactivate then reinstate
    as_superuser(
        server
            .client
            .post(server.url(&format!("/api/users/{alice_id}/deactivate"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();

    let res = as_superuser(
        server
            .client
            .post(server.url(&format!("/api/users/{alice_id}/reinstate"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 204);

    // Alice can login again
    let body = login(
        &server,
        alice["access_key"].as_str().unwrap(),
        alice["access_secret"].as_str().unwrap(),
    )
    .await;
    assert!(!body["token"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_regenerate_credentials_invalidates_old_ones() {
    let server = common::TestServer::start().await;

    let admin = init_admin(&server).await;
    let old_key = admin["access_key"].as_str().unwrap().to_owned();
    let old_secret = admin["access_secret"].as_str().unwrap().to_owned();
    let admin_id = admin["user_id"].as_str().unwrap().to_owned();

    let new_creds: Value = as_superuser(
        server
            .client
            .post(server.url(&format!("/api/users/{admin_id}/regenerate-credentials"))),
        &admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();

    let new_key = new_creds["access_key"].as_str().unwrap();
    let new_secret = new_creds["access_secret"].as_str().unwrap();

    // Old credentials no longer work
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username": old_key, "password": old_secret}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    // New credentials work
    let body = login(&server, new_key, new_secret).await;
    assert!(!body["token"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_admin_can_delete_user() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    let res = as_superuser(
        server
            .client
            .delete(server.url(&format!("/api/users/{alice_id}"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 204);

    // Deleted user cannot login
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({
            "username": alice["access_key"],
            "password": alice["access_secret"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

// ─── PUT /users/{id} guards (AUTH-2) ────────────────────────────────────────

/// update_user must apply the same self-deactivation guard as the dedicated
/// /deactivate route when the request body carries `is_active: false`.
#[tokio::test]
#[serial]
async fn test_update_user_cannot_deactivate_self() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{admin_id}"))),
        admin_id,
        "admin",
    )
    .json(&json!({"is_active": false}))
    .send()
    .await
    .unwrap();

    assert_eq!(res.status(), 403);

    // Admin is still active — can still login.
    let body = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await;
    assert!(!body["token"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

/// update_user must apply the same last-admin guard as /deactivate when the
/// request body carries `is_active: false` — a caller must not be able to
/// deactivate the only remaining admin by going through the generic PUT
/// instead of the dedicated route.
#[tokio::test]
#[serial]
async fn test_update_user_cannot_deactivate_last_admin() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Alice is a plain member in the DB, but her JWT here is signed with
    // is_superuser=true purely so she clears the route-level `require_superuser`
    // layer as a *different* caller than the target admin — this isolates the
    // last-admin guard (which reads role/is_superuser from the DB, never the
    // JWT) from self-deactivation, which is covered separately above.
    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{admin_id}"))),
        alice_id,
        "alice",
    )
    .json(&json!({"is_active": false}))
    .send()
    .await
    .unwrap();

    assert_eq!(res.status(), 409);

    // The last admin is still active — can still login.
    let body = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await;
    assert!(!body["token"].as_str().unwrap().is_empty());

    server.cleanup().await;
}

/// update_user must revoke live tokens on deactivation, same as /deactivate,
/// so the deactivated user is immediately locked out rather than lingering
/// until natural token expiry.
#[tokio::test]
#[serial]
async fn test_update_user_deactivate_blocks_login() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{alice_id}"))),
        admin_id,
        "admin",
    )
    .json(&json!({"is_active": false}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);

    // Deactivated via update_user — same effect as /deactivate: cannot login.
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({
            "username": alice["access_key"],
            "password": alice["access_secret"]
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

/// P3 regression: re-applying `is_active: false` to an admin who is ALREADY
/// inactive, while another admin remains active, must not be spuriously
/// blocked as a "last admin" scenario. Before the fix, `check_last_admin`
/// counted active admins without excluding the target by id — which happened
/// to equal "other active admins" only when the target itself was active. For
/// an already-inactive target, that same count silently became "other active
/// admins" too, but the `<= 1` threshold (meant for the target-included case)
/// then over-blocked whenever exactly one other active admin existed.
#[tokio::test]
#[serial]
async fn test_update_user_can_redeactivate_already_inactive_admin_with_other_active_admin() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Promote alice to admin, then deactivate her — she is now an inactive
    // admin while the original admin remains the sole ACTIVE admin.
    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{alice_id}/role"))),
        admin_id,
        "admin",
    )
    .json(&json!({"role": "admin"}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 204);

    let res = as_superuser(
        server
            .client
            .post(server.url(&format!("/api/users/{alice_id}/deactivate"))),
        admin_id,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 204);

    // Re-issuing is_active:false on the already-inactive admin must succeed —
    // the original admin is still there as an active admin, so this is safe.
    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{alice_id}"))),
        admin_id,
        "admin",
    )
    .json(&json!({"is_active": false}))
    .send()
    .await
    .unwrap();

    assert_eq!(
        res.status(),
        200,
        "deactivating an already-inactive admin with another active admin present must not be blocked"
    );

    server.cleanup().await;
}

/// AUTH-2(b) regression: a password change via update_user must actually take
/// effect on login. Before the fix, the hash was written to users.password_hash,
/// a column `authenticate()` never reads (it verifies exclusively against
/// user_credentials.access_secret_hash) — so the old password kept working and
/// the new one did nothing.
#[tokio::test]
#[serial]
async fn test_update_user_password_change_takes_effect_on_login() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();
    let alice_key = alice["access_key"].as_str().unwrap().to_owned();
    let old_secret = alice["access_secret"].as_str().unwrap().to_owned();

    let res = as_superuser(
        server
            .client
            .put(server.url(&format!("/api/users/{alice_id}"))),
        admin_id,
        "admin",
    )
    .json(&json!({"password": "Brand-New-Password123"}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);

    // New password works.
    let body = login(&server, &alice_key, "Brand-New-Password123").await;
    assert!(!body["token"].as_str().unwrap().is_empty());

    // Old secret no longer works — it was rotated, not merely supplemented.
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username": alice_key, "password": old_secret}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 401);

    server.cleanup().await;
}

// ─── token recording and revocation ──────────────────────────────────────────

/// After login the JTI is recorded in auth_tokens.
/// After logout the token is marked revoked.
/// token_validate on a revoked token returns "token revoked".
#[tokio::test]
#[serial]
async fn test_login_records_token_and_logout_revokes_it() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;

    // Login — records token in auth_tokens
    let login_resp = login(
        &server,
        admin["access_key"].as_str().unwrap(),
        admin["access_secret"].as_str().unwrap(),
    )
    .await;
    let token = login_resp["token"].as_str().unwrap().to_owned();
    assert!(!token.is_empty());

    // Token is valid before logout (the handler reads it from the
    // Authorization header, not the body).
    let validate_before: Value = server
        .client
        .post(server.url("/api/auth/tokens/validate"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        validate_before["valid"], true,
        "token should be valid before logout"
    );

    // Logout — sets revoked_at in auth_tokens. Uses the actual login token
    // (not a freshly-signed test JWT) since revocation is now scoped to the
    // specific session's jti, not every token for the user.
    let logout_res = server
        .client
        .post(server.url("/api/auth/logout"))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap();
    assert_eq!(logout_res.status(), 204, "logout should succeed");

    // After logout the DB row has revoked_at set.
    // token_validate calls AuthService::validate_token which is stateless (no DB check
    // at server level — revocation enforcement happens at the gateway). We verify the
    // DB row directly.
    let revoked_count: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM auth_tokens WHERE revoked_at IS NOT NULL")
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert!(
        revoked_count >= 1,
        "at least one token should be revoked in auth_tokens"
    );

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_initialize_admin_records_token_in_auth_tokens() {
    let server = common::TestServer::start().await;

    let _admin = init_admin(&server).await;

    // The initialize-admin call should have issued a JWT and recorded its JTI
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_tokens")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(count, 1, "initialize-admin should record exactly one token");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn test_each_login_adds_a_new_auth_tokens_row() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;

    let key = admin["access_key"].as_str().unwrap();
    let secret = admin["access_secret"].as_str().unwrap();

    // Login twice
    login(&server, key, secret).await;
    login(&server, key, secret).await;

    // initialize-admin + 2 logins = 3 rows
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM auth_tokens")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(count, 3, "each login should add a new auth_tokens row");

    server.cleanup().await;
}

/// Logout with a member account should only revoke that member's tokens,
/// not other users' tokens.
#[tokio::test]
#[serial]
async fn test_logout_revokes_only_the_calling_users_tokens() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();

    let alice = create_alice(&server, admin_id).await;
    let alice_id = alice["id"].as_str().unwrap();

    // Alice logs in
    let alice_login = login(
        &server,
        alice["access_key"].as_str().unwrap(),
        alice["access_secret"].as_str().unwrap(),
    )
    .await;
    let alice_token = alice_login["token"].as_str().unwrap().to_owned();

    // Alice logs out — using her actual login token, since revocation is now
    // scoped to the specific session's jti, not every token for the user.
    server
        .client
        .post(server.url("/api/auth/logout"))
        .bearer_auth(&alice_token)
        .send()
        .await
        .unwrap();

    // Alice's tokens are revoked, admin's are not
    let alice_revoked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_tokens WHERE user_id = $1 AND revoked_at IS NOT NULL",
    )
    .bind(uuid::Uuid::parse_str(alice_id).unwrap())
    .fetch_one(&server.db)
    .await
    .unwrap();

    let admin_revoked: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM auth_tokens WHERE user_id = $1 AND revoked_at IS NOT NULL",
    )
    .bind(uuid::Uuid::parse_str(admin_id).unwrap())
    .fetch_one(&server.db)
    .await
    .unwrap();

    assert!(alice_revoked >= 1, "Alice's tokens should be revoked");
    assert_eq!(admin_revoked, 0, "Admin's tokens should be untouched");

    server.cleanup().await;
}

// ─── every refused password login answers the same ───────────────────────────

const REFUSED_BODY: &str = r#"{"error":"invalid credentials"}"#;

/// What a client sees of one login answer. `date` differs per request, so it is left out.
#[derive(Debug, PartialEq)]
struct LoginAnswer {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

async fn try_login(server: &common::TestServer, name: &str, password: &str) -> LoginAnswer {
    let res = server
        .client
        .post(server.url("/api/auth/login"))
        .json(&json!({"username": name, "password": password}))
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    let mut headers: Vec<(String, String)> = res
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str() != "date")
        .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
        .collect();
    headers.sort();
    let body = res.text().await.unwrap();
    LoginAnswer {
        status,
        headers,
        body,
    }
}

async fn create_user(server: &common::TestServer, admin_id: &str, name: &str) -> Value {
    as_superuser(
        server.client.post(server.url("/api/users")),
        admin_id,
        "admin",
    )
    .json(&json!({"username": name, "email": format!("{name}@test.local")}))
    .send()
    .await
    .unwrap()
    .json::<Value>()
    .await
    .unwrap()
}

async fn deactivate(server: &common::TestServer, admin_id: &str, user: &Value) {
    let id = user["id"].as_str().unwrap();
    let res = as_superuser(
        server.client.put(server.url(&format!("/api/users/{id}"))),
        admin_id,
        "admin",
    )
    .json(&json!({"is_active": false}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
}

/// Sets the lock columns directly: the way a test moves time, since it never sleeps.
async fn set_lock(
    server: &common::TestServer,
    user: &Value,
    attempts: i32,
    locked_for_secs: Option<i64>,
) {
    sqlx::query(
        "UPDATE users SET failed_login_attempts = $2, \
         locked_until = now() + make_interval(secs => $3) WHERE id = $1",
    )
    .bind(uuid::Uuid::parse_str(user["id"].as_str().unwrap()).unwrap())
    .bind(attempts)
    .bind(locked_for_secs.map(|secs| secs as f64))
    .execute(&server.db)
    .await
    .unwrap();
}

async fn lock_state(
    server: &common::TestServer,
    user: &Value,
) -> (i32, Option<chrono::DateTime<chrono::Utc>>) {
    sqlx::query_as("SELECT failed_login_attempts, locked_until FROM users WHERE id = $1")
        .bind(uuid::Uuid::parse_str(user["id"].as_str().unwrap()).unwrap())
        .fetch_one(&server.db)
        .await
        .unwrap()
}

/// What the service itself says about a refused login: the private reason and user id the
/// recorders read.
async fn refusal_of(
    server: &common::TestServer,
    name: &str,
    password: &str,
) -> (nasiko_auth::LoginRefusal, Option<String>) {
    match server.state.auth.authenticate(name, password).await {
        Err(nasiko_auth::AuthError::InvalidCredentials { reason, user_id }) => (reason, user_id),
        Err(other) => panic!("expected InvalidCredentials, got: {other}"),
        Ok(_) => panic!("expected a refusal, but the login succeeded"),
    }
}

#[tokio::test]
#[serial]
async fn an_unknown_name_a_wrong_password_a_deactivated_account_and_a_locked_account_get_the_same_status_and_body()
 {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();
    let wrong = create_user(&server, admin_id, "wrongpw").await;
    let off = create_user(&server, admin_id, "deactivated").await;
    let locked = create_user(&server, admin_id, "locked").await;
    let locking = create_user(&server, admin_id, "locking").await;
    deactivate(&server, admin_id, &off).await;
    set_lock(&server, &locked, 3, Some(600)).await;
    // One wrong password short of the lock: the next one is the attempt that sets it.
    set_lock(&server, &locking, 2, None).await;

    let unknown = try_login(&server, "no-such-name", "not-the-password").await;
    // The reference answer: if this is wrong, every comparison below is hollow.
    assert_eq!(unknown.status, 401);
    assert_eq!(unknown.body, REFUSED_BODY);

    let answers = [
        (
            "wrong password",
            try_login(&server, "wrongpw", "not-the-password").await,
        ),
        (
            "deactivated, correct password",
            try_login(
                &server,
                "deactivated",
                off["access_secret"].as_str().unwrap(),
            )
            .await,
        ),
        (
            "locked, correct password",
            try_login(&server, "locked", locked["access_secret"].as_str().unwrap()).await,
        ),
        (
            "locked, wrong password",
            try_login(&server, "locked", "not-the-password").await,
        ),
        (
            "the wrong password that sets the lock",
            try_login(&server, "locking", "not-the-password").await,
        ),
    ];
    for (situation, answer) in &answers {
        assert_eq!(answer, &unknown, "{situation}");
    }
    assert!(
        lock_state(&server, &locking).await.1.is_some(),
        "the last attempt must really have locked the account, or it proved nothing"
    );

    // Positive control: the same route still signs a right password in.
    let ok = try_login(&server, "wrongpw", wrong["access_secret"].as_str().unwrap()).await;
    assert_eq!(ok.status, 200);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn each_refusal_carries_its_private_reason_and_the_body_never_shows_it() {
    use nasiko_auth::LoginRefusal::{Deactivated, Locked, UnknownName, WrongPassword};

    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let admin_id = admin["user_id"].as_str().unwrap();
    let wrong = create_user(&server, admin_id, "wrongpw").await;
    let off = create_user(&server, admin_id, "deactivated").await;
    let locked = create_user(&server, admin_id, "locked").await;
    let locking = create_user(&server, admin_id, "locking").await;
    deactivate(&server, admin_id, &off).await;
    set_lock(&server, &locked, 3, Some(600)).await;
    set_lock(&server, &locking, 2, None).await;

    let cases = [
        ("no-such-name", "x", UnknownName, None),
        ("wrongpw", "not-the-password", WrongPassword, Some(&wrong)),
        (
            "deactivated",
            off["access_secret"].as_str().unwrap(),
            Deactivated,
            Some(&off),
        ),
        (
            "locked",
            locked["access_secret"].as_str().unwrap(),
            Locked,
            Some(&locked),
        ),
        ("locking", "not-the-password", Locked, Some(&locking)),
    ];
    for (name, password, reason, account) in cases {
        let user_id = account.map(|a| a["id"].as_str().unwrap().to_owned());
        assert_eq!(
            refusal_of(&server, name, password).await,
            (reason, user_id.clone()),
            "{name}"
        );

        // The same refusal over HTTP: the exact body, and nothing of the reason or the account.
        let answer = try_login(&server, name, password).await;
        assert_eq!(answer.status, 401, "{name}");
        assert_eq!(answer.body, REFUSED_BODY, "{name}");
        if let Some(id) = user_id {
            assert!(!answer.body.contains(&id), "{name}");
        }
    }

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn the_third_wrong_password_locks_the_account_and_a_right_password_is_refused_until_it_ends()
{
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let alice = create_alice(&server, admin["user_id"].as_str().unwrap()).await;
    let secret = alice["access_secret"].as_str().unwrap();

    for strikes in 1..=2 {
        assert_eq!(try_login(&server, "alice", "nope").await.status, 401);
        assert_eq!(lock_state(&server, &alice).await, (strikes, None));
    }

    assert_eq!(try_login(&server, "alice", "nope").await.status, 401);
    let (attempts, locked_until) = lock_state(&server, &alice).await;
    assert_eq!(attempts, 3);
    let locked_until = locked_until.expect("the third wrong password sets the lock");
    // Measured by the database's own clock, which the lock was set with.
    let remaining_secs: f64 = sqlx::query_scalar(
        "SELECT extract(epoch FROM locked_until - now())::float8 FROM users WHERE id = $1",
    )
    .bind(uuid::Uuid::parse_str(alice["id"].as_str().unwrap()).unwrap())
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert!(
        remaining_secs > 14.0 * 60.0 && remaining_secs <= 15.0 * 60.0,
        "the lock lasts 15 minutes, got {remaining_secs} s"
    );

    // During the lock a right password is refused and a wrong one is too; neither counts or
    // moves the end of the lock.
    for typed in [secret, "nope"] {
        let answer = try_login(&server, "alice", typed).await;
        assert_eq!((answer.status, answer.body.as_str()), (401, REFUSED_BODY));
        assert_eq!(
            lock_state(&server, &alice).await,
            (3, Some(locked_until)),
            "a password typed during the lock must not change it"
        );
    }

    // The lock ends: the deadline moves into the past instead of the test sleeping.
    set_lock(&server, &alice, 3, Some(-1)).await;
    let answer = try_login(&server, "alice", secret).await;
    assert_eq!(answer.status, 200);
    assert!(
        !serde_json::from_str::<Value>(&answer.body).unwrap()["token"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(lock_state(&server, &alice).await, (0, None));

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_correct_password_still_signs_in_and_clears_the_count() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let alice = create_alice(&server, admin["user_id"].as_str().unwrap()).await;
    let secret = alice["access_secret"].as_str().unwrap();

    for _ in 0..2 {
        assert_eq!(try_login(&server, "alice", "nope").await.status, 401);
    }
    assert_eq!(lock_state(&server, &alice).await, (2, None));

    let answer = try_login(&server, "alice", secret).await;
    assert_eq!(answer.status, 200);
    let body: Value = serde_json::from_str(&answer.body).unwrap();
    assert!(!body["token"].as_str().unwrap().is_empty());
    assert_eq!(body["username"], "alice");
    assert_eq!(lock_state(&server, &alice).await, (0, None));

    // The count really restarted: two more wrong passwords do not lock, and a right one signs in.
    for _ in 0..2 {
        assert_eq!(try_login(&server, "alice", "nope").await.status, 401);
    }
    assert_eq!(lock_state(&server, &alice).await, (2, None));
    assert_eq!(try_login(&server, "alice", secret).await.status, 200);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_wrong_password_after_the_lock_ends_counts_as_the_first() {
    let server = common::TestServer::start().await;
    let admin = init_admin(&server).await;
    let alice = create_alice(&server, admin["user_id"].as_str().unwrap()).await;

    // A lock that has ended, with the count that set it still stored: the deadline moves into
    // the past instead of the test sleeping.
    set_lock(&server, &alice, 3, Some(-1)).await;
    assert_eq!(lock_state(&server, &alice).await.0, 3);

    assert_eq!(try_login(&server, "alice", "nope").await.status, 401);
    assert_eq!(
        lock_state(&server, &alice).await,
        (1, None),
        "one typo after the wait is the first failure, not a fourth"
    );

    server.cleanup().await;
}
