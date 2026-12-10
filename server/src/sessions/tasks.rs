//! A2A `tasks/get`, `tasks/cancel` and `tasks/resubscribe` for harness sessions.
//!
//! A harness agent has no HTTP server of its own to answer these, so the platform does, from the
//! session row and the in-process live registry ([`super::live`]). Both front doors (the agent
//! proxy by UUID and the dispatch route by name or UUID) call [`handle`].
//!
//! A task is a turn: its id is the turn id, its context is the session. Only the live turn and the
//! session's most recent finished turn are known; any other id is `TaskNotFound`, as is a task of
//! someone else's session (the two are indistinguishable on purpose). Errors ride a 200, like
//! every other JSON-RPC error this server returns for an agent.
//!
//! A turn's background phase (`sessions::background`) is a task too, its id the turn's
//! `background_task_id`: `working` while its `bg:` lease lives, and while the session is still
//! named for it with no end recorded (its replica stopped or died, and the reaper takes it up
//! again or records its end within one interval: `background::recovery`); `completed` once it
//! ended (its launching reply's `background_ended`, carried as the Task's
//! `metadata.background_ended`), or `failed` when nothing names it and no end was recorded.
//! `tasks/resubscribe` follows it as it follows a turn (one waiting to be taken up again, through
//! its replay stream, which the phase writes to again once it is); `tasks/cancel` stops its
//! subagents (it ends `stopped`) and answers at once, `working`, while the agent winds them down.

use std::time::Duration;

use axum::Json;
use axum::response::{IntoResponse, Response};
use futures::StreamExt;
use nasiko_types::a2a::{
    Message, Task, TaskState, TaskStatus, agent_message, data_part, text_part,
};
use serde_json::{Value, json};
use uuid::Uuid;

use super::background::{self, EndRequest, recovery};
use super::live::LiveTurn;
use crate::state::AppState;

pub(crate) const TASK_NOT_FOUND: i32 = -32001;
const TASK_NOT_CANCELABLE: i32 = -32002;
const INVALID_PARAMS: i32 = -32602;
const INTERNAL_ERROR: i32 = -32603;
/// How often a task running on another replica is polled for changes when no frames arrive
/// through Redis.
const POLL_EVERY: Duration = Duration::from_secs(1);
/// How often the row is checked while frames do flow through Redis: only a liveness check, for a
/// publisher that died or a terminal frame that never arrived.
const LIVENESS_POLL_EVERY: Duration = Duration::from_secs(5);

/// How long `tasks/cancel` waits for the turn to wind down before answering anyway.
const CANCEL_WAIT: Duration = Duration::from_secs(12);
const CANCEL_POLL: Duration = Duration::from_millis(250);

/// The task methods a harness agent answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskMethod {
    Get,
    Cancel,
    Resubscribe,
}

/// The task method a JSON-RPC method name is, under either spelling (`GetTask` or `tasks/get`).
pub fn task_method(method: &str) -> Option<TaskMethod> {
    match method {
        "GetTask" | "tasks/get" => Some(TaskMethod::Get),
        "CancelTask" | "tasks/cancel" => Some(TaskMethod::Cancel),
        "SubscribeToTask" | "tasks/resubscribe" => Some(TaskMethod::Resubscribe),
        _ => None,
    }
}

/// What the row says about a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub task_id: String,
    pub session_id: String,
    pub live: bool,
    pub state: TaskState,
    /// The replica holding the turn's lease, when it is live.
    pub owner: Option<String>,
    /// The pending approval pointer, when the turn waits on a human.
    pub pending: Option<Value>,
    pub kind: TaskKind,
}

/// What a task is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskKind {
    /// A harness turn.
    Turn,
    /// A turn's background phase; `ended` is what its launching reply recorded of its end
    /// (`background_ended`), once it has.
    Background { ended: Option<Value> },
}

