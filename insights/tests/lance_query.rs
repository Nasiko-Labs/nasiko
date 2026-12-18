//! Live cold-tier tests for `insights_lance_query` (TECH-2026-050 A3). They write a small Lance
//! `trace_usage` dataset to a temp directory, then run the real DataFusion engine over it, so they
//! prove the guarantees that the guard's unit tests cannot: scope filtering from identity, the
//! `cold_max` cutoff (INS-6), content-column exclusion (INS-8), and the typed result envelope.
//!
//! No Postgres is touched — the engine reads the cold tier through the event store, which needs a
//! pool only to exist, never to connect. These run on the normal `cargo test` set.

use std::sync::Arc;

use arrow_array::{
    ArrayRef, BooleanArray, Float64Array, Int32Array, Int64Array, RecordBatch, StringArray,
    TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::{TimeZone, Utc};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use nasiko_event_store::{EventStore, TieringConfig, cold};
use nasiko_insights::catalog::TierBounds;
use nasiko_insights::lance_query::{LanceQueryInput, run};
use nasiko_insights::scope::Scope;
use nasiko_insights::spec::LANCE_DATASETS;

const USER_A: u128 = 0xA;
const USER_B: u128 = 0xB;

/// 2024-03-01, within the test query's 10-year window and before the `cold_max` the tests set.
fn row_micros() -> i64 {
    Utc.with_ymd_and_hms(2024, 3, 1, 0, 0, 0)
        .unwrap()
        .timestamp_micros()
}

/// An event store pointing at `cold_path` with a pool that never connects (the engine only reads
/// Lance files; it never queries Postgres).
fn store_at(cold_path: &str) -> EventStore {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://nasiko:nasiko@127.0.0.1:1/none")
        .expect("lazy pool");
    EventStore::new(
        pool,
        TieringConfig {
            cold_path: cold_path.to_string(),
            ..Default::default()
        },
    )
}

/// Write a two-row `trace_usage` dataset: one row for user A, one for user B, same cost each.
async fn write_two_users(cold_path: &str) {
    let schema = (LANCE_DATASETS
        .iter()
        .find(|d| d.name == "trace_usage")
        .unwrap()
        .schema)();
    let a = Uuid::from_u128(USER_A).to_string();
    let b = Uuid::from_u128(USER_B).to_string();
    let n = 2;
    let arrays: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|f| match f.name().as_str() {
            "user_id" => Arc::new(StringArray::from(vec![a.clone(), b.clone()])) as ArrayRef,
            "cost_usd" => Arc::new(Float64Array::from(vec![1.0, 2.0])) as ArrayRef,
            "started_at" | "materialized_at" => Arc::new(
                TimestampMicrosecondArray::from(vec![row_micros(); n]).with_timezone("UTC"),
            ) as ArrayRef,
            "metadata" => Arc::new(StringArray::from(vec!["secret-a", "secret-b"])) as ArrayRef,
            _ => filler(f.data_type(), n),
        })
        .collect();
    let batch = RecordBatch::try_new(schema.clone(), arrays).expect("batch");
    let uri = cold::dataset_uri(cold_path, "trace_usage");
    cold::append(uri.as_str(), batch, &["user_id"])
        .await
        .expect("write cold dataset");
}

/// A non-null array of the right type so every column (nullable or not) has a value.
fn filler(ty: &DataType, n: usize) -> ArrayRef {
    match ty {
        DataType::Utf8 => Arc::new(StringArray::from(vec![""; n])),
        DataType::Int32 => Arc::new(Int32Array::from(vec![0; n])),
        DataType::Int64 => Arc::new(Int64Array::from(vec![0i64; n])),
        DataType::Float64 => Arc::new(Float64Array::from(vec![0.0; n])),
        DataType::Boolean => Arc::new(BooleanArray::from(vec![false; n])),
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            Arc::new(TimestampMicrosecondArray::from(vec![0i64; n]).with_timezone("UTC"))
        }
        other => panic!("test filler has no case for {other:?}"),
    }
}

/// Bounds that put `cold_max` far in the future, so the 2024 rows are inside the cold tier.
fn bounds_future() -> TierBounds {
    TierBounds::new([(
        "trace_usage".to_string(),
        Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap(),
    )])
}

/// A member query: one open-ended lower bound is enough, since the scope view bounds the scan to
/// the member's own rows.
fn spend_by_user() -> LanceQueryInput {
    LanceQueryInput {
        sql: "SELECT user_id, sum(cost_usd) AS cost FROM trace_usage \
              WHERE started_at > now() - interval '3650 days' GROUP BY 1"
            .to_string(),
        validate: false,
    }
}

/// The same, bounded on both ends, so a superuser scan passes the INS-7 bounded-scan check. The
/// aggregate keeps the `cost_usd` name so the result column maps back to its exposed unit.
fn spend_bounded() -> LanceQueryInput {
    LanceQueryInput {
        sql: "SELECT user_id, sum(cost_usd) AS cost_usd FROM trace_usage \
              WHERE started_at > now() - interval '3650 days' AND started_at < now() GROUP BY 1"
            .to_string(),
        validate: false,
    }
}

