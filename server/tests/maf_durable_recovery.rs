//! A durable agent whose pod dies mid-step finishes the step anyway: the MAF executor asks the
//! agent for its task with `GetTask` and takes the settled task as the step's reply. Any other
//! agent's cut step fails as it always did, without a single `GetTask`.
//!
//! Requires infra (Postgres :5432, Redis, S3):
//!   cargo test -p nasiko-server --test maf_durable_recovery -- --test-threads=1

mod common;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::response::{IntoResponse, Response};
use axum::{Json, Router, routing::post};
use futures::StreamExt;
use nasiko_orchestrator::maf::llm::LlmClient;
use nasiko_orchestrator::maf::types::{MafDefinition, MafStep, RunError, StepOutcome};
use nasiko_orchestrator::maf::{LinearMafExecutor, MafExecutor, MafResume, MafRunContext};
use nasiko_orchestrator::target::ForwardTarget;
use nasiko_orchestrator::{AgentTargetResolver, ResolveCaller, ResolveFailure};
use serde_json::{Value, json};
use serial_test::serial;
use sqlx::PgPool;
use uuid::Uuid;

const AGENT_TASK_ID: &str = "durable-task-1";

/// The MCP gateway's and the LLM router's test for a live flow, with the default flow timeout.
const LIVE_FLOW: &str = "SELECT EXISTS(SELECT 1 FROM flows WHERE flow_id = $1 AND status = 'running' \
                         AND created_at > now() - make_interval(secs => 600))";

/// The longest one run of a test workflow may take: a hang fails the test instead of holding the
/// shared test database.
const RUN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// `run`, failing the test once [`RUN_TIMEOUT`] has passed.
async fn within<T>(run: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(RUN_TIMEOUT, run)
        .await
        .expect("the run finished within its time limit")
}

struct Unmetered;

impl nasiko_types::agent_call::AgentCallMeter for Unmetered {
    fn begin(&self, _agent_id: Uuid) -> Box<dyn nasiko_types::agent_call::AgentCallHandle> {
        Box::new(nasiko_types::agent_call::UnmeteredCall)
    }
}

/// Sends every step to one address.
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

/// A stub agent whose pod dies part-way through every streamed reply, after reporting its task
/// as working. It answers `GetTask` from `answers`, recording whether the step's flow was live.
#[derive(Clone)]
struct StubAgent {
    db: PgPool,
    /// Messages sent to it (anything but `GetTask`), by method.
    messages: Arc<Mutex<Vec<String>>>,
    /// For each `GetTask`: whether the flow its traceparent names was live.
    get_tasks: Arc<Mutex<Vec<bool>>>,
    answers: Arc<Mutex<VecDeque<Value>>>,
    /// The first message is answered in one piece, asking a human, instead of streamed and cut.
    pause_first: bool,
    /// The streamed reply goes silent after its first frame instead of breaking: the pod
    /// vanished without closing the connection.
    stall: bool,
}

impl StubAgent {
    fn new(db: &PgPool, answers: Vec<Value>) -> Self {
        Self {
            db: db.clone(),
            messages: Arc::default(),
            get_tasks: Arc::default(),
            answers: Arc::new(Mutex::new(answers.into())),
            pause_first: false,
            stall: false,
        }
    }

    fn messages(&self) -> Vec<String> {
        self.messages.lock().unwrap().clone()
    }

    fn get_tasks(&self) -> Vec<bool> {
        self.get_tasks.lock().unwrap().clone()
    }
}

fn task_reply(state: &str, artifacts: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "result": {"task": {
        "id": AGENT_TASK_ID, "contextId": "ctx",
        "status": {"state": state}, "artifacts": artifacts}}})
}

fn working() -> Value {
    task_reply("TASK_STATE_WORKING", json!([]))
}

fn completed(text: &str) -> Value {
    task_reply(
        "TASK_STATE_COMPLETED",
        json!([{"artifactId": "a", "parts": [{"text": text}]}]),
    )
}

fn unknown_task() -> Value {
    json!({"jsonrpc": "2.0", "id": "1", "error": {"code": -32001, "message": "Task not found"}})
}

fn working_frame() -> String {
    let event = json!({"jsonrpc": "2.0", "id": "1", "result": {"statusUpdate": {
        "taskId": AGENT_TASK_ID, "contextId": "ctx",
        "status": {"state": "TASK_STATE_WORKING"}}}});
    format!("data: {event}\n\n")
}

