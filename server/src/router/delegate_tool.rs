//! `run_dynamic_workflow` on the chat path: an extra tool for the ReAct planner that fans a set of
//! agent tasks out as one MAF DAG run.
//!
//! Default on unless `NASIKO_ROUTER_DELEGATE_PARALLEL` is falsy, and offered only when a turn has at
//! least two candidate agents. Each call is queued on the MAF stream like any other workflow run
//! (an ephemeral `maf_executions` row, no `maf_id`), so the MAF worker owns it: stop, HITL pause and
//! resume, retries and restarts behave exactly as for a saved workflow.
//!
//! The chat turn watches the run without touching the DB: the worker publishes step events on the
//! execution's Redis lane channel (`nasiko_orchestrator::maf::lanes`) and a final `Done`, after
//! which the row is read once for the outcome.

use futures::StreamExt;
use nasiko_orchestrator::maf::delegate::{self, DelegateAgent};
use nasiko_orchestrator::maf::lanes::{self, LaneMessage};
use nasiko_orchestrator::maf::progress::StepEvent;
use nasiko_react_agent::{ToolDefinition, ToolDyn, ToolError};
use sqlx::PgPool;
use uuid::Uuid;

use crate::state::AppState;

/// Env switch for the tool (default on).
pub const ENV_FLAG: &str = "NASIKO_ROUTER_DELEGATE_PARALLEL";

/// How long a chat turn waits on a run before handing it off to the Runs page.
const WAIT: std::time::Duration = std::time::Duration::from_secs(600);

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
    pub redis: nasiko_redis::SharedRedis,
    /// Fan-out cap for the run's DAG.
    pub max_fan_out: usize,
    /// The chat turn's guard and flow. Worker steps run in their own per-step flows, so the turn's
    /// token and wall-clock budget is charged here, from each finished step's lane event.
    pub flow_guard: nasiko_flow::FlowGuard,
    pub turn_flow: Option<nasiko_flow::FlowContext>,
}

impl DelegateDeps {
    pub async fn from_state(
        state: &AppState,
        _user_id: Uuid,
        turn_flow: Option<nasiko_flow::FlowContext>,
    ) -> Self {
        Self {
            db: state.db.clone(),
            redis: state.redis.clone(),
            max_fan_out: state.flow_guard.config().max_fan_out as usize,
            flow_guard: state.flow_guard.clone(),
            turn_flow,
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
/// Reply metadata key for saved built-in tool calls (`name`, `success`, `duration_ms`).
pub const SAVED_TOOLS_KEY: &str = "builtin_tools";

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
        // Own task: the watch future is not `Sync`, the join handle is. Dropping it only stops
        // watching; the run itself belongs to the MAF worker.
        let deps = self.deps.clone();
        let agents = self.agents.clone();
        let user_id = self.user_id;
        let progress = self.progress.clone();
        let handle =
            tokio::spawn(async move { run_one(deps, agents, user_id, &args, progress).await });
        Box::pin(async move {
            match handle.await {
                Ok(text) => Ok(text),
                Err(e) => Ok(format!("run_dynamic_workflow failed: {e}")),
            }
        })
    }
}

/// Validates and queues one delegation, then watches its lanes; every failure becomes text for
/// the planner.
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
    // Validated before a row exists, so a bad call leaves nothing behind.
    let def = match delegate::to_workflow(&tasks, &agents, deps.max_fan_out) {
        Ok((def, _)) => def,
        Err(e) => return format!("run_dynamic_workflow rejected: {e}"),
    };
    // The turn's budget first: a turn already out of tokens or time starts no run.
    if let Some(flow) = &deps.turn_flow
        && let Err(rejection) = deps.flow_guard.check(flow, delegate::TOOL_NAME).await
    {
        return format!("run_dynamic_workflow refused: turn budget: {rejection}");
    }
    let maf_json = serde_json::to_string(&def).unwrap_or_default();
    // One attempt: a retry would re-call every agent of a chat-planned fan-out.
    let execution_id: Uuid = match sqlx::query_scalar(
        "INSERT INTO maf_executions (maf_id, user_id, status, max_attempts, maf_json) \
         VALUES (NULL, $1, 'pending', 1, $2::jsonb) RETURNING id",
    )
    .bind(user_id)
    .bind(&maf_json)
    .fetch_one(&deps.db)
    .await
    {
        Ok(id) => id,
        Err(e) => return format!("run_dynamic_workflow failed to start: {e}"),
    };

