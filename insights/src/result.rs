//! The insights query tools' result and error contract (TECH-2026-050 §4.3, INS-9, INS-10,
//! INS-13). `insights_pg_query` and `insights_lance_query` both return one [`QueryResult`] and
//! publish its JSON schema as their `outputSchema`, so a dashboard or the OpenUI DSL binds to
//! either tool without per-tool code. `insights_catalog` has its own shape
//! ([`crate::catalog::Catalog`]).
//!
//! **Transport.** A successful call is an MCP tool result whose `structuredContent` is the
//! [`QueryResult`] (and whose text is the same JSON, for clients that read only text). A failed
//! call is marked `isError: true` and its `structuredContent` is still a [`QueryResult`]: empty
//! `rows` and `columns`, with [`QueryResult::error`] set. The error lives inside the envelope
//! because some clients check `structuredContent` against the `outputSchema` even when `isError` is
//! true.
//!
//! **Values.** `rows` are objects keyed by column name; `columns` gives the column order. Numbers
//! are JSON numbers (`numeric` is sent as a float); timestamps are RFC 3339 strings in UTC; dates
//! are `YYYY-MM-DD`; ids (uuids) are strings; `jsonb` is inlined JSON; a value that cannot be
//! rendered is `null`. [`ColumnMeta::ty`] uses Postgres type names for both tools: `bool`,
//! `int2`, `int4`, `int8`, `float4`, `float8`, `numeric`, `text`, `uuid`, `date`, `timestamp`,
//! `timestamptz`, `jsonb`. [`ColumnMeta::unit`] is one of the spec's units (`usd`, `tokens`,
//! `ms`, `bytes`, `count`), present only when the column is a declared column of a relation the
//! query read.
//!
//! **Stability.** This is a published contract: change it only by adding optional fields. A
//! breaking change ships as a new tool name. Conforming examples of every form are in
//! `tests/snapshots/mock_*.json`, checked against this type by `tests/contract_snapshots.rs`.

use std::time::Duration;

use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// `meta.source` begins with the store read: `postgres` or `lance`, then `:` and the relations read
/// when they are known (`postgres:insights.trace_spend`, `lance:tool_calls,trace_usage`).
pub const SOURCE_POSTGRES: &str = "postgres";
pub const SOURCE_LANCE: &str = "lance";

/// One result row: column name to value.
pub type Row = Map<String, Value>;

/// What `insights_pg_query` and `insights_lance_query` return, on success and on failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QueryResult {
    /// The rows, each an object keyed by column name; empty for `validate: true` and on an error.
    pub rows: Vec<Row>,
    /// Each column's name, type and unit, in output order.
    pub columns: Vec<ColumnMeta>,
    /// Where the numbers came from, how fresh they are, and whether they were cut.
    pub meta: Meta,
    /// Only for `validate: true`: the planner's estimate; nothing was executed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    /// Reserved for paging; always absent in phase 1, where a result over the row cap is cut and
    /// `meta.truncated` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Only on a failed call (the tool result is then `isError`): what went wrong and how to fix
    /// it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<QueryError>,
}

