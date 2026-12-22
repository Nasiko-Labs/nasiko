//! `TierBounds::load` and `catalog::load` against a real Postgres (a fresh database with every OSS
//! migration, dropped afterwards). Needs Postgres at `TEST_PG_URL` (default the infra compose one).

use chrono::{DateTime, Duration, TimeZone, Utc};
use nasiko_insights::catalog::{self, TierBounds};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

fn admin_url() -> String {
    std::env::var("TEST_PG_URL")
        .unwrap_or_else(|_| "postgres://nasiko:nasiko@localhost:5432/nasiko_dev".into())
}

async fn admin() -> PgConnection {
    PgConnection::connect(&admin_url())
        .await
        .expect("postgres up?")
}

async fn fresh_db(name: &str) -> PgPool {
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&mut admin().await)
        .await
        .unwrap();
    let base = admin_url().rsplit_once('/').unwrap().0.to_string();
    let pool = PgPool::connect(&format!("{base}/{name}")).await.unwrap();
    sqlx::migrate!("../migrations").run(&pool).await.unwrap();
    pool
}

async fn drop_db(pool: PgPool, name: &str) {
    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)"))
        .execute(&mut admin().await)
        .await
        .unwrap();
}

async fn batch(db: &PgPool, table: &str, max_ts: DateTime<Utc>, state: &str) {
    sqlx::query(
        "INSERT INTO tier_batches (table_name, batch_id, row_count, min_ts, max_ts, state) \
         VALUES ($1, $2, 1, $3, $3, $4)",
    )
    .bind(table)
    .bind(Uuid::new_v4())
    .bind(max_ts)
    .bind(state)
    .execute(db)
    .await
    .unwrap();
}

fn day(d: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, d, 0, 0, 0).unwrap()
}

#[tokio::test]
async fn bounds_are_each_tables_newest_live_batch() {
    let name = format!("insights_{}", Uuid::new_v4().simple());
    let db = fresh_db(&name).await;
    batch(&db, "tool_calls", day(10), "live").await;
    batch(&db, "tool_calls", day(12), "live").await;
    batch(&db, "tool_calls", day(12) + Duration::days(2), "writing").await;
    batch(&db, "flows", day(3), "live").await;

    let bounds = TierBounds::load(&db).await.unwrap();
    assert_eq!(bounds.cold_max("tool_calls"), Some(day(12)));
    assert_eq!(bounds.cold_max("flows"), Some(day(3)));
    assert_eq!(bounds.cold_max("trace_usage"), None);
    assert_eq!(bounds.writing("tool_calls").len(), 1);
    assert!(bounds.writing("flows").is_empty());

    let catalog = catalog::load(&db).await.unwrap();
    let entry = |n: &str| catalog.lance.iter().find(|d| d.name == n).unwrap().clone();
    assert_eq!(entry("tool_calls").cold_max, Some(day(12)));
    assert_eq!(entry("flow_participants").cold_max, Some(day(3)));
    assert_eq!(entry("trace_usage").cold_max, None);

    drop_db(db, &name).await;
}