    // Subscribed before the job is queued, so no lane message can be missed.
    let pubsub = match subscribe(&deps.redis, execution_id).await {
        Ok(p) => p,
        Err(e) => {
            discard(&deps.db, execution_id).await;
            return format!("run_dynamic_workflow failed to start: {e}");
        }
    };
    if let Err(e) = enqueue(&deps.redis, execution_id, &maf_json, user_id).await {
        discard(&deps.db, execution_id).await;
        return format!("run_dynamic_workflow failed to start: {e}");
    }
    if let Some(out) = &progress {
        let _ = out.send(DelegateProgress::Started { execution_id });
    }

    let mut messages = pubsub.into_on_message();
    let deadline = tokio::time::sleep(WAIT);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            msg = messages.next() => {
                let Some(msg) = msg else {
                    // Redis dropped the lane channel: the row still has the truth.
                    return outcome(&deps.db, execution_id).await.unwrap_or_else(|| running(execution_id));
                };
                let Ok(payload) = msg.get_payload::<String>() else { continue };
                match LaneMessage::decode(&payload) {
                    Some(LaneMessage::Step { event }) => {
                        if let Some(text) = charge_turn(&deps, user_id, execution_id, &event).await {
                            return text;
                        }
                        if let Some(out) = &progress {
                            let _ = out.send(DelegateProgress::Step { execution_id, event });
                        }
                    }
                    // `None` from `outcome` = a worker takeover; keep watching for the new owner.
                    Some(LaneMessage::Done) => {
                        if let Some(text) = outcome(&deps.db, execution_id).await {
                            return text;
                        }
                    }
                    None => {}
                }
            }
            () = &mut deadline => return running(execution_id),
        }
    }
}

/// Charges a finished step's tokens to the chat turn's flow. Over budget (tokens or wall clock),
/// the run is stopped and the planner told why.
async fn charge_turn(
    deps: &DelegateDeps,
    user_id: Uuid,
    execution_id: Uuid,
    event: &nasiko_orchestrator::maf::progress::StepEvent,
) -> Option<String> {
    use nasiko_orchestrator::maf::progress::StepStatus;
    let flow = deps.turn_flow.as_ref()?;
    if matches!(event.status, StepStatus::Started | StepStatus::Working) {
        return None;
    }
    let tokens = (event.input_tokens + event.output_tokens + event.tokens_used).max(0) as u64;
    let over = if tokens > 0 {
        deps.flow_guard.record_tokens(flow, tokens).await.err()
    } else {
        None
    };
    let over = match over {
        Some(r) => Some(r),
        None => deps.flow_guard.check(flow, delegate::TOOL_NAME).await.err(),
    }?;
    stop_run(deps, user_id, execution_id).await;
    Some(format!(
        "run_dynamic_workflow stopped: turn budget: {over}. Execution {execution_id}; partial results are under Runs."
    ))
}

async fn stop_run(deps: &DelegateDeps, user_id: Uuid, execution_id: Uuid) {
    use nasiko_orchestrator::maf::stop;
    let ids = [execution_id];
    match stop::stop_in_db(&deps.db, user_id, stop::StopScope::Executions(&ids)).await {
        Ok(report) => {
            if let Ok(mut conn) = deps.redis.connection().await {
                let _ = stop::notify_owners(&mut conn, &report.were_running()).await;
            }
        }
        Err(e) => tracing::warn!(%execution_id, error = %e, "turn budget: stopping run failed"),
    }
}

async fn subscribe(
    redis: &nasiko_redis::SharedRedis,
    execution_id: Uuid,
) -> redis::RedisResult<redis::aio::PubSub> {
    let mut pubsub = redis.client().get_async_pubsub().await?;
    pubsub.subscribe(lanes::channel(execution_id)).await?;
    Ok(pubsub)
}

