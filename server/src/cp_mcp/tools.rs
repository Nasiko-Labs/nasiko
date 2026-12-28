//! Control-plane MCP tools — shared between `POST /api/cp-mcp` and the
//! orchestrator's `react-agent` planner (`a2a_dispatch.rs`).
//!
//! Every tool takes `(&AppState, &Claims, Value)` and enforces user ownership /
//! ACLs (`claims.user_uuid()`, `claims.is_superuser`).

use std::sync::Arc;

use nasiko_react_agent::{ToolDefinition, ToolDyn, ToolError};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::auth::Claims;
use crate::state::AppState;

/// MCP tool descriptor (matches MCP `tools/list` schema).
pub fn tool_definitions() -> Vec<Value> {
    vec![
        json!({
            "name": "cp_list_agents",
            "description": "List agents accessible to the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 }
                }
            }
        }),
        json!({
            "name": "cp_get_agent",
            "description": "Get details for a specific agent by UUID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_list_workflows",
            "description": "List MAF workflows owned by the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 }
                }
            }
        }),
        json!({
            "name": "cp_create_workflow",
            "description": "Create a new MAF workflow definition.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "steps": {
                        "type": "array",
                        "description": "Array of MAF step objects",
                        "items": { "type": "object" }
                    }
                },
                "required": ["name", "steps"]
            }
        }),
        json!({
            "name": "cp_run_workflow",
            "description": "Queue a MAF workflow execution for the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workflow_id": { "type": "string", "description": "Workflow UUID" },
                    "prompt": { "type": "string", "description": "Optional run-time input for this run (spliced into step 0)" }
                },
                "required": ["workflow_id"]
            }
        }),
        json!({
            "name": "cp_get_execution",
            "description": "Get status, step results, token usage, and output of a MAF execution.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "execution_id": { "type": "string", "description": "Execution UUID" }
                },
                "required": ["execution_id"]
            }
        }),
        json!({
            "name": "cp_list_traces",
            "description": "List recent flow/trace records for the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                }
            }
        }),
        json!({
            "name": "cp_search_catalog",
            "description": "Search available agents in the catalog/registry (public or owned by user).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Optional search substring for name or description" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                }
            }
        }),
        json!({
            "name": "cp_deploy_agent",
            "description": "Deploy (spin up) an agent from the catalog/registry by agent UUID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID to deploy" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_stop_agent",
            "description": "Stop a running agent (scales workload to 0).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_start_agent",
            "description": "Start a stopped agent (scales workload to 1).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_delete_agent",
            "description": "Soft-delete an agent owned by the user and destroy its container.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_agent_logs",
            "description": "Fetch recent container logs for an agent.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string", "description": "Agent UUID" },
                    "tail": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "cp_update_workflow",
            "description": "Update an existing MAF workflow's name, description, or steps.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workflow_id": { "type": "string", "description": "Workflow UUID" },
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "steps": { "type": "array", "items": { "type": "object" } }
                },
                "required": ["workflow_id"]
            }
        }),
        json!({
            "name": "cp_delete_workflow",
            "description": "Delete a MAF workflow owned by the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workflow_id": { "type": "string", "description": "Workflow UUID" }
                },
                "required": ["workflow_id"]
            }
        }),
        json!({
            "name": "cp_list_executions",
            "description": "List recent MAF workflow executions for the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workflow_id": { "type": "string", "description": "Optional workflow UUID filter" },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                }
            }
        }),
        json!({
            "name": "cp_stop_execution",
            "description": "Stop a running or pending MAF workflow execution.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "execution_id": { "type": "string", "description": "Execution UUID" }
                },
                "required": ["execution_id"]
            }
        }),
        json!({
            "name": "cp_list_hitl_requests",
            "description": "List pending human-in-the-loop (HITL) requests for the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 20 }
                }
            }
        }),
        json!({
            "name": "cp_list_secrets",
            "description": "List secret names stored for the authenticated user (values are never returned).",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "cp_delete_secret",
            "description": "Delete a user secret by name.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Secret name" }
                },
                "required": ["name"]
            }
        }),
        json!({
            "name": "cp_search_registry",
            "description": "Search the artifact registry set in Settings for publishable agents (name, owner, versions). Use before cp_deploy_from_registry.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search text, e.g. 'weave'. Empty browses." }
                }
            }
        }),
        json!({
            "name": "cp_deploy_from_registry",
            "description": "Import and deploy an agent from the artifact registry as the user. `reference` is an OCI reference `registry.host/owner/name[:tag]`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "reference": { "type": "string" }
                },
                "required": ["reference"]
            }
        }),
        json!({
            "name": "cp_list_llm_configs",
            "description": "List LLM configurations available to the authenticated user.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "limit": { "type": "integer", "minimum": 1, "maximum": 100, "default": 50 }
                }
            }
        }),
    ]
}

