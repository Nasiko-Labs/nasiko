#![recursion_limit = "256"]
//! Live cold-tier tests for `insights_lance_query` (TECH-2026-050 A3). They write a small Lance
//! `trace_usage` dataset to a temp directory, then run the real DataFusion engine over it, so they
//! prove the guarantees that the guard's unit tests cannot: scope filtering from identity, the
//! `cold_max` cutoff (INS-6), content-column exclusion (INS-8), and the typed result envelope.
//!
//! No Postgres is touched — the engine reads the cold tier through the event store, which needs a
//! pool only to exist, never to connect. These run on the normal `cargo test` set, except
//! `the_tool_reads_an_object_store_cold_path`, which needs an `s3://` or `gs://` root and is
//! `#[ignore]`d (NAS-2064).

use std::{collections::HashMap, sync::Arc};

use arrow_array::{
    ArrayRef, BooleanArray, Decimal128Array, Float64Array, Int32Array, Int64Array, RecordBatch,
    StringArray, TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::{TimeZone, Utc};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use nasiko_event_store::{EventStore, TieringConfig, cold};
use nasiko_insights::catalog::TierBounds;
use nasiko_insights::lance_query::{LanceQueryInput, run, run_with_limits};
use nasiko_insights::limits::{LIMITS, Limits};
use nasiko_insights::result::code;
use nasiko_insights::scope::Scope;
use nasiko_insights::spec::{LANCE_DATASETS, LanceDataset};

const USER_A: u128 = 0xA;
const USER_B: u128 = 0xB;

/// 2024-03-01, within the test query's 10-year window and before the `cold_max` the tests set.
fn row_micros() -> i64 {
    Utc.with_ymd_and_hms(2024, 3, 1, 0, 0, 0)
        .unwrap()
        .timestamp_micros()
}

/// Where the cold datasets live: a root path plus the object-store options needed to reach it
/// (empty for a local directory, so a plain `&str` converts).
#[derive(Clone, Default)]
struct ColdRoot {
    path: String,
    opts: HashMap<String, String>,
}

impl From<&str> for ColdRoot {
    fn from(path: &str) -> Self {
        Self {
            path: path.to_string(),
            opts: HashMap::new(),
        }
    }
}

impl From<&ColdRoot> for ColdRoot {
    fn from(root: &ColdRoot) -> Self {
        root.clone()
    }
}

/// An event store pointing at `cold` with a pool that never connects (the engine only reads
/// Lance files; it never queries Postgres).
fn store_at(cold: impl Into<ColdRoot>) -> EventStore {
    let cold = cold.into();
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://nasiko:nasiko@127.0.0.1:1/none")
        .expect("lazy pool");
    EventStore::new(
        pool,
        TieringConfig {
            cold_path: cold.path,
            storage_options: cold.opts,
            ..Default::default()
        },
    )
}

/// Write `n` rows of `dataset`: the given columns as given, the time columns at [`row_micros`], and
/// every other column a filler value.
async fn write_rows(
    cold: impl Into<ColdRoot>,
    dataset: &str,
    n: usize,
    given: Vec<(&str, ArrayRef)>,
) {
    // The dataset's own indexes, as the tiering writer builds them.
    let spec = LANCE_DATASETS.iter().find(|d| d.name == dataset).unwrap();
    write_rows_indexed(cold, spec, n, given, spec.indexes).await;
}

/// [`write_rows`] with only the given indexes.
async fn write_rows_indexed(
    cold: impl Into<ColdRoot>,
    spec: &LanceDataset,
    n: usize,
    given: Vec<(&str, ArrayRef)>,
    indexes: &[&str],
) {
    let cold = cold.into();
    let schema = (spec.schema)();
    let arrays: Vec<ArrayRef> = schema
        .fields()
        .iter()
        .map(|f| match given.iter().find(|(name, _)| name == f.name()) {
            Some((_, array)) => Arc::clone(array),
            None if matches!(f.data_type(), DataType::Timestamp(..)) => Arc::new(
                TimestampMicrosecondArray::from(vec![row_micros(); n]).with_timezone("UTC"),
            ) as ArrayRef,
            None => filler(f.data_type(), n),
        })
        .collect();
    let batch = RecordBatch::try_new(schema.clone(), arrays).expect("batch");
    let loc = cold::Loc {
        uri: cold::dataset_uri(&cold.path, spec.name),
        opts: cold.opts,
    };
    cold::append_indexed(loc, batch, indexes, &[spec.time_column])
        .await
        .expect("write cold dataset");
}

fn strings(values: &[&str]) -> ArrayRef {
    Arc::new(StringArray::from(values.to_vec()))
}

/// Write a two-row `trace_usage` dataset: trace `t-a` for user A costing 1.0, trace `t-b` for user
/// B costing 2.0.
async fn write_two_users(cold_path: impl Into<ColdRoot>) {
    let a = Uuid::from_u128(USER_A).to_string();
    let b = Uuid::from_u128(USER_B).to_string();
    write_rows(
        cold_path,
        "trace_usage",
        2,
        vec![
            ("user_id", strings(&[&a, &b])),
            ("trace_id", strings(&["t-a", "t-b"])),
            ("cost_usd", Arc::new(Float64Array::from(vec![1.0, 2.0]))),
            ("metadata", strings(&["secret-a", "secret-b"])),
        ],
    )
    .await;
}

/// Write three `tool_calls` rows: two in user A's trace `t-a`, one in user B's trace `t-b`.
async fn write_tool_calls(cold_path: impl Into<ColdRoot>) {
    let a = Uuid::from_u128(USER_A).to_string();
    let b = Uuid::from_u128(USER_B).to_string();
    write_rows(
        cold_path,
        "tool_calls",
        3,
        vec![
            ("user_id", strings(&[&a, &a, &b])),
            ("trace_id", strings(&["t-a", "t-a", "t-b"])),
            ("call_id", strings(&["c1", "c2", "c3"])),
            ("arguments", strings(&["secret", "secret", "secret"])),
        ],
    )
    .await;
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
        DataType::Decimal128(precision, scale) => decimals(&vec![0; n], *precision, *scale),
        other => panic!("test filler has no case for {other:?}"),
    }
}

