//! Conforming examples of the query tools' result contract (TECH-2026-050 A8), one per form: a
//! Postgres result, a Lance result, a `validate: true` plan and a failed call. They are what the
//! dashboard and OpenUI DSL work build against before the tools are live, together with the tools'
//! published output schema (the JSON schema of [`QueryResult`]).
//!
//! Each example is the contract as specified, not what today's engines emit: it carries
//! `scanned_rows`, `tier_range`, Lance freshness and our own error codes. Each file must read back
//! as a [`QueryResult`] equal to the value written, so the examples cannot drift from the type.
//! After reviewing a change, accept it with
//! `UPDATE_SNAPSHOTS=1 cargo test -p nasiko-insights --test contract_snapshots`.

use std::path::PathBuf;

use chrono::{DateTime, TimeZone, Utc};
use nasiko_insights::result::{
    ColumnMeta, Meta, Plan, QueryError, QueryResult, Row, TierRange, code,
};
use serde_json::json;

fn check(name: &str, expected: &QueryResult) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/snapshots")
        .join(format!("{name}.json"));
    let actual = format!("{}\n", serde_json::to_string_pretty(expected).unwrap());
    if std::env::var_os("UPDATE_SNAPSHOTS").is_some() {
        std::fs::write(&path, &actual).expect("snapshot directory is writable");
        return;
    }
    let stored = std::fs::read_to_string(&path).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; run with UPDATE_SNAPSHOTS=1 to write it",
            path.display()
        )
    });
    // Compared as JSON values, not text: a row's key order depends on whether serde_json's
    // `preserve_order` is on in this build, and key order carries no meaning (`columns` does).
    let stored_value: serde_json::Value = serde_json::from_str(&stored).expect("valid JSON");
    assert!(
        stored_value == serde_json::to_value(expected).unwrap(),
        "{name} changed. Review the new example below, then accept it with \
         UPDATE_SNAPSHOTS=1.\n\n{actual}"
    );
    let read_back: QueryResult = serde_json::from_str(&stored).expect("the example parses");
    assert_eq!(&read_back, expected, "{name} does not read back as written");
}

fn at(rfc3339: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(rfc3339).unwrap().to_utc()
}

/// When the examples were read.
fn read_at() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 17, 9, 30, 0).unwrap()
}

/// `tool_calls`' and `trace_usage`'s boundary in these examples: the newest tiered row, and the
/// `hot_from` just after it (TECH-2026-050: hot_from = cold_max + 1 µs).
const COLD_MAX: &str = "2026-11-14T23:59:59.999999Z";
const HOT_FROM: &str = "2026-11-15T00:00:00Z";

fn column(name: &str, ty: &str, unit: Option<&str>) -> ColumnMeta {
    ColumnMeta {
        name: name.into(),
        ty: ty.into(),
        unit: unit.map(Into::into),
    }
}

fn row(value: serde_json::Value) -> Row {
    value.as_object().expect("a row is an object").clone()
}

/// The first `insights_pg_query` example: spend per agent from the all-history rollup.
#[test]
fn a_postgres_result() {
    check(
        "mock_pg_result",
        &QueryResult {
            rows: vec![
                row(json!({"agent_name": "support-triage", "cost_usd": 41.27, "traces": 1830})),
                row(json!({"agent_name": "code-review", "cost_usd": 18.9, "traces": 412})),
            ],
            columns: vec![
                column("agent_name", "text", None),
                column("cost_usd", "float8", Some("usd")),
                column("traces", "numeric", Some("count")),
            ],
            meta: Meta {
                source: "postgres:insights.trace_spend".into(),
                // A rollup over all history: both ends open.
                tier_range: Some(TierRange {
                    from: None,
                    to: None,
                }),
                // Postgres does not report rows scanned.
                scanned_rows: None,
                freshness: read_at(),
                truncated: false,
                took_ms: 38,
            },
            plan: None,
            next_cursor: None,
            error: None,
        },
    );
}

/// The first `insights_lance_query` example: p95 tool latency up to `tool_calls`' `hot_from`.
/// `calls` and `p95_ms` are computed, so they carry no unit.
#[test]
fn a_lance_result() {
    check(
        "mock_lance_result",
        &QueryResult {
            rows: vec![
                row(json!({"tool_name": "github.search_code", "calls": 9214, "p95_ms": 1840.0})),
                row(json!({"tool_name": "slack.post_message", "calls": 3120, "p95_ms": 612.5})),
            ],
            columns: vec![
                column("tool_name", "text", None),
                column("calls", "int8", None),
                column("p95_ms", "float8", None),
            ],
            meta: Meta {
                source: "lance:tool_calls".into(),
                tier_range: Some(TierRange {
                    from: None,
                    to: Some(at(HOT_FROM)),
                }),
                scanned_rows: Some(48_210),
                freshness: at(COLD_MAX),
                truncated: false,
                took_ms: 412,
            },
            plan: None,
            next_cursor: None,
            error: None,
        },
    );
}

/// `validate: true` on the hot rows of a time-split dataset: a plan, nothing run.
#[test]
fn a_validated_query() {
    check(
        "mock_validated",
        &QueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: Meta {
                source: "postgres:insights.trace_usage".into(),
                tier_range: Some(TierRange {
                    from: Some(at(HOT_FROM)),
                    to: None,
                }),
                scanned_rows: None,
                freshness: read_at(),
                truncated: false,
                took_ms: 6,
            },
            plan: Some(Plan {
                est_rows: Some(1240.0),
                est_cost: Some(318.42),
            }),
            next_cursor: None,
            error: None,
        },
    );
}

/// A failed `insights_pg_query` call: a mistyped column, with Postgres's SQLSTATE, a did-you-mean
/// and the position of `cost_usdd` in `SELECT agent_name, sum(cost_usdd) FROM
/// insights.trace_spend GROUP BY 1`.
#[test]
fn a_failed_query() {
    check(
        "mock_error",
        &QueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: Meta {
                source: "postgres".into(),
                tier_range: None,
                scanned_rows: None,
                freshness: read_at(),
                truncated: false,
                took_ms: 4,
            },
            plan: None,
            next_cursor: None,
            error: Some(QueryError {
                hint: Some(
                    "did you mean cost_usd? valid columns: agent_id, agent_name, \
                     cache_creation_tokens, cache_read_tokens, completion_cost_usd, cost_usd, \
                     error_count, input_tokens, latency_count, latency_sum, model, output_tokens, \
                     prompt_cost_usd, provider, source, tool_call_count, traces, ts, user_id"
                        .into(),
                ),
                position: Some(24),
                sqlstate: Some("42703".into()),
                ..QueryError::new(code::UNKNOWN_COLUMN, "column \"cost_usdd\" does not exist")
            }),
        },
    );
}
