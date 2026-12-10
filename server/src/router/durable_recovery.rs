//! Recovering a durable agent's reply after its pod died mid-stream.
//!
//! A durable agent keeps its task in the shared task store, so a replacement pod can finish the
//! turn. When the direct-chat SSE relay loses the agent connection it polls the agent's standard
//! A2A `GetTask` until the task settles, then replays the result as SSE frames.
//!
//! Each poll resolves the agent's address afresh ([`current_hop`]): a replacement pod need not
//! listen where the cut one did (a Kubernetes pod IP changes with the pod).

use std::future::Future;
use std::time::Duration;

use bytes::Bytes;
use rand::Rng;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::agent_resolver::{Caller, ResolveError, resolve_target};
use crate::agent_wake::AgentWake;
use crate::agents::open_tasks::Observed;
use crate::state::AppState;

/// The pause after the first `GetTask` poll; it doubles after each poll that finds the task still
/// running, up to [`RECOVERY_MAX_POLL_INTERVAL`].
pub(crate) const RECOVERY_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// The longest pause between polls.
pub(crate) const RECOVERY_MAX_POLL_INTERVAL: Duration = Duration::from_secs(15);
/// Budget for a single `GetTask` request, so a hung replacement pod cannot stall recovery.
pub(crate) const RECOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);
/// The longest a recovery waits, however much of the turn's own budget is left: an agent that
/// opted in but cannot resume costs the user (and the platform) at most this, not the whole turn.
pub(crate) const RECOVERY_MAX_WAIT: Duration = Duration::from_secs(180);
/// Each pause is spread by up to this fraction either way, so turns cut at the same moment (a node
/// lost with many agent pods on it) do not poll in lockstep.
const POLL_JITTER: f64 = 0.2;

/// Shown while a relay waits for a restarted durable agent to finish its turn; the routed path
/// shows the same words.
pub(crate) const RECOVERY_NOTICE: &str = nasiko_react_agent::RECOVERY_NOTICE;

/// Task states in which the agent is still running, so polling continues.
const IN_PROGRESS_STATES: [&str; 2] = ["submitted", "working"];

/// The A2A extension an agent declares on its card to say a replacement pod finishes a task
/// interrupted by a restart when asked with `GetTask`. Recovery is opt-in: an agent that cannot
/// resume would otherwise leave the user waiting out the whole call budget.
pub(crate) const RESUMABLE_TASKS_EXTENSION: &str = "urn:nasiko:a2a:resumable-tasks:v1";

/// Whether a cut reply from this agent is worth recovering: it keeps its tasks durably and its
/// stored card declares [`RESUMABLE_TASKS_EXTENSION`]. Any error or a missing row counts as no.
pub(crate) async fn can_resume(db: &PgPool, agent_id: Uuid) -> bool {
    let declared = json!([{ "uri": RESUMABLE_TASKS_EXTENSION }]);
    let found = sqlx::query_scalar::<_, Option<bool>>(
        "SELECT state_mode = 'durable' \
                AND COALESCE(capabilities->'extensions' @> $2::jsonb, false) \
         FROM agents WHERE id = $1",
    )
    .bind(agent_id)
    .bind(declared)
    .fetch_optional(db)
    .await;
    match found {
        Ok(row) => row.flatten().unwrap_or(false),
        Err(error) => {
            tracing::warn!(%agent_id, %error, "could not check whether the agent can resume a cut reply");
            false
        }
    }
}

/// How close to the turn's deadline a cut counts as the turn running out of time. The call's own
/// total timeout starts a moment after the deadline the relay computes from the turn's start, so
/// a cut by that timeout lands just past the deadline; one that lands earlier is something else.
const DEADLINE_SLACK: Duration = Duration::from_secs(1);

/// Whether the turn has used up its own time budget by now, so nothing is left to recover within.
/// Whether the cut was a timeout plays no part: a killed pod vanishes without closing its
/// connection, and the server learns of it when its TCP keepalive probes go unanswered (reqwest
/// keeps alive after 15 seconds idle by default), which surfaces as a timeout long before the
/// turn's own deadline.
pub(crate) fn budget_spent(deadline: Instant) -> bool {
    Instant::now() + DEADLINE_SLACK >= deadline
}

