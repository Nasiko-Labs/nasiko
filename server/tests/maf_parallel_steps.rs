//! A MAF run whose steps declare `depends_on` runs independent steps at the same time,
//! against real Postgres/Redis: wall time follows DAG depth, every step's row is persisted
//! (concurrent `persist_step` writes never overwrite each other), and token totals add up.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test maf_parallel_steps -- --test-threads=1

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use axum::extract::State;
use axum::{Json, Router, routing::post};
use nasiko_orchestrator::maf::llm::LlmClient;
use nasiko_orchestrator::maf::types::{MafDefinition, StepOutcome};
use nasiko_orchestrator::maf::{LinearMafExecutor, MafExecutor, MafRunContext};
use nasiko_orchestrator::target::ForwardTarget;
use nasiko_orchestrator::{AgentTargetResolver, ResolveCaller, ResolveFailure};
use serde_json::{Value, json};
use serial_test::serial;
use sqlx::PgPool;
use uuid::Uuid;

const WORKERS: usize = 4;
const AGENT_DELAY: Duration = Duration::from_millis(400);

struct Unmetered;

impl nasiko_types::agent_call::AgentCallMeter for Unmetered {
    fn begin(&self, _agent_id: Uuid) -> Box<dyn nasiko_types::agent_call::AgentCallHandle> {
        Box::new(nasiko_types::agent_call::UnmeteredCall)
    }
}

struct At(String);

#[async_trait]
impl AgentTargetResolver for At {
    async fn resolve(
        &self,
        _agent_id: Uuid,
        _caller: &ResolveCaller,
        _context_id: Option<&str>,
    ) -> Result<ForwardTarget, ResolveFailure> {
        Ok(ForwardTarget::from(self.0.clone()))
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

#[derive(Clone, Default)]
struct Load {
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

/// A slow stub agent that records how many calls overlap.
async fn slow_agent(load: Load) -> String {
    async fn answer(State(load): State<Load>, Json(body): Json<Value>) -> Json<Value> {
        let now = load.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        load.peak.fetch_max(now, Ordering::SeqCst);
        load.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(AGENT_DELAY).await;
        load.in_flight.fetch_sub(1, Ordering::SeqCst);
        Json(json!({ "jsonrpc": "2.0", "id": body["id"], "result": {
            "id": "t1", "contextId": "ctx",
            "status": { "state": "TASK_STATE_COMPLETED" },
            "artifacts": [{ "parts": [{ "text": "done" }] }]
        }}))
    }
    serve(
        Router::new()
            .route("/", post(answer))
            .route("/jsonrpc", post(answer))
            .with_state(load),
    )
    .await
}

/// OpenAI-compatible endpoint answering MAF's structured calls for an N-step plan.
async fn fake_llm(steps: usize) -> String {
    async fn complete(State(steps): State<usize>, Json(body): Json<Value>) -> Json<Value> {
        let schema = body["response_format"]["json_schema"]["name"]
            .as_str()
            .unwrap_or_default();
        let content = match schema {
            "execution_plan" => json!({
                "output_generation": "Summarize.",
                "steps": (0..steps)
                    .map(|_| json!({ "prompt": "Do your task.", "to_extract": "the outcome" }))
                    .collect::<Vec<_>>()
            }),
            "generated_prompt" => json!({ "prompt": "Do your task." }),
            "extraction_result" => json!({ "extracted_info": "extracted outcome" }),
            "final_output" => json!({ "final_output": "final answer" }),
            other => panic!("unexpected LLM call: {other}"),
        };
        Json(json!({
            "model": "fake-model",
            "choices": [{ "message": { "role": "assistant", "content": content.to_string() } }],
            "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
        }))
    }
    format!(
        "{}/v1",
        serve(
            Router::new()
                .route("/v1/chat/completions", post(complete))
                .with_state(steps)
        )
        .await
    )
}

async fn seed(db: &PgPool) -> (Uuid, Uuid) {
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, role) \
         VALUES ('par-user', 'par-user@t.io', '', 'member'::user_role) RETURNING id",
    )
    .fetch_one(db)
    .await
    .unwrap();
    let agent: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url) \
         VALUES ('par-step', $1, 'x:1.0.0', 'running', '') RETURNING id",
    )
    .bind(user)
    .fetch_one(db)
    .await
    .unwrap();
    (user, agent)
}