/// A streamed reply that reports its task working, then breaks off: the pod died.
fn cut_stream() -> Response {
    let died = futures::stream::once(async {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        Err::<bytes::Bytes, _>(std::io::Error::other("pod died"))
    });
    let frames =
        futures::stream::once(async { Ok(bytes::Bytes::from(working_frame())) }).chain(died);
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(frames))
        .unwrap()
}

/// A streamed reply that reports its task working, then goes silent for good.
fn stalled_stream() -> Response {
    let frames = futures::stream::once(async {
        Ok::<_, std::io::Error>(bytes::Bytes::from(working_frame()))
    })
    .chain(futures::stream::pending());
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .body(axum::body::Body::from_stream(frames))
        .unwrap()
}

fn trace_id(headers: &HeaderMap) -> String {
    headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(|tp| tp.split('-').nth(1))
        .unwrap_or_default()
        .to_string()
}

async fn answer(
    State(agent): State<StubAgent>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let method = body["method"].as_str().unwrap_or_default().to_string();
    if method != "GetTask" {
        let first = {
            let mut messages = agent.messages.lock().unwrap();
            messages.push(method);
            messages.len() == 1
        };
        if agent.pause_first && first {
            return Json(json!({"jsonrpc": "2.0", "id": body["id"], "result": {
                "id": AGENT_TASK_ID, "contextId": "ctx",
                "status": {"state": "TASK_STATE_INPUT_REQUIRED",
                           "message": {"parts": [{"text": "Which one?"}]}}}}))
            .into_response();
        }
        return if agent.stall {
            stalled_stream()
        } else {
            cut_stream()
        };
    }
    assert_eq!(body["params"]["id"], AGENT_TASK_ID, "asks for the cut task");
    let live: bool = sqlx::query_scalar(LIVE_FLOW)
        .bind(trace_id(&headers))
        .fetch_one(&agent.db)
        .await
        .unwrap();
    agent.get_tasks.lock().unwrap().push(live);
    let next = agent.answers.lock().unwrap().pop_front();
    match next {
        Some(reply) => Json(reply).into_response(),
        None => axum::http::StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

async fn serve_agent(agent: &StubAgent) -> String {
    serve(
        Router::new()
            .route("/", post(answer))
            .route("/jsonrpc", post(answer))
            .with_state(agent.clone()),
    )
    .await
}

/// An OpenAI-compatible endpoint answering MAF's structured calls.
async fn fake_llm() -> String {
    async fn complete(Json(body): Json<Value>) -> Json<Value> {
        let schema = body["response_format"]["json_schema"]["name"]
            .as_str()
            .unwrap_or_default();
        let content = match schema {
            "execution_plan" => json!({
                "output_generation": "Summarize.",
                "steps": [{ "prompt": "Do your task.", "to_extract": "the outcome" }]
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
        serve(Router::new().route("/v1/chat/completions", post(complete))).await
    )
}

async fn seed_user(db: &PgPool) -> Uuid {
    sqlx::query_scalar(
        "INSERT INTO users (username, email, password_hash, role) \
         VALUES ($1, $1 || '@t.io', '', 'member'::user_role) RETURNING id",
    )
    .bind(format!("maf-durable-{}", Uuid::new_v4().simple()))
    .fetch_one(db)
    .await
    .unwrap()
}

/// An agent that keeps its tasks durably and declares it resumes them.
const DURABLE: &str = "UPDATE agents SET state_mode = 'durable', \
     capabilities = '{\"extensions\": [{\"uri\": \"urn:nasiko:a2a:resumable-tasks:v1\"}]}'::jsonb \
     WHERE id = $1";

async fn seed_agent(db: &PgPool, owner: Uuid, durable: bool) -> Uuid {
    let id: Uuid = sqlx::query_scalar(
        "INSERT INTO agents (name, owner_id, image, status, url) \
         VALUES ($1, $2, 'x:1.0.0', 'running', '') RETURNING id",
    )
    .bind(format!("durable-step-{}", Uuid::new_v4().simple()))
    .bind(owner)
    .fetch_one(db)
    .await
    .unwrap();
    if durable {
        sqlx::query(DURABLE).bind(id).execute(db).await.unwrap();
    }
    id
}

/// One single-step run of a fresh workflow.
struct MafRun {
    definition: MafDefinition,
    execution_id: Uuid,
    llm: LlmClient,
    flow_guard: Arc<nasiko_flow::FlowGuard>,
    meter: Arc<dyn nasiko_types::agent_call::AgentCallMeter>,
    client: reqwest::Client,
    user_id: Uuid,
}

impl MafRun {
    async fn new(db: &PgPool, user_id: Uuid, agent_id: Uuid) -> Self {
        Self::with_client(db, user_id, agent_id, reqwest::Client::new()).await
    }

    async fn with_client(
        db: &PgPool,
        user_id: Uuid,
        agent_id: Uuid,
        client: reqwest::Client,
    ) -> Self {
        let definition = MafDefinition {
            description: None,
            steps: vec![MafStep {
                step_id: Uuid::new_v4(),
                step_index: 0,
                agent_id,
                agent_name: "durable-step".into(),
                agent_endpoint: String::new(),
                task_description: "Do the thing".into(),
                ext: Default::default(),
            }],
            output_generation: None,
        };
        let maf_json = serde_json::to_string(&definition).unwrap();
        let execution_id: Uuid = sqlx::query_scalar(
            "INSERT INTO maf_executions (user_id, status, max_attempts, maf_json) \
             VALUES ($1, 'running', 3, $2::jsonb) RETURNING id",
        )
        .bind(user_id)
        .bind(&maf_json)
        .fetch_one(db)
        .await
        .unwrap();
        Self {
            definition,
            execution_id,
            llm: LlmClient::new(
                client.clone(),
                "k".into(),
                Some(fake_llm().await),
                "fake-model".into(),
            ),
            flow_guard: Arc::new(nasiko_flow::FlowGuard::new(
                nasiko_redis::SharedRedis::new(
                    redis::Client::open("redis://127.0.0.1:6379").unwrap(),
                ),
                nasiko_flow::FlowConfig::default(),
            )),
            meter: Arc::new(Unmetered),
            client,
            user_id,
        }
    }

    fn ctx<'a>(&'a self, db: &'a PgPool, targets: &'a At) -> MafRunContext<'a> {
        MafRunContext {
            client: &self.client,
            agent_calls: &self.meter,
            targets,
            outbound: &nasiko_orchestrator::outbound::NoOutboundPrefix,
            clock: nasiko_types::agent_clock::AgentClock::OFF,
            db,
            flow_guard: &self.flow_guard,
            llm: &self.llm,
            execution_id: self.execution_id,
            user_id: self.user_id,
            progress: None,
        }
    }

    async fn run(&self, db: &PgPool, agent_url: &str) -> Result<StepOutcome, RunError> {
        let targets = At(agent_url.to_string());
        within(LinearMafExecutor.run(&self.ctx(db, &targets), &self.definition, Some("please")))
            .await
    }

    /// Runs the step until it asks a human, then resumes it with an answer.
    async fn run_then_resume(&self, db: &PgPool, agent_url: &str) -> Result<StepOutcome, RunError> {
        let paused = match self.run(db, agent_url).await {
            Ok(StepOutcome::AwaitingHuman(paused)) => paused,
            other => panic!("expected the step to pause: {:?}", other.err()),
        };
        let targets = At(agent_url.to_string());
        let resume = MafResume {
            step_results: nasiko_orchestrator::maf::executor::load_prior_results(
                db,
                self.execution_id,
            )
            .await,
            tokens_used: 0,
            cost_used: 0.0,
            output_generation: "Summarize.".into(),
            step_index: paused.step_index as usize,
            task_id: paused.task_id,
            context_id: paused.context_id,
            answer: "the first".into(),
        };
        within(LinearMafExecutor.resume(&self.ctx(db, &targets), &self.definition, resume)).await
    }

    /// The step's flow status.
    async fn step_flow(&self, db: &PgPool) -> String {
        sqlx::query_scalar("SELECT status FROM flows WHERE session_id = $1")
            .bind(self.execution_id.to_string())
            .fetch_one(db)
            .await
            .unwrap()
    }
}

#[tokio::test]
#[serial]
async fn a_durable_agents_step_cut_mid_task_is_recovered_and_the_run_completes() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server.db).await;
    let agent_id = seed_agent(&server.db, user, true).await;
    let agent = StubAgent::new(&server.db, vec![working(), completed("the brief")]);
    let url = serve_agent(&agent).await;
    let run = MafRun::new(&server.db, user, agent_id).await;

    match run.run(&server.db, &url).await {
        Ok(StepOutcome::Completed(result)) => {
            assert_eq!(result.output, "final answer");
            assert_eq!(result.step_results[0].status, "success");
        }
        other => panic!("expected the run to complete: {:?}", other.err()),
    }

    assert_eq!(
        agent.messages(),
        vec!["SendStreamingMessage"],
        "the agent is sent the step once, never again"
    );
    assert_eq!(
        agent.get_tasks(),
        vec![true, true],
        "the step's flow stays running while the task is recovered"
    );
    assert_eq!(run.step_flow(&server.db).await, "completed");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn an_agent_that_did_not_opt_in_fails_its_cut_step_without_asking_for_the_task() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server.db).await;
    let agent_id = seed_agent(&server.db, user, false).await;
    let agent = StubAgent::new(&server.db, vec![completed("never asked for")]);
    let url = serve_agent(&agent).await;
    let run = MafRun::new(&server.db, user, agent_id).await;

    let error = run
        .run(&server.db, &url)
        .await
        .err()
        .expect("the cut step fails");

    assert!(
        matches!(&error, RunError::Failed(e) if e.contains("step 0 (agent 'durable-step') failed")),
        "{error:?}"
    );
    assert_eq!(agent.messages(), vec!["SendStreamingMessage"]);
    assert!(agent.get_tasks().is_empty(), "no GetTask");
    server.cleanup().await;
}

