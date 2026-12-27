//! App previews: `POST /api/sessions/{id}/preview/{port}`, `GET /api/sessions/{id}/ports`, and
//! the preview hosts (`<session>-<port>.<PREVIEW_BASE_DOMAIN>`) that serve a dev server running in
//! a session's sandbox on an origin of its own, over a real session whose sandbox is the real
//! harness shim and an app listening beside it.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test session_preview -- --test-threads=1

mod common;

use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Uri, header};
use axum::response::Response;
use axum::routing::get;
use harness_shim::server::{Config as ShimConfig, run};
use hyper_util::rt::TokioIo;
use nasiko_config::{Config, PreviewDomain};
use nasiko_runtime::SandboxKey;
use nasiko_server::sessions::identity::shim_token;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const SECRET: &str = "session-preview-secret";
const PLAIN_PASS_COOKIE: &str = "nasiko_preview";

/// A shim whose agent child just sits there: these tests never run a turn.
async fn start_shim(token: String) -> SocketAddr {
    let config = ShimConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: Some(vec!["sh".into(), "-c".into(), "cat >/dev/null".into()]),
        token: Some(token),
        workspace: None,
        mode: harness_shim::handshake::Mode::Env,
        workspace_mount: std::env::temp_dir(),
        reserved_ports: vec![],
        own_ports_only: false,
        files: vec![],
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(run(config, Some(tx)));
    rx.await.expect("shim bound")
}

/// The dev server an agent started: `/hello` says what it was sent, `/echo` accepts an upgrade
/// and echoes what comes after it.
async fn start_app() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let app = Router::new()
        .route("/hello", get(seen))
        .route("/echo", get(upgrade_echo));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    port
}

async fn seen(uri: Uri, headers: HeaderMap) -> Response {
    let header = |name: header::HeaderName| headers.get(name).and_then(|v| v.to_str().ok());
    let body = json!({
        "path": uri.path(),
        "host": header(header::HOST),
        "cookie": header(header::COOKIE),
        "authorization": header(header::AUTHORIZATION),
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::SET_COOKIE, "own=1; Path=/")
        .header(
            header::SET_COOKIE,
            "wide=1; Domain=preview.localhost; Path=/",
        )
        .body(Body::from(body.to_string()))
        .unwrap()
}

async fn upgrade_echo(mut request: Request) -> Response {
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let Ok(upgraded) = upgrade.await else { return };
        let (mut from, mut to) = tokio::io::split(TokioIo::new(upgraded));
        let _ = tokio::io::copy(&mut from, &mut to).await;
    });
    Response::builder()
        .status(101)
        .header(header::CONNECTION, "upgrade")
        .header(header::UPGRADE, "echo")
        .body(Body::empty())
        .unwrap()
}

/// The admin's session, its sandbox the real shim, with an app listening beside it.
struct Session {
    server: common::TestServer,
    admin: String,
    id: String,
    app_port: u16,
    /// A client that leaves redirects to the test.
    http: reqwest::Client,
}

impl Session {
    /// A session on a server serving previews under `preview.localhost:<its port>`.
    async fn open() -> Self {
        Self::open_with(|config, url| {
            let port = url.rsplit(':').next().unwrap();
            config.preview_base_domain =
                Some(PreviewDomain::parse(&format!("preview.localhost:{port}")).unwrap());
        })
        .await
    }

