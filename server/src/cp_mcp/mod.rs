//! Control-plane MCP server (`POST /api/cp-mcp`).
//!
//! Mounted behind `auth::require_auth`, so every JSON-RPC 2.0 `initialize`,
//! `tools/list`, and `tools/call` request is authenticated as the calling user
//! (`Claims`) and scoped to that user's resources.

pub mod extra;
pub mod tools;

use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Value, json};

use crate::auth::Claims;
use crate::state::AppState;

/// Control-plane MCP router — mounted inside `/api` under `require_auth`.
pub fn router() -> Router<AppState> {
    Router::new().route("/cp-mcp", post(handle_mcp))
}

async fn handle_mcp(
    State(state): State<AppState>,
    axum::Extension(claims): axum::Extension<Claims>,
    Json(body): Json<Value>,
) -> Response {
    let id = body.get("id").cloned();
    let method = body
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let params = body.get("params").cloned().unwrap_or_else(|| json!({}));

    // JSON-RPC 2.0 notification (no `id`) -> 202 Accepted.
    if id.is_none() {
        return (StatusCode::ACCEPTED, Json(json!({}))).into_response();
    }

    let result: Result<Value, String> = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2025-03-26",
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "nasiko-control-plane-mcp",
                "version": env!("CARGO_PKG_VERSION"),
            }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools::all_definitions(&state) })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
                return jsonrpc_err(id, -32602, "missing params.name");
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match tools::call_tool(&state, &claims, name, args).await {
                Ok(val) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": serde_json::to_string(&val).unwrap_or_default(),
                    }],
                    "isError": false,
                })),
                Err(err) => Ok(json!({
                    "content": [{
                        "type": "text",
                        "text": err,
                    }],
                    "isError": true,
                })),
            }
        }
        other => return jsonrpc_err(id, -32601, &format!("method not found: {other}")),
    };

    match result {
        Ok(res) => (
            StatusCode::OK,
            Json(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": res,
            })),
        )
            .into_response(),
        Err(msg) => jsonrpc_err(id, -32603, &msg),
    }
}

fn jsonrpc_err(id: Option<Value>, code: i64, message: &str) -> Response {
    (
        StatusCode::OK,
        Json(json!({
            "jsonrpc": "2.0",
            "id": id.unwrap_or(Value::Null),
            "error": { "code": code, "message": message },
        })),
    )
        .into_response()
}
