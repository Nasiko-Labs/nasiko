//! `insights_pg_query` (TECH-2026-050 A2, NAS-2058/NAS-2059): run one read-only `SELECT` over the
//! `insights.*` views and return the chart-ready [`QueryResult`] envelope.
//!
//! Two layers of defence, in the order they run:
//!  1. [`guard`] parses the SQL (`sqlparser`, Postgres dialect) and rejects anything that is not a
//!     single `SELECT` / `WITH … SELECT` over `insights.*` relations using allow-listed functions.
//!     This is for clear, fixable errors — not the security boundary.
//!  2. [`run`] executes it in a `READ ONLY` transaction as the `insights_ro` role, which can read
//!     only the `insights.*` views, with the caller's [`Scope`] set as session GUCs the views read
//!     (so a query can only ever return rows the caller may see), under a statement timeout, a
//!     `work_mem` cap and a row cap. The role, the read-only transaction and the scoped views are
//!     the real guarantee.
//!
//! What runs is the parsed statement printed back, never the caller's text, so a trailing `;` or
//! comment cannot break the row-cap wrapper. At most
//! [`LIMITS.pg_concurrent_calls`](crate::limits::Limits::pg_concurrent_calls) calls hold a
//! connection at once in one server, so a burst cannot take the application's pool. Errors use the
//! shared [`code`]s, with Postgres's SQLSTATE beside them and the position in the caller's text.
//!
//! The scope comes from the caller's identity, never from the arguments or the SQL (§7); resolving
//! an identity to a [`Scope`] is the adapter's job. This module only applies the `Scope` it is
//! given, and refuses a `user_id` filter that names someone outside it ([`crate::scope`]).

use std::sync::LazyLock;
use std::time::{Duration, Instant};

use chrono::Utc;
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Map, Value};
use sqlparser::ast::{
    Expr, ObjectName, Query, SetExpr, Statement, TableFactor, Visit, Visitor, visit_expressions,
    visit_relations,
};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlx::error::DatabaseError;
use sqlx::postgres::{PgDatabaseError, PgErrorPosition, PgRow};
use sqlx::{Column, PgPool, Row, TypeInfo, ValueRef};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use tokio::sync::{Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::limits::LIMITS;
use crate::metrics;
use crate::result::{ColumnMeta, Meta, Plan, QueryError, QueryResult, Row as ResultRow, code};
use crate::scope::{self, Scope};
use crate::spec::{PG_VIEWS, PgView};

/// The calls this server runs at once (§8). A call waits for a slot up to its own timeout, then is
/// refused `rate_limited`. The slot is taken before a pooled connection, so waiting callers hold
/// none. Each server replica keeps its own count.
static RUNNING: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(LIMITS.pg_concurrent_calls as usize));

/// What the row-cap wrapper puts before the query, so a Postgres error position can be read back
/// into the query itself.
const WRAP_PREFIX: &str = "SELECT * FROM ( ";
/// The same for `validate`'s `EXPLAIN`.
const EXPLAIN_PREFIX: &str = "EXPLAIN (FORMAT JSON) ";

/// The read-only role the migration creates; `run` drops to it for the query itself.
pub const READONLY_ROLE: &str = "insights_ro";
/// The schema the views live in; the only relations a query may name.
pub const SCHEMA: &str = "insights";
/// Session GUCs the `insights.*` views read for scope, set per request by `run`.
pub const GUC_USER_IDS: &str = "insights.user_ids";
pub const GUC_SCOPE_ALL: &str = "insights.scope_all";
pub const GUC_UNATTRIBUTED: &str = "insights.unattributed";

/// A conservative per-query working-memory cap, so one sort/hash cannot take a node's memory.
const WORK_MEM: &str = "64MB";

/// The functions a query may call. Everything else is rejected by name, so `pg_sleep`,
/// `pg_read_file`, `set_config`, `dblink` and the like never reach Postgres. Special forms
/// (`CAST`, `EXTRACT`, `SUBSTRING … FROM`, `TRIM`, `CASE`) parse as their own AST nodes, not as
/// function calls, so they are always allowed.
pub(crate) const ALLOWED_FUNCTIONS: &[&str] = &[
    // aggregates
    "count",
    "sum",
    "avg",
    "min",
    "max",
    "stddev",
    "stddev_pop",
    "stddev_samp",
    "variance",
    "var_pop",
    "var_samp",
    "percentile_cont",
    "percentile_disc",
    "mode",
    "corr",
    "covar_pop",
    "covar_samp",
    "bool_and",
    "bool_or",
    "every",
    // window
    "row_number",
    "rank",
    "dense_rank",
    "ntile",
    "lag",
    "lead",
    "first_value",
    "last_value",
    "nth_value",
    "cume_dist",
    "percent_rank",
    // date / time
    "date_trunc",
    "date_part",
    "date_bin",
    "now",
    "to_char",
    "to_timestamp",
    "to_date",
    "age",
    "make_date",
    "make_timestamp",
    "extract",
    // math
    "abs",
    "ceil",
    "ceiling",
    "floor",
    "round",
    "trunc",
    "power",
    "pow",
    "sqrt",
    "exp",
    "ln",
    "log",
    "mod",
    "sign",
    "greatest",
    "least",
    "div",
    // string
    "lower",
    "upper",
    "length",
    "char_length",
    "character_length",
    "substr",
    "left",
    "right",
    "trim",
    "btrim",
    "ltrim",
    "rtrim",
    "concat",
    "concat_ws",
    "replace",
    "split_part",
    "format",
    "starts_with",
    // conditional / null
    "coalesce",
    "nullif",
];

