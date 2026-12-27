//! `GET /api/sessions/{id}/subagents/{subagent_id}/transcript` over a real session whose sandbox is
//! the real harness shim serving a temporary workspace, laid out as each harness image leaves it:
//! the subagent transcripts the real Claude Code and Codex images wrote
//! (`tests/fixtures/adapter_captures/<adapter>/subagents/*_transcript.json`) under `home`, where
//! each harness keeps them.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test session_transcript_api -- --test-threads=1

mod common;

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use harness_shim::server::{Config as ShimConfig, run};
use nasiko_runtime::SandboxKey;
use nasiko_server::sessions::identity::shim_token;
use serde_json::{Value, json};
use serial_test::serial;
use tokio::sync::oneshot;
use uuid::Uuid;

const SECRET: &str = "session-transcript-secret";
const CLAUDE_FIXTURE: &str =
    include_str!("fixtures/adapter_captures/claude-code/subagents/background_transcript.json");
const CODEX_FIXTURE: &str =
    include_str!("fixtures/adapter_captures/codex/subagents/spawn_agent_transcript.json");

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

/// A recorded transcript fixture.
struct Recorded {
    doc: Value,
}

impl Recorded {
    fn of(text: &str) -> Self {
        Self {
            doc: serde_json::from_str(text).unwrap(),
        }
    }

    fn field(&self, name: &str) -> &str {
        self.doc[name].as_str().unwrap()
    }

    /// Lay the transcript out in `mount` where the harness wrote it, in a session's workspace.
    /// `project` replaces Claude Code's project folder (the recording's cwd was `/tmp`).
    fn place(&self, mount: &Path, project: Option<&str>) {
        let mut path = self.field("path_in_home").to_owned();
        if let Some(project) = project {
            // `.claude/projects/<project>/<session>/subagents/agent-<id>.jsonl`
            let parts: Vec<&str> = path.splitn(4, '/').collect();
            path = format!("{}/{}/{project}/{}", parts[0], parts[1], parts[3]);
        }
        let file = mount.join("home").join(path);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, self.field("transcript")).unwrap();
    }
}

struct Session {
    server: common::TestServer,
    admin: String,
    id: String,
    mount: PathBuf,
}

