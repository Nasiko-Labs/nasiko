//! The replay-eval API (`/api/evals/*`) against a real database, with a fake batch runner and
//! no GitHub: where a session ran is recorded on ingest, sessions are labelled,
//! work is refused where it cannot run, every object is its owner's only, and a run is queued,
//! shown, cancelled and deleted. The job worker is not started, so queued jobs stay queued.
//!
//! Requires infra (Postgres :5432, Redis, S3); each test runs on its own throwaway database:
//!   cargo test -p nasiko-server --test eval_api -- --test-threads=1

#![recursion_limit = "256"]
#[allow(dead_code)]
mod common;

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use nasiko_runtime::{BatchJob, BatchOutcome, BatchRunner};
use nasiko_types::{
    CODING_AGENT_EVENT_VERSION, CapturePolicy, CodingAgentEventV1, CodingAgentLlmCall,
    CodingAgentRepo, CodingAgentSession, CodingAgentSessionPlace, CodingAgentSource,
    CodingAgentTimestampQuality, CodingAgentToolAssociation, CodingAgentToolCall,
    CodingAgentToolCallStatus, CodingAgentTurn, coding_agent_event_id, coding_agent_session_id,
};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

/// A runner that is there but never asked to run anything (no worker in these tests).
struct IdleRunner;

#[async_trait]
impl BatchRunner for IdleRunner {
    fn is_available(&self) -> bool {
        true
    }
    async fn build_image(&self, _: &[u8], tag: &str) -> nasiko_runtime::Result<String> {
        Ok(tag.to_string())
    }
    async fn run(&self, _: BatchJob) -> nasiko_runtime::Result<BatchOutcome> {
        unreachable!("no worker runs in these tests")
    }
    async fn cleanup(&self, _: Option<&str>) -> nasiko_runtime::Result<usize> {
        Ok(0)
    }
}

async fn start(enabled: bool) -> common::TestServer {
    let server = common::TestServer::start_with(|c| {
        c.evals.enabled = enabled;
        c.evals.router_url = Some("http://host.docker.internal:8082".into());
    })
    .await;
    if enabled {
        server.state.batch_runner.install(Arc::new(IdleRunner));
    }
    server
}

async fn seed_user(db: &sqlx::PgPool, username: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, role)
         VALUES ($1, $1 || '@test.local', 'x', 'member') RETURNING id",
    )
    .bind(username)
    .fetch_one(db)
    .await
    .unwrap()
}

async fn connect_claude(db: &sqlx::PgPool, user: Uuid, name: &str) {
    sqlx::query(
        "INSERT INTO agents (name, owner_id, coding_agent_integration_id) VALUES ($1, $2, 'claude')",
    )
    .bind(name)
    .bind(user)
    .execute(db)
    .await
    .unwrap();
}

async fn llm_config(db: &sqlx::PgPool, user: Uuid, name: &str, model: &str) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO llm_configs (created_by, name, provider, model) VALUES ($1, $2, 'anthropic', $3) \
         RETURNING id",
    )
    .bind(user)
    .bind(name)
    .bind(model)
    .fetch_one(db)
    .await
    .unwrap()
}

