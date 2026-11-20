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
                    "prompt": { "type": "string", "description": "Input prompt for the workflow" }
                },
                "required": ["workflow_id", "prompt"]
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
            "name": "cp_respond_hitl",
            "description": "Submit a response to a pending HITL request.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "request_id": { "type": "string", "description": "HITL request UUID" },
                    "response": { "type": "string", "description": "User's response or decision" }
                },
                "required": ["request_id", "response"]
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
    let user_id = claims
        .user_uuid()
        .map_err(|(_, msg)| msg.to_string())?;

    match name {
        "cp_list_agents" => list_agents(state, user_id, claims.is_superuser, args).await,
        "cp_get_agent" => get_agent(state, claims, args).await,
        "cp_list_workflows" => list_workflows(state, user_id, args).await,
        "cp_create_workflow" => create_workflow(state, user_id, args).await,
        "cp_run_workflow" => run_workflow(state, user_id, args).await,
        "cp_get_execution" => get_execution(state, user_id, claims.is_superuser, args).await,
        "cp_list_traces" => list_traces(state, user_id, args).await,
        "cp_search_catalog" => search_catalog(state, user_id, claims.is_superuser, args).await,
        "cp_deploy_agent" => deploy_agent(state, claims, args).await,
        "cp_stop_agent" => scale_agent(state, claims, args, 0, "stopped").await,
        "cp_start_agent" => scale_agent(state, claims, args, 1, "running").await,
        "cp_delete_agent" => delete_agent(state, claims, args).await,
        "cp_agent_logs" => agent_logs(state, claims, args).await,
        "cp_update_workflow" => update_workflow(state, user_id, args).await,
        "cp_delete_workflow" => delete_workflow(state, user_id, args).await,
        "cp_list_executions" => list_executions(state, user_id, args).await,
        "cp_stop_execution" => stop_execution(state, user_id, args).await,
        "cp_list_hitl_requests" => list_hitl_requests(state, user_id, args).await,
        "cp_respond_hitl" => respond_hitl(state, user_id, args).await,
        "cp_list_secrets" => list_secrets(state, user_id).await,
        "cp_delete_secret" => delete_secret(state, user_id, args).await,
        "cp_list_llm_configs" => list_llm_configs(state, user_id, args).await,
        other => Err(format!("unknown tool: {other}")),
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
        .map(|(id, name, display_name, status, workload_kind, owner_id)| {
            json!({
                "id": id,
                "name": name,
                "display_name": display_name,
                "status": status,
                "workload_kind": workload_kind,
                "owner_id": owner_id,
            })
        })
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
        "SELECT id, name, description FROM maf_workflows \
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
        "INSERT INTO maf_workflows (id, user_id, name, description, maf_json) \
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

async fn run_workflow(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let wf_str = args
        .get("workflow_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing workflow_id".to_string())?;
    let workflow_id = Uuid::parse_str(wf_str).map_err(|e| format!("invalid workflow_id: {e}"))?;
    let prompt = args
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing prompt".to_string())?;

    let exists: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM maf_workflows WHERE id = $1 AND user_id = $2",
    )
    .bind(workflow_id)
    .bind(user_id)
    .fetch_optional(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    if exists.is_none() {
        return Err("workflow not found".to_string());
    }

    let execution_id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO maf_executions (id, maf_id, user_id, status, input_prompt) \
         VALUES ($1, $2, $3, 'pending', $4)",
    )
    .bind(execution_id)
    .bind(workflow_id)
    .bind(user_id)
    .bind(prompt)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;

    Ok(json!({
        "execution_id": execution_id,
        "workflow_id": workflow_id,
        "status": "pending",
    }))
}