impl Session {
    /// The admin's session of `harness`, its sandbox the shim over an empty workspace with the
    /// harness's `home`, started.
    async fn open(harness: &str) -> Self {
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
        let resp = common::as_superuser(
            server.client.post(server.url("/api/sessions")),
            &admin,
            "admin",
        )
        .json(&json!({ "harness": harness }))
        .send()
        .await
        .unwrap();
        assert_eq!(resp.status(), 201);
        let id = resp.json::<Value>().await.unwrap()["data"]["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mount = std::env::temp_dir().join(format!("session-transcript-{}", Uuid::new_v4()));
        std::fs::create_dir_all(mount.join("home")).unwrap();
        let mount = mount.canonicalize().unwrap();
        // As the images set it; the shim runs in this process and reads its own `HOME`.
        // SAFETY: the tests of this file run one at a time.
        unsafe { std::env::set_var("HOME", mount.join("home")) };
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

    async fn wait_until_running(&self) {
        for _ in 0..100 {
            let state: String =
                sqlx::query_scalar("SELECT runtime_state FROM chat_sessions WHERE session_id = $1")
                    .bind(&self.id)
                    .fetch_one(&self.server.db)
                    .await
                    .unwrap();
            if state == "running" {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the session's sandbox never started");
    }

    /// The session's ACP session is `root`, as a turn records it.
    async fn set_acp_session(&self, root: &str) {
        sqlx::query("UPDATE chat_sessions SET acp_session_id = $2 WHERE session_id = $1")
            .bind(&self.id)
            .bind(root)
            .execute(&self.server.db)
            .await
            .unwrap();
    }

    fn url(&self, subagent: &str) -> String {
        self.server.url(&format!(
            "/api/sessions/{}/subagents/{subagent}/transcript",
            self.id
        ))
    }

    async fn transcript(&self, subagent: &str) -> reqwest::Response {
        common::as_superuser(
            self.server.client.get(self.url(subagent)),
            &self.admin,
            "admin",
        )
        .send()
        .await
        .unwrap()
    }
}

async fn data_of(resp: reqwest::Response) -> Value {
    assert_eq!(resp.status(), 200);
    resp.json::<Value>().await.unwrap()["data"].clone()
}

/// The `code` of a refusal answered `status`.
async fn refused(resp: reqwest::Response, status: u16) -> Value {
    assert_eq!(resp.status(), status);
    resp.json::<Value>().await.unwrap()
}

fn roles(data: &Value) -> Vec<&str> {
    data["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|e| e["role"].as_str())
        .collect()
}

/// A Claude Code session whose sandbox holds the recorded subagent's transcript, in a project
/// folder named as the session's own cwd would be.
async fn claude_session() -> (Session, Recorded) {
    let recorded = Recorded::of(CLAUDE_FIXTURE);
    let session = Session::open("claude-code").await;
    recorded.place(&session.mount, Some("-workspace"));
    session
        .set_acp_session(recorded.field("root_session_id"))
        .await;
    (session, recorded)
}

#[tokio::test]
#[serial]
async fn a_claude_code_subagents_transcript_is_read_from_the_harness_home() {
    let (session, recorded) = claude_session().await;
    let subagent = recorded.field("subagent_id");

    let data = data_of(session.transcript(subagent).await).await;
    assert_eq!(data["harness"], "claude-code");
    assert_eq!(data["subagent_id"], subagent);
    assert_eq!(data["truncated"], false);
    assert_eq!(
        roles(&data),
        ["user", "assistant", "assistant", "assistant"]
    );
    assert_eq!(
        data["entries"][0]["text"],
        "SCOUT-TASK: read /etc/hostname and report what it says."
    );
    let read = &data["entries"][1]["tool_calls"][0];
    assert_eq!(read["name"], "Read");
    assert_eq!(read["status"], "completed");
    assert_eq!(
        data["entries"][3]["text"],
        "SCOUT-REPORT: the hostname file was read."
    );

    let later_run = data_of(
        session
            .transcript(&format!("{subagent}:generation:2"))
            .await,
    )
    .await;
    assert_eq!(
        later_run["entries"], data["entries"],
        "a later run of the agent goes on in the same transcript"
    );
}

#[tokio::test]
#[serial]
async fn a_codex_subagents_rollout_is_read_from_the_harness_home() {
    let recorded = Recorded::of(CODEX_FIXTURE);
    let session = Session::open("codex").await;
    recorded.place(&session.mount, None);

    let data = data_of(session.transcript(recorded.field("subagent_id")).await).await;
    assert_eq!(data["harness"], "codex");
    assert_eq!(roles(&data), ["user", "assistant", "assistant"]);
    let call = &data["entries"][1]["tool_calls"][0];
    assert_eq!(call["name"], "exec_command");
    assert_eq!(call["status"], "completed");
    assert_eq!(
        data["entries"][2]["text"],
        "SCOUT-REPORT: the hostname file was read."
    );
}

#[tokio::test]
#[serial]
async fn an_id_that_is_not_the_harnesss_or_names_no_transcript_is_refused() {
    let (session, recorded) = claude_session().await;
    for bad in ["a.b", "..%2F..%2Fetc", "agent%2Fx", "a:b"] {
        let body = refused(session.transcript(bad).await, 400).await;
        assert_eq!(body["code"], "bad_subagent_id", "{bad}");
    }
    let body = refused(session.transcript("a0000000000000000").await, 404).await;
    assert_eq!(body["code"], "transcript_not_found");

    sqlx::query("UPDATE chat_sessions SET acp_session_id = NULL WHERE session_id = $1")
        .bind(&session.id)
        .execute(&session.server.db)
        .await
        .unwrap();
    let body = refused(session.transcript(recorded.field("subagent_id")).await, 404).await;
    assert_eq!(
        body["code"], "transcript_not_found",
        "no ACP session, so no folder its subagents are filed under"
    );
}

#[tokio::test]
#[serial]
async fn a_transcript_that_links_out_of_the_workspace_is_not_read() {
    let (session, recorded) = claude_session().await;
    let other = recorded.field("subagent_id").replace('a', "b");
    let link = session.mount.join(format!(
        "home/.claude/projects/-workspace/{}/subagents/agent-{other}.jsonl",
        recorded.field("root_session_id")
    ));
    std::os::unix::fs::symlink("/etc/hosts", link).unwrap();
    let body = refused(session.transcript(&other).await, 404).await;
    assert_eq!(body["code"], "transcript_not_found");
}

#[tokio::test]
#[serial]
async fn opencodes_subagents_have_no_readable_transcript() {
    let session = Session::open("opencode").await;
    let body = refused(session.transcript("ses_abc").await, 404).await;
    assert_eq!(body["code"], "transcript_unavailable");
}

#[tokio::test]
#[serial]
async fn a_suspended_session_is_not_woken_to_read_a_transcript() {
    let (session, recorded) = claude_session().await;
    let suspend = common::as_superuser(
        session.server.client.post(
            session
                .server
                .url(&format!("/api/sessions/{}/suspend", session.id)),
        ),
        &session.admin,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(suspend.status(), 204);

    let body = refused(session.transcript(recorded.field("subagent_id")).await, 409).await;
    assert_eq!(body["code"], "sandbox_not_running");
    assert_eq!(body["runtime_state"], "parked");
}

#[tokio::test]
#[serial]
async fn someone_elses_session_is_a_404_even_for_a_superuser() {
    let (session, recorded) = claude_session().await;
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
    let resp = common::as_member(
        server
            .client
            .get(session.url(recorded.field("subagent_id"))),
        &bob,
        "bob",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(refused(resp, 404).await["code"], "session_not_found");
}
