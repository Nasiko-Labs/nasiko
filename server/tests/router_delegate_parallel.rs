//! Chat-path `run_dynamic_workflow`: a fake planner LLM calls the tool with three independent tasks;
//! the three stub agents run concurrently, an ephemeral `maf_executions` row records the run, and
//! the planner gets the delegation's output back.
//!
//! Requires infra (Postgres, Redis):
//!   cargo test -p nasiko-server --test router_delegate_parallel -- --test-threads=1

mod common;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::extract::State;
use axum::{Json, Router, routing::post};
use nasiko_orchestrator::maf::delegate::DelegateAgent;
use nasiko_orchestrator::target::ForwardTarget;
use nasiko_orchestrator::{AgentTargetResolver, ResolveCaller, ResolveFailure};
use nasiko_react_agent::{Orchestrator, OrchestratorConfig, RegistrySource, ToolDyn};
use nasiko_server::router::delegate_tool::{DelegateDeps, DelegateParallelTool};
use serde_json::{Value, json};
use serial_test::serial;
use uuid::Uuid;

struct Unmetered;
impl nasiko_types::agent_call::AgentCallMeter for Unmetered {
    fn begin(&self, _: Uuid) -> Box<dyn nasiko_types::agent_call::AgentCallHandle> {
        Box::new(nasiko_types::agent_call::UnmeteredCall)
    }
}

struct At(String);
#[async_trait]
impl AgentTargetResolver for At {
    async fn resolve(
        &self,
        _: Uuid,
        _: &ResolveCaller,
        _: Option<&str>,
    ) -> Result<ForwardTarget, ResolveFailure> {
        Ok(ForwardTarget::from(self.0.clone()))
    }
}

async fn serve(app: Router) -> String {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
    url
}