/// The state of a turn from its session row. A turn is live only while its lease is: a row whose
/// lease lapsed (a crashed replica) reports `failed`, not `working`. While live it is `canceled`
/// once a cancel was requested, `input-required` while it waits on a human, `working` otherwise.
/// Once over it is the recorded outcome.
pub fn state_of(
    live: bool,
    cancel_requested: bool,
    pending: bool,
    outcome: Option<&str>,
) -> TaskState {
    if live {
        return if cancel_requested {
            TaskState::Canceled
        } else if pending {
            TaskState::InputRequired
        } else {
            TaskState::Working
        };
    }
    match outcome {
        Some("completed") => TaskState::Completed,
        Some("canceled") => TaskState::Canceled,
        _ => TaskState::Failed,
    }
}

#[derive(sqlx::FromRow)]
struct TaskRow {
    session_id: String,
    active_turn_id: Option<String>,
    last_turn_id: Option<String>,
    last_turn_state: Option<String>,
    pending_permission: Option<Value>,
    lease_live: bool,
    cancel_requested: bool,
    turn_owner: Option<String>,
}

const TASK_COLUMNS: &str = "session_id, active_turn_id, last_turn_id, last_turn_state, \
    pending_permission, COALESCE(lease_expires_at > now(), false) AS lease_live, \
    cancel_requested_at IS NOT NULL AS cancel_requested, turn_owner";

impl TaskRow {
    fn into_view(self, task_id: &str) -> TaskView {
        // A turn whose outcome is recorded is over, though its lease may live on a moment more
        // (its background phase renaming it, or its release).
        let recorded = self.last_turn_id.as_deref() == Some(task_id);
        let live = self.active_turn_id.as_deref() == Some(task_id) && self.lease_live && !recorded;
        // The outcome is the recorded one only for the turn it was recorded for.
        let outcome = (self.last_turn_id.as_deref() == Some(task_id))
            .then_some(self.last_turn_state.as_deref())
            .flatten();
        TaskView {
            task_id: task_id.to_owned(),
            session_id: self.session_id,
            live,
            state: state_of(
                live,
                self.cancel_requested,
                self.pending_permission.is_some(),
                outcome,
            ),
            owner: live.then_some(self.turn_owner).flatten(),
            pending: if live { self.pending_permission } else { None },
            kind: TaskKind::Turn,
        }
    }

    /// Whether the row's lease names the background phase `task_id`.
    fn names_phase(&self, task_id: &str) -> bool {
        self.active_turn_id
            .as_deref()
            .and_then(background::task_of_turn_id)
            == Some(task_id)
    }

    /// The background phase `task_id` whose lease the row holds live: working.
    fn into_live_phase(self, task_id: &str) -> TaskView {
        TaskView {
            task_id: task_id.to_owned(),
            session_id: self.session_id,
            live: true,
            state: TaskState::Working,
            owner: self.turn_owner,
            pending: None,
            kind: TaskKind::Background { ended: None },
        }
    }
}

/// The background phase `task_id` of `session_id` given up without an end by a replica that stopped
/// or died, while it waits to be taken up again: still working, held by nobody.
fn waiting_phase(task_id: &str, session_id: String) -> TaskView {
    TaskView {
        task_id: task_id.to_owned(),
        session_id,
        live: true,
        state: TaskState::Working,
        owner: None,
        pending: None,
        kind: TaskKind::Background { ended: None },
    }
}

/// Whether `view` is a background phase waiting to be taken up again ([`waiting_phase`]).
fn is_waiting_phase(view: &TaskView) -> bool {
    view.kind != TaskKind::Turn && view.live && view.owner.is_none()
}

/// The background phase `task_id` of `session_id` that no longer holds the session: `completed`
/// with what its launching reply recorded of its end, `failed` when it recorded none and nothing
/// names it any more.
fn ended_phase(task_id: &str, session_id: String, ended: Option<Value>) -> TaskView {
    // What its clients read of the record: why, and when; nothing the platform keeps for itself.
    let ended = ended.map(|ended| json!({ "reason": ended["reason"], "at": ended["at"] }));
    TaskView {
        task_id: task_id.to_owned(),
        session_id,
        live: false,
        state: if ended.is_some() {
            TaskState::Completed
        } else {
            TaskState::Failed
        },
        owner: None,
        pending: None,
        kind: TaskKind::Background { ended },
    }
}

