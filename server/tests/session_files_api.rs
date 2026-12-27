//! The Files panel's routes (`/api/sessions/{id}/files*`) and `POST /api/sessions/{id}/wake`, over
//! a real session whose sandbox is the real harness shim serving a temporary workspace, and the
//! idle reaper's view of a session someone is browsing.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test session_files_api -- --test-threads=1

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;

use chrono::{DateTime, Utc};
use harness_shim::server::{Config as ShimConfig, run};
use nasiko_config::Config;
use nasiko_runtime::SandboxKey;
use nasiko_server::sessions::identity::shim_token;
use nasiko_server::sessions::reaper::{ReaperMemory, reap_once};
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::oneshot;
use uuid::Uuid;

const SECRET: &str = "session-files-secret";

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

/// A workspace as a harness image lays it out, its repository's clone under way: the harness's
/// `home` and the clone's staging folder beside the user's files.
fn workspace() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("session-files-{}", Uuid::new_v4()));
    std::fs::create_dir_all(dir.join("home/.config")).unwrap();
    std::fs::create_dir_all(dir.join(".nasiko-clone/tree")).unwrap();
    std::fs::create_dir_all(dir.join("src")).unwrap();
    std::fs::write(dir.join("home/.config/auth.json"), r#"{"key":"secret"}"#).unwrap();
    std::fs::write(dir.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(dir.join("README.md"), "# hello\n").unwrap();
    dir.canonicalize().unwrap()
}

struct Session {
    server: common::TestServer,
    admin: String,
    id: String,
    mount: PathBuf,
}

impl Session {
    /// The admin's session, its sandbox the shim over a fresh [`workspace`], started.
    async fn open() -> Self {
        Self::open_with(|_| {}).await
    }

    /// [`Session::open`] on a server configured by `configure` as well.
    async fn open_with(configure: impl FnOnce(&mut Config)) -> Self {
        let server = common::TestServer::start_with(|c| {
            c.agent_jwt_secret = SECRET.into();
            configure(c);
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
        let mount = workspace();
        let key = SandboxKey::Session {
            session_id: id.parse().unwrap(),
        };
        let shim = start_shim(shim_token(SECRET, &key).unwrap(), mount.clone()).await;
        server
            .sandbox
            .set_transport_url(&key, format!("ws://{shim}/acp"));
        let session = Self {
            server,
            admin,
            id,
            mount,
        };
        session.wait_until_running().await;
        session
    }

    /// The session's sandbox is started in the background; wait until it is running.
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

    /// Change the session's row: `assignments` is a `SET` list.
    async fn set(&self, assignments: &str) {
        sqlx::query(&format!(
            "UPDATE chat_sessions SET {assignments} WHERE session_id = $1"
        ))
        .bind(&self.id)
        .execute(&self.server.db)
        .await
        .unwrap();
    }

    async fn last_activity(&self) -> Option<DateTime<Utc>> {
        sqlx::query_scalar("SELECT last_activity_at FROM chat_sessions WHERE session_id = $1")
            .bind(&self.id)
            .fetch_one(&self.server.db)
            .await
            .unwrap()
    }

    /// One pass of the idle reaper.
    async fn reap(&self) {
        reap_once(&self.server.state, &mut ReaperMemory::default())
            .await
            .unwrap();
    }

    fn url(&self, rest: &str) -> String {
        self.server.url(&format!("/api/sessions/{}{rest}", self.id))
    }

    async fn get(&self, rest: &str) -> reqwest::Response {
        common::as_superuser(self.server.client.get(self.url(rest)), &self.admin, "admin")
            .send()
            .await
            .unwrap()
    }

    async fn post(&self, rest: &str) -> reqwest::Response {
        common::as_superuser(
            self.server.client.post(self.url(rest)),
            &self.admin,
            "admin",
        )
        .send()
        .await
        .unwrap()
    }

    async fn save(&self, path: &str, content: &str, version: &str) -> reqwest::Response {
        common::as_superuser(
            self.server.client.put(self.url("/files/content")),
            &self.admin,
            "admin",
        )
        .json(&json!({ "path": path, "content": content, "version": version }))
        .send()
        .await
        .unwrap()
    }

    /// The version a read of `path` answers.
    async fn version_of(&self, path: &str) -> String {
        let data = data_of(self.get(&format!("/files/content?path={path}")).await).await;
        assert_eq!(data["kind"], "text", "{data}");
        data["version"].as_str().unwrap().to_owned()
    }
}

async fn data_of(resp: reqwest::Response) -> Value {
    assert_eq!(resp.status(), 200);
    resp.json::<Value>().await.unwrap()["data"].clone()
}

/// The body of a refusal answered `status`.
async fn refusal(resp: reqwest::Response, status: u16) -> Value {
    assert_eq!(resp.status(), status);
    resp.json::<Value>().await.unwrap()
}

fn names(listing: &Value) -> Vec<&str> {
    listing["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["name"].as_str())
        .collect()
}

#[tokio::test]
#[serial]
async fn the_workspace_is_listed_without_the_harness_home_and_the_clones_staging() {
    let session = Session::open().await;

    let root = data_of(session.get("/files").await).await;
    assert_eq!(root["path"], "");
    assert_eq!(names(&root), ["src", "README.md"]);
    assert_eq!(root["truncated"], false);
    assert_eq!(root["entries"][1]["kind"], "file");
    assert_eq!(root["entries"][1]["size"], 8);

    let src = data_of(session.get("/files?path=/workspace/src").await).await;
    assert_eq!(src["path"], "src");
    assert_eq!(names(&src), ["main.rs"]);

    let not_dir = refusal(session.get("/files?path=src/main.rs").await, 409).await;
    assert_eq!(not_dir["code"], "not_a_directory");
    let missing = refusal(session.get("/files?path=none").await, 404).await;
    assert_eq!(missing["code"], "not_found");
}

#[tokio::test]
#[serial]
async fn the_harness_home_and_paths_out_of_the_workspace_are_refused() {
    let session = Session::open().await;

    for rest in [
        "/files?path=home",
        "/files?path=/workspace/home/.config",
        "/files/content?path=home/.config/auth.json",
        "/files/download?path=./home/.config/auth.json",
        "/files?path=.nasiko-clone/tree",
    ] {
        let refused = refusal(session.get(rest).await, 403).await;
        assert_eq!(refused["code"], "path_forbidden", "{rest}");
    }
    let save = refusal(session.save("home/.bashrc", "x", "").await, 403).await;
    assert_eq!(save["code"], "path_forbidden");
    assert!(!session.mount.join("home/.bashrc").exists());

    for rest in [
        "/files?path=..",
        "/files?path=src/../../etc",
        "/files/content?path=/etc/passwd",
        "/files/download?path=src/../home/.config/auth.json",
    ] {
        let refused = refusal(session.get(rest).await, 400).await;
        assert_eq!(refused["code"], "bad_path", "{rest}");
    }
}

#[tokio::test]
#[serial]
async fn a_file_reads_as_text_with_its_version_or_says_why_it_has_none() {
    let session = Session::open().await;
    std::fs::write(session.mount.join("blob.bin"), [0xff, 0xfe, 0x00]).unwrap();
    std::fs::write(session.mount.join("big.txt"), "x".repeat(1024 * 1024 + 1)).unwrap();

    let text = data_of(session.get("/files/content?path=src/main.rs").await).await;
    assert_eq!(text["kind"], "text");
    assert_eq!(text["content"], "fn main() {}\n");
    assert_eq!(text["version"].as_str().unwrap().len(), 64);

    let binary = data_of(session.get("/files/content?path=blob.bin").await).await;
    assert_eq!(binary, json!({"kind": "binary", "size": 3}));
    let big = data_of(session.get("/files/content?path=big.txt").await).await;
    assert_eq!(big, json!({"kind": "too_large", "size": 1024 * 1024 + 1}));

    let missing = refusal(session.get("/files/content?path=none.rs").await, 404).await;
    assert_eq!(missing["code"], "not_found");
}

#[tokio::test]
#[serial]
async fn an_edit_saves_against_its_version_and_one_against_a_stale_version_is_refused() {
    let session = Session::open().await;
    let read = session.version_of("src/main.rs").await;

    let saved = data_of(
        session
            .save("src/main.rs", "fn main() { run() }\n", &read)
            .await,
    )
    .await;
    let now = session.version_of("src/main.rs").await;
    assert_eq!(saved["version"], now.as_str());
    assert_eq!(
        std::fs::read_to_string(session.mount.join("src/main.rs")).unwrap(),
        "fn main() { run() }\n"
    );

    // The agent's write landed since the user read the file: the user's save would undo it.
    let stale = refusal(session.save("src/main.rs", "mine\n", &read).await, 409).await;
    assert_eq!(stale["code"], "file_changed");
    assert_eq!(stale["current_version"], now.as_str());
    assert_eq!(
        std::fs::read_to_string(session.mount.join("src/main.rs")).unwrap(),
        "fn main() { run() }\n",
        "the file is left as it was"
    );
}

#[tokio::test]
#[serial]
async fn an_empty_version_creates_a_new_file_and_never_overwrites_one() {
    let session = Session::open().await;

    let created = data_of(
        session
            .save("/workspace/docs/notes.md", "# notes\n", "")
            .await,
    )
    .await;
    assert_eq!(
        created["version"],
        session.version_of("docs/notes.md").await.as_str()
    );

    let again = refusal(session.save("docs/notes.md", "other\n", "").await, 409).await;
    assert_eq!(again["code"], "file_changed");
    assert_eq!(again["current_version"], created["version"]);
    assert_eq!(
        std::fs::read_to_string(session.mount.join("docs/notes.md")).unwrap(),
        "# notes\n"
    );
}

#[tokio::test]
#[serial]
async fn a_file_up_to_eight_mib_saves_and_one_past_it_is_refused() {
    let session = Session::open().await;
    let large = "line of text\n".repeat(3 * 1024 * 1024 / 13);
    let saved = session.save("large.txt", &large, "").await;
    assert_eq!(
        saved.status(),
        200,
        "past axum's 2 MiB default, under the cap"
    );
    assert_eq!(
        std::fs::metadata(session.mount.join("large.txt"))
            .unwrap()
            .len(),
        large.len() as u64
    );

    let too_large = "x".repeat(8 * 1024 * 1024 + 1);
    let refused = refusal(session.save("huge.txt", &too_large, "").await, 413).await;
    assert_eq!(refused["code"], "file_too_large");
    assert!(!session.mount.join("huge.txt").exists());
}

#[tokio::test]
#[serial]
async fn a_download_is_the_files_bytes_as_an_attachment_never_rendered() {
    let session = Session::open().await;
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    std::fs::write(session.mount.join("src/page.html"), &bytes).unwrap();

    let resp = session.get("/files/download?path=src/page.html").await;
    assert_eq!(resp.status(), 200);
    let header = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    assert_eq!(header("content-type"), "application/octet-stream");
    assert_eq!(header("x-content-type-options"), "nosniff");
    assert_eq!(
        header("content-disposition"),
        "attachment; filename*=UTF-8''page%2Ehtml"
    );
    assert_eq!(header("cache-control"), "no-store");
    assert_eq!(header("content-length"), "300000");
    assert_eq!(resp.bytes().await.unwrap().as_ref(), bytes.as_slice());

    let dir = refusal(session.get("/files/download?path=src").await, 409).await;
    assert_eq!(dir["code"], "not_a_file");
    let root = refusal(session.get("/files/download?path=").await, 400).await;
    assert_eq!(root["code"], "bad_path");
}

/// The row decides, before the sandbox is asked: a provider told to stop a sandbox may still
/// answer for it, or not answer at all, and neither is a reason to browse it or to fail.
#[tokio::test]
#[serial]
async fn a_session_being_suspended_is_not_browsed_whatever_its_sandbox_answers() {
    let session = Session::open().await;
    for state in ["stopping", "parked"] {
        session.set(&format!("runtime_state = '{state}'")).await;
        let refused = refusal(session.get("/files").await, 409).await;
        assert_eq!(refused["code"], "sandbox_not_running");
        assert_eq!(refused["runtime_state"], state);
    }
}

#[tokio::test]
#[serial]
async fn a_suspended_session_is_not_browsed_until_it_is_woken() {
    let session = Session::open().await;
    assert_eq!(session.post("/suspend").await.status(), 204);

    let parked = refusal(session.get("/files").await, 409).await;
    assert_eq!(parked["code"], "sandbox_not_running");
    assert_eq!(parked["runtime_state"], "parked");
    let save = refusal(session.save("a.txt", "x", "").await, 409).await;
    assert_eq!(save["code"], "sandbox_not_running");
    assert_eq!(
        session.runtime_state().await,
        "parked",
        "a read never wakes it"
    );

    let woken = session.post("/wake").await;
    assert_eq!(woken.status(), 202);
    let woken = woken.json::<Value>().await.unwrap();
    let state = woken["data"]["runtime_state"].as_str().unwrap();
    assert!(["starting", "running"].contains(&state), "{woken}");
    assert_eq!(woken["data"]["session_id"], session.id.as_str());
    session.wait_until_running().await;
    assert_eq!(
        names(&data_of(session.get("/files").await).await),
        ["src", "README.md"]
    );

    let again = data_of(session.post("/wake").await).await;
    assert_eq!(
        again["runtime_state"], "running",
        "a running sandbox is left as it is"
    );
}

#[tokio::test]
#[serial]
async fn someone_elses_session_is_a_404_even_for_a_superuser() {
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
    let bob = bob["id"].as_str().unwrap().to_owned();
    let as_bob = |request: reqwest::RequestBuilder| common::as_member(request, &bob, "bob");

    for rest in [
        "/files",
        "/files/content?path=README.md",
        "/files/download?path=README.md",
    ] {
        let resp = as_bob(server.client.get(session.url(rest)))
            .send()
            .await
            .unwrap();
        assert_eq!(
            refusal(resp, 404).await["code"],
            "session_not_found",
            "{rest}"
        );
    }
    let save = as_bob(server.client.put(session.url("/files/content")))
        .json(&json!({ "path": "README.md", "content": "bob's", "version": "" }))
        .send()
        .await
        .unwrap();
    assert_eq!(refusal(save, 404).await["code"], "session_not_found");
    let wake = as_bob(server.client.post(session.url("/wake")))
        .send()
        .await
        .unwrap();
    assert_eq!(refusal(wake, 404).await["code"], "session_not_found");
    assert_eq!(
        std::fs::read_to_string(session.mount.join("README.md")).unwrap(),
        "# hello\n"
    );
}

/// Idle suspension on, a minute's TTL and no CPU grace: a session idle by every clock is suspended
/// on the first sweep (the fake sandbox reports quiet CPU).
fn idle_ttl_of_a_minute(config: &mut Config) {
    config.coding_agent_idle_ttl_secs = 60;
    config.session_idle_grace_secs = 0;
}

#[tokio::test]
#[serial]
async fn a_session_browsed_within_the_idle_ttl_is_not_suspended_and_one_browsed_before_it_is() {
    let session = Session::open_with(idle_ttl_of_a_minute).await;
    // Its last turn was long ago: only the browsing speaks for it.
    session
        .set("last_turn_at = now() - interval '1 hour'")
        .await;
    data_of(session.get("/files").await).await;

    session.reap().await;
    assert_eq!(
        session.runtime_state().await,
        "running",
        "browsed a moment ago"
    );

    session
        .set("last_activity_at = now() - interval '2 minutes'")
        .await;
    session.reap().await;
    assert_eq!(
        session.runtime_state().await,
        "parked",
        "browsed, and last turned, before the TTL"
    );
}

#[tokio::test]
#[serial]
async fn a_woken_sessions_idle_clock_starts_at_the_wake() {
    let session = Session::open_with(idle_ttl_of_a_minute).await;
    assert_eq!(session.post("/suspend").await.status(), 204);
    session
        .set("last_turn_at = now() - interval '1 hour'")
        .await;

    assert_eq!(session.post("/wake").await.status(), 202);
    session.wait_until_running().await;
    session.reap().await;
    assert_eq!(
        session.runtime_state().await,
        "running",
        "not suspended again the moment it is up"
    );
}

#[tokio::test]
#[serial]
async fn a_persons_file_activity_is_written_once_per_window_and_the_pages_own_reads_never() {
    // A minute's TTL: the stamp stands for half of it, 30 s.
    let session = Session::open_with(idle_ttl_of_a_minute).await;
    assert_eq!(session.last_activity().await, None, "never browsed");

    data_of(session.get("/files?auto=1").await).await;
    data_of(session.get("/files/content?path=README.md&auto=1").await).await;
    assert_eq!(
        session.last_activity().await,
        None,
        "the page's own refreshes are not use"
    );

    data_of(session.get("/files").await).await;
    let first = session.last_activity().await.expect("browsing is recorded");
    data_of(session.get("/files/content?path=README.md").await).await;
    assert_eq!(
        session.last_activity().await,
        Some(first),
        "within the window: not written again"
    );

    session
        .set("last_activity_at = now() - interval '45 seconds'")
        .await;
    let aged = session.last_activity().await.unwrap();
    let download = session.get("/files/download?path=README.md").await;
    assert_eq!(download.status(), 200);
    assert!(
        session.last_activity().await.unwrap() > aged,
        "past the window: written again"
    );
}