/// One Claude Code turn of `session`, synced with chat history, editing a file in the repo.
fn turn(
    agent_name: &str,
    session: &str,
    n: u32,
    place: Option<CodingAgentSessionPlace>,
) -> CodingAgentEventV1 {
    let at = Utc
        .timestamp_opt(1_790_000_000 + i64::from(n) * 60, 0)
        .unwrap();
    let turn_id = format!("turn-{n}");
    CodingAgentEventV1 {
        version: CODING_AGENT_EVENT_VERSION,
        event_id: coding_agent_event_id("claude", session, &turn_id),
        captured_at: at,
        source: CodingAgentSource {
            agent_id: "claude".into(),
            agent_name: agent_name.into(),
        },
        session: CodingAgentSession {
            id: coding_agent_session_id("claude", session),
            source_id: session.into(),
            title: Some("make b return 2".into()),
            parent: None,
            place,
        },
        turn: CodingAgentTurn {
            id: turn_id.clone(),
            prompt: Some("make b return 2".into()),
            response: Some("done".into()),
            started_at: at,
            ended_at: at,
            llm_calls: vec![CodingAgentLlmCall {
                id: format!("call-{n}"),
                provider: "anthropic".into(),
                model: "claude-opus-5-5".into(),
                input_tokens: 100,
                output_tokens: 50,
                cache_read_tokens: 0,
                cache_creation_tokens: 0,
                accounting: None,
                started_at: at,
                ended_at: at,
            }],
            tool_calls: vec![CodingAgentToolCall {
                id: format!("edit-{n}"),
                name: "Edit".into(),
                kind: "tool".into(),
                model_call_id: Some(format!("call-{n}")),
                status: CodingAgentToolCallStatus::Succeeded,
                arguments: Some(json!({
                    "file_path": "/src/app/src/lib.rs",
                    "old_string": "1",
                    "new_string": "2"
                })),
                output: None,
                raw: None,
                error: None,
                started_at: Some(at),
                ended_at: Some(at),
                duration_ms: None,
                association: CodingAgentToolAssociation::Exact,
                timestamp_quality: CodingAgentTimestampQuality::Exact,
            }],
        },
        capture_policy: CapturePolicy::Content,
    }
}

fn github_place() -> CodingAgentSessionPlace {
    CodingAgentSessionPlace {
        cwd: Some("/src/app".into()),
        git_branch: Some("main".into()),
        git_branches: vec!["main".into()],
        repo: Some(CodingAgentRepo {
            host: "github.com".into(),
            owner: "acme".into(),
            name: "app".into(),
            root: Some("/src/app".into()),
        }),
    }
}

async fn ingest(server: &common::TestServer, user: Uuid, events: &[CodingAgentEventV1]) {
    let reply: Value = common::as_member(
        server
            .client
            .post(server.url("/api/telemetry/coding-agent/events/batch")),
        &user.to_string(),
        "dev",
    )
    .json(&json!({ "events": events }))
    .send()
    .await
    .unwrap()
    .json()
    .await
    .unwrap();
    for r in reply["data"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("{reply}"))
    {
        assert_ne!(r["status"], "rejected", "{reply}");
    }
}

