//! Telling a person about a security-relevant change to their own account.
//!
//! A handler that makes such a change (pairing a phone that can approve as the
//! person) records a notice through this seam, inside the transaction that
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

#[async_trait]
pub trait AccountNotices: Send + Sync {
    /// Records the notice on `tx`, the transaction that pairs the device. An
    /// error fails the pairing: a phone is not paired silently.
    async fn device_paired(
        &self,
        tx: &mut sqlx::PgConnection,
        paired: &DevicePaired,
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
}