/// Execute a control-plane tool on behalf of `claims`.
pub async fn call_tool(
    state: &AppState,
    claims: &Claims,
    name: &str,
    args: Value,
) -> Result<Value, String> {
    let user_id = claims.user_uuid().map_err(|(_, msg)| msg.to_string())?;

    if matches!(
        name,
        "cp_create_workflow" | "cp_update_workflow" | "cp_delete_workflow" | "cp_run_workflow"
    ) {
        let workflow_id = args
            .get("workflow_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok());
        state
            .cp_tool_admission
            .get()
            .admit(user_id, name, workflow_id)
            .await?;
    }

    match name {
        "cp_list_agents" => list_agents(state, user_id, claims.is_superuser, args).await,
        "cp_get_agent" => get_agent(state, claims, args).await,
        "cp_list_workflows" => list_workflows(state, user_id, args).await,
        "cp_create_workflow" => create_workflow(state, user_id, args).await,
        "cp_run_workflow" => run_workflow(state, claims, user_id, args).await,
        "cp_get_execution" => get_execution(state, user_id, args).await,
        "cp_list_traces" => list_traces(state, user_id, args).await,
        "cp_search_catalog" => search_catalog(state, user_id, claims.is_superuser, args).await,
        "cp_deploy_agent" => deploy_agent(state, claims, args).await,
        "cp_stop_agent" => scale_agent(state, claims, args, 0, "stopped").await,
        "cp_start_agent" => scale_agent(state, claims, args, 1, "running").await,
        "cp_delete_agent" => delete_agent(state, claims, args).await,
        "cp_agent_logs" => agent_logs(state, claims, args).await,
        "cp_update_workflow" => update_workflow(state, user_id, args).await,
        "cp_delete_workflow" => delete_workflow(state, claims, user_id, args).await,
        "cp_list_executions" => list_executions(state, user_id, args).await,
        "cp_stop_execution" => stop_execution(state, user_id, args).await,
        "cp_list_hitl_requests" => list_hitl_requests(state, user_id, args).await,
        "cp_list_secrets" => list_secrets(state, user_id).await,
        "cp_delete_secret" => delete_secret(state, user_id, args).await,
        "cp_list_llm_configs" => list_llm_configs(state, user_id, args).await,
        "cp_search_registry" => search_registry(state, args).await,
        "cp_deploy_from_registry" => deploy_from_registry(state, claims, args).await,
        other => match state.cp_extra_tools.get().call(user_id, other, args).await {
            Some(r) => r,
            None => Err(format!("unknown tool: {other}")),
        },
    }
}

/// Built-in definitions plus any edition-installed extras (EE: workspace).
pub fn all_definitions(state: &AppState) -> Vec<Value> {
    let mut defs = tool_definitions();
    defs.extend(state.cp_extra_tools.get().definitions());
    defs
}

/// Registry origin + path, like the Marketplace proxy: bare host means HTTPS.
fn registry_endpoint(
    configured: &str,
    segments: &[&str],
    query: &[(&str, &str)],
) -> Option<reqwest::Url> {
    let c = configured.trim();
    if c.is_empty() {
        return None;
    }
    let mut url = reqwest::Url::parse(c)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https") && u.has_host())
        .or_else(|| reqwest::Url::parse(&format!("https://{c}")).ok())?;
    url.path_segments_mut().ok()?.clear().extend(segments);
    url.set_fragment(None);
    url.set_query(None);
    if !query.is_empty() {
        url.query_pairs_mut().extend_pairs(query);
    }
    Some(url)
}

async fn search_registry(state: &AppState, args: Value) -> Result<Value, String> {
    let configured: Option<String> =
        sqlx::query_scalar::<_, Option<String>>("SELECT registry_url FROM settings LIMIT 1")
            .fetch_optional(&state.db)
            .await
            .map_err(|e| format!("db error: {e}"))?
            .flatten();
    let q = args
        .get("query")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let (segments, query): (&[&str], Vec<(&str, &str)>) = if q.is_empty() {
        (&["v1", "browse"], vec![])
    } else {
        (&["v1", "search"], vec![("q", q.as_str())])
    };
    let url = configured
        .as_deref()
        .and_then(|c| registry_endpoint(c, segments, &query))
        .ok_or("no artifact registry is set in Settings")?;
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;
    let res = client
        .get(url)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| "cannot reach the registry".to_string())?;
    let status = res.status();
    let body: Value = res
        .json()
        .await
        .map_err(|_| "registry returned invalid JSON".to_string())?;
    if !status.is_success() {
        return Err(format!("registry returned {status}: {body}"));
    }
    Ok(json!({ "registry": configured, "results": body }))
}