/// What one `insights_pg_query` call takes. Scope and limits are set by the server, never here, so
/// any other argument (a `user_id`, a `scope`) is refused rather than silently ignored.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PgQueryInput {
    /// One read-only `SELECT` (or `WITH … SELECT`) over the `insights.*` views.
    pub sql: String,
    /// Parse, guard and `EXPLAIN` only: check the query and run nothing. An account that sees every
    /// user's rows also gets the plan estimate.
    #[serde(default)]
    pub validate: bool,
}

/// What a valid query is allowed to touch, gathered while guarding so `run` can name the source.
struct Guarded {
    /// The query to run, printed back from the parsed tree (never the caller's raw text).
    query: String,
    /// The caller's own text, to place an error's position where they wrote it.
    text: String,
    /// The `insights.<view>` relations the query reads, for `meta.source`.
    views: Vec<String>,
    /// The users its `user_id` filters name, for `run` to check against the scope.
    named_users: Vec<Uuid>,
}

/// Parse and check the SQL. On success, the `insights.*` views it reads.
pub fn guard(sql: &str) -> Result<(), QueryError> {
    guarded(sql).map(|_| ())
}

fn guarded(sql: &str) -> Result<Guarded, QueryError> {
    let statements =
        Parser::parse_sql(&PostgreSqlDialect {}, sql).map_err(|e| invalid_sql(sql, &e))?;
    let [statement] = statements.as_slice() else {
        return Err(not_allowed("send exactly one statement"));
    };
    let Statement::Query(query) = statement else {
        return Err(not_allowed(format!(
            "only a read-only SELECT is allowed, not {}",
            statement_kind(statement)
        )));
    };
    if top_select_into(query) {
        return Err(not_allowed("SELECT INTO is not allowed"));
    }
    if let Some(kind) = function_table_factor(statement) {
        return Err(not_allowed(format!(
            "{kind} in FROM is not allowed; select from insights.* views only"
        )));
    }

    let cte_names = collect_cte_names(query);
    let mut views = BTreeSet::new();
    let mut bad_relation: Option<String> = None;
    let _ = visit_relations(statement, |name| {
        match classify_relation(name, &cte_names) {
            Relation::View(v) => {
                views.insert(v);
            }
            Relation::Cte => {}
            Relation::Rejected(r) => {
                bad_relation = Some(r);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if let Some(r) = bad_relation {
        return Err(QueryError {
            hint: Some(views_hint()),
            ..QueryError::new(
                code::UNKNOWN_RELATION,
                format!(
                    "relation {r} is not allowed; query only insights.* views (see insights_catalog)"
                ),
            )
        });
    }

    let mut bad_function: Option<String> = None;
    let _ = visit_expressions(statement, |expr| {
        if let Expr::Function(f) = expr
            && let Some(fname) = last_ident(&f.name)
        {
            let lower = fname.to_ascii_lowercase();
            if !ALLOWED_FUNCTIONS.contains(&lower.as_str()) {
                bad_function = Some(lower);
                return ControlFlow::Break(());
            }
        }
        ControlFlow::Continue(())
    });
    if let Some(f) = bad_function {
        return Err(not_allowed(format!("function {f} is not allowed")));
    }

    Ok(Guarded {
        query: query.to_string(),
        text: sql.to_string(),
        views: views.into_iter().collect(),
        named_users: scope::named_user_ids(statement),
    })
}

fn not_allowed(message: impl Into<String>) -> QueryError {
    QueryError::new(code::NOT_ALLOWED, message)
}

/// "the views are: insights.a, insights.b, …", for a query that named something else.
fn views_hint() -> String {
    let names: Vec<&str> = PG_VIEWS.iter().map(|v| v.name).collect();
    format!("the views are: {}", names.join(", "))
}

/// A parse failure, with the 1-based character position sqlparser reports, when it reports one.
/// Shared with the Lance tool, so both report a syntax error the same way.
pub(crate) fn invalid_sql(sql: &str, e: &ParserError) -> QueryError {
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

/// A table factor that calls a function (`FROM set_config(..)`, `generate_series`, `UNNEST`, …),
/// found anywhere in the statement. Only plain named tables, subqueries and joins are allowed, so
/// a CTE named like a function cannot smuggle a call past the function allow-list.
fn function_table_factor(statement: &Statement) -> Option<String> {
    struct Finder(Option<String>);
    impl Visitor for Finder {
        type Break = ();
        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            let bad: Option<String> = match factor {
                TableFactor::Table {
                    name,
                    args: Some(_),
                    ..
                } => Some(format!("function call {name}(..)")),
                TableFactor::Table { .. }
                | TableFactor::Derived { .. }
                | TableFactor::NestedJoin { .. } => None,
                _ => Some("table function".to_string()),
            };
            if bad.is_some() {
                self.0 = bad;
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    let mut finder = Finder(None);
    let _ = statement.visit(&mut finder);
    finder.0
}

enum Relation {
    View(String),
    Cte,
    Rejected(String),
}

fn classify_relation(name: &ObjectName, cte_names: &BTreeSet<String>) -> Relation {
    let parts: Vec<String> = name
        .0
        .iter()
        .filter_map(|p| p.as_ident().map(|i| i.value.to_ascii_lowercase()))
        .collect();
    match parts.as_slice() {
        [one] if cte_names.contains(one) => Relation::Cte,
        [schema, view] if schema == SCHEMA => {
            // PG_VIEWS names are schema-qualified ("insights.trace_spend").
            let full = format!("{SCHEMA}.{view}");
            if is_view(&full) {
                Relation::View(full)
            } else {
                Relation::Rejected(name.to_string())
            }
        }
        _ => Relation::Rejected(name.to_string()),
    }
}

fn is_view(qualified_name: &str) -> bool {
    PG_VIEWS.iter().any(|v| v.name == qualified_name)
}

/// The names bound by `WITH` anywhere in the query, so references to them are not rejected as
/// unknown relations. The set ignores scope: a name bound in one subquery is exempt everywhere.
/// Postgres is safe with that, since the read-only role reads nothing but the views; the Lance
/// guard, where a name can reach a registered provider, refuses its reserved names before using it.
pub(crate) fn collect_cte_names(query: &Query) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    walk_query(query, &mut names);
    names
}

fn walk_query(query: &Query, names: &mut BTreeSet<String>) {
    if let Some(with) = &query.with {
        for cte in &with.cte_tables {
            names.insert(cte.alias.name.value.to_ascii_lowercase());
            walk_query(&cte.query, names);
        }
    }
    walk_set_expr(&query.body, names);
}

fn walk_set_expr(expr: &SetExpr, names: &mut BTreeSet<String>) {
    match expr {
        SetExpr::Select(select) => {
            for twj in &select.from {
                walk_table_factor(&twj.relation, names);
                for join in &twj.joins {
                    walk_table_factor(&join.relation, names);
                }
            }
        }
        SetExpr::Query(q) => walk_query(q, names),
        SetExpr::SetOperation { left, right, .. } => {
            walk_set_expr(left, names);
            walk_set_expr(right, names);
        }
        _ => {}
    }
}

fn walk_table_factor(factor: &TableFactor, names: &mut BTreeSet<String>) {
    match factor {
        TableFactor::Derived { subquery, .. } => walk_query(subquery, names),
        TableFactor::NestedJoin {
            table_with_joins, ..
        } => {
            walk_table_factor(&table_with_joins.relation, names);
            for join in &table_with_joins.joins {
                walk_table_factor(&join.relation, names);
            }
        }
        _ => {}
    }
}

pub(crate) fn last_ident(name: &ObjectName) -> Option<&str> {
    name.0
        .last()
        .and_then(|p| p.as_ident())
        .map(|i| i.value.as_str())
}

pub(crate) fn top_select_into(query: &Query) -> bool {
    matches!(&*query.body, SetExpr::Select(select) if select.into.is_some())
}

/// The statement's variant name (e.g. `Insert`, `Update`, `Copy`), read from its Debug form so the
/// message is helpful without depending on each variant's exact shape.
pub(crate) fn statement_kind(statement: &Statement) -> String {
    format!("{statement:?}")
        .split(|c: char| c == '(' || c == '{' || c.is_whitespace())
        .next()
        .unwrap_or("that statement")
        .to_string()
}

/// Guard, then execute under the read-only role with the caller's scope. On `validate`, `EXPLAIN`
/// only. Every failure is a [`QueryError`] the agent can read and fix.
pub async fn run(
    pool: &PgPool,
    input: &PgQueryInput,
    scope: &Scope,
) -> Result<QueryResult, QueryError> {
    let started = Instant::now();
    let result = run_unmetered(pool, input, scope).await;
    metrics::metrics().call(crate::PG_QUERY_TOOL, started.elapsed(), &result);
    result
}

async fn run_unmetered(
    pool: &PgPool,
    input: &PgQueryInput,
    scope: &Scope,
) -> Result<QueryResult, QueryError> {
    let guarded = guarded(&input.sql)?;
    scope.refuse_outside(&guarded.named_users)?;
    let started = Instant::now();
    // The slot comes before the pooled connection and covers validation too.
    let _slot = admit(&RUNNING, Duration::from_millis(LIMITS.pg_timeout_ms)).await?;
    let mut tx = pool.begin().await.map_err(internal)?;

    // Read-only transaction, bounded, then drop to the role that can read only insights.* .
    exec(&mut tx, "SET TRANSACTION READ ONLY").await?;
    exec(
        &mut tx,
        &format!("SET LOCAL statement_timeout = {}", LIMITS.pg_timeout_ms),
    )
    .await?;
    exec(&mut tx, &format!("SET LOCAL work_mem = '{WORK_MEM}'")).await?;
    // Compiling a plan is decided on its estimated cost, and that counts the parts of a view this
    // caller never runs: a member's 20 ms join spent 100 ms being compiled.
    exec(&mut tx, "SET LOCAL jit = off").await?;
    set_scope(&mut tx, scope).await?;
    exec(&mut tx, &format!("SET LOCAL ROLE {READONLY_ROLE}")).await?;

    if input.validate {
        let plan = explain(&mut tx, &guarded).await?;
        drop(tx);
        return Ok(QueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: meta(&guarded, false, started),
            plan: Some(scope.visible_estimate(plan)),
            next_cursor: None,
            error: None,
        });
    }

    // Wrap to enforce the row cap: one row over the cap means the result was cut. The parsed query,
    // not the caller's text, goes inside, so a trailing `;` or `--` comment cannot break it.
    let cap = LIMITS.max_rows;
    let wrapped = format!(
        "{WRAP_PREFIX}{} ) AS insights_q LIMIT {}",
        guarded.query,
        cap + 1
    );
    let mut rows = sqlx::query(&wrapped)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| db_error(e, &guarded, WRAP_PREFIX))?;

    let truncated = rows.len() as u64 > cap;
    if truncated {
        rows.truncate(cap as usize);
    }
    let columns = rows
        .first()
        .map(|r| row_columns(r, &guarded))
        .unwrap_or_default();
    let json_rows = rows.iter().map(row_to_json).collect();
    Ok(QueryResult {
        rows: json_rows,
        columns,
        meta: meta(&guarded, truncated, started),
        plan: None,
        next_cursor: None,
        error: None,
    })
}

fn meta(guarded: &Guarded, truncated: bool, started: Instant) -> Meta {
    let source = if guarded.views.is_empty() {
        "postgres:insights".to_string()
    } else {
        format!("postgres:{}", guarded.views.join(","))
    };
    Meta {
        source,
        tier_range: None,
        scanned_rows: None,
        freshness: Utc::now(),
        truncated,
        took_ms: started.elapsed().as_millis() as u64,
    }
}

async fn set_scope(tx: &mut sqlx::PgConnection, scope: &Scope) -> Result<(), QueryError> {
    set_config(&mut *tx, GUC_USER_IDS, &scope.user_ids_csv()).await?;
    set_config(&mut *tx, GUC_SCOPE_ALL, if scope.all { "1" } else { "0" }).await?;
    set_config(
        &mut *tx,
        GUC_UNATTRIBUTED,
        if scope.unattributed { "1" } else { "0" },
    )
    .await?;
    Ok(())
}

async fn set_config(
    tx: &mut sqlx::PgConnection,
    name: &str,
    value: &str,
) -> Result<(), QueryError> {
    sqlx::query("SELECT set_config($1, $2, true)")
        .bind(name)
        .bind(value)
        .execute(&mut *tx)
        .await
        .map(|_| ())
        .map_err(internal)
}

async fn exec(tx: &mut sqlx::PgConnection, sql: &str) -> Result<(), QueryError> {
    sqlx::query(sql)
        .execute(&mut *tx)
        .await
        .map(|_| ())
        .map_err(internal)
}

/// Wait up to `wait` for one of `slots`; a caller that gets none in time is told to come back.
async fn admit(slots: &Semaphore, wait: Duration) -> Result<SemaphorePermit<'_>, QueryError> {
    tokio::time::timeout(wait, slots.acquire())
        .await
        .map_err(|_| {
            QueryError::new(
                code::RATE_LIMITED,
                "too many Postgres queries are running at once; try again shortly",
            )
        })?
        .map_err(|e| QueryError::new(code::INTERNAL, e.to_string()))
}

async fn explain(tx: &mut sqlx::PgConnection, guarded: &Guarded) -> Result<Plan, QueryError> {
    let row = sqlx::query(&format!("{EXPLAIN_PREFIX}{}", guarded.query))
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_error(e, guarded, EXPLAIN_PREFIX))?;
    let plan: Value = row.try_get(0).map_err(internal)?;
    let top = plan.get(0).and_then(|p| p.get("Plan"));
    Ok(Plan {
        est_rows: top.and_then(|p| p.get("Plan Rows")).and_then(Value::as_f64),
        est_cost: top
            .and_then(|p| p.get("Total Cost"))
            .and_then(Value::as_f64),
    })
}

fn row_columns(row: &PgRow, guarded: &Guarded) -> Vec<ColumnMeta> {
    row.columns()
        .iter()
        .map(|c| {
            let name = c.name().to_string();
            ColumnMeta {
                ty: c.type_info().name().to_ascii_lowercase(),
                unit: unit_for(&name, guarded),
                name,
            }
        })
        .collect()
}

/// A column's declared unit, matched by exact name against the views the query reads, so the
/// result's units are the catalog's own (`usd`, `tokens`, `ms`, `bytes`, `count`) and match the
/// Lance tool. An aliased or computed column (e.g. `sum(cost_usd) AS total`) has no declared unit.
fn unit_for(name: &str, guarded: &Guarded) -> Option<String> {
    let views: Vec<&PgView> = if guarded.views.is_empty() {
        PG_VIEWS.iter().collect()
    } else {
        guarded
            .views
            .iter()
            .filter_map(|v| PG_VIEWS.iter().find(|pv| pv.name == v.as_str()))
            .collect()
    };
    views
        .iter()
        .find_map(|v| v.columns.iter().find(|c| c.doc.name == name))
        .and_then(|c| c.doc.unit)
        .map(|u| u.as_str().to_string())
}

fn row_to_json(row: &PgRow) -> ResultRow {
    let mut map = Map::new();
    for (i, col) in row.columns().iter().enumerate() {
        map.insert(col.name().to_string(), decode(row, i));
    }
    map
}

/// Decode one cell to JSON by its Postgres type. Unknown types fall back to their text form, then
/// to null — a value we cannot render never fails the whole query.
fn decode(row: &PgRow, i: usize) -> Value {
    if row.try_get_raw(i).map(|v| v.is_null()).unwrap_or(true) {
        return Value::Null;
    }
    let type_name = row.column(i).type_info().name().to_ascii_uppercase();
    match type_name.as_str() {
        "BOOL" => row
            .try_get::<Option<bool>, _>(i)
            .ok()
            .flatten()
            .map(Value::Bool)
            .unwrap_or(Value::Null),
        "INT2" => get::<i16>(row, i),
        "INT4" => get::<i32>(row, i),
        "INT8" => get::<i64>(row, i),
        "FLOAT4" => row
            .try_get::<Option<f32>, _>(i)
            .ok()
            .flatten()
            .and_then(|v| serde_json::Number::from_f64(v as f64))
            .map(Value::Number)
            .unwrap_or(Value::Null),
        "FLOAT8" => row
            .try_get::<Option<f64>, _>(i)
            .ok()
            .flatten()
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        "NUMERIC" => row
            .try_get::<Option<Decimal>, _>(i)
            .ok()
            .flatten()
            .and_then(|d| d.to_f64())
            .and_then(serde_json::Number::from_f64)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        "UUID" => row
            .try_get::<Option<Uuid>, _>(i)
            .ok()
            .flatten()
            .map(|u| Value::String(u.to_string()))
            .unwrap_or(Value::Null),
        "DATE" => stringify(row.try_get::<Option<chrono::NaiveDate>, _>(i)),
        "TIMESTAMPTZ" => row
            .try_get::<Option<chrono::DateTime<Utc>>, _>(i)
            .ok()
            .flatten()
            .map(|t| Value::String(t.to_rfc3339()))
            .unwrap_or(Value::Null),
        "TIMESTAMP" => stringify(row.try_get::<Option<chrono::NaiveDateTime>, _>(i)),
        "JSON" | "JSONB" => row
            .try_get::<Option<Value>, _>(i)
            .ok()
            .flatten()
            .unwrap_or(Value::Null),
        _ => row
            .try_get::<Option<String>, _>(i)
            .ok()
            .flatten()
            .map(Value::String)
            .unwrap_or(Value::Null),
    }
}

fn get<'a, T>(row: &'a PgRow, i: usize) -> Value
where
    T: sqlx::Decode<'a, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Into<serde_json::Number>,
{
    row.try_get::<Option<T>, _>(i)
        .ok()
        .flatten()
        .map(|v| Value::Number(v.into()))
        .unwrap_or(Value::Null)
}

fn stringify<T: ToString>(got: Result<Option<T>, sqlx::Error>) -> Value {
    got.ok()
        .flatten()
        .map(|v| Value::String(v.to_string()))
        .unwrap_or(Value::Null)
}

/// An internal failure (a connection, a `SET`) the agent cannot fix by rewriting the query.
fn internal(e: sqlx::Error) -> QueryError {
    QueryError::new(code::INTERNAL, e.to_string())
}

/// Map a Postgres error on the query itself to the envelope: one of the shared [`code`]s, the
/// SQLSTATE beside it, the position in the caller's own text, and for an unknown column or table a
/// did-you-mean hint from the views the query reads. `prefix` is what the query was wrapped in.
fn db_error(e: sqlx::Error, guarded: &Guarded, prefix: &str) -> QueryError {
    let Some(db) = e.as_database_error() else {
        return internal(e);
    };
    let sqlstate = db.code().map(|c| c.into_owned());
    let state = sqlstate.as_deref().unwrap_or_default();
    let message = db.message().to_string();
    let hint = match state {
        "42703" => Some(column_hint(&message, guarded)),
        "42P01" => Some(views_hint()),
        "57014" => Some(format!(
            "the query ran longer than {} ms; use a rollup view, narrow the time range or aggregate",
            LIMITS.pg_timeout_ms
        )),
        _ => None,
    };
    let position = error_position(db, state, &message, guarded, prefix);
    let code = contract_code(state);
    QueryError {
        hint,
        position,
        sqlstate,
        ..QueryError::new(code, message)
    }
}

/// The shared error code for a Postgres SQLSTATE.
fn contract_code(sqlstate: &str) -> &'static str {
    match sqlstate {
        "42703" => code::UNKNOWN_COLUMN,
        "42P01" => code::UNKNOWN_RELATION,
        "42601" => code::INVALID_SQL,
        // query_canceled: the statement timeout.
        "57014" => code::TIMEOUT,
        // insufficient_privilege: something the read-only role may not read.
        "42501" => code::NOT_ALLOWED,
        // insufficient_resources (out of memory, disk) and program_limit_exceeded.
        s if s.starts_with("53") || s.starts_with("54") => code::RESOURCE_EXHAUSTED,
        _ => code::QUERY_FAILED,
    }
}