fn decimals(unscaled: &[i128], precision: u8, scale: i8) -> ArrayRef {
    Arc::new(
        Decimal128Array::from(unscaled.to_vec())
            .with_precision_and_scale(precision, scale)
            .expect("valid decimal type"),
    )
}

/// Where the cold tier ends in most tests: far in the future, so the 2024 rows are inside it.
fn cold_end() -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2030, 1, 1, 0, 0, 0).unwrap()
}

/// Bounds that put both datasets' `cold_max` at [`cold_end`].
fn bounds_future() -> TierBounds {
    TierBounds::new([
        ("trace_usage".to_string(), cold_end()),
        ("tool_calls".to_string(), cold_end()),
    ])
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

/// The same over one month around the rows, so a superuser scan passes INS-7's 31-day window. The
/// aggregate keeps the `cost_usd` name so the result column maps back to its exposed unit.
fn spend_bounded() -> LanceQueryInput {
    LanceQueryInput {
        sql: "SELECT user_id, sum(cost_usd) AS cost_usd FROM trace_usage \
              WHERE started_at >= TIMESTAMP '2024-02-15 00:00:00' AND started_at < TIMESTAMP '2024-03-15 00:00:00' GROUP BY 1"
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

    // cold_max in 2023, before the rows' 2024 timestamp: the Lance tool returns only `<= cold_max`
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
        sql: "SELECT metadata FROM trace_usage WHERE started_at >= TIMESTAMP '2024-02-15 00:00:00' AND started_at < TIMESTAMP '2024-03-15 00:00:00'"
            .to_string(),
        validate: false,
    };
    let err = run(&store, &bounds_future(), &input, &Scope::superuser())
        .await
        .expect_err("a content column must not resolve");
    assert_eq!(err.code, code::UNKNOWN_COLUMN, "{err:?}");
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
    assert_eq!(err.code, code::NARROW_QUERY);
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
    assert_eq!(err.code, code::NOT_PERMITTED, "{err:?}");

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
    assert_eq!(err.code, code::UNKNOWN_RELATION, "{err:?}");
}

/// `token_usage.cost_usd` is a `Decimal128(18, 8)` in Lance; it and a sum over it come back as JSON
/// numbers typed `numeric`, not as null.
#[tokio::test]
async fn a_decimal_cost_comes_back_as_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    let a = Uuid::from_u128(USER_A).to_string();
    write_rows(
        cold_path,
        "token_usage",
        2,
        vec![
            ("user_id", strings(&[&a, &a])),
            // 1.25 and 0.00000003 USD at scale 8.
            ("cost_usd", decimals(&[125_000_000, 3], 18, 8)),
        ],
    )
    .await;
    let store = store_at(cold_path);
    let bounds = TierBounds::new([("token_usage".to_string(), cold_end())]);
    let input = LanceQueryInput {
        sql: "SELECT cost_usd, sum(cost_usd) OVER () AS total FROM token_usage \
              WHERE created_at > now() - interval '3650 days' ORDER BY cost_usd DESC"
            .to_string(),
        validate: false,
    };
    let res = run(
        &store,
        &bounds,
        &input,
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect("query runs");

    assert_eq!(res.rows[0]["cost_usd"], serde_json::json!(1.25));
    assert_eq!(res.rows[1]["cost_usd"], serde_json::json!(0.00000003));
    let total = res.rows[0]["total"].as_f64().expect("the sum is a number");
    assert!((total - 1.25000003).abs() < 1e-12, "{total}");
    let cost = res.columns.iter().find(|c| c.name == "cost_usd").unwrap();
    assert_eq!(cost.unit.as_deref(), Some("usd"));
}

/// The PR 1456 finding: a nested `WITH` bound to the raw provider's name made the guard exempt a
/// sibling reference to it, which DataFusion resolved to the unscoped dataset, so member A read
/// user B's row and the excluded `metadata` column. It must be refused, not answered.
#[tokio::test]
async fn a_nested_with_cannot_reach_the_raw_dataset() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let input = LanceQueryInput {
        sql: "SELECT r.user_id, r.metadata \
              FROM (WITH __ins_raw_trace_usage AS (SELECT 1 AS x) \
                    SELECT x FROM __ins_raw_trace_usage) s \
              CROSS JOIN __ins_raw_trace_usage r CROSS JOIN trace_usage t \
              WHERE t.started_at > now() - interval '3650 days'"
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
    .expect_err("another user's rows and content are never returned");
    assert_eq!(err.code, code::UNKNOWN_RELATION, "{err:?}");
    assert!(err.message.contains("reserved"), "{err:?}");
}

#[tokio::test]
async fn a_join_reads_each_dataset_through_its_own_scoped_view() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    write_tool_calls(cold_path).await;
    let store = store_at(cold_path);
    let join = LanceQueryInput {
        sql: "SELECT tu.trace_id, count(tc.call_id) AS calls \
              FROM trace_usage tu JOIN tool_calls tc ON tc.trace_id = tu.trace_id \
              WHERE tu.started_at >= TIMESTAMP '2024-02-15 00:00:00' \
                AND tu.started_at < TIMESTAMP '2024-03-15 00:00:00' \
                AND tc.started_at >= TIMESTAMP '2024-02-15 00:00:00' \
                  AND tc.started_at < TIMESTAMP '2024-03-15 00:00:00' \
              GROUP BY tu.trace_id ORDER BY tu.trace_id"
            .to_string(),
        validate: false,
    };

    let member = run(
        &store,
        &bounds_future(),
        &join,
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect("a member's join runs");
    assert_eq!(member.meta.source, "lance:tool_calls,trace_usage");
    assert_eq!(member.rows.len(), 1, "{:?}", member.rows);
    assert_eq!(member.rows[0]["trace_id"], "t-a");
    assert_eq!(member.rows[0]["calls"], 2);

    let all = run(&store, &bounds_future(), &join, &Scope::superuser())
        .await
        .expect("a bounded superuser join runs");
    let calls: Vec<_> = all.rows.iter().map(|r| r["calls"].clone()).collect();
    assert_eq!(calls, vec![serde_json::json!(2), serde_json::json!(1)]);
}

#[tokio::test]
async fn order_by_survives_the_row_cap_and_a_trailing_semicolon_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    for (direction, first) in [("DESC", USER_B), ("ASC", USER_A)] {
        let input = LanceQueryInput {
            sql: format!(
                "SELECT user_id, cost_usd FROM trace_usage \
                 WHERE started_at >= TIMESTAMP '2024-02-15 00:00:00' AND started_at < TIMESTAMP '2024-03-15 00:00:00' \
                 ORDER BY cost_usd {direction}; -- most expensive first"
            ),
            validate: false,
        };
        let res = run(&store, &bounds_future(), &input, &Scope::superuser())
            .await
            .expect("query runs");
        assert_eq!(res.rows.len(), 2);
        assert_eq!(
            res.rows[0]["user_id"],
            serde_json::json!(Uuid::from_u128(first).to_string()),
            "{direction}: {:?}",
            res.rows
        );
    }
}

