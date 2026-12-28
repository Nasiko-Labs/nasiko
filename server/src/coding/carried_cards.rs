//! A permission card that outlives the connection it was asked on.
//!
//! A harness session's shim hands a permission request the agent still waits on to the session's
//! next connection: after a new message took the session over from a background phase, or a phase
//! ended at a cap while a subagent kept asking. The card a person sees for it stays the one they
//! saw. The phase that leaves keeps the card pending and records on it what its call's files held
//! ([`keep_for_the_next_connection`]); the next connection's delegate takes the card up again
//! ([`find`]) rather than ask anew: its content and diff as first shown (a request the shim hands
//! over again can arrive without the content the first connection streamed for its call), its
//! answer held to the same files, and an answer a person gave while no connection held it given to
//! the agent at once.

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use nasiko_hitl::{HitlRequest, HitlStatus, HitlStore};

use super::approval_guard::ApprovalGuard;
use super::subagents::tool_key;

/// What a card keeps of its call's files for the next connection (`ApprovalGuard::kept`).
const KEPT_FILES: &str = "made_from";
/// Marks a card a connection left open for the next one: only such a card is taken up again once
/// answered. A card a turn answered and delivered is never taken for a request the agent sends
/// anew, whatever its id.
const CARRIED: &str = "carried_over";

/// The longest a card can be waited on (`permission::MAX_WAIT`): an older one is no request still
/// waiting, whatever its id.
const OLDEST_CARRIED: chrono::Duration = chrono::Duration::hours(1);

