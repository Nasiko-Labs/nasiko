//! The push outbox: `hitl_requests` itself. Every tick, one replica (leader lock) announces the
//! new pending requests to their owners' phones and tells them about the ones that left
//! `pending`. A request's stamps (`pushed_at`, `push_cleared_at`) are written only after the
//! sender took the message, so a failed send is tried again on the next tick.
//!
//! Reading the table instead of hooking every place a request is created keeps one path for
//! all of them: the MCP gateway's approvals, A2A `input-required`, coding agents' questions.

use std::sync::Arc;
use std::time::Duration;

use nasiko_config::PushContent;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use super::{PushKind, PushMessage, PushSender, PushTarget, message_id, notification_text};

/// How often the sweeper looks. A new request reaches the phone within about this, plus the relay.
const TICK: Duration = Duration::from_secs(2);
/// Requests announced at most this long after they were created. A request that waited longer
/// (the server was down, or push was just turned on) is not pushed late: the app shows it.
const FRESH_FOR: &str = "10 minutes";
/// Most requests one pass handles of each kind; the rest wait for the next tick.
const BATCH: i64 = 50;

/// Starts the sweeper when the sender can send. Called once per process; the leader lock keeps
/// it to one replica.
pub fn spawn(db: PgPool, sender: Arc<dyn PushSender>, content: PushContent) {
    if !sender.enabled() {
        return;
    }
    const LOCK: nasiko_leader::LockKey = nasiko_leader::LockKey::named("server.push_sweeper");
    tokio::spawn(async move {
        tracing::info!("push sweeper started");
        nasiko_leader::every(db.clone(), LOCK, TICK, || async {
            if let Err(error) = sweep(&db, sender.as_ref(), content).await {
                tracing::warn!(%error, "push sweeper tick failed");
            }
        })
        .await;
    });
}

#[derive(sqlx::FromRow)]
struct NewRequest {
    id: Uuid,
    kind: String,
    owner_user_id: Uuid,
    question: Value,
    agent_name: String,
}

#[derive(sqlx::FromRow)]
struct Settled {
    id: Uuid,
    owner_user_id: Uuid,
}

/// One pass: announce what is new, then take down what was answered. The sweeper runs it every
/// tick; tests run it directly.
pub async fn sweep(
    db: &PgPool,
    sender: &dyn PushSender,
    content: PushContent,
) -> Result<(), sqlx::Error> {
    announce_new(db, sender, content).await?;
    clear_settled(db, sender).await
}

async fn announce_new(
    db: &PgPool,
    sender: &dyn PushSender,
    content: PushContent,
) -> Result<(), sqlx::Error> {
    let rows: Vec<NewRequest> = sqlx::query_as(&format!(
        "SELECT r.id, r.kind, r.owner_user_id, r.question,
                COALESCE(NULLIF(a.display_name, ''), a.name) AS agent_name
           FROM hitl_requests r
           JOIN agents a ON a.id = r.agent_id
          WHERE r.status = 'pending' AND r.pushed_at IS NULL
            AND r.created_at > now() - interval '{FRESH_FOR}'
          ORDER BY r.created_at
          LIMIT {BATCH}"
    ))
    .fetch_all(db)
    .await?;
    for row in rows {
        let targets = targets_of(db, row.owner_user_id).await?;
        if targets.is_empty() {
            // Nobody to tell, now or when it settles.
            mark(db, row.id, "pushed_at = now(), push_cleared_at = now()").await?;
            continue;
        }
        let (title, body) = notification_text(content, &row.agent_name, &row.kind, &row.question);
        let message = PushMessage {
            id: message_id(row.id, PushKind::Request),
            kind: PushKind::Request,
            request_id: row.id,
            title: Some(title),
            body: Some(body),
            badge: pending_count(db, row.owner_user_id).await?,
            targets,
        };
        sender.send(db, &message).await?;
        mark(db, row.id, "pushed_at = now()").await?;
    }
    Ok(())
}

async fn clear_settled(db: &PgPool, sender: &dyn PushSender) -> Result<(), sqlx::Error> {
    let rows: Vec<Settled> = sqlx::query_as(&format!(
        "SELECT id, owner_user_id FROM hitl_requests
          WHERE pushed_at IS NOT NULL AND push_cleared_at IS NULL AND status <> 'pending'
          ORDER BY updated_at
          LIMIT {BATCH}"
    ))
    .fetch_all(db)
    .await?;
    for row in rows {
        let targets = targets_of(db, row.owner_user_id).await?;
        if !targets.is_empty() {
            let message = PushMessage {
                id: message_id(row.id, PushKind::Cleared),
                kind: PushKind::Cleared,
                request_id: row.id,
                title: None,
                body: None,
                badge: pending_count(db, row.owner_user_id).await?,
                targets,
            };
            sender.send(db, &message).await?;
        }
        mark(db, row.id, "push_cleared_at = now()").await?;
    }
    Ok(())
}

/// The person's paired phones that registered a push address.
async fn targets_of(db: &PgPool, user_id: Uuid) -> Result<Vec<PushTarget>, sqlx::Error> {
    let rows: Vec<(Uuid, String, String)> = sqlx::query_as(
        "SELECT id, push_service, push_token FROM user_devices
          WHERE user_id = $1 AND revoked_at IS NULL AND push_token IS NOT NULL",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(device_id, service, token)| PushTarget {
            device_id,
            service,
            token,
        })
        .collect())
}

async fn pending_count(db: &PgPool, user_id: Uuid) -> Result<u32, sqlx::Error> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM hitl_requests WHERE owner_user_id = $1 AND status = 'pending'",
    )
    .bind(user_id)
    .fetch_one(db)
    .await?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// `set` is one of this file's fixed column lists, never input.
async fn mark(db: &PgPool, id: Uuid, set: &'static str) -> Result<(), sqlx::Error> {
    sqlx::query(&format!("UPDATE hitl_requests SET {set} WHERE id = $1"))
        .bind(id)
        .execute(db)
        .await?;
    Ok(())
}
