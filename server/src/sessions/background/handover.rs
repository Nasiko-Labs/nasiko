//! Making a background phase give its session up to a request that needs it: a new message takes
//! the session over (the phase yields, and its subagents go on under the new turn, whose own
//! background phase carries them), a suspend or a delete preempts it (the phase stops the
//! subagents, then the sandbox is stopped).
//!
//! The request is asked of the phase wherever it runs ([`ask_to_end`]), and the caller waits for
//! the phase to let the lease go, reading the row, for at most one lease heartbeat and
//! [`HANDOVER_MARGIN`] ([`handover_wait`]): long enough for a phase that heard to end (it lets a
//! cycle of the agent's own under way close first, for a few seconds at most; its end releases the
//! terminals no subagent keeps, within 10 s, and writes its replies), and for one that could not
//! be reached (Redis down, another replica) to end on its own or lose its lease. The request is
//! asked again on every look: a request is idempotent, a replica that was resubscribing hears it
//! then, and when another phase holds the session by then, that one is asked. The wait is bounded
//! so the message, the suspend or the delete is never stuck behind it: when it runs out the session
//! is still the phase's, and the caller refuses as before.

use std::time::Duration;

use super::control::{Delivery, EndRequest, ask_to_end};
use super::is_background;
use crate::sessions::model::{SessionRow, SessionStore};
use crate::state::AppState;

/// How long, beyond one lease heartbeat, a request waits for a background phase to let its
/// session go.
pub(crate) const HANDOVER_MARGIN: Duration = Duration::from_secs(10);
/// How often the waiting request reads the row again, and asks again.
const LOOK_EVERY: Duration = Duration::from_millis(250);

/// How long a request waits for a background phase to let its session go: one lease heartbeat
/// (`CODING_AGENT_LEASE_HEARTBEAT_SECS`) and [`HANDOVER_MARGIN`].
pub(crate) fn handover_wait(heartbeat_secs: u64) -> Duration {
    Duration::from_secs(heartbeat_secs) + HANDOVER_MARGIN
}

/// A new message for `session_id`, which a background phase holds: ask the phase to give the
/// session up, its subagents left at work for the message's turn to take over, and wait for it.
/// Whether the phase let the session go in time.
pub(crate) async fn take_over(state: &AppState, session_id: &str) -> sqlx::Result<bool> {
    let started = tokio::time::Instant::now();
    let left = end_phase(state, session_id, EndRequest::Yield).await?;
    let taken = left.as_ref().is_none_or(|row| !held_by_a_phase(row));
    let waited_ms = started.elapsed().as_millis();
    if taken {
        tracing::info!(%session_id, waited_ms, "background: the phase handed the session over to a new message");
    } else {
        tracing::warn!(%session_id, waited_ms, "background: the phase did not hand the session over in time; the message is refused");
    }
    Ok(taken)
}

/// A suspend or a delete of `row`'s session: when a background phase holds it, ask the phase to
/// stop its subagents and give the session up, and wait for it. The row as it is then (`None`
/// once it is gone); still the phase's when the wait ran out, which the caller refuses as busy.
pub(crate) async fn preempt(state: &AppState, row: SessionRow) -> sqlx::Result<Option<SessionRow>> {
    if !held_by_a_phase(&row) {
        return Ok(Some(row));
    }
    let started = tokio::time::Instant::now();
    let left = end_phase(state, &row.session_id, EndRequest::Preempt).await?;
    let session_id = &row.session_id;
    let waited_ms = started.elapsed().as_millis();
    match &left {
        Some(row) if held_by_a_phase(row) => {
            tracing::warn!(%session_id, waited_ms, "background: the phase did not make way in time");
        }
        _ => {
            tracing::info!(%session_id, waited_ms, "background: the phase stopped its subagents and made way")
        }
    }
    Ok(left)
}

/// Ask every background phase among `rows` to stop its subagents and make way, without waiting:
/// what deletes several sessions at once asks first, so the phases wind down together, then waits
/// for each ([`preempt`]).
pub(crate) async fn ask_to_preempt_all(state: &AppState, rows: &[SessionRow]) {
    for row in rows.iter().filter(|row| held_by_a_phase(row)) {
        ask_to_end(&state.redis, &row.session_id, EndRequest::Preempt).await;
    }
}

/// Whether a background phase holds `row`'s session now: its lease names one and has not lapsed (a
/// lapsed lease is anyone's to take, as a phase whose replica died leaves it).
fn held_by_a_phase(row: &SessionRow) -> bool {
    is_background(row) && row.lease_is_live()
}

/// Ask the background phase holding `session_id` to end with `request`, then read the row until
/// the phase has let the session go or [`handover_wait`] has passed, asking again at every look;
/// the row then, `None` once it is gone.
async fn end_phase(
    state: &AppState,
    session_id: &str,
    request: EndRequest,
) -> sqlx::Result<Option<SessionRow>> {
    let store = SessionStore::new(state.db.clone());
    let deadline =
        tokio::time::Instant::now() + handover_wait(state.config.coding_agent_lease_heartbeat_secs);
    let mut ever_heard = false;
    loop {
        ever_heard |= ask_to_end(&state.redis, session_id, request).await == Delivery::Heard;
        tokio::time::sleep(LOOK_EVERY).await;
        let row = store.get(session_id).await?;
        let held = row.as_ref().is_some_and(held_by_a_phase);
        if !held || tokio::time::Instant::now() >= deadline {
            if held && !ever_heard {
                tracing::info!(%session_id, "background: no replica heard the request to end the phase");
            }
            return Ok(row);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leased(active_turn_id: &str, live: bool) -> SessionRow {
        let mut row = crate::sessions::start::tests::row(Some("replica"), Some(active_turn_id));
        row.lease_expires_at = Some(chrono::Utc::now());
        row.lease_live = live;
        row
    }

    #[test]
    fn only_a_live_lease_named_for_a_phase_is_held_by_one() {
        assert!(held_by_a_phase(&leased("bg:t-1", true)));
        assert!(
            !held_by_a_phase(&leased("bg:t-1", false)),
            "a lapsed lease is free"
        );
        assert!(!held_by_a_phase(&leased("t-1", true)), "a turn's");
    }

    #[test]
    fn a_request_waits_one_heartbeat_and_the_margin() {
        assert_eq!(handover_wait(20), Duration::from_secs(30));
    }
}