/// Keep the pending cards among `cards` for the session's next connection: mark each as left open
/// for it ([`CARRIED`]), with what `guard` remembers of its call's files. Best effort: a card that
/// keeps no files is still taken up again, its answer then held to the files as the next connection
/// finds them; one that could not be marked is taken up while it is pending.
pub(crate) async fn keep_for_the_next_connection(
    db: &PgPool,
    guard: Option<&ApprovalGuard>,
    cards: &[Uuid],
) {
    if cards.is_empty() {
        return;
    }
    let pending: sqlx::Result<Vec<(Uuid, sqlx::types::Json<Value>)>> = sqlx::query_as(
        "SELECT id, question FROM hitl_requests WHERE id = ANY($1) AND status = 'pending'",
    )
    .bind(cards)
    .fetch_all(db)
    .await;
    let pending = match pending {
        Ok(pending) => pending,
        Err(e) => {
            tracing::warn!(error = %e, "coding HITL: could not read the cards kept for the next connection");
            return;
        }
    };
    for (id, question) in pending {
        let mut kept = serde_json::json!({ CARRIED: true });
        if let Some(files) = card_tool_id(&question.0)
            .zip(guard)
            .and_then(|(tool_id, guard)| guard.kept(&tool_id))
        {
            kept[KEPT_FILES] = files;
        }
        let written = sqlx::query(
            "UPDATE hitl_requests SET question = question || $2 \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(id)
        .bind(sqlx::types::Json(kept))
        .execute(db)
        .await;
        if let Err(e) = written {
            tracing::warn!(hitl_id = %id, error = %e, "coding HITL: a card was not kept for the next connection");
        }
    }
}

/// The card an earlier connection showed for the request `tool_call_id` of `asker` (its subagent's
/// session, `None` for the session's own), when it is still to be taken up: pending, or left open
/// for the next connection and answered since. The newest such card, claimed ([`claim`]); `None`
/// when there is none.
pub(crate) async fn find(
    db: &PgPool,
    store: &dyn HitlStore,
    session_id: &str,
    owner: Uuid,
    asker: Option<&str>,
    tool_call_id: &str,
) -> Option<HitlRequest> {
    let cards = match store.list_for_chat_session(session_id, owner).await {
        Ok(cards) => cards,
        Err(e) => {
            tracing::warn!(%session_id, error = %e, "coding HITL: could not look for a card to take up again");
            return None;
        }
    };
    let oldest = chrono::Utc::now() - OLDEST_CARRIED;
    let card = cards
        .into_iter()
        .filter(|card| card.created_at > oldest && still_to_take_up(card))
        .filter(|card| is_for(&card.question, asker, tool_call_id))
        .max_by_key(|card| card.created_at)?;
    claim(db, card.id).await.then_some(card)
}

/// Take the [`CARRIED`] mark off the card `id` as a connection takes it up, so its answer reaches
/// the agent once: a request asked again later with the same id (a retry, another reconnect, a
/// harness that reuses ids) gets a card of its own. A card still pending is taken up whatever its
/// mark, and is marked again if this connection leaves it open too. `false` when an answered card
/// was claimed by another connection first, or the claim could not be written (the request is then
/// asked anew rather than answered by a card that may have reached the agent already).
async fn claim(db: &PgPool, id: Uuid) -> bool {
    let claimed = sqlx::query(
        "UPDATE hitl_requests SET question = question - $2 \
         WHERE id = $1 AND (status = 'pending' OR question ? $2)",
    )
    .bind(id)
    .bind(CARRIED)
    .execute(db)
    .await;
    match claimed {
        Ok(done) => done.rows_affected() == 1,
        Err(e) => {
            tracing::warn!(hitl_id = %id, error = %e, "coding HITL: a card to take up again could not be claimed");
            false
        }
    }
}

/// Take `card` up on a new connection: hold its answer to the files it kept, as `guard` held it
/// on the connection that showed it.
pub(crate) fn take_up(card: &HitlRequest, guard: Option<&ApprovalGuard>) {
    let (Some(guard), Some(kept), Some(tool_id)) = (
        guard,
        card.question.get(KEPT_FILES),
        card_tool_id(&card.question),
    ) else {
        return;
    };
    guard.restore(&tool_id, kept);
}

/// Whether a card can still reach the agent: waiting, or left open for the next connection and
/// answered by a person since (an answer the agent never got, since it asks again). One that
/// expired or was cancelled closed the question.
fn still_to_take_up(card: &HitlRequest) -> bool {
    match card.status {
        HitlStatus::Pending => true,
        HitlStatus::Resolved | HitlStatus::Rejected => card.question[CARRIED] == true,
        HitlStatus::Expired | HitlStatus::Canceled => false,
    }
}

/// Whether `question` is the card of the request `tool_call_id` asked by `asker`.
fn is_for(question: &Value, asker: Option<&str>, tool_call_id: &str) -> bool {
    question["kind"] == "acp_tool_permission"
        && question["tool_call"]["toolCallId"].as_str() == Some(tool_call_id)
        && question["subagent"]["id"].as_str() == asker
}

/// The id a card's call goes by off the wire (`subagents::tool_key`).
fn card_tool_id(question: &Value) -> Option<String> {
    let call = question["tool_call"]["toolCallId"].as_str()?;
    Some(tool_key(question["subagent"]["id"].as_str(), call))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_card_is_the_one_of_its_request_and_of_whoever_asked() {
        let childs = json!({
            "kind": "acp_tool_permission",
            "tool_call": { "toolCallId": "c1" },
            "subagent": { "id": "worker", "title": "Worker" }
        });
        assert!(is_for(&childs, Some("worker"), "c1"));
        assert!(
            !is_for(&childs, None, "c1"),
            "the session's own request is another"
        );
        assert!(!is_for(&childs, Some("worker"), "c2"));
        let roots = json!({ "kind": "acp_tool_permission", "tool_call": { "toolCallId": "c1" } });
        assert!(is_for(&roots, None, "c1"));
        assert_eq!(card_tool_id(&childs).as_deref(), Some("worker:c1"));
        assert_eq!(card_tool_id(&roots).as_deref(), Some("c1"));
    }

    #[test]
    fn only_a_card_that_can_still_reach_the_agent_is_taken_up() {
        let card = |status: HitlStatus, carried: bool| {
            let mut question = json!({ "kind": "acp_tool_permission" });
            if carried {
                question[CARRIED] = true.into();
            }
            still_to_take_up(&hitl_request(status, question))
        };
        assert!(card(HitlStatus::Pending, false));
        assert!(
            card(HitlStatus::Resolved, true),
            "answered while no connection held it"
        );
        assert!(card(HitlStatus::Rejected, true));
        assert!(
            !card(HitlStatus::Resolved, false),
            "answered and delivered: a request asked anew is asked anew"
        );
        assert!(!card(HitlStatus::Expired, true));
        assert!(!card(HitlStatus::Canceled, true));
    }

    fn hitl_request(status: HitlStatus, question: Value) -> HitlRequest {
        HitlRequest {
            status,
            question,
            ..crate::coding::forced_end_tests::pending_question()
        }
    }
}