/// Why a reply that ended without its final event was not recovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecoverySkip {
    /// This turn already recovered once.
    AlreadyRecovered,
    /// The turn's own deadline has passed.
    DeadlinePassed,
    /// The reply never reported a task.
    NoTask,
    /// The reply's last task state was already final.
    TaskFinished,
    /// The agent is not durable, or its card does not declare [`RESUMABLE_TASKS_EXTENSION`].
    NotResumable,
}

impl RecoverySkip {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::AlreadyRecovered => "already recovered once this turn",
            Self::DeadlinePassed => "the turn's deadline has passed",
            Self::NoTask => "the reply reported no task",
            Self::TaskFinished => "the task was already final",
            Self::NotResumable => "the agent is not durable or does not declare resumable tasks",
        }
    }
}

/// The task to recover once a reply ended without its final event, or why not. The opt-in
/// lookup ([`can_resume`]) is left to the caller, after this, so a reply with nothing worth
/// recovering never queries.
pub(crate) fn recoverable_task(
    already_recovered: bool,
    budget_spent: bool,
    last_task: Option<&Observed>,
) -> Result<String, RecoverySkip> {
    if already_recovered {
        return Err(RecoverySkip::AlreadyRecovered);
    }
    if budget_spent {
        return Err(RecoverySkip::DeadlinePassed);
    }
    match last_task {
        None => Err(RecoverySkip::NoTask),
        Some(task) if task.terminal => Err(RecoverySkip::TaskFinished),
        Some(task) => Ok(task.task_id.clone()),
    }
}

/// One relay's recovery of a durable agent's reply that ended mid-task: what it needs to find the
/// agent again (its own id, so a poll never reaches another agent that took over the cut pod's
/// address), the relay's flow and trace, and the relay's own deadline. Attempted at most once.
///
/// Shared by every relay of an agent's reply (direct chat, the HITL resume), which differ only in
/// what they do with each event, so the decision and the polling live here once.
pub(crate) struct CutReplyRecovery {
    state: AppState,
    agent_id: Uuid,
    flow_id: String,
    traceparent: String,
    deadline: Instant,
    attempted: bool,
}

impl CutReplyRecovery {
    pub(crate) fn new(
        state: AppState,
        agent_id: Uuid,
        flow_id: String,
        traceparent: String,
        deadline: Instant,
    ) -> Self {
        Self {
            state,
            agent_id,
            flow_id,
            traceparent,
            deadline,
            attempted: false,
        }
    }

    /// Whether a recovery was started for this relay.
    pub(crate) fn attempted(&self) -> bool {
        self.attempted
    }

    /// Whether the relay has used up its own time ([`budget_spent`]): only then is a timeout the
    /// call's limit rather than a lost connection.
    pub(crate) fn budget_spent(&self) -> bool {
        budget_spent(self.deadline)
    }

    /// Called when the relayed reply ended (`cut` is why; `None` is a clean close) with
    /// `last_task` the last task state it carried. Returns the id of the task to recover, or
    /// `None` when there is nothing worth recovering ([`recoverable_task`], then the opt-in
    /// [`can_resume`], checked last so only a reply that ended mid-task ever queries). How the
    /// reply ended plays no part: a killed pod's connection usually ends in a timeout well before
    /// the relay's deadline. A broken reply, or one that ended with its task still open, that is
    /// not recovered logs why.
    pub(crate) async fn begin(
        &mut self,
        cut: Option<&reqwest::Error>,
        last_task: Option<&Observed>,
    ) -> Option<String> {
        let candidate = match recoverable_task(self.attempted, self.budget_spent(), last_task) {
            Ok(id) if can_resume(&self.state.db, self.agent_id).await => Ok(id),
            Ok(_) => Err(RecoverySkip::NotResumable),
            Err(skip) => Err(skip),
        };
        let open_task_id = match candidate {
            Ok(id) => id,
            Err(skip) => {
                if cut.is_some() || last_task.is_some_and(|o| !o.terminal) {
                    tracing::warn!(
                        agent_id = %self.agent_id,
                        closed_cleanly = cut.is_none(),
                        skipped_because = skip.as_str(),
                        "agent reply ended mid-task and was not recovered"
                    );
                }
                return None;
            }
        };
        self.attempted = true;
        tracing::info!(
            agent_id = %self.agent_id,
            agent_task_id = %open_task_id,
            closed_cleanly = cut.is_none(),
            seconds_to_deadline = self
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs(),
            "agent reply ended mid-task; recovering the task with GetTask"
        );
        Some(open_task_id)
    }