async fn deploy_from_registry(
    state: &AppState,
    claims: &Claims,
    args: Value,
) -> Result<Value, String> {
    let reference = args
        .get("reference")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or("missing reference")?
        .to_string();
    let resp =
        crate::catalog::import::import_registry_reference(state.clone(), claims.clone(), reference)
            .await;
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 1024 * 1024)
        .await
        .map_err(|e| e.to_string())?;
    let body: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    if status.is_success() {
        Ok(json!({ "deployed": body }))
    } else {
        Err(format!("import failed ({status}): {body}"))
    }
}

#[cfg(test)]
mod registry_tests {
    use super::registry_endpoint;

    #[test]
    fn bare_host_goes_https_and_query_is_encoded() {
        let u = registry_endpoint(
            "reg.example.com:5000/x",
            &["v1", "search"],
            &[("q", "weave agent")],
        );
        assert_eq!(
            u.unwrap().as_str(),
            "https://reg.example.com:5000/v1/search?q=weave+agent"
        );
    }

    #[test]
    fn configured_path_is_dropped_and_empty_is_none() {
        let u = registry_endpoint(" http://localhost:5050/nasiko ", &["v1", "browse"], &[]);
        assert_eq!(u.unwrap().as_str(), "http://localhost:5050/v1/browse");
        assert!(registry_endpoint("  ", &["v1"], &[]).is_none());
    }
}

async fn list_agents(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    args: Value,
) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 100);

    let rows: Vec<(Uuid, String, Option<String>, String, String, Uuid)> = if is_superuser {
        sqlx::query_as(
            "SELECT id, name, display_name, status, workload_kind, owner_id \
             FROM agents WHERE deleted_at IS NULL \
             ORDER BY created_at DESC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&state.db)
        .await
    } else {
        sqlx::query_as(
            "SELECT id, name, display_name, status, workload_kind, owner_id \
             FROM agents WHERE deleted_at IS NULL AND (owner_id = $1 OR is_public = true) \
             ORDER BY created_at DESC LIMIT $2",
        )
        .bind(user_id)
        .bind(limit)
        .fetch_all(&state.db)
        .await
    }
    .map_err(|e| format!("db error: {e}"))?;

    let agents: Vec<Value> = rows
        .into_iter()
        .map(
            |(id, name, display_name, status, workload_kind, owner_id)| {
                json!({
                    "id": id,
                    "name": name,
                    "display_name": display_name,
                    "status": status,
                    "workload_kind": workload_kind,
                    "owner_id": owner_id,
                })
            },
        )
        .collect();

    Ok(json!({ "agents": agents }))
}

async fn get_agent(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    let id_str = args
        .get("agent_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing agent_id".to_string())?;
    let agent_id = Uuid::parse_str(id_str).map_err(|e| format!("invalid agent_id: {e}"))?;

    if !crate::acl::can_access_agent(state, claims, agent_id).await {
        return Err("agent not found".to_string());
    }

    let row: Option<(Uuid, String, Option<String>, String, String, Uuid)> = sqlx::query_as(
        "SELECT id, name, display_name, status, workload_kind, owner_id \
         FROM agents WHERE id = $1 AND deleted_at IS NULL",
    )
    .bind(agent_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let Some((id, name, display_name, status, workload_kind, owner_id)) = row else {
        return Err("agent not found".to_string());
    };

    Ok(json!({
        "id": id,
        "name": name,
        "display_name": display_name,
        "status": status,
        "workload_kind": workload_kind,
        "owner_id": owner_id,
    }))
}

async fn list_workflows(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 100);

    let rows: Vec<(Uuid, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, description FROM mafs \
         WHERE user_id = $1 ORDER BY created_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let workflows: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, description)| {
            json!({
                "id": id,
                "name": name,
                "description": description,
            })
        })
        .collect();

    Ok(json!({ "workflows": workflows }))
}

async fn create_workflow(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing non-empty name".to_string())?;
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let steps = args
        .get("steps")
        .filter(|v| v.is_array())
        .ok_or_else(|| "missing steps array".to_string())?;

    let workflow_id = Uuid::new_v4();
    let maf_json = json!({
        "name": name,
        "description": description,
        "steps": steps,
    });

    sqlx::query(
        "INSERT INTO mafs (id, user_id, name, description, maf_json) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(workflow_id)
    .bind(user_id)
    .bind(name)
    .bind(description)
    .bind(&maf_json)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    Ok(json!({
        "workflow_id": workflow_id,
        "name": name,
    }))
}

/// Same path as `POST /api/maf/workflow/{id}/run` (`crate::maf::start_run`):
/// per-step agent ACL, policy check, `maf_json` snapshot and Redis enqueue.
async fn run_workflow(
    state: &AppState,
    claims: &Claims,
    user_id: Uuid,
    args: Value,
) -> Result<Value, String> {
    let workflow_id = parse_uuid_arg(&args, "workflow_id")?;
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    let mut out = crate::maf::start_run(state, claims, user_id, workflow_id, prompt)
        .await
        .map_err(|(_, msg)| msg)?;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("workflow_id".into(), json!(workflow_id));
        obj.insert("status".into(), json!("pending"));
    }
    Ok(out)
}

