//! A2A JSON-RPC HTTP front-end (axum).

use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::State;
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use nasiko_types::a2a::{
    self as a, JsonRpcError, JsonRpcRequest, JsonRpcResponse, PartContent, SendMessageRequest, StreamResponse,
};

use crate::a2a_map::A2aMapper;
use crate::config::HarnessConfig;

#[derive(Clone)]
pub struct AppState {
    pub cfg: HarnessConfig,
    pub root: PathBuf,
    pub name: String,
    pub url: String,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/.well-known/agent-card.json", get(card))
        .route("/", post(rpc))
        .with_state(Arc::new(state))
}

async fn card(State(s): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(a::synthetic_coding_card(&s.name, &s.url, false))
}

fn err(id: a::JsonRpcId, code: i32, msg: impl Into<String>) -> Response {
    Json(JsonRpcResponse::error(id, JsonRpcError { code, message: msg.into(), data: None })).into_response()
}

async fn rpc(State(s): State<Arc<AppState>>, Json(req): Json<JsonRpcRequest>) -> Response {
    let streaming = match req.method.as_str() {
        "SendMessage" | "message/send" => false,
        "SendStreamingMessage" | "message/stream" => true,
        m => return err(req.id, -32601, format!("method not found: {m}")),
    };
    let params: SendMessageRequest = match req.params.clone().map(serde_json::from_value) {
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
    let context_id = params.message.context_id.clone().unwrap_or_else(a::new_context_id);
    let mut mapper = A2aMapper::new(a::new_task_id().to_string(), context_id);
    let mut rx = match crate::runner::run_prompt(&s.cfg, &s.root, &text).await {
        Ok(rx) => rx,
        Err(e) => return err(req.id, -32603, e.to_string()),
    };
    if !streaming {
        while let Some(ev) = rx.recv().await {
            mapper.map(&ev);
            if mapper.done {
                break;
            }
        }
        let task = mapper.final_task();
        let v = serde_json::to_value(StreamResponse::Task(task)).unwrap_or_default();
        return Json(JsonRpcResponse::success(req.id, v)).into_response();
    }
    let id = req.id;
    let stream = async_stream::stream! {
        let first = StreamResponse::StatusUpdate(a::working(&mapper.task_id, &mapper.context_id));
        yield frame(&id, &first);
        while let Some(ev) = rx.recv().await {
            for f in mapper.map(&ev) {
                yield frame(&id, &f);
            }
            if mapper.done { break; }
        }
    };
    Sse::new(stream).into_response()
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
