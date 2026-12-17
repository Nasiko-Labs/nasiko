//! Doctor in the server (`agents::doctor`): an upload with a blocking problem keeps its files for
//! a choice, Doctor's fixes go into a normal rebuild, and the patch is kept on the report.
//!
//! Requires infra (Postgres, Redis, S3 - see TEST_PG_URL / TEST_REDIS_URL / TEST_S3_ENDPOINT):
//!   cargo test -p nasiko-server --test agent_doctor -- --test-threads=1

mod common;

use std::sync::Arc;
use std::time::Duration;

use nasiko_runtime::BlobStore;
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

async fn init_admin(server: &common::TestServer) -> String {
    let admin: Value = server
        .client
        .post(server.url("/api/auth/initialize-admin"))
        .json(&json!({"username": "admin", "email": "admin@test.local"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    admin["user_id"].as_str().unwrap().to_string()
}

async fn upload(server: &common::TestServer, uid: &str, name: &str, zip: Vec<u8>) -> Value {
    upload_as(server, uid, name, "1.0.0", zip).await
}

async fn upload_as(
    server: &common::TestServer,
    uid: &str,
    name: &str,
    version: &str,
    zip: Vec<u8>,
) -> Value {
    let form = reqwest::multipart::Form::new()
        .text("name", name.to_string())
        .text("version_tag", version.to_string())
        .part(
            "source",
            reqwest::multipart::Part::bytes(zip).file_name("agent.zip"),
        );
    let res = common::as_superuser(
        server.client.post(server.url("/api/agents/upload")),
        uid,
        "admin",
    )
    .multipart(form)
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 202);
    res.json().await.unwrap()
}

async fn get_json(server: &common::TestServer, uid: &str, path: &str) -> (u16, Value) {
    let res = common::as_superuser(server.client.get(server.url(path)), uid, "admin")
        .send()
        .await
        .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn choose(
    server: &common::TestServer,
    uid: &str,
    report_id: &str,
    choice: &str,
) -> (u16, Value) {
    let res = common::as_superuser(
        server
            .client
            .post(server.url(&format!("/api/xray/reports/{report_id}/choice"))),
        uid,
        "admin",
    )
    .json(&json!({ "choice": choice }))
    .send()
    .await
    .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

async fn finished_build(server: &common::TestServer, uid: &str, build_id: &str) -> Value {
    for _ in 0..80 {
        let (status, body) = get_json(server, uid, &format!("/api/builds/{build_id}")).await;
        if status == 200 && matches!(body["status"].as_str(), Some("success" | "failed")) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("build {build_id} did not finish in time");
}

async fn fixes(server: &common::TestServer, uid: &str, report_id: &str) -> Value {
    let (status, body) =
        get_json(server, uid, &format!("/api/xray/reports/{report_id}/fixes")).await;
    assert_eq!(status, 200, "{body}");
    body["data"].clone()
}

/// Listens on 127.0.0.1:5000: two blocking problems Doctor fixes in the code.
fn broken_agent_zip() -> Vec<u8> {
    common::make_zip(&[
        (
            "Dockerfile",
            b"FROM python:3.12-slim\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
        (
            "main.py",
            b"import uvicorn\n\nuvicorn.run(app, host=\"127.0.0.1\", port=5000)\n",
        ),
        (
            "AgentCard.json",
            br#"{"name":"a","protocolVersion":"0.3.0","preferredTransport":"JSONRPC","skills":[{"id":"s"}]}"#,
        ),
    ])
}

/// The report of an uploaded broken agent, once its build is done.
async fn broken_upload(server: &common::TestServer, uid: &str, name: &str) -> (String, Value) {
    let queued = upload(server, uid, name, broken_agent_zip()).await;
    let build_id = queued["data"]["build_id"].as_str().unwrap().to_string();
    let build = finished_build(server, uid, &build_id).await;
    let report_id = build["xray"]["id"].as_str().unwrap().to_string();
    (report_id, build)
}

fn proposal<'a>(fixes: &'a Value, rule: &str) -> &'a Value {
    fixes["proposals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["rule_id"] == rule)
        .unwrap_or_else(|| panic!("no proposal for {rule}: {fixes}"))
}

async fn kept_key(server: &common::TestServer, report_id: &str) -> Option<String> {
    sqlx::query_scalar(
        "SELECT source_key FROM agent_doctor_kept_sources WHERE report_id = $1::uuid",
    )
    .bind(report_id)
    .fetch_optional(&server.db)
    .await
    .unwrap()
}

/// The server, and a handle on its blob store. Opened after the server starts, which sets the
/// store's address in the environment.
async fn start_with_store() -> (common::TestServer, Arc<dyn BlobStore>) {
    let server = common::TestServer::start().await;
    let store: Arc<dyn BlobStore> =
        Arc::new(nasiko_oci::storage::S3Storage::from_env("nasiko-test-artifacts".into()).await);
    (server, store)
}

#[tokio::test]
#[serial]
async fn a_blocking_upload_keeps_its_files_and_offers_fixes() {
    let (server, store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-offers").await;

    let offered = fixes(&server, &uid, &report_id).await;
    assert_eq!(offered["can_choose_doctor"], true, "{offered}");
    assert!(offered["kept_until"].is_string());
    assert!(offered["choice"].is_null());
    for rule in ["packaging.binds_localhost_only", "packaging.port_mismatch"] {
        let fix = proposal(&offered, rule);
        assert_eq!(fix["kind"], "fix", "{fix}");
        assert_eq!(fix["status"], "offered");
        assert!(fix["diff"].as_str().unwrap().contains("--- a/main.py"));
        assert!(!fix["steps"].as_array().unwrap().is_empty());
    }
    let key = kept_key(&server, &report_id).await.expect("files are kept");
    assert!(key.starts_with(nasiko_runtime::PRIVATE_KEY_PREFIX), "{key}");
    assert!(store.blob_exists(&key).await);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn choosing_doctor_rebuilds_the_fixed_agent_and_keeps_the_patch() {
    let (server, store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, first) = broken_upload(&server, &uid, "doctor-rebuilds").await;
    let key = kept_key(&server, &report_id).await.unwrap();

    let (status, started) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 202, "{started}");
    let started = &started["data"];
    let patch = started["patch"].as_str().unwrap();
    assert!(
        patch.contains("+uvicorn.run(app, host=\"0.0.0.0\", port=8000)"),
        "{patch}"
    );
    assert_eq!(started["changed_files"], json!(["main.py"]));
    // The first upload's version is taken once it deployed.
    let expected = if first["status"] == "success" {
        "1.0.1"
    } else {
        "1.0.0"
    };
    assert_eq!(started["version"], expected);

    let rebuilt = finished_build(&server, &uid, started["build_id"].as_str().unwrap()).await;
    let gaps: Vec<&str> = rebuilt["xray"]["report"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["outcome"] == "gap")
        .map(|f| f["rule_id"].as_str().unwrap())
        .collect();
    assert!(
        !gaps.contains(&"packaging.binds_localhost_only"),
        "{gaps:?}"
    );
    assert!(!gaps.contains(&"packaging.port_mismatch"), "{gaps:?}");

    let chosen = fixes(&server, &uid, &report_id).await;
    assert_eq!(chosen["choice"], "doctor");
    assert_eq!(chosen["can_choose_doctor"], false);
    assert_eq!(chosen["doctor_build_id"], started["build_id"]);
    assert_eq!(chosen["patch"].as_str(), Some(patch));
    assert_eq!(
        proposal(&chosen, "packaging.binds_localhost_only")["status"],
        "accepted"
    );
    assert!(kept_key(&server, &report_id).await.is_none());
    assert!(!store.blob_exists(&key).await);

    let (status, again) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 409, "{again}");
    assert_eq!(again["code"], "already_chosen");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn choosing_to_fix_it_myself_deletes_the_files() {
    let (server, store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-manual").await;
    let key = kept_key(&server, &report_id).await.unwrap();

    let (status, body) = choose(&server, &uid, &report_id, "manual").await;
    assert_eq!(status, 200, "{body}");
    assert!(!store.blob_exists(&key).await);
    let chosen = fixes(&server, &uid, &report_id).await;
    assert_eq!(chosen["choice"], "manual");
    assert_eq!(
        proposal(&chosen, "packaging.port_mismatch")["status"],
        "rejected"
    );

    let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 409, "{body}");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn files_past_their_time_cannot_be_fixed_and_are_swept() {
    let (server, store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-expired").await;
    let key = kept_key(&server, &report_id).await.unwrap();
    sqlx::query(
        "UPDATE agent_doctor_kept_sources SET expires_at = now() - interval '1 minute' \
         WHERE report_id = $1::uuid",
    )
    .bind(&report_id)
    .execute(&server.db)
    .await
    .unwrap();

    let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 410, "{body}");
    assert_eq!(body["code"], "files_gone");
    assert_eq!(
        fixes(&server, &uid, &report_id).await["can_choose_doctor"],
        false
    );

    let swept = nasiko_server::agents::doctor::sweep_once(&server.db, store.as_ref())
        .await
        .unwrap();
    assert!(swept >= 1);
    assert!(kept_key(&server, &report_id).await.is_none());
    assert!(!store.blob_exists(&key).await);

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_newer_upload_replaces_the_choice() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-newer").await;
    let queued = upload_as(&server, &uid, "doctor-newer", "2.0.0", broken_agent_zip()).await;
    finished_build(&server, &uid, queued["data"]["build_id"].as_str().unwrap()).await;

    let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 409, "{body}");
    assert_eq!(body["code"], "newer_version");

    server.cleanup().await;
}

/// Adds a report to the agent of `report_id`, as an image check stores one: no build behind it.
async fn add_image_report(server: &common::TestServer, report_id: &str, way_in: &str) {
    sqlx::query(
        "INSERT INTO agent_xray_reports (agent_id, way_in, verdict, rule_version, report) \
         SELECT agent_id, $2, 'can_run_unconfirmed', rule_version, '{}'::jsonb \
         FROM agent_xray_reports WHERE id = $1::uuid",
    )
    .bind(report_id)
    .bind(way_in)
    .execute(&server.db)
    .await
    .unwrap();
}

/// A version that came as an image (`nasiko push`, a deploy) has no build, and still replaces the
/// upload: Doctor must not rebuild the old files over it.
#[tokio::test]
#[serial]
async fn a_newer_image_replaces_the_choice() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-newer-image").await;
    for way_in in ["push", "deploy"] {
        sqlx::query("DELETE FROM agent_xray_reports WHERE way_in IN ('push', 'deploy')")
            .execute(&server.db)
            .await
            .unwrap();
        add_image_report(&server, &report_id, way_in).await;

        let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
        assert_eq!(status, 409, "{way_in}: {body}");
        assert_eq!(body["code"], "newer_version", "{way_in}");
    }
    let choice: Option<String> =
        sqlx::query_scalar("SELECT choice FROM agent_xray_reports WHERE id = $1::uuid")
            .bind(&report_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(choice, None, "nothing was chosen or rebuilt");
    assert!(
        kept_key(&server, &report_id).await.is_some(),
        "the files stay for a choice"
    );

    server.cleanup().await;
}

/// A re-check reads the deployed image again under new rules; it is not a new version, so the
/// upload can still be fixed.
#[tokio::test]
#[serial]
async fn a_recheck_does_not_replace_the_choice() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-recheck").await;
    add_image_report(&server, &report_id, "recheck").await;

    let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 202, "{body}");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_working_upload_keeps_nothing() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let zip = common::make_zip(&[
        (
            "Dockerfile",
            b"FROM python:3.12-slim\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
        (
            "main.py",
            b"import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n",
        ),
    ]);
    let queued = upload(&server, &uid, "doctor-fine", zip).await;
    let build = finished_build(&server, &uid, queued["data"]["build_id"].as_str().unwrap()).await;
    let report_id = build["xray"]["id"].as_str().unwrap();

    assert_eq!(
        fixes(&server, &uid, report_id).await["can_choose_doctor"],
        false
    );
    assert!(kept_key(&server, report_id).await.is_none());

    server.cleanup().await;
}

/// A zip imported from the catalog is built inside the request, with no build job for Doctor to
/// rebuild from: the report shows its problems, but Doctor is not offered and nothing is kept.
#[tokio::test]
#[serial]
async fn a_catalog_import_is_not_offered_doctor() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let package = common::make_zip(&[
        (
            "AgentCard.json",
            br#"{"name": "doctor-catalog", "version": "1.0.0"}"#,
        ),
        (
            "Dockerfile",
            b"FROM python:3.12-slim\nCOPY . .\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
        (
            "main.py",
            b"import uvicorn\n\nuvicorn.run(app, host=\"127.0.0.1\", port=5000)\n",
        ),
    ]);
    let form = reqwest::multipart::Form::new().part(
        "package",
        reqwest::multipart::Part::bytes(package).file_name("agent.zip"),
    );
    let res = common::as_superuser(
        server.client.post(server.url("/api/import/upload")),
        &uid,
        "admin",
    )
    .multipart(form)
    .send()
    .await
    .unwrap();
    assert!(res.status().is_success(), "import: {}", res.status());

    let (report_id, way_in): (String, String) = sqlx::query_as(
        "SELECT r.id::text, r.way_in FROM agent_xray_reports r JOIN agents a ON a.id = r.agent_id \
         WHERE a.name = 'doctor-catalog'",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();

    let offered = fixes(&server, &uid, &report_id).await;
    assert_eq!(offered["can_choose_doctor"], false, "{offered}");
    assert!(kept_key(&server, &report_id).await.is_none());
    // Choosing Doctor anyway is a clear refusal, not an internal error.
    let (status, body) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 410, "{body}");
    assert_eq!(body["code"], "files_gone");
    assert_eq!(way_in, "catalog");

    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn another_user_cannot_read_or_choose() {
    let (server, _store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, _) = broken_upload(&server, &uid, "doctor-private").await;
    let stranger: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('doctor-stranger', 'doctor-stranger@test.local', false) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    let stranger = stranger.to_string();

    let read = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/xray/reports/{report_id}/fixes"))),
        &stranger,
        "stranger",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), 404);
    let chose = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/xray/reports/{report_id}/choice"))),
        &stranger,
        "stranger",
    )
    .json(&json!({"choice": "doctor"}))
    .send()
    .await
    .unwrap();
    assert_eq!(chose.status(), 404);
    assert!(kept_key(&server, &report_id).await.is_some());

    server.cleanup().await;
}

/// A failed first upload deletes its agent, and its reports with it: the kept files are still
/// deleted once their time is up.
#[tokio::test]
#[serial]
async fn kept_files_of_a_deleted_agent_are_still_swept() {
    let (server, store) = start_with_store().await;
    let uid = init_admin(&server).await;
    let (report_id, build) = broken_upload(&server, &uid, "doctor-deleted").await;
    let key = kept_key(&server, &report_id).await.unwrap();
    sqlx::query("DELETE FROM agents WHERE id = $1::uuid")
        .bind(build["agent_id"].as_str().unwrap())
        .execute(&server.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_doctor_kept_sources SET expires_at = now() - interval '1 minute' \
         WHERE report_id = $1::uuid",
    )
    .bind(&report_id)
    .execute(&server.db)
    .await
    .unwrap();

    nasiko_server::agents::doctor::sweep_once(&server.db, store.as_ref())
        .await
        .unwrap();
    assert!(kept_key(&server, &report_id).await.is_none());
    assert!(!store.blob_exists(&key).await);

    server.cleanup().await;
}

/// A GitHub import fixed by Doctor also gets a pull request with the change: a branch from the
/// commit it cloned, the fixed files on it, and a pull request into the branch it cloned, opened
/// with the importer's GitHub connection.
#[tokio::test]
#[serial]
async fn a_github_import_fixed_by_doctor_gets_a_pull_request() {
    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
    let mut github = mockito::Server::new_async().await;
    let mocks = vec![
        github
            .mock("GET", format!("/repos/acme/agent/git/trees/{SHA}").as_str())
            .match_query(mockito::Matcher::Any)
            .with_body(r#"{"tree":[{"path":"main.py","mode":"100644"}]}"#)
            .create_async()
            .await,
        github
            .mock("POST", "/repos/acme/agent/git/trees")
            .match_header("authorization", "Bearer gh-token")
            .match_body(mockito::Matcher::PartialJson(json!({
                "base_tree": SHA,
                "tree": [{"path": "main.py", "mode": "100644", "type": "blob",
                          "content": "import uvicorn\n\nuvicorn.run(app, host=\"0.0.0.0\", port=8000)\n"}],
            })))
            .with_status(201)
            .with_body(r#"{"sha":"tree1"}"#)
            .create_async()
            .await,
        github
            .mock("POST", "/repos/acme/agent/git/commits")
            .match_body(mockito::Matcher::PartialJson(json!({"parents": [SHA]})))
            .with_status(201)
            .with_body(r#"{"sha":"commit1"}"#)
            .create_async()
            .await,
        github
            .mock("POST", "/repos/acme/agent/git/refs")
            .with_status(201)
            .with_body("{}")
            .create_async()
            .await,
        github
            .mock("POST", "/repos/acme/agent/pulls")
            .match_body(mockito::Matcher::PartialJson(json!({"base": "main"})))
            .with_status(201)
            .with_body(r#"{"html_url":"https://github.com/acme/agent/pull/7"}"#)
            .create_async()
            .await,
    ];
    let server = common::TestServer::start_with_github(&github.url()).await;
    let uid = init_admin(&server).await;
    let owner: Uuid = uid.parse().unwrap();
    let sealed = nasiko_secrets::SecretsCrypto::for_user(owner).encrypt("gh-token");
    sqlx::query(
        "INSERT INTO user_identities (user_id, provider, provider_id, provider_username, provider_metadata) \
         VALUES ($1, 'github', 'gh_1', 'octo', jsonb_build_object('access_token', $2::text))",
    )
    .bind(owner)
    .bind(sealed)
    .execute(&server.db)
    .await
    .unwrap();

    let (report_id, build) = broken_upload(&server, &uid, "doctor-github").await;
    // The import recorded where its files came from (`execute_github_clone_and_deploy`).
    sqlx::query(
        "INSERT INTO agent_doctor_github_sources (build_id, repo, branch, base_sha) \
         VALUES ($1::uuid, 'acme/agent', 'main', $2)",
    )
    .bind(build["id"].as_str().unwrap())
    .bind(SHA)
    .execute(&server.db)
    .await
    .unwrap();

    let (status, started) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 202, "{started}");
    assert_eq!(
        started["data"]["pull_request_url"],
        "https://github.com/acme/agent/pull/7"
    );
    for mock in mocks {
        mock.assert_async().await;
    }
    let chosen = fixes(&server, &uid, &report_id).await;
    assert_eq!(
        chosen["pull_request_url"],
        "https://github.com/acme/agent/pull/7"
    );
    assert!(chosen["pull_request_error"].is_null());

    server.cleanup().await;
}

/// Without a GitHub connection the pull request cannot be opened: the rebuild still runs, and the
/// report says why there is no pull request.
#[tokio::test]
#[serial]
async fn a_github_import_without_a_connection_is_rebuilt_without_a_pull_request() {
    let github = mockito::Server::new_async().await;
    let server = common::TestServer::start_with_github(&github.url()).await;
    let uid = init_admin(&server).await;
    let (report_id, build) = broken_upload(&server, &uid, "doctor-github-off").await;
    sqlx::query(
        "INSERT INTO agent_doctor_github_sources (build_id, repo, branch, base_sha) \
         VALUES ($1::uuid, 'acme/agent', 'main', '0123456789abcdef0123456789abcdef01234567')",
    )
    .bind(build["id"].as_str().unwrap())
    .execute(&server.db)
    .await
    .unwrap();

    let (status, started) = choose(&server, &uid, &report_id, "doctor").await;
    assert_eq!(status, 202, "{started}");
    assert!(started["data"]["build_id"].is_string());
    assert_eq!(
        started["data"]["pull_request_error"],
        "the agent's owner has not connected GitHub"
    );

    server.cleanup().await;
}

/// A user who is not a superuser.
async fn member(server: &common::TestServer, name: &str) -> String {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) VALUES ($1, $2, false) RETURNING id",
    )
    .bind(name)
    .bind(format!("{name}@test.local"))
    .fetch_one(&server.db)
    .await
    .unwrap();
    id.to_string()
}

/// A member uploads a broken agent of their own; its report, once the build is done.
async fn member_upload(server: &common::TestServer, admin: &str, uid: &str, name: &str) -> String {
    let form = reqwest::multipart::Form::new()
        .text("name", name.to_string())
        .text("version_tag", "1.0.0")
        .part(
            "source",
            reqwest::multipart::Part::bytes(broken_agent_zip()).file_name("agent.zip"),
        );
    let res = common::as_member(
        server.client.post(server.url("/api/agents/upload")),
        uid,
        "doctor-owner",
    )
    .multipart(form)
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 202);
    let queued: Value = res.json().await.unwrap();
    let build_id = queued["data"]["build_id"].as_str().unwrap();
    let build = finished_build(server, admin, build_id).await;
    build["xray"]["id"].as_str().unwrap().to_string()
}

async fn member_choose(
    server: &common::TestServer,
    uid: &str,
    report_id: &str,
    choice: &str,
) -> (u16, Value) {
    let res = common::as_member(
        server
            .client
            .post(server.url(&format!("/api/xray/reports/{report_id}/choice"))),
        uid,
        "doctor-owner",
    )
    .json(&json!({ "choice": choice }))
    .send()
    .await
    .unwrap();
    let status = res.status().as_u16();
    (status, res.json().await.unwrap_or(Value::Null))
}

/// A superuser reads another user's fixes but cannot choose: Doctor would rebuild and redeploy the
/// owner's agent, and for a GitHub import open a pull request with the owner's GitHub token.
/// Choosing "manual" would delete the owner's kept files.
#[tokio::test]
#[serial]
async fn a_superuser_cannot_choose_for_the_owner() {
    let (server, _store) = start_with_store().await;
    let admin = init_admin(&server).await;
    let owner = member(&server, "doctor-owner").await;
    let report_id = member_upload(&server, &admin, &owner, "doctor-not-yours").await;

    let fixes_for_admin = fixes(&server, &admin, &report_id).await;
    assert_eq!(
        fixes_for_admin["can_choose_doctor"], false,
        "{fixes_for_admin}"
    );
    for choice in ["doctor", "manual"] {
        let (status, body) = choose(&server, &admin, &report_id, choice).await;
        assert_eq!(status, 403, "{choice}: {body}");
        assert_eq!(body["code"], "owner_only", "{choice}");
    }
    let choice: Option<String> =
        sqlx::query_scalar("SELECT choice FROM agent_xray_reports WHERE id = $1::uuid")
            .bind(&report_id)
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(choice, None, "nothing was chosen");
    assert!(
        kept_key(&server, &report_id).await.is_some(),
        "the owner's files are still kept"
    );

    server.cleanup().await;
}

/// The owner chooses for their own agent without being a superuser.
#[tokio::test]
#[serial]
async fn the_owner_chooses_for_their_own_agent() {
    let (server, _store) = start_with_store().await;
    let admin = init_admin(&server).await;
    let owner = member(&server, "doctor-owner").await;
    let report_id = member_upload(&server, &admin, &owner, "doctor-mine").await;

    let read = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/xray/reports/{report_id}/fixes"))),
        &owner,
        "doctor-owner",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(read.status(), 200);
    let fixes: Value = read.json().await.unwrap();
    assert_eq!(fixes["data"]["can_choose_doctor"], true, "{fixes}");

    let (status, body) = member_choose(&server, &owner, &report_id, "doctor").await;
    assert_eq!(status, 202, "{body}");

    server.cleanup().await;
}

/// A blob store in memory that holds Doctor's keeping of an upload's files until released.
#[derive(Default)]
struct HeldKeep {
    blobs: std::sync::Mutex<std::collections::HashMap<String, bytes::Bytes>>,
    keeping: std::sync::atomic::AtomicBool,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl BlobStore for HeldKeep {
    async fn put_blob(
        &self,
        key: &str,
        data: bytes::Bytes,
    ) -> Result<i64, nasiko_runtime::BlobStoreError> {
        if key.contains("xray-source:") {
            self.keeping
                .store(true, std::sync::atomic::Ordering::SeqCst);
            self.release.notified().await;
        }
        let len = data.len() as i64;
        self.blobs.lock().unwrap().insert(key.to_string(), data);
        Ok(len)
    }
    async fn get_blob(&self, key: &str) -> Result<bytes::Bytes, nasiko_runtime::BlobStoreError> {
        self.blobs
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or_else(|| nasiko_runtime::BlobStoreError::NotFound(key.to_string()))
    }
    async fn delete_blob(&self, key: &str) -> Result<(), nasiko_runtime::BlobStoreError> {
        self.blobs.lock().unwrap().remove(key);
        Ok(())
    }
    async fn blob_exists(&self, key: &str) -> bool {
        self.blobs.lock().unwrap().contains_key(key)
    }
    async fn blob_size(&self, key: &str) -> Result<i64, nasiko_runtime::BlobStoreError> {
        Ok(self.get_blob(key).await?.len() as i64)
    }
    async fn presigned_get_url(
        &self,
        _: &str,
        _: u64,
    ) -> Result<String, nasiko_runtime::BlobStoreError> {
        Ok(String::new())
    }
    async fn ensure_bucket(&self, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Doctor works beside the image build: while it is held keeping the upload's files, the build
/// has already started. Before, the build waited for Doctor to finish.
#[tokio::test]
#[serial]
async fn the_build_does_not_wait_for_doctor() {
    use std::sync::atomic::Ordering::SeqCst;
    let store = Arc::new(HeldKeep::default());
    let server = common::TestServer::start_with_storage(store.clone()).await;
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "doctor-beside", broken_agent_zip()).await;
    let build_id = queued["data"]["build_id"].as_str().unwrap().to_string();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while !store.keeping.load(SeqCst) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Doctor never kept the files"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while server.runtime.builds_started() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the image build waited for Doctor"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    store.release.notify_one();
    let build = finished_build(&server, &uid, &build_id).await;
    let report_id = build["xray"]["id"].as_str().unwrap().to_string();
    assert!(
        kept_key(&server, &report_id).await.is_some(),
        "Doctor still kept the files once released"
    );
    assert_eq!(
        fixes(&server, &uid, &report_id).await["can_choose_doctor"],
        true
    );

    server.cleanup().await;
}

/// The sweeper of kept files runs while X-ray is off, so files kept before it was turned off are
/// still deleted when their time is up. Seen as its leader holding the sweep lock.
#[tokio::test]
#[serial]
async fn the_sweeper_runs_while_xray_is_off() {
    let server = common::TestServer::start_with(|config| config.xray_enabled = false).await;
    let (class, id) = nasiko_server::agents::doctor::SWEEP_LOCK.pg_keys();

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let held: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks \
             WHERE locktype = 'advisory' AND granted AND objsubid = 2 \
               AND classid = ($1::bigint & 4294967295)::oid \
               AND objid = ($2::bigint & 4294967295)::oid \
               AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        )
        .bind(i64::from(class))
        .bind(i64::from(id))
        .fetch_one(&server.db)
        .await
        .unwrap();
        if held == 1 {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "no sweeper of kept files runs while X-ray is off"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    server.cleanup().await;
}