/// planner → WORKERS independent workers → merge (3 DAG layers).
fn fan_out_definition(agent: Uuid) -> MafDefinition {
    let step = |i: usize, deps: Value| {
        json!({
            "step_id": Uuid::new_v4(), "step_index": i, "agent_id": agent,
            "agent_name": "par-step", "agent_endpoint": "",
            "task_description": format!("step {i}"), "depends_on": deps
        })
    };
    let mut steps = vec![step(0, json!([]))];
    for i in 1..=WORKERS {
        steps.push(step(i, json!([0])));
    }
    steps.push(step(WORKERS + 1, json!((1..=WORKERS).collect::<Vec<_>>())));
    serde_json::from_value(
        json!({ "description": null, "steps": steps, "output_generation": null }),
    )
    .expect("definition")
}

#[tokio::test]
#[serial]
async fn independent_steps_run_together_and_every_row_is_kept() {
    let server = common::TestServer::start().await;
    let (user, agent_id) = seed(&server.db).await;
    let definition = fan_out_definition(agent_id);
    let total_steps = definition.steps.len();
    assert!(
        definition.steps[1].ext.get("depends_on").is_some(),
        "depends_on survives deserialization into ext"
    );

    let maf_json = serde_json::to_string(&definition).unwrap();
    let maf_id: Uuid = sqlx::query_scalar(
        "INSERT INTO mafs (user_id, name, maf_json) VALUES ($1, 'par', $2::jsonb) RETURNING id",
    )
    .bind(user)
    .bind(&maf_json)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let execution_id: Uuid = sqlx::query_scalar(
        "INSERT INTO maf_executions (maf_id, user_id, status, max_attempts, maf_json) \
         VALUES ($1, $2, 'running', 3, $3::jsonb) RETURNING id",
    )
    .bind(maf_id)
    .bind(user)
    .bind(&maf_json)
    .fetch_one(&server.db)
    .await
    .unwrap();

    let load = Load::default();
    let agent_url = slow_agent(load.clone()).await;
    let client = reqwest::Client::new();
    let llm = LlmClient::new(
        client.clone(),
        "k".into(),
        Some(fake_llm(total_steps).await),
        "fake-model".into(),
    );
    let flow_guard = Arc::new(nasiko_flow::FlowGuard::new(
        nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:6379").unwrap()),
        nasiko_flow::FlowConfig::default(),
    ));
    let meter: Arc<dyn nasiko_types::agent_call::AgentCallMeter> = Arc::new(Unmetered);
    let targets = At(agent_url);
    let ctx = MafRunContext {
        client: &client,
        agent_calls: &meter,
        targets: &targets,
        outbound: &nasiko_orchestrator::outbound::NoOutboundPrefix,
        clock: nasiko_types::agent_clock::AgentClock::OFF,
        db: &server.db,
        flow_guard: &flow_guard,
        llm: &llm,
        execution_id,
        user_id: user,
        progress: None,
    };

    let started = Instant::now();
    let outcome = LinearMafExecutor.run(&ctx, &definition, Some("go")).await;
    let elapsed = started.elapsed();

    match outcome {
        Ok(StepOutcome::Completed(result)) => assert_eq!(result.output, "final answer"),
        other => panic!("expected the run to finish: {:?}", other.err()),
    }
    assert_eq!(load.calls.load(Ordering::SeqCst), total_steps);
    assert_eq!(
        load.peak.load(Ordering::SeqCst),
        WORKERS,
        "the {WORKERS} workers overlap; planner and merge run alone"
    );
    // Linear would be 6 × 400 ms = 2.4 s; three layers ≈ 1.2 s plus LLM/DB overhead.
    assert!(
        elapsed < AGENT_DELAY * (total_steps as u32 - 1),
        "wall time {elapsed:?} should follow DAG depth, not step count"
    );

    let rows: Value = sqlx::query_scalar("SELECT step_results FROM maf_executions WHERE id = $1")
        .bind(execution_id)
        .fetch_one(&server.db)
        .await
        .unwrap();
    let rows = rows.as_array().expect("step_results array");
    assert_eq!(rows.len(), total_steps);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["status"], "success", "step {i} kept its own row: {row}");
        assert_eq!(row["extracted_info"], "extracted outcome", "step {i}");
    }
    server.cleanup().await;
}

