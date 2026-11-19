//! Regression test for Phase A5: gateway removal left this server with no
//! rate limiting anywhere. This proves the wiring (not just the isolated
//! `RateLimiter` unit) — a middleware ordering bug (e.g. layered before
//! `require_auth` populates `Claims`) wouldn't be caught by the unit tests
//! in `rate_limit.rs` alone.

mod common;

use serial_test::serial;

/// `/api/auth/login` is limited to 30 requests/60s per account named in the
/// sign-in (`rate_limit::SignInLimiter`). The 31st attempt on one account in the
/// window must be rejected regardless of whether the credentials are valid.
#[tokio::test]
#[serial]
async fn login_route_is_rate_limited() {
    let server = common::TestServer::start().await;

    let mut saw_429 = false;
    for _ in 0..40 {
        let res = server
            .client
            .post(server.url("/api/auth/login"))
            .json(&serde_json::json!({"username": "nobody", "password": "wrong"}))
            .send()
            .await
            .unwrap();
        if res.status() == 429 {
            saw_429 = true;
            break;
        }
    }

    assert!(
        saw_429,
        "expected a 429 within 40 rapid login attempts (limit is 30/60s)"
    );
    server.cleanup().await;
}

async fn sign_in_status(server: &common::TestServer, username: &str) -> u16 {
    server
        .client
        .post(server.url("/api/auth/login"))
        .json(&serde_json::json!({"username": username, "password": "wrong"}))
        .send()
        .await
        .unwrap()
        .status()
        .as_u16()
}

/// One shared bucket let one caller's burst refuse every other sign-in on the server: on a
/// shared plane, 200 CLI sign-ins took six minutes and 24 were refused. Each account now has its
/// own budget.
#[tokio::test]
#[serial]
async fn one_accounts_burst_of_sign_ins_does_not_refuse_another_account() {
    let server = common::TestServer::start().await;
    let mut bursting_refused = false;
    for _ in 0..40 {
        if sign_in_status(&server, "bursting").await == 429 {
            bursting_refused = true;
            break;
        }
    }
    assert!(
        bursting_refused,
        "precondition: the bursting account is limited"
    );

    assert_eq!(
        sign_in_status(&server, "someone-else").await,
        401,
        "another account still reaches the credential check"
    );
    server.cleanup().await;
}