    /// Waits for the task to settle ([`await_task`]) and returns the frames that replay it, or
    /// `None` when it could not be recovered.
    pub(crate) async fn settled_frames(&self, agent_task_id: &str) -> Option<Vec<Bytes>> {
        let task = self.settled_task(agent_task_id).await?;
        Some(task_frames(&task))
    }

    /// Waits for the task to settle ([`await_task`]) and returns it, or `None` when it could not
    /// be recovered.
    pub(crate) async fn settled_task(&self, agent_task_id: &str) -> Option<Value> {
        let next_hop = || current_hop(&self.state, self.agent_id, &self.flow_id, &self.traceparent);
        await_task(
            &self.state.agent_client,
            next_hop,
            agent_task_id,
            self.deadline,
        )
        .await
    }
}

/// Where one `GetTask` goes and what it carries.
#[derive(Clone)]
pub(crate) struct AgentHop {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub traceparent: String,
}

/// The `agents.status` values that clear on their own, so a poll that meets one keeps waiting: an
/// update or redeploy (`deploying`). An ordinary pod restart leaves the row `running` and surfaces
/// as a runtime-level wait (`WorkloadDown`) instead. Every other status the resolver refuses
/// (`stopped`, `failed`, `crashed` from the crash guardian, `registered`, ...) is set by an operator
/// or a reconciler and does not clear on its own.
const TRANSITIONAL_STATUSES: [&str; 1] = ["deploying"];

/// Why a poll could not be sent to the agent.
#[derive(Debug)]
pub(crate) enum Unreachable {
    /// It may be reachable shortly (a replacement pod coming up); poll again.
    NotYet(String),
    /// Waiting will not change it; stop recovering.
    Never(String),
}

/// Sorts a resolve failure into wait or give up. Retried: a row that says running while its
/// workload does not yet (`WorkloadDown`, the replacement pod is pending), a park racing the
/// request, a missing endpoint (the live lookup can fail while the pod is replaced and an
/// in-cluster agent has no stored URL to fall back to), a database error, and a transitional
/// status. Given up: a deleted agent and any other status.
fn unreachable(error: &ResolveError) -> Unreachable {
    let problem = error.to_string();
    match error {
        ResolveError::NotFound => Unreachable::Never(problem),
        ResolveError::NotRunning(status) if !TRANSITIONAL_STATUSES.contains(&status.as_str()) => {
            Unreachable::Never(problem)
        }
        ResolveError::NotRunning(_)
        | ResolveError::WorkloadDown(_)
        | ResolveError::ParkedMidRequest(_)
        | ResolveError::NoEndpoint(_)
        | ResolveError::Db(_) => Unreachable::NotYet(problem),
    }
}

/// Where `agent_id` is reached now, through the same seams a dispatch uses: the wake, then the
/// resolver (live runtime address, the injection proxy when memory is on, else the stored URL).
/// Resolving this agent's own id is what keeps a poll from reaching another agent that took over
/// the cut pod's address. A refused wake is retried (a wake fails or is declined for reasons that
/// pass); a harness agent, which has no endpoint at all, is given up on.
pub(crate) async fn current_hop(
    state: &AppState,
    agent_id: Uuid,
    flow_id: &str,
    traceparent: &str,
) -> Result<AgentHop, Unreachable> {
    state
        .agent_wake
        .before_forward(agent_id, Some(flow_id))
        .await
        .map_err(Unreachable::NotYet)?;
    let caller = Caller {
        flow_id: Some(flow_id.to_owned()),
    };
    let target = resolve_target(state, agent_id, &caller)
        .await
        .map_err(|error| unreachable(&error))?
        .into_forward_target()
        .ok_or_else(|| Unreachable::Never("a harness agent has no endpoint".to_string()))?;
    Ok(AgentHop {
        url: target.url,
        headers: target.headers,
        traceparent: traceparent.to_owned(),
    })
}

