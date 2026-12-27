//! In-process tests of the preview routes: `/control/ports` and the `/preview/{port}/*` proxy to
//! an app listening in the sandbox, plain HTTP and a WebSocket upgrade.

mod common;

use std::net::SocketAddr;

use axum::Router;
use axum::extract::ws::{Message as AppMessage, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::response::{IntoResponse, Redirect};
use axum::routing::{get, post};
use common::DEADLINE;
use futures::{SinkExt, StreamExt};
use harness_shim::handshake::Mode;
use harness_shim::server::{Config, run};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const TOKEN: &str = "preview-bearer";
const RESERVED: u16 = 7001;

/// A dev server: echoes what it was sent, redirects to its own address, and echoes WebSocket
/// messages on `/ws` (as a hot-reload socket would, under the subprotocol it was asked for).
async fn app() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let router = Router::new()
        .route("/hello", get(seen))
        .route("/echo", post(|body: String| async move { body }))
        .route(
            "/redirect",
            get(move || async move { Redirect::to(&format!("http://localhost:{port}/hello")) }),
        )
        .route("/ws", get(echo_socket));
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    port
}

/// What the app was sent: its path, query and the headers a proxy might change.
async fn seen(uri: Uri, headers: HeaderMap) -> axum::Json<Value> {
    let header = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    axum::Json(json!({
        "path": uri.path(),
        "query": uri.query(),
        "host": header(header::HOST),
        "origin": header(header::ORIGIN),
        "authorization": header(header::AUTHORIZATION),
        "cookie": header(header::COOKIE),
    }))
}

async fn echo_socket(ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.protocols(["vite-hmr"])
        .on_upgrade(|mut socket| async move {
            while let Some(Ok(message)) = socket.recv().await {
                if let AppMessage::Text(text) = message {
                    let reply = AppMessage::Text(format!("echo: {}", text.as_str()).into());
                    if socket.send(reply).await.is_err() {
                        return;
                    }
                }
            }
        })
}

/// A shim with its bearer set, the supervisor's port reserved.
async fn shim() -> (SocketAddr, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: None,
        token: Some(TOKEN.into()),
        workspace: None,
        workspace_mount: dir.path().to_path_buf(),
        files: vec![],
        mode: Mode::Handshake,
        reserved_ports: vec![RESERVED],
        own_ports_only: false,
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(run(config, Some(tx)));
    (rx.await.unwrap(), dir)
}

/// What the shim answered one request: status, headers, body.
struct Answer {
    status: u16,
    head: String,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

/// One HTTP/1.1 request to the shim; `extra` is more header lines, each ending in `\r\n`.
async fn request(shim: SocketAddr, method: &str, path: &str, extra: &str, body: &str) -> Answer {
    let mut stream = TcpStream::connect(shim).await.unwrap();
    let raw = format!(
        "{method} {path} HTTP/1.1\r\nHost: {shim}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut answer = String::new();
    tokio::time::timeout(DEADLINE, stream.read_to_string(&mut answer))
        .await
        .unwrap()
        .unwrap();
    let (head, body) = answer.split_once("\r\n\r\n").unwrap();
    Answer {
        status: head.split_whitespace().nth(1).unwrap().parse().unwrap(),
        head: head.to_owned(),
        body: body.to_owned(),
    }
}

fn bearer() -> String {
    format!("Authorization: Bearer {TOKEN}\r\n")
}

#[tokio::test]
async fn a_request_reaches_the_app_as_localhost_without_the_shims_bearer() {
    let (shim, _dir) = shim().await;
    let port = app().await;
    let extra = format!(
        "{}Origin: https://preview.example\r\nCookie: theme=dark\r\n",
        bearer()
    );
    let answer = request(
        shim,
        "GET",
        &format!("/preview/{port}/hello?x=1"),
        &extra,
        "",
    )
    .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(
        answer.json(),
        json!({
            "path": "/hello",
            "query": "x=1",
            "host": format!("localhost:{port}"),
            "origin": format!("http://localhost:{port}"),
            "authorization": null,
            "cookie": "theme=dark",
        })
    );
}

#[tokio::test]
async fn a_body_is_sent_through_and_a_redirect_to_the_app_itself_stays_on_the_preview() {
    let (shim, _dir) = shim().await;
    let port = app().await;
    let echoed = request(
        shim,
        "POST",
        &format!("/preview/{port}/echo"),
        &bearer(),
        "a body",
    )
    .await;
    assert_eq!((echoed.status, echoed.body.as_str()), (200, "a body"));

    let redirect = request(
        shim,
        "GET",
        &format!("/preview/{port}/redirect"),
        &bearer(),
        "",
    )
    .await;
    assert_eq!(redirect.status, 303);
    assert_eq!(redirect.header("location"), Some("/hello"));
}

#[tokio::test]
async fn a_preview_needs_the_bearer_and_an_open_port() {
    let (shim, _dir) = shim().await;
    let port = app().await;
    let unauthenticated = request(shim, "GET", &format!("/preview/{port}/hello"), "", "").await;
    assert_eq!(unauthenticated.status, 401);

    for closed in [80, RESERVED, shim.port()] {
        let refused = request(shim, "GET", &format!("/preview/{closed}/"), &bearer(), "").await;
        assert_eq!(refused.status, 403, "port {closed}");
    }

    let free = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let nothing = free.local_addr().unwrap().port();
    drop(free);
    let unreachable = request(shim, "GET", &format!("/preview/{nothing}/"), &bearer(), "").await;
    assert_eq!(unreachable.status, 502);
}

#[tokio::test]
async fn ports_lists_what_a_preview_may_reach() {
    let (shim, _dir) = shim().await;
    let port = app().await;
    assert_eq!(
        request(shim, "GET", "/control/ports", "", "").await.status,
        401
    );

    let answer = request(shim, "GET", "/control/ports", &bearer(), "").await;
    assert_eq!(answer.status, 200);
    let listed: Vec<u64> = answer.json()["ports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["port"].as_u64().unwrap())
        .collect();
    assert!(!listed.contains(&u64::from(shim.port())), "{listed:?}");
    // The socket tables are Linux's; elsewhere the listing is empty.
    if cfg!(target_os = "linux") {
        assert!(listed.contains(&u64::from(port)), "{listed:?}");
    } else {
        assert!(listed.is_empty(), "{listed:?}");
    }
}

#[tokio::test]
async fn a_websocket_upgrade_is_relayed_with_its_subprotocol() {
    let (shim, _dir) = shim().await;
    let port = app().await;
    let mut ws_request = format!("ws://{shim}/preview/{port}/ws")
        .into_client_request()
        .unwrap();
    let headers = ws_request.headers_mut();
    headers.insert(
        header::AUTHORIZATION,
        format!("Bearer {TOKEN}").parse().unwrap(),
    );
    headers.insert(header::SEC_WEBSOCKET_PROTOCOL, "vite-hmr".parse().unwrap());
    let (mut socket, response) = tokio_tungstenite::connect_async(ws_request).await.unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    assert_eq!(
        response.headers()[header::SEC_WEBSOCKET_PROTOCOL],
        "vite-hmr"
    );

    socket.send(Message::Text("ping".into())).await.unwrap();
    let reply = tokio::time::timeout(DEADLINE, socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(reply, Message::Text("echo: ping".into()));
}
