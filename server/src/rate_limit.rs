//! Minimal in-memory rate limiting.
//!
//! Gateway removal (see `docs/ROUTER_MIGRATION.md`) left this server with no
//! rate limiting anywhere, on any route — including `/api/orchestrator/a2a`
//! (LLM cost), `/v2/*` (OCI storage cost), and `/api/auth/login` (auth-bypass
//! brute force / bcrypt-cost-12 CPU exhaustion). This is a fixed-window
//! counter, not a distributed/production-grade limiter — appropriate for a
//! single-process, self-hosted deployment; a multi-replica deployment would
//! need a shared store (Redis) instead, since each replica keeps its own
//! in-memory buckets.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;

use crate::auth::Claims;

#[derive(Clone)]
pub struct RateLimiter {
    buckets: Arc<DashMap<String, (Instant, u32)>>,
    limit: u32,
    window: Duration,
}

impl RateLimiter {
    pub fn new(limit: u32, window: Duration) -> Self {
        Self {
            buckets: Arc::new(DashMap::new()),
            limit,
            window,
        }
    }

    /// Units allowed per window.
    pub fn limit(&self) -> u32 {
        self.limit
    }

    /// Records one request for `key`; returns `false` if it exceeds the
    /// limit for the current window.
    pub fn allow(&self, key: &str) -> bool {
        self.try_consume(key, 1).is_ok()
    }

    /// [`allow`](Self::allow), saying on refusal how long remains until
    /// `key`'s window resets, which is when a retry can first succeed.
    pub(crate) fn check(&self, key: &str) -> Result<(), Duration> {
        self.check_with_limit(key, self.limit)
    }

    /// [`check`](Self::check) against `limit` instead of the one the limiter was built with, for
    /// a caller whose budget changes while its window is open (it is compared with the count so
    /// far, which is kept).
    pub(crate) fn check_with_limit(&self, key: &str, limit: u32) -> Result<(), Duration> {
        let now = Instant::now();
        let mut entry = self.buckets.entry(key.to_owned()).or_insert((now, 0));
        let elapsed = now.duration_since(entry.0);
        if elapsed > self.window {
            *entry = (now, 1);
            Ok(())
        } else if entry.1 < limit {
            entry.1 += 1;
            Ok(())
        } else {
            Err(self.window.saturating_sub(elapsed))
        }
    }

    /// Records `cost` units for `key` at once — for a route whose expense is
    /// the items in a request rather than the request itself. All or nothing:
    /// when the current window cannot take them, nothing is recorded and the
    /// error is how long until the window resets.
    ///
    /// A cost above the whole limit is charged as the limit, so a request the
    /// route accepts can always get through on an empty window.
    pub fn try_consume(&self, key: &str, cost: u32) -> Result<(), Duration> {
        let cost = cost.min(self.limit);
        let now = Instant::now();
        let mut entry = self.buckets.entry(key.to_owned()).or_insert((now, 0));
        let elapsed = now.duration_since(entry.0);
        if elapsed > self.window {
            *entry = (now, cost);
            Ok(())
        } else if entry.1.saturating_add(cost) <= self.limit {
            entry.1 += cost;
            Ok(())
        } else {
            Err(self.window - elapsed)
        }
    }
}

/// A 429 that says how long until the caller's window resets.
pub(crate) fn too_many_requests_after(retry_after: Duration) -> Response {
    let mut response = too_many_requests();
    let seconds = retry_after.as_secs().max(1).to_string();
    if let Ok(value) = axum::http::HeaderValue::from_str(&seconds) {
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, value);
    }
    response
}

fn too_many_requests() -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        "rate limit exceeded, try again shortly",
    )
        .into_response()
}

/// Rate-limit by authenticated caller. Must be layered so it runs AFTER
/// `require_auth` (needs `Claims` already populated).
pub async fn limit_by_user(
    State(limiter): State<RateLimiter>,
    claims: Claims,
    req: Request,
    next: Next,
) -> Response {
    match limiter.check(&claims.sub) {
        Ok(()) => next.run(req).await,
        Err(retry_after) => too_many_requests_after(retry_after),
    }
}

/// How many sign-ins one account may attempt per window ([`SignInLimiter`]).
pub const SIGN_INS_PER_ACCOUNT: u32 = 30;

/// How many sign-ins the whole server takes per window ([`SignInLimiter`]): bounds the bcrypt
/// (cost 12) CPU a caller can burn by naming a new account on every attempt.
pub const SIGN_INS_OVERALL: u32 = 120;

