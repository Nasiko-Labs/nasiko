use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use uuid::Uuid;

#[derive(Serialize)]
pub struct CursorPage<T: Serialize> {
    pub data: Vec<T>,
    pub has_more: bool,
    pub next_cursor: Option<String>,
    pub prev_cursor: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ChatSession {
    pub session_id: String,
    pub user_id: Uuid,
    pub agent_id: Option<Uuid>,
    pub agent_url: Option<String>,
    pub title: String,
    /// `orchestrator` | `direct_chat` | `maf_execution` — see migration 0034.
    pub session_type: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ChatSessionView {
    pub session_id: String,
    pub user_id: Uuid,
    pub agent_id: Option<Uuid>,
    pub agent_url: Option<String>,
    pub title: String,
    /// `orchestrator` | `direct_chat` | `maf_execution` — see migration 0034.
    pub session_type: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub agent_name: Option<String>,
    pub is_coding_agent: bool,
    /// The harness a coding session runs (`codex`, `claude-code`, `opencode`); `None` for any
    /// other chat.
    pub harness: Option<String>,
    /// A coding session's sandbox state (`parked`, `starting`, `running`, `stopping`); `None` for
    /// any other chat.
    pub runtime_state: Option<String>,
    pub last_message: Option<String>,
    // Per-session rollups computed in the list query itself, so the sessions
    // page renders its stats columns without a trace-store round-trip.
    // `total_tokens` covers **platform-paid** spend only (migration 041), so a
    // NULL means "nothing billed here", not "no data" — BYO-key agent spend is
    // visible on the session detail page, which reads Tempo.
    pub message_count: Option<i64>,
    pub trace_count: Option<i64>,
    pub total_tokens: Option<i64>,
    pub latency_p50_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ChatMessage {
    pub id: Uuid,
    pub session_id: String,
    pub external_turn_id: Option<String>,
    pub role: String,
    pub content: String,
    pub file_parts: Option<sqlx::types::Json<serde_json::Value>>,
    pub has_file_parts: bool,
    pub timestamp: DateTime<Utc>,
    // Per-message usage (assistant rows; platform-paid spend only — see
    // migration 041). All optional: user rows and BYO-key agent replies
    // carry at most duration/trace.
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    /// Prompt tokens served from the provider cache. Separate from `input_tokens`, which
    /// carries only the fresh portion — a chip that sums input+output alone under-reports
    /// the prompt by whatever the cache served (migration 041).
    pub cache_read_tokens: Option<i32>,
    pub cache_creation_tokens: Option<i32>,
    pub model: Option<String>,
    pub duration_ms: Option<i32>,
    pub cost_usd: Option<rust_decimal::Decimal>,
    pub usage_estimated: Option<bool>,
    pub trace_id: Option<String>,
    pub metadata: Option<sqlx::types::Json<serde_json::Value>>,
}

#[derive(Debug, Deserialize)]
pub struct CreateSession {
    pub agent_id: Option<String>,
    // NOTE: `agent_url` is intentionally NOT a client input (stored-SSRF risk —
    // see `create_session`). The canonical URL is always resolved server-side
    // from the `agents` table once `agent_id` is validated. A client that sends
    // `agent_url` in the body has that field ignored, not stored.
    /// The user's first message. The server derives the session title from this
    /// via a single LLM call (see `create_session`); it is not stored verbatim.
    pub first_prompt: Option<String>,
    /// Client-chosen session ID (e.g. `nasiko chat --session-id my-run`).
    /// When omitted the server generates one. If a session with this ID
    /// already exists and belongs to the caller, it is returned as-is.
    pub session_id: Option<String>,
    /// The session mode a new chat with the caller's own harness agent starts in: one of its
    /// harness's own modes (`agent:<id>`) or a level name (`plan`, `ask`, `auto_edit`, `auto`), held
    /// to the agent's cap like `PUT /api/sessions/{id}/mode`. Only for a harness agent; ignored when
    /// the session already exists.
    pub mode: Option<String>,
    /// The model and effort the new chat starts with, held to what the caller may pick for the
    /// agent like `PUT /api/chat/sessions/{id}/model`. Ignored when the session already exists.
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct UpdateSession {
    pub title: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ChatMessageFile {
    pub id: Uuid,
    pub message_id: Option<Uuid>,
    pub session_id: String,
    pub filename: String,
    pub mime_type: String,
    pub size_bytes: i64,
    pub storage_uri: String,
    pub created_at: DateTime<Utc>,
}

/// The only two `chat_messages.role` values a client may ever write via `POST
/// /api/chat/sessions/{id}/messages` (`send_message`, which validates `SendMessage::role` against
/// these). `"system"` is deliberately excluded even though it's a real, legitimate value in this
/// column — it's written exclusively by internal server code
/// (`router/a2a_dispatch.rs::INTERNAL_TRANSCRIPT_ROLE`, a HITL resume's own continuation note) and
/// must never be attacker-controlled: `list_messages` hides `role = 'system'` rows from the
/// transcript/audit UI on the assumption that nothing a human or API caller wrote can carry that
/// role, but `SessionHistory::fetch` (`oss/orchestrator`) applies no such filter when building the
/// next turn's LLM prompt — a client-forged `role: "system"` row would reach the model as a system
/// instruction while staying invisible everywhere a human would look for it (found in review).
pub const CHAT_MESSAGE_ROLE_USER: &str = "user";
pub const CHAT_MESSAGE_ROLE_ASSISTANT: &str = "assistant";

#[derive(Debug, Deserialize)]
pub struct SendMessage {
    pub role: String,
    pub content: String,
    pub file_parts: Option<serde_json::Value>,
    pub file_ids: Option<Vec<Uuid>>,
    /// Optional per-message usage captured client-side from the stream's
    /// `usage_meta` event (direct-agent chats persist through this route).
    pub usage: Option<MessageUsage>,
    /// The agent ended this turn as failed: saved so a reload shows the failure
    /// rather than "no reply".
    pub error: Option<TurnError>,
}

/// A failed turn's error, exactly as the agent sent it -- JSON, text or an SDK
/// dump alike. Stored as text and never parsed here; the UI reads it.
#[derive(Debug, Deserialize)]
pub struct TurnError {
    pub message: String,
}

/// How much of a failed turn's error is kept.
pub const TURN_ERROR_MAX_CHARS: usize = 4_000;

/// `metadata` for a failed turn: `{"turn_error": {"message", "source"}}`, under
/// the key the history readers filter on, so it never reaches a model prompt.
pub fn turn_error_metadata(message: &str, source: &str) -> serde_json::Value {
    let message: String = message.chars().take(TURN_ERROR_MAX_CHARS).collect();
    let mut m = serde_json::Map::new();
    m.insert(
        nasiko_orchestrator::session_history::TURN_ERROR_METADATA_KEY.to_string(),
        serde_json::json!({ "message": message, "source": source }),
    );
    serde_json::Value::Object(m)
}

/// The usage subset a client may attach when persisting an assistant message.
#[derive(Debug, Deserialize)]
pub struct MessageUsage {
    pub input_tokens: Option<i32>,
    pub output_tokens: Option<i32>,
    #[serde(default)]
    pub cache_read_tokens: Option<i32>,
    #[serde(default)]
    pub cache_creation_tokens: Option<i32>,
    pub model: Option<String>,
    pub duration_ms: Option<i32>,
    pub cost_usd: Option<rust_decimal::Decimal>,
    pub estimated: Option<bool>,
    pub trace_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ExternalTurn {
    pub turn_id: String,
    pub user_content: String,
    pub assistant_content: String,
    pub assistant_usage: Option<MessageUsage>,
    #[serde(default, deserialize_with = "deserialize_optional_object")]
    pub assistant_metadata: Option<serde_json::Map<String, serde_json::Value>>,
}

fn deserialize_optional_object<'de, D>(
    deserializer: D,
) -> Result<Option<serde_json::Map<String, serde_json::Value>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::de::Error;

    match Option::<serde_json::Value>::deserialize(deserializer)? {
        None => Ok(None),
        Some(serde_json::Value::Object(object)) => Ok(Some(object)),
        Some(_) => Err(D::Error::custom(
            "assistant_metadata must be null or a JSON object",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_turn_is_kept_as_text_under_the_key_history_skips() {
        let raw = "Error code: 503 - {'code': 'upstream_down', 'error': 'try later'}";
        let m = turn_error_metadata(raw, "agent");
        let e = &m[nasiko_orchestrator::session_history::TURN_ERROR_METADATA_KEY];
        assert_eq!(e["message"], raw, "stored as sent, never parsed");
        assert_eq!(e["source"], "agent");
    }

    #[test]
    fn a_long_error_is_cut_to_the_cap() {
        let m = turn_error_metadata(&"é".repeat(TURN_ERROR_MAX_CHARS + 50), "orchestrator");
        let kept = m["turn_error"]["message"].as_str().unwrap();
        assert_eq!(kept.chars().count(), TURN_ERROR_MAX_CHARS);
    }
}