/// Polls `GetTask` until the task leaves `submitted`/`working`, asking `next_hop` where the agent
/// is before every poll (a failed resolve is retried like a transport error). Returns the task
/// for any other state (terminal, `input-required`, `auth-required`), or `None` on a JSON-RPC
/// error, a permanent HTTP error, or at the deadline. The deadline is the earlier of
/// `turn_deadline` and [`RECOVERY_MAX_WAIT`] from now, and the wait never passes it: resolves,
/// requests and sleeps are cut off at it. Polls back off from [`RECOVERY_POLL_INTERVAL`] to
/// [`RECOVERY_MAX_POLL_INTERVAL`], jittered.
pub(crate) async fn await_task<F, Fut>(
    client: &reqwest::Client,
    next_hop: F,
    agent_task_id: &str,
    turn_deadline: Instant,
) -> Option<Value>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<AgentHop, Unreachable>>,
{
    let deadline = recovery_deadline(turn_deadline, Instant::now());
    await_task_every(
        client,
        next_hop,
        agent_task_id,
        deadline,
        RECOVERY_POLL_INTERVAL,
    )
    .await
}

/// When a recovery started at `now` gives up: at the turn's own deadline or after
/// [`RECOVERY_MAX_WAIT`], whichever is first.
fn recovery_deadline(turn_deadline: Instant, now: Instant) -> Instant {
    turn_deadline.min(now + RECOVERY_MAX_WAIT)
}

/// The pause after the `poll`-th poll (counted from 1): `base` doubled each time, capped at
/// [`RECOVERY_MAX_POLL_INTERVAL`].
fn backoff(poll: u32, base: Duration) -> Duration {
    let doublings = poll.saturating_sub(1).min(16);
    base.saturating_mul(1_u32 << doublings)
        .min(RECOVERY_MAX_POLL_INTERVAL)
}

/// `pause` spread by up to [`POLL_JITTER`] either way.
fn jittered(pause: Duration) -> Duration {
    pause.mul_f64(rand::rng().random_range((1.0 - POLL_JITTER)..=(1.0 + POLL_JITTER)))
}

async fn await_task_every<F, Fut>(
    client: &reqwest::Client,
    next_hop: F,
    agent_task_id: &str,
    deadline: Instant,
    poll: Duration,
) -> Option<Value>
where
    F: Fn() -> Fut,
    Fut: Future<Output = Result<AgentHop, Unreachable>>,
{
    let mut polls = 0_u32;
    let mut last_problem = String::new();
    // Every await is bounded by `deadline`, so a hung request or a long sleep cannot overrun it.
    while Instant::now() < deadline {
        polls += 1;
        let poll_once = async {
            match next_hop().await {
                Ok(hop) => get_task(client, &hop, agent_task_id).await,
                Err(Unreachable::NotYet(problem)) => {
                    Reply::Retry(format!("agent not reachable yet: {problem}"))
                }
                Err(Unreachable::Never(problem)) => {
                    Reply::GiveUp(format!("agent not reachable: {problem}"))
                }
            }
        };
        let Ok(reply) = tokio::time::timeout_at(deadline, poll_once).await else {
            break;
        };
        match reply {
            Reply::RpcError(code) => {
                tracing::warn!(
                    agent_task_id,
                    ?code,
                    polls,
                    "agent refused GetTask; giving up on recovery"
                );
                return None;
            }
            Reply::GiveUp(problem) => {
                tracing::warn!(agent_task_id, polls, %problem, "GetTask will not succeed; giving up on recovery");
                return None;
            }
            Reply::Task(task) if !is_in_progress(&task) => {
                let state = nasiko_types::a2a::task_status_of(&task).map(|(_, state)| state);
                tracing::info!(
                    agent_task_id,
                    polls,
                    ?state,
                    "agent task settled; replaying it"
                );
                return Some(task);
            }
            Reply::Task(_) => last_problem.clear(),
            Reply::Retry(problem) => {
                tracing::debug!(agent_task_id, polls, %problem, "GetTask poll failed; retrying");
                last_problem = problem;
            }
        }
        tokio::time::sleep_until(deadline.min(Instant::now() + jittered(backoff(polls, poll))))
            .await;
    }
    tracing::warn!(
        agent_task_id,
        polls,
        last_problem,
        "recovery deadline reached before the task settled"
    );
    None
}

