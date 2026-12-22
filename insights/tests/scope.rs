//! The `insights.*` views and the `insights_ro` role against a real Postgres
//! (TECH-2026-050 A1, NAS-2058): a caller reading as `insights_ro` sees only the rows
//! its scope allows and cannot touch a base table. Fresh DB per test, all oss migrations.
//! Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use serde_json::Value;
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

/// A transaction reading as `insights_ro` with the given scope GUCs set.
async fn begin_as_ro(
    db: &PgPool,
    user_ids: &str,
    scope_all: bool,
    unattributed: bool,
) -> Result<sqlx::Transaction<'static, sqlx::Postgres>, sqlx::Error> {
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
    Ok(tx)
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
    let mut tx = begin_as_ro(db, user_ids, scope_all, unattributed).await?;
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

/// The tables `plan` reads from end to end, leaving out the parts of it that never ran.
fn whole_table_reads(plan: &Value, found: &mut Vec<String>) {
    if plan["Actual Loops"].as_f64() == Some(0.0) {
        return;
    }
    if plan["Node Type"] == "Seq Scan" {
        found.push(plan["Relation Name"].as_str().unwrap_or("?").to_string());
    }
    for child in plan["Plans"].as_array().into_iter().flatten() {
        whole_table_reads(child, found);
    }
}

/// A view that cannot find the caller's rows through an index reads everyone's, on every query and
/// for each side of a join. With sequential scans off, Postgres still uses one where no index fits,
/// so any that ran is a view whose scope no index matches.
#[tokio::test]
async fn every_view_finds_the_callers_rows_through_an_index() {
    let db = fresh_db().await;
    let (a, b) = seed(&db).await;
    let mut unindexed = Vec::new();
    for view in nasiko_insights::spec::PG_VIEWS {
        for (who, ids, unattributed) in [
            ("member", a.to_string(), false),
            ("admin", format!("{a},{b}"), true),
        ] {
            let mut tx = begin_as_ro(&db, &ids, false, unattributed).await.unwrap();
            sqlx::query("SET LOCAL enable_seqscan = off")
                .execute(&mut *tx)
                .await
                .unwrap();
            let plan: Value = sqlx::query_scalar(&format!(
                "EXPLAIN (ANALYZE, FORMAT JSON) SELECT * FROM {}",
                view.name
            ))
            .fetch_one(&mut *tx)
            .await
            .unwrap();
            let mut read = Vec::new();
            whole_table_reads(&plan[0]["Plan"], &mut read);
            if !read.is_empty() {
                unindexed.push(format!("{who}, {}: {read:?}", view.name));
            }
        }
    }
    assert!(unindexed.is_empty(), "\n  {}", unindexed.join("\n  "));
}

/// `insights.trace_spend` spells out both halves of `public.trace_spend` to reach their indexes, so
/// a change to one must be made to the other: a superuser must read the same rows from both.
#[tokio::test]
async fn the_all_history_view_is_public_trace_spend_column_for_column() {
    let db = fresh_db().await;
    let (a, _b) = seed(&db).await;
    let nil = Uuid::nil();
    for (user, agent, model) in [(a, Uuid::new_v4(), "gpt-4o"), (nil, nil, "")] {
        sqlx::query(
            "INSERT INTO trace_usage_daily (day, user_id, agent_id, agent_name, source, model,
                 provider, traces, input_tokens, output_tokens, cost_usd, latency_sum,
                 latency_count, tool_call_count, error_count)
             VALUES (current_date - 40, $1, $2, 'agent-x', 'platform', $3, $3, 3, 5, 7, 11, 13, 2, 17, 1)",
        )
        .bind(user)
        .bind(agent)
        .bind(model)
        .execute(&db)
        .await
        .unwrap();
    }
    let columns: String = sqlx::query_scalar(
        "SELECT string_agg(quote_ident(column_name), ', ' ORDER BY ordinal_position)
           FROM information_schema.columns
          WHERE table_schema = 'insights' AND table_name = 'trace_spend'",
    )
    .fetch_one(&db)
    .await
    .unwrap();
    let (rows, different): (i64, i64) = {
        let mut tx = db.begin().await.unwrap();
        sqlx::query("SELECT set_config('insights.scope_all', '1', true)")
            .execute(&mut *tx)
            .await
            .unwrap();
        sqlx::query_as(&format!(
            "WITH ours AS (SELECT {columns} FROM insights.trace_spend),
                  theirs AS (SELECT {columns} FROM public.trace_spend)
             SELECT (SELECT count(*) FROM ours),
                    (SELECT count(*) FROM ((TABLE ours EXCEPT ALL TABLE theirs)
                                 UNION ALL (TABLE theirs EXCEPT ALL TABLE ours)) d)"
        ))
        .fetch_one(&mut *tx)
        .await
        .unwrap()
    };
    assert_eq!((rows, different), (6, 0));
}