/// The largest sign-in body read for its account name; a credential pair is far smaller.
const SIGN_IN_BODY_LIMIT: usize = 64 * 1024;

/// The bucket of a sign-in that names no account (an assertion exchange, a malformed body).
const UNNAMED_SIGN_IN: &str = "-";

/// The sign-in limit: each account named in a sign-in (`username` or `access_key`) has its own
/// budget, under one ceiling for the whole server. One shared bucket let one caller's burst, or
/// a crowd of CLI users on a shared plane, refuse everyone else's sign-in. The account, not the
/// address, is the key: behind the edge proxy every caller has the proxy's address. Failed
/// attempts per account are also bounded by the account lockout, which this does not replace.
#[derive(Clone)]
pub struct SignInLimiter {
    per_account: RateLimiter,
    overall: RateLimiter,
}

impl SignInLimiter {
    pub fn new(per_account: u32, overall: u32, window: Duration) -> Self {
        Self {
            per_account: RateLimiter::new(per_account, window),
            overall: RateLimiter::new(overall, window),
        }
    }

    /// [`SIGN_INS_PER_ACCOUNT`] and [`SIGN_INS_OVERALL`] a minute.
    pub fn per_minute() -> Self {
        Self::new(
            SIGN_INS_PER_ACCOUNT,
            SIGN_INS_OVERALL,
            Duration::from_secs(60),
        )
    }

    /// Records one sign-in for `account`; on refusal, how long until a retry can succeed. The
    /// account's own budget is checked first, so one account over it spends nothing of the
    /// ceiling.
    fn check(&self, account: &str) -> Result<(), Duration> {
        self.per_account.check(account)?;
        self.overall.check("overall")
    }
}

/// The account a sign-in body names, case-folded so spelling an account differently does not
/// buy it another budget. `None` when the body names none.
fn sign_in_account(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    ["username", "access_key"]
        .iter()
        .find_map(|field| value.get(field)?.as_str())
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty())
}

/// Rate-limit sign-ins ([`SignInLimiter`]). Reads the body for the account it names, then hands
/// it on unchanged.
pub async fn limit_sign_ins(
    State(limiter): State<SignInLimiter>,
    req: Request,
    next: Next,
) -> Response {
    let (parts, body) = req.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, SIGN_IN_BODY_LIMIT).await else {
        return (StatusCode::PAYLOAD_TOO_LARGE, "sign-in body too large").into_response();
    };
    let account = sign_in_account(&bytes);
    match limiter.check(account.as_deref().unwrap_or(UNNAMED_SIGN_IN)) {
        Ok(()) => {
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                .await
        }
        Err(retry_after) => too_many_requests_after(retry_after),
    }
}