#[tokio::test]
async fn meta_reports_where_the_cold_tier_ends_and_the_rows_scanned() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    let res = run(
        &store,
        &bounds_future(),
        &spend_bounded(),
        &Scope::superuser(),
    )
    .await
    .expect("query runs");
    let range = res
        .meta
        .tier_range
        .clone()
        .expect("a Lance read reports its tier");
    let end = nasiko_insights::catalog::cold_end(cold_end());
    assert_eq!((range.from, range.to), (None, Some(end)));
    assert_eq!(res.meta.freshness, end);
    assert_eq!(res.meta.scanned_rows, Some(2), "{:?}", res.meta);

    // A dataset with nothing tiered yet has no cold tier to report.
    let empty = TierBounds::new([]);
    let res = run(&store, &empty, &spend_bounded(), &Scope::superuser())
        .await
        .expect("query runs");
    assert_eq!(res.meta.tier_range, None);
    assert!(res.rows.is_empty());
}

#[tokio::test]
async fn explain_returns_the_plan_as_rows() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let input = LanceQueryInput {
        sql: format!("EXPLAIN {}", spend_bounded().sql),
        validate: false,
    };
    let res = run(&store, &bounds_future(), &input, &Scope::superuser())
        .await
        .expect("explain runs");
    let names: Vec<&str> = res.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["plan_type", "plan"]);
    assert!(!res.rows.is_empty());
}

