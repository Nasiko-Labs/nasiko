//! Recovering a durable agent's reply after its pod died mid-stream.
//!
//! A durable agent keeps its task in the shared task store, so a replacement pod can finish the
//! turn. When the direct-chat SSE relay loses the agent connection it polls the agent's standard
//! A2A `GetTask` until the task settles (the poller is shared with MAF steps:
//! [`nasiko_hitl::task_recovery`]), then replays the result as SSE frames.
//!
//! Each poll resolves the agent's address afresh ([`current_hop`]): a replacement pod need not
//! listen where the cut one did (a Kubernetes pod IP changes with the pod).

use bytes::Bytes;
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) use nasiko_hitl::task_recovery::{
    AgentHop, Unreachable, await_task, budget_spent, can_resume,
};
use tokio::time::Instant;

use crate::agent_resolver::{Caller, ResolveError, resolve_target};
use crate::agent_wake::AgentWake;
use crate::agents::open_tasks::Observed;
use crate::state::AppState;

/// Shown while a relay waits for a restarted durable agent to finish its turn; the routed path
/// shows the same words.
pub(crate) const RECOVERY_NOTICE: &str = nasiko_react_agent::RECOVERY_NOTICE;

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
    /// The conversation and when this relay's request was sent, to find the agent's task in the
    /// platform's task store when the reply was cut before it named one ([`Self::with_context`]).
    context: Option<(String, chrono::DateTime<chrono::Utc>)>,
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
            context: None,
        }
    }

    /// Lets a reply cut before it named its task still be recovered: the agent's open task on
    /// `context_id`, written to the platform's task store since `sent_at`, is taken as the task.
    /// A pod killed in the first moments of a turn can die before its first event reaches us,
    /// though it saved the task on receipt.
    pub(crate) fn with_context(
        mut self,
        context_id: &str,
        sent_at: chrono::DateTime<chrono::Utc>,
    ) -> Self {
        self.context = Some((context_id.to_owned(), sent_at));
        self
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
            Err(RecoverySkip::NoTask) if cut.is_some() => self.stored_open_task().await,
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

    /// The task a reply broken before it named one was about ([`Self::with_context`]): the
    /// agent's newest unfinished task on this conversation in the platform's task store, written
    /// since the request was sent, for an agent that can resume.
    async fn stored_open_task(&self) -> Result<String, RecoverySkip> {
        let Some((context_id, sent_at)) = &self.context else {
            return Err(RecoverySkip::NoTask);
        };
        if !can_resume(&self.state.db, self.agent_id).await {
            return Err(RecoverySkip::NotResumable);
        }
        match stored_open_task(&self.state.db, self.agent_id, context_id, Some(*sent_at)).await {
            Ok(Some(task_id)) => {
                tracing::info!(agent_id = %self.agent_id, agent_task_id = %task_id, "the cut reply named no task; recovering the agent's stored open task on this conversation");
                Ok(task_id)
            }
            Ok(None) => Err(RecoverySkip::NoTask),
            Err(error) => {
                tracing::warn!(agent_id = %self.agent_id, %error, "could not look up the agent's stored open task");
                Err(RecoverySkip::NoTask)
            }
        }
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

/// The agent's newest unfinished task on `context_id` in the platform's task store, written since
/// `since` when given. Stored states are the agent's own spelling: A2A 0.3 (`working`) or 1.0 enum
/// names. Five seconds before `since` still count, for clock skew between the server and the
/// database.
pub(crate) async fn stored_open_task(
    db: &sqlx::PgPool,
    agent_id: Uuid,
    context_id: &str,
    since: Option<chrono::DateTime<chrono::Utc>>,
) -> sqlx::Result<Option<String>> {
    sqlx::query_scalar::<_, String>(
        "SELECT task_id FROM agent_tasks \
         WHERE agent_id = $1 AND context_id = $2 AND deleted_at IS NULL \
           AND ($3::timestamptz IS NULL OR updated_at >= $3 - interval '5 seconds') \
           AND state IN ('submitted', 'working', 'TASK_STATE_SUBMITTED', 'TASK_STATE_WORKING') \
         ORDER BY updated_at DESC LIMIT 1",
    )
    .bind(agent_id)
    .bind(context_id)
    .bind(since)
    .fetch_optional(db)
    .await
}

/// The `agents.status` values that clear on their own, so a poll that meets one keeps waiting: an
/// update or redeploy (`deploying`). An ordinary pod restart leaves the row `running` and surfaces
/// as a runtime-level wait (`WorkloadDown`) instead. Every other status the resolver refuses
/// (`stopped`, `failed`, `crashed` from the crash guardian, `registered`, ...) is set by an operator
/// or a reconciler and does not clear on its own.
const TRANSITIONAL_STATUSES: [&str; 1] = ["deploying"];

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
    use nasiko_hitl::task_recovery::poll_task;
    use nasiko_types::a2a::{StreamDisposition, classify_stream_disposition};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;
    use tokio::time::Instant;

    const TEST_POLL: Duration = Duration::from_millis(10);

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

        let got = poll_task(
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
        let got = poll_task(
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
}

#[cfg(test)]
mod gate_tests {
    use super::*;
    use std::time::Duration;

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
