//! `insights_lance_query` (TECH-2026-050 A3, NAS-2060): run one read-only DataFusion `SELECT` over
//! the cold tier (the Lance datasets) and return the same chart-ready `{rows, columns, meta}`
//! envelope as [`crate::pg_query`].
//!
//! Three layers of defence, in the order they run:
//!  1. [`guard`] parses the SQL (`sqlparser`) and rejects anything that is not a single `SELECT` /
//!     `WITH … SELECT` over the [`spec::LANCE_DATASETS`] names using allow-listed functions, and
//!     requires a filter on a dataset's time column (INS-7). Clear, fixable errors — not the
//!     security boundary.
//!  2. [`run`] never exposes a raw Lance dataset. Each referenced dataset is registered under a
//!     hidden name and reached only through a generated view that (a) projects *only* the dataset's
//!     exposed columns, dropping content (INS-8); (b) filters `user_id` to the caller's [`Scope`],
//!     resolved from identity and never from the SQL (§7); and (c) keeps only rows older than the
//!     dataset's `cold_max`, so the hot tier is never double-counted (INS-6). The view, not the
//!     guard, is the real guarantee.
//!  3. Execution runs with DDL/DML/statements disabled, a capped spilling memory pool (INS-14), a
//!     wall-clock timeout and a row cap, so one query cannot take a node's memory or run forever.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arrow_array::{
    Array, BooleanArray, Date32Array, Float32Array, Float64Array, Int16Array, Int32Array,
    Int64Array, LargeStringArray, RecordBatch, StringArray, TimestampMicrosecondArray,
};
use arrow_schema::{DataType, TimeUnit};
use chrono::{DateTime, Utc};
use datafusion::error::DataFusionError;
use datafusion::execution::context::{SQLOptions, SessionContext};
use datafusion::execution::memory_pool::FairSpillPool;
use datafusion::execution::runtime_env::RuntimeEnvBuilder;
use datafusion::prelude::SessionConfig;
use lance::datafusion::LanceTableProvider;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};
use sqlparser::ast::{BinaryOperator, Expr, Statement, visit_expressions, visit_relations};
use sqlparser::dialect::GenericDialect;
use sqlparser::parser::Parser;

use nasiko_event_store::EventStore;

use crate::catalog::TierBounds;
use crate::limits::LIMITS;
use crate::pg_query::{
    ALLOWED_FUNCTIONS, ColumnMeta, Meta, Plan, QueryError, Scope, between_quotes,
    collect_cte_names, last_ident, nearest, statement_kind, top_select_into,
};
use crate::spec::{LANCE_DATASETS, LanceDataset};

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

/// What one `insights_lance_query` call takes. Scope and limits are set by the server, never here.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct LanceQueryInput {
    /// One read-only `SELECT` (or `WITH … SELECT`) over the Lance datasets (see `insights_catalog`).
    pub sql: String,
    /// Parse, guard and plan only — prove the query is valid and run nothing.
    #[serde(default)]
    pub validate: bool,
}

/// A chart/table-ready result: typed `columns`, `rows` as JSON objects, and `meta` saying where the
/// numbers came from and whether they were cut. Mirrors `pg_query::PgQueryResult` so the two tools'
/// output is one shape.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct LanceQueryResult {
    pub rows: Vec<Value>,
    pub columns: Vec<ColumnMeta>,
    pub meta: Meta,
    /// Present only for `validate: true`: that the query planned, nothing executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
}

/// What a valid query is allowed to touch, gathered while guarding so `run` knows which datasets to
/// register and `meta` can name the source.
struct Guarded {
    /// The Lance datasets the query reads, in name order.
    datasets: Vec<&'static LanceDataset>,
}

/// Parse and check the SQL. For clear, fixable errors before the query reaches DataFusion.
pub fn guard(sql: &str) -> Result<(), QueryError> {
    guarded(sql).map(|_| ())
}