#[tokio::test]
async fn the_newest_tiered_row_at_cold_max_is_returned() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);

    // Tiering records `cold_max` as the newest tiered row's own time, and that row has left
    // Postgres, so Lance must return it.
    let at_rows = Utc.timestamp_micros(row_micros()).unwrap();
    let bounds = TierBounds::new([("trace_usage".to_string(), at_rows)]);
    let res = run(&store, &bounds, &spend_bounded(), &Scope::superuser())
        .await
        .expect("query runs");
    assert_eq!(
        res.rows.len(),
        2,
        "rows at cold_max are cold: {:?}",
        res.rows
    );
    let range = res.meta.tier_range.clone().expect("a tier range");
    assert_eq!(range.from, None);
    assert_eq!(
        range.to,
        Some(nasiko_insights::catalog::cold_end(at_rows)),
        "the range ends just after the newest tiered row"
    );
}

/// A batch's rows reach Lance before they leave Postgres; until it finishes they count as hot only.
#[tokio::test]
async fn rows_of_an_unfinished_batch_are_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    let user = Uuid::from_u128(USER_A).to_string();
    let (live, writing) = (Uuid::from_u128(1), Uuid::from_u128(2));
    write_rows(
        cold_path,
        "trace_usage",
        2,
        vec![
            ("user_id", strings(&[&user, &user])),
            ("trace_id", strings(&["t-live", "t-writing"])),
            (
                "batch_id",
                strings(&[&live.to_string(), &writing.to_string()]),
            ),
            ("cost_usd", Arc::new(Float64Array::from(vec![1.0, 2.0]))),
        ],
    )
    .await;
    let store = store_at(cold_path);
    let bounds = bounds_future().with_writing("trace_usage", vec![writing]);
    let res = run(&store, &bounds, &spend_bounded(), &Scope::superuser())
        .await
        .expect("query runs");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0]["cost_usd"].as_f64(), Some(1.0));
}

/// The query shapes the TRD's POC proved (§4.3): a weekly `date_trunc` series, a CTE with a
/// `row_number()` top-N, and `HAVING`, each through the scoped views.
#[tokio::test]
async fn the_trd_query_shapes_run() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    write_tool_calls(cold_path).await;
    let store = store_at(cold_path);
    let range = "started_at >= TIMESTAMP '2024-02-15 00:00:00' AND started_at < TIMESTAMP '2024-03-15 00:00:00'";
    let shapes = [
        format!(
            "SELECT date_trunc('week', started_at) AS week, sum(cost_usd) AS cost \
             FROM trace_usage WHERE {range} GROUP BY 1 ORDER BY 1"
        ),
        format!(
            "WITH ranked AS (SELECT user_id, cost_usd, \
               row_number() OVER (ORDER BY cost_usd DESC) AS rn FROM trace_usage WHERE {range}) \
             SELECT user_id, cost_usd FROM ranked WHERE rn <= 1"
        ),
        format!(
            "SELECT trace_id, count(*) AS n FROM tool_calls WHERE {range} \
             GROUP BY trace_id HAVING count(*) > 1"
        ),
    ];
    for sql in shapes {
        let input = LanceQueryInput {
            sql: sql.clone(),
            validate: false,
        };
        let res = run(&store, &bounds_future(), &input, &Scope::superuser())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        assert_eq!(res.rows.len(), 1, "{sql}: {:?}", res.rows);
    }
}

