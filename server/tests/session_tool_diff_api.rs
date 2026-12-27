//! `GET /api/sessions/{id}/tools/{tool_id}/diff`, the route a cut diff's `full_url` points at, over
//! a real session whose sandbox is the real harness shim, in a real git repository.
//!
//! Requires infra (Postgres :5432, Redis, S3), `git`, and skips when Postgres is unreachable:
//!   cargo test -p nasiko-server --test session_tool_diff_api -- --test-threads=1

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;

use harness_shim::server::{Config as ShimConfig, run};
use nasiko_runtime::SandboxKey;
use nasiko_server::sessions::identity::shim_token;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::oneshot;
use uuid::Uuid;

const SECRET: &str = "session-tool-diff-secret";
const KEY: &str = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";

/// A shim over `mount` whose agent child just sits there: these tests never run a turn.
async fn start_shim(token: String, mount: PathBuf) -> SocketAddr {
    let config = ShimConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        buffer_lines: 100,
        argv: Some(vec!["sh".into(), "-c".into(), "cat >/dev/null".into()]),
        token: Some(token),
        workspace: None,
        mode: harness_shim::handshake::Mode::Env,
        workspace_mount: mount,
        reserved_ports: vec![],
        own_ports_only: false,
        files: vec![],
    };
    let (tx, rx) = oneshot::channel();
    tokio::spawn(run(config, Some(tx)));
    rx.await.expect("shim bound")
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .status()
        .expect("git runs")
        .success();
    assert!(ok, "git {args:?}");
}

/// A workspace directory: a git repository with `a.txt` committed as `before` and changed to
/// `after`, or with nothing in it when `repo` is false.
fn workspace(repo: bool, before: &str, after: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tool-diff-{}", Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let dir = dir.canonicalize().unwrap();
    if repo {
        git(&dir, &["init", "-q"]);
        std::fs::write(dir.join("a.txt"), before).unwrap();
        git(&dir, &["add", "a.txt"]);
        git(&dir, &["commit", "-q", "-m", "init"]);
        std::fs::write(dir.join("a.txt"), after).unwrap();
    }
    dir
}

async fn server_with_admin() -> (common::TestServer, String) {
    let server = common::TestServer::start_with(|c| c.agent_jwt_secret = SECRET.into()).await;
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
    (server, admin)
}

/// The admin's session, its sandbox the shim over `mount`.
async fn session_over(server: &common::TestServer, admin: &str, mount: PathBuf) -> String {
    let resp = common::as_superuser(
        server.client.post(server.url("/api/sessions")),
        admin,
        "admin",
    )
    .json(&json!({ "harness": "opencode" }))
    .send()
    .await
    .unwrap();
    assert_eq!(resp.status(), 201);
    let body: Value = resp.json().await.unwrap();
    let sid = body["data"]["session_id"].as_str().unwrap().to_owned();
    let key = SandboxKey::Session {
        session_id: sid.parse().unwrap(),
    };
    let shim = start_shim(shim_token(SECRET, &key).unwrap(), mount).await;
    server
        .sandbox
        .set_transport_url(&key, format!("ws://{shim}/acp"));
    wait_for_the_start(server, &sid).await;
    sid
}