/// Rate-limit a route with no authenticated identity yet (e.g. initialize-admin) against
/// one shared, global bucket. Cruder than per-caller limiting — there's no
/// caller identity to key on before credentials are verified, and this
/// process doesn't see the real client IP without reverse-proxy trust
/// configuration — but it bounds worst-case bcrypt-cost-12 CPU burn from a
/// single runaway loop, which is the concern in this threat model
/// (self-hosted single-org PaaS, not an internet-facing multi-tenant login).
pub async fn limit_globally(
    State(limiter): State<RateLimiter>,
    req: Request,
    next: Next,
) -> Response {
    match limiter.check("global") {
        Ok(()) => next.run(req).await,
        Err(retry_after) => too_many_requests_after(retry_after),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_up_to_the_limit_then_rejects() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(limiter.allow("a"));
        assert!(limiter.allow("a"));
        assert!(limiter.allow("a"));
        assert!(
            !limiter.allow("a"),
            "4th request in the window must be rejected"
        );
    }

    #[test]
    fn keys_are_independent() {
        let limiter = RateLimiter::new(1, Duration::from_secs(60));
        assert!(limiter.allow("a"));
        assert!(
            limiter.allow("b"),
            "a different key must have its own budget"
        );
        assert!(!limiter.allow("a"));
    }

    #[test]
    fn weighted_cost_is_all_or_nothing_and_reports_the_reset() {
        let limiter = RateLimiter::new(10, Duration::from_secs(60));
        assert!(limiter.try_consume("a", 6).is_ok());
        let retry_after = limiter.try_consume("a", 5).unwrap_err();
        assert!(retry_after <= Duration::from_secs(60) && retry_after > Duration::from_secs(55));
        assert!(
            limiter.try_consume("a", 4).is_ok(),
            "a rejected cost must not be recorded"
        );
        assert!(limiter.try_consume("a", 1).is_err());
    }

    #[test]
    fn cost_above_the_limit_is_charged_as_the_limit() {
        let limiter = RateLimiter::new(3, Duration::from_secs(60));
        assert!(limiter.try_consume("a", 100).is_ok());
        assert!(limiter.try_consume("a", 1).is_err());
    }

    #[test]
    fn a_refusal_names_the_time_left_in_the_window() {
        let window = Duration::from_secs(60);
        let limiter = RateLimiter::new(1, window);
        assert_eq!(limiter.check("a"), Ok(()));
        std::thread::sleep(Duration::from_millis(20));
        let wait = limiter.check("a").expect_err("over the limit");
        assert!(wait <= window - Duration::from_millis(20), "{wait:?}");
        assert!(wait > window - Duration::from_secs(5), "{wait:?}");
    }

    #[test]
    fn a_raised_limit_applies_to_the_window_already_open() {
        let limiter = RateLimiter::new(1, Duration::from_secs(60));
        assert_eq!(limiter.check_with_limit("a", 1), Ok(()));
        assert!(limiter.check_with_limit("a", 1).is_err());
        assert_eq!(limiter.check_with_limit("a", 2), Ok(()));
        assert!(limiter.check_with_limit("a", 2).is_err());
    }

    #[tokio::test]
    async fn a_global_refusal_carries_retry_after() {
        use axum::body::Body;
        use axum::routing::get;
        use tower::ServiceExt;

        let limiter = RateLimiter::new(1, Duration::from_secs(60));
        let app = axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(
                limiter,
                limit_globally,
            ));
        let call = || {
            app.clone()
                .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        };

        assert_eq!(call().await.unwrap().status(), StatusCode::OK);
        let refused = call().await.unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        let seconds: u64 = refused
            .headers()
            .get(axum::http::header::RETRY_AFTER)
            .expect("a 429 must say when to retry")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&seconds), "{seconds}");
    }

    #[test]
    fn resets_after_the_window_elapses() {
        let limiter = RateLimiter::new(1, Duration::from_millis(20));
        assert!(limiter.allow("a"));
        assert!(!limiter.allow("a"));
        std::thread::sleep(Duration::from_millis(30));
        assert!(limiter.allow("a"), "a new window must reset the budget");
    }

    #[test]
    fn a_sign_in_names_its_account_case_folded() {
        let named = |body: serde_json::Value| sign_in_account(body.to_string().as_bytes());
        assert_eq!(
            named(serde_json::json!({"username": " Alice ", "password": "x"})).as_deref(),
            Some("alice")
        );
        assert_eq!(
            named(serde_json::json!({"access_key": "AK1", "access_secret": "x"})).as_deref(),
            Some("ak1")
        );
        assert_eq!(named(serde_json::json!({"assertion": "jwt"})), None);
        assert_eq!(named(serde_json::json!({"username": "  "})), None);
        assert_eq!(sign_in_account(b"not json"), None);
    }

    #[test]
    fn each_account_has_its_own_sign_in_budget_under_one_ceiling() {
        let limiter = SignInLimiter::new(2, 3, Duration::from_secs(60));
        assert_eq!(limiter.check("alice"), Ok(()));
        assert_eq!(limiter.check("alice"), Ok(()));
        assert!(limiter.check("alice").is_err(), "alice is over her budget");

        assert_eq!(limiter.check("bob"), Ok(()), "alice's burst leaves bob his");
        assert!(
            limiter.check("carol").is_err(),
            "the ceiling counts every account: alice's two and bob's one"
        );
    }

    #[tokio::test]
    async fn the_sign_in_limit_hands_the_body_on_unchanged() {
        use axum::body::Body;
        use axum::routing::post;
        use tower::ServiceExt;

        let app = axum::Router::new()
            .route("/", post(|body: String| async move { body }))
            .layer(axum::middleware::from_fn_with_state(
                SignInLimiter::new(1, 10, Duration::from_secs(60)),
                limit_sign_ins,
            ));
        let sign_in = |username: &str| {
            let body = serde_json::json!({"username": username, "password": "pw"}).to_string();
            app.clone().oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/")
                    .body(Body::from(body))
                    .unwrap(),
            )
        };

        let first = sign_in("alice").await.unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let echoed = axum::body::to_bytes(first.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&echoed).unwrap()["username"],
            "alice"
        );
        let refused = sign_in("ALICE").await.unwrap();
        assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            refused
                .headers()
                .contains_key(axum::http::header::RETRY_AFTER)
        );
        assert_eq!(sign_in("bob").await.unwrap().status(), StatusCode::OK);
    }
}