    async fn open_with(configure: impl FnOnce(&mut Config, &str)) -> Self {
        let server = common::TestServer::start_with_own_url(|config, url| {
            config.agent_jwt_secret = SECRET.into();
            configure(config, url);
        })
        .await;
        let body: Value = server
            .client
            .post(server.url("/api/auth/initialize-admin"))
            .json(&json!({"username": "admin", "email": "admin@test.local"}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let admin = body["user_id"].as_str().unwrap().to_owned();
        let resp = common::as_superuser(
            server.client.post(server.url("/api/sessions")),
            &admin,
            "admin",
        )
        .json(&json!({ "harness": "opencode" }))
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 201);
        let id = resp.json::<Value>().await.unwrap()["data"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let key = SandboxKey::Session {
            session_id: id.parse().unwrap(),
        };
        let shim = start_shim(shim_token(SECRET, &key).unwrap()).await;
        server
            .sandbox
            .set_transport_url(&key, format!("ws://{shim}/acp"));
        let session = Self {
            server,
            admin,
            id,
            app_port: start_app().await,
            http: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap(),
        };
        session.wait_until_running().await;
        session
    }

    async fn wait_until_running(&self) {
        for _ in 0..100 {
            if self.runtime_state().await == "running" {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the session's sandbox never started");
    }

    async fn runtime_state(&self) -> String {
        sqlx::query_scalar("SELECT runtime_state FROM chat_sessions WHERE session_id = $1")
            .bind(&self.id)
            .fetch_one(&self.server.db)
            .await
            .unwrap()
    }

    fn api(&self, rest: &str) -> String {
        self.server.url(&format!("/api/sessions/{}{rest}", self.id))
    }

    async fn post_as_admin(&self, rest: &str) -> reqwest::Response {
        common::as_superuser(self.http.post(self.api(rest)), &self.admin, "admin")
            .send()
            .await
            .unwrap()
    }

    /// `POST /preview/{port}`'s URL, split into the preview's host and the entry path.
    async fn entry(&self, port: u16) -> (String, String) {
        let resp = self.post_as_admin(&format!("/preview/{port}")).await;
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.unwrap();
        let url = reqwest::Url::parse(body["data"]["url"].as_str().unwrap()).unwrap();
        let host = format!("{}:{}", url.host_str().unwrap(), url.port().unwrap());
        (host, format!("{}?{}", url.path(), url.query().unwrap()))
    }

    /// `GET path` on this server, addressed to `host`, with `cookie`.
    async fn on_host(&self, host: &str, path: &str, cookie: Option<&str>) -> reqwest::Response {
        let mut request = self
            .http
            .get(self.server.url(path))
            .header(header::HOST, host);
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.send().await.unwrap()
    }

    /// Opens the preview of `port`: its host and the pass cookie its entry set.
    async fn enter(&self, port: u16) -> (String, String) {
        let (host, entry) = self.entry(port).await;
        let entered = self.on_host(&host, &entry, None).await;
        assert_eq!(entered.status(), 302);
        let set_cookie = entered.headers()[header::SET_COOKIE].to_str().unwrap();
        let pair = set_cookie.split(';').next().unwrap().to_owned();
        (host, pair)
    }
}

/// The server's own preview domain host for a label that is no session's.
fn stray_host(session: &Session) -> String {
    let port = session.server.base_url.rsplit(':').next().unwrap();
    format!("nothing.preview.localhost:{port}")
}

#[tokio::test]
#[serial]
async fn a_preview_opens_once_from_its_entry_url_and_reaches_the_app_on_its_own_origin() {
    let session = Session::open().await;
    let (host, entry) = session.entry(session.app_port).await;
    let server_port = session.server.base_url.rsplit(':').next().unwrap();
    let label = format!(
        "{}-{}",
        session.id.parse::<uuid::Uuid>().unwrap().simple(),
        session.app_port
    );
    assert_eq!(host, format!("{label}.preview.localhost:{server_port}"));
    assert!(entry.starts_with("/__nasiko_preview/enter?t="), "{entry}");

    let entered = session.on_host(&host, &entry, None).await;
    assert_eq!(entered.status(), 302);
    assert_eq!(entered.headers()[header::LOCATION], "/");
    let set_cookie = entered.headers()[header::SET_COOKIE].to_str().unwrap();
    assert!(
        set_cookie.starts_with(&format!("{PLAIN_PASS_COOKIE}=")),
        "{set_cookie}"
    );
    for attribute in ["Path=/", "Max-Age=28800", "HttpOnly", "SameSite=Lax"] {
        assert!(set_cookie.contains(attribute), "{set_cookie}");
    }
    assert!(!set_cookie.contains("Domain"), "host-only: {set_cookie}");
    assert!(
        !set_cookie.contains("Secure"),
        "plain HTTP on localhost: {set_cookie}"
    );

    let again = session.on_host(&host, &entry, None).await;
    assert_eq!(again.status(), 401, "a ticket works once");

    let pass = set_cookie.split(';').next().unwrap();
    let app = session
        .on_host(&host, "/hello", Some(&format!("{pass}; theme=dark")))
        .await;
    assert_eq!(app.status(), 200);
    assert_eq!(app.headers()["x-robots-tag"], "noindex");
    assert!(
        !app.headers().contains_key(header::CONTENT_SECURITY_POLICY),
        "the dashboard's CSP is not the app's"
    );
    let cookies: Vec<&str> = app
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .map(|v| v.to_str().unwrap())
        .collect();
    assert_eq!(
        cookies,
        ["own=1; Path=/"],
        "a cookie for the wider domain is dropped"
    );
    let seen: Value = app.json().await.unwrap();
    assert_eq!(seen["path"], "/hello");
    assert_eq!(seen["host"], format!("localhost:{}", session.app_port));
    assert_eq!(seen["cookie"], "theme=dark", "the pass is never sent on");
    assert_eq!(seen["authorization"], Value::Null, "nor the shim's bearer");

    let anonymous = session.on_host(&host, "/hello", None).await;
    assert_eq!(anonymous.status(), 401);
    assert!(
        anonymous
            .text()
            .await
            .unwrap()
            .contains("Open the preview from Nasiko")
    );
}

#[tokio::test]
#[serial]
async fn a_pass_opens_only_its_own_session_and_port() {
    let session = Session::open().await;
    let (host, pass) = session.enter(session.app_port).await;
    let other_port = session.app_port + 1;
    let other_host = host.replacen(
        &format!("-{}.", session.app_port),
        &format!("-{other_port}."),
        1,
    );
    let refused = session.on_host(&other_host, "/hello", Some(&pass)).await;
    assert_eq!(refused.status(), 401);

    let (_, entry) = session.entry(other_port).await;
    let wrong_host = session.on_host(&host, &entry, None).await;
    assert_eq!(wrong_host.status(), 401, "a ticket opens its own host only");
}

#[tokio::test]
#[serial]
async fn a_preview_host_never_serves_the_dashboard_and_the_dashboard_never_serves_a_preview() {
    let session = Session::open().await;
    let (host, pass) = session.enter(session.app_port).await;
    let token = common::sign_token(&session.admin, "admin", true, "admin");

    for path in ["/api/sessions", "/health", "/", "/login.html", "/v2/"] {
        let resp = session
            .http
            .get(session.server.url(path))
            .header(header::HOST, &host)
            .bearer_auth(&token)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 401, "{path}");
        assert!(
            resp.text()
                .await
                .unwrap()
                .contains("Open the preview from Nasiko"),
            "{path}"
        );
    }
    let api_with_pass = session.on_host(&host, "/api/sessions", Some(&pass)).await;
    let api_answer = api_with_pass.text().await.unwrap();
    assert!(
        !api_answer.contains("\"data\""),
        "the app answers, not the API: {api_answer}"
    );

    let stray = session
        .on_host(&stray_host(&session), "/api/sessions", None)
        .await;
    assert_eq!(stray.status(), 404);

    let (_, entry) = session.entry(session.app_port).await;
    let dashboard = session
        .http
        .get(session.server.url(&entry))
        .send()
        .await
        .unwrap();
    let sets_pass = dashboard
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .any(|v| v.to_str().unwrap().starts_with(PLAIN_PASS_COOKIE));
    assert!(
        !sets_pass,
        "the dashboard's own host does not open previews"
    );
}

/// Writes `raw` (a whole request, as sent, never normalized) to the server; the open stream and
/// the answer's head.
async fn send_raw(session: &Session, raw: &str) -> (TcpStream, String) {
    let server: SocketAddr = session
        .server
        .base_url
        .trim_start_matches("http://")
        .parse()
        .unwrap();
    let mut stream = TcpStream::connect(server).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte).await.unwrap();
        head.push(byte[0]);
    }
    (stream, String::from_utf8(head).unwrap())
}

#[tokio::test]
#[serial]
async fn a_path_cannot_climb_out_of_its_port_to_the_shim_or_another_port() {
    let session = Session::open().await;
    let (host, pass) = session.enter(session.app_port).await;
    let other_port = session.app_port + 1;
    for path in [
        "/../control/status".to_owned(),
        "/a/../../control/ports".to_owned(),
        format!("/%2e%2e/{other_port}/hello"),
        format!("/..%2F..%2F{other_port}/hello"),
    ] {
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {host}\r\nCookie: {pass}\r\nConnection: close\r\n\r\n"
        );
        let (_, head) = send_raw(&session, &request).await;
        let refused = head.starts_with("HTTP/1.1 400") || head.starts_with("HTTP/1.1 404");
        assert!(refused, "{path}: {head}");
    }
}