async fn call(
    server: &common::TestServer,
    user: Uuid,
    method: reqwest::Method,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let request = server.client.request(method, server.url(path));
    let mut request = common::as_member(request, &user.to_string(), "dev");
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status().as_u16();
    let text = response.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
#[serial]
async fn sessions_carry_their_repository_and_are_labelled() {
    let server = start(false).await;
    let db = &server.db;
    let dev = seed_user(db, "dev").await;
    connect_claude(db, dev, "dev-claude").await;

    // A session synced with its repository, then replayed turns that only add it.
    ingest(
        &server,
        dev,
        &[turn("dev-claude", "placed", 1, Some(github_place()))],
    )
    .await;
    ingest(&server, dev, &[turn("dev-claude", "backfilled", 1, None)]).await;
    ingest(
        &server,
        dev,
        &[turn("dev-claude", "backfilled", 1, Some(github_place()))],
    )
    .await;
    // A session synced before its repository was recorded.
    ingest(&server, dev, &[turn("dev-claude", "unplaced", 1, None)]).await;
    // A session on another forge.
    let mut lab = github_place();
    lab.repo.as_mut().unwrap().host = "gitlab.com".into();
    ingest(&server, dev, &[turn("dev-claude", "gitlab", 1, Some(lab))]).await;

    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        "/api/evals/context",
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["role"], "engineer");
    assert_eq!(body["data"]["email"], "dev@test.local");
    assert_eq!(body["data"]["github_connected"], false);
    assert_eq!(body["data"]["runner_available"], false);
    assert_eq!(body["data"]["schedules"], json!([]));

    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        "/api/evals/sessions",
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let sessions = body["data"]["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 4, "{body}");
    let labels: std::collections::BTreeSet<String> = sessions
        .iter()
        .map(|s| s["label"].as_str().unwrap().to_string())
        .collect();
    // GitHub is not connected and two have no GitHub repository: no commit can be found.
    assert_eq!(labels, ["no_commit".to_string()].into_iter().collect());
    let placed: Vec<&Value> = sessions
        .iter()
        .filter(|s| s["repo"] == "acme/app")
        .collect();
    assert_eq!(placed.len(), 3, "placed, backfilled and gitlab: {body}");
    assert!(
        placed
            .iter()
            .all(|s| s["turns"] == 1 && s["status"] == "not_tried" && s["work_type"] == "unknown")
    );
    assert_eq!(body["data"]["groups"][0]["repo"], "acme/app");
    assert_eq!(body["data"]["groups"][0]["sessions"], 3);

    let ids: Vec<String> = sessions
        .iter()
        .map(|s| s["id"].as_str().unwrap().to_string())
        .collect();
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        &format!("/api/evals/eligibility?ids={},nope", ids.join(",")),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let labels = body["data"]["labels"].as_object().unwrap();
    assert_eq!(labels.len(), 4, "an unknown id gets no label: {body}");

    let stored: (Option<String>, Option<String>) = sqlx::query_as(
        "SELECT git_branch, repo_root FROM chat_sessions cs \
         JOIN coding_agent_telemetry_events e ON e.session_id = cs.session_id \
         WHERE e.source_session_id = 'backfilled'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(stored, (Some("main".into()), Some("/src/app".into())));

    // A later turn on another branch adds it; the first branch stays the session's branch.
    let mut moved = github_place();
    moved.git_branch = Some("feat/x".into());
    moved.git_branches = vec!["main".into(), "feat/x".into()];
    ingest(
        &server,
        dev,
        &[turn("dev-claude", "backfilled", 2, Some(moved))],
    )
    .await;
    let branches: (Option<String>, Vec<String>) = sqlx::query_as(
        "SELECT DISTINCT git_branch, git_branches FROM chat_sessions cs \
         JOIN coding_agent_telemetry_events e ON e.session_id = cs.session_id \
         WHERE e.source_session_id = 'backfilled'",
    )
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(
        branches,
        (Some("main".into()), vec!["main".into(), "feat/x".into()])
    );

    // Another user sees none of it.
    let other = seed_user(db, "other").await;
    let (status, body) = call(
        &server,
        other,
        reqwest::Method::GET,
        "/api/evals/sessions",
        None,
    )
    .await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["sessions"], json!([]));
}

#[tokio::test]
#[serial]
async fn work_is_refused_where_it_cannot_run() {
    let disabled = start(false).await;
    let dev = seed_user(&disabled.db, "dev").await;
    connect_claude(&disabled.db, dev, "dev-claude").await;
    let body = json!({"session_ids": ["s"]});
    let (status, reply) = call(
        &disabled,
        dev,
        reqwest::Method::POST,
        "/api/evals",
        Some(body.clone()),
    )
    .await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (503, Some("eval_runner_unavailable"))
    );

    let enabled = start(true).await;
    let dev = seed_user(&enabled.db, "dev").await;
    connect_claude(&enabled.db, dev, "dev-claude").await;
    let (status, reply) = call(
        &enabled,
        dev,
        reqwest::Method::POST,
        "/api/evals",
        Some(body),
    )
    .await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (409, Some("github_not_connected")),
        "{reply}"
    );
    let (status, reply) = call(
        &enabled,
        dev,
        reqwest::Method::POST,
        "/api/evals",
        Some(json!({"sample": {"size": 10}})),
    )
    .await;
    assert_eq!(
        (status, reply["code"].as_str()),
        (400, Some("sample_unsupported"))
    );

    // The organisation pages are not on this server.
    for path in ["/api/evals/settings", "/api/evals/scope"] {
        let (status, reply) = call(&enabled, dev, reqwest::Method::GET, path, None).await;
        assert_eq!((status, reply["code"].as_str()), (403, Some("forbidden")));
    }
    // The dataset and run routes are gone.
    for path in [
        "/api/evals/harnesses",
        "/api/evals/datasets",
        "/api/evals/runs",
    ] {
        let (status, _) = call(&enabled, dev, reqwest::Method::GET, path, None).await;
        assert_ne!(status, 200, "{path}");
    }
}