/// Where in the caller's text the error is (1-based characters). Postgres counts in the wrapped,
/// printed query; the caller wrote their own text, so the name or token Postgres points at is found
/// again in that text rather than the offset reused.
fn error_position(
    db: &(dyn DatabaseError + 'static),
    sqlstate: &str,
    message: &str,
    guarded: &Guarded,
    prefix: &str,
) -> Option<i32> {
    if matches!(sqlstate, "42703" | "42P01")
        && let Some(name) = between_quotes(message)
        && let Some(at) = locate(&guarded.text, name)
    {
        return Some(at);
    }
    let pg = db.try_downcast_ref::<PgDatabaseError>()?;
    let PgErrorPosition::Original(at) = pg.position()? else {
        return None;
    };
    let in_query = at.checked_sub(prefix.chars().count())?;
    locate(&guarded.text, &token_at(&guarded.query, in_query)?)
}

/// The identifier (or single symbol) at a 1-based character position.
fn token_at(text: &str, position: usize) -> Option<String> {
    let chars: Vec<char> = text.chars().collect();
    let at = position.checked_sub(1)?;
    let first = *chars.get(at)?;
    if !is_word(first) {
        return (!first.is_whitespace()).then(|| first.to_string());
    }
    let start = (0..at)
        .rev()
        .take_while(|&i| is_word(chars[i]))
        .last()
        .unwrap_or(at);
    let end = (at..chars.len())
        .take_while(|&i| is_word(chars[i]))
        .last()?
        + 1;
    Some(chars[start..end].iter().collect())
}

/// The 1-based character position of `needle`'s first whole-word, case-insensitive occurrence.
fn locate(text: &str, needle: &str) -> Option<i32> {
    let hay: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let pin: Vec<char> = needle.chars().map(|c| c.to_ascii_lowercase()).collect();
    if pin.is_empty() || pin.len() > hay.len() {
        return None;
    }
    let wordy = pin.iter().all(|c| is_word(*c));
    (0..=hay.len() - pin.len())
        .find(|&i| {
            hay[i..i + pin.len()] == pin[..]
                && (!wordy
                    || ((i == 0 || !is_word(hay[i - 1]))
                        && hay.get(i + pin.len()).is_none_or(|c| !is_word(*c))))
        })
        .and_then(|i| i32::try_from(i + 1).ok())
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// "column \"foo\" does not exist" → the nearest real column, then the columns of the views read.
fn column_hint(message: &str, guarded: &Guarded) -> String {
    let columns = valid_columns(guarded);
    let bad = between_quotes(message);
    let suggestion = bad
        .and_then(|b| nearest(b, &columns))
        .map(|s| format!("did you mean {s}? "))
        .unwrap_or_default();
    format!("{suggestion}valid columns: {}", columns.join(", "))
}

fn valid_columns(guarded: &Guarded) -> Vec<String> {
    let mut columns = BTreeSet::new();
    for view in &guarded.views {
        if let Some(v) = PG_VIEWS.iter().find(|v| v.name == view) {
            for c in v.columns {
                columns.insert(c.doc.name.to_string());
            }
        }
    }
    if columns.is_empty() {
        // No single view resolved (e.g. all behind a CTE): offer every exposed column.
        for v in PG_VIEWS {
            for c in v.columns {
                columns.insert(c.doc.name.to_string());
            }
        }
    }
    columns.into_iter().collect()
}

pub(crate) fn between_quotes(message: &str) -> Option<&str> {
    let start = message.find('"')? + 1;
    let rest = &message[start..];
    let end = rest.find('"')?;
    Some(&rest[..end])
}

/// The nearest candidate within a small edit distance, so a typo gets one suggestion and an
/// unrelated name gets none.
pub(crate) fn nearest<'a>(bad: &str, candidates: &'a [String]) -> Option<&'a str> {
    candidates
        .iter()
        .map(|c| (edit_distance(bad, c), c))
        .filter(|(d, _)| *d <= 2)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c.as_str())
}

