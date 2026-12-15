//! Push notifications to paired phones (NAS-1839).
//!
//! A phone registers its push address with `PUT /api/devices/push` (`router/devices.rs`). The
//! sweeper (`sweeper.rs`) announces each new HITL request to its owner's phones and, once the
//! request is answered anywhere, tells them to take it down and update the badge. It hands each
//! announcement to the [`PushSender`] seam.
//!
//! The server never talks to Apple or Google itself. Only the app's publisher holds the keys
//! that can reach the app's phones, so a server cannot send on its own: OSS wires [`NoPush`],
//! which turns the sweeper off, and an edition that has a relay to the publisher wires a sender
//! that hands the message on. Without push the app keeps polling, as before.

mod sweeper;
mod text;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use uuid::Uuid;

pub use sweeper::{spawn, sweep};
pub use text::{MAX_BODY_CHARS, notification_text};

/// What one push announces.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushKind {
    /// A new request waits for the person: shown on the lock screen.
    Request,
    /// A request was answered, expired or cancelled: a silent push that removes its
    /// notification and sets the badge.
    Cleared,
}

/// One phone the push goes to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushTarget {
    pub device_id: Uuid,
    /// `apns`, `apns_sandbox` or `fcm`.
    pub service: String,
    pub token: String,
}

/// One announcement, for every phone of one person.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushMessage {
    /// Stable for this request and kind, so a relay that sees it twice sends it once.
    pub id: Uuid,
    pub kind: PushKind,
    /// The HITL request the app opens when the notification is tapped.
    pub request_id: Uuid,
    /// `None` on a [`PushKind::Cleared`] push.
    pub title: Option<String>,
    pub body: Option<String>,
    /// The person's pending requests after this one, for the app icon's badge.
    pub badge: u32,
    pub targets: Vec<PushTarget>,
}

/// Hands a push on toward the phones. Called once per message by one replica (the sweeper runs
/// under a leader lock); an error leaves the request unmarked, so the next tick tries again.
#[async_trait]
pub trait PushSender: Send + Sync {
    /// False turns the sweeper off: nothing to send through.
    fn enabled(&self) -> bool;
    async fn send(&self, db: &PgPool, message: &PushMessage) -> Result<(), sqlx::Error>;
}

/// No relay: the server sends no push.
pub struct NoPush;

#[async_trait]
impl PushSender for NoPush {
    fn enabled(&self) -> bool {
        false
    }

    async fn send(&self, _db: &PgPool, _message: &PushMessage) -> Result<(), sqlx::Error> {
        Ok(())
    }
}

/// A message id derived from the request and the kind: the same pair always gives the same id.
pub fn message_id(request_id: Uuid, kind: PushKind) -> Uuid {
    let name = match kind {
        PushKind::Request => "push.request",
        PushKind::Cleared => "push.cleared",
    };
    Uuid::new_v5(&request_id, name.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_id_is_stable_per_request_and_kind() {
        let request = Uuid::new_v4();
        assert_eq!(
            message_id(request, PushKind::Request),
            message_id(request, PushKind::Request)
        );
        assert_ne!(
            message_id(request, PushKind::Request),
            message_id(request, PushKind::Cleared)
        );
        assert_ne!(
            message_id(request, PushKind::Request),
            message_id(Uuid::new_v4(), PushKind::Request)
        );
    }
}