/// An eval with one task of `status`, as a finished harvest, build and screen leave it.
async fn ready_eval(db: &sqlx::PgPool, user: Uuid, status: &str) -> (Uuid, Uuid) {
    let dataset: Uuid = sqlx::query_scalar(
        "INSERT INTO eval_datasets (user_id, harness, status, session_ids, outcomes, name) \
         VALUES ($1, 'claude', 'ready', ARRAY['s', 'gone'], \
                 '{\"s\": \"task\", \"gone\": \"no_tests\"}', 'app · Nov 30') RETURNING id",
    )
    .bind(user)
    .fetch_one(db)
    .await
    .unwrap();
    let mut instance: Value = serde_json::from_str(include_str!(
        "../../cli/src/commands/eval/testdata/task.json"
    ))
    .unwrap();
    instance["x_nasiko"]["status"] = json!(status);
    instance["x_nasiko"]["orig"]["model"] = json!("claude-opus-5-5");
    if status == "rejected" {
        instance["x_nasiko"]["reject_reason"] = json!("gate: NoFailToPass");
    }
    let source = json!({
        "session_id": "s", "source": "claude-code", "git_branch": null,
        "started_at": "2026-11-01T10:00:00Z", "ended_at": "2026-11-01T11:00:00Z",
        "task_messages": [{"at": "2026-11-01T10:00:00Z", "text": "make b return 2"}],
        "context_messages": [], "commit_subjects": [], "changed_files": [],
        "usage_by_model": []
    });
    let stage = if status == "reproducible" {
        "review"
    } else {
        "done"
    };
    let task: Uuid = sqlx::query_scalar(
        "INSERT INTO eval_tasks (dataset_id, repo, source_session_id, status, stage, instance, source, link) \
         VALUES ($1, 'acme/app', 's', $2, $3, $4, $5, '{}') RETURNING id",
    )
    .bind(dataset)
    .bind(status)
    .bind(stage)
    .bind(&instance)
    .bind(&source)
    .fetch_one(db)
    .await
    .unwrap();
    (dataset, task)
}