async fn get_execution(
    state: &AppState,
    user_id: Uuid,
    is_superuser: bool,
    args: Value,
) -> Result<Value, String> {
    let exec_str = args
        .get("execution_id")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing execution_id".to_string())?;
    let execution_id =
        Uuid::parse_str(exec_str).map_err(|e| format!("invalid execution_id: {e}"))?;

    let row: Option<(Uuid, String, Option<Value>, Option<i64>, Option<f64>, Option<String>)> =
        if is_superuser {
            sqlx::query_as(
                "SELECT id, status, step_results, tokens_used, cost_usd, final_output \
                 FROM maf_executions WHERE id = $1",
            )
            .bind(execution_id)
            .fetch_optional(&state.db)
            .await
        } else {
            sqlx::query_as(
                "SELECT id, status, step_results, tokens_used, cost_usd, final_output \
                 FROM maf_executions WHERE id = $1 AND user_id = $2",
            )
            .bind(execution_id)
            .bind(user_id)
            .fetch_optional(&state.db)
            .await
        }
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

    let rows: Vec<(Uuid, String, Option<String>, Option<String>, String, bool)> = match (is_superuser, &pattern) {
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

async fn deploy_agent(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    if !crate::acl::can_access_agent(state, claims, agent_id).await {
        return Err("agent not found".to_string());
    }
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
    if !crate::acl::can_access_agent(state, claims, agent_id).await {
        return Err("agent not found".to_string());
    }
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
    Ok(json!({ "agent_id": agent_id, "status": new_status }))
}

async fn delete_agent(state: &AppState, claims: &Claims, args: Value) -> Result<Value, String> {
    let agent_id = parse_uuid_arg(&args, "agent_id")?;
    let user_id = claims.user_uuid().map_err(|(_, m)| m.to_string())?;
    let res = if claims.is_superuser {
        sqlx::query("UPDATE agents SET deleted_at = now() WHERE id = $1 AND deleted_at IS NULL")
            .bind(agent_id)
            .execute(&state.db)
            .await
    } else {
        sqlx::query("UPDATE agents SET deleted_at = now() WHERE id = $1 AND owner_id = $2 AND deleted_at IS NULL")
            .bind(agent_id)
            .bind(user_id)
            .execute(&state.db)
            .await
    }
    .map_err(|e| format!("db error: {e}"))?;
    if res.rows_affected() == 0 {
        return Err("agent not found or not owned by user".to_string());
    }
    let cid = nasiko_runtime::ContainerId::from_uuid(agent_id);
    let _ = state.runtime.destroy(&cid).await;
    Ok(json!({ "agent_id": agent_id, "deleted": true }))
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
        "SELECT name, description, maf_json FROM maf_workflows WHERE id = $1 AND user_id = $2",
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
    if let Some(steps) = args.get("steps").filter(|v| v.is_array()) {
        if let Some(obj) = cur_json.as_object_mut() {
            obj.insert("steps".to_string(), steps.clone());
        }
    }
    if let Some(obj) = cur_json.as_object_mut() {
        obj.insert("name".to_string(), json!(name));
        obj.insert("description".to_string(), json!(description));
    }
    sqlx::query(
        "UPDATE maf_workflows SET name = $3, description = $4, maf_json = $5, updated_at = now() \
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

async fn delete_workflow(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let workflow_id = parse_uuid_arg(&args, "workflow_id")?;
    let res = sqlx::query("DELETE FROM maf_workflows WHERE id = $1 AND user_id = $2")
        .bind(workflow_id)
        .bind(user_id)
        .execute(&state.db)
        .await
        .map_err(|e| format!("db error: {e}"))?;
    if res.rows_affected() == 0 {
        return Err("workflow not found".to_string());
    }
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

    let rows: Vec<(Uuid, Uuid, String, Option<i64>, Option<f64>)> = match wf_filter {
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
    let res = sqlx::query(
        "UPDATE maf_executions SET status = 'stopped', updated_at = now() \
         WHERE id = $1 AND user_id = $2 AND status IN ('pending', 'running', 'paused')",
    )
    .bind(execution_id)
    .bind(user_id)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    if res.rows_affected() == 0 {
        return Err("execution not found or already finished".to_string());
    }
    Ok(json!({ "execution_id": execution_id, "status": "stopped" }))
}

async fn list_hitl_requests(
    state: &AppState,
    user_id: Uuid,
    args: Value,
) -> Result<Value, String> {
    let limit = args
        .get("limit")
        .and_then(|v| v.as_i64())
        .unwrap_or(20)
        .clamp(1, 100);
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, status, question FROM hitl_requests \
         WHERE user_id = $1 AND status = 'pending' ORDER BY created_at DESC LIMIT $2",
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

async fn respond_hitl(state: &AppState, user_id: Uuid, args: Value) -> Result<Value, String> {
    let request_id = parse_uuid_arg(&args, "request_id")?;
    let response = args
        .get("response")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "missing response".to_string())?;
    let res = sqlx::query(
        "UPDATE hitl_requests SET status = 'answered', response = $3, updated_at = now() \
         WHERE id = $1 AND user_id = $2 AND status = 'pending'",
    )
    .bind(request_id)
    .bind(user_id)
    .bind(response)
    .execute(&state.db)
    .await
    .map_err(|e| format!("db error: {e}"))?;
    if res.rows_affected() == 0 {
        return Err("HITL request not found or already answered".to_string());
    }
    Ok(json!({ "request_id": request_id, "status": "answered" }))
}

async fn list_secrets(state: &AppState, user_id: Uuid) -> Result<Value, String> {
    let rows: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, name FROM user_secrets WHERE user_id = $1 ORDER BY name",
    )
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
    let rows: Vec<(Uuid, String, String, String)> = sqlx::query_as(
        "SELECT id, name, provider, model FROM llm_configs \
         WHERE user_id = $1 AND deleted_at IS NULL ORDER BY created_at DESC LIMIT $2",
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
            let parsed: Value = if args.trim().is_empty() {
                json!({})
            } else {
                serde_json::from_str(&args)
                    .map_err(|e| ToolError::ToolCallError(e.to_string().into()))?
            };
            match call_tool(&state, &claims, &name, parsed).await {
                Ok(v) => serde_json::to_string(&v)
                    .map_err(|e| ToolError::ToolCallError(e.to_string().into())),
                Err(e) => Ok(json!({ "error": e }).to_string()),
            }
        });
        Box::pin(async move {
            match handle.await {
                Ok(res) => res,
                Err(e) => Ok(json!({ "error": e.to_string() }).to_string()),
            }
        })
    }
}

/// Build `ToolDyn` instances for all control-plane MCP tools, bound to `claims`.
pub fn build_react_tools(state: &AppState, claims: &Claims) -> Vec<Arc<dyn ToolDyn>> {
    tool_definitions()
        .into_iter()
        .filter_map(|def| {
            let name = def.get("name")?.as_str()?.to_string();
            let description = def.get("description")?.as_str()?.to_string();
            let parameters = def.get("inputSchema")?.clone();
            Some(Arc::new(CpMcpReactTool {
                state: state.clone(),
                claims: claims.clone(),
                name,
                description,
                parameters,
            }) as Arc<dyn ToolDyn>)
        })
        .collect()
}
