//! Biometric rules: which requests may only be decided with a signed decision.
//!
//! A workspace admin names an agent, an MCP tool or a coding-agent action
//! type. A pending request matching any rule is `biometric_required`; the
//! resolve API refuses an unsigned decision on it, from any surface. Rules
//! are few (tens, not thousands), so a request reads them all once and
//! evaluates in memory — one query, no per-row lookups.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::store::HitlError;
use crate::types::{HitlOrigin, HitlRequest};

/// What a rule names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleTarget {
    /// `target_key` = the agent's UUID.
    Agent,
    /// `target_key` = `"<connector_id>:<tool_name>"` of an MCP tool approval.
    Tool,
    /// `target_key` = a coding-agent action type: `command`, `diff`, `edit`, `raw`.
    Action,
}

impl RuleTarget {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Tool => "tool",
            Self::Action => "action",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "agent" => Some(Self::Agent),
            "tool" => Some(Self::Tool),
            "action" => Some(Self::Action),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct BiometricRule {
    pub id: Uuid,
    pub target_kind: String,
    pub target_key: String,
    pub created_by: Uuid,
    pub created_at: DateTime<Utc>,
}

/// The keys a request can match: always its agent; its tool when it is an
/// MCP tool approval; its action type when it is a coding-agent permission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleKeys {
    pub agent: String,
    pub tool: Option<String>,
    pub action: Option<String>,
}

pub fn rule_keys(row: &HitlRequest) -> RuleKeys {
    let tool = match (row.connector_id, row.tool_name.as_deref()) {
        (Some(connector), Some(name)) => Some(format!("{connector}:{name}")),
        _ => None,
    };
    let action = (row.origin == HitlOrigin::CodingAgent)
        .then(|| {
            row.question
                .get("action")
                .and_then(|a| a.get("type"))
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .flatten();
    RuleKeys {
        agent: row.agent_id.to_string(),
        tool,
        action,
    }
}

/// Whether any rule matches the request.
pub fn requires_biometric(rules: &[BiometricRule], row: &HitlRequest) -> bool {
    let keys = rule_keys(row);
    rules
        .iter()
        .any(|r| match RuleTarget::parse(&r.target_kind) {
            Some(RuleTarget::Agent) => r.target_key == keys.agent,
            Some(RuleTarget::Tool) => keys.tool.as_deref() == Some(r.target_key.as_str()),
            Some(RuleTarget::Action) => keys.action.as_deref() == Some(r.target_key.as_str()),
            None => false,
        })
}

pub async fn list(pool: &PgPool) -> Result<Vec<BiometricRule>, HitlError> {
    let rows = sqlx::query_as(
        "SELECT id, target_kind, target_key, created_by, created_at
           FROM hitl_biometric_rules ORDER BY created_at",
    )
    .fetch_all(pool)
    .await?;
    Ok(rows)
}

/// Idempotent: the same target twice returns the existing rule.
pub async fn upsert(
    pool: &PgPool,
    target: RuleTarget,
    target_key: &str,
    created_by: Uuid,
) -> Result<BiometricRule, HitlError> {
    let row = sqlx::query_as(
        "INSERT INTO hitl_biometric_rules (target_kind, target_key, created_by)
         VALUES ($1, $2, $3)
         ON CONFLICT (target_kind, target_key) DO UPDATE SET target_key = EXCLUDED.target_key
         RETURNING id, target_kind, target_key, created_by, created_at",
    )
    .bind(target.as_str())
    .bind(target_key)
    .bind(created_by)
    .fetch_one(pool)
    .await?;
    Ok(row)
}

/// Returns whether a rule was removed.
pub async fn delete(pool: &PgPool, id: Uuid) -> Result<bool, HitlError> {
    let done = sqlx::query("DELETE FROM hitl_biometric_rules WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HitlKind, HitlStatus, ResumeStatus};
    use serde_json::json;

    fn row(origin: HitlOrigin, question: Value) -> HitlRequest {
        HitlRequest {
            id: Uuid::new_v4(),
            kind: HitlKind::ToolApproval,
            origin,
            status: HitlStatus::Pending,
            resume_status: ResumeStatus::NotStarted,
            agent_id: Uuid::parse_str("22222222-2222-4222-8222-222222222222").unwrap(),
            owner_user_id: Uuid::new_v4(),
            resolved_by: None,
            task_id: None,
            context_id: Some("ctx".into()),
            chat_session_id: None,
            maf_execution_id: None,
            maf_step_index: None,
            connector_id: Some(Uuid::parse_str("44444444-4444-4444-8444-444444444444").unwrap()),
            tool_name: Some("send_wire_transfer".into()),
            arguments_hash: None,
            consumed_at: None,
            question,
            human_response: None,
            resume_state: json!({}),
            resume_claimed_at: None,
            resume_dispatch_attempts: 0,
            resume_last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            expires_at: None,
            resolved_at: None,
        }
    }

    fn rule(kind: &str, key: &str) -> BiometricRule {
        BiometricRule {
            id: Uuid::new_v4(),
            target_kind: kind.into(),
            target_key: key.into(),
            created_by: Uuid::new_v4(),
            created_at: Utc::now(),
        }
    }

    #[test]
    fn keys_name_the_agent_the_mcp_tool_and_the_coding_action() {
        let mcp = row(
            HitlOrigin::McpTool,
            json!({"tool_name": "send_wire_transfer"}),
        );
        assert_eq!(
            rule_keys(&mcp),
            RuleKeys {
                agent: "22222222-2222-4222-8222-222222222222".into(),
                tool: Some("44444444-4444-4444-8444-444444444444:send_wire_transfer".into()),
                action: None,
            }
        );
        let mut coding = row(
            HitlOrigin::CodingAgent,
            json!({"action": {"type": "command", "command": "rm -rf /"}}),
        );
        coding.connector_id = None;
        coding.tool_name = None;
        assert_eq!(rule_keys(&coding).action.as_deref(), Some("command"));
        assert_eq!(rule_keys(&coding).tool, None);
    }

    #[test]
    fn any_matching_rule_requires_biometric() {
        let mcp = row(HitlOrigin::McpTool, json!({}));
        assert!(!requires_biometric(&[], &mcp));
        assert!(!requires_biometric(&[rule("agent", "other")], &mcp));
        assert!(requires_biometric(
            &[rule("agent", "22222222-2222-4222-8222-222222222222")],
            &mcp
        ));
        assert!(requires_biometric(
            &[rule(
                "tool",
                "44444444-4444-4444-8444-444444444444:send_wire_transfer"
            )],
            &mcp
        ));
        assert!(!requires_biometric(&[rule("action", "command")], &mcp));
        assert!(!requires_biometric(&[rule("nonsense", "x")], &mcp));
    }
}
