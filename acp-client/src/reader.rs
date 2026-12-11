//! The reading side of a connection's [`Inbox`]: what a turn's stream and a listener's stream share.
//! It waits for the inbox to have something for it and turns what it takes into the events a
//! caller reads.

use std::collections::VecDeque;
use std::sync::Arc;

use agent_client_protocol::v1::schema::{SessionId, SessionNotification, StopReason};

use crate::commands::commands_in;
use crate::error::AcpError;
use crate::inbox::{Inbox, ReaderId, Taken};
use crate::modes::current_mode_in;
use crate::turn::{Arrival, SessionEvent, TurnEvent};

/// What a reader reads next.
#[derive(Debug)]
pub(crate) enum Read {
    /// An event of its root session or of one of its subagents, and when its update came.
    Event(SessionEvent, Arrival),
    /// The answer to the turn's prompt: a turn's last read.
    Answered(Result<StopReason, AcpError>),
    /// Another reader took the connection over: a listener's last read.
    Yielded,
    /// The connection closed and nothing is left: the last read.
    Closed,
}

/// One reader of an inbox, reading a root session and its subagents. Dropping it stops it reading;
/// what it did not take waits for the next reader.
pub(crate) struct Reader {
    inbox: Arc<Inbox>,
    id: ReaderId,
    root: SessionId,
    /// The events a live root update read last carries after its `Update`, still to be returned.
    following: VecDeque<SessionEvent>,
    ended: bool,
}

impl Reader {
    /// The reader `id` of `inbox`, reading `root`'s sessions.
    pub(crate) fn new(inbox: Arc<Inbox>, id: ReaderId, root: SessionId) -> Self {
        Self {
            inbox,
            id,
            root,
            following: VecDeque::new(),
            ended: false,
        }
    }

    /// The next read, or `None` once the last one was returned. Cancel-safe: an update is taken
    /// from the inbox and returned in the same poll, and the events that follow it are kept here.
    pub(crate) async fn next(&mut self) -> Option<Read> {
        if let Some(event) = self.following.pop_front() {
            return Some(Read::Event(event, Arrival::Live));
        }
        if self.ended {
            return None;
        }
        let taken = loop {
            // Enabled before the inbox is looked at, so a change in between still wakes it.
            let changed = self.inbox.changed();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.inbox.take(self.id) {
                Some(taken) => break taken,
                None => changed.await,
            }
        };
        let read = match taken {
            Taken::Update { notification, held } => {
                let arrival = if held { Arrival::Held } else { Arrival::Live };
                Read::Event(self.event_of(notification, arrival), arrival)
            }
            Taken::Task { task, held } => {
                let arrival = if held { Arrival::Held } else { Arrival::Live };
                Read::Event(SessionEvent::AsyncTask(*task), arrival)
            }
            Taken::Commands(commands) => Read::Event(
                SessionEvent::Root(TurnEvent::CommandsAvailable { commands }),
                Arrival::Held,
            ),
            Taken::Answered(result) => Read::Answered(result),
            Taken::Displaced => Read::Yielded,
            Taken::Closed => Read::Closed,
        };
        self.ended = !matches!(read, Read::Event(..));
        Some(read)
    }

    /// The event `notification` is to this reader: a subagent's update as it is, tagged with its
    /// session; a root update as an `Update`, followed by the `ModeChanged` or `CommandsAvailable`
    /// it carries when it arrived live (a held one says what is, not what changed: see [`Inbox`]).
    fn event_of(
        &mut self,
        notification: Box<SessionNotification>,
        arrival: Arrival,
    ) -> SessionEvent {
        let SessionNotification {
            session_id, update, ..
        } = *notification;
        if session_id != self.root {
            return SessionEvent::Subagent {
                session_id,
                update: Box::new(update),
            };
        }
        if arrival == Arrival::Live {
            if let Some(mode_id) = current_mode_in(&update) {
                self.following
                    .push_back(SessionEvent::Root(TurnEvent::ModeChanged { mode_id }));
            }
            if let Some(commands) = commands_in(&update) {
                self.following
                    .push_back(SessionEvent::Root(TurnEvent::CommandsAvailable {
                        commands,
                    }));
            }
        }
        SessionEvent::Root(TurnEvent::Update(Box::new(update)))
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        // A command list carried by an update this reader returned, not yet passed on: the root's
        // next reader is given it instead. A mode change needs no such care: the connection keeps
        // the current mode whoever reads.
        let unread_commands = self
            .following
            .drain(..)
            .rev()
            .find_map(|event| match event {
                SessionEvent::Root(TurnEvent::CommandsAvailable { commands }) => Some(commands),
                _ => None,
            });
        if let Some(commands) = unread_commands {
            self.inbox.keep_commands(&self.root, commands);
        }
        self.inbox.release(self.id);
    }
}
