//! A preview request on its way to the session sandbox's shim (`/preview/{port}/...` there,
//! `oss/harness-shim/src/preview.rs`), plain HTTP or an upgrade (a dev server's hot-reload
//! WebSocket), with the shim's bearer as its only credential.
//!
//! Out: the browser's request as sent, less its connection headers, its `Authorization` and the
//! preview's pass cookie. Back: the app's answer, less its connection headers and any cookie it
//! scopes wider than the preview's own host, marked `noindex`.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body::Body as _;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use super::site::Site;
use crate::sessions::files::ShimAddress;
use crate::sessions::handshake::with_transport_tls;

/// How long reaching the sandbox's shim may take. There is no deadline on the answer: an event
/// stream or a long poll is a normal one.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long closing both sides of an ended relay may take: a peer that stopped reading could hold
/// a TLS close back.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

/// Headers that describe one connection, not the message (RFC 9110 section 7.6.1), dropped on
/// each hop; an upgrade's `Connection` and `Upgrade` are put back where they belong.
const HOP_BY_HOP: [&str; 8] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
];

/// The client preview requests go out on: redirects are the browser's to follow, and bodies pass
/// as sent, never decompressed.
pub(super) fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
}

/// What runs beside an upgraded connection while it is open; the connection outlives it when it
/// ends first.
pub(super) type WhileOpen = Pin<Box<dyn Future<Output = ()> + Send>>;

/// One preview request's way to its shim.
pub(super) struct Forward<'a> {
    /// The shared preview client ([`client_builder`]).
    pub(super) http: &'a reqwest::Client,
    pub(super) shim: &'a ShimAddress,
    pub(super) site: Site,
    /// The preview host the browser asked for, without its port.
    pub(super) host: &'a str,
    /// The pass cookie's name, which is never sent on.
    pub(super) pass_cookie: &'a str,
    /// Never polled for a plain request.
    pub(super) while_open: WhileOpen,
}

impl Forward<'_> {
    /// Sends `request` to the shim and answers with what came back. An upgrade the app accepts
    /// is spliced through once both sides have switched.
    pub(super) async fn send(self, mut request: Request) -> Response {
        let Some(url) = self.shim_url(&request) else {
            return (StatusCode::BAD_REQUEST, "not a path the preview serves").into_response();
        };
        let http = match self.client() {
            Ok(http) => http,
            Err(cause) => return unreachable_shim(&cause),
        };
        let browser_side =
            upgrade_asked(request.headers()).then(|| hyper::upgrade::on(&mut request));
        let (parts, body) = request.into_parts();
        let mut outbound = self.shim.request(
            &http,
            parts.method,
            url,
            outbound_headers(&parts.headers, self.pass_cookie),
        );
        if browser_side.is_none() && body.size_hint().exact() != Some(0) {
            outbound = outbound.body(reqwest::Body::wrap_stream(body.into_data_stream()));
        }
        let answer = match outbound.send().await {
            Ok(answer) => answer,
            Err(cause) => return unreachable_shim(&cause),
        };
        self.answer(answer, browser_side)
    }

    /// The shim's URL for the request's path, when, with its dot segments resolved, it is still
    /// on this site's port: no path may reach another port, or the shim's own routes.
    fn shim_url(&self, request: &Request) -> Option<reqwest::Url> {
        let path_and_query = request.uri().path_and_query()?.as_str();
        let prefix = format!("preview/{}", self.site.port);
        let url = self.shim.url(&format!("{prefix}{path_and_query}"))?;
        url.path()
            .starts_with(&format!("/{prefix}/"))
            .then_some(url)
    }

    /// The preview client, or one that also carries the sandbox's TLS material.
    fn client(&self) -> Result<reqwest::Client, String> {
        match &self.shim.tls {
            None => Ok(self.http.clone()),
            Some(tls) => with_transport_tls(client_builder(), tls).map_err(|e| e.to_string()),
        }
    }

    /// The shim's answer as the browser gets it.
    fn answer(
        self,
        answer: reqwest::Response,
        browser_side: Option<hyper::upgrade::OnUpgrade>,
    ) -> Response {
        let status = answer.status();
        let switched_to = (status == StatusCode::SWITCHING_PROTOCOLS)
            .then(|| answer.headers().get(header::UPGRADE).cloned())
            .flatten();
        let headers = inbound_headers(answer.headers(), self.host, self.pass_cookie);
        let body = match (switched_to.is_some(), browser_side) {
            (true, Some(browser_side)) => {
                splice(browser_side, answer, self.while_open);
                Body::empty()
            }
            _ => Body::from_stream(answer.bytes_stream()),
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        *response.headers_mut() = headers;
        if let Some(protocol) = switched_to {
            mark_upgrade(response.headers_mut(), protocol);
        }
        response
    }
}

fn unreachable_shim(cause: &dyn std::fmt::Display) -> Response {
    tracing::debug!(%cause, "could not reach the session's shim for a preview");
    (
        StatusCode::BAD_GATEWAY,
        "the session's sandbox could not be reached",
    )
        .into_response()
}