/// Owner-only, superusers included: mirrors the HTTP execution endpoint
/// (`maf.rs`, `row.user_id == user_id`). Admin spend visibility must never
/// expose another user's step results or output.
async fn get_execution(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let exec_str = args
        .get("execution_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing execution_id".to_string())?;
    let execution_id =
        Uuid::parse_str(exec_str).map_err(|e| format!("invalid execution_id: {e}"))?;

    type ExecRow = (
        Uuid,
        String,
        Option<Value>,
        Option<i64>,
        Option<f64>,
        Option<String>,
    );
    let row: Option<ExecRow> = sqlx::query_as(
        "SELECT id, status, step_results, tokens_used, cost_usd, output \
             FROM maf_executions WHERE id = $1 AND user_id = $2",
    )
    .bind(execution_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let Some((id, status, step_results, tokens_used, cost_usd, final_output)) = row else {
        return Err("execution not found".to_string());
    };

    Ok(json!({
        "execution_id": id,
        "status": status,
        "step_results": step_results,
        "tokens_used": tokens_used,
        "cost_usd": cost_usd,
        "final_output": final_output,
    }))
}

async fn list_traces(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);

    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT flow_id, status FROM flows \
         WHERE user_id = $1 ORDER BY created_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    let traces: Vec<Value> = rows
        .into_iter()
        .map(|(flow_id, status)| json!({ "flow_id": flow_id, "status": status }))
        .collect();

    Ok(json!({ "traces": traces }))
}

fn parse_uuid_arg(args: &Value, key: &str) -> Result<Uuid, String> {
    let s = args
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| format!("missing {key}"))?;
    Uuid::parse_str(s).map_err(|e| format!("invalid {key}: {e}"))
}

