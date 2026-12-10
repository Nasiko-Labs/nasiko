//! Previews of what the session runs: the ports listening in the sandbox (`GET /control/ports`)
//! and a reverse proxy to one of them (`/preview/{port}/{*path}`), both behind the shim's bearer.
//!
//! The proxy speaks to `localhost:{port}` (IPv4 loopback, then IPv6), as the developer's browser
//! would: it sends `Host: localhost:{port}` (and an `Origin` rewritten to match), so a dev
//! server's host and origin checks pass, and it relays an HTTP upgrade (a dev server's hot-reload
//! WebSocket) byte for byte. The shim's bearer never reaches the app. Ports below 1024, the
//! shim's own and the reserved ones (the supervisor's) are never listed nor proxied to.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::uri::PathAndQuery;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get};
use hyper_util::rt::TokioIo;
use serde_json::json;
use tokio::net::TcpStream;

use crate::ports;
use crate::server::{Relay, authorized};

/// The lowest port a preview may reach: below it are system services, never a dev server.
const MIN_PREVIEW_PORT: u16 = 1024;
/// Where the proxy routes start; the port follows.
const PREVIEW_PREFIX: &str = "/preview/";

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

/// What the preview routes share: the relay (for its bearer) and the ports they never touch.
#[derive(Clone)]
struct Preview {
    relay: Arc<Relay>,
    /// The shim's own port and the reserved ones.
    closed_ports: Arc<[u16]>,
}

impl Preview {
    fn is_open(&self, port: u16) -> bool {
        port >= MIN_PREVIEW_PORT && !self.closed_ports.contains(&port)
    }
}

/// The preview routes. `closed_ports`: the shim's own listen port and the reserved ones.
pub(crate) fn routes(relay: Arc<Relay>, closed_ports: Vec<u16>) -> Router {
    Router::new()
        .route("/control/ports", get(list_ports))
        .route("/preview/{port}", any(preview))
        .route("/preview/{port}/", any(preview))
        .route("/preview/{port}/{*path}", any(preview))
        .with_state(Preview {
            relay,
            closed_ports: closed_ports.into(),
        })
}

