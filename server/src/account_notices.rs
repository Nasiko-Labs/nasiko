//! Telling a person about a security-relevant change to their own account.
//!
//! A handler that makes such a change (pairing a phone that can approve as the
//! person, or a phone replacing a model provider's API key) records a notice
//! through this seam, inside the transaction that
//! makes the change, so there is never a change without its notice. What then
//! reaches the person, and how, is the distribution's business: the
//! open-source wiring is [`NoAccountNotices`], which records nothing, because
//! this server has no way to send mail. A distribution that can deliver
//! replaces it on [`crate::state::AppState`] at its composition root.

use async_trait::async_trait;
use uuid::Uuid;

/// A device was paired to `user_id` and can now answer and approve as them.
#[derive(Debug, Clone)]
pub struct DevicePaired {
    pub user_id: Uuid,
    pub device_id: Uuid,
    /// As the person confirmed it. Free text they or the phone chose: whoever
    /// shows it treats it as plain text.
    pub device_name: String,
    pub platform: String,
}

/// A paired phone replaced the API key of a custom model provider
/// (`POST /api/custom-providers/{id}/key`). Whoever holds a still-paired phone
/// could otherwise route every agent's model calls through a key of their own
/// without anybody hearing of it.
#[derive(Debug, Clone)]
pub struct ProviderKeyReplaced {
    /// Whose phone made the change.
    pub user_id: Uuid,
    pub device_id: Uuid,
    /// The phone's name: free text, plain text only (see [`DevicePaired`]).
    pub device_name: String,
    pub platform: String,
    pub provider_id: Uuid,
    /// The provider's display name: free text, plain text only.
    pub provider_name: String,
    /// Who added the provider. Told as well when it is not `user_id` (a
    /// superuser's phone changed someone else's provider).
    pub provider_owner: Uuid,
}

#[async_trait]
pub trait AccountNotices: Send + Sync {
    /// Records the notice on `tx`, the transaction that pairs the device. An
    /// error fails the pairing: a phone is not paired silently.
    async fn device_paired(
        &self,
        tx: &mut sqlx::PgConnection,
        paired: &DevicePaired,
    ) -> Result<(), sqlx::Error>;

    /// Records the notice on `tx`, the transaction that stores the new key. An
    /// error fails the change: a key is not replaced silently. Never given the
    /// key, nor anything derived from it.
    async fn provider_key_replaced(
        &self,
        tx: &mut sqlx::PgConnection,
        replaced: &ProviderKeyReplaced,
    ) -> Result<(), sqlx::Error>;
}

/// The open-source wiring: nothing is recorded, nobody is told.
pub struct NoAccountNotices;

#[async_trait]
impl AccountNotices for NoAccountNotices {
    async fn device_paired(
        &self,
        _tx: &mut sqlx::PgConnection,
        _paired: &DevicePaired,
    ) -> Result<(), sqlx::Error> {
        Ok(())
    }

    async fn provider_key_replaced(
        &self,
        _tx: &mut sqlx::PgConnection,
        _replaced: &ProviderKeyReplaced,
    ) -> Result<(), sqlx::Error> {
        Ok(())
    }
}