async fn search_catalog(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    args: Value,
) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let pattern = args
        .get("query")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!("%{s}%"));

    type AgentRow = (Uuid, String, Option<String>, Option<String>, String, bool);
    let rows: Vec<AgentRow> = match (is_superuser, &pattern) {
        (true, Some(pat)) => {
            sqlx::query_as(
                "SELECT id, name, display_name, description, status, is_public \
                 FROM agents WHERE deleted_at IS NULL AND (name ILIKE $1 OR COALESCE(description, '') ILIKE $1) \
                 ORDER BY created_at DESC LIMIT $2",
            )
            .bind(pat)
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
        (true, None) => {
            sqlx::query_as(
                "SELECT id, name, display_name, description, status, is_public \
                 FROM agents WHERE deleted_at IS NULL ORDER BY created_at DESC LIMIT $1",
            )
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
        (false, Some(pat)) => {
            sqlx::query_as(
                "SELECT id, name, display_name, description, status, is_public \
                 FROM agents WHERE deleted_at IS NULL AND (owner_id = $1 OR is_public = true) \
                 AND (name ILIKE $2 OR COALESCE(description, '') ILIKE $2) \
                 ORDER BY created_at DESC LIMIT $3",
            )
            .bind(user_id)
            .bind(pat)
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
        (false, None) => {
            sqlx::query_as(
                "SELECT id, name, display_name, description, status, is_public \
                 FROM agents WHERE deleted_at IS NULL AND (owner_id = $1 OR is_public = true) \
                 ORDER BY created_at DESC LIMIT $2",
            )
            .bind(user_id)
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
    }
    .map_err(|e| format!("db error: {e}"))?;

    let items: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, display_name, description, status, is_public)| {
            json!({
                "id": id,
                "name": name,
                "display_name": display_name,
                "description": description,
                "status": status,
                "is_public": is_public,
            })
        })
        .collect();

    Ok(json!({ "agents": items }))
}

/// Lifecycle mutations need the same guards as the HTTP lifecycle routes:
/// deployer role (`require_deployer`) and manage rights on the agent
/// (owner or admin). View access alone (e.g. a public agent) is not enough.
async fn require_lifecycle(
    state: &AppState,
    claims: &Claims,
    agent_id: Uuid,
) -> Result<(), String> {
    let identity: nasiko_auth::Identity = claims.clone().into();
    if !state.auth.can_deploy(&identity).await {
        return Err("requires deployer role or higher".to_string());
    }
    if !crate::acl::can_manage_agent(state, claims, agent_id).await {
        return Err("agent not found or not managed by user".to_string());
    }
    Ok(())
}

async fn deploy_agent(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    require_lifecycle(state, claims, agent_id).await?;
    let catalog_agent = crate::agents::catalog_deploy::load(&state.db, agent_id)
        .await
        .map_err(|e| format!("db error: {e}"))?
        .ok_or_else(|| "agent not found in catalog".to_string())?;
    let deployed = crate::agents::catalog_deploy::deploy(state, &catalog_agent)
        .await
        .map_err(|e| format!("deploy failed: {e}"))?;
    let _ = sqlx::query("UPDATE agents SET status = 'running', updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .execute(&state.db)
        .await;
    crate::acl::audit_agent_change(state, claims, agent_id, "agent.deploy").await;
    Ok(json!({
        "agent_id": agent_id,
        "status": "running",
        "url": deployed.url,
        "image": deployed.image,
    }))
}

async fn scale_agent(
    state: &AppState,
    claims: &Claims,
    args: Value,
    replicas: u32,
    new_status: &str,
) -> Result<Value, String> {
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    require_lifecycle(state, claims, agent_id).await?;
    let cid = nasiko_runtime::ContainerId::from_uuid(agent_id);
    state
        .runtime
        .scale(&cid, replicas)
        .await
        .map_err(|e| format!("runtime error: {e}"))?;
    let _ = sqlx::query("UPDATE agents SET status = $2, updated_at = now() WHERE id = $1")
        .bind(agent_id)
        .bind(new_status)
        .execute(&state.db)
        .await;
    crate::acl::audit_agent_change(state, claims, agent_id, "agent.scale").await;
    Ok(json!({ "agent_id": agent_id, "status": new_status }))
}

/// Same path as `DELETE /api/agents/{id}` (`catalog::routes::delete_agent`):
/// harness-agent rules, status `stopped`, token revocation, container teardown.
async fn delete_agent(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    use crate::catalog::routes::DeleteAgentOutcome;
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    require_lifecycle(state, claims, agent_id).await?;
    let user_id = claims.user_uuid().map_err(|(_, m)| m.to_string())?;
    match crate::catalog::routes::delete_agent(state, user_id, claims.is_superuser, agent_id).await
    {
        DeleteAgentOutcome::Deleted(_) => Ok(json!({ "agent_id": agent_id, "deleted": true })),
        DeleteAgentOutcome::Forbidden => Err("forbidden: not allowed to delete this agent".into()),
        DeleteAgentOutcome::NotFound => Err("agent not found".into()),
        DeleteAgentOutcome::Busy => {
            Err("a turn is running in one of this agent's sessions; stop it first".into())
        }
        DeleteAgentOutcome::Error(e) => Err(format!("delete failed: {e}")),
    }
}

async fn agent_logs(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    if !crate::acl::can_access_agent(state, claims, agent_id).await {
        return Err("agent not found".to_string());
    }
    let tail = args
        .get("tail")
        .and_then(|v| v.as_u64())
        .unwrap_or(100)
        .clamp(1, 1000) as u32;
    let cid = nasiko_runtime::ContainerId::from_uuid(agent_id);
    let logs = state
        .runtime
        .logs(&cid, tail)
        .await
        .map_err(|e| format!("runtime error: {e}"))?;
    Ok(json!({ "agent_id": agent_id, "logs": logs }))
}

async fn update_workflow(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let workflow_id = parse_uuid_arg(&args, "workflow_id")?;
    let row: Option<(String, Option<String>, Value)> = sqlx::query_as(
        "SELECT name, description, maf_json FROM mafs WHERE id = $1 AND user_id = $2",
    )
    .bind(workflow_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    let Some((cur_name, cur_desc, mut cur_json)) = row else {
        return Err("workflow not found".to_string());
    };
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&cur_name)
        .to_string();
    let description = args
        .get("description")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or(cur_desc);
    if let Some(steps) = args.get("steps").filter(|v| v.is_array())
        && let Some(obj) = cur_json.as_object_mut()
    {
        obj.insert("steps".to_string(), steps.clone());
    }
    if let Some(obj) = cur_json.as_object_mut() {
        obj.insert("name".to_string(), json!(name));
        obj.insert("description".to_string(), json!(description));
    }
    sqlx::query(
        "UPDATE mafs SET name = $3, description = $4, maf_json = $5, updated_at = now() \
         WHERE id = $1 AND user_id = $2",
    )
    .bind(workflow_id)
    .bind(user_id)
    .bind(&name)
    .bind(&description)
    .bind(&cur_json)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    Ok(json!({ "workflow_id": workflow_id, "name": name, "updated": true }))
}

async fn delete_workflow(
    state: &AppState,
    claims: &Claims,
    user_id: Uuid,
    args: Value,
) -> Result<Value, String> {
    let workflow_id = parse_uuid_arg(&args, "workflow_id")?;
    // Same soft delete as `DELETE /api/maf/workflow/{id}`.
    crate::maf::delete_workflow(state, claims, user_id, workflow_id)
        .await
        .map_err(|(_, msg)| msg)?;
    Ok(json!({ "workflow_id": workflow_id, "deleted": true }))
}

async fn list_executions(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let wf_filter = args
        .get("workflow_id")
        .and_then(|v| v.as_str())
        .map(Uuid::parse_str)
        .transpose()
        .map_err(|e| format!("invalid workflow_id: {e}"))?;

    // `maf_id` is NULL for dynamic (unsaved) runs.
    type ExecSummaryRow = (Uuid, Option<Uuid>, String, Option<i64>, Option<f64>);
    let rows: Vec<ExecSummaryRow> = match wf_filter {
        Some(wf_id) => {
            sqlx::query_as(
                "SELECT id, maf_id, status, tokens_used, cost_usd FROM maf_executions \
                 WHERE user_id = $1 AND maf_id = $2 ORDER BY created_at DESC LIMIT $3",
            )
            .bind(user_id)
            .bind(wf_id)
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
        None => {
            sqlx::query_as(
                "SELECT id, maf_id, status, tokens_used, cost_usd FROM maf_executions \
                 WHERE user_id = $1 ORDER BY created_at DESC LIMIT $2",
            )
            .bind(user_id)
            .bind(limit)
            .fetch_all(&state.db)
            .await
        }
    }
    .map_err(|e| format!("db error: {e}"))?;

    let executions: Vec<Value> = rows
        .into_iter()
        .map(|(id, workflow_id, status, tokens_used, cost_usd)| {
            json!({
                "execution_id": id,
                "workflow_id": workflow_id,
                "status": status,
                "tokens_used": tokens_used,
                "cost_usd": cost_usd,
            })
        })
        .collect();
    Ok(json!({ "executions": executions }))
}

async fn stop_execution(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let execution_id = parse_uuid_arg(&args, "execution_id")?;
    // Same path as `POST /api/maf/execution/{id}/stop`.
    let previous_status = crate::maf::stop_one_execution(state, user_id, execution_id)
        .await
        .map_err(|(_, msg)| msg)?;
    Ok(json!({
        "execution_id": execution_id,
        "status": "stopped",
        "previous_status": previous_status,
    }))
}

async fn list_hitl_requests(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let rows: Vec<(Uuid, String, Value)> = sqlx::query_as(
        "SELECT id, status, question FROM hitl_requests \
         WHERE owner_user_id = $1 AND status = 'pending' ORDER BY created_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    let requests: Vec<Value> = rows
        .into_iter()
        .map(|(id, status, question)| json!({ "request_id": id, "status": status, "question": question }))
        .collect();
    Ok(json!({ "requests": requests }))
}

async fn list_secrets(state: &AppState, user_id: Uuid) -> Result<Value, String> {
    let rows: Vec<(Uuid, String)> =
        sqlx::query_as("SELECT id, name FROM user_secrets WHERE user_id = $1 ORDER BY name")
            .bind(user_id)
            .fetch_all(&state.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;
    let secrets: Vec<Value> = rows
        .into_iter()
        .map(|(id, name)| json!({ "id": id, "name": name }))
        .collect();
    Ok(json!({ "secrets": secrets }))
}

async fn delete_secret(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let name = args
        .get("name")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing name".to_string())?;
    let res = sqlx::query("DELETE FROM user_secrets WHERE user_id = $1 AND name = $2")
        .bind(user_id)
        .bind(name)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    if res.rows_affected() == 0 {
        return Err("secret not found".to_string());
    }
    Ok(json!({ "name": name, "deleted": true }))
}

async fn list_llm_configs(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(50)
        .clamp(1, 100);
    let rows: Vec<(Uuid, String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, name, provider, model FROM llm_configs \
         WHERE created_by = $1 AND deleted_at IS NULL ORDER BY created_at DESC LIMIT $2",
    )
    .bind(user_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    let configs: Vec<Value> = rows
        .into_iter()
        .map(|(id, name, provider, model)| {
            json!({ "id": id, "name": name, "provider": provider, "model": model })
        })
        .collect();
    Ok(json!({ "llm_configs": configs }))
}

/// `ToolDyn` adapter so the orchestrator's `react-agent` planner can call
/// control-plane MCP tools directly in-process.
pub struct CpMcpReactTool {
    state: AppState,
    claims: Claims,
    name: String,
    description: String,
    parameters: Value,
}

impl ToolDyn for CpMcpReactTool {
    fn name(&self) -> String {
        self.name.clone()
    }

    fn definition(
        &self,
        _prompt: String,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ToolDefinition> + Send + Sync + '_>>
    {
        let def = ToolDefinition {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
        };
        Box::pin(async move { def })
    }

    fn call(
        &self,
        args: String,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<String, ToolError>> + Send + Sync + '_>,
    > {
        let state = self.state.clone();
        let claims = self.claims.clone();
        let name = self.name.clone();
        let handle = tokio::spawn(async move {
            Ok::<String, ToolError>(CpMcpReactTool::run_meta(state, claims, name, args).await)
        });
        Box::pin(async move {
            match handle.await {
                Ok(res) => res,
                Err(e) => Ok(json!({ "error": e.to_string() }).to_string()),
            }
        })
    }
}

/// Meta tool: find control-plane tools by keyword.
pub const SEARCH_TOOLS: &str = "cp_search_tools";
/// Meta tool: run one control-plane tool by name.
pub const CALL_TOOL: &str = "cp_call_tool";
const MIN_QUERY_WORD_CHARS: usize = 3;

/// Rank tool definitions against `query` — pure, no IO.
///
/// Each query word (lowercased, `_`/`-` split) scores 2 when it appears in the
/// tool name and 1 when it appears in the description. Ties keep definition
/// order. An empty query returns every tool (up to `limit`).
pub fn search_tool_defs(defs: &[Value], query: &str, limit: usize) -> Vec<Value> {
    search_tool_defs_min(defs, query, limit, MIN_QUERY_WORD_CHARS)
}

/// [`search_tool_defs`] with words under `min_chars` letters ignored; 1 keeps every word.
pub fn search_tool_defs_min(
    defs: &[Value],
    query: &str,
    limit: usize,
    min_chars: usize,
) -> Vec<Value> {
    let lowered = query.to_lowercase();
    let tokens: Vec<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty() && *w != "cp")
        .collect();
    let words: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|w| w.chars().count() >= min_chars)
        .collect();
    let mut scored: Vec<(usize, usize, &Value)> = defs
        .iter()
        .enumerate()
        .filter_map(|(i, d)| {
            let name = d.get("name")?.as_str()?.to_lowercase();
            let desc = d
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            let score: usize = words
                .iter()
                .map(|w| {
                    let w = w.trim_end_matches('s');
                    2 * usize::from(name.contains(w)) + usize::from(desc.contains(w))
                })
                .sum();
            (tokens.is_empty() || score > 0).then_some((score, i, d))
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit)
        .map(|(_, _, d)| d.clone())
        .collect()
}

/// Parse `cp_call_tool` arguments into `(name, args)` — pure, no IO.
/// Rejects the meta tools themselves so the model cannot recurse.
pub fn parse_call_args(raw: &str) -> Result<(String, Value), String> {
    let v: Value = if raw.trim().is_empty() {
        json!({})
    } else {
        serde_json::from_str(raw).map_err(|e| format!("invalid JSON arguments: {e}"))?
    };
    let name = v
        .get("name")
        .and_then(Value::as_str)
        .filter(|n| !n.is_empty())
        .ok_or("missing `name`")?
        .to_string();
    if name == SEARCH_TOOLS || name == CALL_TOOL {
        return Err(format!("`{name}` is a meta tool; call it directly"));
    }
    let args = match v.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(Value::String(s)) => {
            serde_json::from_str(s).map_err(|e| format!("invalid `arguments`: {e}"))?
        }
        Some(a @ Value::Object(_)) => a.clone(),
        Some(_) => return Err("`arguments` must be an object".into()),
    };
    Ok((name, args))
}

fn meta_definitions(hint: Option<&str>) -> [(&'static str, String, Value); 2] {
    let search = "Find Nasiko platform-management tools (agents, catalog, registry, deploy, \
                  workflows, executions, approvals, secrets, LLM configs, traces). Returns \
                  matching tool names, descriptions and input schemas. Call before cp_call_tool.";
    [
        (
            SEARCH_TOOLS,
            match hint {
                Some(hint) => format!("{search} Also: {hint}."),
                None => search.to_string(),
            },
            json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords, e.g. \"deploy registry\". Empty lists all." },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 30, "default": 8 }
                }
            }),
        ),
        (
            CALL_TOOL,
            "Run one platform-management tool found with cp_search_tools, as the signed-in user."
                .to_string(),
            json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Exact tool name from cp_search_tools." },
                    "arguments": { "type": "object", "description": "Arguments matching that tool's input schema." }
                },
                "required": ["name"]
            }),
        ),
    ]
}

