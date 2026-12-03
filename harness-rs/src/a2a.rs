//! A2A JSON-RPC HTTP front-end (axum).

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nasiko_types::a2a::{
    self as a, JsonRpcError, JsonRpcRequest, JsonRpcResponse, PartContent, SendMessageRequest,
    StreamResponse, TaskState,
};
use tokio_util::sync::CancellationToken;

use crate::a2a_map::A2aMapper;
use crate::a2a_store::{A2aStore, Turn, prompt_with_history};
use crate::config::HarnessConfig;

#[derive(Clone)]
pub struct AppState {
    pub cfg: HarnessConfig,
    pub root: PathBuf,
    pub name: String,
    pub url: String,
}

struct Shared {
    app: AppState,
    store: Mutex<A2aStore>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/.well-known/agent-card.json", get(card))
        .route("/", post(rpc))
        .with_state(Arc::new(Shared {
            app: state,
            store: Mutex::default(),
        }))
}

async fn card(State(s): State<Arc<Shared>>) -> Json<serde_json::Value> {
    Json(a::synthetic_coding_card(&s.app.name, &s.app.url, false))
}

fn err(id: a::JsonRpcId, code: i32, msg: impl Into<String>) -> Response {
    Json(JsonRpcResponse::error(
        id,
        JsonRpcError {
            code,
            message: msg.into(),
            data: None,
        },
    ))
    .into_response()
}

fn ok_task(id: a::JsonRpcId, task: a::Task) -> Response {
    let v = serde_json::to_value(StreamResponse::Task(task)).unwrap_or_default();
    Json(JsonRpcResponse::success(id, v)).into_response()
}

/// Task id from `tasks/get`/`tasks/cancel` params: `{"id": ..}` (0.3) or `{"name": "tasks/{id}"}` (1.0).
pub fn task_id_param(params: Option<&serde_json::Value>) -> Option<String> {
    let p = params?;
    if let Some(id) = p.get("id").and_then(|v| v.as_str()) {
        return Some(id.to_string());
    }
    let name = p.get("name")?.as_str()?;
    Some(name.strip_prefix("tasks/").unwrap_or(name).to_string())
}

fn is_terminal(s: &TaskState) -> bool {
    matches!(
        s,
        TaskState::Completed | TaskState::Failed | TaskState::Canceled | TaskState::Rejected
    )
}

