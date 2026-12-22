#![recursion_limit = "256"]
//! The tier split end to end (TECH-2026-050 INS-6): a question asked of the hot rows before
//! tiering gets the same answer after it, asked as the catalog says — Lance plus Postgres over the
//! same full range (a row is in exactly one tier), or the tiered daily totals plus Postgres. Real
//! Postgres (a fresh database with every OSS migration) and a real tiering run into a temporary
//! Lance root.
//! Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use chrono::{DateTime, Utc};
use nasiko_event_store::{EventStore, TieringConfig};
use nasiko_insights::catalog::TierBounds;
use nasiko_insights::lance_query::{self, LanceQueryInput};
use nasiko_insights::pg_query::{self, PgQueryInput};
use nasiko_insights::result::QueryResult;
use nasiko_insights::scope::Scope;
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

fn admin_url() -> String {
    std::env::var("TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

async fn fresh_db() -> PgPool {
    let admin = admin_url();
    let name = format!("tiersplit_{}", Uuid::new_v4().simple());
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

/// One tool call `days_ago`, failed or not, taking `ms`.
async fn tool_call(db: &PgPool, user: Uuid, n: usize, days_ago: i32, status: &str, ms: i64) {
    sqlx::query(
        "INSERT INTO tool_calls (trace_id, call_id, user_id, agent_name, session_id, tool_name,
             status, duration_ms, started_at)
         VALUES ($1, 'c', $2, 'claude', 's1', 'Bash', $3, $4,
                 now() - make_interval(days => $5::int))",
    )
    .bind(format!("t{n}"))
    .bind(user)
    .bind(status)
    .bind(ms)
    .bind(days_ago)
    .execute(db)
    .await
    .unwrap();
}

/// `(calls, failures, total_ms)` from the first row of a result.
fn totals(r: &QueryResult) -> (i64, i64, i64) {
    let row = &r.rows[0];
    let get = |k: &str| row[k].as_i64().unwrap_or_else(|| panic!("{k} in {row:?}"));
    (get("calls"), get("failures"), get("total_ms"))
}

async fn pg(db: &PgPool, sql: &str, user: Uuid) -> (i64, i64, i64) {
    let input = PgQueryInput {
        sql: sql.into(),
        validate: false,
    };
    totals(
        &pg_query::run(db, &input, &Scope::member(user))
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}")),
    )
}

fn at(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn lance_plus_postgres_over_the_full_range_is_the_whole_answer() {
    let db = fresh_db().await;
    let me = add_user(&db).await;
    let other = add_user(&db).await;
    let calls = [
        (120, "ok", 7),
        (100, "error", 3),
        (95, "failed", 11),
        (92, "succeeded", 5),
        (10, "timed_out", 13),
        (3, "ok", 2),
    ];
    for (n, (days, status, ms)) in calls.into_iter().enumerate() {
        tool_call(&db, me, n, days, status, ms).await;
    }
    // Someone else's calls are in neither tier's answer.
    tool_call(&db, other, 100, 100, "error", 1000).await;
    tool_call(&db, other, 101, 3, "error", 1000).await;

    const FAILED: &str = "status IN ('error', 'failed', 'timed_out')";
    let all_hot = pg(
        &db,
        &format!(
            "SELECT count(*) AS calls, count(*) FILTER (WHERE {FAILED}) AS failures,
                    sum(duration_ms)::bigint AS total_ms FROM insights.tool_calls"
        ),
        me,
    )
    .await;
    assert_eq!(all_hot, (6, 3, 41));

    let dir = tempfile::tempdir().unwrap();
    let store = EventStore::new(
        db.clone(),
        TieringConfig {
            cold_path: dir.path().to_str().unwrap().into(),
            ..Default::default()
        },
    );
    store.run_once(Utc::now()).await.unwrap().unwrap();
    let bounds = TierBounds::load(&db).await.unwrap();
    assert!(bounds.cold_max("tool_calls").is_some(), "tool_calls tiered");
    let (from, to) = (
        at(Utc::now() - chrono::TimeDelta::days(3650)),
        at(Utc::now() + chrono::TimeDelta::days(1)),
    );

    let hot = pg(
        &db,
        &format!(
            "SELECT count(*) AS calls, count(*) FILTER (WHERE {FAILED}) AS failures,
                    COALESCE(sum(duration_ms), 0)::bigint AS total_ms
               FROM insights.tool_calls
              WHERE started_at >= '{from}' AND started_at < '{to}'"
        ),
        me,
    )
    .await;
    assert_eq!(hot.0, 2, "the two recent calls stay hot");

    let cold = lance_query::run(
        &store,
        &bounds,
        &LanceQueryInput {
            sql: format!(
                "SELECT count(*) AS calls,
                        CAST(sum(CASE WHEN {FAILED} THEN 1 ELSE 0 END) AS BIGINT) AS failures,
                        CAST(sum(duration_ms) AS BIGINT) AS total_ms
                   FROM tool_calls
                  WHERE started_at >= TIMESTAMP '{from}'
                    AND started_at < TIMESTAMP '{to}'"
            ),
            validate: false,
        },
        &Scope::member(me),
    )
    .await
    .unwrap_or_else(|e| panic!("lance: {e:?}"));
    let cold = totals(&cold);
    assert_eq!(cold.0, 4, "the four old calls moved to Lance");
    assert_eq!(
        (cold.0 + hot.0, cold.1 + hot.1, cold.2 + hot.2),
        all_hot,
        "Lance plus Postgres over the same range"
    );

    // The tiered part through the daily totals (INS-12): no Lance scan needed.
    let rolled = pg(
        &db,
        "SELECT sum(calls)::bigint AS calls, sum(failures)::bigint AS failures,
                sum(total_ms)::bigint AS total_ms
           FROM insights.tool_calls_daily",
        me,
    )
    .await;
    assert_eq!(rolled, cold, "the daily totals hold what Lance holds");
}