/// The browser's headers as the shim gets them: no connection headers (an upgrade's put back),
/// no `Host` or `Authorization` (the request's own are set for the shim), and no pass cookie.
fn outbound_headers(browser: &HeaderMap, pass_cookie: &str) -> HeaderMap {
    let mut headers = browser.clone();
    let upgrade = upgrade_asked(browser)
        .then(|| browser.get(header::UPGRADE).cloned())
        .flatten();
    strip_hop_by_hop(&mut headers);
    headers.remove(header::HOST);
    headers.remove(header::AUTHORIZATION);
    headers.remove(header::COOKIE);
    if let Some(cookie) = cookies_without(browser, pass_cookie) {
        headers.insert(header::COOKIE, cookie);
    }
    if let Some(protocol) = upgrade {
        mark_upgrade(&mut headers, protocol);
    }
    headers
}

/// Every cookie the browser sent but those named `name`, as one `Cookie` header; `None` when
/// none is left.
fn cookies_without(headers: &HeaderMap, name: &str) -> Option<HeaderValue> {
    let kept: Vec<&str> = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .map(str::trim)
        .filter(|pair| !pair.is_empty() && cookie_name(pair) != name)
        .collect();
    if kept.is_empty() {
        return None;
    }
    HeaderValue::from_str(&kept.join("; ")).ok()
}

fn cookie_name(pair: &str) -> &str {
    pair.split_once('=').map_or(pair, |(name, _)| name).trim()
}

/// The shim's headers as the browser gets them: no connection headers, no cookie set for a wider
/// domain than `host` nor one named like the pass, and `X-Robots-Tag: noindex`.
fn inbound_headers(shim: &HeaderMap, host: &str, pass_cookie: &str) -> HeaderMap {
    let mut headers = shim.clone();
    strip_hop_by_hop(&mut headers);
    headers.remove(header::SET_COOKIE);
    for cookie in shim.get_all(header::SET_COOKIE) {
        let kept = cookie
            .to_str()
            .is_ok_and(|value| set_cookie_allowed(value, host, pass_cookie));
        if kept {
            headers.append(header::SET_COOKIE, cookie.clone());
        }
    }
    headers.insert(
        HeaderName::from_static("x-robots-tag"),
        HeaderValue::from_static("noindex"),
    );
    headers
}

/// Whether the app may set this cookie: not the pass's name, and no `Domain` but the preview's
/// own host (a wider one would reach other previews).
fn set_cookie_allowed(set_cookie: &str, host: &str, pass_cookie: &str) -> bool {
    let mut parts = set_cookie.split(';');
    let name = parts.next().map(cookie_name).unwrap_or_default();
    if name == pass_cookie {
        return false;
    }
    parts.all(|attribute| {
        let (key, value) = attribute.split_once('=').unwrap_or((attribute, ""));
        !key.trim().eq_ignore_ascii_case("domain")
            || value
                .trim()
                .trim_start_matches('.')
                .eq_ignore_ascii_case(host)
    })
}

/// Whether the request asks to switch protocols (`Connection: upgrade` with an `Upgrade`).
fn upgrade_asked(headers: &HeaderMap) -> bool {
    headers.contains_key(header::UPGRADE) && connection_tokens(headers).any(|t| t == "upgrade")
}

/// The lower-cased tokens of every `Connection` header.
fn connection_tokens(headers: &HeaderMap) -> impl Iterator<Item = String> + '_ {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(|token| token.trim().to_ascii_lowercase())
        .filter(|token| !token.is_empty())
}

/// Drops the hop-by-hop headers, `Upgrade` and any header the `Connection` header names.
fn strip_hop_by_hop(headers: &mut HeaderMap) {
    let named: Vec<String> = connection_tokens(headers).collect();
    for name in named.iter().map(String::as_str).chain(HOP_BY_HOP) {
        headers.remove(name);
    }
    headers.remove(header::UPGRADE);
}

/// Marks a message as a switch to `protocol`.
fn mark_upgrade(headers: &mut HeaderMap, protocol: HeaderValue) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, protocol);
}

/// Relays the browser's and the shim's upgraded connections ([`relay`]). Spawned: the browser's
/// side switches only once the `101` has been answered.
fn splice(browser: hyper::upgrade::OnUpgrade, shim: reqwest::Response, while_open: WhileOpen) {
    tokio::spawn(async move {
        let (browser, shim) = tokio::join!(browser, shim.upgrade());
        let (Ok(browser), Ok(shim)) = (browser, shim) else {
            tracing::debug!("a preview upgrade did not complete on both sides");
            return;
        };
        relay(TokioIo::new(browser), shim, while_open).await;
    });
}

