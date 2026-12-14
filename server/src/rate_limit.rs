//! Fixed-window rate limiting, counted in Redis so every server replica draws on one budget.
//!
//! Gateway removal (see `docs/ROUTER_MIGRATION.md`) left this server with no
//! rate limiting anywhere, on any route — including `/api/orchestrator/a2a`
//! (LLM cost), `/v2/*` (OCI storage cost), and `/api/auth/login` (auth-bypass
//! brute force / bcrypt-cost-12 CPU exhaustion). Each limiter is a fixed-window
//! counter per key: the window opens at a key's first request and its budget
//! resets when the window closes.
//!
//! Counted in one process, each of N replicas behind a load balancer would grant
//! the full budget, so a 30/min login limit would be 30N/min. The counts therefore
//! live in Redis (one atomic script per check, key `nasiko:rl:{group}:{key}` expiring
//! with the window, so a refusal's `Retry-After` is the key's remaining TTL). When
//! Redis cannot answer, a check is counted in this process instead and the outage
//! is logged: the limit degrades to per replica rather than failing open or
//! refusing every request (login included) while Redis is down.

use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use dashmap::DashMap;
use nasiko_redis::SharedRedis;

use crate::auth::Claims;

/// How long a check waits for Redis before counting in this process instead. Redis answers in
/// well under a millisecond; an unreachable or hung one must not hold every limited request for
/// the shared connection's own (seconds-long) timeouts.
const REDIS_BUDGET: Duration = Duration::from_millis(250);
/// At most one "Redis unavailable" warning per this long, however many checks fall back.
const OUTAGE_WARNING_INTERVAL_SECS: u64 = 60;

/// Atomically charges `ARGV[1]` units to `KEYS[1]` against a limit of `ARGV[2]` in a window of
/// `ARGV[3]` ms. Returns `-1` when admitted, otherwise the milliseconds until the window closes.
/// All or nothing: a refused charge records nothing. The first charge of a window sets its
/// expiry, so the window opens at the key's first request, as in the in-process count.
static CHARGE: LazyLock<redis::Script> = LazyLock::new(|| {
    redis::Script::new(
        r"
        local cost = tonumber(ARGV[1])
        local count = tonumber(redis.call('GET', KEYS[1]) or '0')
        if count + cost > tonumber(ARGV[2]) then
            local ttl = redis.call('PTTL', KEYS[1])
            if ttl < 0 then
                redis.call('PEXPIRE', KEYS[1], ARGV[3])
                ttl = tonumber(ARGV[3])
            end
            return ttl
        end
        if redis.call('INCRBY', KEYS[1], cost) == cost then
            redis.call('PEXPIRE', KEYS[1], ARGV[3])
        end
        return -1
        ",
    )
});

/// Where a [`RateLimiter`] keeps its counts.
#[derive(Clone)]
pub enum RateLimitStore {
    /// In Redis, shared by every replica; counted in-process while Redis cannot answer.
    Redis(SharedRedis),
    /// In this process only: for tests, and anything that runs without Redis.
    Local,
}

/// A limiter's in-process counts: when each key's window opened, and what it has been charged.
type Buckets = Arc<DashMap<String, (Instant, u32)>>;

#[derive(Clone)]
pub struct RateLimiter {
    store: RateLimitStore,
    /// Names this limiter's keys in Redis, so two limiters keyed on the same caller keep
    /// separate counts.
    group: &'static str,
    /// The in-process counts: the whole count under [`RateLimitStore::Local`], the fallback
    /// while Redis cannot answer under [`RateLimitStore::Redis`].
    buckets: Buckets,
    limit: u32,
    window: Duration,
}

