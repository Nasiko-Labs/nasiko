//! The reply that launched a background phase keeps its subagents' work: its
//! `metadata.coding_agent.subagents` is rewritten as they change, at most every
//! [`REWRITE_EVERY`], and once more when the phase ends, with why it ended
//! (`metadata.coding_agent.background_ended`), or when it gives its session up for another
//! replica to take it up again, with what it left (`metadata.coding_agent.background_released`).

use std::collections::HashMap;
use std::time::Duration;

use sqlx::PgPool;
use tokio::time::Instant;
use uuid::Uuid;

use crate::coding::lifecycle::TurnLease;
use crate::coding::subagents::SubagentRecorder;
use crate::coding::turn::subagents_metadata;

/// The shortest time between two rewrites of a launching reply while its subagents work.
pub(crate) const REWRITE_EVERY: Duration = Duration::from_secs(5);

/// The launching reply's row, and when it is due a rewrite.
pub(crate) struct LaunchedReply {
    /// Its `chat_messages` id; `None` when it could not be saved, and nothing is rewritten.
    pub message_id: Option<Uuid>,
    /// Where in its text each subagent its turn announced started (`reply::ReplyText`).
    pub places: HashMap<String, usize>,
}

/// A [`LaunchedReply`] as a phase rewrites it.
pub(super) struct Snapshot {
    reply: LaunchedReply,
    /// A change not yet written.
    dirty: bool,
    written_at: Option<Instant>,
}

impl Snapshot {
    pub(super) fn of(reply: LaunchedReply) -> Self {
        Self {
            reply,
            dirty: false,
            written_at: None,
        }
    }

    /// What a reply the phase keeps says of a subagent changed.
    pub(super) fn changed(&mut self) {
        self.dirty = true;
    }

    /// When the change not yet written may be: at once, or [`REWRITE_EVERY`] after the last write.
    pub(super) fn due_at(&self) -> Option<Instant> {
        if !self.dirty {
            return None;
        }
        Some(
            self.written_at
                .map_or_else(Instant::now, |at| at + REWRITE_EVERY),
        )
    }

    /// Rewrite the reply's subagents as they stand, for the phase holding `lease`. Best effort: a
    /// failed write is logged, and the next change or the phase's end writes again.
    pub(super) async fn write(
        &mut self,
        db: &PgPool,
        lease: &TurnLease,
        subagents: &SubagentRecorder,
    ) {
        self.dirty = false;
        self.written_at = Some(Instant::now());
        let Some(id) = self.reply.message_id else {
            return;
        };
        let kept = subagents_metadata(subagents.snapshot(&self.reply.places));
        if let Err(e) = rewrite_subagents(db, lease, id, &kept).await {
            tracing::warn!(message_id = %id, error = %e, "background: launching reply not rewritten");
        }
    }

    /// The last rewrite, when the phase ended: its subagents as they stand, and how it ended
    /// (`background_ended`).
    pub(super) async fn write_end(
        &mut self,
        db: &PgPool,
        lease: &TurnLease,
        subagents: &SubagentRecorder,
        ended: &serde_json::Value,
    ) {
        self.dirty = false;
        let Some(id) = self.reply.message_id else {
            return;
        };
        let kept = subagents_metadata(subagents.snapshot(&self.reply.places));
        let ended = Recorded::Ended(ended);
        if let Err(e) = rewrite_recording(db, lease, id, &kept, &ended).await {
            tracing::warn!(message_id = %id, error = %e, "background: launching reply not rewritten at its end");
        }
    }

    /// The last rewrite of a phase that gave its session up for another replica to take it up
    /// again (`release`): its subagents as they stand, and what it left (`background_released`),
    /// but no end: the work goes on.
    pub(super) async fn write_released(
        &mut self,
        db: &PgPool,
        lease: &TurnLease,
        subagents: &SubagentRecorder,
        released: &serde_json::Value,
    ) {
        self.dirty = false;
        let Some(id) = self.reply.message_id else {
            return;
        };
        let kept = subagents_metadata(subagents.snapshot(&self.reply.places));
        let released = Recorded::Released(released);
        if let Err(e) = rewrite_recording(db, lease, id, &kept, &released).await {
            tracing::warn!(message_id = %id, error = %e, "background: launching reply not rewritten as the phase let go");
        }
    }
}

