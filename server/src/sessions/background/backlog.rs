//! What waited for a harness session's next connection: subagents still at work when the last
//! connection went (`carried`), and what the agent sent while no client was attached.
//!
//! The agent announced each subagent once, on the connection that saw it start, and the client
//! drops a session it does not know; so the next turn finds the subagents that may still be at work
//! before it connects, and names them for its permission path ([`find_carried_subagents`]): a
//! request one of them left waiting is handed to the new connection first, even before it is open.
//! The connection adopts them right after it connects, before anything reads it
//! ([`adopt_carried_subagents`]). What
//! the shim kept for it, and the agent sent before the prompt, reaches that connection's first
//! reader; read first ([`drain_backlog`]), so none of it lands in the new turn's reply: the root's
//! text and calls become a message of their own (`origin: "backlog"`), saved just before the new
//! message, and the carried subagents' news goes to the replies that launched them.

use agent_client_protocol::v1::schema::SessionUpdate;
use futures::FutureExt;
use nasiko_acp_client::{
    AcpConnection, Arrival, ListenEvent, ListenStream, SessionEvent, SessionId, TurnEvent,
};
use sqlx::PgPool;

use super::carried::{CarriedSubagents, write_lost};
use super::cycle::Cycles;
use super::end::{RootNews, RootRule};
use crate::coding::lifecycle::TurnLease;
use crate::coding::subagents::TurnSubagents;
use crate::coding::turn::{CodingTurnEvent, CycleOrigin};
use crate::sessions::model::SessionRow;
use crate::sessions::process::{HarnessProcess, recorded_process};

/// Before connecting: the subagents that may still be at work (`carried`) in the harness process
/// `session` was last recorded as held by (`sessions::process`), under its ACP session (the row as
/// the turn's lease found it), named in the turn's `directory` with that session as its root, so a
/// permission request one of them left waiting names it however early the shim hands it over.
/// `None` when there are none, or they cannot be read (logged). Once connected, the turn keeps
/// them only if it reached that same process ([`confirm_carried`]).
pub(crate) async fn find_carried_subagents(
    db: &PgPool,
    session: &SessionRow,
    directory: &TurnSubagents,
) -> Option<CarriedSubagents> {
    let session_id = &session.session_id;
    let root = session.acp_session_id.as_deref()?;
    let process = recorded_process(session)?;
    let carried = match CarriedSubagents::load(db, session_id, &process).await {
        Ok(carried) => carried?,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "background: could not read the subagents a past turn left at work");
            return None;
        }
    };
    directory.set_root(&SessionId::new(root));
    carried.introduce(directory);
    Some(carried)
}

/// Once connected to `reached`: `carried` when it runs there, else nothing, since a subagent lives
/// only in the harness process it started in; and every subagent recorded at work in another
/// process is written ended (`carried::write_lost`).
pub(crate) async fn confirm_carried(
    db: &PgPool,
    lease: &TurnLease,
    carried: Option<CarriedSubagents>,
    reached: Option<&HarnessProcess>,
) -> Option<CarriedSubagents> {
    write_lost(db, lease, reached).await;
    let carried = carried?;
    if Some(carried.process()) == reached {
        return Some(carried);
    }
    tracing::info!(session_id = %lease.session_id, "background: the harness process the past turn's subagents ran in is gone");
    None
}

/// Right after connecting, before anything reads: have `conn` read the `carried` subagents as
/// subagents of `session`'s ACP session, the one the turn goes on with or is about to load.
pub(crate) fn adopt_carried_subagents(
    conn: &AcpConnection,
    session: &SessionRow,
    carried: &CarriedSubagents,
) {
    let Some(root) = session.acp_session_id.as_deref() else {
        return;
    };
    let children = carried.may_still_run();
    tracing::info!(session_id = %session.session_id, subagents = children.len(), "background: adopting the subagents a past turn left at work");
    conn.adopt_subagents(&SessionId::new(root), children);
}

/// What reading a connection's backlog needs.
pub(crate) struct Backlog<'a> {
    pub db: &'a PgPool,
    pub conn: &'a AcpConnection,
    /// The ACP session the turn runs on.
    pub root: &'a SessionId,
    pub lease: &'a TurnLease,
    pub rule: RootRule,
    /// The subagents adopted from earlier turns ([`find_carried_subagents`]).
    pub carried: Option<&'a mut CarriedSubagents>,
    /// The turn's subagent directory, which learns the subagents the backlog names, so a
    /// permission request one of them sends during the turn names it.
    pub directory: &'a TurnSubagents,
    /// The turn's stream, which is told the news of the carried tasks the backlog holds.
    pub out_tx: Option<&'a tokio::sync::mpsc::UnboundedSender<CodingTurnEvent>>,
}