/// §7 and the test plan: the scope filter is pushed into the Lance scan, not applied after it.
#[tokio::test]
async fn explain_shows_the_scope_filter_in_the_lance_scan() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let input = LanceQueryInput {
        sql: format!("EXPLAIN {}", spend_by_user().sql),
        validate: false,
    };
    let member = Uuid::from_u128(USER_A).to_string();
    let res = run(
        &store,
        &bounds_future(),
        &input,
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect("explain runs");
    let physical = res
        .rows
        .iter()
        .find(|r| r["plan_type"] == "physical_plan")
        .and_then(|r| r["plan"].as_str())
        .expect("a physical plan");
    let scan = physical
        .lines()
        .find(|l| l.contains("LanceRead") || l.contains("FilteredRead") || l.contains("LanceScan"))
        .unwrap_or_else(|| panic!("no Lance scan in:\n{physical}"));
    assert!(
        scan.contains(&member),
        "scope not pushed into the scan:\n{physical}"
    );
}

#[tokio::test]
async fn a_call_that_scans_past_the_limit_is_stopped() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let limited = |max: u64| Limits {
        lance_max_scanned_rows: max,
        ..LIMITS
    };

    let err = run_with_limits(
        &store,
        &bounds_future(),
        &spend_bounded(),
        &Scope::superuser(),
        &limited(1),
    )
    .await
    .expect_err("two rows scanned is over a limit of one");
    assert_eq!(err.code, code::SCAN_LIMIT, "{err:?}");
    assert!(err.hint.is_some(), "{err:?}");

    let res = run_with_limits(
        &store,
        &bounds_future(),
        &spend_bounded(),
        &Scope::superuser(),
        &limited(2),
    )
    .await
    .expect("at the limit runs");
    assert_eq!(res.meta.scanned_rows, Some(2));
}

#[tokio::test]
async fn an_all_users_range_over_31_days_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    write_two_users(cold_path).await;
    let store = store_at(cold_path);
    let wide = LanceQueryInput {
        sql: "SELECT count(*) FROM trace_usage \
              WHERE started_at >= TIMESTAMP '2024-01-01 00:00:00' \
                AND started_at < TIMESTAMP '2024-06-01 00:00:00'"
            .to_string(),
        validate: false,
    };
    let err = run(&store, &bounds_future(), &wide, &Scope::superuser())
        .await
        .expect_err("five months across every user");
    assert_eq!(err.code, code::NARROW_QUERY, "{err:?}");

    // The same range is fine for a member, whose rows are already narrowed to their own.
    run(
        &store,
        &bounds_future(),
        &wide,
        &Scope::member(Uuid::from_u128(USER_A)),
    )
    .await
    .expect("a member's own five months run");
}

/// The object-store root for [`the_tool_reads_an_object_store_cold_path`]: `INSIGHTS_TEST_COLD_PATH`
/// plus a fresh prefix per run, with the same options the server builds for an `s3://` cold path
/// (`oss/server/src/state.rs::cold_storage_options`), read from the same `S3_*` variables. A
/// `gs://` path gets no options: GCS reads Application Default Credentials.
fn object_store_root() -> ColdRoot {
    let base = std::env::var("INSIGHTS_TEST_COLD_PATH").expect(
        "set INSIGHTS_TEST_COLD_PATH to an s3:// or gs:// root, e.g. s3://nasiko/insights-test",
    );
    let path = format!("{}/{}", base.trim_end_matches('/'), Uuid::new_v4());
    let mut opts = HashMap::new();
    if path.starts_with("s3://") {
        let env = |key: &str, default: &str| std::env::var(key).unwrap_or_else(|_| default.into());
        let endpoint = env("S3_ENDPOINT", "http://localhost:9000");
        for (k, v) in [
            ("aws_access_key_id", env("S3_ACCESS_KEY", "nasiko")),
            ("aws_secret_access_key", env("S3_SECRET_KEY", "nasiko123")),
            ("aws_region", env("S3_REGION", "us-east-1")),
            ("allow_http", endpoint.starts_with("http://").to_string()),
            ("aws_endpoint", endpoint),
            ("aws_virtual_hosted_style_request", "false".into()),
        ] {
            opts.insert(k.to_string(), v);
        }
    }
    ColdRoot { path, opts }
}

