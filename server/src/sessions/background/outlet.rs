//! Where a harness turn's events go once the turn has ended.
//!
//! Everything that reports on a harness turn's connection (its driver, the permission delegate,
//! the mode gate, the file and terminal methods) sends into one channel for the connection's life.
//! [`split_at_terminal`] hands what comes up to the turn's terminal event to the turn's stream,
//! and what comes after it to the background phase the turn names (its `Background` notice, sent
//! just before the terminal event), through a [`BackgroundOutlet`].
//!
//! The phase is an A2A task of its own: [`PhaseStream`] registers it among the live tasks under
//! its id (`sessions::live`) the moment the turn names it, before the turn's client can hear of
//! it, and publishes its events as the same coding frames a turn streams
//! (`coding::sse::frames_seeded`, going on from what the turn's stream said of its subagents), to
//! this replica's subscribers and through a capped Redis stream to the others, ending with its
//! terminal `completed` frame. Both keep its recent frames, so `tasks/resubscribe` on the phase's
//! id follows it from any replica, from those frames on, each frame once.
//!
//! Its events are numbered from the seed's `last_seq` (`0` for a phase that follows its turn): a
//! phase taken up again under the same task id (`recovery`) goes on from the highest `seq` its
//! task's frames carry, which its replay stream keeps (`live::replay_stream`), so the numbers
//! clients drop repeats by keep increasing. A phase that gives its session up for another replica
//! ends its stream with no terminal frame (`CodingTurnEvent::BackgroundReleased`).

use std::sync::Arc;

use futures::StreamExt;
use tokio::sync::mpsc;

use crate::coding::approval_guard::ApprovalGuard;
use crate::coding::events::StreamSeed;
use crate::coding::files::SessionFiles;
use crate::coding::mcp_facts::McpCatalog;
use crate::coding::modes::scope::WorkspaceRoots;
use crate::coding::sse::StreamIds;
use crate::coding::turn::CodingTurnEvent;
use crate::sessions::live::{FramePublisher, LiveRegistration, LiveTurn};

/// Where a background phase's events go.
pub(crate) enum BackgroundOutlet {
    /// To this channel, as they are sent (the phase's own tests).
    #[cfg(test)]
    Sink(mpsc::UnboundedSender<CodingTurnEvent>),
    /// Published as the phase's own A2A task.
    Live(Box<PhaseStream>),
}

/// What publishing a phase's events as its own A2A task needs: what a turn's stream is built
/// from, but the task id, which is the phase's.
pub(crate) struct PhaseStream {
    /// The session: the task's A2A context.
    pub context_id: String,
    /// The harness, reported as each tool call's `source.agent`.
    pub agent: String,
    pub files: Option<Arc<dyn SessionFiles>>,
    /// The session's own directories, as the turn's stream has them ([`StreamIds::roots`]).
    pub roots: WorkspaceRoots,
    pub approvals: Option<Arc<ApprovalGuard>>,
    pub mcp: Option<Arc<dyn McpCatalog>>,
    /// Where the frames reach other replicas; `None` keeps them to this one.
    pub redis: Option<redis::Client>,
}

impl BackgroundOutlet {
    /// An outlet that publishes the phase's events as its own A2A task.
    pub(crate) fn live(stream: PhaseStream) -> Self {
        Self::Live(Box::new(stream))
    }

    /// An outlet whose events go to `sink`.
    #[cfg(test)]
    pub(crate) fn to(sink: mpsc::UnboundedSender<CodingTurnEvent>) -> Self {
        Self::Sink(sink)
    }

    /// Open the stream of the phase `task_id`, starting from `seed`: where its events go from now
    /// on.
    pub(crate) fn open(
        self,
        task_id: &str,
        seed: StreamSeed,
    ) -> mpsc::UnboundedSender<CodingTurnEvent> {
        match self {
            #[cfg(test)]
            Self::Sink(sink) => {
                let _ = sink.send(CodingTurnEvent::Background {
                    task_id: task_id.to_owned(),
                    seed: Box::new(seed),
                });
                sink
            }
            Self::Live(stream) => stream.publish(task_id, seed),
        }
    }
}

