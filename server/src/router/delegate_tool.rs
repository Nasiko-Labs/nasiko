//! `run_dynamic_workflow` on the chat path: an extra tool for the ReAct planner that fans a set of
//! agent tasks out through the MAF DAG driver (`nasiko_orchestrator::maf::delegate`), server-side.
//!
//! Default on unless `NASIKO_ROUTER_DELEGATE_PARALLEL` is falsy, and offered only when a turn has at
//! least two candidate agents. Each call is recorded as an ephemeral `maf_executions` row (no
//! `maf_id`): step progress and token usage land there exactly as for a queued MAF run, and its
//! LLM calls are billed under that execution id.

use std::sync::Arc;

use nasiko_orchestrator::maf::delegate::{self, DelegateAgent};
use nasiko_orchestrator::maf::llm::LlmClient;
use nasiko_orchestrator::maf::progress::StepEvent;
use nasiko_orchestrator::maf::types::{RunError, StepOutcome};
use nasiko_orchestrator::maf::{MafExecutor, MafRunContext};
use nasiko_react_agent::{ToolDefinition, ToolDyn, ToolError};
use sqlx::PgPool;
use uuid::Uuid;

use crate::state::AppState;

/// Env switch for the tool (default on).
pub const ENV_FLAG: &str = "NASIKO_ROUTER_DELEGATE_PARALLEL";

/// Whether `run_dynamic_workflow` is offered on a turn with `candidate_count` agents.
pub fn offered(flag: Option<&str>, candidate_count: usize) -> bool {
    let off = matches!(
        flag.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "false" | "no" | "off")
    );
    !off && candidate_count >= 2
}

/// Everything one delegation needs, as owned handles so a call can run on its own task.
#[derive(Clone)]
pub struct DelegateDeps {
    pub db: PgPool,
    pub client: reqwest::Client,
    pub meter: Arc<dyn nasiko_types::agent_call::AgentCallMeter>,
    pub targets: Arc<dyn nasiko_orchestrator::AgentTargetResolver>,
    pub outbound: Arc<dyn nasiko_orchestrator::outbound::OutboundPrefix>,
    pub clock: nasiko_types::agent_clock::AgentClock,
    pub flow_guard: Arc<nasiko_flow::FlowGuard>,
    pub executor: Arc<dyn MafExecutor>,
    /// MAF's LLM. Platform-key calls are re-scoped to each execution in [`run_one`].
    pub llm: LlmClient,
    /// Whether `llm` spends a saved user key (then it is not re-scoped to the router).
    pub user_key: bool,
}

impl DelegateDeps {
    /// The same seams the MAF worker is wired with (`lib.rs`), for `user_id`'s turn.
    pub async fn from_state(state: &AppState, user_id: Uuid) -> Self {
        let saved = nasiko_orchestrator::user_key::saved_openai_key(&state.db, user_id).await;
        let user_key = saved.is_some();
        let llm = match saved {
            Some(k) => LlmClient::new(
                state.http_client.clone(),
                k,
                state.config.openai_base_url.clone(),
                state.config.openai_model.clone(),
            ),
            None => LlmClient::new(
                state.http_client.clone(),
                String::new(),
                state.config.openai_base_url.clone(),
                crate::state::explicit_openai_model(&state.config.openai_model).unwrap_or_default(),
            )
            .with_backend(Arc::clone(&state.llm_backend)),
        };
        Self {
            db: state.db.clone(),
            client: state.agent_client.clone(),
            meter: state.genai_metrics.agent_call_meter(),
            targets: Arc::new(crate::agent_resolver::ServerTargetResolver::new(
                state.clone(),
            )),
            outbound: Arc::new(crate::prompt_context::PromptContextOutbound::new(
                state.prompt_context.clone(),
            )),
            clock: state.agent_clock(),
            flow_guard: Arc::new(state.flow_guard.clone()),
            executor: state.maf_executor.clone(),
            llm,
            user_key,
        }
    }
}

/// What a call reports to the chat stream while it runs (side channel to `a2a_dispatch`).
#[derive(Debug, Clone, PartialEq)]
pub enum DelegateProgress {
    /// The execution row exists; `a2a_dispatch` attaches this id to the call's `tool_result`.
    Started { execution_id: Uuid },
    /// One step started or ended.
    Step {
        execution_id: Uuid,
        event: StepEvent,
    },
}