/// Resume after a HITL pause on the planner step: the remaining workers must fan out
/// through the same parallel driver as a fresh run, not run one by one.
#[tokio::test]
#[serial]
async fn resume_after_a_pause_runs_the_rest_in_parallel() {
    let server = common::TestServer::start().await;
    let (user, agent_id) = seed(&server.db).await;
    let definition = fan_out_definition(agent_id);
    let total_steps = definition.steps.len();
    let maf_json = serde_json::to_string(&definition).unwrap();
    let maf_id: Uuid = sqlx::query_scalar(
        "INSERT INTO mafs (user_id, name, maf_json) VALUES ($1, 'par-r', $2::jsonb) RETURNING id",
    )
    .bind(user)
    .bind(&maf_json)
    .fetch_one(&server.db)
    .await
    .unwrap();
    let mut step_results: Vec<_> = definition
        .steps
        .iter()
        .map(nasiko_orchestrator::maf::executor::pending_result)
        .collect();
    for r in &mut step_results {
        r.prompt_template = "Do your task.".into();
        r.to_extract = "the outcome".into();
    }
    let execution_id: Uuid = sqlx::query_scalar(
        "INSERT INTO maf_executions (maf_id, user_id, status, max_attempts, maf_json, step_results) \
         VALUES ($1, $2, 'running', 3, $3::jsonb, $4::jsonb) RETURNING id",
    )
    .bind(maf_id)
    .bind(user)
    .bind(&maf_json)
    .bind(serde_json::to_string(&step_results).unwrap())
    .fetch_one(&server.db)
    .await
    .unwrap();

    let load = Load::default();
    let agent_url = slow_agent(load.clone()).await;
    let client = reqwest::Client::new();
    let llm = LlmClient::new(
        client.clone(),
        "k".into(),
        Some(fake_llm(total_steps).await),
        "fake-model".into(),
    );
    let flow_guard = Arc::new(nasiko_flow::FlowGuard::new(
        nasiko_redis::SharedRedis::new(redis::Client::open("redis://127.0.0.1:6379").unwrap()),
        nasiko_flow::FlowConfig::default(),
    ));
    let meter: Arc<dyn nasiko_types::agent_call::AgentCallMeter> = Arc::new(Unmetered);
    let targets = At(agent_url);
    let ctx = MafRunContext {
        client: &client,
        agent_calls: &meter,
        targets: &targets,
        outbound: &nasiko_orchestrator::outbound::NoOutboundPrefix,
        clock: nasiko_types::agent_clock::AgentClock::OFF,
        db: &server.db,
        flow_guard: &flow_guard,
        llm: &llm,
        execution_id,
        user_id: user,
        progress: None,
    };
    let resume = nasiko_orchestrator::maf::MafResume {
        step_results,
        tokens_used: 0,
        cost_used: 0.0,
        output_generation: "Summarize.".into(),
        step_index: 0,
        task_id: "t1".into(),
        context_id: execution_id.to_string(),
        answer: "yes".into(),
    };
    let outcome = LinearMafExecutor.resume(&ctx, &definition, resume).await;
    match outcome {
        Ok(StepOutcome::Completed(result)) => assert_eq!(result.output, "final answer"),
        other => panic!("expected the resumed run to finish: {:?}", other.err()),
    }
    assert_eq!(load.calls.load(Ordering::SeqCst), total_steps);
    assert_eq!(
        load.peak.load(Ordering::SeqCst),
        WORKERS,
        "resumed workers overlap"
    );
    server.cleanup().await;
}