enum Reply {
    /// The agent answered with a JSON-RPC error (its code, when it gave one).
    RpcError(Option<i64>),
    Task(Value),
    /// A transport failure or a status that may clear once the agent is back up.
    Retry(String),
    /// A status that will not change by asking again.
    GiveUp(String),
}

/// Whether an HTTP error status is worth polling through: server errors, request timeouts and
/// rate limits clear; any other 4xx does not.
fn is_transient(status: reqwest::StatusCode) -> bool {
    status.is_server_error()
        || status == reqwest::StatusCode::REQUEST_TIMEOUT
        || status == reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// One `GetTask` call.
async fn get_task(client: &reqwest::Client, hop: &AgentHop, agent_task_id: &str) -> Reply {
    let body = json!({
        "jsonrpc": "2.0",
        "id": Uuid::new_v4().to_string(),
        "method": "GetTask",
        "params": {"id": agent_task_id},
    });
    let mut req = client
        .post(&hop.url)
        .header("A2A-Version", nasiko_types::a2a::A2A_VERSION_HEADER_VALUE)
        .header(
            nasiko_agent_proxy::headers::HEADER_TRACEPARENT,
            &hop.traceparent,
        )
        .timeout(RECOVERY_REQUEST_TIMEOUT)
        .json(&body);
    for (name, value) in &hop.headers {
        req = req.header(name, value);
    }
    let response = match req.send().await {
        Ok(response) => response,
        Err(error) => return Reply::Retry(format!("transport error: {error}")),
    };
    let status = response.status();
    if !status.is_success() {
        let problem = format!("HTTP {status}");
        return if is_transient(status) {
            Reply::Retry(problem)
        } else {
            Reply::GiveUp(problem)
        };
    }
    let rpc: Value = match response.json().await {
        Ok(rpc) => rpc,
        Err(error) => return Reply::Retry(format!("unreadable reply: {error}")),
    };
    if let Some(error) = rpc.get("error") {
        return Reply::RpcError(error.get("code").and_then(Value::as_i64));
    }
    match rpc.get("result") {
        Some(result) => Reply::Task(result.get("task").unwrap_or(result).clone()),
        None => Reply::Retry("reply has neither result nor error".to_string()),
    }
}

fn is_in_progress(task: &Value) -> bool {
    nasiko_types::a2a::task_status_of(task)
        .is_some_and(|(_, state)| IN_PROGRESS_STATES.contains(&state.as_str()))
}

/// The SSE frames that replay a settled task: one per artifact, then its status verbatim.
pub(crate) fn task_frames(task: &Value) -> Vec<Bytes> {
    let task_id = task.get("id").cloned().unwrap_or(Value::Null);
    let context_id = task.get("contextId").cloned().unwrap_or(Value::Null);
    let artifacts = task
        .get("artifacts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let artifact_frames = artifacts.iter().map(|artifact| {
        json!({"artifactUpdate": {
            "taskId": task_id, "contextId": context_id,
            "artifact": artifact, "lastChunk": true}})
    });
    let status = task.get("status").cloned().unwrap_or(Value::Null);
    let status_frame =
        json!({"statusUpdate": {"taskId": task_id, "contextId": context_id, "status": status}});
    artifact_frames
        .chain(std::iter::once(status_frame))
        .map(sse_frame)
        .collect()
}