/// What a phase records on its launching reply as it stops listening.
enum Recorded<'a> {
    /// It ended (`background_ended`).
    Ended(&'a serde_json::Value),
    /// It gave its session up for another replica to take it up again (`background_released`).
    Released(&'a serde_json::Value),
}

impl Recorded<'_> {
    /// Where in the reply's metadata it goes, and what.
    fn at(&self) -> (&'static [&'static str], &serde_json::Value) {
        match self {
            Self::Ended(ended) => (&["coding_agent", "background_ended"], ended),
            Self::Released(released) => (&["coding_agent", "background_released"], released),
        }
    }
}

impl Snapshot {
    /// Record on the launching reply that its phase ended, when the phase lost the session (to a
    /// suspend, a delete, a lapsed lease) and may write nothing fenced: only `background_ended`,
    /// and only when nothing recorded an end, so `tasks/get` says what its stream said.
    pub(super) async fn record_lost_end(&self, db: &PgPool, ended: &serde_json::Value) {
        let Some(id) = self.reply.message_id else {
            return;
        };
        let recorded = sqlx::query(
            "UPDATE chat_messages \
             SET metadata = jsonb_set(metadata, '{coding_agent,background_ended}', $2) \
             WHERE id = $1 AND metadata ? 'coding_agent' \
               AND metadata #> '{coding_agent,background_ended}' IS NULL",
        )
        .bind(id)
        .bind(sqlx::types::Json(ended))
        .execute(db)
        .await;
        if let Err(e) = recorded {
            tracing::warn!(message_id = %id, error = %e, "background: a lost phase's end was not recorded");
        }
    }
}

/// Replace a reply's `coding_agent.subagents`, for the turn or phase holding `lease`: a writer
/// that lost the session (to a suspend, a delete, a takeover) writes nothing.
pub(super) async fn rewrite_subagents(
    db: &PgPool,
    lease: &TurnLease,
    message_id: Uuid,
    subagents: &serde_json::Value,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE chat_messages \
         SET metadata = jsonb_set(metadata, '{coding_agent,subagents}', $2) \
         WHERE id = $1 AND metadata ? 'coding_agent' \
           AND EXISTS (SELECT 1 FROM chat_sessions s WHERE s.session_id = chat_messages.session_id \
                       AND s.turn_owner = $3 AND s.turn_fence = $4)",
    )
    .bind(message_id)
    .bind(sqlx::types::Json(subagents))
    .bind(&lease.owner)
    .bind(lease.fence)
    .execute(db)
    .await
    .map(drop)
}

/// Replace a reply's `coding_agent.subagents` and record how its background phase stopped
/// listening (`recorded`), for the phase holding `lease`.
async fn rewrite_recording(
    db: &PgPool,
    lease: &TurnLease,
    message_id: Uuid,
    subagents: &serde_json::Value,
    recorded: &Recorded<'_>,
) -> sqlx::Result<()> {
    let (path, value) = recorded.at();
    sqlx::query(
        "UPDATE chat_messages \
         SET metadata = jsonb_set(jsonb_set(metadata, '{coding_agent,subagents}', $2), $6, $3) \
         WHERE id = $1 AND metadata ? 'coding_agent' \
           AND EXISTS (SELECT 1 FROM chat_sessions s WHERE s.session_id = chat_messages.session_id \
                       AND s.turn_owner = $4 AND s.turn_fence = $5)",
    )
    .bind(message_id)
    .bind(sqlx::types::Json(subagents))
    .bind(sqlx::types::Json(value))
    .bind(&lease.owner)
    .bind(lease.fence)
    .bind(path)
    .execute(db)
    .await
    .map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot() -> Snapshot {
        Snapshot::of(LaunchedReply {
            message_id: Some(Uuid::new_v4()),
            places: HashMap::new(),
        })
    }

    #[test]
    fn a_change_is_due_at_once_then_no_sooner_than_the_rewrite_interval() {
        let mut snapshot = snapshot();
        assert_eq!(snapshot.due_at(), None, "nothing changed");
        snapshot.changed();
        assert!(snapshot.due_at().is_some_and(|at| at <= Instant::now()));
        let written = Instant::now();
        snapshot.written_at = Some(written);
        snapshot.dirty = true;
        assert_eq!(snapshot.due_at(), Some(written + REWRITE_EVERY));
    }
}
