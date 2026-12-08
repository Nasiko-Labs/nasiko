//! Recovering a durable agent's reply after its pod died mid-stream.
//!
//! A durable agent keeps its task in the shared task store, so a replacement pod can finish the
//! turn. When the direct-chat SSE relay loses the agent connection it polls the agent's standard
//! A2A `GetTask` until the task settles, then replays the result as SSE frames.

use std::time::Duration;

use bytes::Bytes;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

/// How long to wait between `GetTask` polls.
pub(crate) const RECOVERY_POLL_INTERVAL: Duration = Duration::from_secs(3);
/// Budget for a single `GetTask` request, so a hung replacement pod cannot stall recovery.
pub(crate) const RECOVERY_REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// Task states in which the agent is still running, so polling continues.
const IN_PROGRESS_STATES: [&str; 2] = ["submitted", "working"];

/// Whether the agent keeps its tasks durably. Any error or a missing row counts as not durable.
pub(crate) async fn is_durable(db: &PgPool, agent_id: Uuid) -> bool {
    sqlx::query_scalar::<_, Option<bool>>("SELECT state_mode = 'durable' FROM agents WHERE id = $1")
        .bind(agent_id)
        .fetch_optional(db)
        .await
        .ok()
        .flatten()
        .flatten()
        .unwrap_or(false)
}

/// Everything the original agent request carried, owned so it can move into the relay stream.
pub(crate) struct AgentHop {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub traceparent: String,
}

/// Polls `GetTask` until the task leaves `submitted`/`working`. Returns the task for any other
/// state (terminal, `input-required`, `auth-required`), or `None` on a JSON-RPC error or at the
/// deadline. The wait never passes `deadline`: requests and sleeps are cut off at it.
pub(crate) async fn await_task(
    client: &reqwest::Client,
    hop: &AgentHop,
    agent_task_id: &str,
    deadline: Instant,
) -> Option<Value> {
    await_task_every(client, hop, agent_task_id, deadline, RECOVERY_POLL_INTERVAL).await
}

async fn await_task_every(
    client: &reqwest::Client,
    hop: &AgentHop,
    agent_task_id: &str,
    deadline: Instant,
    poll: Duration,
) -> Option<Value> {
    // Every await is bounded by `deadline`, so a hung request or a long sleep cannot overrun it.
    while Instant::now() < deadline {
        let reply = tokio::time::timeout_at(deadline, get_task(client, hop, agent_task_id))
            .await
            .ok()?;
        match reply {
            Some(Reply::Error) => return None,
            Some(Reply::Task(task)) if !is_in_progress(&task) => return Some(task),
            Some(Reply::Task(_)) | None => {
                tokio::time::sleep_until(deadline.min(Instant::now() + poll)).await;
            }
        }
    }
    None
}

enum Reply {
    Error,
    Task(Value),
}

/// One `GetTask` call. `None` means a transport failure or non-2xx, which the caller retries.
async fn get_task(client: &reqwest::Client, hop: &AgentHop, agent_task_id: &str) -> Option<Reply> {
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
    let response = req.send().await.ok()?.error_for_status().ok()?;
    let rpc: Value = response.json().await.ok()?;
    if rpc.get("error").is_some() {
        return Some(Reply::Error);
    }
    let result = rpc.get("result")?;
    Some(Reply::Task(result.get("task").unwrap_or(result).clone()))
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
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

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
            &hop,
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
            &hop,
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
            &hop,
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
            &hop,
            "agent-task-1",
            started + Duration::from_millis(300),
            TEST_POLL,
        )
        .await;

        assert!(got.is_none());
        assert!(started.elapsed() < Duration::from_secs(1));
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
