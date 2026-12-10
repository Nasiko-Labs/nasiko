//! The questions a coding turn asks a person: the `hitl_requests` rows its permission delegate
//! records ([`super::permission`]), origin `coding_agent`, keyed by the session (`context_id`) and
//! attributed to the session's user.
//!
//! A question lives no longer than the turn that asked it. When a turn ends, for any reason its
//! driver sees (completion, deadline, cancel, a lost lease), the driver closes the questions that
//! turn asked and nobody answered ([`TurnQuestions::close_open`]): no later turn delivers a late
//! answer, so leaving one open would only show a person a question nothing will act on. A turn
//! whose replica died closes nothing; its question stays open until a suspend of the session stops
//! the harness that asked it ([`SessionQuestions::close_asked_until`]).

use std::sync::{Arc, Mutex, PoisonError};

use chrono::{DateTime, Utc};
use nasiko_hitl::{HitlKind, HitlOrigin, HitlStatus};
use sqlx::PgPool;
use uuid::Uuid;

/// The questions one turn asked. The turn's delegate records each one as it is created; the
/// turn's driver closes the ones still open when the turn ends. Cloning shares the record.
#[derive(Clone, Debug, Default)]
pub struct TurnQuestions(Arc<Mutex<Vec<Uuid>>>);

impl TurnQuestions {
    /// Note that the turn asked `hitl_id`.
    pub fn record(&self, hitl_id: Uuid) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(hitl_id);
    }

    /// The questions recorded so far.
    pub fn asked(&self) -> Vec<Uuid> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Close every question this turn asked that is still open, as `expired`, and retire every
    /// MCP tool approval it handed the gateway that the gateway has not used: a person approved
    /// one call in this turn, and a call in a later turn must ask again. A no-op once done: an
    /// answered, rejected, cancelled or already expired question, or a used approval, is left as
    /// it is. Returns how many questions it closed.
    pub async fn close_open(&self, db: &PgPool) -> sqlx::Result<u64> {
        let asked = self.asked();
        if asked.is_empty() {
            return Ok(0);
        }
        let done =
            sqlx::query("UPDATE hitl_requests SET status = $1 WHERE id = ANY($2) AND status = $3")
                .bind(HitlStatus::Expired.as_str())
                .bind(&asked)
                .bind(HitlStatus::Pending.as_str())
                .execute(db)
                .await?;
        sqlx::query(
            "UPDATE hitl_requests SET consumed_at = now() \
             WHERE id = ANY($1) AND kind = $2 AND origin = $3 AND consumed_at IS NULL",
        )
        .bind(&asked)
        .bind(HitlKind::ToolApproval.as_str())
        .bind(HitlOrigin::McpTool.as_str())
        .execute(db)
        .await?;
        Ok(done.rows_affected())
    }
}

/// How many unsent rejection notes one turn passes on, the newest ones.
const FEEDBACK_NOTES: i64 = 5;
/// How long a rejection's note waits for a turn to carry it. A person who rejected something and
/// came back a day later is not answering what the agent was doing then.
const FEEDBACK_WINDOW_SECS: i64 = 24 * 60 * 60;
/// The most of one note, and of a tool's name, the agent is shown.
const FEEDBACK_NOTE_BYTES: usize = 1024;
const FEEDBACK_TOOL_BYTES: usize = 200;

/// A tool call a person rejected and said why, which no turn has told the agent yet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rejection {
    pub id: Uuid,
    /// The tool's display name, as the approval card showed it.
    pub tool: String,
    /// What the person said, already trimmed and masked when it was stored (`router/hitl.rs`).
    pub note: String,
}

/// `prompt` led by the rejections a person left since the agent was last told, or `prompt` itself
/// when there are none. The agent cannot hear a rejection's reason when it is given (ACP's answer
/// to a permission request carries no text), so the next message is where it learns why.
pub fn prompt_with_feedback(rejections: &[Rejection], prompt: &str) -> String {
    if rejections.is_empty() {
        return prompt.to_owned();
    }
    let mut out =
        String::from("The user rejected these tool calls earlier in this session and said why:\n");
    for rejection in rejections {
        let tool = cut(&rejection.tool, FEEDBACK_TOOL_BYTES);
        let note = cut(&rejection.note, FEEDBACK_NOTE_BYTES).replace('\n', "\n  ");
        out.push_str(&format!("- {tool}: {note}\n"));
    }
    out.push_str("\nTheir new message:\n");
    out.push_str(prompt);
    out
}