/// NAS-2064 (TECH-2026-050 A7): the tool on a real object store, not a temp directory. The
/// `trace_usage` rows go in over three appends, as daily tiering writes them, so the BTREE index is
/// built on the first and brought up to date over the object store on the others. Then the same
/// guarantees the local tests prove: scope, the `cold_max` cutoff, a join, and the scope filter
/// pushed into the Lance scan.
#[tokio::test]
#[ignore = "needs object storage: set INSIGHTS_TEST_COLD_PATH (and S3_* for s3://)"]
async fn the_tool_reads_an_object_store_cold_path() {
    let root = object_store_root();
    let a = Uuid::from_u128(USER_A).to_string();
    let b = Uuid::from_u128(USER_B).to_string();
    for (user, trace, cost) in [(&a, "t-a", 1.0), (&b, "t-b", 2.0), (&a, "t-a", 4.0)] {
        write_rows(
            &root,
            "trace_usage",
            1,
            vec![
                ("user_id", strings(&[user])),
                ("trace_id", strings(&[trace])),
                ("cost_usd", Arc::new(Float64Array::from(vec![cost]))),
            ],
        )
        .await;
    }
    write_tool_calls(&root).await;
    let store = store_at(&root);
    let member = Scope::member(Uuid::from_u128(USER_A));

    let own = run(&store, &bounds_future(), &spend_by_user(), &member)
        .await
        .expect("a member's query runs on the object store");
    assert_eq!(
        own.rows.len(),
        1,
        "member sees only their row: {:?}",
        own.rows
    );
    assert_eq!(own.rows[0]["user_id"], serde_json::json!(a));
    assert_eq!(
        own.rows[0]["cost"],
        serde_json::json!(5.0),
        "both of A's appends"
    );

    let all = run(
        &store,
        &bounds_future(),
        &spend_bounded(),
        &Scope::superuser(),
    )
    .await
    .expect("a bounded superuser query runs");
    assert_eq!(
        all.rows.len(),
        2,
        "a superuser sees both users: {:?}",
        all.rows
    );

    let before_rows = TierBounds::new([(
        "trace_usage".to_string(),
        Utc.with_ymd_and_hms(2023, 1, 1, 0, 0, 0).unwrap(),
    )]);
    let cut = run(&store, &before_rows, &spend_bounded(), &Scope::superuser())
        .await
        .expect("query runs");
    assert!(
        cut.rows.is_empty(),
        "rows after cold_max leak: {:?}",
        cut.rows
    );

    let join = LanceQueryInput {
        sql: "SELECT tu.trace_id, count(tc.call_id) AS calls \
              FROM trace_usage tu JOIN tool_calls tc ON tc.trace_id = tu.trace_id \
              WHERE tu.started_at > now() - interval '3650 days' \
                AND tc.started_at > now() - interval '3650 days' \
              GROUP BY tu.trace_id"
            .to_string(),
        validate: false,
    };
    let joined = run(&store, &bounds_future(), &join, &member)
        .await
        .expect("a member's join runs on the object store");
    assert_eq!(joined.rows.len(), 1, "{:?}", joined.rows);
    assert_eq!(joined.rows[0]["trace_id"], "t-a");
    // Two `trace_usage` rows for t-a times two `tool_calls` rows.
    assert_eq!(joined.rows[0]["calls"], 4);

    let explain = LanceQueryInput {
        sql: format!("EXPLAIN {}", spend_by_user().sql),
        validate: false,
    };
    let plan = run(&store, &bounds_future(), &explain, &member)
        .await
        .expect("explain runs");
    let physical = plan
        .rows
        .iter()
        .find(|r| r["plan_type"] == "physical_plan")
        .and_then(|r| r["plan"].as_str())
        .expect("a physical plan");
    let scan = physical
        .lines()
        .find(|l| l.contains("LanceRead") || l.contains("FilteredRead") || l.contains("LanceScan"))
        .unwrap_or_else(|| panic!("no Lance scan in:\n{physical}"));
    assert!(
        scan.contains(&a),
        "scope not pushed into the scan:\n{physical}"
    );
    eprintln!("physical plan on {}:\n{physical}", root.path);
}

/// The physical plan of `sql` under `scope`: every line, so a test can find the Lance scan and
/// the index query under it.
async fn physical_plan(store: &EventStore, sql: &str, scope: &Scope) -> String {
    let explain = LanceQueryInput {
        sql: format!("EXPLAIN {sql}"),
        validate: false,
    };
    let res = run(store, &bounds_future(), &explain, scope)
        .await
        .unwrap_or_else(|e| panic!("explain of {sql} fails: {e:?}"));
    res.rows
        .iter()
        .find(|r| r["plan_type"] == "physical_plan")
        .and_then(|r| r["plan"].as_str())
        .expect("a physical plan")
        .to_string()
}