fn guarded(sql: &str) -> Result<Guarded, QueryError> {
    let statements = Parser::parse_sql(&GenericDialect {}, sql).map_err(|e| QueryError {
        code: "42601".into(),
        message: e.to_string(),
        hint: None,
        position: None,
    })?;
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

    let cte_names = collect_cte_names(query);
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
        return Err(QueryError::rejected(format!(
            "relation {r} is not allowed; query only the Lance datasets (see insights_catalog)"
        )));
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
        return Err(QueryError::rejected(format!("function {f} is not allowed")));
    }

    let datasets: Vec<&'static LanceDataset> = datasets.into_values().collect();
    enforce_time_filter(statement, &datasets)?;

    Ok(Guarded { datasets })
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
    Err(QueryError::rejected(format!(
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

/// Guard, then execute over the cold tier with the caller's scope. On `validate`, plan only. Every
/// failure is a [`QueryError`] the agent can read and fix.
pub async fn run(
    store: &EventStore,
    bounds: &TierBounds,
    input: &LanceQueryInput,
    scope: &Scope,
) -> Result<LanceQueryResult, QueryError> {
    let guarded = guarded(&input.sql)?;
    enforce_bounded_scan(&input.sql, &guarded, scope)?;
    let started = Instant::now();

    let ctx = session();
    register_scoped_views(&ctx, store, bounds, &guarded, scope).await?;

    let opts = SQLOptions::new()
        .with_allow_ddl(false)
        .with_allow_dml(false)
        .with_allow_statements(false);

    if input.validate {
        // Build and optimize the plan to prove it is valid; run nothing.
        ctx.sql_with_options(&input.sql, opts)
            .await
            .map_err(|e| df_error(e, &guarded))?
            .into_optimized_plan()
            .map_err(|e| df_error(e, &guarded))?;
        return Ok(LanceQueryResult {
            rows: Vec::new(),
            columns: Vec::new(),
            meta: meta(&guarded, 0, false, started),
            plan: Some(Plan {
                est_rows: 0.0,
                est_cost: 0.0,
            }),
        });
    }

    let cap = LIMITS.max_rows;
    let wrapped = format!(
        "SELECT * FROM ( {} ) AS insights_q LIMIT {}",
        input.sql,
        cap + 1
    );
    let df = ctx
        .sql_with_options(&wrapped, opts)
        .await
        .map_err(|e| df_error(e, &guarded))?;
    let batches =
        tokio::time::timeout(Duration::from_millis(LIMITS.lance_timeout_ms), df.collect())
            .await
            .map_err(|_| QueryError {
                code: "timeout".into(),
                message: format!(
                    "the query ran longer than {} ms; narrow the time range or aggregate",
                    LIMITS.lance_timeout_ms
                ),
                hint: None,
                position: None,
            })?
            .map_err(|e| df_error(e, &guarded))?;

    let (columns, mut rows) = rows_from_batches(&batches, &guarded);
    let truncated = rows.len() as u64 > cap;
    if truncated {
        rows.truncate(cap as usize);
    }
    let scanned = rows.len() as u64;
    Ok(LanceQueryResult {
        columns,
        rows,
        meta: meta(&guarded, scanned, truncated, started),
        plan: None,
    })
}

/// INS-7, the all-rows part: a superuser scan over every user's rows must be narrowed, since the
/// scope view adds no `user_id` filter for them. A member's scan is already bounded by that filter,
/// so this only applies to [`Scope::all`].
fn enforce_bounded_scan(sql: &str, guarded: &Guarded, scope: &Scope) -> Result<(), QueryError> {
    if !scope.all {
        return Ok(());
    }
    let statements = Parser::parse_sql(&GenericDialect {}, sql).map_err(|_| {
        QueryError::rejected("could not parse the query to check its scan is bounded")
    })?;
    let facts = where_facts(&statements[0]);
    let has_id_filter = ID_COLUMNS
        .iter()
        .any(|c| facts.get(*c).is_some_and(|f| f & flag::EQ != 0));
    let time_bounded = guarded.datasets.iter().any(|d| {
        facts
            .get(d.time_column)
            .is_some_and(|f| f & flag::EQ != 0 || (f & flag::LOWER != 0 && f & flag::UPPER != 0))
    });
    if has_id_filter || time_bounded {
        return Ok(());
    }
    Err(QueryError::rejected(format!(
        "narrow the query: add an = or IN filter on user_id, agent_id or session_id, or bound the \
         time range on both ends (ideally within {} days)",
        LIMITS.lance_max_days_without_id_filter
    )))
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
        Some(ts) => format!(
            "\"{}\" < arrow_cast('{}', 'Timestamp(Microsecond, Some(\"UTC\"))')",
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

fn meta(guarded: &Guarded, scanned_rows: u64, truncated: bool, started: Instant) -> Meta {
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
    Meta {
        source,
        scanned_rows,
        freshness: Utc::now().to_rfc3339(),
        truncated,
        took_ms: started.elapsed().as_millis() as u64,
    }
}

/// Turn the result batches into typed `columns` and JSON `rows`. Column units come from the exposed
/// column docs of the datasets the query read, matched by output name.
fn rows_from_batches(batches: &[RecordBatch], guarded: &Guarded) -> (Vec<ColumnMeta>, Vec<Value>) {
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
            rows.push(Value::Object(map));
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
    QueryError {
        code: "internal".into(),
        message: e.to_string(),
        hint: None,
        position: None,
    }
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
            code: "undefined_column".into(),
            message,
            position: None,
        };
    }
    if matches!(e, DataFusionError::ResourcesExhausted(_))
        || message.contains("Resources exhausted")
    {
        return QueryError {
            code: "resource_exhausted".into(),
            message: "the query exceeded its memory budget; aggregate, add filters, or narrow the \
                      time range"
                .into(),
            hint: None,
            position: None,
        };
    }
    if let DataFusionError::SQL(pe, _) = &e {
        return QueryError {
            code: "42601".into(),
            message: pe.to_string(),
            hint: None,
            position: None,
        };
    }
    QueryError::rejected(message)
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
        assert_eq!(e.code, "rejected");
        assert!(e.message.contains("time column"), "{e:?}");
    }

    #[test]
    fn rejects_a_non_select_statement() {
        assert!(
            err("DELETE FROM trace_usage WHERE started_at < now()")
                .message
                .contains("SELECT")
        );
        assert!(
            err("UPDATE flows SET status = 'x' WHERE created_at < now()")
                .message
                .contains("SELECT")
        );
    }

    #[test]
    fn rejects_a_relation_that_is_not_a_dataset() {
        assert!(
            err("SELECT * FROM users WHERE started_at < now()")
                .message
                .contains("not allowed")
        );
        // the hidden raw name is never addressable
        assert!(
            err("SELECT * FROM __ins_raw_trace_usage WHERE started_at < now()")
                .message
                .contains("not allowed")
        );
        // a Postgres-style schema qualifier is not how Lance datasets are named
        assert!(
            err("SELECT * FROM insights.trace_usage WHERE started_at < now()")
                .message
                .contains("not allowed")
        );
    }

    #[test]
    fn rejects_a_disallowed_function_but_allows_approx() {
        assert!(
            err("SELECT pg_sleep(1) FROM trace_usage WHERE started_at < now()")
                .message
                .contains("pg_sleep")
        );
        guard(
            "SELECT approx_percentile_cont(latency_ms, 0.95) FROM trace_usage \
             WHERE started_at > now() - interval '1' day",
        )
        .unwrap();
    }

    #[test]
    fn a_syntax_error_passes_the_sqlstate() {
        assert_eq!(err("SELECT 1 FROM trace_usage WHERE").code, "42601");
    }

    #[test]
    fn superuser_scan_needs_a_bound_or_id_filter() {
        let g = guarded("SELECT count(*) FROM trace_usage WHERE started_at < now()").unwrap();
        // open-ended range + all rows → refused
        let e = enforce_bounded_scan(
            "SELECT count(*) FROM trace_usage WHERE started_at < now()",
            &g,
            &Scope::superuser(),
        )
        .expect_err("should be refused");
        assert!(e.message.contains("narrow"), "{e:?}");
        // an id filter makes it fine
        let ok =
            guarded("SELECT count(*) FROM trace_usage WHERE started_at < now() AND agent_id = 'a'")
                .unwrap();
        enforce_bounded_scan(
            "SELECT count(*) FROM trace_usage WHERE started_at < now() AND agent_id = 'a'",
            &ok,
            &Scope::superuser(),
        )
        .unwrap();
    }

    #[test]
    fn a_member_scan_is_always_allowed_by_the_bound_check() {
        let g = guarded("SELECT count(*) FROM trace_usage WHERE started_at < now()").unwrap();
        enforce_bounded_scan(
            "SELECT count(*) FROM trace_usage WHERE started_at < now()",
            &g,
            &Scope::member(uuid::Uuid::from_u128(1)),
        )
        .unwrap();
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
