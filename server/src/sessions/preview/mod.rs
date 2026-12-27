//! App previews: a dev server an agent starts in its session's sandbox (Vite on 5173, Next on
//! 3000, ...), shown to the session's owner in a browser.
//!
//! The rule: the previewed app is code an agent wrote, so it never runs on the dashboard's
//! origin. Each preview is an origin of its own, `<session>-<port>.<PREVIEW_BASE_DOMAIN>`
//! ([`site`]): a host the dashboard's (host-only) cookie never reaches, that the dashboard trusts
//! with nothing (CORS, cross-origin writes, sign-in hand-off), and that serves nothing but the
//! preview: [`route_preview_hosts`] answers every request for a host on the preview domain
//! before any route is matched, so no API route, page or asset of the dashboard is reachable
//! there.
//!
//! Getting in ([`pass`]): `POST /api/sessions/{id}/preview/{port}` (owner-only) answers the
//! preview's entry URL, `/__nasiko_preview/enter?t=<ticket>`, the ticket good for 60 s and once.
//! Opening it trades the ticket for a host-only cookie (8 h) bound to the user, session and port,
//! then redirects to `/`. Every other request needs that cookie; the user must still own the
//! session and its sandbox must be running (a suspended one is not woken), and the request goes
//! to the sandbox's shim, `/preview/{port}/...`, with the shim's bearer ([`proxy`]). A preview
//! request counts as activity on the session, and so does an upgraded connection (a dev server's hot
//! reload) for as long as it is open, up to 8 h ([`repeat_for`]), so a session being previewed is
//! not suspended.

mod pass;
mod proxy;
mod site;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use nasiko_config::{Config, PreviewDomain};
use tower::ServiceExt;
use uuid::Uuid;

use self::pass::{Grantee, PassKey};
use self::site::Site;
use super::files::{self, Unreachable};
use super::model::{SessionRow, SessionStore};
use crate::state::AppState;

/// The one path on a preview host that is the platform's: it trades a ticket for the pass.
const ENTER_PATH: &str = "/__nasiko_preview/enter";
/// The pass cookie over HTTPS: the `__Host-` prefix keeps the app from setting one with a domain
/// or path of its own.
const SECURE_PASS_COOKIE: &str = "__Host-nasiko_preview";
/// The pass cookie over plain HTTP (a local `*.localhost` preview), where `__Host-` cannot be.
const PLAIN_PASS_COOKIE: &str = "nasiko_preview";
/// Where a spent ticket's one-time id is recorded.
const SPENT_TICKET_KEY_PREFIX: &str = "nasiko:preview:ticket:";

/// How long an open upgraded connection counts as use of the session: as long as a pass, so a
/// forgotten tab does not keep a sandbox up forever.
const OPEN_CONNECTION_COUNTS_FOR: Duration =
    Duration::from_secs(pass::PASS_TTL_SECS.unsigned_abs());

const OPEN_FROM_NASIKO: &str = "Open the preview from Nasiko.";
const NO_SUCH_PREVIEW: &str = "There is no such preview.";
const SANDBOX_SUSPENDED: &str =
    "The session's sandbox is suspended. Wake the session in Nasiko, then reload this page.";
const SANDBOX_UNREACHABLE: &str = "The session's sandbox could not be reached.";
const OPEN_FAILED: &str = "The preview could not be opened. Open it from Nasiko again.";

/// The preview domain, when previews are on: `PREVIEW_BASE_DOMAIN` is set, and so is the secret
/// their credentials are signed with (`AGENT_JWT_SECRET`).
pub(crate) fn enabled_domain(config: &Config) -> Option<&PreviewDomain> {
    config
        .preview_base_domain
        .as_ref()
        .filter(|_| !config.agent_jwt_secret.trim().is_empty())
}

/// A preview someone is opening: whose, of which session, on which port.
pub(crate) struct Opening<'a> {
    pub(crate) user: Uuid,
    pub(crate) row: &'a SessionRow,
    pub(crate) port: u16,
}

/// The URL that opens a preview: its host's entry path with a fresh ticket. `None` when
/// previews are off.
pub(crate) fn entry_url(config: &Config, opening: &Opening<'_>) -> Option<String> {
    let domain = enabled_domain(config)?;
    let key = PassKey::derive(&config.agent_jwt_secret)?;
    let site = Site {
        sandbox: opening.row.sandbox_uuid(),
        port: opening.port,
    };
    let grantee = Grantee {
        user: opening.user,
        session: opening.row.session_id.clone(),
        sandbox: site.sandbox,
        port: site.port,
    };
    let ticket = pass::issue_ticket(&key, grantee, Utc::now().timestamp())?;
    Some(format!("{}{ENTER_PATH}?t={ticket}", site.origin(domain)))
}