/// `GET /control/ports`: `{"ports": [{"port", "address"}]}`, the ports a preview may reach,
/// in order. Empty where the kernel's socket tables cannot be read (not Linux).
async fn list_ports(State(preview): State<Preview>, headers: HeaderMap) -> Response {
    if !authorized(&preview.relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let open = preview.clone();
    match tokio::task::spawn_blocking(move || ports::listening(|port| open.is_open(port))).await {
        Ok(found) => axum::Json(json!({ "ports": found })).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `ANY /preview/{port}/{*path}`: the request, as `/{path}` on `localhost:{port}`. `403` for a port
/// a preview may not reach, `502` when nothing answers there.
async fn preview(State(preview): State<Preview>, request: Request) -> Response {
    if !authorized(&preview.relay, request.headers()) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(target) = Target::of(request.uri()) else {
        return (StatusCode::BAD_REQUEST, "not a preview path").into_response();
    };
    if !preview.is_open(target.port) {
        return (
            StatusCode::FORBIDDEN,
            format!("port {} cannot be previewed", target.port),
        )
            .into_response();
    }
    forward(target, request).await
}

/// Where a preview request goes: a port, and the path and query on it.
struct Target {
    port: u16,
    path_and_query: PathAndQuery,
}

impl Target {
    /// From `/preview/{port}/{rest}?{query}`, the raw path kept as sent (never re-encoded).
    fn of(uri: &axum::http::Uri) -> Option<Self> {
        let rest = uri.path().strip_prefix(PREVIEW_PREFIX)?;
        let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let path = if path.is_empty() { "/" } else { path };
        let path_and_query = match uri.query() {
            Some(query) => format!("{path}?{query}"),
            None => path.to_owned(),
        };
        Some(Self {
            port: port.parse().ok()?,
            path_and_query: path_and_query.parse().ok()?,
        })
    }

    /// `localhost:{port}`, the authority the app is sent and the one its redirects may name.
    fn authority(&self) -> String {
        format!("localhost:{}", self.port)
    }
}

/// Sends `request` to the target and answers with what it answered; an upgrade it accepts is
/// spliced through once both sides have switched.
async fn forward(target: Target, mut request: Request) -> Response {
    let app = match connect(target.port).await {
        Ok(stream) => stream,
        Err(e) => return unreachable_app(&target, &e),
    };
    let (mut sender, connection) =
        match hyper::client::conn::http1::handshake::<_, Body>(TokioIo::new(app)).await {
            Ok(pair) => pair,
            Err(e) => return unreachable_app(&target, &e),
        };
    tokio::spawn(async move {
        if let Err(e) = connection.with_upgrades().await {
            tracing::debug!(error = %e, "preview connection ended");
        }
    });
    let browser_side = upgrade_asked(request.headers()).then(|| hyper::upgrade::on(&mut request));
    let mut answer = match sender.send_request(outbound(&target, request)).await {
        Ok(answer) => answer,
        Err(e) => return unreachable_app(&target, &e),
    };
    let switched_to = (answer.status() == StatusCode::SWITCHING_PROTOCOLS)
        .then(|| answer.headers().get(header::UPGRADE).cloned())
        .flatten();
    if let (Some(_), Some(browser_side)) = (&switched_to, browser_side) {
        splice(browser_side, hyper::upgrade::on(&mut answer));
    }
    let (mut parts, body) = answer.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    if let Some(protocol) = switched_to {
        mark_upgrade(&mut parts.headers, protocol);
    }
    relativize_location(&mut parts.headers, &target);
    Response::from_parts(parts, Body::new(body))
}

/// A stream to the app on `port`, on IPv4 loopback or else IPv6 (a dev server bound to
/// `localhost` may listen on `::1` only).
async fn connect(port: u16) -> std::io::Result<TcpStream> {
    match TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
        Ok(stream) => Ok(stream),
        Err(_) => TcpStream::connect((Ipv6Addr::LOCALHOST, port)).await,
    }
}

fn unreachable_app(target: &Target, cause: &dyn std::fmt::Display) -> Response {
    tracing::debug!(port = target.port, %cause, "preview target unreachable");
    (
        StatusCode::BAD_GATEWAY,
        format!("nothing answers on port {} in the sandbox", target.port),
    )
        .into_response()
}

/// The request as the app receives it: its path, `Host` and `Origin` set to `localhost:{port}`,
/// the shim's bearer and the connection's own headers removed (an upgrade's put back).
fn outbound(target: &Target, request: Request) -> Request {
    let (mut parts, body) = request.into_parts();
    let upgrade = upgrade_asked(&parts.headers)
        .then(|| parts.headers.get(header::UPGRADE).cloned())
        .flatten();
    strip_hop_by_hop(&mut parts.headers);
    parts.headers.remove(header::AUTHORIZATION);
    let authority = target.authority();
    if let Ok(host) = HeaderValue::from_str(&authority) {
        parts.headers.insert(header::HOST, host);
    }
    if parts.headers.contains_key(header::ORIGIN)
        && let Ok(origin) = HeaderValue::from_str(&format!("http://{authority}"))
    {
        parts.headers.insert(header::ORIGIN, origin);
    }
    if let Some(protocol) = upgrade {
        mark_upgrade(&mut parts.headers, protocol);
    }
    parts.uri = target.path_and_query.clone().into();
    Request::from_parts(parts, body)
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

/// Marks a message as a switch to `protocol`: the two headers an upgrade request and its `101`
/// carry on every hop.
fn mark_upgrade(headers: &mut HeaderMap, protocol: HeaderValue) {
    headers.insert(header::CONNECTION, HeaderValue::from_static("upgrade"));
    headers.insert(header::UPGRADE, protocol);
}

/// A redirect to the app's own `localhost:{port}` (built from the `Host` it was sent) becomes a
/// path, so the browser stays on the preview's origin.
fn relativize_location(headers: &mut HeaderMap, target: &Target) {
    let Some(location) = headers
        .get(header::LOCATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
    else {
        return;
    };
    let own = [
        target.authority(),
        format!("127.0.0.1:{}", target.port),
        format!("[::1]:{}", target.port),
    ];
    let path = ["http://", "https://"]
        .iter()
        .filter_map(|scheme| location.strip_prefix(scheme))
        .find_map(|rest| {
            own.iter()
                .find_map(|authority| rest.strip_prefix(authority.as_str()))
        })
        .filter(|path| path.is_empty() || path.starts_with(['/', '?', '#']));
    if let Some(path) = path {
        let path = if path.starts_with('/') {
            path.to_owned()
        } else {
            format!("/{path}")
        };
        if let Ok(value) = HeaderValue::from_str(&path) {
            headers.insert(header::LOCATION, value);
        }
    }
}

/// Copies bytes both ways between the browser's and the app's upgraded connections until either
/// closes. Spawned: the browser's side switches only once the `101` has been answered.
fn splice(browser: hyper::upgrade::OnUpgrade, app: hyper::upgrade::OnUpgrade) {
    tokio::spawn(async move {
        let (Ok(browser), Ok(app)) = tokio::join!(browser, app) else {
            tracing::debug!("a preview upgrade did not complete on both sides");
            return;
        };
        let (mut browser, mut app) = (TokioIo::new(browser), TokioIo::new(app));
        if let Err(e) = tokio::io::copy_bidirectional(&mut browser, &mut app).await {
            tracing::debug!(error = %e, "preview upgrade closed");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(uri: &str) -> Option<(u16, String)> {
        let uri: axum::http::Uri = uri.parse().unwrap();
        Target::of(&uri).map(|t| (t.port, t.path_and_query.to_string()))
    }

    #[test]
    fn a_preview_path_names_its_port_and_the_apps_path_as_sent() {
        assert_eq!(target("/preview/5173"), Some((5173, "/".into())));
        assert_eq!(target("/preview/5173/"), Some((5173, "/".into())));
        assert_eq!(
            target("/preview/3000/src/a%20b.ts?import&t=1"),
            Some((3000, "/src/a%20b.ts?import&t=1".into()))
        );
        assert_eq!(target("/preview/3000?x=1"), Some((3000, "/?x=1".into())));
        assert_eq!(target("/preview/nope/x"), None);
        assert_eq!(target("/preview/70000/x"), None);
        assert_eq!(target("/control/ports"), None);
    }

    #[test]
    fn hop_by_hop_headers_and_those_connection_names_are_dropped() {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONNECTION, "keep-alive, x-trace".parse().unwrap());
        headers.insert("keep-alive", "timeout=5".parse().unwrap());
        headers.insert("x-trace", "1".parse().unwrap());
        headers.insert(header::TRANSFER_ENCODING, "chunked".parse().unwrap());
        headers.insert(header::CONTENT_TYPE, "text/html".parse().unwrap());
        strip_hop_by_hop(&mut headers);
        assert_eq!(headers.len(), 1);
        assert!(headers.contains_key(header::CONTENT_TYPE));
    }

    #[test]
    fn an_upgrade_is_asked_only_with_both_its_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(header::UPGRADE, "websocket".parse().unwrap());
        assert!(!upgrade_asked(&headers));
        headers.insert(header::CONNECTION, "keep-alive, Upgrade".parse().unwrap());
        assert!(upgrade_asked(&headers));
        strip_hop_by_hop(&mut headers);
        assert!(headers.is_empty());
    }

    #[test]
    fn the_request_reaches_the_app_as_localhost_without_the_bearer() {
        let request = Request::builder()
            .uri("/preview/5173/src/main.ts?t=1")
            .header(header::HOST, "10.0.0.5:7000")
            .header(header::AUTHORIZATION, "Bearer shim-secret")
            .header(header::ORIGIN, "https://abc-5173.preview.example.com")
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("sec-websocket-protocol", "vite-hmr")
            .body(Body::empty())
            .unwrap();
        let target = Target::of(request.uri()).unwrap();
        let sent = outbound(&target, request);
        assert_eq!(sent.uri(), "/src/main.ts?t=1");
        let headers = sent.headers();
        assert_eq!(headers[header::HOST], "localhost:5173");
        assert_eq!(headers[header::ORIGIN], "http://localhost:5173");
        assert_eq!(headers[header::CONNECTION], "upgrade");
        assert_eq!(headers[header::UPGRADE], "websocket");
        assert_eq!(headers["sec-websocket-protocol"], "vite-hmr");
        assert!(!headers.contains_key(header::AUTHORIZATION));
    }

    #[test]
    fn a_redirect_to_the_apps_own_address_becomes_a_path() {
        let target = Target::of(&"/preview/3000/".parse().unwrap()).unwrap();
        for (sent, kept) in [
            ("http://localhost:3000/login?next=/", "/login?next=/"),
            ("http://127.0.0.1:3000", "/"),
            ("http://[::1]:3000?x=1", "/?x=1"),
            ("/relative", "/relative"),
            ("https://github.com/login", "https://github.com/login"),
            ("http://localhost:30001/x", "http://localhost:30001/x"),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::LOCATION, sent.parse().unwrap());
            relativize_location(&mut headers, &target);
            assert_eq!(headers[header::LOCATION], kept, "{sent}");
        }
    }
}