/// After the session is loaded and before the prompt goes out: read what waited for this
/// connection, and save it apart from the turn's reply (see the module docs). Best effort: what
/// cannot be saved is logged.
pub(crate) async fn drain_backlog(backlog: Backlog<'_>) {
    let Backlog {
        db,
        conn,
        root,
        lease,
        rule,
        mut carried,
        directory,
        out_tx,
    } = backlog;
    let mut listen = match conn.listen(root.clone()) {
        Ok(listen) => listen,
        Err(e) => {
            tracing::warn!(session_id = %lease.session_id, error = %e, "background: could not read the connection's backlog");
            return;
        }
    };
    let mut cycles = Cycles::new(carried.as_ref().and_then(|c| c.task_id()));
    let mut saved = Vec::new();
    while let Some(event) = next_waiting(&mut listen).await {
        let (transcript, update) = match event {
            SessionEvent::Root(TurnEvent::Update(update)) => (None, update),
            SessionEvent::Subagent { session_id, update } => (Some(session_id), update),
            // A task an earlier reply launched, which ended (or changed) while no client was
            // attached: that reply's news. Any other is no one's.
            SessionEvent::AsyncTask(task) => {
                if let Some(carried) = carried
                    .as_deref_mut()
                    .filter(|carried| carried.is_task_news(&task.update))
                {
                    carried.observe_task(&task.update);
                    if let Some(out_tx) = out_tx {
                        let _ = out_tx.send(CodingTurnEvent::Task {
                            parent: None,
                            update: task.update,
                        });
                    }
                }
                continue;
            }
            // Its latest list of commands, which the turn would otherwise have recorded.
            SessionEvent::Root(TurnEvent::CommandsAvailable { commands }) => {
                let listed = crate::coding::commands::from_agent(commands);
                crate::coding::commands::record(db, lease, &listed).await;
                continue;
            }
            SessionEvent::Root(_) => continue,
        };
        let transcript = transcript.as_ref().map(|session| session.0.as_ref());
        if let SessionUpdate::SubagentUpdate(announced) = update.as_ref() {
            directory.learn(announced);
        }
        // A call an earlier turn left open, which a carried task stands for, ended meanwhile: the
        // task's end, never the agent's own work.
        let call_end = match (transcript, carried.as_deref_mut()) {
            (None, Some(carried)) => carried.call_ended(&update),
            _ => None,
        };
        if let Some(ended) = call_end {
            if let Some(out_tx) = out_tx {
                let _ = out_tx.send(CodingTurnEvent::Task {
                    parent: None,
                    update: ended,
                });
            }
        } else if let Some(carried) = carried
            .as_deref_mut()
            .filter(|carried| carried.is_news(transcript, &update))
        {
            carried.observe(transcript, &update);
        } else if transcript.is_none() {
            cycles.observe(&update);
            if matches!(
                rule.read(&update),
                RootNews::CycleClosed(_) | RootNews::Idle
            ) {
                saved.extend(cycles.close(CycleOrigin::Backlog));
            }
        }
    }
    drop(listen);
    saved.extend(cycles.close(CycleOrigin::Backlog));
    for message in saved {
        message.persist(db, &lease.session_id).await;
    }
    if let Some(carried) = carried {
        carried.write(db, lease).await;
    }
}

/// The next event already at the connection, whether it waited unread from before (what the shim
/// kept while no client was attached, state the `session/load` restated) or came since the listen
/// began; `None` once there is none. Nothing is waited for: the shim hands a new connection what it
/// kept before anything else, and the load restates the session's state where it is answered, so
/// every held event is at the connection by the time the load has been answered, ahead of any live
/// one ([`Arrival`]). A live one read here came before the prompt too, so it is no more the turn's
/// than a held one, and is read the same way.
async fn next_waiting(listen: &mut ListenStream) -> Option<SessionEvent> {
    match listen.recv_with_arrival().now_or_never() {
        Some(Some((ListenEvent::Session(event), Arrival::Held | Arrival::Live))) => Some(event),
        _ => None,
    }
}
