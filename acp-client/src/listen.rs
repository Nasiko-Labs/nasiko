//! Listening: reading a session's activity with no prompt in flight
//! ([`AcpConnection::listen`](crate::AcpConnection::listen)).
//!
//! An agent can keep working after it answered a prompt: a subagent it launched in the background
//! goes on with its task, asks for permissions and reports, and the agent may then act on its own
//! (Claude Code starts a cycle of its own on the root session when a background subagent ends). A
//! listener reads that activity as a turn reads its own, with nothing to end it but the caller, a
//! prompt that takes the connection over, or the connection closing.

use crate::reader::{Read, Reader};
use crate::turn::{Arrival, SessionEvent};

/// One event of a listen.
#[derive(Debug)]
pub enum ListenEvent {
    /// The root session's or a subagent's activity, as a turn reports it
    /// ([`TurnStream::recv_with_subagents`](crate::TurnStream::recv_with_subagents)): never one of
    /// the turn-ending [`TurnEvent`](crate::TurnEvent)s, since no prompt is answered here. The
    /// agent acting on the root session unprompted arrives as the root's
    /// [`TurnEvent::Update`](crate::TurnEvent::Update)s, each with the `_meta` the agent sent.
    Session(SessionEvent),
    /// A prompt or another listener took the connection over: the listen ends here, and what the
    /// agent sends from now on is the new reader's (the subagents read here included).
    Yielded,
    /// The connection closed: the listen ends.
    Closed,
}

impl ListenEvent {
    /// True for the events that end the listen (`Yielded`, `Closed`).
    pub fn is_terminal(&self) -> bool {
        matches!(self, ListenEvent::Yielded | ListenEvent::Closed)
    }
}

/// The stream of a listen. Read with [`ListenStream::recv`] until a terminal event, or drop it to
/// stop listening: what it did not read is left for the connection's next reader (a command list
/// derived from an update it returned included).
pub struct ListenStream {
    reader: Reader,
}

impl ListenStream {
    pub(crate) fn new(reader: Reader) -> Self {
        Self { reader }
    }

    /// Await the next event of the listen, its subagents' included, in the order the agent sent
    /// them; `None` once a terminal event was returned. Cancel-safe. Held updates come as any
    /// other: tell them apart with [`recv_with_arrival`](Self::recv_with_arrival).
    pub async fn recv(&mut self) -> Option<ListenEvent> {
        self.recv_with_arrival().await.map(|(event, _)| event)
    }

    /// [`recv`](Self::recv), with when each event's update came: [`Arrival::Held`] for what was
    /// waiting unread when the listen began, or state a `session/load` restored. Terminal events
    /// are live. Cancel-safe.
    pub async fn recv_with_arrival(&mut self) -> Option<(ListenEvent, Arrival)> {
        match self.reader.next().await? {
            Read::Event(event, arrival) => Some((ListenEvent::Session(event), arrival)),
            Read::Yielded => Some((ListenEvent::Yielded, Arrival::Live)),
            Read::Closed => Some((ListenEvent::Closed, Arrival::Live)),
            Read::Answered(_) => {
                unreachable!(
                    "a prompt's answer names the turn that sent it, and a listener is no turn"
                )
            }
        }
    }
}
