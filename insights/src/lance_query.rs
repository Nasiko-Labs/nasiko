//! `insights_lance_query` (TECH-2026-050 A3, NAS-2060): run one read-only DataFusion `SELECT` over
//! the cold tier (the Lance datasets) and return the same chart-ready [`QueryResult`] envelope as
//! [`crate::pg_query`].
//!
//! Three layers of defence, in the order they run:
//!  1. [`guard`] parses the SQL (`sqlparser`) and rejects anything that is not a single `SELECT` /
//!     `WITH … SELECT` (or an `EXPLAIN` of one) over the [`spec::LANCE_DATASETS`] names using
//!     allow-listed functions, and requires a filter on a dataset's time column (INS-7). Clear,
//!     fixable errors — not the security boundary. What runs is the parsed statement printed back,
//!     never the caller's text, so later checks and the plan read exactly what the guard approved.
//!  2. [`run`] never exposes a raw Lance dataset. Each referenced dataset is registered under a
//!     hidden name and reached only through a generated view that (a) projects *only* the dataset's
//!     exposed columns, dropping content (INS-8); (b) filters `user_id` to the caller's [`Scope`],
//!     resolved from identity and never from the arguments or the SQL (§7; a `user_id` filter
//!     naming someone outside it is refused, [`crate::scope`]); and (c) keeps only rows older
//!     than the dataset's `cold_max`, so the hot tier is never double-counted (INS-6). The view,
//!     not the guard, is the real guarantee.
//!  3. Execution runs with DDL/DML/statements disabled, a capped spilling memory pool (INS-14), a
//!     wall-clock timeout over the whole call and a row cap, and at most
//!     [`LIMITS.lance_concurrent_calls`](crate::limits::Limits::lance_concurrent_calls) calls run at
//!     once in one server, so one query cannot take a node's memory or run forever.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use arrow_array::types::{Decimal128Type, DecimalType};
use arrow_array::{
    Array, BooleanArray, Date32Array, Decimal128Array, Float32Array, Float64Array, Int16Array,
    Int32Array, Int64Array, LargeStringArray, RecordBatch, StringArray, TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::{DateTime, TimeDelta, Utc};
use datafusion::error::DataFusionError;
use datafusion::execution::TaskContext;
use datafusion::execution::context::{SQLOptions, SessionContext};
use datafusion::execution::memory_pool::FairSpillPool;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::physical_plan::{ExecutionPlan, collect};
use datafusion::prelude::SessionConfig;
use lance::datafusion::LanceTableProvider;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Number, Value};
use sqlparser::ast::{
    BinaryOperator, DescribeAlias, Expr, Query, Select, SetExpr, Statement, TableFactor,
    TableWithJoins, Visit, Visitor, visit_expressions, visit_relations,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserError};
use tokio::sync::Semaphore;
use tokio::time::timeout_at;

use nasiko_event_store::EventStore;

use crate::catalog::{TierBounds, hot_from};
use crate::limits::{LIMITS, Limits};
use crate::pg_query::{
    ALLOWED_FUNCTIONS, between_quotes, collect_cte_names, last_ident, nearest, statement_kind,
    top_select_into,
};
use crate::result::{ColumnMeta, Meta, Plan, QueryError, QueryResult, Row, TierRange, code};
use crate::scope::{self, Scope};
use crate::spec::{LANCE_DATASETS, LanceDataset, Split};

/// The hidden name a dataset's raw Lance provider is registered under; a generated view of the
/// dataset's own name reads it. The guard rejects this prefix, so a query can never name it.
const RAW_PREFIX: &str = "__ins_raw_";

/// A capped, spilling memory pool for one query, so a sort or hash join cannot take a node's memory
/// (INS-14). Operators that can spill fall back to disk; those that cannot fail with a clean error.
const MEM_POOL_BYTES: usize = 256 * 1024 * 1024;

/// DataFusion-only functions allowed on top of [`ALLOWED_FUNCTIONS`] (which is shared with the
/// Postgres tool). Approximate aggregates matter on the cold tier, where exact ones scan everything.
const EXTRA_FUNCTIONS: &[&str] = &[
    "approx_percentile_cont",
    "approx_distinct",
    "approx_median",
    "date_bin",
];

/// The scope columns an `=`/`IN` filter may name to bound an all-rows (superuser) scan (INS-7).
const ID_COLUMNS: &[&str] = &["user_id", "agent_id", "session_id"];

/// The metric a Lance scan reports for the rows it read (`lance_datafusion::utils`); summed over
/// the plan for `meta.scanned_rows`.
const ROWS_SCANNED_METRIC: &str = "rows_scanned";

/// The calls this server runs at once (§8). A call waits for a slot within its own deadline, then
/// is refused `rate_limited`. Each server replica keeps its own count.
static RUNNING: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(LIMITS.lance_concurrent_calls as usize));

/// What one `insights_lance_query` call takes. Scope and limits are set by the server, never here,
/// so any other argument (a `user_id`, a `scope`) is refused rather than silently ignored.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LanceQueryInput {
    /// One read-only `SELECT`, `WITH … SELECT` or `EXPLAIN` of one (see `insights_catalog`).
    pub sql: String,
    /// Parse, guard and plan only — prove the query is valid and run nothing.
    #[serde(default)]
    pub validate: bool,
}