/// What a launching reply records of its phase's end.
type EndedRecord = Option<sqlx::types::Json<Value>>;

/// The task the row names: a live turn or one it recorded, or its live background phase. `None`
/// for a phase whose lease lapsed, whose end is read from its launching reply ([`ended_phase`]).
fn named(row: TaskRow, task_id: &str) -> Option<TaskView> {
    match (row.names_phase(task_id), row.lease_live) {
        (true, true) => Some(row.into_live_phase(task_id)),
        (true, false) => None,
        (false, _) => Some(row.into_view(task_id)),
    }
}

/// The caller's task, by id: live (`active_turn_id` with a live lease) or the last finished one,
/// or a background phase, live (its `bg:` lease) or ended (its launching reply). `None` for an
/// unknown id or another user's session.
pub async fn find_task(
    state: &AppState,
    agent_id: Uuid,
    user_id: Uuid,
    task_id: &str,
) -> sqlx::Result<Option<TaskView>> {
    let row: Option<TaskRow> = sqlx::query_as(&format!(
        "SELECT {TASK_COLUMNS} FROM chat_sessions \
         WHERE agent_id = $1 AND user_id = $2 AND deleted_at IS NULL \
           AND (active_turn_id = $3 OR last_turn_id = $3 OR active_turn_id = 'bg:' || $3) \
         LIMIT 1"
    ))
    .bind(agent_id)
    .bind(user_id)
    .bind(task_id)
    .fetch_optional(&state.db)
    .await?;
    if let Some(row) = row {
        let session_id = row.session_id.clone();
        match named(row, task_id) {
            Some(view) => return Ok(Some(view)),
            // Still named for the phase, its lease gone: given up by a replica that stopped or died.
            None if recovery::awaits_take_up(&state.db, &session_id, task_id).await? => {
                return Ok(Some(waiting_phase(task_id, session_id)));
            }
            None => {}
        }
    }
    // Not a turn the sessions name: a background phase over, if a reply of the caller's launched it.
    let launched: Option<(String, EndedRecord)> = sqlx::query_as(
        "SELECT m.session_id, m.metadata #> '{coding_agent,background_ended}' \
         FROM chat_messages m JOIN chat_sessions s ON s.session_id = m.session_id \
         WHERE s.agent_id = $1 AND s.user_id = $2 AND s.deleted_at IS NULL \
           AND m.role = 'assistant' AND m.metadata #>> '{coding_agent,background_task_id}' = $3 \
         ORDER BY m.timestamp DESC LIMIT 1",
    )
    .bind(agent_id)
    .bind(user_id)
    .bind(task_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(launched.map(|(session_id, ended)| ended_phase(task_id, session_id, ended.map(|e| e.0))))
}

/// A task by id and session, for following one already found.
async fn reload(state: &AppState, view: &TaskView) -> sqlx::Result<Option<TaskView>> {
    let row: Option<TaskRow> = sqlx::query_as(&format!(
        "SELECT {TASK_COLUMNS} FROM chat_sessions WHERE session_id = $1 AND deleted_at IS NULL"
    ))
    .bind(&view.session_id)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    if view.kind == TaskKind::Turn {
        return Ok(Some(row.into_view(&view.task_id)));
    }
    if row.names_phase(&view.task_id) && row.lease_live {
        return Ok(Some(row.into_live_phase(&view.task_id)));
    }
    if row.names_phase(&view.task_id)
        && recovery::awaits_take_up(&state.db, &view.session_id, &view.task_id).await?
    {
        return Ok(Some(waiting_phase(&view.task_id, view.session_id.clone())));
    }
    let ended: Option<EndedRecord> = sqlx::query_scalar(
        "SELECT metadata #> '{coding_agent,background_ended}' FROM chat_messages \
         WHERE session_id = $1 AND role = 'assistant' \
           AND metadata #>> '{coding_agent,background_task_id}' = $2 \
         ORDER BY timestamp DESC LIMIT 1",
    )
    .bind(&view.session_id)
    .bind(&view.task_id)
    .fetch_optional(&state.db)
    .await?;
    Ok(Some(ended_phase(
        &view.task_id,
        view.session_id.clone(),
        ended.flatten().map(|e| e.0),
    )))
}

/// The message a Task carries in its status: the reply of a completed turn (the last assistant
/// message of the session), or the approval a waiting turn is blocked on.
async fn status_message(
    state: &AppState,
    view: &TaskView,
    task_state: &TaskState,
) -> Option<Message> {
    // A background phase answers nothing: its cycles are messages of their own.
    if view.kind != TaskKind::Turn {
        return None;
    }
    let part = match task_state {
        TaskState::Completed => {
            // Not what the agent said on its own after the turn (a background phase's cycle): that
            // is no turn's reply.
            let reply: Option<String> = sqlx::query_scalar(
                "SELECT content FROM chat_messages WHERE session_id = $1 AND role = 'assistant' \
                   AND (metadata IS NULL OR metadata #> '{coding_agent,background}' IS NULL) \
                 ORDER BY timestamp DESC LIMIT 1",
            )
            .bind(&view.session_id)
            .fetch_optional(&state.db)
            .await
            .ok()
            .flatten();
            text_part(reply.filter(|r| !r.trim().is_empty())?)
        }
        TaskState::InputRequired => {
            let pointer = view.pending.as_ref()?;
            data_part(json!({
                "type": "hitl",
                "id": pointer.get("hitl_id"),
                "tool_call_id": pointer.get("tool_call_id"),
            }))
        }
        _ => return None,
    };
    Some(agent_message(&view.session_id, &view.task_id, part))
}

async fn task_json(state: &AppState, view: &TaskView, task_state: TaskState) -> Value {
    let message = status_message(state, view, &task_state).await;
    let task = Task {
        id: view.task_id.clone(),
        context_id: view.session_id.clone(),
        status: TaskStatus {
            state: task_state,
            message,
            timestamp: Some(chrono::Utc::now()),
        },
        artifacts: None,
        history: None,
        metadata: ended_metadata(view),
    };
    serde_json::to_value(task).unwrap_or(Value::Null)
}

/// What an ended background phase's Task carries in `metadata`: why it ended
/// (`background_ended`, as its stream's terminal frame says it).
fn ended_metadata(view: &TaskView) -> Option<std::collections::HashMap<String, Value>> {
    let TaskKind::Background { ended: Some(ended) } = &view.kind else {
        return None;
    };
    Some(std::collections::HashMap::from_iter([(
        "background_ended".to_owned(),
        ended.clone(),
    )]))
}

fn rpc_result(id: &Value, result: Value) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Response {
    Json(json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}}))
        .into_response()
}