/// NAS-2064 (TECH-2026-050 A7): the scope filter and the key filters an agent adds are answered by
/// the dataset's BTREE indexes, not by reading every row. Each case names the index lookups its
/// `ScalarIndexQuery` must hold: a member's `=`, an admin's `IN (...) OR IS NULL` (members plus
/// unattributed rows), a key filter combined with either, an `OR` across two indexed columns, a
/// `LIKE` prefix, and both sides of a join.
#[tokio::test]
async fn scope_and_key_filters_are_answered_by_btree_indexes() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    let a = Uuid::from_u128(USER_A).to_string();
    let b = Uuid::from_u128(USER_B).to_string();
    let agent = Uuid::from_u128(0xA6).to_string();
    write_rows(
        cold_path,
        "trace_usage",
        3,
        vec![
            (
                "user_id",
                Arc::new(StringArray::from(vec![
                    Some(a.as_str()),
                    Some(b.as_str()),
                    None,
                ])),
            ),
            ("agent_id", strings(&[&agent, &agent, ""])),
            ("session_id", strings(&["s1", "s2", "s3"])),
            ("trace_id", strings(&["t-a", "t-b", "t-x"])),
        ],
    )
    .await;
    write_tool_calls(cold_path).await;
    let store = store_at(cold_path);
    let member = Scope::member(Uuid::from_u128(USER_A));
    let admin = Scope::members(vec![Uuid::from_u128(USER_A), Uuid::from_u128(USER_B)]);
    let superuser = Scope::superuser();
    let window = "started_at >= TIMESTAMP '2024-02-15 00:00:00' \
                  AND started_at < TIMESTAMP '2024-03-15 00:00:00'";
    let count =
        |filter: &str| format!("SELECT count(*) AS n FROM trace_usage WHERE {window}{filter}");
    let cases: Vec<(&str, &Scope, String, Vec<String>)> = vec![
        (
            "member scope",
            &member,
            count(""),
            vec![format!("user_id = {a}")],
        ),
        (
            "admin scope",
            &admin,
            count(""),
            vec![
                format!("user_id = {a}"),
                format!("user_id = {b}"),
                "user_id IS NULL".into(),
            ],
        ),
        (
            "member scope and agent_id",
            &member,
            count(&format!(" AND agent_id = '{agent}'")),
            vec![format!("user_id = {a}"), format!("agent_id = {agent}")],
        ),
        (
            "admin scope and session_id",
            &admin,
            count(" AND session_id = 's1'"),
            vec!["user_id IS NULL".into(), "session_id = s1".into()],
        ),
        (
            "agent_id OR session_id",
            &superuser,
            count(&format!(" AND (agent_id = '{agent}' OR session_id = 's3')")),
            vec![format!("agent_id = {agent}"), "session_id = s3".into()],
        ),
        (
            "session_id LIKE prefix",
            &superuser,
            count(" AND session_id LIKE 's1%'"),
            vec!["session_id LIKE 's1%'".into()],
        ),
    ];
    for (label, scope, sql, lookups) in cases {
        let plan = physical_plan(&store, &sql, scope).await;
        let index = plan
            .lines()
            .find(|l| l.contains("ScalarIndexQuery"))
            .unwrap_or_else(|| panic!("{label}: no index lookup, a full scan:\n{plan}"));
        for lookup in lookups {
            assert!(
                index.contains(&lookup),
                "{label}: `{lookup}` not answered by an index:\n{plan}"
            );
        }
    }

    // A join: each side reads its own dataset through the member's scope, and each scan looks the
    // member up in that dataset's own `user_id` index.
    let join = "SELECT count(*) AS n FROM trace_usage tu JOIN tool_calls tc ON tc.trace_id = tu.trace_id \
                WHERE tu.started_at >= TIMESTAMP '2024-02-15 00:00:00' \
                  AND tc.started_at >= TIMESTAMP '2024-02-15 00:00:00'";
    let plan = physical_plan(&store, join, &member).await;
    let lookups = plan
        .lines()
        .filter(|l| l.contains("ScalarIndexQuery") && l.contains(&format!("user_id = {a}")))
        .count();
    assert_eq!(
        lookups, 2,
        "both sides of the join use their index:\n{plan}"
    );
}

