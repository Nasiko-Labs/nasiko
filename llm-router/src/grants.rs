//! Key grants: a key someone other than the caller has given the caller to use.
//!
//! A host that lets one party hand its own provider key, and the model to run, to another
//! implements [`KeyGrants`]. The gateway asks it before it resolves the caller's own
//! configuration, and a [`GrantAnswer::Granted`] replaces that configuration entirely
//! ([`crate::resolver::resolve_granted`]). [`NoKeyGrants`] grants nothing, which leaves every
//! call as it was.

use async_trait::async_trait;
use uuid::Uuid;

use crate::error::GatewayError;

/// Ids of a grant and the stored key behind it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyGrantRef {
    pub grant_id: Uuid,
    pub key_id: Uuid,
}

/// A key someone other than the caller has given the caller to use, with the model to run.
pub struct KeyGrant {
    pub reference: KeyGrantRef,
    /// A built-in provider label.
    pub provider: String,
    /// Already chosen from the grant's list.
    pub model: String,
    pub api_key: String,
    /// An opaque id for the person, sent to the provider.
    pub end_user: String,
    /// Written as-is under `metadata.grant` on every usage row of the call. The gateway does
    /// not read it.
    pub record: serde_json::Value,
}

// Written by hand so the key never reaches a log line. Destructured in full, so a new field
// cannot be added without deciding here whether it prints.
impl std::fmt::Debug for KeyGrant {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            reference,
            provider,
            model,
            api_key: _,
            end_user,
            record,
        } = self;
        f.debug_struct("KeyGrant")
            .field("reference", reference)
            .field("provider", provider)
            .field("model", model)
            .field("api_key", &"<redacted>")
            .field("end_user", end_user)
            .field("record", record)
            .finish()
    }
}

/// Provider and model a grant would run with no hints. No key material.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantSummary {
    pub provider: String,
    pub model: String,
}

/// Why a grant cannot serve.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRefusal {
    pub code: &'static str,
    /// Whose grant refuses: `"agent"` (the calling agent's) or `"caller"` (the billed person's).
    pub on: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallKind {
    Model,
    TokenCount,
}

#[derive(Debug, Clone, Copy)]
pub struct GrantRequest<'a> {
    pub agent_id: Uuid,
    /// `None`: the token names no owner.
    pub billed_user: Option<Uuid>,
    pub flow_id: Option<&'a str>,
    pub kind: CallKind,
    pub provider_hint: Option<&'a str>,
    pub model_hint: Option<&'a str>,
}

#[derive(Debug)]
pub enum GrantAnswer {
    NotGranted,
    Granted(KeyGrant),
    Refused(GrantRefusal),
}

#[derive(Debug)]
pub enum GrantOutlook {
    NotGranted,
    Granted(GrantSummary),
    Refused(GrantRefusal),
}

/// Who decides the model for a person's calls to an agent, and what they may pick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrantChoices {
    /// No grant covers the calls: there is nothing to pick from.
    None,
    /// The person's own cover pays. They may pick one of `models`; `default` runs with no pick.
    Open {
        models: Vec<GrantSummary>,
        default: GrantSummary,
    },
    /// The agent's own grant pays and decides the model.
    AgentDecides { model: GrantSummary },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFailure {
    Rejected,
    OutOfCredit,
}

#[async_trait]
pub trait KeyGrants: Send + Sync {
    async fn grant_for(&self, request: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError>;

    /// `model_hint`: the model the person picked for the chat this outlook is for, if any.
    async fn outlook_for(
        &self,
        agent_id: Uuid,
        billed_user: Uuid,
        model_hint: Option<&str>,
    ) -> Result<GrantOutlook, GatewayError>;

    /// `agent_id` is `None` for a chat with no agent chosen yet.
    async fn choices_for(
        &self,
        agent_id: Option<Uuid>,
        billed_user: Uuid,
    ) -> Result<GrantChoices, GatewayError>;

    /// The provider refused the key behind this grant, or its account can no longer pay for calls.
    async fn key_failed(&self, reference: KeyGrantRef, failure: KeyFailure);
}

/// Grants nothing, so every call resolves as it did before grants existed.
pub struct NoKeyGrants;

#[async_trait]
impl KeyGrants for NoKeyGrants {
    async fn grant_for(&self, _request: &GrantRequest<'_>) -> Result<GrantAnswer, GatewayError> {
        Ok(GrantAnswer::NotGranted)
    }

    async fn outlook_for(
        &self,
        _agent_id: Uuid,
        _billed_user: Uuid,
        _model_hint: Option<&str>,
    ) -> Result<GrantOutlook, GatewayError> {
        Ok(GrantOutlook::NotGranted)
    }

    async fn choices_for(
        &self,
        _agent_id: Option<Uuid>,
        _billed_user: Uuid,
    ) -> Result<GrantChoices, GatewayError> {
        Ok(GrantChoices::None)
    }

    async fn key_failed(&self, _reference: KeyGrantRef, _failure: KeyFailure) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_key_grants_offers_no_choices() {
        let user = Uuid::from_u128(1);
        assert_eq!(
            NoKeyGrants.choices_for(None, user).await.unwrap(),
            GrantChoices::None
        );
        assert_eq!(
            NoKeyGrants
                .choices_for(Some(Uuid::from_u128(2)), user)
                .await
                .unwrap(),
            GrantChoices::None
        );
    }

    #[test]
    fn debug_prints_no_key() {
        let key = "sk-grant-SECRET-key-1234";
        let grant = KeyGrant {
            reference: KeyGrantRef {
                grant_id: Uuid::nil(),
                key_id: Uuid::nil(),
            },
            provider: "openai".into(),
            model: "gpt-4.1-mini".into(),
            api_key: key.into(),
            end_user: "person-1".into(),
            record: serde_json::json!({"vk": "vk-1"}),
        };

        let printed = format!("{grant:?}");
        assert!(!printed.contains(key), "{printed}");
        assert!(!format!("{grant:#?}").contains(key));
        // The rest still prints, so a log line about a grant stays useful.
        assert!(printed.contains("gpt-4.1-mini"), "{printed}");
        // The answer that carries it prints through the same impl.
        assert!(!format!("{:?}", GrantAnswer::Granted(grant)).contains(key));
    }
}