/// What a valid query is allowed to touch, gathered while guarding so `run` knows which datasets to
/// register and `meta` can name the source.
struct Guarded {
    /// The parsed statement, so later checks read the same tree the guard approved.
    statement: Statement,
    /// The query to run, printed back from the parsed tree (never the caller's raw text).
    query: String,
    /// `EXPLAIN <query>`: return DataFusion's plan as rows instead of running the query.
    explain: Option<Explain>,
    /// The Lance datasets the query reads, in name order.
    datasets: Vec<&'static LanceDataset>,
    /// The users its `user_id` filters name, for `run` to check against the scope.
    named_users: Vec<uuid::Uuid>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Explain {
    Plain,
    Verbose,
}

/// Parse and check the SQL. For clear, fixable errors before the query reaches DataFusion.
pub fn guard(sql: &str) -> Result<(), QueryError> {
    guarded(sql).map(|_| ())
}

fn guarded(sql: &str) -> Result<Guarded, QueryError> {
    let statements =
        Parser::parse_sql(&GenericDialect {}, sql).map_err(|e| invalid_sql(sql, &e))?;
    let [statement] = statements.as_slice() else {
        return Err(not_allowed("send exactly one statement"));
    };
    let (query, explain) = read_only_query(statement)?;
    if top_select_into(query) {
        return Err(not_allowed("SELECT INTO is not allowed"));
    }

    let cte_names = collect_cte_names(query);
    // The hidden raw-provider names are never addressable, not even as a CTE name: a CTE named
    // like one would be exempt from the relation check below and read the unscoped raw table.
    if let Some(reserved) = cte_names.iter().find(|n| n.starts_with(RAW_PREFIX)) {
        return Err(reserved_name(reserved));
    }
    let mut datasets: BTreeMap<&str, &'static LanceDataset> = BTreeMap::new();
    let mut bad_relation: Option<String> = None;
    let _ = visit_relations(statement, |name| {
        let parts: Vec<String> = name
            .0
            .iter()
            .filter_map(|p| p.as_ident().map(|i| i.value.to_ascii_lowercase()))
            .collect();
        match parts.as_slice() {
            [one] if cte_names.contains(one) => {}
            [one] => match dataset(one) {
                Some(d) => {
                    datasets.insert(d.name, d);
                }
                None => {
                    bad_relation = Some(name.to_string());
                    return ControlFlow::Break(());
                }
            },
            _ => {
                bad_relation = Some(name.to_string());
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if let Some(r) = bad_relation {
        let names: Vec<&str> = LANCE_DATASETS.iter().map(|d| d.name).collect();
        return Err(QueryError {
            hint: Some(format!("the Lance datasets are: {}", names.join(", "))),
            ..QueryError::new(
                code::UNKNOWN_RELATION,
                format!("relation {r} is not a Lance dataset; see insights_catalog"),
            )
        });
    }

    let mut bad_function: Option<String> = None;
    let _ = visit_expressions(statement, |expr| {
        if let Expr::Function(f) = expr
            && let Some(fname) = last_ident(&f.name)
        {
            let lower = fname.to_ascii_lowercase();
            if !ALLOWED_FUNCTIONS.contains(&lower.as_str())
                && !EXTRA_FUNCTIONS.contains(&lower.as_str())
            {
                bad_function = Some(lower);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if let Some(f) = bad_function {
        return Err(not_allowed(format!("function {f} is not allowed")));
    }

    let datasets: Vec<&'static LanceDataset> = datasets.into_values().collect();
    enforce_time_filter(statement, &datasets)?;

    Ok(Guarded {
        query: query.to_string(),
        explain,
        datasets,
        named_users: scope::named_user_ids(statement),
        statement: statement.clone(),
    })
}

/// The one read-only query a statement may be: a `SELECT`/`WITH … SELECT`, or a plain or
/// `VERBOSE` `EXPLAIN` of one. `EXPLAIN ANALYZE` runs the query, so it is refused like any other
/// statement that is not a read.
fn read_only_query(statement: &Statement) -> Result<(&Query, Option<Explain>), QueryError> {
    match statement {
        Statement::Query(query) => Ok((query, None)),
        Statement::Explain {
            describe_alias: DescribeAlias::Explain,
            analyze: false,
            verbose,
            query_plan: false,
            estimate: false,
            statement: inner,
            format: None,
            options: None,
        } => match inner.as_ref() {
            Statement::Query(query) => Ok((
                query,
                Some(if *verbose {
                    Explain::Verbose
                } else {
                    Explain::Plain
                }),
            )),
            other => Err(not_allowed(format!(
                "EXPLAIN is allowed only of a SELECT, not {}",
                statement_kind(other)
            ))),
        },
        Statement::Explain { .. } => Err(not_allowed(
            "only a plain EXPLAIN or EXPLAIN VERBOSE of a SELECT is allowed (EXPLAIN ANALYZE runs it)",
        )),
        other => Err(not_allowed(format!(
            "only a read-only SELECT is allowed, not {}",
            statement_kind(other)
        ))),
    }
}

fn reserved_name(name: &str) -> QueryError {
    QueryError::new(
        code::UNKNOWN_RELATION,
        format!("the name {name} is reserved (prefix {RAW_PREFIX}); pick another CTE name"),
    )
}

fn not_allowed(message: impl Into<String>) -> QueryError {
    QueryError::new(code::NOT_ALLOWED, message)
}

fn narrow_query(message: impl Into<String>) -> QueryError {
    QueryError::new(code::NARROW_QUERY, message)
}

/// A parse failure, with the 1-based character position sqlparser reports, when it reports one.
fn invalid_sql(sql: &str, e: &ParserError) -> QueryError {
    let message = e.to_string();
    QueryError {
        position: parse_position(sql, &message),
        ..QueryError::new(code::INVALID_SQL, message)
    }
}

/// sqlparser ends its messages with `at Line: L, Column: C`; turn that into a character offset.
fn parse_position(sql: &str, message: &str) -> Option<i32> {
    let rest = &message[message.rfind("Line: ")? + "Line: ".len()..];
    let (line, rest) = rest.split_once(", Column: ")?;
    let line: usize = line.trim().parse().ok()?;
    let column: usize = rest
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>()
        .parse()
        .ok()?;
    let before: usize = sql
        .split_inclusive('\n')
        .take(line.checked_sub(1)?)
        .map(|l| l.chars().count())
        .sum();
    i32::try_from(before + column).ok()
}

/// INS-7, the part that holds for every caller: at least one referenced dataset's time column must
/// appear in a filter, so a Lance scan is always time-pruned. The all-rows (superuser) extra check
/// needs the scope and runs in [`run`].
fn enforce_time_filter(
    statement: &Statement,
    datasets: &[&'static LanceDataset],
) -> Result<(), QueryError> {
    if !LIMITS.lance_requires_time_filter || datasets.is_empty() {
        return Ok(());
    }
    let facts = where_facts(statement);
    let time_filtered = datasets.iter().any(|d| facts.contains_key(d.time_column));
    if time_filtered {
        return Ok(());
    }
    let cols: Vec<&str> = datasets.iter().map(|d| d.time_column).collect();
    Err(narrow_query(format!(
        "every Lance query must filter on a time column ({}); add a WHERE bound so the scan is \
         time-pruned",
        cols.join(", ")
    )))
}

/// Which filter operators each column appears under in the query, as a flag set, so `run` can tell
/// a bounded scan from an open one (INS-7). Approximate: it ignores which table a column belongs to.
mod flag {
    pub const LOWER: u8 = 1; // a `>` / `>=` bound (or BETWEEN)
    pub const UPPER: u8 = 2; // a `<` / `<=` bound (or BETWEEN)
    pub const EQ: u8 = 4; // an `=` or `IN` (a point, i.e. bounded)
}

fn where_facts(statement: &Statement) -> BTreeMap<String, u8> {
    let mut facts: BTreeMap<String, u8> = BTreeMap::new();
    let note = |col: Option<String>, bits: u8, facts: &mut BTreeMap<String, u8>| {
        if let Some(c) = col {
            *facts.entry(c).or_insert(0) |= bits;
        }
    };
    let _ = visit_expressions(statement, |expr| {
        match expr {
            Expr::BinaryOp { left, op, right } => {
                let bits = match op {
                    BinaryOperator::Eq => flag::EQ,
                    BinaryOperator::Lt | BinaryOperator::LtEq => flag::UPPER,
                    BinaryOperator::Gt | BinaryOperator::GtEq => flag::LOWER,
                    // `<>` and every non-comparison (AND/OR, arithmetic) are skipped; their
                    // comparison children are visited as their own nodes.
                    _ => 0,
                };
                if bits != 0 {
                    // A column on either side counts (`ts < now()` or `now() > ts`).
                    note(column_of(left), bits, &mut facts);
                    note(column_of(right), mirror(bits), &mut facts);
                }
            }
            Expr::Between { expr, .. } => {
                note(column_of(expr), flag::LOWER | flag::UPPER, &mut facts)
            }
            Expr::InList { expr, .. } => note(column_of(expr), flag::EQ, &mut facts),
            _ => {}
        }
        ControlFlow::<()>::Continue(())
    });
    facts
}

/// `a < b` bounds `a` from above and `b` from below, so a bound reads the opposite way on the right.
fn mirror(bits: u8) -> u8 {
    match bits {
        flag::LOWER => flag::UPPER,
        flag::UPPER => flag::LOWER,
        other => other,
    }
}

/// The bare column name an expression names, if it is a plain or qualified identifier.
fn column_of(expr: &Expr) -> Option<String> {
    match expr {
        Expr::Identifier(i) => Some(i.value.to_ascii_lowercase()),
        Expr::CompoundIdentifier(parts) => parts.last().map(|i| i.value.to_ascii_lowercase()),
        _ => None,
    }
}

fn dataset(name: &str) -> Option<&'static LanceDataset> {
    LANCE_DATASETS.iter().find(|d| d.name == name)
}

/// Guard, then execute over the cold tier with the caller's scope, under [`LIMITS`]. On `validate`,
/// plan only. Every failure is a [`QueryError`] the agent can read and fix.
pub async fn run(
    store: &EventStore,
    bounds: &TierBounds,
    input: &LanceQueryInput,
    scope: &Scope,
) -> Result<QueryResult, QueryError> {
    run_with_limits(store, bounds, input, scope, &LIMITS).await
}

/// [`run`] under the given limits, so tests can reach a limit with a few rows. The number of calls
/// at once is always [`LIMITS.lance_concurrent_calls`](crate::limits::Limits::lance_concurrent_calls).
///
/// The timeout covers the whole call: waiting for a slot among the calls this server runs at
/// once, opening the datasets, planning and running. A call that gets no slot in time is
/// `rate_limited`; one that runs out of time after that is `timeout`.
pub async fn run_with_limits(
    store: &EventStore,
    bounds: &TierBounds,
    input: &LanceQueryInput,
    scope: &Scope,
    limits: &Limits,
) -> Result<QueryResult, QueryError> {
    let started = Instant::now();
    let guarded = guarded(&input.sql)?;
    scope.refuse_outside(&guarded.named_users)?;
    enforce_bounded_scan(&guarded, scope, bounds, limits).await?;

    let deadline = tokio::time::Instant::now() + Duration::from_millis(limits.lance_timeout_ms);
    let _slot = timeout_at(deadline, RUNNING.acquire())
        .await
        .map_err(|_| {
            QueryError::new(
                code::RATE_LIMITED,
                "too many Lance queries are running at once; try again shortly",
            )
        })?
        .map_err(internal)?;
    timeout_at(
        deadline,
        execute(store, bounds, input, scope, &guarded, limits, started),
    )
    .await
    .map_err(|_| {
        QueryError::new(
            code::TIMEOUT,
            format!(
                "the query ran longer than {} ms; narrow the time range or aggregate",
                limits.lance_timeout_ms
            ),
        )
    })?
}

async fn execute(
    store: &EventStore,
    bounds: &TierBounds,
    input: &LanceQueryInput,
    scope: &Scope,
    guarded: &Guarded,
    limits: &Limits,
    started: Instant,
) -> Result<QueryResult, QueryError> {
    let ctx = session();
    register_scoped_views(&ctx, store, bounds, guarded, scope).await?;

    let opts = SQLOptions::new()
        .with_allow_ddl(false)
        .with_allow_dml(false)
        .with_allow_statements(false);
    let fail = |e| df_error(e, guarded);

    if input.validate {
        // Plan to prove the query is valid; run nothing. The estimate is what the scan reports
        // before running (the rows it would read), when it reports one.
        let plan = ctx
            .sql_with_options(&guarded.query, opts)
            .await
            .map_err(fail)?
            .create_physical_plan()
            .await
            .map_err(fail)?;
        let est_rows = plan
            .partition_statistics(None)
            .ok()
            .and_then(|s| s.num_rows.get_value().map(|n| *n as f64));
        return Ok(QueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: meta(guarded, bounds, None, false, started),
            plan: Some(Plan {
                est_rows,
                est_cost: None,
            }),
            next_cursor: None,
            error: None,
        });
    }

    let cap = limits.max_rows;
    // The cap is a limit on the query's own plan, not a wrapping `SELECT … LIMIT`: DataFusion
    // does not keep a subquery's ORDER BY under an outer query, so a wrapper loses the order.
    let df = match guarded.explain {
        Some(Explain::Plain) => ctx
            .sql_with_options(&format!("EXPLAIN {}", guarded.query), opts)
            .await
            .map_err(fail)?,
        Some(Explain::Verbose) => ctx
            .sql_with_options(&format!("EXPLAIN VERBOSE {}", guarded.query), opts)
            .await
            .map_err(fail)?,
        None => ctx
            .sql_with_options(&guarded.query, opts)
            .await
            .map_err(fail)?
            .limit(0, Some(cap as usize + 1))
            .map_err(fail)?,
    };
    let task = Arc::new(df.task_ctx());
    let plan = df.create_physical_plan().await.map_err(fail)?;
    let batches = collect_within_scan_limit(&plan, task, limits.lance_max_scanned_rows)
        .await?
        .map_err(fail)?;

    let (columns, mut rows) = rows_from_batches(&batches, guarded);
    let truncated = rows.len() as u64 > cap;
    if truncated {
        rows.truncate(cap as usize);
    }
    Ok(QueryResult {
        columns,
        rows,
        meta: meta(guarded, bounds, scanned_rows(&plan), truncated, started),
        plan: None,
        next_cursor: None,
        error: None,
    })
}

/// How often a running query's scan count is read against the scan limit.
const SCAN_CHECK_EVERY: Duration = Duration::from_millis(25);

/// Run the plan, stopping it once its Lance scans have read more than `max_scanned` rows (§8).
/// The scans count as they read, so a watcher reads the count while the query runs and dropping
/// the query stops it; a query that ends between two reads is checked once more, so no result
/// over the limit is ever returned. The outer error is the scan limit, the inner one the query's.
async fn collect_within_scan_limit(
    plan: &Arc<dyn ExecutionPlan>,
    task: Arc<TaskContext>,
    max_scanned: u64,
) -> Result<datafusion::error::Result<Vec<RecordBatch>>, QueryError> {
    let over = || scanned_rows(plan).is_some_and(|n| n > max_scanned);
    let watch = async {
        loop {
            tokio::time::sleep(SCAN_CHECK_EVERY).await;
            if over() {
                return;
            }
        }
    };
    let batches = tokio::select! {
        batches = collect(Arc::clone(plan), task) => batches,
        () = watch => return Err(scan_limit(max_scanned)),
    };
    if over() {
        return Err(scan_limit(max_scanned));
    }
    Ok(batches)
}

fn scan_limit(max_scanned: u64) -> QueryError {
    QueryError {
        hint: Some(
            "add = or IN filters on user_id, agent_id or session_id, shorten the time range, or \
             read a rollup in insights_pg_query"
                .to_string(),
        ),
        ..QueryError::new(
            code::SCAN_LIMIT,
            format!("the query was stopped after scanning more than {max_scanned} rows"),
        )
    }
}

/// The rows the plan's Lance scans read; `None` when no node reports it (a dataset with no cold
/// data yet is an in-memory table that reports nothing). A Lance read can nest one scan node inside
/// another that reports the same rows, so the first node on each branch that reports the metric
/// counts and the nodes below it do not.
fn scanned_rows(plan: &Arc<dyn ExecutionPlan>) -> Option<u64> {
    if let Some(own) = plan
        .metrics()
        .and_then(|m| m.sum_by_name(ROWS_SCANNED_METRIC))
    {
        return Some(own.as_usize() as u64);
    }
    plan.children()
        .into_iter()
        .filter_map(scanned_rows)
        .reduce(|a, b| a + b)
}

/// INS-7, the all-rows part: a scan over every user's rows (a superuser's) needs an `=` or `IN`
/// filter on `user_id`, `agent_id` or `session_id`, or else must cover at most
/// `lance_max_days_without_id_filter` days of each dataset it reads. A member's scan is already
/// narrowed to their own `user_id` by the scope view, so this only applies to [`Scope::all`].
///
/// Only filters every row must pass count: the `AND`ed conditions of each `WHERE` (an `OR` or a
/// join condition does not narrow the scan). A dataset's window runs from its tightest lower bound
/// to its tightest upper bound, or to the end of its cold tier when the query sets none (the view
/// stops there). The bounds are evaluated as constant expressions (`now() - interval '7 days'`,
/// `TIMESTAMP '2026-06-01 00:00:00'`); a bound that is not constant does not count. A dataset with
/// nothing tiered yet reads no rows and needs no window.
async fn enforce_bounded_scan(
    guarded: &Guarded,
    scope: &Scope,
    bounds: &TierBounds,
    limits: &Limits,
) -> Result<(), QueryError> {
    if !scope.all {
        return Ok(());
    }
    let max_days = i64::from(limits.lance_max_days_without_id_filter);
    let mut too_wide: Vec<&str> = Vec::new();
    // Every scan of a dataset is judged on its own: a union branch, a CTE or a subquery cannot
    // borrow a bound from another one.
    let all_scans: Vec<Scan> = scans(&guarded.statement);
    for scan in all_scans {
        if ID_COLUMNS.iter().any(|c| scan.filters.points.contains(*c)) {
            continue;
        }
        let d = scan.dataset;
        let Some(cold_max) = bounds.cold_max(d.bounds_table) else {
            continue;
        };
        if scan.filters.points.contains(d.time_column) {
            continue;
        }
        let lower = latest(scan.filters.lower(d.time_column)).await;
        let upper = earliest(scan.filters.upper(d.time_column))
            .await
            .map_or(cold_max, |u| u.min(cold_max));
        let within = lower.is_some_and(|l| upper - l <= TimeDelta::days(max_days));
        if !within && !too_wide.contains(&d.time_column) {
            too_wide.push(d.time_column);
        }
    }
    if too_wide.is_empty() {
        return Ok(());
    }
    Err(narrow_query(format!(
        "narrow the query: add user/agent filter or shorten the range: an = or IN filter on \
         user_id, agent_id or session_id, or a range of at most {max_days} days on {} (a lower \
         bound is required; with no upper bound the range runs to the end of the cold tier)",
        too_wide.join(", ")
    )))
}

/// One occurrence of a Lance dataset in a `FROM`, with the conditions every row it yields must meet.
struct Scan {
    dataset: &'static LanceDataset,
    filters: Filters,
}

/// Every dataset scan in the statement. The filters of a scan are the `AND`ed conditions of its own
/// `SELECT`'s `WHERE`, plus those of the `SELECT`s enclosing it as a `FROM` subquery. A CTE body, a
/// set-operation branch or a subquery inside an expression inherits nothing from its siblings.
fn scans(statement: &Statement) -> Vec<Scan> {
    let query: &Query = match statement {
        Statement::Query(q) => q,
        Statement::Explain { statement, .. } => match statement.as_ref() {
            Statement::Query(q) => q,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let mut inherited: BTreeMap<*const Query, Vec<Expr>> = BTreeMap::new();
    inherit_in_query(query, &[], &mut inherited);

    struct Collector {
        inherited: BTreeMap<*const Query, Vec<Expr>>,
        out: Vec<Scan>,
    }
    impl Visitor for Collector {
        type Break = ();
        fn pre_visit_query(&mut self, q: &Query) -> ControlFlow<()> {
            let ctx: Vec<Expr> = self
                .inherited
                .get(&(q as *const Query))
                .cloned()
                .unwrap_or_default();
            let mut selects: Vec<&Select> = Vec::new();
            select_leaves(&q.body, &mut selects);
            for select in selects {
                let mut conds: Vec<Expr> = ctx.clone();
                if let Some(w) = &select.selection {
                    conds.push(w.clone());
                }
                for from in &select.from {
                    scan_from(from, &conds, &mut self.out);
                }
            }
            ControlFlow::Continue(())
        }
    }
    // Lifetimes: the visitor only reads `statement`, which outlives the returned scans.
    let mut collector = Collector {
        inherited,
        out: Vec::new(),
    };
    let _ = statement.visit(&mut collector);
    collector.out
}

fn select_leaves<'a>(body: &'a SetExpr, out: &mut Vec<&'a Select>) {
    match body {
        SetExpr::Select(s) => out.push(s),
        SetExpr::SetOperation { left, right, .. } => {
            select_leaves(left, out);
            select_leaves(right, out);
        }
        _ => {}
    }
}

fn scan_from(from: &TableWithJoins, conds: &[Expr], out: &mut Vec<Scan>) {
    scan_table(&from.relation, conds, out);
    for join in &from.joins {
        scan_table(&join.relation, conds, out);
    }
}

fn scan_table(table: &TableFactor, conds: &[Expr], out: &mut Vec<Scan>) {
    match table {
        TableFactor::Table { name, .. } => {
            let parts: Vec<String> = name
                .0
                .iter()
                .filter_map(|p| p.as_ident().map(|i| i.value.to_ascii_lowercase()))
                .collect();
            // A CTE reference has no dataset of that name worth scanning here: its body is scanned
            // where it is defined. (A CTE shadowing a dataset name is judged as the dataset: stricter.)
            if let [one] = parts.as_slice()
                && let Some(d) = dataset(one)
            {
                out.push(Scan {
                    dataset: d,
                    filters: Filters::from_conds(conds),
                });
            }
        }
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => scan_from(table_with_joins, conds, out),
        _ => {}
    }
}

/// Record, for each `FROM`-subquery under `query`, the conditions of the `SELECT`s that enclose it.
fn inherit_in_query(query: &Query, ctx: &[Expr], map: &mut BTreeMap<*const Query, Vec<Expr>>) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            map.insert(&*cte.query as *const Query, ctx.to_vec());
            inherit_in_query(&cte.query, ctx, map);
        }
    }
    inherit_in_set(&query.body, ctx, map);
}

fn inherit_in_set(body: &SetExpr, ctx: &[Expr], map: &mut BTreeMap<*const Query, Vec<Expr>>) {
    match body {
        SetExpr::Select(select) => {
            let mut conds: Vec<Expr> = ctx.to_vec();
            if let Some(w) = &select.selection {
                conds.push(w.clone());
            }
            for from in &select.from {
                inherit_in_from(from, &conds, map);
            }
        }
        SetExpr::Query(q) => {
            map.insert(&**q as *const Query, ctx.to_vec());
            inherit_in_query(q, ctx, map);
        }
        SetExpr::SetOperation { left, right, .. } => {
            inherit_in_set(left, ctx, map);
            inherit_in_set(right, ctx, map);
        }
        _ => {}
    }
}

fn inherit_in_from(
    from: &TableWithJoins,
    conds: &[Expr],
    map: &mut BTreeMap<*const Query, Vec<Expr>>,
) {
    let mut tables: Vec<&TableFactor> = vec![&from.relation];
    tables.extend(from.joins.iter().map(|j| &j.relation));
    for t in tables {
        match t {
            TableFactor::Derived { subquery, .. } => {
                map.insert(&**subquery as *const Query, conds.to_vec());
                inherit_in_query(subquery, conds, map);
            }
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => inherit_in_from(table_with_joins, conds, map),
            _ => {}
        }
    }
}

/// The conditions every row of one dataset scan must meet, by column (see [`scans`]).
#[derive(Default)]
struct Filters {
    /// Columns under an `=` or `IN`.
    points: BTreeSet<String>,
    /// `(column, lower bound)`: `column > x`, `column >= x`, `x < column`, `BETWEEN x AND …`.
    lowers: Vec<(String, Expr)>,
    /// `(column, upper bound)`, the same the other way round.
    uppers: Vec<(String, Expr)>,
}

impl Filters {
    /// The facts in the `AND`ed conditions of each given `WHERE` expression.
    fn from_conds(wheres: &[Expr]) -> Self {
        let mut filters = Self::default();
        for w in wheres {
            let mut conds = Vec::new();
            conjuncts(w, &mut conds);
            for cond in conds {
                filters.note(cond);
            }
        }
        filters
    }

    fn note(&mut self, cond: &Expr) {
        match cond {
            Expr::BinaryOp { left, op, right } => {
                let (col, bound, op) = match (column_of(left), column_of(right)) {
                    (Some(c), None) => (c, right.as_ref().clone(), op.clone()),
                    (None, Some(c)) => (c, left.as_ref().clone(), flip(op)),
                    _ => return,
                };
                match op {
                    BinaryOperator::Eq => {
                        self.points.insert(col);
                    }
                    BinaryOperator::Gt | BinaryOperator::GtEq => self.lowers.push((col, bound)),
                    BinaryOperator::Lt | BinaryOperator::LtEq => self.uppers.push((col, bound)),
                    _ => {}
                }
            }
            Expr::Between {
                expr,
                negated: false,
                low,
                high,
            } => {
                if let Some(col) = column_of(expr) {
                    self.lowers.push((col.clone(), (**low).clone()));
                    self.uppers.push((col, (**high).clone()));
                }
            }
            Expr::InList {
                expr,
                negated: false,
                ..
            } => {
                if let Some(col) = column_of(expr) {
                    self.points.insert(col);
                }
            }
            _ => {}
        }
    }

    fn lower(&self, col: &str) -> Vec<&Expr> {
        self.lowers
            .iter()
            .filter(|(c, _)| c == col)
            .map(|(_, e)| e)
            .collect()
    }

    fn upper(&self, col: &str) -> Vec<&Expr> {
        self.uppers
            .iter()
            .filter(|(c, _)| c == col)
            .map(|(_, e)| e)
            .collect()
    }
}

/// `x < col` is `col > x`.
fn flip(op: &BinaryOperator) -> BinaryOperator {
    match op {
        BinaryOperator::Lt => BinaryOperator::Gt,
        BinaryOperator::LtEq => BinaryOperator::GtEq,
        BinaryOperator::Gt => BinaryOperator::Lt,
        BinaryOperator::GtEq => BinaryOperator::LtEq,
        other => other.clone(),
    }
}

/// Split `a AND (b AND c)` into `a`, `b`, `c`.
fn conjuncts<'a>(expr: &'a Expr, out: &mut Vec<&'a Expr>) {
    match expr {
        Expr::BinaryOp {
            left,
            op: BinaryOperator::And,
            right,
        } => {
            conjuncts(left, out);
            conjuncts(right, out);
        }
        Expr::Nested(inner) => conjuncts(inner, out),
        other => out.push(other),
    }
}

/// The latest of the bounds that evaluate to a time.
async fn latest(bounds: Vec<&Expr>) -> Option<DateTime<Utc>> {
    let mut best = None;
    for b in bounds {
        best = best.max(constant_time(b).await);
    }
    best
}

/// The earliest of the bounds that evaluate to a time.
async fn earliest(bounds: Vec<&Expr>) -> Option<DateTime<Utc>> {
    let mut best: Option<DateTime<Utc>> = None;
    for b in bounds {
        if let Some(t) = constant_time(b).await {
            best = Some(best.map_or(t, |x| x.min(t)));
        }
    }
    best
}

/// A bound's value when it is a constant time expression. It is evaluated in an empty context, so a
/// bound that names a column or a table fails to plan and counts as no bound.
async fn constant_time(bound: &Expr) -> Option<DateTime<Utc>> {
    let sql = format!("SELECT arrow_cast(({bound}), 'Timestamp(Microsecond, Some(\"UTC\"))') AS t");
    let opts = SQLOptions::new()
        .with_allow_ddl(false)
        .with_allow_dml(false)
        .with_allow_statements(false);
    let batches = SessionContext::new()
        .sql_with_options(&sql, opts)
        .await
        .ok()?
        .collect()
        .await
        .ok()?;
    let column = batches.first()?.column(0);
    let times = down::<TimestampMicrosecondArray>(column.as_ref())?;
    if times.is_empty() || times.is_null(0) {
        return None;
    }
    DateTime::<Utc>::from_timestamp_micros(times.value(0))
}

/// A fresh context with a capped spilling memory pool. One per request, so nothing leaks between
/// callers and a slow query cannot starve another.
fn session() -> SessionContext {
    let runtime = RuntimeEnvBuilder::new()
        .with_memory_pool(Arc::new(FairSpillPool::new(MEM_POOL_BYTES)))
        .build_arc()
        .expect("runtime env builds");
    SessionContext::new_with_config_rt(SessionConfig::new(), runtime)
}

/// Register each referenced dataset's raw Lance provider under a hidden name, then a view of the
/// dataset's own name that projects only exposed columns, filters to the caller's scope, and keeps
/// only rows older than `cold_max`. A dataset with no cold data yet is registered empty, so a query
/// over it returns no rows rather than failing.
async fn register_scoped_views(
    ctx: &SessionContext,
    store: &EventStore,
    bounds: &TierBounds,
    guarded: &Guarded,
    scope: &Scope,
) -> Result<(), QueryError> {
    for d in &guarded.datasets {
        let raw = format!("{RAW_PREFIX}{}", d.name);
        match store.cold_dataset(d.name).await.map_err(internal)? {
            Some(ds) => {
                let provider = Arc::new(LanceTableProvider::new(Arc::new(ds), false, false));
                ctx.register_table(raw.as_str(), provider)
                    .map_err(|e| df_error(e, guarded))?;
            }
            None => {
                let empty = datafusion::datasource::MemTable::try_new((d.schema)(), vec![vec![]])
                    .map_err(|e| df_error(e, guarded))?;
                ctx.register_table(raw.as_str(), Arc::new(empty))
                    .map_err(|e| df_error(e, guarded))?;
            }
        }
        let cold_max = bounds.cold_max(d.bounds_table);
        let view = scoped_view_sql(d, &raw, scope, cold_max);
        ctx.sql(&view)
            .await
            .map_err(internal)?
            .collect()
            .await
            .map_err(internal)?;
    }
    Ok(())
}

fn scoped_view_sql(
    d: &LanceDataset,
    raw: &str,
    scope: &Scope,
    cold_max: Option<DateTime<Utc>>,
) -> String {
    let cols = d
        .exposed
        .iter()
        .map(|c| format!("\"{}\"", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let scope_pred = scope_predicate(scope);
    let time_pred = match cold_max {
        // `cold_max` is the newest tiered row's own time, and that row has left Postgres (the hot
        // view starts one microsecond later), so it is kept here.
        Some(ts) => format!(
            "\"{}\" <= arrow_cast('{}', 'Timestamp(Microsecond, Some(\"UTC\"))')",
            d.time_column,
            ts.to_rfc3339()
        ),
        // No cold data yet: the view is empty, so nothing is read before tiering has run.
        None => "false".to_string(),
    };
    format!(
        "CREATE VIEW \"{}\" AS SELECT {cols} FROM \"{raw}\" WHERE ({scope_pred}) AND ({time_pred})",
        d.name
    )
}

/// The `user_id` predicate for a scope. Superuser sees every row; a member only their own; an admin
/// their members plus unattributed rows; an empty, non-super scope sees nothing (fail closed).
fn scope_predicate(scope: &Scope) -> String {
    if scope.all {
        return "true".to_string();
    }
    if scope.user_ids.is_empty() {
        return "false".to_string();
    }
    let ids = scope
        .user_ids
        .iter()
        .map(|u| format!("'{u}'"))
        .collect::<Vec<_>>()
        .join(", ");
    let base = format!("\"user_id\" IN ({ids})");
    if scope.unattributed {
        format!("({base} OR \"user_id\" IS NULL)")
    } else {
        base
    }
}

fn meta(
    guarded: &Guarded,
    bounds: &TierBounds,
    scanned_rows: Option<u64>,
    truncated: bool,
    started: Instant,
) -> Meta {
    let names = guarded
        .datasets
        .iter()
        .map(|d| d.name)
        .collect::<Vec<_>>()
        .join(",");
    let source = if names.is_empty() {
        "lance".to_string()
    } else {
        format!("lance:{names}")
    };
    let tier_end = tier_end(guarded, bounds);
    Meta {
        source,
        tier_range: tier_end.map(|to| TierRange {
            from: None,
            to: Some(to),
        }),
        scanned_rows,
        // Nothing at or after the tier's end is in Lance, so that is how current the answer is.
        freshness: tier_end.unwrap_or_else(Utc::now),
        truncated,
        took_ms: started.elapsed().as_millis() as u64,
    }
}

/// Where the cold tier the query read ends (exclusive): the `hot_from` (one microsecond after
/// `cold_max`) of the time-split datasets it read, the earliest when there are several, so every
/// one of them is complete up to it. `None` when none of them is split by time (session and flow
/// datasets are tiered whole, so a time range says nothing about them) or none has cold data yet.
fn tier_end(guarded: &Guarded, bounds: &TierBounds) -> Option<DateTime<Utc>> {
    guarded
        .datasets
        .iter()
        .filter(|d| matches!(d.split, Split::ByTime | Split::ColdOnly))
        .filter_map(|d| bounds.cold_max(d.bounds_table))
        .min()
        .map(hot_from)
}

/// Turn the result batches into typed `columns` and JSON `rows`. Column units come from the exposed
/// column docs of the datasets the query read, matched by output name.
fn rows_from_batches(batches: &[RecordBatch], guarded: &Guarded) -> (Vec<ColumnMeta>, Vec<Row>) {
    let Some(schema) = batches.first().map(|b| b.schema()) else {
        return (Vec::new(), Vec::new());
    };
    let columns: Vec<ColumnMeta> = schema
        .fields()
        .iter()
        .map(|f| ColumnMeta {
            name: f.name().clone(),
            ty: type_name(f.data_type()),
            unit: unit_for(f.name(), guarded),
        })
        .collect();
    let mut rows = Vec::new();
    for batch in batches {
        for r in 0..batch.num_rows() {
            let mut map = Map::new();
            for (c, field) in batch.schema().fields().iter().enumerate() {
                map.insert(field.name().clone(), cell(batch.column(c), r));
            }
            rows.push(map);
        }
    }
    (columns, rows)
}

fn unit_for(name: &str, guarded: &Guarded) -> Option<String> {
    guarded
        .datasets
        .iter()
        .find_map(|d| d.doc(name))
        .and_then(|doc| doc.unit)
        .map(|u| u.as_str().to_string())
}

/// A short type name for a column, lowercased to read like the Postgres tool's (`int8`, `float8`,
/// `timestamptz`, `text`, …), so both tools' column metadata looks the same to an agent.
fn type_name(ty: &DataType) -> String {
    match ty {
        DataType::Boolean => "bool".into(),
        DataType::Int8 | DataType::Int16 => "int2".into(),
        DataType::Int32 => "int4".into(),
        DataType::Int64 => "int8".into(),
        DataType::Float32 => "float4".into(),
        DataType::Float64 => "float8".into(),
        DataType::Utf8 | DataType::LargeUtf8 => "text".into(),
        DataType::Timestamp(_, Some(_)) => "timestamptz".into(),
        DataType::Timestamp(_, None) => "timestamp".into(),
        DataType::Date32 | DataType::Date64 => "date".into(),
        other => format!("{other:?}").to_ascii_lowercase(),
    }
}

/// Decode one Arrow cell to JSON by its type. Unknown or unexposed types fall back to null — a
/// value we cannot render never fails the whole query.
fn cell(col: &dyn Array, row: usize) -> Value {
    if col.is_null(row) {
        return Value::Null;
    }
    match col.data_type() {
        DataType::Boolean => {
            down::<BooleanArray>(col).map_or(Value::Null, |a| Value::Bool(a.value(row)))
        }
        DataType::Int16 => {
            down::<Int16Array>(col).map_or(Value::Null, |a| Value::from(a.value(row)))
        }
        DataType::Int32 => {
            down::<Int32Array>(col).map_or(Value::Null, |a| Value::from(a.value(row)))
        }
        DataType::Int64 => {
            down::<Int64Array>(col).map_or(Value::Null, |a| Value::from(a.value(row)))
        }
        DataType::Float32 => down::<Float32Array>(col)
            .and_then(|a| Number::from_f64(a.value(row) as f64))
            .map_or(Value::Null, Value::Number),
        DataType::Float64 => down::<Float64Array>(col)
            .and_then(|a| Number::from_f64(a.value(row)))
            .map_or(Value::Null, Value::Number),
        // `token_usage.cost_usd` is Decimal128(18, 8). Emitted as a JSON number: an f64 holds its
        // ~15 significant digits exactly enough for a chart; a value f64 cannot hold goes out as
        // the exact decimal string.
        DataType::Decimal128(precision, scale) => {
            down::<Decimal128Array>(col).map_or(Value::Null, |a| {
                let text: String = Decimal128Type::format_decimal(a.value(row), *precision, *scale);
                text.parse::<f64>()
                    .ok()
                    .and_then(Number::from_f64)
                    .map_or(Value::String(text), Value::Number)
            })
        }
        DataType::Utf8 => down::<StringArray>(col)
            .map_or(Value::Null, |a| Value::String(a.value(row).to_string())),
        DataType::LargeUtf8 => down::<LargeStringArray>(col)
            .map_or(Value::Null, |a| Value::String(a.value(row).to_string())),
        DataType::Timestamp(TimeUnit::Microsecond, _) => down::<TimestampMicrosecondArray>(col)
            .and_then(|a| DateTime::<Utc>::from_timestamp_micros(a.value(row)))
            .map_or(Value::Null, |t| Value::String(t.to_rfc3339())),
        DataType::Date32 => down::<Date32Array>(col)
            .and_then(|a| chrono::DateTime::from_timestamp(a.value(row) as i64 * 86_400, 0))
            .map_or(Value::Null, |t| Value::String(t.date_naive().to_string())),
        _ => Value::Null,
    }
}

fn down<T: 'static>(col: &dyn Array) -> Option<&T> {
    col.as_any().downcast_ref::<T>()
}

/// An internal failure (opening a cold dataset, registering a view, building the runtime) the agent
/// cannot fix by rewriting the query.
fn internal<E: std::fmt::Display>(e: E) -> QueryError {
    QueryError::new(code::INTERNAL, e.to_string())
}

/// Map a DataFusion error on the user's query to the envelope: a memory-budget overrun and an
/// unknown column become fixable, everything else passes its message through. DataFusion wraps a
/// missing-column error in different variants depending on where it is caught, so this matches the
/// message as well as the variant.
fn df_error(e: DataFusionError, guarded: &Guarded) -> QueryError {
    let message = e.to_string();
    if is_missing_column(&e, &message) {
        return QueryError {
            hint: Some(column_hint(&message, guarded)),
            ..QueryError::new(code::UNKNOWN_COLUMN, message)
        };
    }
    if matches!(e, DataFusionError::ResourcesExhausted(_))
        || message.contains("Resources exhausted")
    {
        return QueryError::new(
            code::RESOURCE_EXHAUSTED,
            "the query exceeded its memory budget; aggregate, add filters, or narrow the \
             time range",
        );
    }
    if let DataFusionError::SQL(pe, _) = &e {
        return QueryError::new(code::INVALID_SQL, pe.to_string());
    }
    QueryError::new(code::QUERY_FAILED, message)
}

fn is_missing_column(e: &DataFusionError, message: &str) -> bool {
    matches!(e, DataFusionError::SchemaError(_, _))
        || message.contains("No field named")
        || message.contains("Schema error")
}

/// The nearest real column to the one the error names, then every exposed column of the datasets the
/// query read.
fn column_hint(message: &str, guarded: &Guarded) -> String {
    let columns = valid_columns(guarded);
    let suggestion = between_quotes(message)
        .and_then(|b| nearest(b, &columns))
        .map(|s| format!("did you mean {s}? "))
        .unwrap_or_default();
    format!("{suggestion}valid columns: {}", columns.join(", "))
}

fn valid_columns(guarded: &Guarded) -> Vec<String> {
    // Nothing resolved to a single dataset (e.g. all behind a CTE): offer every column.
    let datasets: Vec<&'static LanceDataset> = if guarded.datasets.is_empty() {
        LANCE_DATASETS.iter().collect()
    } else {
        guarded.datasets.clone()
    };
    let mut columns = BTreeSet::new();
    for d in datasets {
        for c in d.exposed {
            columns.insert(c.name.to_string());
        }
    }
    columns.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(sql: &str) -> QueryError {
        guard(sql).expect_err("should be rejected")
    }

    #[test]
    fn accepts_a_time_filtered_select_over_a_dataset() {
        guard(
            "SELECT agent_id, sum(cost_usd) AS cost FROM trace_usage \
             WHERE started_at >= now() - interval '7' day GROUP BY 1",
        )
        .unwrap();
    }

    #[test]
    fn accepts_a_with_select_and_its_cte_reference() {
        guard(
            "WITH recent AS (SELECT user_id, cost_usd, started_at FROM trace_usage \
             WHERE started_at > now() - interval '1' day) \
             SELECT user_id, sum(cost_usd) FROM recent GROUP BY 1",
        )
        .unwrap();
    }

    #[test]
    fn rejects_a_query_with_no_time_filter() {
        let e = err("SELECT user_id, sum(cost_usd) FROM trace_usage GROUP BY 1");
        assert_eq!(e.code, code::NARROW_QUERY);
        assert!(e.message.contains("time column"), "{e:?}");
    }

    #[test]
    fn rejects_a_non_select_statement() {
        for sql in [
            "DELETE FROM trace_usage WHERE started_at < now()",
            "UPDATE flows SET status = 'x' WHERE created_at < now()",
            // the POC's escape: COPY wrote a file
            "COPY (SELECT * FROM trace_usage WHERE started_at < now()) TO '/tmp/x.csv'",
            "EXPLAIN DELETE FROM trace_usage WHERE started_at < now()",
            "EXPLAIN ANALYZE SELECT count(*) FROM trace_usage WHERE started_at < now()",
        ] {
            let e = err(sql);
            assert_eq!(e.code, code::NOT_ALLOWED, "{sql}: {e:?}");
            assert!(e.message.contains("SELECT"), "{sql}: {e:?}");
        }
    }

    #[test]
    fn accepts_an_explain_of_a_select_and_runs_the_printed_query() {
        let g = guarded(
            "EXPLAIN SELECT count(*) FROM trace_usage WHERE started_at > now() - interval '1' day;",
        )
        .unwrap();
        assert!(g.explain == Some(Explain::Plain));
        assert!(g.query.starts_with("SELECT"), "{}", g.query);
        let v =
            guarded("EXPLAIN VERBOSE SELECT 1 FROM trace_usage WHERE started_at < now()").unwrap();
        assert!(v.explain == Some(Explain::Verbose));
    }

    #[test]
    fn a_trailing_semicolon_or_comment_is_not_in_the_query_run() {
        let g = guarded("SELECT count(*) FROM trace_usage WHERE started_at < now(); -- last week")
            .unwrap();
        assert!(
            !g.query.contains(';') && !g.query.contains("--"),
            "{}",
            g.query
        );
    }

    #[test]
    fn rejects_a_relation_that_is_not_a_dataset() {
        for sql in [
            "SELECT * FROM users WHERE started_at < now()",
            // the hidden raw name is never addressable
            "SELECT * FROM __ins_raw_trace_usage WHERE started_at < now()",
            // a Postgres-style schema qualifier is not how Lance datasets are named
            "SELECT * FROM insights.trace_usage WHERE started_at < now()",
        ] {
            let e = err(sql);
            assert_eq!(e.code, code::UNKNOWN_RELATION, "{sql}: {e:?}");
            assert!(e.hint.as_deref().is_some_and(|h| h.contains("trace_usage")));
        }
    }

    #[test]
    fn rejects_a_disallowed_function_but_allows_approx() {
        let e = err("SELECT pg_sleep(1) FROM trace_usage WHERE started_at < now()");
        assert_eq!(e.code, code::NOT_ALLOWED);
        assert!(e.message.contains("pg_sleep"), "{e:?}");
        guard(
            "SELECT approx_percentile_cont(latency_ms, 0.95) FROM trace_usage \
             WHERE started_at > now() - interval '1' day",
        )
        .unwrap();
    }

    #[test]
    fn a_syntax_error_is_invalid_sql_with_its_position() {
        let e = err("SELECT 1 FROM trace_usage WHERE");
        assert_eq!(e.code, code::INVALID_SQL);
        assert_eq!(e.sqlstate, None, "only Postgres raises a SQLSTATE");
        // The `)` is character 46: 26 on the first line, its newline included, then 20.
        let e = err("SELECT 1 FROM trace_usage\nWHERE started_at < )");
        assert_eq!(e.position, Some(46), "{e:?}");
    }

    /// Tier bounds for the bounded-scan cases: `trace_usage` and `flows` end on 2026-07-01;
    /// `tool_calls` has nothing tiered.
    fn bounds_july() -> TierBounds {
        let end = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 7, 1, 0, 0, 0).unwrap();
        TierBounds::new([("trace_usage".to_string(), end), ("flows".to_string(), end)])
    }

    async fn bounded(sql: &str, scope: &Scope) -> Result<(), QueryError> {
        let g = guarded(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        enforce_bounded_scan(&g, scope, &bounds_july(), &LIMITS).await
    }

    #[tokio::test]
    async fn an_all_users_scan_needs_an_id_filter_or_a_31_day_range() {
        let allowed = [
            // 16 days up to the end of the cold tier
            "SELECT count(*) FROM trace_usage WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00'",
            "SELECT count(*) FROM trace_usage \
             WHERE started_at BETWEEN '2025-01-01' AND '2025-01-20'",
            "SELECT count(*) FROM trace_usage \
             WHERE started_at > '2025-01-01' AND started_at < '2025-02-01'",
            // past the end of the cold tier: nothing to read
            "SELECT count(*) FROM trace_usage WHERE started_at > now() - interval '7 days'",
            "SELECT count(*) FROM trace_usage WHERE started_at < now() AND agent_id = 'a'",
            "SELECT count(*) FROM trace_usage WHERE started_at < now() AND user_id IN ('a', 'b')",
            "WITH r AS (SELECT * FROM trace_usage \
               WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00') SELECT count(*) FROM r",
            // nothing tiered yet
            "SELECT count(*) FROM tool_calls WHERE started_at < now()",
        ];
        for sql in allowed {
            bounded(sql, &Scope::superuser())
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
        let refused = [
            // no lower bound
            "SELECT count(*) FROM trace_usage WHERE started_at < now()",
            // 181 days up to the end of the cold tier
            "SELECT count(*) FROM trace_usage WHERE started_at >= TIMESTAMP '2026-01-01 00:00:00'",
            "SELECT count(*) FROM trace_usage \
             WHERE started_at BETWEEN '2025-01-01' AND '2025-03-01'",
            // an OR does not narrow every row
            "SELECT count(*) FROM trace_usage \
             WHERE started_at > TIMESTAMP '2026-06-15 00:00:00' OR user_id IS NOT NULL",
            "SELECT count(*) FROM trace_usage WHERE started_at < now() AND (agent_id = 'a' OR true)",
            // a bound that is not a constant
            "SELECT count(*) FROM trace_usage \
             WHERE started_at > materialized_at AND started_at < now()",
            // the joined dataset has its own time column, unbounded
            "SELECT count(*) FROM trace_usage t JOIN flows f ON f.session_id = t.session_id \
             WHERE t.started_at >= TIMESTAMP '2026-06-15 00:00:00'",
        ];
        for sql in refused {
            let e = bounded(sql, &Scope::superuser()).await.expect_err(sql);
            assert_eq!(e.code, code::NARROW_QUERY, "{sql}: {e:?}");
            assert!(e.message.contains("31 days"), "{sql}: {e:?}");
        }
        let join = bounded(
            "SELECT count(*) FROM trace_usage t JOIN flows f ON f.session_id = t.session_id \
             WHERE t.started_at >= TIMESTAMP '2026-06-15 00:00:00'",
            &Scope::superuser(),
        )
        .await
        .unwrap_err();
        assert!(
            join.message.contains("created_at"),
            "names the column: {join:?}"
        );
    }

    #[tokio::test]
    async fn a_member_scan_is_already_narrowed_to_their_own_rows() {
        bounded(
            "SELECT count(*) FROM trace_usage WHERE started_at < now()",
            &Scope::member(uuid::Uuid::from_u128(1)),
        )
        .await
        .unwrap();
    }

    #[test]
    fn rejects_a_cte_named_like_a_hidden_raw_relation() {
        for sql in [
            "WITH __ins_raw_trace_usage AS (SELECT 1 AS x) SELECT * FROM __ins_raw_trace_usage",
            "SELECT * FROM (WITH __INS_RAW_trace_usage AS (SELECT 1 AS x) \
               SELECT * FROM __INS_RAW_trace_usage) t, trace_usage WHERE started_at < now()",
            "WITH a AS (WITH __ins_raw_flows AS (SELECT 1) SELECT 1) \
               SELECT * FROM trace_usage WHERE started_at < now()",
        ] {
            let e = err(sql);
            assert_eq!(e.code, code::UNKNOWN_RELATION, "{sql}: {e:?}");
        }
    }

    #[tokio::test]
    async fn every_scan_branch_needs_its_own_bound() {
        let refused = [
            // the second branch is unbounded; the first one's bound must not cover it
            "SELECT user_id FROM trace_usage WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00' \
             UNION ALL SELECT user_id FROM trace_usage WHERE started_at < now()",
            "WITH a AS (SELECT user_id FROM trace_usage WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00'), \
                  b AS (SELECT user_id FROM trace_usage WHERE started_at < now()) \
             SELECT * FROM a UNION ALL SELECT * FROM b",
            // an id filter in one branch does not cover another
            "SELECT 1 FROM trace_usage WHERE started_at < now() AND agent_id = 'a' \
             UNION ALL SELECT 1 FROM trace_usage WHERE started_at < now()",
            // a subquery inside an expression
            "SELECT 1 FROM flows WHERE created_at >= TIMESTAMP '2026-06-15 00:00:00' \
               AND session_id IN (SELECT session_id FROM trace_usage WHERE started_at < now())",
        ];
        for sql in refused {
            let e = bounded(sql, &Scope::superuser()).await.expect_err(sql);
            assert_eq!(e.code, code::NARROW_QUERY, "{sql}: {e:?}");
        }
        let allowed = [
            "SELECT 1 FROM trace_usage WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00' \
             UNION ALL SELECT 1 FROM trace_usage WHERE started_at >= TIMESTAMP '2026-06-20 00:00:00'",
            // an enclosing SELECT's bound covers its FROM subquery
            "SELECT count(*) FROM (SELECT * FROM trace_usage) t \
             WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00'",
        ];
        for sql in allowed {
            bounded(sql, &Scope::superuser())
                .await
                .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }

    #[test]
    fn decimal128_decodes_with_its_scale() {
        let arr = Decimal128Array::from(vec![Some(123_456_789_i128), None])
            .with_precision_and_scale(18, 8)
            .unwrap();
        assert_eq!(
            cell(&arr, 0),
            Value::Number(Number::from_f64(1.23456789).unwrap())
        );
        assert_eq!(cell(&arr, 1), Value::Null);
    }

    #[test]
    fn scope_predicate_fails_closed_and_scopes_members() {
        assert_eq!(scope_predicate(&Scope::superuser()), "true");
        let empty = Scope {
            user_ids: Vec::new(),
            all: false,
            unattributed: false,
        };
        assert_eq!(scope_predicate(&empty), "false");
        let m = scope_predicate(&Scope::member(uuid::Uuid::from_u128(1)));
        assert!(m.contains("user_id") && m.contains("IN"), "{m}");
    }
}