impl RateLimiter {
    /// `group` must be unique among the server's limiters: it is what keeps their counts apart.
    pub fn new(store: &RateLimitStore, group: &'static str, limit: u32, window: Duration) -> Self {
        Self {
            store: store.clone(),
            group,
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
    pub async fn allow(&self, key: &str) -> bool {
        self.try_consume(key, 1).await.is_ok()
    }

    /// [`allow`](Self::allow), saying on refusal how long remains until
    /// `key`'s window resets, which is when a retry can first succeed.
    pub(crate) async fn check(&self, key: &str) -> Result<(), Duration> {
        self.check_with_limit(key, self.limit).await
    }

    /// [`check`](Self::check) against `limit` instead of the one the limiter was built with, for
    /// a caller whose budget changes while its window is open (it is compared with the count so
    /// far, which is kept).
    pub(crate) async fn check_with_limit(&self, key: &str, limit: u32) -> Result<(), Duration> {
        self.charge(key, 1, limit).await
    }

    /// Records `cost` units for `key` at once — for a route whose expense is
    /// the items in a request rather than the request itself. All or nothing:
    /// when the current window cannot take them, nothing is recorded and the
    /// error is how long until the window resets.
    ///
    /// A cost above the whole limit is charged as the limit, so a request the
    /// route accepts can always get through on an empty window.
    pub async fn try_consume(&self, key: &str, cost: u32) -> Result<(), Duration> {
        self.charge(key, cost.min(self.limit), self.limit).await
    }

    async fn charge(&self, key: &str, cost: u32, limit: u32) -> Result<(), Duration> {
        let RateLimitStore::Redis(redis) = &self.store else {
            return self.charge_locally(key, cost, limit);
        };
        match self.charge_in_redis(redis, key, cost, limit).await {
            Ok(outcome) => outcome,
            Err(reason) => {
                warn_counting_locally(self.group, &reason);
                self.charge_locally(key, cost, limit)
            }
        }
    }

    /// The outer `Err` is Redis failing to answer; the inner result is its verdict.
    async fn charge_in_redis(
        &self,
        redis: &SharedRedis,
        key: &str,
        cost: u32,
        limit: u32,
    ) -> Result<Result<(), Duration>, String> {
        let window_ms = u64::try_from(self.window.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        let call = async {
            let mut connection = redis.connection().await?;
            CHARGE
                .key(format!("nasiko:rl:{}:{key}", self.group))
                .arg(cost)
                .arg(limit)
                .arg(window_ms)
                .invoke_async::<i64>(&mut connection)
                .await
        };
        let wait_ms = tokio::time::timeout(REDIS_BUDGET, call)
            .await
            .map_err(|_| format!("no answer within {REDIS_BUDGET:?}"))?
            .map_err(|e| e.to_string())?;
        Ok(match u64::try_from(wait_ms) {
            Ok(wait_ms) => Err(Duration::from_millis(wait_ms)),
            Err(_) => Ok(()),
        })
    }

    fn charge_locally(&self, key: &str, cost: u32, limit: u32) -> Result<(), Duration> {
        let now = Instant::now();
        let mut entry = self.buckets.entry(key.to_owned()).or_insert((now, 0));
        let elapsed = now.duration_since(entry.0);
        if elapsed > self.window {
            *entry = (now, cost);
            Ok(())
        } else if entry.1.saturating_add(cost) <= limit {
            // Saturating, so a charge against `u32::MAX` (a count kept without a limit) cannot
            // overflow.
            entry.1 = entry.1.saturating_add(cost);
            Ok(())
        } else {
            Err(self.window.saturating_sub(elapsed))
        }
    }

    /// Drops every key whose window has closed; its next request starts a fresh one anyway. For
    /// a limiter keyed on names a caller chooses, which would otherwise keep one entry per name
    /// for the life of the process.
    fn forget_closed_windows(&self) {
        let now = Instant::now();
        self.buckets
            .retain(|_, (started, _)| now.duration_since(*started) <= self.window);
    }
}

/// The in-process counts of [`charge_with_limit`], one set per group. That function builds no
/// limiter of its own to keep them in, so they live here, for the life of the process, under
/// [`RateLimitStore::Local`] and as the fallback while Redis cannot answer. Keyed by callers'
/// ids, so bounded by how many callers there are.
static GROUP_BUCKETS: LazyLock<DashMap<&'static str, Buckets>> = LazyLock::new(DashMap::new);

/// Charges `cost` units to `key` in `group`'s `window` against `limit`, for a caller whose limit
/// differs per key (a [`RateLimiter`] has one). All or nothing, counted as every limiter is:
/// in Redis, and in this process while Redis cannot answer. A `cost` of `0` charges nothing and
/// asks whether the window is already over `limit`. On refusal, the error is how long until the
/// window closes. `group` must be unique among the server's limiters, as for [`RateLimiter::new`].
pub async fn charge_with_limit(
    store: &RateLimitStore,
    group: &'static str,
    key: &str,
    cost: u32,
    limit: u32,
    window: Duration,
) -> Result<(), Duration> {
    let buckets = GROUP_BUCKETS.entry(group).or_default().clone();
    RateLimiter {
        store: store.clone(),
        group,
        buckets,
        limit,
        window,
    }
    .charge(key, cost, limit)
    .await
}

/// Logs that checks are being counted per replica, at most once per
/// [`OUTAGE_WARNING_INTERVAL_SECS`] for the whole process, since during an outage every limited
/// request lands here.
fn warn_counting_locally(group: &str, reason: &str) {
    static LAST_WARNED_SECS: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let last = LAST_WARNED_SECS.load(Ordering::Relaxed);
    if now.saturating_sub(last) >= OUTAGE_WARNING_INTERVAL_SECS
        && LAST_WARNED_SECS
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            group,
            reason,
            "rate limit: Redis unavailable, counting in this replica only until it answers"
        );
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
    match limiter.check(&claims.sub).await {
        Ok(()) => next.run(req).await,
        Err(retry_after) => too_many_requests_after(retry_after),
    }
}

/// How many sign-ins one account may attempt per window ([`SignInLimiter`]).
pub const SIGN_INS_PER_ACCOUNT: u32 = 30;

/// How many sign-ins the whole server takes per window ([`SignInLimiter`]): a backstop against a
/// flood of lookups from a caller naming a new account on every attempt. Kept high, because any
/// caller can fill it and refuse everyone: an unknown name costs no bcrypt (the lookup fails
/// first), and a real account locks after a few failures, so the bcrypt (cost 12) CPU is bounded
/// per account by the lockout, not by this.
pub const SIGN_INS_OVERALL: u32 = 600;

/// The largest sign-in body read for its account name; a credential pair is far smaller.
const SIGN_IN_BODY_LIMIT: usize = 64 * 1024;

/// The longest account name a bucket is keyed on; a longer name is cut to it, so a caller cannot
/// make the limiter hold a large key per request.
const SIGN_IN_ACCOUNT_MAX_CHARS: usize = 256;

/// The sign-in limit: each account named in a sign-in (`username` or `access_key`) has its own
/// budget, under one ceiling for the whole server. One shared bucket let one caller's burst, or
/// a crowd of CLI users on a shared plane, refuse everyone else's sign-in. The account, not the
/// address, is the key: behind the edge proxy every caller has the proxy's address. Failed
/// attempts per account are also bounded by the account lockout, which this does not replace.
#[derive(Clone)]
pub struct SignInLimiter {
    per_account: RateLimiter,
    overall: RateLimiter,
    /// When `per_account` last dropped its closed windows (once a window at most).
    last_forget: Arc<std::sync::Mutex<Instant>>,
}

impl SignInLimiter {
    pub fn new(store: &RateLimitStore, per_account: u32, overall: u32, window: Duration) -> Self {
        Self {
            per_account: RateLimiter::new(store, "sign-in-account", per_account, window),
            overall: RateLimiter::new(store, "sign-in-overall", overall, window),
            last_forget: Arc::new(std::sync::Mutex::new(Instant::now())),
        }
    }

    /// [`SIGN_INS_PER_ACCOUNT`] and [`SIGN_INS_OVERALL`] a minute.
    pub fn per_minute(store: &RateLimitStore) -> Self {
        Self::new(
            store,
            SIGN_INS_PER_ACCOUNT,
            SIGN_INS_OVERALL,
            Duration::from_secs(60),
        )
    }

    /// Records one sign-in for `account`; on refusal, how long until a retry can succeed. The
    /// account's own budget is checked first, so one account over it spends nothing of the
    /// ceiling.
    async fn check(&self, account: &str) -> Result<(), Duration> {
        self.forget_closed_windows();
        self.per_account.check(account).await?;
        self.overall.check("overall").await
    }

    /// Every sign-in names its own account, so without this the in-process counts (all of them
    /// without Redis, the fallback while Redis cannot answer) would keep one entry for every name
    /// ever tried. Redis expires its keys with their window.
    fn forget_closed_windows(&self) {
        let Ok(mut last) = self.last_forget.try_lock() else {
            return;
        };
        if last.elapsed() > self.per_account.window {
            self.per_account.forget_closed_windows();
            *last = Instant::now();
        }
    }
}

/// The account a sign-in body names, case-folded so spelling an account differently does not
/// buy it another budget. `None` when the body names none. Picks the field the login handler
/// authenticates: `username` when it comes with a `password`, else `access_key` when it comes
/// with an `access_secret` (`LoginRequest`'s untagged order), so a body cannot name one account
/// to the limiter and sign in as another.
fn sign_in_account(body: &[u8]) -> Option<String> {
    let value: serde_json::Value = serde_json::from_slice(body).ok()?;
    let paired = |name: &str, secret: &str| {
        value.get(secret)?.as_str()?;
        value.get(name)?.as_str()
    };
    paired("username", "password")
        .or_else(|| paired("access_key", "access_secret"))
        .map(|name| {
            name.trim()
                .to_lowercase()
                .chars()
                .take(SIGN_IN_ACCOUNT_MAX_CHARS)
                .collect::<String>()
        })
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
    // A sign-in naming no account (an assertion exchange, a malformed body) shares its route's
    // bucket, so malformed logins cannot spend the assertion exchanges' budget.
    let account = sign_in_account(&bytes).unwrap_or_else(|| format!("-{}", parts.uri.path()));
    match limiter.check(&account).await {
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
    match limiter.check("global").await {
        Ok(()) => next.run(req).await,
        Err(retry_after) => too_many_requests_after(retry_after),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(limit: u32, window: Duration) -> RateLimiter {
        RateLimiter::new(&RateLimitStore::Local, "test", limit, window)
    }

    #[tokio::test]
    async fn allows_up_to_the_limit_then_rejects() {
        let limiter = local(3, Duration::from_secs(60));
        assert!(limiter.allow("a").await);
        assert!(limiter.allow("a").await);
        assert!(limiter.allow("a").await);
        assert!(
            !limiter.allow("a").await,
            "4th request in the window must be rejected"
        );
    }

    #[tokio::test]
    async fn keys_are_independent() {
        let limiter = local(1, Duration::from_secs(60));
        assert!(limiter.allow("a").await);
        assert!(
            limiter.allow("b").await,
            "a different key must have its own budget"
        );
        assert!(!limiter.allow("a").await);
    }

    #[tokio::test]
    async fn weighted_cost_is_all_or_nothing_and_reports_the_reset() {
        let limiter = local(10, Duration::from_secs(60));
        assert!(limiter.try_consume("a", 6).await.is_ok());
        let retry_after = limiter.try_consume("a", 5).await.unwrap_err();
        assert!(retry_after <= Duration::from_secs(60) && retry_after > Duration::from_secs(55));
        assert!(
            limiter.try_consume("a", 4).await.is_ok(),
            "a rejected cost must not be recorded"
        );
        assert!(limiter.try_consume("a", 1).await.is_err());
    }

    #[tokio::test]
    async fn cost_above_the_limit_is_charged_as_the_limit() {
        let limiter = local(3, Duration::from_secs(60));
        assert!(limiter.try_consume("a", 100).await.is_ok());
        assert!(limiter.try_consume("a", 1).await.is_err());
    }

    #[tokio::test]
    async fn a_refusal_names_the_time_left_in_the_window() {
        let window = Duration::from_secs(60);
        let limiter = local(1, window);
        assert_eq!(limiter.check("a").await, Ok(()));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let wait = limiter.check("a").await.expect_err("over the limit");
        assert!(wait <= window - Duration::from_millis(20), "{wait:?}");
        assert!(wait > window - Duration::from_secs(5), "{wait:?}");
    }

    #[tokio::test]
    async fn a_raised_limit_applies_to_the_window_already_open() {
        let limiter = local(1, Duration::from_secs(60));
        assert_eq!(limiter.check_with_limit("a", 1).await, Ok(()));
        assert!(limiter.check_with_limit("a", 1).await.is_err());
        assert_eq!(limiter.check_with_limit("a", 2).await, Ok(()));
        assert!(limiter.check_with_limit("a", 2).await.is_err());
    }

    /// Nothing listens on port 1, so every check falls back to this process's count — which
    /// still enforces the limit rather than admitting everything.
    #[tokio::test]
    async fn without_redis_the_limit_is_counted_in_process() {
        let unreachable =
            SharedRedis::new(redis::Client::open("redis://127.0.0.1:1/").expect("valid url"));
        let limiter = RateLimiter::new(
            &RateLimitStore::Redis(unreachable),
            "test",
            2,
            Duration::from_secs(60),
        );
        assert!(limiter.allow("a").await);
        assert!(limiter.allow("a").await);
        assert!(!limiter.allow("a").await);
    }

    // These need a running Redis at REDIS_URL (default redis://127.0.0.1:6379). Run them with
    // `cargo test -p nasiko-server --lib rate_limit -- --include-ignored`.

    fn redis_store() -> RateLimitStore {
        let url = std::env::var("REDIS_URL").unwrap_or_else(|_| "redis://127.0.0.1:6379/".into());
        RateLimitStore::Redis(SharedRedis::new(
            redis::Client::open(url).expect("valid url"),
        ))
    }

    /// A key no earlier run has counted against.
    fn fresh_key() -> String {
        uuid::Uuid::new_v4().to_string()
    }

    #[tokio::test]
    #[ignore = "requires Redis"]
    async fn replicas_share_one_budget_through_redis() {
        let store = redis_store();
        let window = Duration::from_secs(60);
        let replica_a = RateLimiter::new(&store, "test-shared", 3, window);
        let replica_b = RateLimiter::new(&store, "test-shared", 3, window);
        let key = fresh_key();
        assert!(replica_a.allow(&key).await);
        assert!(replica_b.allow(&key).await);
        assert!(replica_a.allow(&key).await);
        let wait = replica_b.check(&key).await.expect_err("budget spent");
        assert!(
            wait <= window && wait > window - Duration::from_secs(5),
            "{wait:?}"
        );
    }

    #[tokio::test]
    #[ignore = "requires Redis"]
    async fn groups_keep_separate_counts_in_redis() {
        let store = redis_store();
        let login = RateLimiter::new(&store, "test-group-a", 1, Duration::from_secs(60));
        let other = RateLimiter::new(&store, "test-group-b", 1, Duration::from_secs(60));
        let key = fresh_key();
        assert!(login.allow(&key).await);
        assert!(other.allow(&key).await, "another group has its own count");
        assert!(!login.allow(&key).await);
    }

    #[tokio::test]
    #[ignore = "requires Redis"]
    async fn a_weighted_cost_in_redis_is_all_or_nothing() {
        let limiter = RateLimiter::new(&redis_store(), "test-cost", 10, Duration::from_secs(60));
        let key = fresh_key();
        assert!(limiter.try_consume(&key, 6).await.is_ok());
        assert!(limiter.try_consume(&key, 5).await.is_err());
        assert!(limiter.try_consume(&key, 4).await.is_ok());
        assert!(limiter.try_consume(&key, 1).await.is_err());
        assert_eq!(
            limiter.check_with_limit(&key, 11).await,
            Ok(()),
            "a raised limit applies to the open window"
        );
    }

    #[tokio::test]
    #[ignore = "requires Redis"]
    async fn a_redis_window_resets_when_it_expires() {
        let limiter = RateLimiter::new(&redis_store(), "test-reset", 1, Duration::from_millis(50));
        let key = fresh_key();
        assert!(limiter.allow(&key).await);
        assert!(!limiter.allow(&key).await);
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(limiter.allow(&key).await);
    }

    #[tokio::test]
    async fn a_global_refusal_carries_retry_after() {
        use axum::body::Body;
        use axum::routing::get;
        use tower::ServiceExt;

        let limiter = local(1, Duration::from_secs(60));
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

    #[tokio::test]
    async fn resets_after_the_window_elapses() {
        let limiter = local(1, Duration::from_millis(20));
        assert!(limiter.allow("a").await);
        assert!(!limiter.allow("a").await);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            limiter.allow("a").await,
            "a new window must reset the budget"
        );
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
        assert_eq!(
            named(serde_json::json!({"username": "  ", "password": "x"})),
            None
        );
        assert_eq!(
            named(serde_json::json!({
                "username": "decoy", "access_key": "AK1", "access_secret": "x"
            }))
            .as_deref(),
            Some("ak1"),
            "the handler signs in with the access key when the username has no password"
        );
        assert_eq!(
            named(serde_json::json!({"username": "a".repeat(10_000), "password": "x"}))
                .map(|name| name.len()),
            Some(SIGN_IN_ACCOUNT_MAX_CHARS)
        );
        assert_eq!(sign_in_account(b"not json"), None);
    }

    #[tokio::test]
    async fn each_account_has_its_own_sign_in_budget_under_one_ceiling() {
        let limiter = SignInLimiter::new(&RateLimitStore::Local, 2, 3, Duration::from_secs(60));
        assert_eq!(limiter.check("alice").await, Ok(()));
        assert_eq!(limiter.check("alice").await, Ok(()));
        assert!(
            limiter.check("alice").await.is_err(),
            "alice is over her budget"
        );

        assert_eq!(
            limiter.check("bob").await,
            Ok(()),
            "alice's burst leaves bob his"
        );
        assert!(
            limiter.check("carol").await.is_err(),
            "the ceiling counts every account: alice's two and bob's one"
        );
    }

    #[tokio::test]
    async fn closed_sign_in_windows_are_forgotten() {
        let limiter =
            SignInLimiter::new(&RateLimitStore::Local, 5, 1000, Duration::from_millis(10));
        for name in ["a", "b", "c"] {
            assert_eq!(limiter.check(name).await, Ok(()));
        }
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(limiter.check("d").await, Ok(()));
        assert_eq!(
            limiter.per_account.buckets.len(),
            1,
            "only d's window is open"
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
                SignInLimiter::new(&RateLimitStore::Local, 1, 10, Duration::from_secs(60)),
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