pub type ProgressTx = tokio::sync::mpsc::UnboundedSender<DelegateProgress>;

/// The `parent_id` of a `sub_task` part. The react-agent `ToolDyn::call` gets no tool call id, so
/// the parent is named by tool name + the turn of its `tool_call` part: `run_dynamic_workflow:<turn>`.
pub fn parent_id(turn: usize) -> String {
    format!("{}:{turn}", delegate::TOOL_NAME)
}

/// The chat stream data part for one step event.
pub fn sub_task_part(turn: usize, execution_id: Uuid, e: &StepEvent) -> serde_json::Value {
    let mut part = sub_task_base(turn, execution_id, e);
    if let Some(tool) = &e.tool {
        part["tool"] = serde_json::Value::String(tool.clone());
    }
    part
}

/// Metadata key on a routed assistant row holding its saved `sub_task` lanes.
pub const SAVED_LANES_KEY: &str = "sub_tasks";

fn is_terminal(status: Option<&str>) -> bool {
    matches!(status, Some("success" | "failed"))
}

/// Keep the latest part per (execution, step). A late `started`/`working` never replaces a
/// finished lane, the same rule the live UI reducer applies.
pub fn upsert_lane(lanes: &mut Vec<serde_json::Value>, part: &serde_json::Value) {
    let key = |p: &serde_json::Value| (p["execution_id"].clone(), p["step_index"].clone());
    match lanes.iter_mut().find(|l| key(l) == key(part)) {
        Some(l) => {
            let done = is_terminal(l["status"].as_str());
            if !done || is_terminal(part["status"].as_str()) {
                *l = part.clone();
            }
        }
        None => lanes.push(part.clone()),
    }
}

fn sub_task_base(turn: usize, execution_id: Uuid, e: &StepEvent) -> serde_json::Value {
    serde_json::json!({
        "type": "sub_task",
        "parent_id": parent_id(turn),
        "turn": turn,
        "execution_id": execution_id.to_string(),
        "step_index": e.step_index,
        "agent": e.agent,
        "status": e.status.as_str(),
        "duration_ms": e.duration_ms,
        "input_tokens": e.input_tokens,
        "output_tokens": e.output_tokens,
    })
}

/// The tool registered on the chat orchestrator via `with_extra_tools`.
pub struct DelegateParallelTool {
    deps: DelegateDeps,
    agents: Vec<DelegateAgent>,
    user_id: Uuid,
    progress: Option<ProgressTx>,
}

impl DelegateParallelTool {
    pub fn new(deps: DelegateDeps, agents: Vec<DelegateAgent>, user_id: Uuid) -> Self {
        Self {
            deps,
            agents,
            user_id,
            progress: None,
        }
    }

    /// Reports each call's execution id and step events on `tx`.
    pub fn with_progress(mut self, tx: ProgressTx) -> Self {
        self.progress = Some(tx);
        self
    }
}

impl ToolDyn for DelegateParallelTool {
    fn name(&self) -> String {
        delegate::TOOL_NAME.into()
    }

