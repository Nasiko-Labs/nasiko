//! Builds an orchestrator with the built-in coding tools for one workspace and runs a prompt.

use std::path::Path;
use std::sync::Arc;

use nasiko_harness_tools::{ToolPolicy, Workspace, builtin_tools_with_policy};
use nasiko_react_agent::{Orchestrator, OrchestratorConfig, OrchestratorEvent, RegistrySource};
use rig::tool::ToolDyn;
use tokio::sync::mpsc;

use crate::config::HarnessConfig;

pub const PREAMBLE: &str = "You are a coding agent working inside a project workspace. Use the \
read_file, glob, grep, write_file, edit_file and bash tools to inspect and change files (paths are \
relative to the workspace root). When finished, reply with a short summary of what you did.";

/// Start one prompt run in `root`; events stream on the returned receiver.
pub async fn run_prompt(
    cfg: &HarnessConfig,
    root: &Path,
    prompt: &str,
) -> anyhow::Result<mpsc::Receiver<OrchestratorEvent>> {
    let ws =
        Workspace::new(root).map_err(|e| anyhow::anyhow!("workspace {}: {e}", root.display()))?;
    let tools: Vec<Arc<dyn ToolDyn>> = builtin_tools_with_policy(
        ws,
        ToolPolicy {
            read_only: cfg.read_only,
        },
    )
    .into_iter()
    .map(Arc::from)
    .collect();
    let oc = OrchestratorConfig {
        model: cfg.model.clone(),
        base_url: cfg.base_url.clone(),
        api_key: cfg.api_key.clone(),
        max_turns: cfg.max_turns,
        preamble: Some(PREAMBLE.to_string()),
        ..Default::default()
    };
    let mut orch =
        Orchestrator::new(oc, RegistrySource::Static(cfg.agents.clone())).with_extra_tools(tools);
    orch.init()
        .await
        .map_err(|e| anyhow::anyhow!("orchestrator init: {e}"))?;
    Ok(orch.run_stream(prompt, Vec::new()))
}