async fn rpc(
    State(s): State<Arc<Shared>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<JsonRpcRequest>,
) -> Response {
    let incoming = crate::runner::traceparent_from(&headers);
    // One span per A2A request, joined to the caller's trace; its own
    // traceparent goes downstream (gateway calls) so the harness shows as a hop.
    let span = tracing::info_span!("harness.a2a", method = %req.method);
    if let Some(tp) = &incoming {
        nasiko_observability::join_remote_trace(&span, tp);
    }
    let traceparent = nasiko_observability::traceparent_of(&span).or(incoming);
    let streaming = match req.method.as_str() {
        "SendMessage" | "message/send" => false,
        "SendStreamingMessage" | "message/stream" => true,
        "GetTask" | "tasks/get" => return get_task(&s, req),
        "CancelTask" | "tasks/cancel" => return cancel_task(&s, req),
        m => return err(req.id, -32601, format!("method not found: {m}")),
    };
    let params: SendMessageRequest = match req
        .params
        .clone()
        .map(normalize_roles)
        .map(serde_json::from_value)
    {
        Some(Ok(p)) => p,
        Some(Err(e)) => return err(req.id, -32602, format!("invalid params: {e}")),
        None => return err(req.id, -32602, "missing params"),
    };
    let text = params
        .message
        .parts
        .iter()
        .filter_map(|p| match &p.content {
            PartContent::Text(t) => Some(t.clone()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let context_id = params
        .message
        .context_id
        .clone()
        .unwrap_or_else(a::new_context_id);
    let history = s.store.lock().unwrap().history(&context_id);
    let prompt = prompt_with_history(&history, &text);
    let task_id = a::new_task_id().to_string();
    let isolated_root = if std::env::var("MCP_GATEWAY_URL")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        let dir = s.app.root.join(".tasks").join(&task_id);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            return err(req.id, -32603, format!("create task workspace: {e}"));
        }
        Some(dir)
    } else {
        None
    };
    let task_root = isolated_root.as_deref().unwrap_or(&s.app.root);
    let mut mapper = A2aMapper::new(task_id, context_id);
    let cancel = CancellationToken::new();
    {
        let mut t = mapper.final_task();
        t.status = a::working(&mapper.task_id, &mapper.context_id).status;
        s.store.lock().unwrap().put_task(t, cancel.clone());
    }
    let mut run = match crate::runner::run_prompt(&s.app.cfg, task_root, &prompt, traceparent).await
    {
        Ok(run) => run,
        Err(e) => {
            if let Some(dir) = &isolated_root {
                let _ = std::fs::remove_dir_all(dir);
            }
            mapper.map(&nasiko_react_agent::OrchestratorEvent::Error {
                message: e.to_string(),
            });
            s.store.lock().unwrap().update_task(mapper.final_task());
            return err(req.id, -32603, e.to_string());
        }
    };
    if !streaming {
        loop {
            let _frames = tokio::select! {
                _ = cancel.cancelled() => mapper.cancel(),
                ev = run.rx.recv() => match ev {
                    Some(ev) => mapper.map(&ev),
                    None => mapper.close(),
                },
            };
            if mapper.done {
                break;
            }
        }
        // Stop the run before removing its workspace, so no tool writes into a deleted dir.
        run.stop().await;
        if let Some(dir) = &isolated_root {
            let _ = std::fs::remove_dir_all(dir);
        }
        let task = finish(&s, &mapper, &text);
        return ok_task(req.id, task);
    }
    let id = req.id;
    let stream = async_stream::stream! {
        let first = StreamResponse::StatusUpdate(a::working(&mapper.task_id, &mapper.context_id));
        yield frame(&id, &first);
        while !mapper.done {
            let frames = tokio::select! {
                _ = cancel.cancelled() => mapper.cancel(),
                ev = run.rx.recv() => match ev {
                    Some(ev) => mapper.map(&ev),
                    None => mapper.close(),
                },
            };
            for f in frames {
                yield frame(&id, &f);
            }
        }
        run.stop().await;
        if let Some(dir) = &isolated_root {
            let _ = std::fs::remove_dir_all(dir);
        }
        finish(&s, &mapper, &text);
    };
    Sse::new(stream).into_response()
}

/// Record the final task and, if it completed, the conversation turn.
fn finish(s: &Shared, mapper: &A2aMapper, user: &str) -> a::Task {
    let task = mapper.final_task();
    let mut store = s.store.lock().unwrap();
    if task.status.state == TaskState::Completed {
        store.push_turn(
            &mapper.context_id,
            Turn {
                user: user.to_string(),
                agent: mapper.text.clone(),
            },
        );
    }
    store.update_task(task.clone());
    task
}

fn get_task(s: &Shared, req: JsonRpcRequest) -> Response {
    let Some(tid) = task_id_param(req.params.as_ref()) else {
        return err(req.id, -32602, "missing task id");
    };
    match s.store.lock().unwrap().task(&tid) {
        Some(e) => ok_task(req.id, e.task.clone()),
        None => err(req.id, -32001, format!("task not found: {tid}")),
    }
}

fn cancel_task(s: &Shared, req: JsonRpcRequest) -> Response {
    let Some(tid) = task_id_param(req.params.as_ref()) else {
        return err(req.id, -32602, "missing task id");
    };
    let mut store = s.store.lock().unwrap();
    let Some(e) = store.task_mut(&tid) else {
        return err(req.id, -32001, format!("task not found: {tid}"));
    };
    if is_terminal(&e.task.status.state) {
        return err(req.id, -32002, format!("task not cancelable: {tid}"));
    }
    e.cancel.cancel();
    e.task.status = a::canceled(&e.task.id, &e.task.context_id).status;
    ok_task(req.id, e.task.clone())
}

fn frame(id: &a::JsonRpcId, f: &StreamResponse) -> Result<Event, Infallible> {
    let v = serde_json::to_value(f).unwrap_or_default();
    let r = JsonRpcResponse::success(id.clone(), v);
    Ok(Event::default().data(serde_json::to_string(&r).unwrap_or_default()))
}

pub async fn serve(state: AppState, listen: &str) -> anyhow::Result<()> {
    let l = tokio::net::TcpListener::bind(listen).await?;
    tracing::info!("a2a listening on {}", l.local_addr()?);
    axum::serve(l, router(state)).await?;
    Ok(())
}

/// Accept both A2A role spellings: legacy `user`/`agent` and proto `ROLE_USER`/`ROLE_AGENT`.
fn normalize_roles(mut params: serde_json::Value) -> serde_json::Value {
    if let Some(role) = params.pointer_mut("/message/role")
        && let Some(r) = role.as_str()
    {
        let fixed = match r.to_ascii_lowercase().as_str() {
            "user" | "role_user" => Some("ROLE_USER"),
            "agent" | "role_agent" => Some("ROLE_AGENT"),
            _ => None,
        };
        if let Some(f) = fixed {
            *role = serde_json::Value::String(f.to_string());
        }
    }
    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roles_accept_both_spellings() {
        for (inp, out) in [
            ("user", "ROLE_USER"),
            ("ROLE_USER", "ROLE_USER"),
            ("agent", "ROLE_AGENT"),
            ("other", "other"),
        ] {
            let v = normalize_roles(serde_json::json!({"message": {"role": inp}}));
            assert_eq!(v["message"]["role"], out);
        }
        let v = normalize_roles(serde_json::json!({"x": 1}));
        assert_eq!(v, serde_json::json!({"x": 1}));
    }

    #[test]
    fn task_id_param_both_shapes() {
        assert_eq!(
            task_id_param(Some(&serde_json::json!({"id":"t1"}))).as_deref(),
            Some("t1")
        );
        assert_eq!(
            task_id_param(Some(&serde_json::json!({"name":"tasks/t2"}))).as_deref(),
            Some("t2")
        );
        assert_eq!(task_id_param(Some(&serde_json::json!({}))), None);
        assert_eq!(task_id_param(None), None);
        assert!(is_terminal(&TaskState::Canceled) && !is_terminal(&TaskState::Working));
    }
}