fn internal_error(id: &Value) -> Response {
    rpc_error(id, INTERNAL_ERROR, "internal error")
}

/// The task id a request names: `params.id`, or `params.name` as `tasks/{id}`.
pub fn requested_task_id(rpc: &Value) -> Option<String> {
    let params = rpc.get("params")?;
    let id = params.get("id").and_then(Value::as_str).or_else(|| {
        params
            .get("name")
            .and_then(Value::as_str)
            .map(|n| n.strip_prefix("tasks/").unwrap_or(n))
    })?;
    (!id.is_empty()).then(|| id.to_owned())
}

/// Answer one task request for the caller. `rpc` is the whole JSON-RPC request.
pub async fn handle(
    state: &AppState,
    agent_id: Uuid,
    user_id: Uuid,
    method: TaskMethod,
    rpc: &Value,
) -> Response {
    let id = rpc.get("id").cloned().unwrap_or(Value::Null);
    let Some(task_id) = requested_task_id(rpc) else {
        return rpc_error(&id, INVALID_PARAMS, "params.id is required");
    };
    let view = match find_task(state, agent_id, user_id, &task_id).await {
        Ok(Some(view)) => view,
        Ok(None) => return rpc_error(&id, TASK_NOT_FOUND, &format!("Task not found: {task_id}")),
        Err(e) => {
            tracing::error!(error = %e, %task_id, "task lookup failed");
            return internal_error(&id);
        }
    };
    match (method, &view.kind) {
        (TaskMethod::Get, _) => rpc_result(&id, task_json(state, &view, view.state.clone()).await),
        (TaskMethod::Cancel, TaskKind::Turn) => cancel(state, &id, view).await,
        (TaskMethod::Cancel, TaskKind::Background { .. }) => stop_phase(state, &id, view).await,
        (TaskMethod::Resubscribe, _) => resubscribe(state, &id, view).await,
    }
}