#[tokio::test]
#[serial]
async fn an_upgrade_reaches_the_app_through_the_shim() {
    let session = Session::open().await;
    let (host, pass) = session.enter(session.app_port).await;
    let request = format!(
        "GET /echo HTTP/1.1\r\nHost: {host}\r\nCookie: {pass}\r\nConnection: Upgrade\r\nUpgrade: echo\r\n\r\n"
    );
    let (mut stream, head) = send_raw(&session, &request).await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");

    stream.write_all(b"ping").await.unwrap();
    let mut echoed = [0u8; 4];
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        stream.read_exact(&mut echoed),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(&echoed, b"ping");
}

#[tokio::test]
#[serial]
async fn only_the_owner_opens_a_preview_and_a_suspended_sandbox_is_not_woken() {
    let session = Session::open().await;
    let server = &session.server;
    let bob: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        &session.admin,
        "admin",
    )
    .json(&json!({"username": "bob", "email": "bob@test.local"}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let bob = bob["id"].as_str().unwrap();
    for (method, rest) in [
        (
            reqwest::Method::POST,
            format!("/preview/{}", session.app_port),
        ),
        (reqwest::Method::GET, "/ports".to_owned()),
    ] {
        let resp = common::as_member(session.http.request(method, session.api(&rest)), bob, "bob")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 404, "{rest}");
        assert_eq!(
            resp.json::<Value>().await.unwrap()["code"],
            "session_not_found"
        );
    }

    let bad = session.post_as_admin("/preview/80").await;
    assert_eq!(bad.status(), 400);
    assert_eq!(bad.json::<Value>().await.unwrap()["code"], "bad_port");

    let (host, pass) = session.enter(session.app_port).await;
    assert_eq!(session.post_as_admin("/suspend").await.status(), 204);
    let parked = session
        .post_as_admin(&format!("/preview/{}", session.app_port))
        .await;
    assert_eq!(parked.status(), 409);
    let parked: Value = parked.json().await.unwrap();
    assert_eq!(parked["code"], "sandbox_not_running");
    assert_eq!(parked["runtime_state"], "parked");
    let ports = common::as_superuser(
        session.http.get(session.api("/ports")),
        &session.admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(ports.status(), 409);
    let open_page = session.on_host(&host, "/hello", Some(&pass)).await;
    assert_eq!(open_page.status(), 409);
    assert_eq!(
        session.runtime_state().await,
        "parked",
        "a preview never wakes it"
    );
}

#[tokio::test]
#[serial]
async fn ports_lists_what_the_sandbox_listens_on() {
    let session = Session::open().await;
    let resp = common::as_superuser(
        session.http.get(session.api("/ports")),
        &session.admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 200);
    let data = resp.json::<Value>().await.unwrap()["data"].clone();
    assert_eq!(data["preview_enabled"], true);
    let listed: Vec<u64> = data["ports"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p["port"].as_u64().unwrap())
        .collect();
    // The kernel's socket tables are Linux's; elsewhere the shim lists nothing.
    if cfg!(target_os = "linux") {
        assert!(listed.contains(&u64::from(session.app_port)), "{listed:?}");
    } else {
        assert!(listed.is_empty(), "{listed:?}");
    }
}

#[tokio::test]
#[serial]
async fn previews_are_off_without_a_preview_domain() {
    let session = Session::open_with(|_, _| {}).await;
    let resp = session
        .post_as_admin(&format!("/preview/{}", session.app_port))
        .await;
    assert_eq!(resp.status(), 404);
    assert_eq!(resp.json::<Value>().await.unwrap()["code"], "preview_off");
}

#[tokio::test]
#[serial]
async fn previewing_counts_as_activity_on_the_session() {
    let session = Session::open_with(|config, url| {
        let port = url.rsplit(':').next().unwrap();
        config.preview_base_domain =
            Some(PreviewDomain::parse(&format!("preview.localhost:{port}")).unwrap());
        config.coding_agent_idle_ttl_secs = 60;
        config.session_idle_grace_secs = 0;
    })
    .await;
    let (host, pass) = session.enter(session.app_port).await;
    sqlx::query("UPDATE chat_sessions SET last_activity_at = NULL WHERE session_id = $1")
        .bind(&session.id)
        .execute(&session.server.db)
        .await
        .unwrap();

    assert_eq!(
        session.on_host(&host, "/hello", Some(&pass)).await.status(),
        200
    );
    let stamped: Option<chrono::DateTime<chrono::Utc>> =
        sqlx::query_scalar("SELECT last_activity_at FROM chat_sessions WHERE session_id = $1")
            .bind(&session.id)
            .fetch_one(&session.server.db)
            .await
            .unwrap();
    assert!(
        stamped.is_some(),
        "a preview request is the owner using the session"
    );
}

#[tokio::test]
#[serial]
async fn the_api_refuses_a_cookie_write_from_a_preview_origin() {
    let session = Session::open().await;
    let (host, _) = session.entry(session.app_port).await;
    let token = common::sign_token(&session.admin, "admin", true, "admin");
    for fetch_site in [Some("same-site"), None] {
        let mut request = session
            .http
            .post(session.server.url("/api/sessions"))
            .header(header::COOKIE, format!("access_token={token}"))
            .header(header::ORIGIN, format!("http://{host}"))
            .json(&json!({ "harness": "opencode" }));
        if let Some(site) = fetch_site {
            request = request.header("sec-fetch-site", site);
        }
        let resp = request.send().await.unwrap();
        assert_eq!(resp.status(), 403, "sec-fetch-site {fetch_site:?}");
    }
}
