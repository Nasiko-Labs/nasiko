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
//! The scope comes from the caller's identity, never from the arguments or the SQL (§7); resolving
//! an identity to a [`Scope`] is the adapter's job. This module only applies the `Scope` it is
//! given, and refuses a `user_id` filter that names someone outside it ([`crate::scope`]).

use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, SemaphorePermit};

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
use sqlparser::parser::Parser;
use sqlx::postgres::PgRow;
use sqlx::{Column, PgPool, Row, TypeInfo, ValueRef};
use std::collections::BTreeSet;
use std::ops::ControlFlow;
use uuid::Uuid;

use crate::limits::LIMITS;
use crate::result::{ColumnMeta, Meta, Plan, QueryError, QueryResult, Row as ResultRow};
use crate::scope::{self, Scope};
use crate::spec::{PG_VIEWS, PgView};

/// The read-only role the migration creates; `run` drops to it for the query itself.
pub const READONLY_ROLE: &str = "insights_ro";
/// The schema the views live in; the only relations a query may name.
pub const SCHEMA: &str = "insights";
/// Session GUCs the views read for scope (`insights.visible`), set per request by `run`.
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
    /// Parse, guard and `EXPLAIN` only — return the plan estimate and run nothing.
    #[serde(default)]
    pub validate: bool,
}

/// What a valid query is allowed to touch, gathered while guarding so `run` can name the source.
struct Guarded {
    /// The `insights.<view>` relations the query reads, for `meta.source`.
    views: Vec<String>,
    /// The users its `user_id` filters name, for `run` to check against the scope.
    named_users: Vec<Uuid>,
    /// The parsed statement serialized back to SQL: no trailing `;` or comment, so it can be
    /// wrapped in a subquery. This, not the caller's text, is what runs.
    sql: String,
}

/// Parse and check the SQL. On success, the `insights.*` views it reads.
pub fn guard(sql: &str) -> Result<(), QueryError> {
    guarded(sql).map(|_| ())
}

fn guarded(sql: &str) -> Result<Guarded, QueryError> {
    let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql)
        .map_err(|e| QueryError::new("42601", e.to_string()))?;
    let [statement] = statements.as_slice() else {
        return Err(QueryError::rejected("send exactly one statement"));
    };
    let Statement::Query(query) = statement else {
        return Err(QueryError::rejected(format!(
            "only a read-only SELECT is allowed, not {}",
            statement_kind(statement)
        )));
    };
    if top_select_into(query) {
        return Err(QueryError::rejected("SELECT INTO is not allowed"));
    }

    if let Some(kind) = function_table_factor(statement) {
        return Err(QueryError::rejected(format!(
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
        return Err(QueryError::rejected(format!(
            "relation {r} is not allowed; query only insights.* views (see insights_catalog)"
        )));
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
        return Err(QueryError::rejected(format!("function {f} is not allowed")));
    }

    Ok(Guarded {
        views: views.into_iter().collect(),
        named_users: scope::named_user_ids(statement),
        sql: query.to_string(),
    })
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
/// unknown relations. The read-only role and views are the real guard, so missing a deeply nested
/// CTE name only risks a false rejection, never a leak.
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

/// Calls allowed in flight at once ([`LIMITS`]`.pg_concurrent_calls`), across guard and execution.
static SLOTS: Semaphore = Semaphore::const_new(LIMITS.pg_concurrent_calls as usize);
/// How long a call waits for a slot before it is refused as busy.
const SLOT_WAIT: Duration = Duration::from_secs(5);

async fn acquire_slot() -> Result<SemaphorePermit<'static>, QueryError> {
    match tokio::time::timeout(SLOT_WAIT, SLOTS.acquire()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(QueryError::new(
            "rate_limited",
            format!(
                "{} insights_pg_query calls are already running; retry shortly",
                LIMITS.pg_concurrent_calls
            ),
        )),
    }
}

/// Guard, then execute under the read-only role with the caller's scope. On `validate`, `EXPLAIN`
/// only. Every failure is a [`QueryError`] the agent can read and fix.
pub async fn run(
    pool: &PgPool,
    input: &PgQueryInput,
    scope: &Scope,
) -> Result<QueryResult, QueryError> {
    let started = Instant::now();
    let _permit = acquire_slot().await?;
    let guarded = guarded(&input.sql)?;
    scope.refuse_outside(&guarded.named_users)?;
    let mut tx = pool.begin().await.map_err(internal)?;

    // Read-only transaction, bounded, then drop to the role that can read only insights.* .
    exec(&mut tx, "SET TRANSACTION READ ONLY").await?;
    exec(
        &mut tx,
        &format!("SET LOCAL statement_timeout = {}", LIMITS.pg_timeout_ms),
    )
    .await?;
    exec(&mut tx, &format!("SET LOCAL work_mem = '{WORK_MEM}'")).await?;
    set_scope(&mut tx, scope).await?;
    exec(&mut tx, &format!("SET LOCAL ROLE {READONLY_ROLE}")).await?;

    if input.validate {
        let plan = explain(&mut tx, &guarded.sql).await?;
        drop(tx);
        return Ok(QueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: meta(&guarded, false, started),
            plan: Some(plan),
            next_cursor: None,
            error: None,
        });
    }

    // Wrap to enforce the row cap: one row over the cap means the result was cut.
    let cap = LIMITS.max_rows;
    let wrapped = format!(
        "SELECT * FROM ( {} ) AS insights_q LIMIT {}",
        guarded.sql,
        cap + 1
    );
    let mut rows = sqlx::query(&wrapped)
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| db_error(e, &guarded))?;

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

async fn explain(tx: &mut sqlx::PgConnection, sql: &str) -> Result<Plan, QueryError> {
    let guarded = Guarded {
        views: Vec::new(),
        named_users: Vec::new(),
        sql: String::new(),
    };
    let row = sqlx::query(&format!("EXPLAIN (FORMAT JSON) {sql}"))
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| db_error(e, &guarded))?;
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
    QueryError::new("internal", e.to_string())
}