#[tokio::test]
#[serial]
async fn an_eval_is_shown_renamed_run_and_cancelled_by_its_owner_only() {
    let server = start(true).await;
    let db = &server.db;
    let dev = seed_user(db, "dev").await;
    let other = seed_user(db, "other").await;
    let (eval, task) = ready_eval(db, dev, "verified").await;
    llm_config(db, dev, "opus", "claude-opus-5-5").await;
    llm_config(db, dev, "haiku", "claude-haiku-4-5").await;
    llm_config(db, other, "theirs", "gpt-4o").await;
    let path = format!("/api/evals/{eval}");

    let (status, body) = call(&server, dev, reqwest::Method::GET, &path, None).await;
    assert_eq!(status, 200, "{body}");
    let view = &body["data"];
    assert_eq!(view["status"], "ready");
    assert_eq!(view["name"], "app · Nov 30");
    assert_eq!(view["repo"], "acme/app");
    assert_eq!(
        view["funnel"],
        json!({"sessions": 2, "became": 1, "ready": 1})
    );
    let rows = view["build_rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{body}");
    assert_eq!(rows[0]["state"], "ready");
    assert_eq!(rows[0]["stage"], 5);
    assert_eq!(rows[1]["state"], "cant_use");
    assert_eq!(rows[1]["reason"], "no_tests");
    assert_eq!(view["tasks_list"][0]["id"], task.to_string());
    assert_eq!(view["tasks_list"][0]["usable"], true);
    assert_eq!(view["runs"], json!([]));

    let (status, body) = call(&server, dev, reqwest::Method::GET, "/api/evals", None).await;
    assert_eq!(status, 200);
    assert_eq!(body["data"]["evals"].as_array().unwrap().len(), 1);
    let (status, body) = call(&server, other, reqwest::Method::GET, "/api/evals", None).await;
    assert_eq!(
        (status, body["data"]["evals"].as_array().unwrap().len()),
        (200, 0)
    );
    let (status, body) = call(&server, other, reqwest::Method::GET, &path, None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("eval_not_found")),
        "another user's eval is not found"
    );

    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::PATCH,
        &path,
        Some(json!({"name": "  first eval ", "email_me": false})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["name"], "first eval");
    assert_eq!(body["data"]["email_me"], false);
    let (_, body) = call(
        &server,
        dev,
        reqwest::Method::PATCH,
        &path,
        Some(json!({"name": " "})),
    )
    .await;
    assert_eq!(
        body["data"]["name"], "first eval",
        "a blank name is ignored"
    );

    // The models list: the sessions' model is the baseline, the others are to test.
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        &format!("/api/evals/models?eval={eval}"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["baseline"]["name"], "claude-opus-5-5");
    assert_eq!(body["data"]["baseline_connected"], true);
    assert_eq!(body["data"]["models"][0]["name"], "claude-haiku-4-5");
    assert_eq!(body["data"]["models"][0]["setup"], "haiku");

    let runs = format!("{path}/runs");
    for (body, code) in [
        (
            json!({"task_ids": [], "models": ["haiku"]}),
            "empty_selection",
        ),
        (
            json!({"task_ids": [task], "models": ["gpt-4o"]}),
            "invalid_model",
        ),
        (
            json!({"task_ids": [Uuid::new_v4()], "models": ["haiku"]}),
            "invalid_tasks",
        ),
    ] {
        let (status, reply) = call(&server, dev, reqwest::Method::POST, &runs, Some(body)).await;
        assert_eq!((status, reply["code"].as_str()), (400, Some(code)));
    }
    let (status, _) = call(
        &server,
        other,
        reqwest::Method::POST,
        &runs,
        Some(json!({"task_ids": [task], "models": ["gpt-4o"]})),
    )
    .await;
    assert_eq!(status, 404);

    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &runs,
        Some(json!({"task_ids": [task], "models": ["claude-haiku-4-5", "opus"], "attempts": 2})),
    )
    .await;
    assert_eq!(status, 201, "{body}");
    let run = &body["data"]["runs"][0];
    assert_eq!(body["data"]["status"], "done");
    assert_eq!(run["status"], "running");
    assert_eq!(run["progress"], json!({"done": 0, "total": 4}));
    let models: Vec<&str> = run["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        vec!["claude-opus-5-5", "claude-haiku-4-5"],
        "baseline first"
    );
    assert_eq!(run["models"][0]["baseline"], true);
    assert_eq!(run["rows"][0]["cells"][0]["status"], "pending");
    let run_id = run["id"].as_str().unwrap().to_string();
    let preflights: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM eval_jobs WHERE run_id = $1::uuid AND kind = 'run_preflight' AND status = 'pending'",
    )
    .bind(&run_id)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(preflights, 2, "one preflight per model");

    // The task drawer: the request, the real fix, and each model's attempt so far.
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        &format!("{path}/tasks/{task}"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["attempts"].as_array().unwrap().len(), 2);
    assert_eq!(body["data"]["attempts"][0]["steps"][0]["depth"], 0);
    assert!(
        !body["data"]["real_fix"].as_array().unwrap().is_empty(),
        "{body}"
    );
    let (status, body) = call(
        &server,
        other,
        reqwest::Method::GET,
        &format!("{path}/tasks/{task}"),
        None,
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("eval_not_found"))
    );

    let (status, _) = call(&server, dev, reqwest::Method::DELETE, &path, None).await;
    assert_eq!(
        status, 409,
        "a running eval is cancelled before it is deleted"
    );
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &format!("{runs}/{run_id}/cancel"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["runs"][0]["status"], "cancelled");
    let (status, _) = call(&server, dev, reqwest::Method::DELETE, &path, None).await;
    assert_eq!(status, 204);
}

