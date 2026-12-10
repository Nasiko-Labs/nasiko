// ── MAF (Multi-Agent Flow) orchestrator ──────────────────────────────────────
mod cut_reply;
pub mod decomposer;
pub mod delegate;
pub mod executor;
pub mod lanes;
pub mod llm;
pub mod planner;
pub mod progress;
pub mod runner;
pub mod stop;
pub mod types;
mod worker;

pub use runner::{LinearMafExecutor, MafExecutor, MafResume, MafRunContext};

/// The Redis stream key this crate's worker consumes from — re-exported so every producer
/// (`oss/server/src/maf.rs`, `oss/server/src/hitl/mod.rs`) binds to the same constant instead of
/// hardcoding the literal a second and third time (found in review — see `worker::STREAM_KEY`'s
/// own doc comment).
pub use worker::STREAM_KEY;

use std::sync::Arc;

use nasiko_flow::FlowGuard;
use nasiko_types::agent_call::AgentCallMeter;
use sqlx::PgPool;

use llm::LlmClient;

/// Configuration for the LLM used by the MAF executor.
pub struct LlmConfig {
    pub api_key: String,
    pub base_url: Option<String>,
    pub model: String,
}

/// How the MAF worker runs: the LLM its executor uses, how many executions it keeps
/// in flight at once (`Config::maf_worker_concurrency`), and how often each running
/// execution refreshes its stream message (`Config::maf_heartbeat_secs`).
pub struct WorkerConfig {
    pub llm: LlmConfig,
    /// Where the LLM's metered calls are recorded besides `trace_usage`.
    pub ledger: Arc<dyn nasiko_pricing::UsageLedger>,
    /// Where a run that ends `failed` is counted.
    pub signals: Arc<dyn nasiko_types::signal::SignalSink>,
    /// In-process LLM router. When set, platform-key calls go through it (any provider) and
    /// the router writes `trace_usage`; `None` calls OpenAI directly with `llm.api_key`.
    pub backend: Option<crate::llm_backend::SharedLlmBackend>,
    pub concurrency: usize,
    pub heartbeat: std::time::Duration,
}

/// How the worker reaches agents: the client for its calls to them and the meter that counts
/// each call as in flight. MAF calls agents directly, not through the server's proxy, so both
/// are received from the composition root. Cloning it copies handles, shared by every job the
/// worker runs at once.
#[derive(Clone)]
pub struct AgentCalls {
    /// Serves the worker's calls to agents. They carry no per-request timeout, so this client
    /// carries the agent call budget.
    pub client: reqwest::Client,
    /// Counts each step's agent call as in flight to its agent.
    pub meter: Arc<dyn AgentCallMeter>,
    /// Prefixes each step's outbound message to the agent.
    pub outbound: Arc<dyn crate::outbound::OutboundPrefix>,
    /// Whether each step's message to its agent carries the current date and time.
    pub clock: nasiko_types::agent_clock::AgentClock,
    /// Where each step's agent call is sent. The server wires the resolver that wakes parked
    /// agents; [`crate::target::DirectAddress`] reads the catalog's stored address only.
    pub targets: Arc<dyn crate::target::AgentTargetResolver>,
}

/// Spawn the MAF background worker as a detached tokio task.
/// Call once at server startup — the worker reads from the Redis stream
/// `nasiko:maf:execute` and drives up to `config.concurrency` queued MAF jobs at once.
///
/// `http_client` serves the worker's LLM calls; `agent_calls` its calls to agents.
#[allow(clippy::too_many_arguments)]
pub fn start_worker(
    db: PgPool,
    redis: redis::Client,
    http_client: reqwest::Client,
    agent_calls: AgentCalls,
    // Cascade-limit enforcement for each step's agent call. Received from the
    // composition root rather than constructed here, so MAF shares the very
    // same guard instance the A2A dispatch and proxy paths use.
    flow_guard: Arc<FlowGuard>,
    config: WorkerConfig,
    hitl_store: Arc<dyn nasiko_hitl::HitlStore>,
    // What each job runs through — received from the composition root, like the guard.
    maf_executor: Arc<dyn MafExecutor>,
) {
    let mut llm: LlmClient = LlmClient::new(
        http_client,
        config.llm.api_key,
        config.llm.base_url,
        config.llm.model,
    )
    .with_ledger(config.ledger);
    if let Some(backend) = config.backend {
        llm = llm.with_backend(backend);
    }
    let deps = worker::JobDeps {
        db,
        agent_calls,
        flow_guard,
        llm,
        hitl_store,
        maf_executor,
        signals: config.signals,
    };
    tokio::spawn(worker::run(
        deps,
        redis,
        config.concurrency,
        config.heartbeat,
    ));
}
