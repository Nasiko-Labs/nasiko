//! Live step lanes of a queued MAF run, across replicas.
//!
//! A chat turn's `run_dynamic_workflow` queues its run on the MAF stream like any other workflow;
//! whichever replica's worker takes it publishes the run's [`StepEvent`]s on one Redis pub/sub
//! channel per execution ([`channel`]), then a final [`LaneMessage::Done`]. The chat side
//! subscribes before it queues the job, so nothing published after the `XADD` is missed.
//!
//! Best effort and DB-free: a lost message only makes a lane lag. The execution row stays the
//! durable record (status, `step_results`, output), read once when the run ends.

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::progress::StepEvent;

/// Field a job carries on the MAF stream when its steps should be published as lanes.
pub const JOB_FIELD: &str = "lanes";

/// The pub/sub channel an execution's lane messages go to.
pub fn channel(execution_id: Uuid) -> String {
    format!("nasiko:maf:{execution_id}:lanes")
}

/// One message on an execution's lane channel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LaneMessage {
    Step {
        event: StepEvent,
    },
    /// The worker recorded the run's outcome (or gave the job up): read the row.
    Done,
}

impl LaneMessage {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(raw: &str) -> Option<Self> {
        serde_json::from_str(raw).ok()
    }
}

/// Publishes `msg` on the execution's channel; a Redis error is logged, never fatal to the run.
pub async fn publish(
    conn: &mut redis::aio::MultiplexedConnection,
    execution_id: Uuid,
    msg: &LaneMessage,
) {
    let sent: redis::RedisResult<i64> = redis::cmd("PUBLISH")
        .arg(channel(execution_id))
        .arg(msg.encode())
        .query_async(conn)
        .await;
    if let Err(e) = sent {
        tracing::debug!(%execution_id, error = %e, "MAF lanes: publish failed");
    }
}

/// A step sink whose events are published on the execution's channel by a forwarder task. Drop
/// the sender, then await the handle, to flush every event before [`LaneMessage::Done`].
pub fn forwarder(
    conn: redis::aio::MultiplexedConnection,
    execution_id: Uuid,
) -> (super::progress::StepProgress, tokio::task::JoinHandle<()>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<StepEvent>();
    let handle = tokio::spawn(async move {
        let mut conn = conn;
        while let Some(event) = rx.recv().await {
            publish(&mut conn, execution_id, &LaneMessage::Step { event }).await;
        }
    });
    (tx, handle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::maf::progress::{StepStatus, finished};

    #[test]
    fn messages_round_trip() {
        let step = LaneMessage::Step {
            event: finished(2, "a", StepStatus::Success, 5, 1, 2, 3),
        };
        assert_eq!(LaneMessage::decode(&step.encode()), Some(step));
        assert_eq!(
            LaneMessage::decode(&LaneMessage::Done.encode()),
            Some(LaneMessage::Done)
        );
        assert_eq!(LaneMessage::decode("nope"), None);
    }

    #[test]
    fn channel_is_per_execution() {
        let id = Uuid::nil();
        assert_eq!(channel(id), format!("nasiko:maf:{id}:lanes"));
    }
}