/// Map a Postgres error on the query itself to the envelope, passing the SQLSTATE through and, for
/// an unknown column or table, adding a did-you-mean hint from the views the query reads.
fn db_error(e: sqlx::Error, guarded: &Guarded) -> QueryError {
    let Some(db) = e.as_database_error() else {
        return internal(e);
    };
    let code = db
        .code()
        .map(|c| c.into_owned())
        .unwrap_or_else(|| "error".into());
    let message = db.message().to_string();
    let hint = match code.as_str() {
        // undefined_column
        "42703" => Some(column_hint(&message, guarded)),
        // undefined_table
        "42P01" => {
            Some("query only the insights.* views; call insights_catalog for the list".into())
        }
        _ => None,
    };
    QueryError {
        hint,
        ..QueryError::new(&code, message)
    }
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
        assert_eq!(e.code, "rejected");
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
    fn a_syntax_error_passes_the_postgres_sqlstate() {
        assert_eq!(err("SELECT 1 FROM insights.flows WHERE").code, "42601");
    }

    #[test]
    fn rejects_a_function_table_factor_even_when_a_cte_shares_its_name() {
        let e = err("WITH set_config AS (SELECT 1 AS x) \
             SELECT * FROM set_config('insights.scope_all', '1', true)");
        assert!(e.message.contains("not allowed"), "{}", e.message);
        assert!(guard("SELECT * FROM generate_series(1, 3)").is_err());
        assert!(guard("SELECT * FROM insights.flows, LATERAL set_config('a','b',true)").is_err());
    }

    #[test]
    fn a_cte_reference_without_args_is_still_fine() {
        guard("WITH t AS (SELECT 1 AS x) SELECT * FROM t").unwrap();
    }

    #[test]
    fn guarded_sql_drops_trailing_semicolon_and_comment() {
        for raw in ["SELECT 1;", "SELECT 1 -- trailing", "SELECT 1; -- c"] {
            let g = guarded(raw).unwrap();
            assert_eq!(g.sql, "SELECT 1", "{raw}");
            let wrapped = format!("SELECT * FROM ( {} ) AS insights_q LIMIT 1", g.sql);
            assert!(Parser::parse_sql(&PostgreSqlDialect {}, &wrapped).is_ok());
        }
    }

    #[test]
    fn edit_distance_catches_a_typo() {
        assert_eq!(edit_distance("cost_usd", "cost_usdd"), 1);
        assert!(edit_distance("agent_id", "wholly_unrelated") > 2);
    }
}
