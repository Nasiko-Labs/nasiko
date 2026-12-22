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
//!     naming someone outside it is refused, [`crate::scope`]); and (c) keeps only rows up to
//!     the dataset's `cold_max` and outside unfinished tiering batches, so the hot tier is never double-counted (INS-6). The view,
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
    BinaryOperator, DescribeAlias, Distinct, Expr, ObjectName, Query, Select, SelectItem,
    SelectItemQualifiedWildcardKind, SetExpr, SetOperator, SetQuantifier, Statement, TableAlias,
    TableFactor, TableWithJoins, Visit, Visitor, visit_expressions, visit_relations,
};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::{Parser, ParserError};
use tokio::sync::Semaphore;
use tokio::time::timeout_at;

use nasiko_event_store::EventStore;

use crate::catalog::{TierBounds, cold_end};
use crate::limits::{LIMITS, Limits};
use crate::metrics;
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

/// INS-7, the part that holds for every caller (members included): every scan of a Lance dataset
/// must have a filter on that dataset's time column among the top-level `AND`ed conditions of the
/// `WHERE` that governs it, so a Lance scan is always time-pruned. A comparison in the select list,
/// under `OR`/`NOT`/`CASE`, or against another table's column does not count. The all-rows
/// (superuser) extra check needs the scope and runs in [`run`].
fn enforce_time_filter(
    statement: &Statement,
    datasets: &[&'static LanceDataset],
) -> Result<(), QueryError> {
    if !LIMITS.lance_requires_time_filter || datasets.is_empty() {
        return Ok(());
    }
    let all_scans = scans(statement);
    let time_filtered = !all_scans.is_empty()
        && all_scans.iter().all(|s| {
            let col = s.dataset.time_column;
            s.filters.points.contains(col)
                || !s.filters.lower(col).is_empty()
                || !s.filters.upper(col).is_empty()
        });
    if time_filtered {
        return Ok(());
    }
    let cols: Vec<&str> = datasets.iter().map(|d| d.time_column).collect();
    Err(narrow_query(format!(
        "every Lance query must filter on a time column ({}) of each dataset it reads; add a WHERE \
         bound on each so the scan is time-pruned",
        cols.join(", ")
    )))
}

/// `(qualifier, column)` an expression names, if it is a plain or qualified identifier.
fn column_of(expr: &Expr) -> Option<(Option<String>, String)> {
    match expr {
        Expr::Identifier(i) => Some((None, i.value.to_ascii_lowercase())),
        Expr::CompoundIdentifier(parts) => {
            let col = parts.last()?.value.to_ascii_lowercase();
            let qual =
                (parts.len() >= 2).then(|| parts[parts.len() - 2].value.to_ascii_lowercase());
            Some((qual, col))
        }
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
    let result = run_unmetered(store, bounds, input, scope, limits, started).await;
    metrics::metrics().call(crate::LANCE_QUERY_TOOL, started.elapsed(), &result);
    result
}

async fn run_unmetered(
    store: &EventStore,
    bounds: &TierBounds,
    input: &LanceQueryInput,
    scope: &Scope,
    limits: &Limits,
    started: Instant,
) -> Result<QueryResult, QueryError> {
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
    let scanned = scanned_rows(&plan);
    if let Some(n) = scanned {
        let read: Vec<&str> = guarded.datasets.iter().map(|d| d.name).collect();
        metrics::metrics().lance_scanned(read.join("+"), n);
    }
    Ok(QueryResult {
        columns,
        rows,
        meta: meta(guarded, bounds, scanned, truncated, started),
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
/// `SELECT`'s `WHERE`, plus those of the `SELECT`s enclosing it as a `FROM` subquery, followed
/// through each subquery's select list to the column they really filter (`SELECT x AS started_at`
/// makes an outer `started_at` filter one on `x`). A CTE body or a subquery inside an expression
/// inherits nothing.
fn scans(statement: &Statement) -> Vec<Scan> {
    let query: &Query = match statement {
        Statement::Query(q) => q,
        Statement::Explain { statement, .. } => match statement.as_ref() {
            Statement::Query(q) => q,
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };

    // Every query in the tree is a root for its own `FROM` subqueries; one reached from an
    // enclosing `FROM` is recorded with what it inherits before the visitor gets to it.
    #[derive(Default)]
    struct Collector {
        inherited: BTreeMap<*const Select, Vec<Fact>>,
        out: Vec<Scan>,
    }
    impl Visitor for Collector {
        type Break = ();
        fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
            let mut facts = self
                .inherited
                .remove(&(select as *const Select))
                .unwrap_or_default();
            if let Some(w) = &select.selection {
                facts.extend(facts_of(w));
            }
            let sole = is_sole(select);
            for from in &select.from {
                scan_from(from, &facts, sole, self);
            }
            ControlFlow::Continue(())
        }
    }
    impl Collector {
        fn inherit(&mut self, query: &Query, facts: &[Fact]) {
            // A row limit is applied before the outer filter, so the filter cannot reach the scan.
            if query.limit_clause.is_some()
                || query.fetch.is_some()
                || !query.pipe_operators.is_empty()
            {
                return;
            }
            self.inherit_in_set(&query.body, facts);
        }

        fn inherit_in_set(&mut self, body: &SetExpr, facts: &[Fact]) {
            match body {
                SetExpr::Select(select) => {
                    let inner = facts
                        .iter()
                        .filter_map(|f| {
                            let (qual, col) = source_column(select, &f.col)?;
                            Some(Fact {
                                qual,
                                col,
                                kind: f.kind.clone(),
                            })
                        })
                        .collect();
                    self.inherited.insert(&**select as *const Select, inner);
                }
                SetExpr::Query(q) => self.inherit(q, facts),
                SetExpr::SetOperation {
                    left,
                    op: SetOperator::Union,
                    set_quantifier:
                        SetQuantifier::All | SetQuantifier::Distinct | SetQuantifier::None,
                    right,
                } => {
                    self.inherit_in_set(left, facts);
                    self.inherit_in_set(right, &right_facts(left, right, facts));
                }
                _ => {}
            }
        }
    }

    fn scan_from(from: &TableWithJoins, facts: &[Fact], sole: bool, c: &mut Collector) {
        scan_table(&from.relation, facts, sole, c);
        for join in &from.joins {
            scan_table(&join.relation, facts, sole, c);
        }
    }

    fn scan_table(table: &TableFactor, facts: &[Fact], sole: bool, c: &mut Collector) {
        match table {
            TableFactor::Table { name, alias, .. } => {
                // A CTE reference has no dataset of that name worth scanning here: its body is
                // scanned where it is defined. (A CTE shadowing a dataset name is judged as the
                // dataset: stricter.)
                if let Some(d) = dataset_named(name) {
                    let mine = facts_on(facts, alias.as_ref(), Some(d.name), sole);
                    c.out.push(Scan {
                        dataset: d,
                        filters: Filters::from_facts(mine),
                    });
                }
            }
            TableFactor::Derived {
                subquery, alias, ..
            } => {
                let mine = facts_on(facts, alias.as_ref(), None, sole);
                c.inherit(subquery, &mine);
            }
            TableFactor::NestedJoin {
                table_with_joins, ..
            } => scan_from(table_with_joins, facts, sole, c),
            _ => {}
        }
    }

    let mut collector = Collector::default();
    let _ = query.visit(&mut collector);
    collector.out
}

/// The dataset a one-part relation name refers to.
fn dataset_named(name: &ObjectName) -> Option<&'static LanceDataset> {
    let [part] = name.0.as_slice() else {
        return None;
    };
    dataset(&part.as_ident()?.value.to_ascii_lowercase())
}

/// Whether a `SELECT` reads exactly one relation, so an unqualified column can only be its.
fn is_sole(select: &Select) -> bool {
    select.from.iter().map(count_factors).sum::<usize>() == 1
}

/// How many relations a `FROM` item brings into scope.
fn count_factors(from: &TableWithJoins) -> usize {
    let one = |t: &TableFactor| match t {
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => count_factors(table_with_joins),
        _ => 1,
    };
    one(&from.relation) + from.joins.iter().map(|j| one(&j.relation)).sum::<usize>()
}

/// One condition every row must meet: a column compared with a constant.
#[derive(Clone)]
struct Fact {
    qual: Option<String>,
    col: String,
    kind: FactKind,
}

#[derive(Clone)]
enum FactKind {
    /// `=` or `IN`.
    Point,
    /// `column > x`, `column >= x`, `x < column`, `BETWEEN x AND …`.
    Lower(Expr),
    /// The same the other way round.
    Upper(Expr),
}

/// The facts in the `AND`ed conditions of a `WHERE`. A column compared with anything that itself
/// reads a column or a subquery (`started_at >= started_at - interval '1 day'`) bounds nothing.
fn facts_of(selection: &Expr) -> Vec<Fact> {
    let mut conds = Vec::new();
    conjuncts(selection, &mut conds);
    let mut out = Vec::new();
    let mut add = |(qual, col): (Option<String>, String), kind| out.push(Fact { qual, col, kind });
    for cond in conds {
        match cond {
            Expr::BinaryOp { left, op, right } => {
                let (column, bound, op) = match (column_of(left), column_of(right)) {
                    (Some(c), None) => (c, right.as_ref(), op.clone()),
                    (None, Some(c)) => (c, left.as_ref(), flip(op)),
                    _ => continue,
                };
                if !is_constant(bound) {
                    continue;
                }
                match op {
                    BinaryOperator::Eq => add(column, FactKind::Point),
                    BinaryOperator::Gt | BinaryOperator::GtEq => {
                        add(column, FactKind::Lower(bound.clone()));
                    }
                    BinaryOperator::Lt | BinaryOperator::LtEq => {
                        add(column, FactKind::Upper(bound.clone()));
                    }
                    _ => {}
                }
            }
            Expr::Between {
                expr,
                negated: false,
                low,
                high,
            } => {
                if let Some(column) = column_of(expr) {
                    if is_constant(low) {
                        add(column.clone(), FactKind::Lower((**low).clone()));
                    }
                    if is_constant(high) {
                        add(column, FactKind::Upper((**high).clone()));
                    }
                }
            }
            Expr::InList {
                expr,
                list,
                negated: false,
            } => {
                if let Some(column) = column_of(expr)
                    && list.iter().all(is_constant)
                {
                    add(column, FactKind::Point);
                }
            }
            _ => {}
        }
    }
    out
}

/// Whether an expression reads no column and no subquery.
fn is_constant(expr: &Expr) -> bool {
    visit_expressions(expr, |e| match e {
        Expr::Identifier(_)
        | Expr::CompoundIdentifier(_)
        | Expr::CompoundFieldAccess { .. }
        | Expr::Subquery(_)
        | Expr::Exists { .. }
        | Expr::InSubquery { .. } => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_continue()
}

/// The facts about one relation of a `FROM`, with the qualifier dropped. A qualified column counts
/// only when it names this relation (its alias, or its own name without one), an unqualified one
/// only when the relation is the sole one (`sole`). A column alias list (`t(a, b)`) renames the
/// relation's columns, so nothing is known about them.
fn facts_on(
    facts: &[Fact],
    alias: Option<&TableAlias>,
    name: Option<&str>,
    sole: bool,
) -> Vec<Fact> {
    if alias.is_some_and(|a| !a.columns.is_empty()) {
        return Vec::new();
    }
    let known_as = alias
        .map(|a| a.name.value.to_ascii_lowercase())
        .or_else(|| name.map(str::to_string));
    facts
        .iter()
        .filter(|f| match &f.qual {
            Some(q) => known_as.as_ref() == Some(q),
            None => sole,
        })
        .map(|f| Fact {
            qual: None,
            ..f.clone()
        })
        .collect()
}

/// The column of a `SELECT`'s own `FROM` that its output column `name` is, when it is a plain copy
/// of one and a filter on it can be applied before the `SELECT` itself. `None` when it is computed,
/// ambiguous, or the `SELECT` picks rows by looking at others (a window, `DISTINCT ON`, `TOP`).
fn source_column(select: &Select, name: &str) -> Option<(Option<String>, String)> {
    let windowed = visit_expressions(&select.projection, |e| match e {
        Expr::Function(f) if f.over.is_some() => ControlFlow::Break(()),
        _ => ControlFlow::Continue(()),
    })
    .is_break();
    if windowed
        || select.qualify.is_some()
        || select.top.is_some()
        || select.exclude.is_some()
        || matches!(select.distinct, Some(Distinct::On(_)))
    {
        return None;
    }
    let mut found = None;
    for item in &select.projection {
        let source = match item {
            SelectItem::UnnamedExpr(e) => match column_of(e) {
                Some(c) if c.1 == name => Some(c),
                _ => continue,
            },
            SelectItem::ExprWithAlias { expr, alias } => {
                if !alias.value.eq_ignore_ascii_case(name) {
                    continue;
                }
                column_of(expr)
            }
            // Printed as a bare `*`, it has no EXCEPT / REPLACE / RENAME that changes a column.
            SelectItem::Wildcard(_) if item.to_string() == "*" => Some((None, name.to_string())),
            SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(q), _)
                if item.to_string() == format!("{q}.*") =>
            {
                let qual = last_ident(q)?.to_ascii_lowercase();
                Some((Some(qual), name.to_string()))
            }
            _ => None,
        };
        // Computed, or a second output column that may have the same name.
        if source.is_none() || found.is_some() {
            return None;
        }
        found = source;
    }
    found
}

/// What a filter on a `UNION`'s output says about its right branch. The output columns carry the
/// left branch's names and match the right branch's by position.
fn right_facts(left: &SetExpr, right: &SetExpr, facts: &[Fact]) -> Vec<Fact> {
    if let (Some(l), Some(r)) = (star_of(left), star_of(right)) {
        return if l == r { facts.to_vec() } else { Vec::new() };
    }
    let (Some(l), Some(r)) = (output_names(left), output_names(right)) else {
        return Vec::new();
    };
    facts
        .iter()
        .filter_map(|f| {
            let at = l.iter().position(|n| n.as_ref() == Some(&f.col))?;
            Some(Fact {
                col: r.get(at)?.clone()?,
                ..f.clone()
            })
        })
        .collect()
}

/// The dataset a body is a plain `SELECT *` of, so two of them have the same columns in order.
fn star_of(body: &SetExpr) -> Option<&'static str> {
    match body {
        SetExpr::Select(s) => {
            let ([item], [from]) = (s.projection.as_slice(), s.from.as_slice()) else {
                return None;
            };
            match &from.relation {
                TableFactor::Table {
                    name, alias: None, ..
                } if from.joins.is_empty() && item.to_string() == "*" => {
                    dataset_named(name).map(|d| d.name)
                }
                _ => None,
            }
        }
        SetExpr::Query(q) => star_of(&q.body),
        SetExpr::SetOperation { left, right, .. } => {
            star_of(left).filter(|l| star_of(right) == Some(*l))
        }
        _ => None,
    }
}

/// A body's output column names in order (`None` for an unnamed expression), or `None` when a
/// wildcard hides how many there are.
fn output_names(body: &SetExpr) -> Option<Vec<Option<String>>> {
    match body {
        SetExpr::Select(s) => s
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::UnnamedExpr(e) => Some(column_of(e).map(|(_, c)| c)),
                SelectItem::ExprWithAlias { alias, .. } => {
                    Some(Some(alias.value.to_ascii_lowercase()))
                }
                _ => None,
            })
            .collect(),
        SetExpr::Query(q) => output_names(&q.body),
        SetExpr::SetOperation { left, .. } => output_names(left),
        _ => None,
    }
}

/// The conditions every row of one dataset scan must meet, by column (see [`scans`]).
#[derive(Default)]
struct Filters {
    /// Columns under an `=` or `IN`.
    points: BTreeSet<String>,
    /// `(column, lower bound)`.
    lowers: Vec<(String, Expr)>,
    /// `(column, upper bound)`.
    uppers: Vec<(String, Expr)>,
}

impl Filters {
    fn from_facts(facts: Vec<Fact>) -> Self {
        let mut filters = Self::default();
        for Fact { col, kind, .. } in facts {
            match kind {
                FactKind::Point => {
                    filters.points.insert(col);
                }
                FactKind::Lower(bound) => filters.lowers.push((col, bound)),
                FactKind::Upper(bound) => filters.uppers.push((col, bound)),
            }
        }
        filters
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
/// only rows up to `cold_max` whose batch has finished tiering. A dataset with no cold data yet is registered empty, so a query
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
        let view = scoped_view_sql(d, &raw, scope, bounds);
        ctx.sql(&view)
            .await
            .map_err(internal)?
            .collect()
            .await
            .map_err(internal)?;
    }
    Ok(())
}

fn scoped_view_sql(d: &LanceDataset, raw: &str, scope: &Scope, bounds: &TierBounds) -> String {
    let cols = d
        .exposed
        .iter()
        .map(|c| format!("\"{}\"", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    let scope_pred = scope_predicate(scope);
    let time_pred = match bounds.cold_max(d.bounds_table) {
        // `cold_max` is the newest tiered row's own time, and that row has left Postgres, so it is
        // kept here.
        Some(ts) => format!(
            "\"{}\" <= arrow_cast('{}', 'Timestamp(Microsecond, Some(\"UTC\"))')",
            d.time_column,
            ts.to_rfc3339()
        ),
        // No cold data yet: the view is empty, so nothing is read before tiering has run.
        None => "false".to_string(),
    };
    // An unfinished batch's rows are still in Postgres; showing them here too would count them twice.
    let writing: Vec<String> = bounds
        .writing(d.bounds_table)
        .iter()
        .map(|id| format!("'{id}'"))
        .collect();
    let batch_pred = if writing.is_empty() {
        "true".to_string()
    } else {
        format!("\"batch_id\" NOT IN ({})", writing.join(", "))
    };
    format!(
        "CREATE VIEW \"{}\" AS SELECT {cols} FROM \"{raw}\" \
         WHERE ({scope_pred}) AND ({time_pred}) AND ({batch_pred})",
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

/// Where the cold tier the query read ends (exclusive): one microsecond after the `cold_max` of the
/// time-split datasets it read, the earliest when there are several. `None` when none of them is split by time (session and flow
/// datasets are tiered whole, so a time range says nothing about them) or none has cold data yet.
fn tier_end(guarded: &Guarded, bounds: &TierBounds) -> Option<DateTime<Utc>> {
    guarded
        .datasets
        .iter()
        .filter(|d| matches!(d.split, Split::ByTime | Split::ColdOnly))
        .filter_map(|d| bounds.cold_max(d.bounds_table))
        .min()
        .map(cold_end)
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

    /// The functions the shared allow-list ([`ALLOWED_FUNCTIONS`], written for Postgres) names that
    /// DataFusion does not have, so on the cold tier they pass the guard and fail at planning with
    /// "Invalid function" (NAS-2064). Cold-tier equivalents: `var_samp` for `variance`,
    /// `percentile_cont` or `approx_percentile_cont` for `percentile_disc`, `bool_and` for
    /// `every`, `ceil` for `ceiling`, `%` for `mod`, `signum` for `sign`, `/` on integers for
    /// `div`, `make_date` / `to_timestamp` for `make_timestamp`, subtraction for `age`.
    const NOT_IN_DATAFUSION: &[&str] = &[
        "variance",
        "percentile_disc",
        "mode",
        "every",
        "age",
        "make_timestamp",
        // `EXTRACT(field FROM ts)` is syntax, not a call, and works; only the call form does not.
        "extract",
        "ceiling",
        "mod",
        "sign",
        "div",
        "format",
    ];

    /// Every function the Lance guard lets through is one DataFusion can run, apart from the
    /// documented gaps. A new name in the shared list, or a DataFusion upgrade that adds one of
    /// the gaps, fails here so the list and the gaps are looked at again.
    #[test]
    fn every_allowed_function_runs_on_datafusion_but_the_documented_gaps() {
        let state = session().state();
        let known = |f: &str| {
            state.scalar_functions().contains_key(f)
                || state.aggregate_functions().contains_key(f)
                || state.window_functions().contains_key(f)
        };
        let missing: Vec<&str> = ALLOWED_FUNCTIONS
            .iter()
            .chain(EXTRA_FUNCTIONS)
            .copied()
            .filter(|f| !known(f))
            .collect();
        assert_eq!(missing, NOT_IN_DATAFUSION);
    }

    /// `to_char` exists on both tiers but takes different patterns: DataFusion's are chrono
    /// (`%Y-%m`), Postgres's are `YYYY-MM`. A Postgres pattern on the cold tier is not an error,
    /// it comes back as the literal pattern text (NAS-2064).
    #[tokio::test]
    async fn to_char_on_the_cold_tier_takes_chrono_patterns_not_postgres_ones() {
        let one = |sql: &'static str| async move {
            let batches = session().sql(sql).await.unwrap().collect().await.unwrap();
            datafusion::arrow::util::pretty::pretty_format_batches(&batches)
                .unwrap()
                .to_string()
        };
        assert!(
            one("SELECT to_char(TIMESTAMP '2024-03-01', '%Y-%m') AS v")
                .await
                .contains("2024-03")
        );
        assert!(
            one("SELECT to_char(TIMESTAMP '2024-03-01', 'YYYY-MM') AS v")
                .await
                .contains("YYYY-MM")
        );
    }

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
        let g = guarded(sql)?;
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
            // the guard (no time filter on a dataset) or the all-rows check (window too wide)
            assert!(
                e.message.contains("31 days") || e.message.contains("time column"),
                "{sql}: {e:?}"
            );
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

    #[tokio::test]
    async fn a_qualified_bound_covers_only_its_own_scan() {
        let join =
            "SELECT count(*) FROM trace_usage t JOIN flows f ON f.session_id = t.session_id ";
        // t's bound does not bound f (all-users scope)
        let sql = format!("{join}WHERE t.started_at >= TIMESTAMP '2026-06-15 00:00:00'");
        assert!(bounded(&sql, &Scope::superuser()).await.is_err(), "{sql}");
        // an unqualified column is ambiguous in a join, so bounds neither
        let sql = format!("{join}WHERE started_at >= TIMESTAMP '2026-06-15 00:00:00'");
        assert!(bounded(&sql, &Scope::superuser()).await.is_err(), "{sql}");
        // a bound on a different qualifier does not bound this scan
        let sql = "SELECT count(*) FROM trace_usage t WHERE x.started_at >= TIMESTAMP '2026-06-15 00:00:00'";
        assert!(bounded(sql, &Scope::superuser()).await.is_err(), "{sql}");
        // both bounded passes
        let sql = format!(
            "{join}WHERE t.started_at >= TIMESTAMP '2026-06-15 00:00:00' \
             AND f.created_at >= TIMESTAMP '2026-06-15 00:00:00'"
        );
        bounded(&sql, &Scope::superuser())
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }

    #[test]
    fn the_time_filter_must_be_a_where_condition_on_every_dataset() {
        let refused = [
            // a comparison in the select list is not a filter
            "SELECT started_at > now() - interval '1 day' FROM trace_usage",
            // under OR
            "SELECT 1 FROM trace_usage WHERE started_at > now() - interval '1 day' OR true",
            // only one of two datasets is filtered
            "SELECT 1 FROM trace_usage t JOIN flows f ON f.session_id = t.session_id \
             WHERE t.started_at > now() - interval '1 day'",
            // a member's scan must be time-pruned too
            "SELECT count(*) FROM trace_usage",
        ];
        for sql in refused {
            let e = err(sql);
            assert_eq!(e.code, code::NARROW_QUERY, "{sql}: {e:?}");
        }
        let sql = "SELECT 1 FROM trace_usage t JOIN flows f ON f.session_id = t.session_id \
             WHERE t.started_at > now() - interval '1 day' \
             AND f.created_at > now() - interval '1 day'";
        guarded(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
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
    fn an_outer_filter_reaches_a_scan_only_as_the_column_it_really_filters() {
        let day = "> now() - interval '1 day'";
        let refused = [
            // another column renamed to the time column
            format!(
                "SELECT * FROM (SELECT materialized_at AS started_at FROM trace_usage) WHERE started_at {day}"
            ),
            format!(
                "SELECT * FROM (SELECT now() AS started_at FROM trace_usage) s WHERE s.started_at {day}"
            ),
            format!(
                "SELECT * FROM (SELECT * FROM (SELECT materialized_at AS started_at FROM trace_usage) a) b WHERE b.started_at {day}"
            ),
            format!(
                "SELECT * FROM (SELECT * REPLACE (now() AS started_at) FROM trace_usage) s WHERE s.started_at {day}"
            ),
            format!(
                "SELECT * FROM (SELECT * FROM trace_usage) s(started_at) WHERE s.started_at {day}"
            ),
            format!("SELECT * FROM trace_usage t(started_at) WHERE t.started_at {day}"),
            // the subquery does not output the column, or the filter names another relation
            format!("SELECT * FROM (SELECT user_id FROM trace_usage) s WHERE s.started_at {day}"),
            format!("SELECT * FROM (SELECT * FROM trace_usage) s WHERE x.started_at {day}"),
            // a union matches columns by position, not by name
            format!(
                "SELECT * FROM (SELECT started_at, materialized_at FROM trace_usage UNION ALL SELECT materialized_at, started_at FROM trace_usage) s WHERE s.started_at {day}"
            ),
            // the row limit and the window run before the outer filter
            format!("SELECT * FROM (SELECT * FROM trace_usage LIMIT 5) s WHERE s.started_at {day}"),
            format!(
                "SELECT * FROM (SELECT started_at, row_number() OVER (ORDER BY started_at) AS n FROM trace_usage) s WHERE s.started_at {day}"
            ),
            // a CTE inside the subquery is not what the outer filter reads
            format!(
                "SELECT * FROM (WITH c AS (SELECT user_id FROM trace_usage) SELECT now() AS started_at FROM c) s WHERE s.started_at {day}"
            ),
        ];
        for sql in &refused {
            let e = err(sql);
            // `row_number` may be refused by the function list first; either way it does not run
            assert!(
                e.code == code::NARROW_QUERY || sql.contains("row_number"),
                "{sql}: {e:?}"
            );
        }
        let allowed = [
            format!("SELECT count(*) FROM (SELECT * FROM trace_usage) s WHERE s.started_at {day}"),
            format!("SELECT count(*) FROM (SELECT * FROM trace_usage) WHERE started_at {day}"),
            format!(
                "SELECT count(*) FROM (SELECT started_at AS ts FROM trace_usage) s WHERE s.ts {day}"
            ),
            format!(
                "SELECT count(*) FROM (SELECT t.* FROM trace_usage t) s WHERE s.started_at {day}"
            ),
            format!(
                "SELECT count(*) FROM (SELECT * FROM (SELECT * FROM trace_usage) a) b WHERE b.started_at {day}"
            ),
            format!(
                "SELECT count(*) FROM (SELECT started_at FROM trace_usage UNION ALL SELECT created_at FROM flows) s WHERE s.started_at {day}"
            ),
            format!(
                "SELECT count(*) FROM (SELECT * FROM trace_usage UNION ALL SELECT * FROM trace_usage) s WHERE s.started_at {day}"
            ),
            // each side of a join of subqueries has its own filter
            format!(
                "SELECT count(*) FROM (SELECT * FROM trace_usage) a JOIN (SELECT * FROM flows) b ON a.session_id = b.session_id WHERE a.started_at {day} AND b.created_at {day}"
            ),
        ];
        for sql in &allowed {
            guard(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        }
    }

    #[tokio::test]
    async fn a_filter_against_a_column_or_a_subquery_is_no_filter() {
        for cond in [
            "started_at >= started_at - interval '1 day'",
            "started_at - interval '1 day' <= started_at",
            "started_at BETWEEN started_at - interval '1 day' AND started_at + interval '1 day'",
            "started_at IN (started_at)",
            "started_at >= (SELECT min(created_at) FROM flows WHERE created_at < now())",
        ] {
            let sql = format!("SELECT count(*) FROM trace_usage WHERE {cond}");
            let e = err(&sql);
            assert_eq!(e.code, code::NARROW_QUERY, "{sql}: {e:?}");
        }
        // nor does an id compared with itself lift the all-rows range limit
        let sql =
            "SELECT count(*) FROM trace_usage WHERE started_at < now() AND agent_id IN (agent_id)";
        let e = bounded(sql, &Scope::superuser()).await.expect_err(sql);
        assert_eq!(e.code, code::NARROW_QUERY, "{e:?}");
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