fn not_cancelable(id: &Value, task_id: &str) -> Response {
    rpc_error(
        id,
        TASK_NOT_CANCELABLE,
        &format!("Task cannot be canceled: {task_id}"),
    )
}

/// `tasks/cancel`: stop the live turn. In this process the turn is told directly; the row flag is
/// set as well, which is how a turn on another replica finds out at its next heartbeat. The reply
/// waits (bounded) for the turn to end so the Task it returns says `canceled`.
async fn cancel(state: &AppState, id: &Value, view: TaskView) -> Response {
    // A cancel already requested, or a turn already over, leaves nothing to cancel.
    if !view.live || view.state == TaskState::Canceled {
        return not_cancelable(id, &view.task_id);
    }
    let flagged = sqlx::query(
        "UPDATE chat_sessions SET cancel_requested_at = now() \
         WHERE session_id = $1 AND active_turn_id = $2 AND lease_expires_at > now()",
    )
    .bind(&view.session_id)
    .bind(&view.task_id)
    .execute(&state.db)
    .await;
    match flagged {
        Ok(done) if done.rows_affected() == 1 => {}
        // The turn ended between the lookup and now.
        Ok(_) => return not_cancelable(id, &view.task_id),
        Err(e) => {
            tracing::error!(error = %e, task_id = %view.task_id, "could not flag the cancel");
            return internal_error(id);
        }
    }
    let local = LiveTurn::get(&view.task_id);
    if let Some(live) = &local {
        live.cancel.cancel();
    }
    wait_for_end(state, &view, local).await;
    // Both "ended as canceled" and "still winding down" are canceled to the caller, who asked for
    // it; a turn that finished first reports what it really was.
    let reported = match reload(state, &view).await {
        Ok(Some(now)) if !now.live && now.state != TaskState::Canceled => now.state,
        _ => TaskState::Canceled,
    };
    rpc_result(id, task_json(state, &view, reported).await)
}

/// `tasks/cancel` on a background phase: stop every subagent still at work, after which the phase
/// ends `stopped`. Asked through the row flag (the phase's heartbeat takes it, wherever it runs) and
/// of the phase directly, in this process or through Redis, so it acts at once. Answered at once,
/// `working`: the agent winds the subagents down, and the phase's stream says when it is over.
async fn stop_phase(state: &AppState, id: &Value, view: TaskView) -> Response {
    if !view.live {
        return not_cancelable(id, &view.task_id);
    }
    // Nothing follows its subagents until it is taken up again, within one reaper interval: asked
    // then, the stop reaches them.
    if is_waiting_phase(&view) {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": INTERNAL_ERROR,
                "message": "the background phase is being taken up again; ask again in a moment",
                "data": {"retryable": true, "reason": "phase-taken-up-again"},
            },
        }))
        .into_response();
    }
    let flagged = sqlx::query(
        "UPDATE chat_sessions SET cancel_requested_at = now() \
         WHERE session_id = $1 AND active_turn_id = $2 AND lease_expires_at > now()",
    )
    .bind(&view.session_id)
    .bind(background::lease_turn_id(&view.task_id))
    .execute(&state.db)
    .await;
    match flagged {
        Ok(done) if done.rows_affected() == 1 => {}
        // The phase ended between the lookup and now.
        Ok(_) => return not_cancelable(id, &view.task_id),
        Err(e) => {
            tracing::error!(error = %e, task_id = %view.task_id, "could not flag the phase's stop");
            return internal_error(id);
        }
    }
    background::ask_to_end(&state.redis, &view.session_id, EndRequest::Stop).await;
    rpc_result(id, task_json(state, &view, TaskState::Working).await)
}

