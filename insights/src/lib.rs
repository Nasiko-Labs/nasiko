//! Read-only insights over the lakehouse for agents (TECH-2026-050, phase 1).
//!
//! Three tools answer insight questions without new server code per question:
//! [`CATALOG_TOOL`] says what can be queried, [`PG_QUERY_TOOL`] runs one SELECT on the hot tier
//! and its rollups (the `insights.*` Postgres views), and [`LANCE_QUERY_TOOL`] runs DataFusion
//! SQL over the cold tier (the Lance datasets).
//!
//! [`spec`] is the contract every piece reads, so none of them can drift apart:
//! - the `insights.*` views' migration creates exactly [`spec::PG_VIEWS`], column for column;
//! - the Lance query engine registers exactly [`spec::LANCE_DATASETS`], projecting only their
//!   exposed columns;
//! - the query tools enforce [`limits::LIMITS`] and take their descriptions from [`describe`];
//! - [`catalog`] is built from the spec plus each dataset's tier boundary;
//! - both query tools return [`result::QueryResult`], the published result and error contract;
//! - both apply the caller's [`scope::Scope`], resolved from identity, never from arguments.

pub mod catalog;
pub mod describe;
pub mod lance_query;
pub mod limits;
pub mod metrics;
pub mod pg_query;
pub mod result;
pub mod scope;
mod scoped_table;
pub mod spec;

/// Describes what the other two tools can query.
pub const CATALOG_TOOL: &str = "insights_catalog";
/// One read-only SELECT over the `insights.*` Postgres views.
pub const PG_QUERY_TOOL: &str = "insights_pg_query";
/// DataFusion SQL over the Lance datasets.
pub const LANCE_QUERY_TOOL: &str = "insights_lance_query";
