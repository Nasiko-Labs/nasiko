//! Steering a harness turn with a message a person sent while it runs
//! (`POST /api/sessions/{id}/steer`): the turn's agent takes it in (`AcpConnection::steer`), then
//! the message is saved as the person's, marked `metadata.coding_agent.steered = {turn_task_id}`,
//! and the turn's stream says `steered`. Whoever asked in this process hears the answer; an asker on
//! another replica finds the saved message, or the refusal recorded for it.

use std::time::Duration;

use nasiko_acp_client::{AcpConnection, SessionId, SteerOutcome};
use tokio::sync::mpsc;

use super::turn::CodingTurnEvent;
use crate::sessions::background::{
    STEER_ANSWER_WAIT, Steer, SteerAnswer, answer_steer, record_steer_refusal,
};

/// How long a turn waits for its agent to answer a steer, which it does at once. The turn reads
/// none of its agent's events meanwhile; they wait for it.
const AGENT_ANSWER_WAIT: Duration = Duration::from_secs(5);
/// The oldest steer still asked of the agent: the agent's answer and the save (a second at most)
/// then come before its asker stops waiting. A later one could reach the agent after the person
/// was told it was not taken, and sent it again as a new message.
const ASK_WITHIN: Duration = STEER_ANSWER_WAIT
    .saturating_sub(AGENT_ANSWER_WAIT)
    .saturating_sub(Duration::from_secs(1));

/// The running turn a steer is for.
pub(super) struct SteerSite<'a> {
    pub conn: &'a AcpConnection,
    /// The turn is being cancelled: its agent, asked, would start working again.
    pub stopping: bool,
    /// The turn's own agent session.
    pub root: &'a SessionId,
    pub db: &'a sqlx::PgPool,
    /// Where a refusal is recorded for an asker on another replica.
    pub redis: Option<&'a nasiko_redis::SharedRedis>,
    /// The chat session.
    pub session_id: &'a str,
    pub turn_id: &'a str,
    pub out_tx: &'a mpsc::UnboundedSender<CodingTurnEvent>,
}

/// Ask the turn's agent to take `steer` in; once it did, save the message and say so on the
/// turn's stream. Then answer whoever asked.
pub(super) async fn steer_turn(at: &SteerSite<'_>, steer: Steer) {
    let answer = if at.stopping || steer.asked_ago() >= ASK_WITHIN {
        SteerAnswer::NotRunning
    } else {
        ask_agent(at.conn, at.root, &steer.text).await
    };
    if answer == SteerAnswer::Injected {
        save(at, &steer).await;
        let _ = at.out_tx.send(CodingTurnEvent::Steered {
            message_id: steer.message_id,
            text: steer.text,
        });
    }
    let heard_here = answer_steer(steer.message_id, answer);
    if let Some(redis) = at.redis.filter(|_| !heard_here).cloned() {
        let session_id = at.session_id.to_owned();
        // Spawned: the turn does not wait on Redis.
        tokio::spawn(async move {
            record_steer_refusal(&redis, &session_id, steer.message_id, answer).await;
        });
    }
}

async fn ask_agent(conn: &AcpConnection, root: &SessionId, text: &str) -> SteerAnswer {
    if !conn.capabilities().steering {
        return SteerAnswer::Unsupported;
    }
    match tokio::time::timeout(AGENT_ANSWER_WAIT, conn.steer(root, text)).await {
        Ok(Ok(SteerOutcome::Injected)) => SteerAnswer::Injected,
        Ok(Ok(SteerOutcome::PromptRequired)) => SteerAnswer::NotRunning,
        Ok(Err(e)) => {
            tracing::warn!(error = %e, "coding-agent: the agent did not take a steer");
            SteerAnswer::NotRunning
        }
        Err(_) => {
            tracing::warn!("coding-agent: the agent did not answer a steer in time");
            SteerAnswer::NotRunning
        }
    }
}

/// Save the message as the person's, under the id the asker named, so a reload shows it in its
/// turn. Best effort: the agent has it already.
async fn save(at: &SteerSite<'_>, steer: &Steer) {
    let metadata =
        serde_json::json!({ "coding_agent": { "steered": { "turn_task_id": at.turn_id } } });
    let saved = sqlx::query(
        "INSERT INTO chat_messages (id, session_id, role, content, metadata) \
         VALUES ($1, $2, 'user', $3, $4)",
    )
    .bind(steer.message_id)
    .bind(at.session_id)
    .bind(&steer.text)
    .bind(sqlx::types::Json(metadata))
    .execute(at.db)
    .await;
    if let Err(e) = saved {
        tracing::warn!(error = %e, session_id = at.session_id, "coding-agent: a steered message was not saved");
    }
}