/// Wait for the turn to end: on its in-process watch when this process runs it, else by polling
/// the row (another replica runs it).
async fn wait_for_end(state: &AppState, view: &TaskView, local: Option<LiveTurn>) {
    if let Some(live) = local {
        let mut finished = live.finished();
        let _ = tokio::time::timeout(CANCEL_WAIT, async {
            while !*finished.borrow() {
                if finished.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
        return;
    }
    let deadline = tokio::time::Instant::now() + CANCEL_WAIT;
    while tokio::time::Instant::now() < deadline {
        match reload(state, view).await {
            Ok(Some(now)) if now.live => {}
            _ => return,
        }
        tokio::time::sleep(CANCEL_POLL).await;
    }
}

/// `tasks/resubscribe`: the live turn's frames from now on, as the same SSE `message/stream`
/// produces (a background phase's from the recent ones it keeps on). A task running on another
/// replica has no in-process stream to join, so the caller gets a Task snapshot and then the
/// task's frames relayed from Redis ([`super::live`]); without Redis the row is polled until the
/// task ends (state changes and the final reply, not every chunk).
async fn resubscribe(state: &AppState, id: &Value, view: TaskView) -> Response {
    if !view.live {
        return rpc_error(
            id,
            TASK_NOT_FOUND,
            &format!("Task not found: {}", view.task_id),
        );
    }
    if let Some(live) = LiveTurn::get(&view.task_id) {
        let mut stream = super::live::following_sse(live.follow());
        // A phase counts in the server's load for as long as it runs, followed or not.
        if view.kind != TaskKind::Turn {
            crate::telemetry::server_load::counted_elsewhere(&mut stream);
        }
        return stream;
    }
    if view.owner.as_deref() == Some(crate::coding::turn::replica_id()) {
        // This replica holds the lease but has no handle yet (the turn is starting or just
        // ended): nothing to join, but asking again will work.
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": INTERNAL_ERROR,
                "message": "the task is not streamable yet; retry",
                "data": {"retryable": true, "reason": "task-not-registered"},
            },
        }))
        .into_response();
    }
    follow_remote_sse(state.clone(), view).await
}

/// The next relayed frame, or never when there is no Redis stream to read.
async fn next_frame(frames: &mut Option<RemoteFrames>) -> Option<String> {
    match frames {
        Some(frames) => frames.next().await,
        None => std::future::pending().await,
    }
}

type RemoteFrames = std::pin::Pin<Box<dyn futures::Stream<Item = String> + Send>>;

/// SSE for a task another replica runs: a turn's relayed from its channel, a background phase's
/// read from its replay stream.
async fn follow_remote_sse(state: AppState, view: TaskView) -> Response {
    use axum::response::sse::{KeepAlive, Sse};
    match view.kind {
        TaskKind::Turn => Sse::new(follow_remote_turn(state, view).await)
            .keep_alive(KeepAlive::default())
            .into_response(),
        TaskKind::Background { .. } => Sse::new(follow_remote_phase(state, view))
            .keep_alive(KeepAlive::default())
            .into_response(),
    }
}

type SseEvent = Result<axum::response::sse::Event, std::convert::Infallible>;