/// Copies bytes both ways until either side ends, then closes both: one side left open by its peer
/// would keep the session in use. `while_open` runs meanwhile; its end leaves the relay running.
async fn relay(
    browser: impl AsyncRead + AsyncWrite,
    shim: impl AsyncRead + AsyncWrite,
    while_open: WhileOpen,
) {
    let (mut from_browser, mut to_browser) = tokio::io::split(browser);
    let (mut from_shim, mut to_shim) = tokio::io::split(shim);
    let ended = {
        let copy = async {
            tokio::select! {
                ended = tokio::io::copy(&mut from_browser, &mut to_shim) => ended,
                ended = tokio::io::copy(&mut from_shim, &mut to_browser) => ended,
            }
        };
        tokio::pin!(copy);
        tokio::select! {
            ended = &mut copy => ended,
            () = while_open => copy.await,
        }
    };
    if let Err(e) = ended {
        tracing::debug!(error = %e, "preview upgrade closed");
    }
    let close = async { tokio::join!(to_browser.shutdown(), to_shim.shutdown()) };
    let _ = tokio::time::timeout(CLOSE_TIMEOUT, close).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASS: &str = "__Host-nasiko_preview";
    const HOST: &str = "abc-5173.preview.example.com";

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(*name, value.parse().unwrap());
        }
        map
    }

    /// The browser goes away while the app keeps its side open: the relay ends at once, the app
    /// sees the close, and what kept the session in use is dropped.
    #[tokio::test]
    async fn a_relay_ends_when_the_browsers_side_closes() {
        use tokio::io::AsyncReadExt;
        let (mut browser, browser_side) = tokio::io::duplex(64);
        let (mut app, app_side) = tokio::io::duplex(64);
        let (in_use, dropped) = tokio::sync::oneshot::channel::<()>();
        let while_open: WhileOpen = Box::pin(async move {
            let _in_use = in_use;
            std::future::pending().await
        });
        let relay = tokio::spawn(relay(browser_side, app_side, while_open));

        browser.write_all(b"ping").await.unwrap();
        let mut heard = [0u8; 4];
        app.read_exact(&mut heard).await.unwrap();
        assert_eq!(&heard, b"ping");

        drop(browser);
        let ended = async {
            assert_eq!(app.read(&mut heard).await.unwrap(), 0, "the app sees it");
            relay.await.unwrap();
            assert!(dropped.await.is_err(), "nothing keeps the session in use");
        };
        tokio::time::timeout(Duration::from_secs(2), ended)
            .await
            .expect("the relay ends promptly");
    }

    #[test]
    fn the_shim_never_gets_the_browsers_credentials_for_the_preview() {
        let sent = outbound_headers(
            &headers(&[
                ("host", HOST),
                ("authorization", "Basic dXNlcjpwYXNz"),
                ("cookie", "theme=dark; __Host-nasiko_preview=secret"),
                ("cookie", "app_session=1"),
                ("accept", "text/html"),
                ("connection", "keep-alive"),
            ]),
            PASS,
        );
        assert_eq!(sent[header::COOKIE], "theme=dark; app_session=1");
        assert_eq!(sent[header::ACCEPT], "text/html");
        for gone in ["host", "authorization", "connection"] {
            assert!(!sent.contains_key(gone), "{gone}");
        }
        let only_pass = outbound_headers(&headers(&[("cookie", "__Host-nasiko_preview=s")]), PASS);
        assert!(!only_pass.contains_key(header::COOKIE));
    }

    #[test]
    fn an_upgrade_keeps_its_switch_headers() {
        let sent = outbound_headers(
            &headers(&[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-key", "k"),
            ]),
            PASS,
        );
        assert_eq!(sent[header::CONNECTION], "upgrade");
        assert_eq!(sent[header::UPGRADE], "websocket");
        assert_eq!(sent["sec-websocket-key"], "k");
    }

    #[test]
    fn cookies_scoped_wider_than_the_preview_or_named_like_its_pass_are_dropped() {
        let back = inbound_headers(
            &headers(&[
                ("set-cookie", "a=1; Path=/; HttpOnly"),
                ("set-cookie", "b=2; Domain=preview.example.com"),
                ("set-cookie", "c=3; domain=.example.com; Path=/"),
                ("set-cookie", "d=4; Domain=ABC-5173.preview.example.com"),
                ("set-cookie", "__Host-nasiko_preview=x; Path=/; Secure"),
                ("transfer-encoding", "chunked"),
                ("content-type", "text/html"),
            ]),
            HOST,
            PASS,
        );
        let kept: Vec<&str> = back
            .get_all(header::SET_COOKIE)
            .iter()
            .map(|v| v.to_str().unwrap())
            .collect();
        assert_eq!(
            kept,
            [
                "a=1; Path=/; HttpOnly",
                "d=4; Domain=ABC-5173.preview.example.com"
            ]
        );
        assert_eq!(back["x-robots-tag"], "noindex");
        assert_eq!(back[header::CONTENT_TYPE], "text/html");
        assert!(!back.contains_key(header::TRANSFER_ENCODING));
    }
}
