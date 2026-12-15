//! `GET /api/me/activity` — what the caller did, newest first (NAS-2073).
//!
//! The endpoints that change something on a person's behalf write one row each, whatever the surface:
//! a request decided or dismissed (`router::hitl`), a problem marked handled (`overview`), an agent
//! restarted (`admin::routes`), a provider synced or given a new key (`llm_router::custom_providers`).
//! The phone's "Handled today" reads it, so it survives a restart and shows what the person did on
//! the desktop too.
//!
//! Writing is best effort: the action has already happened, so a row that cannot be written is
//! logged and the action still answers success. A row names what was acted on and nothing more:
//! never an answer's text or a key. Rows older than 30 days are pruned on write.

use axum::{
    Json, Router,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

use crate::auth::Claims;
use crate::state::AppState;

const KEEP_DAYS: i32 = 30;
const DEFAULT_LIMIT: i64 = 50;
const MAX_LIMIT: i64 = 200;

/// What a person did. The wire names are stable: the phone words each one itself, and skips a kind
/// it does not know, so adding one never breaks an older app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    RequestAnswered,
    RequestApproved,
    RequestDenied,
    RequestSignedIn,
    RequestDismissed,
    ProblemHandled,
    AgentRestarted,
    ProviderSynced,
    ProviderKeyReplaced,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::RequestAnswered => "request_answered",
            Kind::RequestApproved => "request_approved",
            Kind::RequestDenied => "request_denied",
            Kind::RequestSignedIn => "request_signed_in",
            Kind::RequestDismissed => "request_dismissed",
            Kind::ProblemHandled => "problem_handled",
            Kind::AgentRestarted => "agent_restarted",
            Kind::ProviderSynced => "provider_synced",
            Kind::ProviderKeyReplaced => "provider_key_replaced",
        }
    }
}

/// One action: what kind, on what (its id), and the name a person knows it by.
pub struct Entry<'a> {
    pub kind: Kind,
    pub subject_id: &'a str,
    pub subject: &'a str,
}

/// Records that the caller did `entry`. Never fails the caller's action: see the module docs.
pub async fn record(db: &PgPool, claims: &Claims, entry: Entry<'_>) {
    let Ok(user_id) = claims.user_uuid() else {
        return;
    };
    if let Err(e) = insert(db, user_id, claims.device_id, &entry).await {
        tracing::warn!(error = %e, kind = entry.kind.as_str(), "activity: could not record");
    }
}

async fn insert(
    db: &PgPool,
    user_id: Uuid,
    device_id: Option<Uuid>,
    entry: &Entry<'_>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO user_activity (user_id, device_id, kind, subject_id, subject) \
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(user_id)
    .bind(device_id)
    .bind(entry.kind.as_str())
    .bind(entry.subject_id)
    .bind(entry.subject)
    .execute(db)
    .await?;
    sqlx::query(
        "DELETE FROM user_activity \
          WHERE user_id = $1 AND created_at < now() - make_interval(days => $2)",
    )
    .bind(user_id)
    .bind(KEEP_DAYS)
    .execute(db)
    .await?;
    Ok(())
}

/// Takes back the caller's newest `kind` on `subject_id` from the last day: they undid it (a
/// "handled" mark taken back). Best effort, like `record`.
pub async fn forget_latest(db: &PgPool, claims: &Claims, kind: Kind, subject_id: &str) {
    let Ok(user_id) = claims.user_uuid() else {
        return;
    };
    let gone = sqlx::query(
        "DELETE FROM user_activity WHERE id = ( \
            SELECT id FROM user_activity \
             WHERE user_id = $1 AND kind = $2 AND subject_id = $3 \
               AND created_at > now() - interval '1 day' \
             ORDER BY created_at DESC, id DESC LIMIT 1)",
    )
    .bind(user_id)
    .bind(kind.as_str())
    .bind(subject_id)
    .execute(db)
    .await;
    if let Err(e) = gone {
        tracing::warn!(error = %e, kind = kind.as_str(), "activity: could not take back");
    }
}

pub fn router() -> Router<AppState> {
    Router::new().route("/me/activity", get(list))
}

#[derive(Deserialize)]
struct ListQuery {
    /// The earliest action to include. Missing: the last 24 hours. Never earlier than what is kept.
    since: Option<DateTime<Utc>>,
    limit: Option<i64>,
}

#[derive(Serialize, sqlx::FromRow)]
struct Item {
    id: i64,
    kind: String,
    subject_id: String,
    subject: String,
    /// The paired phone that did it; `null` for the desktop, the browser or the CLI.
    device_id: Option<Uuid>,
    at: DateTime<Utc>,
}

async fn list(
    State(state): State<AppState>,
    claims: Claims,
    Query(q): Query<ListQuery>,
) -> Response {
    let me = match claims.user_uuid() {
        Ok(u) => u,
        Err(e) => return e.into_response(),
    };
    let now = Utc::now();
    let floor = now - Duration::days(i64::from(KEEP_DAYS));
    let since = q.since.unwrap_or(now - Duration::days(1)).max(floor);
    let limit = q.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let items = sqlx::query_as::<_, Item>(
        "SELECT id, kind, subject_id, subject, device_id, created_at AS at \
           FROM user_activity \
          WHERE user_id = $1 AND created_at >= $2 \
          ORDER BY created_at DESC, id DESC \
          LIMIT $3",
    )
    .bind(me)
    .bind(since)
    .bind(limit)
    .fetch_all(&state.db)
    .await;
    match items {
        Ok(items) => Json(json!({ "data": items })).into_response(),
        Err(e) => {
            tracing::error!(error = %e, "activity: list");
            (StatusCode::INTERNAL_SERVER_ERROR, "internal error").into_response()
        }
    }
}
