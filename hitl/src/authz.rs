use uuid::Uuid;

use crate::types::HitlRequest;

/// The caller, reduced to exactly what `authorize_hitl_action` needs. Deliberately not
/// `crate::auth::Claims` or `nasiko_auth::Identity` — this crate has no dependency on either
/// (OSS/EE boundary: `oss/hitl` must stay usable from both editions without pulling in a
/// server-specific auth type); the caller builds this from whatever identity type it has.
///
/// It carries no superuser flag: a request is its owner's alone, so nothing here may widen it.
#[derive(Debug, Clone, Copy)]
pub struct HitlIdentity {
    pub user_id: Uuid,
}

/// What the caller is trying to do to a `hitl_requests` row. They authorize identically (§10:
/// "one rule for every kind, not two").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitlAction {
    View,
    Resolve,
    Cancel,
}

impl HitlAction {
    fn as_str(self) -> &'static str {
        match self {
            HitlAction::View => "view",
            HitlAction::Resolve => "resolve",
            HitlAction::Cancel => "cancel",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum HitlAuthzError {
    // `{action:?}` (Debug) rendered the Rust variant's own capitalization ("Resolve") straight
    // into an API-facing error message — `as_str()` instead, matching every other enum-to-response
    // conversion in this codebase (found in review).
    #[error("not authorized to {} this HITL request", action.as_str())]
    Forbidden { action: HitlAction },
}

/// The single choke point for HITL authorization (§10): authorized iff the caller is the
/// request's `owner_user_id`, for every action and every origin. Explicitly **not**
/// agent-access-based — a user with grant-based access to a shared agent must never see or answer
/// a *different* user's paused question on that same agent, including `tool_approval` rows
/// (connector credentials are always the delegating user's own, so the exposure is theirs alone).
///
/// Superusers included: a question is part of its owner's conversation (it quotes the command, the
/// diff or the tool input it asks about), and a superuser sees other users' spend, never their
/// conversations.
pub fn authorize_hitl_action(
    identity: &HitlIdentity,
    request: &HitlRequest,
    action: HitlAction,
) -> Result<(), HitlAuthzError> {
    if identity.user_id == request.owner_user_id {
        Ok(())
    } else {
        Err(HitlAuthzError::Forbidden { action })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HitlKind, HitlOrigin, HitlStatus, ResumeStatus};
    use chrono::Utc;
    use serde_json::Value;

    fn request_owned_by(owner_user_id: Uuid) -> HitlRequest {
        HitlRequest {
            id: Uuid::new_v4(),
            kind: HitlKind::InputRequired,
            origin: HitlOrigin::DirectChat,
            status: HitlStatus::Pending,
            resume_status: ResumeStatus::NotStarted,
            agent_id: Uuid::new_v4(),
            owner_user_id,
            resolved_by: None,
            task_id: Some("task-1".into()),
            context_id: Some("ctx-1".into()),
            chat_session_id: None,
            maf_execution_id: None,
            maf_step_index: None,
            connector_id: None,
            tool_name: None,
            arguments_hash: None,
            consumed_at: None,
            question: Value::Null,
            human_response: None,
            resume_state: Value::Null,
            resume_claimed_at: None,
            resume_dispatch_attempts: 0,
            resume_last_error: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
            expires_at: None,
            resolved_at: None,
        }
    }

    #[test]
    fn owner_is_authorized_for_every_action_on_every_origin() {
        let owner = Uuid::new_v4();
        let identity = HitlIdentity { user_id: owner };
        for origin in [
            HitlOrigin::DirectChat,
            HitlOrigin::McpTool,
            HitlOrigin::CodingAgent,
        ] {
            let mut request = request_owned_by(owner);
            request.origin = origin;
            for action in [HitlAction::View, HitlAction::Resolve, HitlAction::Cancel] {
                assert!(authorize_hitl_action(&identity, &request, action).is_ok());
            }
        }
    }

    /// Nobody but the owner, on any origin: a superuser is a different user here (the identity has
    /// no way to say otherwise), so a coding agent's question and a chat agent's alike stay the
    /// owner's to see, answer and cancel.
    #[test]
    fn anyone_else_is_denied_every_action_on_every_origin() {
        let owner = Uuid::new_v4();
        let other = HitlIdentity {
            user_id: Uuid::new_v4(),
        };
        for origin in [
            HitlOrigin::DirectChat,
            HitlOrigin::McpTool,
            HitlOrigin::CodingAgent,
        ] {
            let mut request = request_owned_by(owner);
            request.origin = origin;
            for action in [HitlAction::View, HitlAction::Resolve, HitlAction::Cancel] {
                assert!(authorize_hitl_action(&other, &request, action).is_err());
            }
        }
    }

    /// The direct regression test for §10's rule: a different user — even one
    /// with agent-level access — must never be authorized for another user's row, on either a
    /// conversational row or a `tool_approval` row (the case v3's now-superseded
    /// `can_manage_agent` split would have gotten wrong).
    #[test]
    fn different_user_is_denied_on_conversational_and_tool_approval_rows() {
        let owner = Uuid::new_v4();
        let other = Uuid::new_v4();
        let identity = HitlIdentity { user_id: other };

        let conversational = request_owned_by(owner);
        assert!(authorize_hitl_action(&identity, &conversational, HitlAction::View).is_err());

        let mut tool_approval = request_owned_by(owner);
        tool_approval.kind = HitlKind::ToolApproval;
        tool_approval.origin = HitlOrigin::McpTool;
        tool_approval.task_id = None;
        assert!(authorize_hitl_action(&identity, &tool_approval, HitlAction::Resolve).is_err());
    }
}