/// `app`, except that a request for a host on the preview domain is answered by the preview
/// alone, before any of `app`'s routes or layers sees it. Unchanged while previews are off.
///
/// Apply it to the finished app, last (each edition's composition root does): a route merged or
/// a layer added to the result afterwards is outside it, and a layer added afterwards would run
/// before the app's routing, without the `MatchedPath` it may read.
pub fn route_preview_hosts(app: Router, state: &AppState) -> Router {
    let Some(domain) = state.config.preview_base_domain.clone() else {
        return app;
    };
    let hosts = PreviewHosts(Arc::new(Hosts {
        key: PassKey::derive(&state.config.agent_jwt_secret)
            .filter(|_| enabled_domain(&state.config).is_some()),
        http: proxy::client_builder()
            .build()
            .expect("failed to build the preview client"),
        state: state.clone(),
        domain,
    }));
    Router::new().fallback(move |request: Request| {
        let (app, hosts) = (app.clone(), hosts.clone());
        async move {
            if hosts.claims(&request) {
                return hosts.serve(request).await;
            }
            match app.oneshot(request).await {
                Ok(response) => response,
                Err(never) => match never {},
            }
        }
    })
}

#[derive(Clone)]
struct PreviewHosts(Arc<Hosts>);

struct Hosts {
    state: AppState,
    domain: PreviewDomain,
    /// `None` while `AGENT_JWT_SECRET` is unset: the hosts are still the preview's, and serve
    /// nothing.
    key: Option<PassKey>,
    /// The client every preview request goes out on ([`proxy::client_builder`]).
    http: reqwest::Client,
}

impl PreviewHosts {
    /// Whether the request is for a host on the preview domain, whatever its port.
    fn claims(&self, request: &Request) -> bool {
        site::authority_of(request)
            .is_some_and(|authority| self.0.domain.covers_host(site::host_of(authority)))
    }

    async fn serve(&self, request: Request) -> Response {
        let authority = site::authority_of(&request).unwrap_or_default().to_owned();
        let (Some(site), Some(key)) = (Site::of(&self.0.domain, &authority), &self.0.key) else {
            return page(StatusCode::NOT_FOUND, NO_SUCH_PREVIEW);
        };
        if request.uri().path() == ENTER_PATH {
            return self.enter(key, site, request.uri()).await;
        }
        let Some(grantee) = self.pass_of(key, site, &request) else {
            return page(StatusCode::UNAUTHORIZED, OPEN_FROM_NASIKO);
        };
        self.relay(&grantee, site, site::host_of(&authority), request)
            .await
    }

    /// `/__nasiko_preview/enter?t=`: a valid, unspent ticket for this site sets the pass cookie
    /// and sends the browser to the app's `/`.
    async fn enter(&self, key: &PassKey, site: Site, uri: &axum::http::Uri) -> Response {
        let now = Utc::now().timestamp();
        let opened = ticket_param(uri)
            .and_then(|ticket| pass::open_ticket(key, ticket, now))
            .filter(|(grantee, _)| grantee.is_for(&site));
        let Some((grantee, nonce)) = opened else {
            return page(StatusCode::UNAUTHORIZED, OPEN_FROM_NASIKO);
        };
        match self.spend(&nonce).await {
            Ok(true) => {}
            Ok(false) => return page(StatusCode::UNAUTHORIZED, OPEN_FROM_NASIKO),
            Err(e) => {
                tracing::warn!(error = %e, "could not record a preview ticket as spent; refused");
                return page(StatusCode::SERVICE_UNAVAILABLE, OPEN_FAILED);
            }
        }
        let Some(cookie) = pass::issue_pass(key, grantee, now).and_then(|p| self.pass_cookie(&p))
        else {
            return page(StatusCode::INTERNAL_SERVER_ERROR, OPEN_FAILED);
        };
        (
            StatusCode::FOUND,
            [
                (header::LOCATION, HeaderValue::from_static("/")),
                (header::SET_COOKIE, cookie),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
                (
                    header::REFERRER_POLICY,
                    HeaderValue::from_static("no-referrer"),
                ),
            ],
        )
            .into_response()
    }

    /// Records the ticket's one-time id: `true` the first time, `false` once it was spent.
    async fn spend(&self, nonce: &str) -> redis::RedisResult<bool> {
        let mut redis = self.0.state.redis.connection().await?;
        let set: Option<String> = redis::cmd("SET")
            .arg(format!("{SPENT_TICKET_KEY_PREFIX}{nonce}"))
            .arg("1")
            .arg("NX")
            .arg("EX")
            .arg(2 * pass::TICKET_TTL_SECS)
            .query_async(&mut redis)
            .await?;
        Ok(set.is_some())
    }