#[derive(Clone, Default)]
struct Load {
    in_flight: Arc<AtomicUsize>,
    peak: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

async fn slow_agent(load: Load) -> String {
    async fn answer(State(load): State<Load>, Json(body): Json<Value>) -> Json<Value> {
        let now = load.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        load.peak.fetch_max(now, Ordering::SeqCst);
        load.calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_millis(400)).await;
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

/// Planner turns (requests carrying `tools`) and MAF's structured calls, one endpoint.
async fn fake_llm() -> String {
    async fn complete(Json(body): Json<Value>) -> Json<Value> {
        let usage = json!({ "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 });
        if body.get("tools").is_some() {
            static PLANNER_CALLS: AtomicUsize = AtomicUsize::new(0);
            let first = PLANNER_CALLS.fetch_add(1, Ordering::SeqCst) == 0;
            let after_tool = !first
                || body["messages"].as_array().is_some_and(|m| {
                    m.iter().any(|m| {
                        m["role"] == "tool"
                            || m.get("tool_calls").is_some()
                            || m.get("tool_call_id").is_some()
                            || m.to_string().contains("tool_result")
                    })
                });
            let message = if after_tool {
                json!({ "role": "assistant", "content": "all three done" })
            } else {
                let args = json!({ "confidence": 90, "tasks": [
                    { "agent": "dp-a", "task": "a" },
                    { "agent": "dp-b", "task": "b" },
                    { "agent": "dp-c", "task": "c" }
                ]});
                json!({ "role": "assistant", "content": null, "tool_calls": [{
                    "id": "call_1", "type": "function",
                    "function": { "name": "run_dynamic_workflow", "arguments": args.to_string() }
                }]})
            };
            return Json(json!({
                "id": "x", "object": "chat.completion", "created": 0, "model": "fake-model",
                "choices": [{ "index": 0, "message": message,
                    "finish_reason": if after_tool { "stop" } else { "tool_calls" } }],
                "usage": usage
            }));
        }
        let content = match body["response_format"]["json_schema"]["name"]
            .as_str()
            .unwrap_or_default()
        {
            "execution_plan" => json!({ "output_generation": "Summarize.",
                "steps": (0..3).map(|_| json!({ "prompt": "Do it.", "to_extract": "outcome" }))
                    .collect::<Vec<_>>() }),
            "generated_prompt" => json!({ "prompt": "Do it." }),
            "extraction_result" => json!({ "extracted_info": "outcome" }),
            "final_output" => json!({ "final_output": "merged answer" }),
            other => panic!("unexpected LLM call: {other}"),
        };
        Json(json!({
            "id": "x", "object": "chat.completion", "created": 0, "model": "fake-model",
            "choices": [{ "index": 0, "message": { "role": "assistant", "content": content.to_string() },
                "finish_reason": "stop" }],
            "usage": usage
        }))
    }
    format!(
        "{}/v1",
        serve(Router::new().route("/v1/chat/completions", post(complete))).await
    )
}

#[tokio::test]
#[serial]
async fn planner_fans_out_to_three_agents_concurrently() {
    let server = common::TestServer::start().await;
    let db = server.db.clone();
    let user: Uuid = sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, role) \
         VALUES ('dp-user', 'dp-user@t.io', '', 'member'::user_role) RETURNING id",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let load = Load::default();
    let agent_url = slow_agent(load.clone()).await;
    let mut roster = Vec::new();
    for name in ["dp-a", "dp-b", "dp-c"] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO agents (name, owner_id, image, status, url) \
             VALUES ($1, $2, 'x:1.0.0', 'running', $3) RETURNING id",
        )
        .bind(name)
        .bind(user)
        .bind(&agent_url)
        .fetch_one(&db)
        .await
        .unwrap();
        roster.push(DelegateAgent {
            id,
            name: name.into(),
            endpoint: agent_url.clone(),
        });
    }

    let llm_url = fake_llm().await;
    let redis_client = redis::Client::open("redis://127.0.0.1:6379").unwrap();
    let redis = nasiko_redis::SharedRedis::new(redis_client.clone());
    // The real MAF worker: the tool queues the run, the worker drives the DAG and calls the
    // stub agents through `At`, and lanes flow back over Redis.
    nasiko_orchestrator::maf::start_worker(
        db.clone(),
        redis_client,
        reqwest::Client::new(),
        nasiko_orchestrator::maf::AgentCalls {
            client: reqwest::Client::new(),
            meter: Arc::new(Unmetered),
            outbound: Arc::new(nasiko_orchestrator::outbound::NoOutboundPrefix),
            clock: nasiko_types::agent_clock::AgentClock::OFF,
            targets: Arc::new(At(agent_url.clone())),
        },
        Arc::new(nasiko_flow::FlowGuard::new(
            redis.clone(),
            Default::default(),
        )),
        nasiko_orchestrator::maf::WorkerConfig {
            llm: nasiko_orchestrator::maf::LlmConfig {
                api_key: "k".into(),
                base_url: Some(llm_url.clone()),
                model: "fake-model".into(),
            },
            ledger: Arc::new(nasiko_pricing::NoUsageLedger),
            signals: Arc::new(nasiko_types::signal::SwappableSignalSink::default()),
            backend: None,
            concurrency: 2,
            heartbeat: Duration::from_secs(5),
        },
        Arc::new(nasiko_hitl::PgHitlStore::new(db.clone())),
        Arc::new(nasiko_orchestrator::maf::runner::LinearMafExecutor),
    );
    let deps = DelegateDeps {
        db: db.clone(),
        redis: redis.clone(),
        max_fan_out: 8,
        flow_guard: nasiko_flow::FlowGuard::new(redis, Default::default()),
        turn_flow: None,
    };
    let tool: Arc<dyn ToolDyn> = Arc::new(DelegateParallelTool::new(deps, roster, user));

    let mut orch = Orchestrator::new(
        OrchestratorConfig {
            model: "fake-model".into(),
            api_key: Some("k".into()),
            base_url: Some(llm_url),
            max_turns: 4,
            ..Default::default()
        },
        RegistrySource::Static(vec![]),
    )
    .with_extra_tools(vec![tool]);
    orch.init().await.unwrap();
    let result = orch.run("do a, b and c").await.expect("turn finishes");

    assert_eq!(
        load.calls.load(Ordering::SeqCst),
        3,
        "turn result: {result:?}"
    );
    assert_eq!(
        load.peak.load(Ordering::SeqCst),
        3,
        "all three agents overlap"
    );
    assert!(format!("{result:?}").contains("all three done"));
    let (status, tokens, maf_id): (String, i64, Option<Uuid>) =
        sqlx::query_as("SELECT status, tokens_used, maf_id FROM maf_executions WHERE user_id = $1")
            .bind(user)
            .fetch_one(&db)
            .await
            .unwrap();
    assert_eq!(status, "success");
    assert!(maf_id.is_none(), "ephemeral run has no saved workflow");
    assert_eq!(tokens, 0, "direct delegation skips MAF LLM calls");
}