pub(crate) fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(sql: &str) -> QueryError {
        guard(sql).expect_err("should be rejected")
    }

    #[test]
    fn accepts_a_plain_select_over_a_view() {
        guard("SELECT agent_id, sum(cost_usd) AS cost FROM insights.trace_spend GROUP BY 1")
            .unwrap();
    }

    #[test]
    fn accepts_a_with_select_and_its_cte_reference() {
        guard(
            "WITH recent AS (SELECT user_id, cost_usd FROM insights.trace_usage) \
             SELECT user_id, sum(cost_usd) FROM recent GROUP BY 1 ORDER BY 2 DESC LIMIT 10",
        )
        .unwrap();
    }

    #[test]
    fn accepts_a_join_between_two_views() {
        guard(
            "SELECT f.status, count(*) FROM insights.flows f \
             JOIN insights.flow_participants p ON p.flow_id = f.flow_id GROUP BY 1",
        )
        .unwrap();
    }

    #[test]
    fn rejects_a_non_select_statement() {
        assert!(
            err("DELETE FROM insights.trace_usage")
                .message
                .contains("SELECT")
        );
        assert!(
            err("UPDATE insights.flows SET status = 'x'")
                .message
                .contains("SELECT")
        );
        assert!(
            err("INSERT INTO insights.flows (flow_id) VALUES ('x')")
                .message
                .contains("SELECT")
        );
        assert!(err("CREATE TABLE t (a int)").message.contains("SELECT"));
        assert!(
            err("COPY insights.trace_usage TO '/tmp/x'")
                .message
                .contains("SELECT")
        );
        assert!(err("SET work_mem = '1GB'").message.contains("SELECT"));
    }

    #[test]
    fn rejects_more_than_one_statement() {
        let e = err("SELECT 1 FROM insights.flows; SELECT 2 FROM insights.flows");
        assert!(e.message.contains("one statement"), "{e:?}");
    }

    #[test]
    fn rejects_a_relation_outside_the_insights_schema() {
        assert!(
            err("SELECT * FROM public.users")
                .message
                .contains("not allowed")
        );
        assert!(
            err("SELECT * FROM pg_catalog.pg_roles")
                .message
                .contains("not allowed")
        );
        // an unqualified name is not a known view or CTE
        assert!(err("SELECT * FROM users").message.contains("not allowed"));
        // a name that is not one of the views, even in the schema
        assert!(
            err("SELECT * FROM insights.secrets")
                .message
                .contains("not allowed")
        );
    }

    #[test]
    fn rejects_a_disallowed_function() {
        let e = err("SELECT pg_sleep(10) FROM insights.flows");
        assert_eq!(e.code, code::NOT_ALLOWED);
        assert!(e.message.contains("pg_sleep"), "{e:?}");
        assert!(
            err("SELECT set_config('x','y',true) FROM insights.flows")
                .message
                .contains("set_config")
        );
    }

    #[test]
    fn rejects_select_into() {
        assert!(
            err("SELECT user_id INTO x FROM insights.trace_usage")
                .message
                .contains("INTO")
        );
    }

    #[test]
    fn a_syntax_error_is_invalid_sql_with_its_position() {
        assert_eq!(
            err("SELECT 1 FROM insights.flows WHERE").code,
            code::INVALID_SQL
        );
        // sqlparser places an error inside the statement (not one at its end): the `)`.
        let e = err("SELECT 1 FROM insights.flows WHERE )");
        assert_eq!(e.code, code::INVALID_SQL);
        assert_eq!(e.position, Some(36), "{e:?}");
    }

    #[test]
    fn a_relation_outside_the_views_lists_the_views() {
        let e = err("SELECT * FROM public.users");
        assert_eq!(e.code, code::UNKNOWN_RELATION);
        assert!(
            e.hint
                .as_deref()
                .is_some_and(|h| h.contains("insights.trace_usage")),
            "{e:?}"
        );
    }

    #[test]
    fn what_runs_is_the_parsed_query_without_a_trailing_semicolon_or_comment() {
        for sql in [
            "SELECT count(*) FROM insights.flows;",
            "SELECT count(*) FROM insights.flows -- the total",
            "SELECT count(*) FROM insights.flows; -- the total",
        ] {
            let g = guarded(sql).unwrap();
            assert_eq!(g.query, "SELECT count(*) FROM insights.flows", "{sql}");
            assert_eq!(g.text, sql);
        }
    }

    #[test]
    fn each_sqlstate_maps_to_a_shared_code() {
        assert_eq!(contract_code("42703"), code::UNKNOWN_COLUMN);
        assert_eq!(contract_code("42P01"), code::UNKNOWN_RELATION);
        assert_eq!(contract_code("42601"), code::INVALID_SQL);
        assert_eq!(contract_code("57014"), code::TIMEOUT);
        assert_eq!(contract_code("42501"), code::NOT_ALLOWED);
        assert_eq!(contract_code("53200"), code::RESOURCE_EXHAUSTED);
        assert_eq!(contract_code("54001"), code::RESOURCE_EXHAUSTED);
        assert_eq!(contract_code("22012"), code::QUERY_FAILED);
    }

    #[test]
    fn a_position_is_found_again_in_the_callers_text() {
        let text = "select  COST_USDD\nfrom insights.trace_usage";
        assert_eq!(locate(text, "cost_usdd"), Some(9));
        // whole words only: `cost` is not found inside `cost_usdd`
        assert_eq!(locate(text, "cost"), None);
        assert_eq!(
            token_at("SELECT cost_usdd FROM x", 10).as_deref(),
            Some("cost_usdd")
        );
        assert_eq!(token_at("SELECT a = b", 10).as_deref(), Some("="));
        assert_eq!(token_at("SELECT a", 7), None);
    }

    #[tokio::test]
    async fn a_call_with_no_free_slot_is_rate_limited() {
        let slots = Semaphore::new(1);
        let _held = slots.acquire().await.unwrap();
        let e = admit(&slots, Duration::from_millis(20))
            .await
            .expect_err("every slot is taken");
        assert_eq!(e.code, code::RATE_LIMITED);
        drop(_held);
        let _slot = admit(&slots, Duration::from_millis(20))
            .await
            .expect("a slot is free again");
    }

    #[test]
    fn rejects_a_function_table_factor_even_when_a_cte_shares_its_name() {
        let e = err("WITH set_config AS (SELECT 1 AS x) \
             SELECT * FROM set_config('insights.scope_all', '1', true)");
        assert_eq!(e.code, code::NOT_ALLOWED, "{}", e.message);
        assert!(guard("SELECT * FROM generate_series(1, 3)").is_err());
        assert!(guard("SELECT * FROM insights.flows, LATERAL set_config('a','b',true)").is_err());
    }

    #[test]
    fn a_cte_reference_without_args_is_still_fine() {
        guard("WITH t AS (SELECT 1 AS x) SELECT * FROM t").unwrap();
    }

    #[test]
    fn guarded_query_drops_trailing_semicolon_and_comment() {
        for raw in ["SELECT 1;", "SELECT 1 -- trailing", "SELECT 1; -- c"] {
            let g = guarded(raw).unwrap();
            assert_eq!(g.query, "SELECT 1", "{raw}");
            let wrapped = format!("{WRAP_PREFIX}{} ) AS insights_q LIMIT 1", g.query);
            assert!(Parser::parse_sql(&PostgreSqlDialect {}, &wrapped).is_ok());
        }
    }

    #[test]
    fn edit_distance_catches_a_typo() {
        assert_eq!(edit_distance("cost_usd", "cost_usdd"), 1);
        assert!(edit_distance("agent_id", "wholly_unrelated") > 2);
    }
}
