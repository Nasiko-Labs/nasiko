//! The bounds every insights query runs under (TECH-2026-050 §8). The query tools enforce these
//! values and the catalog and tool descriptions print them, so an agent is told exactly what it
//! will hit.

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Limits {
    /// Postgres `statement_timeout` for one `insights_pg_query` call, in milliseconds.
    pub pg_timeout_ms: u64,
    /// Wall-clock budget for one `insights_lance_query` call, in milliseconds.
    pub lance_timeout_ms: u64,
    /// Most rows one call returns; a longer result is cut and marked `truncated`.
    pub max_rows: u64,
    /// A guidance ceiling for how many rows a Lance query should scan. It is not a hard counter;
    /// the real bounds are the required time filter, the bounded-memory engine (which spills to
    /// disk) and the timeout. Shown to the agent so it filters tightly.
    pub lance_max_scanned_rows: u64,
    /// Every Lance query must filter on each dataset's time column.
    pub lance_requires_time_filter: bool,
    /// Longest time range a Lance query may cover without an `=` or `IN` filter on `user_id`,
    /// `agent_id` or `session_id`; a longer one is refused (INS-7).
    pub lance_max_days_without_id_filter: u32,
    /// `insights_pg_query` calls one workspace runs at once.
    pub pg_concurrent_calls: u32,
    /// `insights_lance_query` calls one workspace runs at once.
    pub lance_concurrent_calls: u32,
    /// Times an agent should fix a rejected query and try again before it reads the catalog or
    /// asks the user.
    pub max_retries: u32,
}

pub const LIMITS: Limits = Limits {
    pg_timeout_ms: 5_000,
    lance_timeout_ms: 10_000,
    max_rows: 10_000,
    lance_max_scanned_rows: 5_000_000,
    lance_requires_time_filter: true,
    lance_max_days_without_id_filter: 31,
    pg_concurrent_calls: 4,
    lance_concurrent_calls: 2,
    max_retries: 2,
};
