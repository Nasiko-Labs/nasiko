//! The terminals a background phase left to subagents still at work, and the next turn that takes
//! them over.
//!
//! A terminal (ACP `terminal/*`, Nasiko running the command in the sandbox for the agent) outlives
//! the connection it was opened on: the shim keeps it, for as long as its harness process lives. A
//! phase that ends while the subagent that opened one still works leaves it open, and records it on
//! the reply that launched the phase (`background_ended.terminals`: each terminal's `id` and the
//! `session` that opened it, beside the harness `process`; `background_released` likewise for a
//! phase that gave its session up for another replica, until something ends it). The next
//! connection to that same process takes them over: a turn's ([`adopt_kept_terminals`]) for the
//! subagents it carries, or the phase's own taken up again ([`adopt_terminals_left_in`]):
//! they join that turn's terminals, so they are released when it, or the background phase after
//! it, ends while their subagent is no longer at work, and kept on while it still is.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;

use super::carried::CarriedSubagents;
use crate::coding::client_methods::TurnTerminals;
use crate::sessions::process::HarnessProcess;

/// One terminal a phase left open, and the session that opened it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct KeptTerminal {
    pub id: String,
    pub session: String,
}

/// What `background_ended.terminals` records of `kept`.
pub(super) fn record(kept: &[KeptTerminal]) -> Value {
    serde_json::to_value(kept).unwrap_or_else(|_| Value::Array(Vec::new()))
}

/// Have `terminals` track the terminals the session's last ended phase left to a subagent that
/// `carried` still counts as at work, so the turn releases them once that subagent is not. Best
/// effort: a terminal not taken over stays open until the sandbox is suspended (logged).
pub(crate) async fn adopt_kept_terminals(
    db: &PgPool,
    session_id: &str,
    carried: &CarriedSubagents,
    terminals: &TurnTerminals,
) {
    let at_work: Vec<String> = carried
        .may_still_run()
        .into_iter()
        .map(|id| id.0.to_string())
        .collect();
    adopt_terminals_left_in(db, session_id, carried.process(), &at_work, terminals).await;
}

/// Have `terminals` track the terminals the session's last phase in the harness process `process`
/// left (as it ended, or as it gave its session up for another replica) to one of `at_work`: what
/// a turn that carries those subagents, or the phase taken up again, releases once its subagent is
/// no longer at work. Best effort, as [`adopt_kept_terminals`].
pub(crate) async fn adopt_terminals_left_in(
    db: &PgPool,
    session_id: &str,
    process: &HarnessProcess,
    at_work: &[String],
    terminals: &TurnTerminals,
) {
    let kept = match last_kept(db, session_id, process).await {
        Ok(kept) => kept,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "background: could not read the terminals a past phase left open");
            return;
        }
    };
    let mut adopted = 0;
    for terminal in kept.iter().filter(|kept| at_work.contains(&kept.session)) {
        terminals.adopt(&terminal.id, &terminal.session);
        adopted += 1;
    }
    if adopted > 0 {
        tracing::info!(%session_id, adopted, "background: taking over the terminals a past phase left to its subagents");
    }
}

/// The terminals the newest phase that stopped listening in the harness process `process` left
/// open (another process's terminals went with it): as it ended, or, when it gave its session up
/// for another replica and nothing has ended it since, as it let go. Phases of a session never
/// overlap, so the newest to launch is the newest to stop, and it records every terminal still
/// open then, those it took over included.
async fn last_kept(
    db: &PgPool,
    session_id: &str,
    process: &HarnessProcess,
) -> sqlx::Result<Vec<KeptTerminal>> {
    let recorded: Option<Option<sqlx::types::Json<Value>>> = sqlx::query_scalar(
        "SELECT COALESCE(m.metadata #> '{coding_agent,background_ended}', \
                         m.metadata #> '{coding_agent,background_released}') #> '{terminals}' \
         FROM chat_messages m \
         WHERE m.session_id = $1 AND m.role = 'assistant' \
           AND COALESCE(m.metadata #> '{coding_agent,background_ended}', \
                        m.metadata #> '{coding_agent,background_released}') #> '{process}' = $2 \
         ORDER BY m.timestamp DESC LIMIT 1",
    )
    .bind(session_id)
    .bind(sqlx::types::Json(process))
    .fetch_optional(db)
    .await?;
    Ok(recorded
        .flatten()
        .and_then(|kept| serde_json::from_value(kept.0).ok())
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kept_terminal_is_recorded_with_the_session_that_opened_it() {
        let kept = [KeptTerminal {
            id: "term_2".into(),
            session: "child".into(),
        }];
        let recorded = record(&kept);
        assert_eq!(
            recorded,
            serde_json::json!([{ "id": "term_2", "session": "child" }])
        );
        let read: Vec<KeptTerminal> = serde_json::from_value(recorded).unwrap();
        assert_eq!(read, kept);
    }
}