/// A turn another replica runs: subscribe to its frames first, then send the Task snapshot, then
/// relay frames until the terminal one. The row is polled throughout, slowly while frames flow
/// (liveness only) and every second without them; when the row shows the turn over before a
/// terminal frame arrived, the final state is reported from the row and the stream ends. A relay
/// that drops is subscribed again at once; when that fails the stream ends, for the client to
/// resubscribe.
async fn follow_remote_turn(
    state: AppState,
    view: TaskView,
) -> impl futures::Stream<Item = SseEvent> {
    use axum::response::sse::Event;
    // Before the snapshot, so nothing published in between is missed; the snapshot covers the rest.
    let mut frames = super::live::subscribe_frames(state.redis.client(), &view.task_id).await;
    async_stream::stream! {
        let snapshot = task_json(&state, &view, view.state.clone()).await;
        yield Ok::<Event, std::convert::Infallible>(
            Event::default().data(json!({"task": snapshot}).to_string()),
        );
        let mut last = view.state.clone();
        loop {
            let wait = if frames.is_some() { LIVENESS_POLL_EVERY } else { POLL_EVERY };
            tokio::select! {
                frame = next_frame(&mut frames) => match frame {
                    Some(frame) => {
                        let terminal = super::live::is_terminal_frame(&frame);
                        yield Ok(Event::default().data(frame));
                        if terminal {
                            break;
                        }
                        continue;
                    }
                    None => {
                        frames = super::live::subscribe_frames(state.redis.client(), &view.task_id).await;
                        if frames.is_none() {
                            tracing::debug!(task_id = %view.task_id, "the relay dropped and could not be made again; ending the stream");
                            break;
                        }
                        continue;
                    }
                },
                _ = tokio::time::sleep(wait) => {}
            }
            let Ok(Some(now)) = reload(&state, &view).await else { break };
            // With frames flowing, a state change reaches the caller as a frame; the row speaks
            // only once the turn is over (its terminal frame was missed or never published).
            if now.state != last && (frames.is_none() || !now.live) {
                last = now.state.clone();
                yield Ok(Event::default().data(row_status(&state, &now).await));
            }
            if !now.live {
                break;
            }
        }
    }
}

/// How long a follower of a phase that the row shows over still reads its replay stream for the
/// terminal frame.
const LAST_FRAMES_WAIT: Duration = Duration::from_millis(200);

/// A background phase another replica runs: the Task snapshot, then its frames read from its
/// replay stream, from the oldest it keeps, each once, until the terminal one. The row is read
/// between reads; once it shows the phase over with no terminal frame read, the end is reported
/// from the row. While Redis cannot be reached the row alone is read, once a second, and the
/// stream is read again, from where it was, once Redis answers.
fn follow_remote_phase(state: AppState, view: TaskView) -> impl futures::Stream<Item = SseEvent> {
    use axum::response::sse::Event;
    let mut reader = super::live::ReplayReader::new(state.redis.client(), &view.task_id);
    async_stream::stream! {
        let snapshot = task_json(&state, &view, view.state.clone()).await;
        yield Ok::<Event, std::convert::Infallible>(
            Event::default().data(json!({"task": snapshot}).to_string()),
        );
        'follow: loop {
            match reader.read(LIVENESS_POLL_EVERY).await {
                Ok(frames) => {
                    for frame in frames {
                        let terminal = super::live::is_terminal_frame(&frame);
                        yield Ok(Event::default().data(frame));
                        if terminal {
                            break 'follow;
                        }
                    }
                }
                Err(why) => {
                    tracing::debug!(task_id = %view.task_id, %why, "a phase's replay stream cannot be read; polling the row");
                    tokio::time::sleep(POLL_EVERY).await;
                }
            }
            let Ok(Some(now)) = reload(&state, &view).await else { break };
            if now.live {
                continue;
            }
            // Over: its last frames may still be on their way.
            for frame in reader.read(LAST_FRAMES_WAIT).await.unwrap_or_default() {
                let terminal = super::live::is_terminal_frame(&frame);
                yield Ok(Event::default().data(frame));
                if terminal {
                    break 'follow;
                }
            }
            yield Ok(Event::default().data(row_status(&state, &now).await));
            break;
        }
    }
}