/// NAS-2135: a time bound alone skips the data outside it. Two appends, as two tiering runs write
/// them: a thousand rows from 2021 and a thousand from 2024. A superuser's one-month query in 2024
/// has no key filter, so only the time column's zone map can narrow the scan: it must read the
/// 2024 rows and not the 2021 ones, and say so in its plan.
#[tokio::test]
async fn a_time_bound_alone_skips_the_rows_outside_it() {
    let dir = tempfile::tempdir().unwrap();
    let cold_path = dir.path().to_str().unwrap();
    let a = Uuid::from_u128(USER_A).to_string();
    let n = 1000;
    for year in [2021, 2024] {
        let at = Utc.with_ymd_and_hms(year, 3, 1, 0, 0, 0).unwrap();
        write_rows(
            cold_path,
            "trace_usage",
            n,
            vec![
                ("user_id", strings(&vec![a.as_str(); n])),
                (
                    "started_at",
                    Arc::new(
                        TimestampMicrosecondArray::from(vec![at.timestamp_micros(); n])
                            .with_timezone("UTC"),
                    ),
                ),
            ],
        )
        .await;
    }
    let store = store_at(cold_path);
    let sql = "SELECT count(*) AS n FROM trace_usage \
               WHERE started_at >= TIMESTAMP '2024-02-15 00:00:00' \
                 AND started_at < TIMESTAMP '2024-03-15 00:00:00'";
    let superuser = Scope::superuser();

    let res = run(
        &store,
        &bounds_future(),
        &LanceQueryInput {
            sql: sql.to_string(),
            validate: false,
        },
        &superuser,
    )
    .await
    .expect("a one-month superuser query runs");
    assert_eq!(res.rows[0]["n"], 1000, "{:?}", res.rows);
    assert_eq!(
        res.meta.scanned_rows,
        Some(1000),
        "the 2021 rows were read too: the time bound did not prune the scan"
    );

    let plan = physical_plan(&store, sql, &superuser).await;
    let index = plan
        .lines()
        .find(|l| l.contains("ScalarIndexQuery"))
        .unwrap_or_else(|| panic!("no index lookup for the time bound:\n{plan}"));
    assert!(
        index.contains(&cold::zone_map_index_name("started_at")),
        "the time bound is not answered by the zone map:\n{plan}"
    );
}

/// A filter that fails on a row must not be tried on rows the caller cannot see: its error would
/// quote their values, or answer a yes/no question about them. New rows are unindexed until the
/// writer has indexed them, so the `user_id` index cannot be what keeps them apart.
#[tokio::test]
async fn an_error_never_tells_about_rows_out_of_scope() {
    let a = Uuid::from_u128(USER_A);
    let b = Uuid::from_u128(USER_B).to_string();
    let spec = LANCE_DATASETS
        .iter()
        .find(|d| d.name == "trace_usage")
        .unwrap();
    let mut leaks = Vec::new();
    for indexes in [spec.indexes, &[]] {
        let dir = tempfile::tempdir().unwrap();
        let cold = dir.path().to_str().unwrap();
        let mine = a.to_string();
        let given = vec![
            ("user_id", strings(&[&mine, &mine, &b, &b])),
            ("agent_name", strings(&["1", "1", "secret", "secret"])),
            (
                "cost_usd",
                Arc::new(Float64Array::from(vec![1.0, 1.0, 1000.0, 1000.0])) as ArrayRef,
            ),
        ];
        write_rows_indexed(cold, spec, 4, given, indexes).await;
        for filter in [
            // Quotes the value it fails on.
            "CAST(agent_name AS integer) = 1",
            // Fails if anyone spent more than 500.
            "1 / (CASE WHEN cost_usd > 500 THEN 0 ELSE 1 END) = 1",
            // The same beside filters the scan may run.
            "cost_usd > 0 AND (agent_name = '1' OR CAST(agent_name AS integer) = 1)",
        ] {
            let input = LanceQueryInput {
                sql: format!(
                    "SELECT count(*) AS n FROM trace_usage \
                     WHERE started_at > now() - interval '3650 days' AND {filter}"
                ),
                validate: false,
            };
            for scope in [Scope::member(a), Scope::members(vec![a])] {
                match run(&store_at(cold), &bounds_future(), &input, &scope).await {
                    Ok(r) => assert_eq!(r.rows[0]["n"], 2, "{filter}"),
                    Err(e) => leaks.push(format!(
                        "indexes {indexes:?}: {filter}\n    -> {}: {}",
                        e.code, e.message
                    )),
                }
            }
        }
    }
    assert!(leaks.is_empty(), "\n  {}", leaks.join("\n  "));
}