impl PhaseStream {
    /// Register the phase `task_id` among the live tasks, at once, keeping its recent frames for
    /// late subscribers, and publish what is sent to the returned sender as its frames, from
    /// `seed`, until its terminal one; the phase stays registered until then.
    fn publish(self, task_id: &str, seed: StreamSeed) -> mpsc::UnboundedSender<CodingTurnEvent> {
        let registration = LiveTurn::register_replaying(task_id);
        let remote = self
            .redis
            .as_ref()
            .map(|client| FramePublisher::spawn_replayed(client, task_id));
        let ids = StreamIds {
            task_id: task_id.to_owned(),
            context_id: self.context_id,
            agent: self.agent,
            files: self.files,
            roots: self.roots,
            approvals: self.approvals,
            mcp: self.mcp,
        };
        let (events_tx, events) = mpsc::unbounded_channel();
        tokio::spawn(pump(events, ids, seed, registration, remote));
        events_tx
    }
}

/// Publish the phase's frames to this replica's subscribers and, through `remote`, the others'.
/// The registration goes once the terminal frame is out.
async fn pump(
    events: mpsc::UnboundedReceiver<CodingTurnEvent>,
    ids: StreamIds,
    seed: StreamSeed,
    registration: Arc<LiveRegistration>,
    remote: Option<FramePublisher>,
) {
    let frames = crate::coding::sse::frames_seeded(events, ids, seed);
    futures::pin_mut!(frames);
    while let Some(frame) = frames.next().await {
        registration.publish(frame.clone());
        if let Some(remote) = &remote {
            remote.publish(frame).await;
        }
    }
    drop(registration);
}