/// Opening a session starts its sandbox in the background; wait until it has finished.
async fn wait_for_the_start(server: &common::TestServer, sid: &str) {
    for _ in 0..100 {
        let state: String =
            sqlx::query_scalar("SELECT runtime_state FROM chat_sessions WHERE session_id = $1")
                .bind(sid)
                .fetch_one(&server.db)
                .await
                .unwrap();
        if state == "running" {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("the session's sandbox never started");
}

async fn get_diff(
    server: &common::TestServer,
    admin: &str,
    sid: &str,
    tool_id: &str,
    query: &str,
) -> reqwest::Response {
    common::as_superuser(
        server
            .client
            .get(server.url(&format!("/api/sessions/{sid}/tools/{tool_id}/diff{query}"))),
        admin,
        "admin",
    )
    .send()
    .await
    .unwrap()
}

async fn data_of(resp: reqwest::Response) -> Value {
    assert_eq!(resp.status(), 200);
    resp.json::<Value>().await.unwrap()["data"].clone()
}

async fn code_of(resp: reqwest::Response, status: u16) -> String {
    assert_eq!(resp.status(), status);
    resp.json::<Value>().await.unwrap()["code"]
        .as_str()
        .unwrap()
        .to_owned()
}

#[tokio::test]
#[serial]
async fn the_route_serves_the_workspaces_change_and_says_that_is_what_it_is() {
    let (server, admin) = server_with_admin().await;
    let sid = session_over(&server, &admin, workspace(true, "one\n", "two\n")).await;

    let data = data_of(get_diff(&server, &admin, &sid, "toolu_01", "?path=a.txt").await).await;
    assert_eq!(data["tool_id"], "toolu_01");
    assert_eq!(data["basis"], "workspace");
    assert_eq!(data["turn_running"], false);
    assert!(data["as_of"].is_string(), "{data}");
    let file = &data["files"][0];
    assert_eq!(file["path"], "a.txt");
    assert_eq!(
        (file["added"].as_u64(), file["removed"].as_u64()),
        (Some(1), Some(1))
    );
    assert!(file.get("truncated").is_none());
}

#[tokio::test]
#[serial]
async fn the_server_keeps_no_record_of_a_call_so_an_unknown_tool_id_is_answered_like_any_other() {
    let (server, admin) = server_with_admin().await;
    let sid = session_over(&server, &admin, workspace(true, "one\n", "two\n")).await;

    let known = data_of(get_diff(&server, &admin, &sid, "toolu_01", "?path=a.txt").await).await;
    let unknown = data_of(get_diff(&server, &admin, &sid, "never-seen", "?path=a.txt").await).await;
    assert_eq!(unknown["tool_id"], "never-seen");
    assert_eq!(unknown["files"], known["files"]);
}

#[tokio::test]
#[serial]
async fn without_a_path_every_changed_file_is_served() {
    let (server, admin) = server_with_admin().await;
    let dir = workspace(true, "one\n", "two\n");
    std::fs::write(dir.join("new.txt"), "fresh\n").unwrap();
    let sid = session_over(&server, &admin, dir).await;

    let data = data_of(get_diff(&server, &admin, &sid, "t", "").await).await;
    let paths: Vec<&str> = data["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(paths, ["a.txt", "new.txt"]);
}

#[tokio::test]
#[serial]
async fn what_leaves_the_route_is_masked_and_keeps_its_structure() {
    let (server, admin) = server_with_admin().await;
    let after = format!("HOST=localhost\nAPI_KEY={KEY}\nPORT=8080\n");
    let sid = session_over(
        &server,
        &admin,
        workspace(true, "HOST=localhost\nPORT=8080\n", &after),
    )
    .await;

    let resp = get_diff(&server, &admin, &sid, "t", "?path=a.txt").await;
    assert_eq!(resp.status(), 200);
    let text = resp.text().await.unwrap();
    assert!(!text.contains("AbCdEf"), "{text}");
    let data: Value = serde_json::from_str(&text).unwrap();
    let lines = data["data"]["files"][0]["hunks"][0]["lines"]
        .as_array()
        .unwrap();
    assert!(
        lines
            .iter()
            .any(|l| l["s"] == "API_KEY=••••" && l["t"] == "add"),
        "{text}"
    );
    assert_eq!(data["data"]["files"][0]["added"], 1);
}

#[tokio::test]
#[serial]
async fn a_workspace_that_is_no_repository_has_no_diff_to_serve() {
    let (server, admin) = server_with_admin().await;
    let sid = session_over(&server, &admin, workspace(false, "", "")).await;
    let resp = get_diff(&server, &admin, &sid, "t", "").await;
    assert_eq!(code_of(resp, 409).await, "no_git_repo");
}

#[tokio::test]
#[serial]
async fn a_suspended_session_is_not_woken_to_answer() {
    let (server, admin) = server_with_admin().await;
    let sid = session_over(&server, &admin, workspace(true, "one\n", "two\n")).await;
    let suspended = common::as_superuser(
        server
            .client
            .post(server.url(&format!("/api/sessions/{sid}/suspend"))),
        &admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(suspended.status(), 204);

    let resp = get_diff(&server, &admin, &sid, "toolu_01", "?path=a.txt").await;
    assert_eq!(code_of(resp, 409).await, "sandbox_not_running");
    let state: String =
        sqlx::query_scalar("SELECT runtime_state FROM chat_sessions WHERE session_id = $1")
            .bind(&sid)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(
        state, "parked",
        "asking for a diff does not start the sandbox"
    );
}

#[tokio::test]
#[serial]
async fn someone_elses_session_is_a_404_even_for_a_superuser() {
    let (server, admin) = server_with_admin().await;
    let sid = session_over(&server, &admin, workspace(true, "one\n", "two\n")).await;
    let bob: Value = common::as_superuser(
        server.client.post(server.url("/api/users")),
        &admin,
        "admin",
    )
    .json(&json!({"username": "bob", "email": "bob@test.local"}))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    let bob = bob["id"].as_str().unwrap().to_owned();

    let as_bob = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/sessions/{sid}/tools/t/diff?path=a.txt"))),
        &bob,
        "bob",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(code_of(as_bob, 404).await, "session_not_found");
    let missing = get_diff(&server, &admin, &Uuid::new_v4().to_string(), "t", "").await;
    assert_eq!(code_of(missing, 404).await, "session_not_found");
}