    fn definition(
        &self,
        _prompt: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolDefinition> + Send + Sync + '_>>
    {
        let schema = delegate::tool_schema();
        Box::pin(async move {
            ToolDefinition {
                name: delegate::TOOL_NAME.into(),
                description: schema["function"]["description"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                parameters: schema["function"]["parameters"].clone(),
            }
        })
    }

    fn call(
        &self,
        args: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + Sync + '_>,
    > {
        // Own task: the run's future is not `Sync`, the join handle is.
        let deps = self.deps.clone();
        let agents = self.agents.clone();
        let user_id = self.user_id;
        let progress = self.progress.clone();
        let handle =
            tokio::spawn(async move { run_one(deps, agents, user_id, &args, progress).await });
        // Dropping the caller's future (client gone, turn cancelled) aborts the run.
        let abort = AbortOnDrop(handle.abort_handle());
        Box::pin(async move {
            let _abort = abort;
            match handle.await {
                Ok(text) => Ok(text),
                Err(e) => Ok(format!("run_dynamic_workflow failed: {e}")),
            }
        })
    }
}

/// Validates, records and runs one delegation; every failure becomes text for the planner.
async fn run_one(
    deps: DelegateDeps,
    agents: Vec<DelegateAgent>,
    user_id: Uuid,
    args: &str,
    progress: Option<ProgressTx>,
) -> String {
    let raw: serde_json::Value = match serde_json::from_str(args) {
        Ok(v) => v,
        Err(e) => return format!("invalid run_dynamic_workflow args: {e}"),
    };
    let tasks = match delegate::parse_args(&raw) {
        Ok(t) => t,
        Err(e) => return e,
    };
    let max = deps.flow_guard.config().max_fan_out as usize;
    // Validated before a row exists, so a bad call leaves nothing behind.
    let def = match delegate::to_workflow(&tasks, &agents, max) {
        Ok((def, _)) => def,
        Err(e) => return format!("run_dynamic_workflow rejected: {e}"),
    };
    let maf_json = serde_json::to_string(&def).unwrap_or_default();
    let execution_id: Uuid = match sqlx::query_scalar(
        "INSERT INTO maf_executions (maf_id, user_id, status, attempt_count, max_attempts, started_at, maf_json) \
         VALUES (NULL, $1, 'running', 1, 1, now(), $2::jsonb) RETURNING id",
    )
    .bind(user_id)
    .bind(&maf_json)
    .fetch_one(&deps.db)
    .await
    {
        Ok(id) => id,
        Err(e) => return format!("run_dynamic_workflow failed to start: {e}"),
    };
    let llm = if deps.user_key {
        deps.llm.clone()
    } else {
        deps.llm
            .with_call(nasiko_orchestrator::llm_backend::LlmCallContext {
                user_id,
                component: "maf".into(),
                session_id: Some(execution_id.to_string()),
            })
    };
    // Step events are re-tagged with the execution id on their own task, ending with the run.
    let step_tx = progress.map(|out| {
        let _ = out.send(DelegateProgress::Started { execution_id });
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StepEvent>();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                let _ = out.send(DelegateProgress::Step {
                    execution_id,
                    event,
                });
            }
        });
        tx
    });
    let ctx = MafRunContext {
        client: &deps.client,
        agent_calls: &deps.meter,
        targets: deps.targets.as_ref(),
        outbound: deps.outbound.as_ref(),
        clock: deps.clock,
        db: &deps.db,
        flow_guard: &deps.flow_guard,
        llm: &llm,
        execution_id,
        user_id,
        progress: step_tx.as_ref(),
    };
    let mut guard = RunGuard {
        db: deps.db.clone(),
        execution_id,
        done: false,
    };
    let outcome =
        delegate::run_delegation(deps.executor.as_ref(), &ctx, &tasks, &agents, None).await;
    let text = finish(&deps.db, execution_id, outcome).await;
    guard.done = true;
    text
}

/// Aborts the spawned run when the caller's future is dropped.
struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Marks a still-`running` execution `failed` (with spend) if the run panics or is aborted.
struct RunGuard {
    db: PgPool,
    execution_id: Uuid,
    done: bool,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let reason = if std::thread::panicking() {
            "run_dynamic_workflow run panicked"
        } else {
            "run_dynamic_workflow run aborted"
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            tracing::warn!(execution_id = %self.execution_id, reason, "run_dynamic_workflow: no runtime to record failure");
            return;
        };
        let db = self.db.clone();
        let execution_id = self.execution_id;
        rt.spawn(mark_abandoned(db, execution_id, reason));
    }
}

async fn mark_abandoned(db: PgPool, execution_id: Uuid, reason: &'static str) {
    let spend = nasiko_orchestrator::maf::executor::platform_spend(&db, execution_id).await;
    let written = sqlx::query(
        "UPDATE maf_executions SET status = 'failed', error = $1, tokens_used = $2, \
         cost_usd = $3, completed_at = now() WHERE id = $4 AND status = 'running'",
    )
    .bind(reason)
    .bind(spend.total_tokens)
    .bind(spend.total_cost_usd)
    .bind(execution_id)
    .execute(&db)
    .await;
    if let Err(e) = written {
        tracing::warn!(%execution_id, error = %e, "run_dynamic_workflow: abandoned run not recorded");
    }
}