#[tokio::test]
async fn a_member_sees_only_their_own_cold_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    let res = run(
        &store,
        &bounds_future(),
        &spend_by_user(),
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect("query runs");

    assert_eq!(
        res.rows.len(),
        1,
        "member sees only their row: {:?}",
        res.rows
    );
    assert_eq!(
        res.rows[0]["user_id"],
        serde_json::json!(Uuid::from_u128(USER_A).to_string())
    );
    assert_eq!(res.meta.source, "lance:trace_usage");
}

#[tokio::test]
async fn a_superuser_sees_every_cold_row() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    // A superuser scan is bounded here by the time range, so INS-7 admits it.
    let res = run(
        &store,
        &bounds_future(),
        &spend_bounded(),
        &Scope::superuser(),
    )
    .await
    .expect("query runs");

    assert_eq!(
        res.rows.len(),
        2,
        "superuser sees both rows: {:?}",
        res.rows
    );
    let cost = res
        .columns
        .iter()
        .find(|c| c.name == "cost_usd")
        .expect("a cost_usd column");
    assert_eq!(cost.unit.as_deref(), Some("usd"), "cost carries its unit");
}

#[tokio::test]
async fn rows_newer_than_cold_max_are_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    // cold_max in 2023, before the rows' 2024 timestamp: the Lance tool returns only `< cold_max`
    // so the hot tier is never double-counted (INS-6).
    let bounds = TierBounds::new([(
        "trace_usage".to_string(),
        Utc.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
    )]);
    let res = run(&store, &bounds, &spend_bounded(), &Scope::superuser())
        .await
        .expect("query runs");
    assert!(
        res.rows.is_empty(),
        "nothing is at/after cold_max: {:?}",
        res.rows
    );
}

#[tokio::test]
async fn a_content_column_is_not_queryable() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    // `metadata` is written to the cold dataset but excluded from the exposed columns (INS-8), so
    // the scoped view does not carry it and a query naming it fails to resolve.
    let input = LanceQueryInput {
        sql: "SELECT metadata FROM trace_usage WHERE started_at > now() - interval '3650 days' AND started_at < now()"
            .to_string(),
        validate: false,
    };
    let err = run(&store, &bounds_future(), &input, &Scope::superuser())
        .await
        .expect_err("a content column must not resolve");
    assert_eq!(err.code, "undefined_column", "{err:?}");
}

#[tokio::test]
async fn validate_plans_without_running() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    let input = LanceQueryInput {
        validate: true,
        ..spend_bounded()
    };
    let res = run(&store, &bounds_future(), &input, &Scope::superuser())
        .await
        .expect("validate succeeds");
    assert!(res.rows.is_empty(), "validate runs nothing");
    assert!(res.plan.is_some(), "validate returns a plan");
}

#[tokio::test]
async fn an_unbounded_superuser_scan_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    // Only an upper bound on time, no id filter: open-ended across every user (INS-7).
    let input = LanceQueryInput {
        sql: "SELECT count(*) FROM trace_usage WHERE started_at < now()".to_string(),
        validate: false,
    };
    let err = run(&store, &bounds_future(), &input, &Scope::superuser())
        .await
        .expect_err("an unbounded all-rows scan must be refused");
    assert_eq!(err.code, "rejected");
    assert!(err.message.contains("narrow"), "{err:?}");
}

#[tokio::test]
async fn a_filter_on_someone_else_is_refused_and_on_yourself_runs() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let a = Uuid::from_u128(USER_A);
    let b = Uuid::from_u128(USER_B);
    let filtered = |user: Uuid| LanceQueryInput {
        sql: format!(
            "SELECT count(*) AS n FROM trace_usage \
             WHERE started_at > now() - interval '3650 days' AND user_id = '{user}'"
        ),
        validate: false,
    };

    let err = run(&store, &bounds_future(), &filtered(b), &Scope::member(a))
        .await
        .expect_err("another user's id is outside a member's scope");
    assert_eq!(err.code, "not_permitted", "{err:?}");

    let own = run(&store, &bounds_future(), &filtered(a), &Scope::member(a))
        .await
        .expect("a member may filter on themselves");
    assert_eq!(own.rows[0]["n"], 1, "{:?}", own.rows);
}

#[tokio::test]
async fn the_raw_dataset_behind_the_view_cannot_be_named() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let input = LanceQueryInput {
        sql: "SELECT count(*) FROM __ins_raw_trace_usage \
              WHERE started_at > now() - interval '3650 days'"
            .to_string(),
        validate: false,
    };
    let err = run(
        &store,
        &bounds_future(),
        &input,
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect_err("the unscoped provider is never reachable");
    assert_eq!(err.code, "rejected", "{err:?}");
}