fn sse_frame(result: Value) -> Bytes {
    let envelope = json!({"jsonrpc": "2.0", "id": "recovered", "result": result});
    Bytes::from(format!("data: {envelope}\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, extract::State, routing::post};
    use nasiko_types::a2a::{StreamDisposition, classify_stream_disposition};
    use std::sync::{Arc, Mutex};

    const TEST_POLL: Duration = Duration::from_millis(10);

    /// A hop source that resolves to `hop` on every poll.
    fn fixed(
        hop: &AgentHop,
    ) -> impl Fn() -> std::future::Ready<Result<AgentHop, Unreachable>> + use<> {
        let hop = hop.clone();
        move || std::future::ready(Ok(hop.clone()))
    }

    type Seen = Arc<Mutex<Vec<Value>>>;
    type StubState = (Seen, Arc<Vec<Value>>);

    /// Serves `replies` in order (the last one repeats) and records every request body.
    async fn stub_agent(replies: Vec<Value>) -> (AgentHop, Seen) {
        let seen: Seen = Arc::default();
        let state: StubState = (seen.clone(), Arc::new(replies));
        let app = Router::new()
            .route(
                "/",
                post(
                    |State((seen, replies)): State<StubState>, body: String| async move {
                        let mut seen = seen.lock().unwrap();
                        seen.push(serde_json::from_str(&body).unwrap());
                        let idx = (seen.len() - 1).min(replies.len() - 1);
                        axum::Json(replies[idx].clone())
                    },
                ),
            )
            .with_state(state);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let hop = AgentHop {
            url,
            headers: vec![],
            traceparent: "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
        };
        (hop, seen)
    }

    fn task(state: &str, artifacts: Vec<Value>) -> Value {
        json!({"jsonrpc":"2.0","id":"1","result":{"task":{
            "id":"agent-task-1","contextId":"ctx-1",
            "status":{"state":state},"artifacts":artifacts}}})
    }

    fn far_deadline() -> Instant {
        Instant::now() + Duration::from_secs(10)
    }

    #[tokio::test]
    async fn await_task_returns_the_task_once_it_is_finished() {
        let done = task("TASK_STATE_COMPLETED", vec![json!({"artifactId":"a"})]);
        let (hop, seen) = stub_agent(vec![
            task("TASK_STATE_WORKING", vec![]),
            task("TASK_STATE_WORKING", vec![]),
            done,
        ])
        .await;

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            far_deadline(),
            TEST_POLL,
        )
        .await
        .expect("finished task");

        assert_eq!(got["status"]["state"], "TASK_STATE_COMPLETED");
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 3);
        for body in seen.iter() {
            assert_eq!(body["method"], "GetTask");
            assert_eq!(body["params"]["id"], "agent-task-1");
        }
    }

    #[tokio::test]
    async fn await_task_gives_up_on_a_jsonrpc_error() {
        let (hop, seen) = stub_agent(vec![
            json!({"jsonrpc":"2.0","id":"1","error":{"code":-32001}}),
        ])
        .await;

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            far_deadline(),
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn await_task_gives_up_at_the_deadline() {
        let (hop, _seen) = stub_agent(vec![task("working", vec![])]).await;
        let deadline = Instant::now() + Duration::from_millis(200);

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            deadline,
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
    }

    #[tokio::test]
    async fn await_task_returns_at_the_deadline_when_the_agent_hangs() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let hop = AgentHop {
            url: format!("http://{}/", listener.local_addr().unwrap()),
            headers: vec![],
            traceparent: "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
        };
        // Accepts connections and never answers.
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok(conn) = listener.accept().await {
                held.push(conn);
            }
        });
        let started = Instant::now();

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            started + Duration::from_millis(300),
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    /// Answers every request with `status` and records the headers it carried.
    async fn stub_status(status: u16) -> (AgentHop, Arc<Mutex<Vec<axum::http::HeaderMap>>>) {
        let seen: Arc<Mutex<Vec<axum::http::HeaderMap>>> = Arc::default();
        let app = Router::new()
            .route(
                "/",
                post(
                    move |State(seen): State<Arc<Mutex<Vec<axum::http::HeaderMap>>>>,
                          headers: axum::http::HeaderMap| async move {
                        seen.lock().unwrap().push(headers);
                        axum::http::StatusCode::from_u16(status).unwrap()
                    },
                ),
            )
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let hop = AgentHop {
            url,
            headers: vec![("authorization".into(), "Bearer test".into())],
            traceparent: "00-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-bbbbbbbbbbbbbbbb-01".into(),
        };
        (hop, seen)
    }

    #[tokio::test]
    async fn await_task_gives_up_on_a_permanent_http_error() {
        let (hop, seen) = stub_status(404).await;

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            far_deadline(),
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn await_task_keeps_polling_through_a_server_error() {
        let (hop, seen) = stub_status(502).await;

        let got = await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            Instant::now() + Duration::from_millis(200),
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
        assert!(seen.lock().unwrap().len() > 1);
    }

    #[tokio::test]
    async fn the_get_task_request_carries_version_credentials_and_trace() {
        let (hop, seen) = stub_status(404).await;

        await_task_every(
            &reqwest::Client::new(),
            fixed(&hop),
            "agent-task-1",
            far_deadline(),
            TEST_POLL,
        )
        .await;

        let seen = seen.lock().unwrap();
        let headers = &seen[0];
        assert_eq!(headers["a2a-version"], "1.0");
        assert_eq!(headers["authorization"], "Bearer test");
        assert_eq!(headers["traceparent"], hop.traceparent.as_str());
    }

    #[tokio::test]
    async fn await_task_resolves_the_agent_afresh_on_every_poll() {
        // The cut pod's address: nothing listens there any more.
        let dead = {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        let (live, seen) = stub_agent(vec![task(
            "TASK_STATE_COMPLETED",
            vec![json!({"artifactId":"a"})],
        )])
        .await;
        let resolves = Arc::new(Mutex::new(0_u32));
        let next_hop = {
            let resolves = resolves.clone();
            move || {
                let mut n = resolves.lock().unwrap();
                *n += 1;
                let hop = match *n {
                    // The replacement pod is not ready yet.
                    1 => Err(unreachable(&ResolveError::WorkloadDown("Pending".into()))),
                    2 => Ok(AgentHop {
                        url: dead.clone(),
                        ..live.clone()
                    }),
                    _ => Ok(live.clone()),
                };
                std::future::ready(hop)
            }
        };

        let got = await_task_every(
            &reqwest::Client::new(),
            next_hop,
            "agent-task-1",
            far_deadline(),
            TEST_POLL,
        )
        .await
        .expect("task recovered from the new address");

        assert_eq!(got["status"]["state"], "TASK_STATE_COMPLETED");
        assert_eq!(*resolves.lock().unwrap(), 3);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    /// Polls with a hop source that always fails with `error`; returns the result and how many
    /// times the agent was resolved.
    async fn poll_unresolvable(error: fn() -> ResolveError) -> (Option<Value>, u32) {
        let resolves = Arc::new(Mutex::new(0_u32));
        let next_hop = {
            let resolves = resolves.clone();
            move || {
                *resolves.lock().unwrap() += 1;
                std::future::ready(Err(unreachable(&error())))
            }
        };
        let got = await_task_every(
            &reqwest::Client::new(),
            next_hop,
            "agent-task-1",
            Instant::now() + Duration::from_millis(200),
            TEST_POLL,
        )
        .await;
        let resolves = *resolves.lock().unwrap();
        (got, resolves)
    }

    #[tokio::test]
    async fn await_task_gives_up_at_once_on_a_deleted_agent() {
        let (got, resolves) = poll_unresolvable(|| ResolveError::NotFound).await;
        assert!(got.is_none());
        assert_eq!(resolves, 1);
    }

    #[tokio::test]
    async fn await_task_gives_up_at_once_on_a_stopped_or_crashed_agent() {
        let settled: [fn() -> ResolveError; 3] = [
            || ResolveError::NotRunning("stopped".into()),
            || ResolveError::NotRunning("crashed".into()),
            || ResolveError::NotRunning("failed".into()),
        ];
        for error in settled {
            let (got, resolves) = poll_unresolvable(error).await;
            assert!(got.is_none());
            assert_eq!(resolves, 1, "{:?}", error());
        }
    }

    #[tokio::test]
    async fn await_task_keeps_polling_an_agent_that_is_coming_back() {
        let coming_back: [fn() -> ResolveError; 4] = [
            || ResolveError::NotRunning("deploying".into()),
            || ResolveError::WorkloadDown("Pending".into()),
            || ResolveError::ParkedMidRequest("waking".into()),
            || ResolveError::NoEndpoint("agent".into()),
        ];
        for error in coming_back {
            let (got, resolves) = poll_unresolvable(error).await;
            assert!(got.is_none());
            assert!(resolves > 1, "{:?}", error());
        }
    }

    fn frame_data(frame: &bytes::Bytes) -> String {
        let text = std::str::from_utf8(frame).unwrap();
        text.strip_prefix("data: ").unwrap().trim_end().to_string()
    }

    #[test]
    fn task_frames_replay_artifacts_then_status() {
        let paused = json!({
            "id":"agent-task-1","contextId":"ctx-1",
            "status":{"state":"input-required","metadata":{"nasiko":{"q":"which?"}}},
            "artifacts":[{"artifactId":"a"},{"artifactId":"b"}]});

        let frames = task_frames(&paused);

        assert_eq!(frames.len(), 3);
        let first: Value = serde_json::from_str(&frame_data(&frames[0])).unwrap();
        assert_eq!(first["result"]["artifactUpdate"]["taskId"], "agent-task-1");
        assert_eq!(first["result"]["artifactUpdate"]["lastChunk"], true);
        let last = frame_data(&frames[2]);
        assert_eq!(
            classify_stream_disposition(&last),
            StreamDisposition::Paused
        );
        for f in &frames {
            assert_eq!(
                crate::router::a2a_dispatch::extract_failure_message(&frame_data(f)),
                None
            );
        }

        let failed = json!({"id":"t","contextId":"c","status":{"state":"TASK_STATE_FAILED",
            "message":{"parts":[{"text":"boom"}]}}});
        let frames = task_frames(&failed);
        assert_eq!(frames.len(), 1);
        assert_eq!(
            crate::router::a2a_dispatch::extract_failure_message(&frame_data(&frames[0])),
            Some("boom".to_string())
        );
    }

    #[test]
    fn polls_back_off_from_three_to_fifteen_seconds() {
        let pause = |poll| backoff(poll, RECOVERY_POLL_INTERVAL).as_secs();
        assert_eq!(
            [
                pause(1),
                pause(2),
                pause(3),
                pause(4),
                pause(10),
                pause(u32::MAX)
            ],
            [3, 6, 12, 15, 15, 15]
        );
    }

    #[test]
    fn a_pause_is_spread_by_at_most_a_fifth_either_way() {
        let pause = Duration::from_secs(10);
        let spread: Vec<Duration> = (0..500).map(|_| jittered(pause)).collect();
        assert!(
            spread
                .iter()
                .all(|d| *d >= Duration::from_secs(8) && *d <= Duration::from_secs(12))
        );
        assert!(
            spread.iter().any(|d| *d != pause),
            "the pauses are actually spread"
        );
    }

    #[test]
    fn recovery_waits_at_most_its_own_cap_within_the_turn_budget() {
        let now = Instant::now();
        let long_turn = now + Duration::from_secs(600);
        assert_eq!(recovery_deadline(long_turn, now), now + RECOVERY_MAX_WAIT);
        let short_turn = now + Duration::from_secs(60);
        assert_eq!(recovery_deadline(short_turn, now), short_turn);
    }
}

#[cfg(test)]
mod gate_tests {
    use super::*;

    fn task(terminal: bool) -> Observed {
        Observed {
            task_id: "agent-task-1".into(),
            state: if terminal { "completed" } else { "working" }.into(),
            terminal,
        }
    }

    #[test]
    fn an_open_task_is_recovered_whatever_ended_the_reply() {
        // The gate no longer asks how the reply ended: a timeout well before the deadline (a
        // killed pod noticed by TCP keepalive) is recovered like a broken connection.
        assert_eq!(
            recoverable_task(false, false, Some(&task(false))),
            Ok("agent-task-1".to_string())
        );
    }

    #[test]
    fn each_gate_says_why_it_skipped() {
        let open = task(false);
        assert_eq!(
            recoverable_task(true, false, Some(&open)),
            Err(RecoverySkip::AlreadyRecovered)
        );
        assert_eq!(
            recoverable_task(false, true, Some(&open)),
            Err(RecoverySkip::DeadlinePassed)
        );
        assert_eq!(
            recoverable_task(false, false, None),
            Err(RecoverySkip::NoTask)
        );
        assert_eq!(
            recoverable_task(false, false, Some(&task(true))),
            Err(RecoverySkip::TaskFinished)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_budget_is_spent_only_at_the_turns_deadline() {
        let deadline = Instant::now() + Duration::from_secs(600);
        // 31 seconds into a 600-second turn, as on prod when the pod was killed.
        tokio::time::advance(Duration::from_secs(31)).await;
        assert!(!budget_spent(deadline));
        tokio::time::advance(Duration::from_secs(569)).await;
        assert!(budget_spent(deadline));
    }
}