#[tokio::test]
#[serial]
async fn a_task_the_agent_does_not_know_fails_the_step_at_once() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server.db).await;
    let agent_id = seed_agent(&server.db, user, true).await;
    let agent = StubAgent::new(&server.db, vec![unknown_task()]);
    let url = serve_agent(&agent).await;
    let run = MafRun::new(&server.db, user, agent_id).await;

    let error = run
        .run(&server.db, &url)
        .await
        .err()
        .expect("the cut step fails");

    assert!(
        matches!(&error, RunError::Failed(e) if e.contains("step 0 (agent 'durable-step') failed")),
        "{error:?}"
    );
    assert_eq!(agent.get_tasks().len(), 1, "given up on the first refusal");
    assert_eq!(run.step_flow(&server.db).await, "completed");
    server.cleanup().await;
}

/// The crash test's path: a human answers, and the step's agent dies while it finishes. A failure
/// there ends the run for good, so the recovery matters most here.
#[tokio::test]
#[serial]
async fn a_durable_agents_step_cut_after_a_humans_answer_is_recovered() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server.db).await;
    let agent_id = seed_agent(&server.db, user, true).await;
    let mut agent = StubAgent::new(&server.db, vec![completed("the brief")]);
    agent.pause_first = true;
    let url = serve_agent(&agent).await;
    let run = MafRun::new(&server.db, user, agent_id).await;

    match run.run_then_resume(&server.db, &url).await {
        Ok(StepOutcome::Completed(result)) => assert_eq!(result.output, "final answer"),
        other => panic!("expected the resumed run to complete: {:?}", other.err()),
    }

    assert_eq!(
        agent.messages(),
        vec!["SendStreamingMessage", "SendStreamingMessage"],
        "the step, then the answer, each sent once"
    );
    assert_eq!(agent.get_tasks(), vec![true]);
    assert_eq!(run.step_flow(&server.db).await, "completed");
    server.cleanup().await;
}