impl CpMcpReactTool {
    async fn run_meta(state: AppState, claims: Claims, name: String, args: String) -> String {
        if name == SEARCH_TOOLS {
            let v: Value = serde_json::from_str(&args).unwrap_or_else(|_| json!({}));
            let query = v.get("query").and_then(Value::as_str).unwrap_or("");
            let limit = v
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(8)
                .clamp(1, 30) as usize;
            let tools: Vec<Value> = search_tool_defs_min(
                &all_definitions(&state),
                query,
                limit,
                if state.cp_extra_tools.get().search_hint().is_some() {
                    MIN_QUERY_WORD_CHARS
                } else {
                    1
                },
            )
                .into_iter()
                .map(|d| json!({ "name": d["name"], "description": d["description"], "input_schema": d["inputSchema"] }))
                .collect();
            return json!({ "tools": tools }).to_string();
        }
        let (tool, parsed) = match parse_call_args(&args) {
            Ok(p) => p,
            Err(e) => return json!({ "error": e }).to_string(),
        };
        match call_tool(&state, &claims, &tool, parsed).await {
            Ok(v) => v.to_string(),
            Err(e) => json!({ "error": e }).to_string(),
        }
    }
}

/// Build the orchestrator's control-plane tools, bound to `claims`.
///
/// Only the two meta tools (`cp_search_tools`, `cp_call_tool`) go to the
/// model, so the 24 full schemas are not sent on every turn. `/api/cp-mcp`
/// still lists every tool via `tool_definitions()`.
pub fn build_react_tools(state: &AppState, claims: &Claims) -> Vec<Arc<dyn ToolDyn>> {
    let hint = state.cp_extra_tools.get().search_hint();
    meta_definitions(hint.as_deref())
        .into_iter()
        .map(|(name, description, parameters)| {
            Arc::new(CpMcpReactTool {
                state: state.clone(),
                claims: claims.clone(),
                name: name.to_string(),
                description,
                parameters,
            }) as Arc<dyn ToolDyn>
        })
        .collect()
}

