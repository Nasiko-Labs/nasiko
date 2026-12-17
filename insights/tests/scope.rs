//! The `insights.*` views and the `insights_ro` role against a real Postgres
//! (TECH-2026-050 A1, NAS-2058): a caller reading as `insights_ro` sees only the rows
//! its scope allows and cannot touch a base table. Fresh DB per test, all oss migrations.
//! Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

fn admin_url() -> String {
    std::env::var("TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

async fn fresh_db() -> PgPool {
    let admin = admin_url();
    let name = format!("insights_{}", Uuid::new_v4().simple());
    let mut c = PgConnection::connect(&admin).await.expect("postgres up?");
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut c)
        .await
        .unwrap();
    let base = admin.rsplit_once('/').unwrap().0;
    let pool = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
    sqlx::migrate!("../migrations").run(&pool).await.unwrap();
    pool
}

async fn add_user(db: &PgPool) -> Uuid {
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO users (id, username, email) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(id.to_string())
        .bind(format!("{id}@t"))
        .execute(db)
        .await
        .unwrap();
    id
}

/// One hot `trace_usage` row attributed to `user_id` (NULL for an unattributed row).
async fn add_trace(db: &PgPool, trace_id: &str, user_id: Option<Uuid>) {
    sqlx::query(
        "INSERT INTO trace_usage (trace_id, agent_name, user_id, started_at) \
         VALUES ($1, 'agent-x', $2, now())",
    )
    .bind(trace_id)
    .bind(user_id)
    .execute(db)
    .await
    .unwrap();
}

/// One chat message in a session owned by `user_id`. chat_messages has no user_id of its
/// own, so this exercises the view's join to chat_sessions.
async fn add_chat(db: &PgPool, session_id: &str, user_id: Uuid) {
    sqlx::query(
        "INSERT INTO chat_sessions (session_id, user_id, title) VALUES ($1, $2, 't') \
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session_id)
    .bind(user_id)
    .execute(db)
    .await
    .unwrap();
    sqlx::query("INSERT INTO chat_messages (session_id, role, content) VALUES ($1, 'user', 'hi')")
        .bind(session_id)
        .execute(db)
        .await
        .unwrap();
}

/// Count rows of `relation` as `insights_ro` would, with the given scope GUCs set for the
/// read transaction. Returns the SQL error (e.g. permission denied) when the read is refused.
async fn count_as_ro(
    db: &PgPool,
    relation: &str,
    user_ids: &str,
    scope_all: bool,
    unattributed: bool,
) -> Result<i64, sqlx::Error> {
    let mut tx = db.begin().await?;
    // Scope first, then drop to the restricted role for the read itself.
    sqlx::query("SELECT set_config('insights.user_ids', $1, true)")
        .bind(user_ids)
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('insights.scope_all', $1, true)")
        .bind(if scope_all { "1" } else { "0" })
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT set_config('insights.unattributed', $1, true)")
        .bind(if unattributed { "1" } else { "0" })
        .execute(&mut *tx)
        .await?;
    sqlx::query("SET LOCAL ROLE insights_ro")
        .execute(&mut *tx)
        .await?;
    let row: (i64,) = sqlx::query_as(&format!("SELECT count(*) FROM {relation}"))
        .fetch_one(&mut *tx)
        .await?;
    tx.rollback().await?;
    Ok(row.0)
}

async fn seed(db: &PgPool) -> (Uuid, Uuid) {
    let a = add_user(db).await;
    let b = add_user(db).await;
    add_trace(db, "a-1", Some(a)).await;
    add_trace(db, "a-2", Some(a)).await;
    add_trace(db, "b-1", Some(b)).await;
    add_trace(db, "nobody-1", None).await; // unattributed
    (a, b)
}

#[tokio::test]
async fn member_sees_only_their_own_rows() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let n = count_as_ro(&db, "insights.trace_usage", &a.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(n, 2, "member A should see only their 2 rows");
}

#[tokio::test]
async fn all_history_view_is_scoped_too() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let n = count_as_ro(&db, "insights.trace_spend", &a.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(
        n, 2,
        "the all-history spend view scopes to the member as well"
    );
}

#[tokio::test]
async fn unattributed_rows_are_admin_only() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    // A member never sees the NULL-user row.
    let member = count_as_ro(&db, "insights.trace_usage", &a.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(member, 2);
    // An admin asking only for the unattributed rows sees the one NULL-user row.
    let admin = count_as_ro(&db, "insights.trace_usage", "", false, true)
        .await
        .unwrap();
    assert_eq!(admin, 1);
}

#[tokio::test]
async fn fleet_admin_sees_everyone() {
    let db = fresh_db().await;
    seed(&db).await;
    let n = count_as_ro(&db, "insights.trace_usage", "", true, true)
        .await
        .unwrap();
    assert_eq!(n, 4, "scope_all sees every row, unattributed included");
}

#[tokio::test]
async fn unscoped_session_sees_nothing() {
    let db = fresh_db().await;
    seed(&db).await;
    let n = count_as_ro(&db, "insights.trace_usage", "", false, false)
        .await
        .unwrap();
    assert_eq!(n, 0, "no scope set must fail closed");
}

#[tokio::test]
async fn chat_messages_scopes_through_its_session() {
    let db = fresh_db().await;
    let (a, b) = seed(&db).await;
    add_chat(&db, "sess-a", a).await;
    add_chat(&db, "sess-b", b).await;
    let n = count_as_ro(&db, "insights.chat_messages", &a.to_string(), false, false)
        .await
        .unwrap();
    assert_eq!(n, 1, "member A sees only their own session's message");
}

#[tokio::test]
async fn raw_base_table_is_denied() {
    let db = fresh_db().await;
    seed(&db).await;
    // Even unscoped, insights_ro has no grant on the base table.
    let err = count_as_ro(&db, "public.trace_usage", "", true, true)
        .await
        .expect_err("insights_ro must not read base tables");
    let msg = err.to_string().to_lowercase();
    assert!(
        msg.contains("permission denied"),
        "expected permission denied, got: {msg}"
    );
}
