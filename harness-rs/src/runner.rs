//! Builds an orchestrator with the built-in coding tools for one workspace and runs a prompt.

use std::path::Path;
use std::sync::Arc;

use nasiko_harness_tools::{
    Gateway, ToolPolicy, Workspace, builtin_tools_with_policy, gateway_tools,
};
use nasiko_react_agent::{Orchestrator, OrchestratorConfig, OrchestratorEvent, RegistrySource};
use rig::tool::ToolDyn;
use tokio::sync::mpsc;

use crate::config::HarnessConfig;

pub const PREAMBLE: &str = "You are a coding agent working inside a project workspace. Use the \
read_file, glob, grep, write_file, edit_file and bash tools to inspect and change files (paths are \
relative to the workspace root).\n\nRules:\n- Batch: when calls are independent (reading several files, writing several new files, \
saving outputs), request them all in ONE response instead of one per turn.\n- write_file only creates new \
files; every change to an existing file goes through edit_file with a small unique old_string.\n- Never \
create, modify or read files through bash; bash is for running tests and programs, with short output.\n\
- Do not re-read files you just wrote or edited.\n- Work in few turns: read what you need up front, write, \
run tests once, fix failures with edit_file, rerun.\n\nWhen ws_fetch and ws_save are available, use them to move files \
between the local workspace and the user's shared workspace (shared with the orchestrator and other \
agents); pass `files` to batch multiple fetches or saves in one call. When finished, reply with a \
short summary of what you did.";

/// Incoming W3C `traceparent` header value, if present and non-empty. Forwarded to the MCP
/// gateway so it can resolve the user of the current flow.
pub fn traceparent_from(headers: &axum::http::HeaderMap) -> Option<String> {
    headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Start one prompt run in `root`; events stream on the returned receiver.
/// `traceparent` is forwarded on workspace gateway calls (`ws_fetch` / `ws_save`).
/// A running prompt: its event stream and the background task. Dropping it aborts the task.
pub struct PromptRun {
    pub rx: mpsc::Receiver<OrchestratorEvent>,
    handle: tokio::task::JoinHandle<()>,
}

impl PromptRun {
    /// Abort the run and wait until its task has stopped (no more LLM or tool calls).
    pub async fn stop(mut self) {
        self.handle.abort();
        let _ = (&mut self.handle).await;
    }
}

impl Drop for PromptRun {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub async fn run_prompt(
    cfg: &HarnessConfig,
    root: &Path,
    prompt: &str,
    traceparent: Option<String>,
) -> anyhow::Result<PromptRun> {
    let gw = Gateway::from_env(traceparent.clone());
    run_prompt_with_gateway(cfg, root, prompt, traceparent, gw).await
}

/// Like [`run_prompt`], with an explicit MCP gateway (e.g. one an ACP client passed in
/// `session/new`) instead of `MCP_GATEWAY_URL` / `MCP_GATEWAY_TOKEN`.
pub async fn run_prompt_with_gateway(
    cfg: &HarnessConfig,
    root: &Path,
    prompt: &str,
    traceparent: Option<String>,
    gateway: Option<Gateway>,
) -> anyhow::Result<PromptRun> {
    let ws =
        Workspace::new(root).map_err(|e| anyhow::anyhow!("workspace {}: {e}", root.display()))?;
    let mut boxed = builtin_tools_with_policy(
        ws.clone(),
        ToolPolicy {
            read_only: cfg.read_only,
        },
    );
    // The LLM router refuses agent model calls without the flow's W3C trace context.
    let llm_headers: Vec<(String, String)> = traceparent
        .iter()
        .map(|tp| ("traceparent".to_string(), tp.clone()))
        .collect();
    // Read-only runs never get `ws_fetch` / `ws_save`: both write (local or shared workspace).
    if !cfg.read_only {
        if let Some(gw) = gateway {
            boxed.extend(gateway_tools(ws, gw));
        }
    }
    let tools: Vec<Arc<dyn ToolDyn>> = boxed.into_iter().map(Arc::from).collect();
    let oc = OrchestratorConfig {
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        max_turns: cfg.max_turns,
        preamble: Some(PREAMBLE.to_string()),
        llm_headers,
        native_history: true,
        // Some Bedrock models reject `temperature`; don't send the default one.
        temperature: None,
        ..Default::default()
    };
    let mut orch =
        Orchestrator::new(oc, RegistrySource::Static(cfg.agents.clone())).with_extra_tools(tools);
    orch.init()
        .await
        .map_err(|e| anyhow::anyhow!("orchestrator init: {e}"))?;
    let (rx, handle) = orch.run_stream_abortable(prompt, Vec::new());
    Ok(PromptRun { rx, handle })
}

#[cfg(test)]
mod tests {
    use super::traceparent_from;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn traceparent_is_read_from_headers() {
        let mut h = HeaderMap::new();
        assert_eq!(traceparent_from(&h), None);
        h.insert("traceparent", HeaderValue::from_static("  "));
        assert_eq!(traceparent_from(&h), None);
        let tp = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";
        h.insert("traceparent", HeaderValue::from_static(tp));
        assert_eq!(traceparent_from(&h).as_deref(), Some(tp));
    }
}