#[tokio::test]
#[serial]
async fn a_person_decides_any_task_the_gate_found_reproducible() {
    let server = start(true).await;
    let db = &server.db;
    let dev = seed_user(db, "dev").await;
    let (eval, task) = ready_eval(db, dev, "reproducible").await;
    let (_, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        &format!("/api/evals/{eval}"),
        None,
    )
    .await;
    assert_eq!(body["data"]["build_rows"][0]["reason"], "needs_review");

    let review = format!("/api/evals/{eval}/tasks/{task}/review");
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &review,
        Some(json!({"clarity": 0, "test_validity": 1, "effort": "15 min - 1 hour"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["tasks_list"][0]["usable"], true);
    assert_eq!(body["data"]["tasks_list"][0]["difficulty"], "15_60");

    // A rejected task the gate found reproducible stays reviewable, so it can be approved
    // again (the same holds for one the reviewer models rejected).
    sqlx::query("UPDATE eval_tasks SET gate = $2 WHERE id = $1")
        .bind(task)
        .bind(json!({"verdict": {"verdict": "reproducible"}, "runs": []}))
        .execute(db)
        .await
        .unwrap();
    let rejected = json!({"clarity": 0, "test_validity": 0, "effort": "<15 min fix",
                          "other_problems": ["rejected by a person"]});
    let (status, body) = call(&server, dev, reqwest::Method::POST, &review, Some(rejected)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["tasks_list"][0]["usable"], false);
    assert_eq!(body["data"]["tasks_list"][0]["reason"], "unfair_tests");
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &review,
        Some(json!({"clarity": 0, "test_validity": 0, "effort": "<15 min fix"})),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["tasks_list"][0]["usable"], true);

    // A task the gate rejected has nothing a person could keep, nor anything to try again.
    let (gated_eval, gated) = ready_eval(db, dev, "rejected").await;
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &format!("/api/evals/{gated_eval}/tasks/{gated}/review"),
        Some(json!({"clarity": 0, "test_validity": 0, "effort": "<15 min fix"})),
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("not_reviewable"))
    );
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &format!("/api/evals/{gated_eval}/tasks/{gated}/retry"),
        None,
    )
    .await;
    assert_eq!(
        (status, body["code"].as_str()),
        (409, Some("not_retryable"))
    );

    // A task that failed for a reason that may pass is built again.
    sqlx::query(
        "UPDATE eval_tasks SET instance = jsonb_set(instance, '{x_nasiko,reject_reason}', \
         '\"error: timed out\"') WHERE id = $1",
    )
    .bind(gated)
    .execute(db)
    .await
    .unwrap();
    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::POST,
        &format!("/api/evals/{gated_eval}/tasks/{gated}/retry"),
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["status"], "building");
    let builds: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM eval_jobs WHERE task_id = $1 AND kind = 'task_build' AND status = 'pending'",
    )
    .bind(gated)
    .fetch_one(db)
    .await
    .unwrap();
    assert_eq!(builds, 1);

    let other = seed_user(db, "other").await;
    let (status, _) = call(
        &server,
        other,
        reqwest::Method::GET,
        &format!("/api/evals/{eval}/tasks/{task}"),
        None,
    )
    .await;
    assert_eq!(status, 404);
}

#[tokio::test]
#[serial]
async fn the_monitor_card_counts_the_last_30_days_not_the_calendar_month() {
    let server = start(false).await;
    let db = &server.db;
    let dev = seed_user(db, "dev").await;
    connect_claude(db, dev, "dev-claude").await;
    let agent: Uuid = sqlx::query_scalar("SELECT id FROM agents WHERE name = 'dev-claude'")
        .fetch_one(db)
        .await
        .unwrap();
    // Spend 10 and 25 days ago counts, whatever the date (on the 1st both are last month); 40 days
    // ago is outside the window.
    for (days, cost) in [(10, 15.0_f64), (25, 10.0), (40, 500.0)] {
        sqlx::query(
            "INSERT INTO trace_usage (trace_id, agent_name, agent_id, user_id, session_id, cost_usd, started_at)
             VALUES ($1, 'dev-claude', $2, $3, $1, $4, now() - make_interval(days => $5))",
        )
        .bind(format!("t{days}"))
        .bind(agent)
        .bind(dev)
        .bind(cost)
        .bind(days)
        .execute(db)
        .await
        .unwrap();
    }

    let (status, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        "/api/evals/monitor-hint",
        None,
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["data"]["spend"], 25.0);
    assert_eq!(body["data"]["sessions"], 2);
    assert_eq!(body["data"]["show"], true);

    // Any spend shows the card; none at all does not ("You spent $0.00" would mean nothing).
    let idle = seed_user(db, "idle").await;
    let (_, body) = call(
        &server,
        idle,
        reqwest::Method::GET,
        "/api/evals/monitor-hint",
        None,
    )
    .await;
    assert_eq!(body["data"]["show"], false);
}