/// A killed pod can vanish without closing its connection; the client then learns of it from an
/// unanswered keepalive, which reads as a timeout long before the step's deadline. That is a lost
/// connection, recovered like any other cut, not the step running out of time.
#[tokio::test]
#[serial]
async fn a_durable_agents_step_whose_connection_times_out_before_its_deadline_is_recovered() {
    let server = common::TestServer::start().await;
    let user = seed_user(&server.db).await;
    let agent_id = seed_agent(&server.db, user, true).await;
    let mut agent = StubAgent::new(&server.db, vec![completed("the brief")]);
    agent.stall = true;
    let url = serve_agent(&agent).await;
    // A read that hears nothing for a second times out, as an unanswered keepalive does.
    let client = reqwest::Client::builder()
        .read_timeout(std::time::Duration::from_secs(1))
        .build()
        .unwrap();
    let run = MafRun::with_client(&server.db, user, agent_id, client).await;

    match run.run(&server.db, &url).await {
        Ok(StepOutcome::Completed(result)) => assert_eq!(result.output, "final answer"),
        other => panic!("expected the run to complete: {:?}", other.err()),
    }

    assert_eq!(agent.messages(), vec!["SendStreamingMessage"]);
    assert_eq!(agent.get_tasks(), vec![true]);
    server.cleanup().await;
}