impl QueryResult {
    /// The envelope of a failed call: no rows or columns, and the error.
    pub fn failed(source: impl Into<String>, error: QueryError, took: Duration) -> Self {
        Self {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: Meta {
                source: source.into(),
                tier_range: None,
                scanned_rows: None,
                freshness: Utc::now(),
                truncated: false,
                took_ms: took.as_millis() as u64,
            },
            plan: None,
            next_cursor: None,
            error: Some(error),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ColumnMeta {
    pub name: String,
    /// A Postgres type name (`int8`, `float8`, `text`, `timestamptz`, …) for both tools.
    #[serde(rename = "type")]
    pub ty: String,
    /// `usd`, `tokens`, `ms`, `bytes` or `count`, when the column is a declared column of a
    /// relation the query read; absent for computed or renamed columns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Meta {
    /// The store and the relations read, so an answer can say where its numbers came from.
    pub source: String,
    /// The time range of the tier that was read; `null` when not reported. A Lance read ends
    /// (`to`, exclusive) just after the `cold_max` of the datasets read; older rows can still be in
    /// Postgres, so it does not mean the range is complete. An open end is `null`.
    pub tier_range: Option<TierRange>,
    /// Rows read from storage to answer the query, when the store reports it; `null` otherwise.
    pub scanned_rows: Option<u64>,
    /// How current the data is: the read time for Postgres, the newest tiered row for Lance.
    pub freshness: DateTime<Utc>,
    /// True when the result had more rows than the cap and was cut.
    pub truncated: bool,
    pub took_ms: u64,
}

/// A time range; a `null` end is open.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TierRange {
    /// Inclusive.
    pub from: Option<DateTime<Utc>>,
    /// Exclusive.
    pub to: Option<DateTime<Utc>>,
}

/// The planner's estimate for `validate: true`; `null` where the engine gives none.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct Plan {
    pub est_rows: Option<f64>,
    pub est_cost: Option<f64>,
}

/// A failed call, written for the agent to read, fix and retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct QueryError {
    /// What kind of failure: `invalid_sql`, `not_allowed`, `unknown_relation`, `unknown_column`,
    /// `narrow_query`, `timeout`, `resource_exhausted`, `scan_limit`, `query_failed`,
    /// `invalid_arguments`, `not_permitted`, `rate_limited` or `internal`. Read it as a string: a
    /// new code may be added.
    pub code: String,
    pub message: String,
    /// How to fix it: a did-you-mean and the valid columns, or the rule to follow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    /// The 1-based character position in the SQL where the error was found.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i32>,
    /// Postgres's SQLSTATE (`42703`, `42P01`, `42601`, …) when Postgres raised the error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sqlstate: Option<String>,
}

impl QueryError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            hint: None,
            position: None,
            sqlstate: None,
        }
    }

    pub(crate) fn rejected(message: impl Into<String>) -> Self {
        Self::new("rejected", message)
    }
}

/// The values of [`QueryError::code`].
pub mod code {
    /// The SQL does not parse.
    pub const INVALID_SQL: &str = "invalid_sql";
    /// The guard refused the query: not one SELECT, a relation or function that is not allowed.
    pub const NOT_ALLOWED: &str = "not_allowed";
    pub const UNKNOWN_RELATION: &str = "unknown_relation";
    pub const UNKNOWN_COLUMN: &str = "unknown_column";
    /// A Lance query must be narrowed: a time filter, or an id filter for an all-rows scan.
    pub const NARROW_QUERY: &str = "narrow_query";
    pub const TIMEOUT: &str = "timeout";
    /// The query ran out of its memory budget.
    pub const RESOURCE_EXHAUSTED: &str = "resource_exhausted";
    /// The query would scan more rows than allowed.
    pub const SCAN_LIMIT: &str = "scan_limit";
    /// Any other error from the query engine; the message says what.
    pub const QUERY_FAILED: &str = "query_failed";
    /// The tool's arguments do not match its input schema.
    pub const INVALID_ARGUMENTS: &str = "invalid_arguments";
    /// The caller may not do this: use the insights tools at all (an inactive account, someone
    /// else's agent), or filter on a user outside the users their account can see.
    pub const NOT_PERMITTED: &str = "not_permitted";
    pub const RATE_LIMITED: &str = "rate_limited";
    /// A failure the caller cannot fix by changing the query; try again later.
    pub const INTERNAL: &str = "internal";
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_result_is_the_envelope_with_only_the_error() {
        let failed = QueryResult::failed(
            SOURCE_LANCE,
            QueryError::new(code::TIMEOUT, "too slow"),
            Duration::from_millis(7),
        );
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["rows"], serde_json::json!([]));
        assert_eq!(json["columns"], serde_json::json!([]));
        assert_eq!(json["meta"]["source"], "lance");
        assert_eq!(json["meta"]["took_ms"], 7);
        assert_eq!(json["error"]["code"], "timeout");
        assert!(json.get("plan").is_none() && json.get("next_cursor").is_none());
    }

    #[test]
    fn meta_always_carries_tier_range_and_scanned_rows() {
        let failed = QueryResult::failed(
            SOURCE_POSTGRES,
            QueryError::new(code::INTERNAL, "x"),
            Duration::ZERO,
        );
        let meta = serde_json::to_value(&failed.meta).unwrap();
        assert!(meta.get("tier_range").is_some_and(Value::is_null), "{meta}");
        assert!(
            meta.get("scanned_rows").is_some_and(Value::is_null),
            "{meta}"
        );
    }
}