    /// The pass cookie's name: `__Host-` prefixed where the preview is served over HTTPS.
    fn cookie_name(&self) -> &'static str {
        if self.0.domain.is_https() {
            SECURE_PASS_COOKIE
        } else {
            PLAIN_PASS_COOKIE
        }
    }

    /// `Set-Cookie` for `pass`: host-only, every path, `HttpOnly`, `SameSite=Lax`, and `Secure`
    /// over HTTPS.
    fn pass_cookie(&self, pass: &str) -> Option<HeaderValue> {
        let secure = if self.0.domain.is_https() {
            "; Secure"
        } else {
            ""
        };
        HeaderValue::from_str(&format!(
            "{}={pass}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax{secure}",
            self.cookie_name(),
            pass::PASS_TTL_SECS
        ))
        .ok()
    }

    /// The grantee of a valid pass for `site` among the request's cookies.
    fn pass_of(&self, key: &PassKey, site: Site, request: &Request) -> Option<Grantee> {
        let now = Utc::now().timestamp();
        let name = self.cookie_name();
        request
            .headers()
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .filter_map(|pair| pair.trim().split_once('='))
            .filter(|(cookie, _)| *cookie == name)
            .filter_map(|(_, pass)| pass::open_pass(key, pass, now))
            .find(|grantee| grantee.is_for(&site))
    }

    /// The request, sent on to the session's shim once the grantee still owns the session and
    /// its sandbox runs.
    async fn relay(&self, grantee: &Grantee, site: Site, host: &str, request: Request) -> Response {
        let state = &self.0.state;
        let row = match SessionStore::new(state.db.clone())
            .get(&grantee.session)
            .await
        {
            Ok(Some(row)) if row.user_id == grantee.user && row.sandbox_uuid() == site.sandbox => {
                row
            }
            Ok(_) => return page(StatusCode::NOT_FOUND, NO_SUCH_PREVIEW),
            Err(e) => {
                tracing::error!(error = %e, "could not read a previewed session");
                return page(StatusCode::INTERNAL_SERVER_ERROR, SANDBOX_UNREACHABLE);
            }
        };
        let shim = match files::running_shim(state, &row).await {
            Ok(shim) => shim,
            Err(Unreachable::NotRunning) => return page(StatusCode::CONFLICT, SANDBOX_SUSPENDED),
            Err(Unreachable::Failed(cause)) => {
                tracing::warn!(session_id = %row.session_id, %cause, "could not reach a previewed session's sandbox");
                return page(StatusCode::BAD_GATEWAY, SANDBOX_UNREACHABLE);
            }
        };
        super::routes::record_file_activity(state, &row.session_id).await;
        proxy::Forward {
            http: &self.0.http,
            shim: &shim,
            site,
            host,
            pass_cookie: self.cookie_name(),
            while_open: Box::pin(self.clone().record_open_connection(row.session_id)),
        }
        .send(request)
        .await
    }

    /// Keeps recording activity on the session, for an upgraded connection to run while it is open.
    async fn record_open_connection(self, session_id: String) {
        let state = &self.0.state;
        let period = super::routes::file_activity_period(&state.config);
        repeat_for(OPEN_CONNECTION_COUNTS_FOR, period, || {
            super::routes::record_file_activity(state, &session_id)
        })
        .await;
    }
}

/// Runs `action` once every `period`, first after one, until `limit` has passed. The wait starts
/// when the last run is over, so a stamp throttled to one a period is due again at each.
async fn repeat_for<F: Future<Output = ()>>(
    limit: Duration,
    period: Duration,
    action: impl Fn() -> F,
) {
    let repeat = async {
        loop {
            tokio::time::sleep(period).await;
            action().await;
        }
    };
    // Running out of time is how this ends.
    let _: Result<(), _> = tokio::time::timeout(limit, repeat).await;
}

/// The entry URL's ticket: base64url and a dot, so it needs no decoding.
fn ticket_param(uri: &axum::http::Uri) -> Option<&str> {
    uri.query()?
        .split('&')
        .find_map(|pair| pair.strip_prefix("t="))
}

/// A page of the platform's own on a preview host: one line, never cached, never indexed, and
/// allowed nothing.
fn page(status: StatusCode, message: &'static str) -> Response {
    let body =
        format!("<!doctype html><meta charset=\"utf-8\"><title>Preview</title><p>{message}</p>\n");
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::CONTENT_SECURITY_POLICY, "default-src 'none'"),
            (header::HeaderName::from_static("x-robots-tag"), "noindex"),
        ],
        body,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn an_open_connection_is_recorded_every_period_until_the_limit() {
        let recorded = Cell::new(0);
        let started = tokio::time::Instant::now();
        repeat_for(
            Duration::from_secs(210),
            Duration::from_secs(60),
            || async {
                recorded.set(recorded.get() + 1);
            },
        )
        .await;
        assert_eq!(recorded.get(), 3);
        assert_eq!(started.elapsed().as_secs(), 210);
    }
}