/// A status update saying what the row says of a task followed from another replica, when its own
/// frames did not.
async fn row_status(state: &AppState, now: &TaskView) -> String {
    let message = status_message(state, now, &now.state).await;
    json!({"statusUpdate": {
        "taskId": now.task_id,
        "contextId": now.session_id,
        "status": {"state": serde_json::to_value(&now.state).unwrap_or(Value::Null), "message": message},
        "metadata": ended_metadata(now),
    }})
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_method_spellings_name_the_same_task_methods() {
        assert_eq!(task_method("tasks/get"), Some(TaskMethod::Get));
        assert_eq!(task_method("GetTask"), Some(TaskMethod::Get));
        assert_eq!(task_method("tasks/cancel"), Some(TaskMethod::Cancel));
        assert_eq!(task_method("CancelTask"), Some(TaskMethod::Cancel));
        assert_eq!(
            task_method("tasks/resubscribe"),
            Some(TaskMethod::Resubscribe)
        );
        assert_eq!(
            task_method("SubscribeToTask"),
            Some(TaskMethod::Resubscribe)
        );
        assert_eq!(task_method("message/send"), None);
    }

    #[test]
    fn a_live_turn_is_working_waiting_or_canceling_and_a_finished_one_reports_its_outcome() {
        assert_eq!(state_of(true, false, false, None), TaskState::Working);
        assert_eq!(state_of(true, false, true, None), TaskState::InputRequired);
        assert_eq!(state_of(true, true, true, None), TaskState::Canceled);
        assert_eq!(
            state_of(false, false, false, Some("completed")),
            TaskState::Completed
        );
        assert_eq!(
            state_of(false, false, false, Some("canceled")),
            TaskState::Canceled
        );
        assert_eq!(
            state_of(false, false, false, Some("failed")),
            TaskState::Failed
        );
        // A turn whose lease lapsed has no recorded outcome: it failed, it is not working.
        assert_eq!(state_of(false, false, false, None), TaskState::Failed);
    }

    #[test]
    fn a_turn_whose_outcome_is_recorded_is_over_while_its_lease_lives_on() {
        let row = |last_turn_id: Option<&str>| TaskRow {
            session_id: "s".into(),
            active_turn_id: Some("t1".into()),
            last_turn_id: last_turn_id.map(Into::into),
            last_turn_state: Some("completed".into()),
            pending_permission: None,
            lease_live: true,
            cancel_requested: false,
            turn_owner: Some("replica".into()),
        };
        let running = row(Some("t0")).into_view("t1");
        assert!(running.live);
        assert_eq!(running.state, TaskState::Working);
        let handing_over = row(Some("t1")).into_view("t1");
        assert!(!handing_over.live, "nothing left to cancel");
        assert_eq!(handing_over.state, TaskState::Completed);
    }

    #[test]
    fn a_phase_is_working_while_its_lease_lives_and_completed_once_its_end_is_recorded() {
        let row = |lease_live: bool| TaskRow {
            session_id: "s".into(),
            active_turn_id: Some("bg:p1".into()),
            last_turn_id: Some("t1".into()),
            last_turn_state: Some("completed".into()),
            pending_permission: Some(json!({"hitl_id": "h"})),
            lease_live,
            cancel_requested: true,
            turn_owner: Some("replica".into()),
        };
        let live = named(row(true), "p1").expect("a live phase is a task the row names");
        assert!(live.live);
        assert_eq!(live.state, TaskState::Working, "working, whatever waits");
        assert_eq!(live.kind, TaskKind::Background { ended: None });
        assert!(named(row(false), "p1").is_none(), "read from its reply");
        let turn = named(row(true), "t1").expect("the turn that launched it");
        assert_eq!(turn.kind, TaskKind::Turn);
        assert_eq!(turn.state, TaskState::Completed);

        let done = ended_phase("p1", "s".into(), Some(json!({"reason": "stopped"})));
        assert_eq!(done.state, TaskState::Completed);
        assert_eq!(
            ended_metadata(&done).unwrap()["background_ended"]["reason"],
            "stopped"
        );
        let lapsed = ended_phase("p1", "s".into(), None);
        assert_eq!(lapsed.state, TaskState::Failed);
        assert!(ended_metadata(&lapsed).is_none());
    }

    #[test]
    fn the_task_id_comes_from_id_or_a_tasks_name() {
        let id = |v: Value| requested_task_id(&v);
        assert_eq!(id(json!({"params": {"id": "t1"}})).as_deref(), Some("t1"));
        assert_eq!(
            id(json!({"params": {"name": "tasks/t2"}})).as_deref(),
            Some("t2")
        );
        assert_eq!(id(json!({"params": {"id": ""}})), None);
        assert_eq!(id(json!({})), None);
    }
}
