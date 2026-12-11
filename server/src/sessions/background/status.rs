//! What a session's record says of its background work: the phase running now with its subagents
//! and background tasks (`GET /api/sessions/{id}`'s `background`), and how one subagent was last
//! recorded
//! (`POST /api/sessions/{id}/subagents/{subagent_id}/stop`). Read from the `bg:` lease and the
//! subagents the replies keep (`coding_agent.subagents`, rewritten as the phase goes).

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use super::{is_background, task_of_turn_id};
use crate::sessions::model::SessionRow;

/// The background phase running on a session: its A2A task, since when (its launching reply was
/// saved; `None` until it is), and its subagents and background tasks as that reply last kept them
/// (`coding::tasks`).
#[derive(Debug, Serialize)]
pub(crate) struct RunningPhase {
    pub task_id: String,
    pub since: Option<DateTime<Utc>>,
    pub subagents: Vec<PhaseSubagent>,
    pub tasks: Vec<crate::coding::tasks::KeptTask>,
}

/// One subagent of a running phase, as its launching reply keeps it: its `role` is named
/// `agent_type` here, `model` is as kept (`{id, name}`), and `parent_id` is the subagent that
/// launched it (`null` for one the root launched).
#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct PhaseSubagent {
    id: String,
    parent_id: Option<String>,
    title: Option<String>,
    #[serde(rename(deserialize = "role", serialize = "agent_type"))]
    agent_type: Option<String>,
    model: Option<Value>,
    state: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
}

/// A launching reply's row: when it was saved, its subagents and its tasks as kept, and whether it
/// records an end.
type LaunchRow = (
    DateTime<Utc>,
    Option<sqlx::types::Json<Vec<Value>>>,
    Option<sqlx::types::Json<Vec<Value>>>,
    bool,
);

/// The background phase holding `row`'s session now, or waiting to be taken up again (given up
/// without an end by a replica that stopped or died, the session still named for it: `recovery`);
/// `None` while none does (a turn or nothing holds it).
pub(crate) async fn running_phase(
    db: &PgPool,
    row: &SessionRow,
) -> sqlx::Result<Option<RunningPhase>> {
    let held = running_task(row);
    let Some(task_id) = held.or_else(|| named_task(row)) else {
        return Ok(None);
    };
    let launch: Option<LaunchRow> = sqlx::query_as(
        "SELECT timestamp, metadata #> '{coding_agent,subagents}', \
                metadata #> '{coding_agent,tasks}', \
                metadata #> '{coding_agent,background_ended}' IS NOT NULL \
         FROM chat_messages \
         WHERE session_id = $1 AND role = 'assistant' \
           AND metadata #>> '{coding_agent,background_task_id}' = $2 \
         ORDER BY timestamp DESC LIMIT 1",
    )
    .bind(&row.session_id)
    .bind(task_id)
    .fetch_optional(db)
    .await?;
    let waits = launch.as_ref().is_some_and(|(_, _, _, ended)| !ended);
    if held.is_none() && !waits {
        return Ok(None);
    }
    let (since, kept, tasks) = match launch {
        Some((saved_at, kept, tasks, _)) => (
            Some(saved_at),
            kept.map(|kept| kept.0).unwrap_or_default(),
            tasks.map(|tasks| tasks.0).unwrap_or_default(),
        ),
        None => (None, Vec::new(), Vec::new()),
    };
    Ok(Some(RunningPhase {
        task_id: task_id.to_owned(),
        since,
        subagents: kept.into_iter().filter_map(read_kept).collect(),
        tasks: crate::coding::tasks::read_stored(&tasks),
    }))
}

/// The task id of the background phase holding `row`'s session now: its lease names one and has
/// not lapsed.
pub(crate) fn running_task(row: &SessionRow) -> Option<&str> {
    row.active_turn_id
        .as_deref()
        .filter(|_| is_background(row) && row.lease_is_live())
        .and_then(task_of_turn_id)
}

/// The task id of the background phase `row`'s session is named for, held or not.
fn named_task(row: &SessionRow) -> Option<&str> {
    row.active_turn_id.as_deref().and_then(task_of_turn_id)
}

/// A kept subagent as a phase's view names it; one this build cannot read is left out.
fn read_kept(kept: Value) -> Option<PhaseSubagent> {
    serde_json::from_value(kept).ok()
}

/// How a session's replies last recorded one of its subagents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Recorded {
    /// No reply of the session keeps it.
    Unknown,
    /// At work (`running`, `requires_action`), or kept with no state.
    AtWork,
    /// Ended (`idle`, or any other state it was left in).
    Ended,
}

/// How the newest reply of `session_id` that keeps the subagent `subagent_id` recorded it.
pub(crate) async fn recorded(
    db: &PgPool,
    session_id: &str,
    subagent_id: &str,
) -> sqlx::Result<Recorded> {
    let state: Option<Option<String>> = sqlx::query_scalar(
        "SELECT kept ->> 'state' FROM chat_messages m \
         CROSS JOIN LATERAL jsonb_array_elements(m.metadata #> '{coding_agent,subagents}') kept \
         WHERE m.session_id = $1 AND m.role = 'assistant' \
           AND jsonb_typeof(m.metadata #> '{coding_agent,subagents}') = 'array' \
           AND kept ->> 'id' = $2 \
         ORDER BY m.timestamp DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(subagent_id)
    .fetch_optional(db)
    .await?;
    Ok(match state {
        None => Recorded::Unknown,
        Some(state) => recorded_as(state.as_deref()),
    })
}

/// What a kept subagent's `state` says.
fn recorded_as(state: Option<&str>) -> Recorded {
    match state {
        None | Some("running" | "requires_action") => Recorded::AtWork,
        Some(_) => Recorded::Ended,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_kept_subagent_is_named_as_the_session_view_names_it() {
        let kept = json!({
            "id": "child", "parent_id": null, "title": "Scout", "role": "general-purpose",
            "model": { "id": "claude-test", "name": "Claude Test" }, "state": "running",
            "started_at": "2026-12-10T10:00:00Z", "tool_calls": [], "tool_call_count": 0
        });
        let view = serde_json::to_value(read_kept(kept).unwrap()).unwrap();
        assert_eq!(
            view,
            json!({
                "id": "child", "parent_id": null, "title": "Scout", "agent_type": "general-purpose",
                "model": { "id": "claude-test", "name": "Claude Test" }, "state": "running",
                "started_at": "2026-12-10T10:00:00Z", "ended_at": null
            })
        );
        assert!(read_kept(json!({ "title": "no id" })).is_none());
    }

    #[test]
    fn a_subagent_is_at_work_until_it_is_recorded_otherwise() {
        assert_eq!(recorded_as(Some("running")), Recorded::AtWork);
        assert_eq!(recorded_as(Some("requires_action")), Recorded::AtWork);
        assert_eq!(recorded_as(None), Recorded::AtWork);
        assert_eq!(recorded_as(Some("idle")), Recorded::Ended);
    }

    #[test]
    fn only_a_live_lease_named_for_a_phase_is_a_running_phase() {
        let leased = |active: &str, live: bool| {
            let mut row = crate::sessions::start::tests::row(Some("replica"), Some(active));
            row.lease_live = live;
            row
        };
        assert_eq!(running_task(&leased("bg:t-1", true)), Some("t-1"));
        assert_eq!(running_task(&leased("bg:t-1", false)), None);
        assert_eq!(running_task(&leased("t-1", true)), None);
    }
}