/// `text` cut to at most `max` bytes at a character boundary, with `…` where it was cut.
fn cut(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The questions asked in one session, by its user.
#[derive(Clone, Copy, Debug)]
pub struct SessionQuestions<'a> {
    pub session_id: &'a str,
    pub owner: Uuid,
}

impl SessionQuestions<'_> {
    /// Close, as `expired`, the session's questions still open that were asked at or before
    /// `asked_until`. A question asked later belongs to a newer turn and is left alone. The owner
    /// filter lets the statement use the pending-owner index. Returns how many it closed.
    pub async fn close_asked_until(
        &self,
        db: &PgPool,
        asked_until: DateTime<Utc>,
    ) -> sqlx::Result<u64> {
        let done = sqlx::query(
            "UPDATE hitl_requests SET status = $1 \
             WHERE status = $2 AND origin = $3 AND owner_user_id = $4 AND context_id = $5 \
               AND created_at <= $6",
        )
        .bind(HitlStatus::Expired.as_str())
        .bind(HitlStatus::Pending.as_str())
        .bind(HitlOrigin::CodingAgent.as_str())
        .bind(self.owner)
        .bind(self.session_id)
        .bind(asked_until)
        .execute(db)
        .await?;
        Ok(done.rows_affected())
    }

    /// The tool calls the session's user rejected with a reason in the last day that no turn has
    /// passed on yet, oldest first, at most [`FEEDBACK_NOTES`] of them (the newest). `agent_id` is
    /// the session's harness agent: with the owner it lets the statement use the
    /// `(owner_user_id, agent_id, …)` index, so a user's other agents' rows are never read. The rows
    /// are in the database, not in a replica's memory, so whichever replica serves the next turn
    /// sees them.
    pub async fn rejections(&self, db: &PgPool, agent_id: Uuid) -> sqlx::Result<Vec<Rejection>> {
        let rows: Vec<(Uuid, Option<String>, Option<String>)> = sqlx::query_as(
            "SELECT id, tool_name, human_response ->> 'note' FROM hitl_requests \
             WHERE owner_user_id = $1 AND agent_id = $2 AND origin = $3 AND context_id = $4 \
               AND status = $5 AND consumed_at IS NULL \
               AND resolved_at > now() - ($6::bigint * interval '1 second') \
               AND btrim(coalesce(human_response ->> 'note', '')) <> '' \
             ORDER BY resolved_at DESC LIMIT $7",
        )
        .bind(self.owner)
        .bind(agent_id)
        .bind(HitlOrigin::CodingAgent.as_str())
        .bind(self.session_id)
        .bind(HitlStatus::Rejected.as_str())
        .bind(FEEDBACK_WINDOW_SECS)
        .bind(FEEDBACK_NOTES)
        .fetch_all(db)
        .await?;
        Ok(rows
            .into_iter()
            .rev()
            .filter_map(|(id, tool, note)| {
                Some(Rejection {
                    id,
                    tool: tool.unwrap_or_default(),
                    note: note?,
                })
            })
            .collect())
    }
}

impl SessionQuestions<'_> {
    /// [`rejections`](Self::rejections) for a turn about to prompt: a lookup that fails is logged
    /// and leaves the notes for the next turn, so the turn runs without them.
    pub async fn unsent_rejections(&self, db: &PgPool, agent_id: Uuid) -> Vec<Rejection> {
        self.rejections(db, agent_id).await.unwrap_or_else(|e| {
            tracing::warn!(session_id = %self.session_id, error = %e, "rejection notes unreadable; the turn runs without them");
            Vec::new()
        })
    }
}