#[cfg(test)]
mod meta_tests {
    use super::*;

    fn defs() -> Vec<Value> {
        vec![
            json!({"name":"cp_list_agents","description":"List your agents"}),
            json!({"name":"cp_deploy_agent","description":"Deploy a catalog agent"}),
            json!({"name":"cp_deploy_from_registry","description":"Deploy an agent from the artifact registry"}),
            json!({"name":"cp_list_secrets","description":"List secrets"}),
        ]
    }

    #[test]
    fn search_ranks_name_hits_first() {
        let names: Vec<_> = search_tool_defs(&defs(), "deploy registry", 8)
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["cp_deploy_from_registry", "cp_deploy_agent"]);
    }

    #[test]
    fn empty_query_lists_all_up_to_limit() {
        assert_eq!(search_tool_defs(&defs(), "", 3).len(), 3);
        assert!(search_tool_defs(&defs(), "zzz", 8).is_empty());
    }

    #[test]
    fn plural_query_matches_singular_name() {
        let r = search_tool_defs(&defs(), "secrets", 8);
        assert_eq!(r[0]["name"], "cp_list_secrets");
    }

    #[test]
    fn words_shorter_than_three_letters_match_nothing() {
        assert!(search_tool_defs(&defs(), "is", 8).is_empty());
        assert!(search_tool_defs(&defs(), "a to my", 8).is_empty());
        let names: Vec<_> = search_tool_defs(&defs(), "is there a deploy", 8)
            .iter()
            .map(|d| d["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["cp_deploy_agent", "cp_deploy_from_registry"]);
        let spend = vec![json!({"name": "cp_spend", "description": "Shows cost by day"})];
        assert_eq!(search_tool_defs(&spend, "costs", 8).len(), 1);
    }

    #[test]
    fn the_search_description_names_extra_topics_only_when_given() {
        let plain = meta_definitions(None)[0].1.clone();
        assert!(!plain.contains("Also:"), "{plain}");
        let hinted = meta_definitions(Some("coding-agent spend"))[0].1.clone();
        assert_eq!(hinted, format!("{plain} Also: coding-agent spend."));
        assert_eq!(
            meta_definitions(Some("x"))[1].1,
            meta_definitions(None)[1].1
        );
    }

    #[test]
    fn real_definitions_are_searchable() {
        let r = search_tool_defs(&tool_definitions(), "deploy", 30);
        assert!(r.iter().any(|d| d["name"] == "cp_deploy_agent"));
    }

    #[test]
    fn parse_call_args_accepts_object_or_string_args() {
        let (n, a) = parse_call_args(r#"{"name":"cp_get_agent","arguments":{"id":"x"}}"#).unwrap();
        assert_eq!((n.as_str(), a["id"].as_str()), ("cp_get_agent", Some("x")));
        let (_, a) =
            parse_call_args(r#"{"name":"cp_get_agent","arguments":"{\"id\":\"y\"}"}"#).unwrap();
        assert_eq!(a["id"], "y");
        let (_, a) = parse_call_args(r#"{"name":"cp_list_agents"}"#).unwrap();
        assert_eq!(a, json!({}));
    }

    #[test]
    fn parse_call_args_rejects_bad_input() {
        assert!(parse_call_args("{}").is_err());
        assert!(parse_call_args("not json").is_err());
        assert!(parse_call_args(r#"{"name":"cp_call_tool"}"#).is_err());
        assert!(parse_call_args(r#"{"name":"x","arguments":[1]}"#).is_err());
    }
}
