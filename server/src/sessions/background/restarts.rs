//! Whether background work runs in a session's sandbox, and what it holds off: anything that would
//! stop the sandbox or restart its harness, and with it every subagent at work there.
//!
//! [`is_running`] is the one test for it: a background phase holds the session, or a launching
//! reply last recorded a subagent at work in the harness process the session was last recorded
//! as held by (`sessions::process`; a suspend clears that record, and a subagent of any other
//! process is gone with it, `carried::write_lost`). While it holds:
//! - what can wait, waits ([`SandboxRestarts::Deferred`]): a sandbox-token renewal that is only
//!   due (`sessions::token`, which stops the sandbox so the new token lands), a posture that
//!   loosens what the agent asks about, and a harness restart for a changed configuration (its
//!   model, its profile; `sessions::handshake`). Each applies at the next turn that starts with no
//!   background work running, and the turn says so;
//! - a tightening that needs the harness restarted (the agent forced to ask before it acts: a
//!   session mode below `auto`, approvals turned on) is refused ([`refuses_tightening`], `409
//!   background_running`), never deferred: the person is told to stop the background agents first;
//! - what cannot wait is done: a token that cannot be used at all is replaced, since a sandbox on
//!   it works no more.

use sqlx::PgPool;

use super::carried::CarriedSubagents;
use super::is_background;
use crate::sessions::model::{SessionRow, SessionStore};
use crate::sessions::process::recorded_process;

/// Whether what would stop a session's sandbox or restart its harness may run now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxRestarts {
    Allowed,
    /// Background work runs in the harness ([`is_running`]): what would stop it waits for a turn
    /// that starts with none, or, for a tightening, is refused.
    Deferred,
}

impl SandboxRestarts {
    /// What a turn that found `carried` (the subagents that may still be at work in the session's
    /// harness process) allows.
    pub(crate) fn with(carried: Option<&CarriedSubagents>) -> Self {
        if carried.is_some() {
            Self::Deferred
        } else {
            Self::Allowed
        }
    }
}

/// Whether background work runs in `row`'s sandbox (see the module docs).
pub async fn is_running(db: &PgPool, row: &SessionRow) -> sqlx::Result<bool> {
    if is_background(row) && row.lease_is_live() {
        return Ok(true);
    }
    let Some(process) = recorded_process(row) else {
        return Ok(false);
    };
    Ok(CarriedSubagents::load(db, &row.session_id, &process)
        .await?
        .is_some())
}

/// Whether making `row`'s agent ask before it acts is refused now: it needs the harness restarted
/// (its sandbox exists and was not started asking) while background work runs in it.
pub(crate) async fn refuses_tightening(db: &PgPool, row: &SessionRow) -> sqlx::Result<bool> {
    let needs_restart = row.sandbox_ref.is_some() && !row.ask_posture;
    Ok(needs_restart && is_running(db, row).await?)
}

/// Whether turning approvals on for the harness agent `agent_id` is refused now: they force its
/// agent to ask before it acts, and a session of it whose sandbox was not started asking runs
/// background work (see [`refuses_tightening`]). An agent that already asks, or is no harness
/// agent, has nothing to refuse.
pub(crate) async fn refuses_approvals_on(db: &PgPool, agent_id: uuid::Uuid) -> sqlx::Result<bool> {
    let already_on: Option<bool> =
        sqlx::query_scalar("SELECT hitl_enabled FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(db)
            .await?;
    if already_on != Some(false) {
        return Ok(false);
    }
    let sessions = SessionStore::new(db.clone())
        .list_for_agent(agent_id)
        .await?;
    for row in &sessions {
        if refuses_tightening(db, row).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// What a refused tightening tells the person.
pub const TIGHTENING_REFUSED: &str = "background agents are still working in this session, and this change restarts its agent, which would stop them: wait for them to finish, or suspend the session to stop them, then try again";