/// Records the outcome on the execution row (as the MAF worker does) and words it for the planner.
async fn finish(db: &PgPool, execution_id: Uuid, outcome: Result<StepOutcome, RunError>) -> String {
    match outcome {
        Ok(StepOutcome::Completed(result)) => {
            let steps = serde_json::to_string(&result.step_results).unwrap_or_default();
            let written = sqlx::query(
                r#"UPDATE maf_executions
                   SET status = 'success', output = $1, step_results = $2::jsonb,
                       tokens_used = $3, cost_usd = $4, completed_at = now(),
                       duration_ms = EXTRACT(EPOCH FROM (now() - started_at))::BIGINT * 1000
                   WHERE id = $5"#,
            )
            .bind(&result.output)
            .bind(&steps)
            .bind(result.tokens_used)
            .bind(result.cost_usd)
            .bind(execution_id)
            .execute(db)
            .await;
            if let Err(e) = written {
                tracing::warn!(%execution_id, error = %e, "run_dynamic_workflow: result not recorded");
            }
            result.output
        }
        Ok(StepOutcome::AwaitingHuman(paused)) => {
            // Step progress was persisted by the executor; only the status flips here.
            let _ = sqlx::query("UPDATE maf_executions SET status = $1 WHERE id = $2")
                .bind(nasiko_types::maf::AWAITING_HUMAN)
                .bind(execution_id)
                .execute(db)
                .await;
            format!(
                "run_dynamic_workflow paused: task {} needs human input before it can continue ({}). \
                 Tell the user what is needed: {}",
                paused.step_index, paused.kind, paused.question
            )
        }
        Err(e) => {
            let spend = nasiko_orchestrator::maf::executor::platform_spend(db, execution_id).await;
            let _ = sqlx::query(
                "UPDATE maf_executions SET status = 'failed', error = $1, tokens_used = $2, \
                 cost_usd = $3, completed_at = now() WHERE id = $4",
            )
            .bind(e.to_string())
            .bind(spend.total_tokens)
            .bind(spend.total_cost_usd)
            .bind(execution_id)
            .execute(db)
            .await;
            format!("run_dynamic_workflow failed: {e}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{offered, parent_id, sub_task_part};
    use nasiko_orchestrator::maf::progress::{StepStatus, finished, started};
    use uuid::Uuid;

    #[test]
    fn sub_task_part_shape() {
        let id = Uuid::nil();
        let v = sub_task_part(
            3,
            id,
            &finished(1, "weather", StepStatus::Success, 120, 10, 5, 7),
        );
        assert_eq!(
            v,
            serde_json::json!({
                "type": "sub_task", "parent_id": "run_dynamic_workflow:3", "turn": 3,
                "execution_id": id.to_string(), "step_index": 1, "agent": "weather",
                "status": "success", "duration_ms": 120, "input_tokens": 10, "output_tokens": 5,
            })
        );
        let s = sub_task_part(0, id, &started(2, "a"));
        assert_eq!(s["status"], "started");
        assert!(s["duration_ms"].is_null());
        assert_eq!(parent_id(0), "run_dynamic_workflow:0");
        let f = sub_task_part(
            0,
            id,
            &finished(0, "a", StepStatus::AwaitingHuman, 1, 0, 0, 0),
        );
        assert_eq!(f["status"], "awaiting_human");
    }

    #[test]
    fn on_by_default_and_needs_two_candidates() {
        assert!(offered(None, 5));
        assert!(!offered(Some("0"), 5));
        assert!(!offered(Some("false"), 5));
        assert!(!offered(Some(" OFF "), 5));
        assert!(!offered(None, 1));
        assert!(offered(Some("true"), 2));
        assert!(offered(Some(" ON "), 3));
    }

    #[test]
    fn upsert_lane_keeps_latest_and_never_unfinishes() {
        let p = |step: u64, status: &str, out: u64| serde_json::json!({"execution_id": "e", "step_index": step, "status": status, "output_tokens": out});
        let mut lanes = Vec::new();
        super::upsert_lane(&mut lanes, &p(0, "started", 0));
        super::upsert_lane(&mut lanes, &p(1, "started", 0));
        super::upsert_lane(&mut lanes, &p(0, "success", 42));
        super::upsert_lane(&mut lanes, &p(0, "working", 0));
        assert_eq!(lanes.len(), 2);
        assert_eq!(lanes[0]["status"], "success");
        assert_eq!(lanes[0]["output_tokens"], 42);
        assert_eq!(lanes[1]["status"], "started");
    }
}