/// [`mark_delivered`] for a turn that has just prompted with `rejections`. A write that fails is
/// logged: the next turn then hands the same notes over again, which tells the agent the same
/// thing twice and loses nothing.
pub async fn note_passed_on(db: &PgPool, session_id: &str, rejections: &[Rejection]) {
    if let Err(e) = mark_delivered(db, rejections).await {
        tracing::warn!(%session_id, error = %e, "rejection notes not marked as passed on");
    }
}

/// Record that the agent has been told about `rejections`, so no later turn tells it again.
/// `consumed_at` is the column an MCP tool approval's one-time use is recorded in; a coding agent's
/// rows never use it for that, and nothing else reads it for them.
pub async fn mark_delivered(db: &PgPool, rejections: &[Rejection]) -> sqlx::Result<u64> {
    if rejections.is_empty() {
        return Ok(0);
    }
    let ids: Vec<Uuid> = rejections.iter().map(|r| r.id).collect();
    let done = sqlx::query(
        "UPDATE hitl_requests SET consumed_at = now() \
         WHERE id = ANY($1) AND origin = $2 AND consumed_at IS NULL",
    )
    .bind(&ids)
    .bind(HitlOrigin::CodingAgent.as_str())
    .execute(db)
    .await?;
    Ok(done.rows_affected())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clone_shares_what_the_turn_asked() {
        let questions = TurnQuestions::default();
        let delegate_side = questions.clone();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        delegate_side.record(first);
        delegate_side.record(second);
        assert_eq!(questions.asked(), vec![first, second]);
    }

    #[test]
    fn a_turn_that_asked_nothing_has_nothing_to_close() {
        assert!(TurnQuestions::default().asked().is_empty());
    }

    fn rejection(tool: &str, note: &str) -> Rejection {
        Rejection {
            id: Uuid::new_v4(),
            tool: tool.to_owned(),
            note: note.to_owned(),
        }
    }

    #[test]
    fn without_rejections_the_prompt_is_sent_as_it_is() {
        assert_eq!(prompt_with_feedback(&[], "fix the build"), "fix the build");
    }

    #[test]
    fn a_rejection_leads_the_prompt_with_its_tool_and_reason() {
        let prompt = prompt_with_feedback(
            &[rejection("Run rm -rf build", "use `cargo clean` instead")],
            "fix the build",
        );
        assert_eq!(
            prompt,
            "The user rejected these tool calls earlier in this session and said why:\n\
             - Run rm -rf build: use `cargo clean` instead\n\
             \n\
             Their new message:\n\
             fix the build"
        );
    }

    #[test]
    fn rejections_keep_the_order_they_are_given_in() {
        let prompt = prompt_with_feedback(
            &[rejection("first", "one"), rejection("second", "two")],
            "go",
        );
        let first = prompt.find("- first: one").expect("first is listed");
        let second = prompt.find("- second: two").expect("second is listed");
        assert!(first < second, "{prompt}");
    }

    #[test]
    fn a_reason_over_several_lines_stays_inside_its_list_item() {
        let prompt = prompt_with_feedback(&[rejection("edit", "not there.\nTry src/lib.rs")], "go");
        assert!(
            prompt.contains("- edit: not there.\n  Try src/lib.rs\n"),
            "{prompt}"
        );
    }

    #[test]
    fn a_long_reason_is_cut_on_a_character_boundary() {
        // Each `é` is two bytes, so a cut at the byte limit would land inside one.
        let reason = "é".repeat(FEEDBACK_NOTE_BYTES);
        let prompt = prompt_with_feedback(&[rejection("edit", &reason)], "go");
        let shown = prompt
            .lines()
            .find_map(|line| line.strip_prefix("- edit: "))
            .expect("the item is listed");
        assert!(shown.ends_with('…'), "{shown}");
        let kept = shown.trim_end_matches('…');
        assert!(kept.len() <= FEEDBACK_NOTE_BYTES);
        assert!(kept.chars().all(|c| c == 'é'));
    }

    #[test]
    fn a_long_tool_name_is_cut_too() {
        let prompt = prompt_with_feedback(&[rejection(&"x".repeat(5000), "no")], "go");
        assert!(prompt.len() < 600, "{}", prompt.len());
    }
}