#[tokio::test]
#[serial]
async fn an_admin_reads_everyones_evals_but_changes_none() {
    let server = start(true).await;
    let db = &server.db;
    let dev = seed_user(db, "dev").await;
    let admin = seed_user(db, "boss").await;
    let peer = seed_user(db, "peer").await;
    let (eval, task) = ready_eval(db, dev, "verified").await;
    // The admin's own eval is in their own list, not the team's.
    ready_eval(db, admin, "verified").await;
    let as_admin = |method: reqwest::Method, path: &str| {
        common::as_superuser(
            server.client.request(method, server.url(path)),
            &admin.to_string(),
            "boss",
        )
    };

    let (status, body) = call(&server, dev, reqwest::Method::GET, "/api/evals/team", None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (403, Some("forbidden")),
        "{body}"
    );
    let (_, body) = call(
        &server,
        dev,
        reqwest::Method::GET,
        "/api/evals/context",
        None,
    )
    .await;
    assert_eq!(body["data"]["can_view_team"], false);

    let response = as_admin(reqwest::Method::GET, "/api/evals/context")
        .send()
        .await
        .unwrap();
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"]["can_view_team"], true);

    let response = as_admin(reqwest::Method::GET, "/api/evals/team")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    let evals = body["data"]["evals"].as_array().unwrap();
    assert_eq!(evals.len(), 1, "{body}");
    assert_eq!(evals[0]["id"], eval.to_string());
    assert_eq!(evals[0]["owner"], "dev");
    assert_eq!(evals[0]["tasks"], 1);
    assert!(
        evals[0].get("tasks_list").is_none() && evals[0].get("build_rows").is_none(),
        "a summary only: {body}"
    );

    // The admin opens the eval and its task as the owner sees them, marked read-only.
    let path = format!("/api/evals/{eval}");
    let task_path = format!("{path}/tasks/{task}");
    let response = as_admin(reqwest::Method::GET, &path).send().await.unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"]["read_only"], true, "{body}");
    assert_eq!(body["data"]["owner"], "dev");
    assert_eq!(body["data"]["tasks_list"].as_array().unwrap().len(), 1);
    let response = as_admin(reqwest::Method::GET, &task_path)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["data"]["id"], task.to_string(), "{body}");

    // The owner's own view is not read-only and names no owner.
    let (_, body) = call(&server, dev, reqwest::Method::GET, &path, None).await;
    assert_eq!(body["data"]["read_only"], false, "{body}");
    assert!(body["data"].get("owner").is_none());

    // Anyone else who is not an admin still finds nothing.
    let (status, body) = call(&server, peer, reqwest::Method::GET, &path, None).await;
    assert_eq!(
        (status, body["code"].as_str()),
        (404, Some("eval_not_found"))
    );
    let (status, _) = call(&server, peer, reqwest::Method::GET, &task_path, None).await;
    assert_eq!(status, 404);

    // Every write stays the owner's.
    let writes = [
        (
            reqwest::Method::PATCH,
            path.clone(),
            json!({ "name": "mine now" }),
        ),
        (
            reqwest::Method::POST,
            format!("{path}/runs"),
            json!({ "task_ids": [task], "models": ["anything"], "attempts": 1 }),
        ),
        (
            reqwest::Method::POST,
            format!("{task_path}/retry"),
            json!({}),
        ),
        (reqwest::Method::DELETE, path.clone(), json!({})),
    ];
    for (method, path, body) in writes {
        let response = as_admin(method.clone(), &path)
            .json(&body)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 404, "{method} {path}");
    }
    let name: String = sqlx::query_scalar("SELECT name FROM eval_datasets WHERE id = $1")
        .bind(eval)
        .fetch_one(db)
        .await
        .unwrap();
    assert_eq!(name, "app · Nov 30");
}
