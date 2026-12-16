//! Agent X-ray in the server (`agents::xray`): the build worker checks an uploaded agent's source
//! before building it, and the report is served on the build and on the agent.
//!
//! Requires infra (Postgres, Redis, S3 - see TEST_PG_URL / TEST_REDIS_URL / TEST_S3_ENDPOINT):
//!   cargo test -p nasiko-server --test agent_xray -- --test-threads=1

mod common;

use std::time::Duration;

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

async fn upload(
    server: &common::TestServer,
    uid: &str,
    name: &str,
    env: Value,
    zip: Vec<u8>,
) -> Value {
    let form = reqwest::multipart::Form::new()
        .text("name", name.to_string())
        .text("version_tag", "1.0.0")
        .text("env", env.to_string())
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

/// The build once it is finished, with its report.
async fn finished_build(server: &common::TestServer, uid: &str, build_id: &str) -> Value {
    for _ in 0..60 {
        let (status, body) = get_json(server, uid, &format!("/api/builds/{build_id}")).await;
        if status == 200 && matches!(body["status"].as_str(), Some("success" | "failed")) {
            return body;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("build {build_id} did not finish in time");
}

/// An agent with three problems X-ray must name: a hardcoded port the platform does not route
/// to, a read of a variable the deploy does not set, and no agent card. `UPLOADED_KEY` is given
/// by the upload's own `env` field, and `OPENAI_API_KEY` by the platform: neither is a problem.
fn broken_agent_zip() -> Vec<u8> {
    common::make_zip(&[
        (
            "Dockerfile",
            b"FROM python:3.12-slim\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
        (
            "main.py",
            b"import os\n\
              key = os.environ[\"UPLOADED_KEY\"]\n\
              missing = os.environ[\"NOT_PROVIDED\"]\n\
              uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
        ),
    ])
}

#[tokio::test]
#[serial]
async fn an_upload_gets_a_report_before_its_build() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let queued = upload(
        &server,
        &uid,
        "xray-broken",
        json!({"UPLOADED_KEY": "secret-value"}),
        broken_agent_zip(),
    )
    .await;
    let build_id = queued["data"]["build_id"].as_str().unwrap().to_string();
    let agent_id = queued["data"]["agent_id"].as_str().unwrap().to_string();

    let build = finished_build(&server, &uid, &build_id).await;
    let xray = &build["xray"];
    assert_eq!(xray["way_in"], "upload");
    assert_eq!(xray["verdict"], "cannot_run");
    assert_eq!(xray["language"], "python");
    assert!(xray["error"].is_null());
    assert!(xray["summary"].as_str().unwrap().contains("To fix:"));

    let findings = xray["report"]["findings"].as_array().unwrap();
    let detail_of = |rule: &str| {
        findings
            .iter()
            .find(|f| f["rule_id"] == rule)
            .map(|f| f["detail"].as_str().unwrap().to_string())
    };
    assert!(
        detail_of("packaging.port_mismatch")
            .unwrap()
            .contains("5000")
    );
    assert!(detail_of("invocation.no_agent_card").is_some());
    let unset = findings
        .iter()
        .filter(|f| f["rule_id"] == "config_env.unknown_env_var")
        .map(|f| f["detail"].as_str().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(unset.len(), 1, "{unset:?}");
    assert!(unset[0].contains("NOT_PROVIDED"));
    // The env field's value is never read or stored, only its name.
    assert!(!build.to_string().contains("secret-value"));

    // The same report on the agent.
    let (status, latest) = get_json(&server, &uid, &format!("/api/agents/{agent_id}/xray")).await;
    assert_eq!(status, 200);
    assert_eq!(latest["data"]["id"], xray["id"]);

    // One row per finding, for counting by rule.
    let report_id: Uuid = xray["id"].as_str().unwrap().parse().unwrap();
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT rule_id, outcome FROM agent_xray_findings WHERE report_id = $1 ORDER BY position",
    )
    .bind(report_id)
    .fetch_all(&server.db)
    .await
    .unwrap();
    assert_eq!(rows.len(), findings.len());
    assert!(rows.contains(&("packaging.port_mismatch".into(), "gap".into())));
}

/// A report quotes the agent's source: only its owner (or a superuser) reads it.
#[tokio::test]
#[serial]
async fn another_user_cannot_read_an_agents_report() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-private", json!({}), broken_agent_zip()).await;
    let build_id = queued["data"]["build_id"].as_str().unwrap();
    let agent_id = queued["data"]["agent_id"].as_str().unwrap();
    finished_build(&server, &uid, build_id).await;

    let stranger: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('xray-stranger', 'xray-stranger@test.local', false) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    let stranger = stranger.to_string();
    let res = common::as_member(
        server
            .client
            .get(server.url(&format!("/api/agents/{agent_id}/xray"))),
        &stranger,
        "stranger",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 404);
    let refusal: Value = res.json().await.unwrap();
    assert_eq!(refusal["code"], "agent_not_found");
}

/// A retried build job checks the source again: the build keeps one report, the latest, and its
/// findings are replaced, not added to. A check that did not finish is stored as such.
#[tokio::test]
#[serial]
async fn a_build_keeps_one_report_across_retries() {
    use nasiko_server::agents::xray::{Outcome, WayIn, store};

    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-retry", json!({}), broken_agent_zip()).await;
    let build_id: Uuid = queued["data"]["build_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let agent_id: Uuid = queued["data"]["agent_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    finished_build(&server, &uid, &build_id.to_string()).await;

    let failed = Outcome::Failed("The check did not finish within 30 seconds.".into());
    store(&server.db, agent_id, Some(build_id), WayIn::Upload, &failed)
        .await
        .unwrap();

    let (reports, findings): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM agent_xray_reports WHERE agent_id = $1), \
                (SELECT count(*) FROM agent_xray_findings f JOIN agent_xray_reports r \
                   ON r.id = f.report_id WHERE r.agent_id = $1)",
    )
    .bind(agent_id)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!((reports, findings), (1, 0));

    let (_, build) = get_json(&server, &uid, &format!("/api/builds/{build_id}")).await;
    assert!(build["xray"]["report"].is_null());
    assert!(build["xray"]["verdict"].is_null());
    assert!(
        build["xray"]["error"]
            .as_str()
            .unwrap()
            .contains("did not finish")
    );
}

/// A stand-in for a deployed agent: serves `card` at the well-known path. Returns its address.
async fn serve_agent(card: Value) -> String {
    let app = axum::Router::new().route(
        "/.well-known/agent-card.json",
        axum::routing::get(move || {
            let card = card.clone();
            async move { axum::Json(card) }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

/// The build's report once the live check has added to it.
async fn live_checked(server: &common::TestServer, uid: &str, build_id: &str) -> Value {
    for _ in 0..80 {
        let (_, build) = get_json(server, uid, &format!("/api/builds/{build_id}")).await;
        if !build["xray"]["report"]["attestation"].is_null() {
            return build["xray"].clone();
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("build {build_id} got no live check");
}

fn live_outcome(xray: &Value, rule: &str) -> Option<String> {
    xray["report"]["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["stage"] == "after_deploy" && f["rule_id"] == rule)
        .map(|f| f["outcome"].as_str().unwrap().to_string())
}

/// After the deploy, the live check knocks on the running agent and reads its card, and the
/// report says what it saw: it answered in time, it serves a card, the card lists no skills.
#[tokio::test]
#[serial]
async fn a_deployed_agent_is_checked_live() {
    let server = common::TestServer::start().await;
    let agent = serve_agent(json!({"name": "live", "skills": []})).await;
    server.runtime.set_endpoint(&agent);
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-live", json!({}), broken_agent_zip()).await;
    let build_id = queued["data"]["build_id"].as_str().unwrap();

    let xray = live_checked(&server, &uid, build_id).await;

    let attestation = &xray["report"]["attestation"];
    assert_eq!(attestation["reachable"], true);
    assert_eq!(attestation["card_served"], true);
    assert_eq!(attestation["card_skills"], 0);
    assert_eq!(attestation["endpoint"], agent.as_str());
    assert!(attestation["startup"]["took_secs"].as_u64().unwrap() < 30);
    assert_eq!(
        attestation["startup"]["budget_secs"],
        server.state.config.agent_startup_budget_secs
    );
    assert_eq!(
        live_outcome(&xray, "packaging.port_mismatch").as_deref(),
        Some("pass")
    );
    assert_eq!(
        live_outcome(&xray, "packaging.slow_startup").as_deref(),
        Some("pass")
    );
    assert_eq!(
        live_outcome(&xray, "invocation.no_agent_card").as_deref(),
        Some("pass")
    );
    assert_eq!(
        live_outcome(&xray, "invocation.card_without_skills").as_deref(),
        Some("gap")
    );
    // What the files predicted is kept, to count false alarms by.
    assert_eq!(xray["report"]["static_verdict"], "cannot_run");

    // The finding rows follow the report.
    let report_id: Uuid = xray["id"].as_str().unwrap().parse().unwrap();
    let live_rows: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM agent_xray_findings WHERE report_id = $1 AND stage = 'after_deploy'",
    )
    .bind(report_id)
    .fetch_one(&server.db)
    .await
    .unwrap();
    assert_eq!(live_rows, 5);
}

/// Nothing answers where the platform routes: the agent cannot run, whatever the files said.
#[tokio::test]
#[serial]
async fn an_agent_that_never_answers_cannot_run() {
    let server =
        common::TestServer::start_with(|config| config.agent_startup_budget_secs = 1).await;
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let nowhere = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    server.runtime.set_endpoint(&nowhere);
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-dead", json!({}), broken_agent_zip()).await;
    let build_id = queued["data"]["build_id"].as_str().unwrap();

    let xray = live_checked(&server, &uid, build_id).await;

    assert_eq!(xray["report"]["attestation"]["reachable"], false);
    assert!(xray["report"]["attestation"]["startup"].is_null());
    assert_eq!(xray["verdict"], "cannot_run");
    assert_eq!(
        live_outcome(&xray, "packaging.port_mismatch").as_deref(),
        Some("gap")
    );
    assert_eq!(live_outcome(&xray, "invocation.no_agent_card"), None);
}

/// The reports stored for the agent named `name`, oldest first, once there are `count`.
async fn reports_of(server: &common::TestServer, name: &str, count: usize) -> Vec<(String, Value)> {
    for _ in 0..80 {
        let rows: Vec<(String, Option<Value>)> = sqlx::query_as(
            "SELECT r.way_in, r.report FROM agent_xray_reports r JOIN agents a ON a.id = r.agent_id \
             WHERE a.name = $1 ORDER BY r.created_at",
        )
        .bind(name)
        .fetch_all(&server.db)
        .await
        .unwrap();
        if rows.len() >= count {
            return rows
                .into_iter()
                .map(|(way_in, report)| (way_in, report.unwrap_or(Value::Null)))
                .collect();
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("no {count} reports for {name}");
}

/// The catalog's own import builds and deploys outside the build worker: it checks the source
/// too, and the live check follows its deploy.
#[tokio::test]
#[serial]
async fn a_catalog_import_gets_a_report_and_a_live_check() {
    let server = common::TestServer::start().await;
    server
        .runtime
        .set_endpoint(&serve_agent(json!({"name": "imported", "skills": [{"id": "a"}]})).await);
    let uid = init_admin(&server).await;
    let package = common::make_zip(&[
        (
            "AgentCard.json",
            br#"{"name": "xray-imported", "version": "1.0.0"}"#,
        ),
        (
            "Dockerfile",
            b"FROM python:3.12-slim\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
        ),
        (
            "main.py",
            b"uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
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

    let reports = reports_of(&server, "xray-imported", 1).await;
    assert_eq!(reports.len(), 1);
    let (way_in, report) = &reports[0];
    assert_eq!(way_in, "catalog");
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["rule_id"] == "packaging.port_mismatch" && f["stage"] == "source"),
        "{findings:?}"
    );
    // The live check lands on the same report.
    for _ in 0..80 {
        let reports = reports_of(&server, "xray-imported", 1).await;
        if !reports[0].1["attestation"].is_null() {
            assert_eq!(reports[0].1["attestation"]["card_skills"], 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the catalog import got no live check");
}

/// `POST /api/builds` builds an image from source without deploying it: the source is checked,
/// and the report names who asked for the build.
#[tokio::test]
#[serial]
async fn a_build_without_deploy_gets_a_report() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-built", json!({}), broken_agent_zip()).await;
    let agent_id = queued["data"]["agent_id"].as_str().unwrap().to_string();
    finished_build(&server, &uid, queued["data"]["build_id"].as_str().unwrap()).await;

    let form = reqwest::multipart::Form::new()
        .text("agent_id", agent_id)
        .text("version_tag", "1.0.1")
        .part(
            "source",
            reqwest::multipart::Part::bytes(broken_agent_zip()).file_name("agent.zip"),
        );
    let res = common::as_superuser(server.client.post(server.url("/api/builds")), &uid, "admin")
        .multipart(form)
        .send()
        .await
        .unwrap();
    assert!(res.status().is_success(), "build: {}", res.status());

    let reports = reports_of(&server, "xray-built", 2).await;
    assert_eq!(reports[1].0, "build");
    assert_eq!(reports[1].1["verdict"], "cannot_run");
}

/// `XRAY_ENABLED` off: no report is made, and the upload builds as before.
#[tokio::test]
#[serial]
async fn x_ray_switched_off_makes_no_report() {
    let server = common::TestServer::start_with(|config| config.xray_enabled = false).await;
    let uid = init_admin(&server).await;
    let queued = upload(&server, &uid, "xray-off", json!({}), broken_agent_zip()).await;
    let build = finished_build(&server, &uid, queued["data"]["build_id"].as_str().unwrap()).await;
    assert_eq!(build["status"], "success");
    assert!(build["xray"].is_null(), "{build}");
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_xray_reports")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(reports, 0);
}

/// A blob's digest, as the registry names it.
fn digest_of(bytes: &[u8]) -> String {
    use sha2::Digest;
    format!("sha256:{}", hex::encode(sha2::Sha256::digest(bytes)))
}

/// Pushes a one-layer image into the platform's registry: `files` under `/app`, its working
/// directory, built for `architecture`. Returns the reference to register it under.
async fn push_image(
    server: &common::TestServer,
    repository: &str,
    architecture: &str,
    files: &[(&str, &[u8])],
) -> String {
    use std::io::Write;
    let mut layer = tar::Builder::new(Vec::new());
    for (name, body) in files {
        let mut header = tar::Header::new_gnu();
        header.set_size(body.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        layer
            .append_data(&mut header, format!("app/{name}"), *body)
            .unwrap();
    }
    let mut gzip = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gzip.write_all(&layer.into_inner().unwrap()).unwrap();
    let layer = gzip.finish().unwrap();
    let config = serde_json::to_vec(&json!({
        "os": "linux",
        "architecture": architecture,
        "config": {
            "WorkingDir": "/app",
            "Cmd": ["python", "main.py"],
            "Env": ["PORT=8000", "BAKED_SECRET=sk-baked-into-the-image"],
            "ExposedPorts": {"8000/tcp": {}},
        },
    }))
    .unwrap();

    let oci = nasiko_oci::OciState::new(
        server.db.clone(),
        server.state.oci_storage.clone(),
        String::new(),
    );
    for blob in [&config, &layer] {
        nasiko_oci::ops::upload_blob_monolithic(
            &oci,
            repository,
            bytes::Bytes::from(blob.clone()),
            &digest_of(blob),
        )
        .await
        .unwrap();
    }
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": {"mediaType": "application/vnd.oci.image.config.v1+json",
                   "digest": digest_of(&config), "size": config.len()},
        "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip",
                    "digest": digest_of(&layer), "size": layer.len()}],
    }))
    .unwrap();
    nasiko_oci::ops::put_manifest(
        &oci,
        repository,
        "1.0.0",
        "application/vnd.oci.image.manifest.v1+json",
        &manifest,
    )
    .await
    .unwrap();
    format!("{repository}:1.0.0")
}

/// `nasiko push` registers an image already in the platform's registry: X-ray reads the agent's
/// own folder out of it, as it reads an upload, and adds the platform rule. A secret baked into
/// the image never reaches the report.
#[tokio::test]
#[serial]
async fn a_pushed_image_gets_a_report() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let image = push_image(
        &server,
        "nasiko/xray-pushed",
        "arm64",
        &[(
            "main.py",
            b"import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
        )],
    )
    .await;
    let res = common::as_superuser(server.client.post(server.url("/api/agents")), &uid, "admin")
        .json(&json!({"name": "xray-pushed", "image": image}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);

    let reports = reports_of(&server, "xray-pushed", 1).await;
    let (way_in, report) = &reports[0];
    assert_eq!(way_in, "push");
    assert_eq!(report["language"], "python");
    assert_eq!(report["verdict"], "cannot_run");
    let findings = report["findings"].as_array().unwrap();
    let fired = |rule: &str, stage: &str| {
        findings
            .iter()
            .any(|f| f["rule_id"] == rule && f["stage"] == stage && f["outcome"] == "gap")
    };
    assert!(fired("packaging.image_wrong_arch", "image"), "{findings:?}");
    assert!(fired("packaging.port_mismatch", "source"), "{findings:?}");
    assert!(
        !report.to_string().contains("sk-baked-into-the-image"),
        "a baked-in secret reached the report"
    );
}

/// `nasiko deploy` (`POST /api/containers`) of an image, as the superuser.
async fn deploy_image(server: &common::TestServer, uid: &str, name: &str, image: &str) {
    let res = common::as_superuser(
        server.client.post(server.url("/api/containers")),
        uid,
        "admin",
    )
    .json(&json!({"name": name, "image": image}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 201, "{}", res.text().await.unwrap());
}

/// Registers `image` as the agent `name`, as `nasiko push` does.
async fn register_image(server: &common::TestServer, uid: &str, name: &str, image: &str) {
    let res = common::as_superuser(server.client.post(server.url("/api/agents")), uid, "admin")
        .json(&json!({"name": name, "image": image}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
}

/// The reports of `name` once the live check has added to the latest one.
async fn live_checked_reports(server: &common::TestServer, name: &str) -> Vec<(String, Value)> {
    for _ in 0..80 {
        let reports = reports_of(server, name, 1).await;
        if !reports.last().unwrap().1["attestation"].is_null() {
            return reports;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("{name} got no live check");
}

const LISTENS_ON_5000: &[(&str, &[u8])] = &[(
    "main.py",
    b"import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
)];

/// TRD Q11 (decided 2026-12-11): `nasiko deploy` of an image the agent did not run before is a way
/// in. Its files are checked, then the running agent.
#[tokio::test]
#[serial]
async fn deploying_a_new_image_checks_it_then_checks_it_live() {
    let server = common::TestServer::start().await;
    let agent = serve_agent(json!({"name": "deployed", "skills": [{"id": "s"}]})).await;
    server.runtime.set_endpoint(&agent);
    let uid = init_admin(&server).await;
    let first = push_image(&server, "nasiko/xray-deploy-a", "amd64", LISTENS_ON_5000).await;
    register_image(&server, &uid, "xray-deploy", &first).await;
    reports_of(&server, "xray-deploy", 1).await;

    let second = push_image(&server, "nasiko/xray-deploy-b", "amd64", LISTENS_ON_5000).await;
    deploy_image(&server, &uid, "xray-deploy", &second).await;

    let reports = live_checked_reports(&server, "xray-deploy").await;
    assert_eq!(reports.len(), 2, "{reports:?}");
    let (way_in, report) = &reports[1];
    assert_eq!(way_in, "deploy");
    assert_eq!(report["attestation"]["reachable"], true);
    assert_eq!(report["attestation"]["endpoint"], agent.as_str());
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["rule_id"] == "packaging.port_mismatch" && f["stage"] == "source"),
        "{findings:?}"
    );
}

/// `nasiko push` then `nasiko deploy` of the same image: the push already checked it, so the
/// deploy adds the live check to that report and no second report.
#[tokio::test]
#[serial]
async fn deploying_a_pushed_image_adds_only_the_live_check() {
    let server = common::TestServer::start().await;
    let agent = serve_agent(json!({"name": "pushed", "skills": [{"id": "s"}]})).await;
    server.runtime.set_endpoint(&agent);
    let uid = init_admin(&server).await;
    let image = push_image(&server, "nasiko/xray-push-deploy", "amd64", LISTENS_ON_5000).await;
    register_image(&server, &uid, "xray-push-deploy", &image).await;
    reports_of(&server, "xray-push-deploy", 1).await;

    deploy_image(&server, &uid, "xray-push-deploy", &image).await;

    let reports = live_checked_reports(&server, "xray-push-deploy").await;
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert_eq!(reports[0].0, "push");
    assert_eq!(reports[0].1["attestation"]["card_served"], true);
}

/// A pushed image is never patched: Doctor offers steps for each problem, and nothing to choose.
#[tokio::test]
#[serial]
async fn a_pushed_image_gets_steps_only() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let image = push_image(&server, "nasiko/xray-steps", "amd64", LISTENS_ON_5000).await;
    register_image(&server, &uid, "xray-steps", &image).await;
    reports_of(&server, "xray-steps", 1).await;
    let report_id: Uuid = sqlx::query_scalar(
        "SELECT r.id FROM agent_xray_reports r JOIN agents a ON a.id = r.agent_id \
         WHERE a.name = 'xray-steps'",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();

    let mut fixes = Value::Null;
    for _ in 0..40 {
        let (status, body) = get_json(
            &server,
            &uid,
            &format!("/api/xray/reports/{report_id}/fixes"),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        if !body["data"]["proposals"].as_array().unwrap().is_empty() {
            fixes = body["data"].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    let proposals = fixes["proposals"].as_array().expect("steps were stored");
    assert!(
        proposals
            .iter()
            .any(|p| p["rule_id"] == "packaging.port_mismatch"),
        "{proposals:?}"
    );
    for proposal in proposals {
        assert_eq!(proposal["kind"], "guide", "{proposal}");
        assert!(proposal["diff"].is_null());
        assert!(!proposal["steps"].as_array().unwrap().is_empty());
    }
    assert_eq!(fixes["can_choose_doctor"], false);
}

/// An image on a host other than the platform's registry is never fetched: no report.
#[tokio::test]
#[serial]
async fn an_image_on_another_host_gets_no_report() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let res = common::as_superuser(server.client.post(server.url("/api/agents")), &uid, "admin")
        .json(&json!({"name": "xray-elsewhere", "image": "ghcr.io/someone/agent:1.0.0"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    tokio::time::sleep(Duration::from_secs(2)).await;
    let reports: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_xray_reports")
        .fetch_one(&server.db)
        .await
        .unwrap();
    assert_eq!(reports, 0);
}

/// A stand-in for an agent running outside Nasiko: its card names its endpoint.
async fn serve_external(skills: Value) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let card = json!({
        "name": "xray-external",
        "description": "Runs elsewhere",
        "version": "1.0.0",
        "url": format!("{base}/a2a"),
        "protocolVersion": "0.3.0",
        "skills": skills,
    });
    let app = axum::Router::new().route(
        "/.well-known/agent-card.json",
        axum::routing::get(move || {
            let card = card.clone();
            async move { axum::Json(card) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// An external agent has no files: its report is what registering it saw at its address, and
/// Sync adds another. Neither is a prediction X-ray made.
#[tokio::test]
#[serial]
async fn an_external_agent_is_recorded_from_what_registering_saw() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let base = serve_external(json!([{"id": "weather", "name": "Weather"}])).await;
    let res = common::as_superuser(
        server.client.post(server.url("/api/agents/external")),
        &uid,
        "admin",
    )
    .json(&json!({"url": base}))
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 201);
    let body: Value = res.json().await.unwrap();
    let agent_id = body["data"]["agent_id"].as_str().unwrap().to_string();

    let reports = reports_of(&server, "xray-external", 1).await;
    let (way_in, report) = &reports[0];
    assert_eq!(way_in, "external");
    assert_eq!(report["verdict"], "can_run_confirmed");
    assert!(report["static_verdict"].is_null(), "{report}");
    assert_eq!(report["attestation"]["reachable"], true);
    assert_eq!(report["attestation"]["card_skills"], 1);

    let res = common::as_superuser(
        server
            .client
            .post(server.url(&format!("/api/agents/{agent_id}/sync"))),
        &uid,
        "admin",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    assert_eq!(
        reports_of(&server, "xray-external", 2).await[1].0,
        "external"
    );
}

/// A platform agent deployed at startup: its image is read from the platform's registry and the
/// live check follows its deploy on the same report. A redeploy of the same image adds none.
#[tokio::test]
#[serial]
async fn a_seeded_agent_is_checked_and_checked_live() {
    let server = common::TestServer::start().await;
    init_admin(&server).await;
    server
        .runtime
        .set_endpoint(&serve_agent(json!({"name": "seeded", "skills": [{"id": "a"}]})).await);
    let image = push_image(
        &server,
        "nasiko/xray-seeded",
        "amd64",
        &[(
            "main.py",
            b"import os, uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.environ[\"PORT\"]))\n",
        )],
    )
    .await;
    let seed = || nasiko_server::seed::InternalAgentSeed {
        name: "xray-seeded".into(),
        image: image.clone(),
        force_pull: false,
        env: std::collections::HashMap::new(),
        public: false,
        listed: false,
        writable_path: None,
    };
    nasiko_server::seed::seed_internal_agent(&server.state, seed()).await;

    for _ in 0..80 {
        let reports = reports_of(&server, "xray-seeded", 1).await;
        let (way_in, report) = &reports[0];
        assert_eq!(way_in, "seed");
        if !report["attestation"].is_null() {
            assert_eq!(report["verdict"], "can_run_confirmed", "{report}");
            assert_eq!(report["attestation"]["card_skills"], 1);
            // Seeded again, same image: no second report.
            let mut forced = seed();
            forced.force_pull = true;
            nasiko_server::seed::seed_internal_agent(&server.state, forced).await;
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(reports_of(&server, "xray-seeded", 1).await.len(), 1);
            return;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    panic!("the seeded agent got no live check");
}

/// The rule list is the crate's own, for any signed-in user: the upload page and the report say
/// the same words.
#[tokio::test]
#[serial]
async fn the_rules_are_listed_for_anyone_signed_in() {
    let server = common::TestServer::start().await;
    init_admin(&server).await;
    let member: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('xray-member', 'xray-member@test.local', false) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    let res = common::as_member(
        server.client.get(server.url("/api/xray/rules")),
        &member.to_string(),
        "xray-member",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 200);
    let body: Value = res.json().await.unwrap();
    assert_eq!(
        body["data"]["rules_version"],
        nasiko_xray::rules::RULE_VERSION
    );
    let rules = body["data"]["rules"].as_array().unwrap();
    assert_eq!(rules.len(), nasiko_xray::rules::RULES.len());
    let port = rules
        .iter()
        .find(|r| r["id"] == "packaging.port_mismatch")
        .unwrap();
    assert_eq!(port["effect"], "blocks");
    assert!(port["message"].as_str().unwrap().contains("PORT"));
}

/// An agent with no report yet answers `null`, not an error.
#[tokio::test]
#[serial]
async fn an_agent_without_a_report_answers_null() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let res = common::as_superuser(server.client.post(server.url("/api/agents")), &uid, "admin")
        .json(&json!({"name": "xray-none"}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    let agent: Value = res.json().await.unwrap();
    let path = format!("/api/agents/{}/xray", agent["id"].as_str().unwrap());
    let (status, body) = get_json(&server, &uid, &path).await;
    assert_eq!(status, 200);
    assert_eq!(body, json!({"data": null}));
}

/// The PRD's metrics, for superusers: a file finding the live check passed is a false alarm of
/// its rule, and a live-checked build counts toward the time to a running agent.
#[tokio::test]
#[serial]
async fn the_metrics_count_false_alarms_and_time_to_running() {
    let server = common::TestServer::start().await;
    let agent = serve_agent(json!({"name": "live", "skills": [{"id": "a"}]})).await;
    server.runtime.set_endpoint(&agent);
    let uid = init_admin(&server).await;
    let queued = upload(
        &server,
        &uid,
        "xray-measured",
        json!({}),
        broken_agent_zip(),
    )
    .await;
    let build_id = queued["data"]["build_id"].as_str().unwrap();
    live_checked(&server, &uid, build_id).await;

    let (status, body) = get_json(&server, &uid, "/api/xray/metrics?days=7").await;
    assert_eq!(status, 200, "{body}");
    let metrics = &body["data"];
    assert_eq!(metrics["days"], 7);
    assert_eq!(metrics["reports"], 1);
    assert_eq!(metrics["false_passes"]["checked_live"], 1);
    assert_eq!(metrics["false_passes"]["false_passes"], 0);
    let alarms = metrics["false_alarms"].as_array().unwrap();
    assert!(
        alarms
            .iter()
            .any(|a| a["rule_id"] == "packaging.port_mismatch" && a["count"] == 1),
        "{alarms:?}"
    );
    assert!(
        metrics["rules_fired"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["rule_id"] == "packaging.port_mismatch" && r["gaps"].as_i64() >= Some(1))
    );
    assert_eq!(metrics["time_to_running"]["builds"], 1);
    assert!(metrics["time_to_running"]["median_secs"].as_f64().unwrap() >= 0.0);
    assert_eq!(metrics["fixed_after_report"]["after_a_problem"], 0);

    // Anyone else is refused: the numbers span every user's agents.
    let member: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, is_superuser) \
         VALUES ('xray-viewer', 'xray-viewer@test.local', false) RETURNING id",
    )
    .fetch_one(&server.db)
    .await
    .unwrap();
    let res = common::as_member(
        server.client.get(server.url("/api/xray/metrics")),
        &member.to_string(),
        "xray-viewer",
    )
    .send()
    .await
    .unwrap();
    assert_eq!(res.status(), 403);
}

/// `nasiko validate` asks which env vars every deploy sets, so a variable the platform provides
/// is not reported on a developer's machine. Signed in only.
#[tokio::test]
#[serial]
async fn the_check_context_names_the_env_every_deploy_sets() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;

    let (status, body) = get_json(&server, &uid, "/api/xray/context").await;
    assert_eq!(status, 200, "{body}");
    let names: Vec<&str> = body["data"]["env_names"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(names.contains(&"MCP_GATEWAY_TOKEN"), "{names:?}");
    assert_eq!(body["data"]["default_port"], 8000);

    let anonymous = server
        .client
        .get(server.url("/api/xray/context"))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), 401);
}

/// A server with new rules re-checks each deployed agent from its image once: an agent whose
/// latest report is under older rules gets a `recheck` report under the current ones; nothing
/// else about it changes, and a second pass finds nothing to do.
#[tokio::test]
#[serial]
async fn new_rules_recheck_each_deployed_agent_once() {
    let server = common::TestServer::start().await;
    let uid = init_admin(&server).await;
    let image = push_image(
        &server,
        "nasiko/xray-recheck",
        "amd64",
        &[(
            "main.py",
            b"import uvicorn\nuvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
        )],
    )
    .await;
    let res = common::as_superuser(server.client.post(server.url("/api/agents")), &uid, "admin")
        .json(&json!({"name": "xray-recheck", "image": image}))
        .send()
        .await
        .unwrap();
    assert_eq!(res.status(), 201);
    reports_of(&server, "xray-recheck", 1).await;
    // As if it was deployed and checked by an older server.
    sqlx::query("UPDATE agents SET status = 'parked' WHERE name = 'xray-recheck'")
        .execute(&server.db)
        .await
        .unwrap();
    sqlx::query(
        "UPDATE agent_xray_reports SET rule_version = '2000.1.1' \
         WHERE agent_id = (SELECT id FROM agents WHERE name = 'xray-recheck')",
    )
    .execute(&server.db)
    .await
    .unwrap();

    let checked = nasiko_server::agents::xray_recheck::recheck_due(&server.state)
        .await
        .unwrap();
    assert_eq!(checked, 1);
    let reports = reports_of(&server, "xray-recheck", 2).await;
    let (way_in, report) = &reports[1];
    assert_eq!(way_in, "recheck");
    assert_eq!(report["rule_version"], nasiko_xray::rules::RULE_VERSION);
    assert_eq!(report["verdict"], "cannot_run", "{report}");
    let status: String =
        sqlx::query_scalar("SELECT status FROM agents WHERE name = 'xray-recheck'")
            .fetch_one(&server.db)
            .await
            .unwrap();
    assert_eq!(status, "parked", "a re-check never wakes or stops an agent");

    let again = nasiko_server::agents::xray_recheck::recheck_due(&server.state)
        .await
        .unwrap();
    assert_eq!(again, 0);
}