async fn enqueue(
    redis: &nasiko_redis::SharedRedis,
    execution_id: Uuid,
    maf_json: &str,
    user_id: Uuid,
) -> Result<(), String> {
    let mut conn = redis
        .connection()
        .await
        .map_err(|e| format!("redis connection failed: {e}"))?;
    let queued: redis::RedisResult<String> = redis::cmd("XADD")
        .arg(nasiko_orchestrator::maf::STREAM_KEY)
        .arg("*")
        .arg("execution_id")
        .arg(execution_id.to_string())
        .arg("maf_json")
        .arg(maf_json)
        .arg("user_id")
        .arg(user_id.to_string())
        .arg(lanes::JOB_FIELD)
        .arg("1")
        .query_async(&mut conn)
        .await;
    queued
        .map(|_| ())
        .map_err(|e| format!("failed to enqueue job: {e}"))
}

/// Removes a row whose job never got queued.
async fn discard(db: &PgPool, execution_id: Uuid) {
    let _ = sqlx::query("DELETE FROM maf_executions WHERE id = $1")
        .bind(execution_id)
        .execute(db)
        .await;
}

fn running(execution_id: Uuid) -> String {
    format!(
        "run_dynamic_workflow is still running as execution {execution_id}; its result will be on the Runs page."
    )
}

/// Statuses a user stop leaves on the row.
const STOPPED_STATUSES: [&str; 2] = [nasiko_types::maf::STOPPED, "canceled"];

fn is_stopped(status: &str) -> bool {
    STOPPED_STATUSES.contains(&status)
}

/// The run's outcome worded for the planner, from its row; `None` while it is still in flight.
async fn outcome(db: &PgPool, execution_id: Uuid) -> Option<String> {
    let row: Option<(String, Option<String>, Option<String>)> =
        sqlx::query_as("SELECT status, output, error FROM maf_executions WHERE id = $1")
            .bind(execution_id)
            .fetch_optional(db)
            .await
            .ok()
            .flatten();
    let Some((status, output, error)) = row else {
        return Some(format!(
            "run_dynamic_workflow: execution {execution_id} is gone."
        ));
    };
    word(&status, output, error, execution_id)
}

/// Pure wording of a row's state, unit-tested.
fn word(
    status: &str,
    output: Option<String>,
    error: Option<String>,
    execution_id: Uuid,
) -> Option<String> {
    match status {
        // Marked final: the workflow's last steps already shaped the answer (e.g. a humanizer
        // step), so the planner must relay it, not send it through another agent.
        "success" => Some(format!(
            "run_dynamic_workflow completed. This is the FINAL result: every step, including any \
             rewriting or polishing step, already ran. Relay it to the user as-is; do not call \
             another agent to rework it.\n\n{}",
            output.unwrap_or_default()
        )),
        "failed" => Some(format!(
            "run_dynamic_workflow failed: {}",
            error.unwrap_or_else(|| "unknown error".into())
        )),
        s if s == nasiko_types::maf::AWAITING_HUMAN => Some(format!(
            "run_dynamic_workflow paused: a step is waiting for the user's approval or answer \
             (execution {execution_id}). It resumes once they respond; the result will be on the Runs page."
        )),
        s if is_stopped(s) => {
            Some("run_dynamic_workflow stopped by the user before it finished.".to_string())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{offered, parent_id, sub_task_part, word};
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
    fn stop_statuses_are_sticky() {
        assert!(super::is_stopped("stopped"));
        assert!(super::is_stopped("canceled"));
        assert!(!super::is_stopped("running"));
        assert!(!super::is_stopped("success"));
    }

    #[test]
    fn row_states_are_worded() {
        let id = Uuid::nil();
        let done = word("success", Some("ok".into()), None, id).unwrap();
        assert!(done.contains("FINAL result"));
        assert!(done.ends_with("\n\nok"));
        assert!(
            word("failed", None, Some("boom".into()), id)
                .unwrap()
                .contains("boom")
        );
        assert!(
            word("awaiting_human", None, None, id)
                .unwrap()
                .contains("paused")
        );
        assert!(word("stopped", None, None, id).unwrap().contains("stopped"));
        assert_eq!(word("running", None, None, id), None);
        assert_eq!(word("pending", None, None, id), None);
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