/// Split a harness turn's events at its terminal one: up to and including it, the turn's stream
/// (returned); after it, the stream of the background phase the turn names, opened on `outlet`
/// from the seed its `Background` notice carries. With no phase, what comes after the turn's end
/// is dropped. Ends when every sender into `events` is gone, or nothing reads what it forwards.
pub(crate) fn split_at_terminal(
    mut events: mpsc::UnboundedReceiver<CodingTurnEvent>,
    outlet: BackgroundOutlet,
) -> mpsc::UnboundedReceiver<CodingTurnEvent> {
    let (turn_tx, turn_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut outlet = Some(outlet);
        let mut phase = None;
        while let Some(mut event) = events.recv().await {
            let terminal = event.is_terminal();
            if let CodingTurnEvent::Background { task_id, seed } = &mut event
                && let Some(outlet) = outlet.take()
            {
                phase = Some(outlet.open(task_id, *std::mem::take(seed)));
            }
            if turn_tx.send(event).is_err() {
                return;
            }
            if terminal {
                break;
            }
        }
        drop(turn_tx);
        while let Some(event) = events.recv().await {
            if let Some(phase) = &phase
                && phase.send(event).is_err()
            {
                return;
            }
        }
    });
    turn_rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use nasiko_acp_client::{StopReason, TurnEvent};

    #[tokio::test]
    async fn the_turn_gets_its_events_to_its_end_and_the_outlet_the_rest() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (sink, mut outlet_events) = mpsc::unbounded_channel();
        let mut turn = split_at_terminal(rx, BackgroundOutlet::to(sink));
        tx.send(CodingTurnEvent::Background {
            task_id: "bg-1".into(),
            seed: Box::default(),
        })
        .unwrap();
        tx.send(CodingTurnEvent::Turn(TurnEvent::Finished(
            StopReason::EndTurn,
        )))
        .unwrap();
        tx.send(CodingTurnEvent::Canceled).unwrap();
        drop(tx);

        assert!(matches!(
            turn.recv().await,
            Some(CodingTurnEvent::Background { .. })
        ));
        assert!(matches!(
            turn.recv().await,
            Some(CodingTurnEvent::Turn(TurnEvent::Finished(_)))
        ));
        assert!(turn.recv().await.is_none(), "the turn's stream ends there");
        assert!(matches!(
            outlet_events.recv().await,
            Some(CodingTurnEvent::Background { task_id, .. }) if task_id == "bg-1"
        ));
        assert!(matches!(
            outlet_events.recv().await,
            Some(CodingTurnEvent::Canceled)
        ));
        assert!(outlet_events.recv().await.is_none());
    }

    fn live_outlet() -> BackgroundOutlet {
        BackgroundOutlet::live(PhaseStream {
            context_id: "ses-outlet".into(),
            agent: "claude-code".into(),
            files: None,
            roots: WorkspaceRoots::default(),
            approvals: Some(ApprovalGuard::new()),
            mcp: None,
            redis: None,
        })
    }

    /// The phase is among the live tasks before its turn's terminal event reaches the turn's
    /// stream; a subscriber gets its frames to its terminal one, and the phase is gone after it.
    #[tokio::test]
    async fn a_phase_is_a_live_task_from_its_turns_end_until_its_own() {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut turn = split_at_terminal(rx, live_outlet());
        tx.send(CodingTurnEvent::Background {
            task_id: "bg-outlet-1".into(),
            seed: Box::default(),
        })
        .unwrap();
        tx.send(CodingTurnEvent::Turn(TurnEvent::Finished(
            StopReason::EndTurn,
        )))
        .unwrap();
        assert!(matches!(
            turn.recv().await,
            Some(CodingTurnEvent::Background { .. })
        ));
        let mut frames = LiveTurn::get("bg-outlet-1")
            .expect("registered when the turn named it")
            .subscribe();
        assert!(matches!(
            turn.recv().await,
            Some(CodingTurnEvent::Turn(TurnEvent::Finished(_)))
        ));

        let update: agent_client_protocol::v1::schema::SessionUpdate =
            serde_json::from_value(serde_json::json!({
                "sessionUpdate": "subagent_update", "sessionId": "child",
                "state": { "state": "idle", "stopReason": "end_turn" }
            }))
            .unwrap();
        tx.send(CodingTurnEvent::Turn(TurnEvent::Update(Box::new(update))))
            .unwrap();
        tx.send(CodingTurnEvent::BackgroundEnded {
            reason: crate::coding::turn::BackgroundEnd::Done,
        })
        .unwrap();
        let mut seen = Vec::new();
        while let Ok(frame) = frames.recv().await {
            seen.push(serde_json::from_str::<serde_json::Value>(&frame).unwrap());
        }
        let last = seen.last().expect("frames came");
        assert_eq!(last["statusUpdate"]["taskId"], "bg-outlet-1");
        assert_eq!(
            last["statusUpdate"]["status"]["state"],
            "TASK_STATE_COMPLETED"
        );
        assert_eq!(
            last["statusUpdate"]["metadata"]["background_ended"]["reason"],
            "done"
        );
        assert!(seen.iter().any(|frame| {
            frame.pointer("/statusUpdate/status/message/parts/0/data/seq") == Some(&1.into())
        }));
        assert!(LiveTurn::get("bg-outlet-1").is_none(), "gone after its end");
    }

    /// A phase taken up again numbers its events on from the `seq` its stream got to; one that
    /// gives its session up for another replica ends its stream with no terminal frame, so a
    /// follower reads on where it is taken up.
    #[tokio::test]
    async fn a_phase_numbers_on_from_its_seed_and_a_released_one_ends_with_no_terminal_frame() {
        let mut frames = {
            let open = live_outlet().open(
                "bg-outlet-2",
                StreamSeed {
                    last_seq: 41,
                    ..StreamSeed::default()
                },
            );
            let frames = LiveTurn::get("bg-outlet-2")
                .expect("registered as it opens")
                .subscribe();
            let update: agent_client_protocol::v1::schema::SessionUpdate =
                serde_json::from_value(serde_json::json!({
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "still at it" }
                }))
                .unwrap();
            open.send(CodingTurnEvent::Turn(TurnEvent::Update(Box::new(update))))
                .unwrap();
            open.send(CodingTurnEvent::BackgroundReleased).unwrap();
            frames
        };
        let mut seen = Vec::new();
        while let Ok(frame) = frames.recv().await {
            seen.push(serde_json::from_str::<serde_json::Value>(&frame).unwrap());
        }
        let seqs: Vec<u64> = seen
            .iter()
            .filter_map(|frame| frame.pointer("/statusUpdate/status/message/parts"))
            .filter_map(serde_json::Value::as_array)
            .flatten()
            .filter_map(|part| {
                part.pointer("/data/seq")
                    .and_then(serde_json::Value::as_u64)
            })
            .collect();
        assert_eq!(seqs.first(), Some(&42), "numbered on: {seen:?}");
        assert!(
            seen.iter()
                .all(|frame| !crate::sessions::live::is_terminal_frame(&frame.to_string())),
            "no terminal frame: {seen:?}"
        );
        assert!(LiveTurn::get("bg-outlet-2").is_none(), "gone as it let go");
    }
}
