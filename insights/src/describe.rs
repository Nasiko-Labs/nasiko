//! The insights tools' descriptions (TECH-2026-050 A6), written from the spec so they name exactly
//! the views, datasets, columns and limits the tools serve. Each is built once per process.
//! `tests/snapshots/` holds the reviewed text, so a change to the spec shows up as a diff.
//!
//! The query tools take theirs as `#[tool(description = nasiko_insights::describe::pg_query())]`.

use std::sync::LazyLock;

use crate::catalog::lance_sql_type;
use crate::limits::LIMITS;
use crate::spec::{self, ColumnDoc, Example, LanceDataset, PgView, Split, ViewKind};
use crate::{CATALOG_TOOL, LANCE_QUERY_TOOL, PG_QUERY_TOOL};

/// `insights_catalog`'s description.
pub fn catalog() -> &'static str {
    CATALOG.as_str()
}

/// `insights_pg_query`'s description.
pub fn pg_query() -> &'static str {
    PG_QUERY.as_str()
}

/// `insights_lance_query`'s description.
pub fn lance_query() -> &'static str {
    LANCE_QUERY.as_str()
}

static CATALOG: LazyLock<String> = LazyLock::new(catalog_text);
static PG_QUERY: LazyLock<String> = LazyLock::new(pg_query_text);
static LANCE_QUERY: LazyLock<String> = LazyLock::new(lance_query_text);

fn catalog_text() -> String {
    format!(
        "Describe what {PG_QUERY_TOOL} and {LANCE_QUERY_TOOL} can read: the Postgres views and \
         Lance datasets with every column's type and unit, each dataset's cold_max (its newest \
         row in Lance) and how to read its two tiers together, \
         the join keys, the limits and example queries. \
         Call it before writing an insights query. Read-only; it returns no user data."
    )
}

fn pg_query_text() -> String {
    [
        format!(
            "Run one read-only SELECT (Postgres SQL) on the insights views: usage, spend, tool \
             calls, savings, history selection, settings changes, flows and chat metadata. Only \
             rows of users you may see come back; no query can widen that.\n\n\
             Call {CATALOG_TOOL} first: it lists every column, and each dataset's cold_max, the \
             newest row in {LANCE_QUERY_TOOL}'s tier."
        ),
        section(
            "Views (time column, then key columns with [unit])",
            spec::PG_VIEWS.iter().map(view_line),
        ),
        section(
            "Join keys",
            spec::JOIN_KEYS
                .iter()
                .map(|k| join_key_line(k.name, k.note, k.postgres)),
        ),
        section(
            "Choosing where to read",
            [
                format!(
                    "Totals over any range: {} each cover all history in one query. Savings: \
                     add insights.token_savings_daily (tiered rows) and insights.token_savings \
                     (the rest) over the same range.",
                    all_history_views()
                ),
                format!(
                    "Rows, percentiles and columns no total keeps: the hot views of {} hold only \
                     rows not yet moved to Lance. For a range reaching back to a dataset's cold_max \
                     or earlier, query {LANCE_QUERY_TOOL} and this tool over the whole range and add \
                     the results: each row is in exactly one, and older rows can still be here.",
                    names_with_split(&[Split::ByTime])
                ),
                format!(
                    "{} are not split by time: query both tools over the whole range and keep one \
                     row per row_key.",
                    names_with_split(&[Split::BySession, Split::ByFlow])
                ),
                "When an answer lists users, show usernames, not ids: LEFT JOIN insights.users on \
                 user_id, as in the example below."
                    .to_string(),
            ],
        ),
        examples_section(PG_QUERY_TOOL),
        format!(
            "Arguments: sql, one SELECT or WITH ... SELECT; validate: true checks it (parse and \
             EXPLAIN) without running it, and returns the estimated rows and cost if your account \
             sees every user's rows. {SCOPE_RULE}\n\
             Limits: one statement; {} s timeout; at most {} rows, a longer result is cut and \
             marked truncated; {} calls at once per workspace.\n{}",
            LIMITS.pg_timeout_ms / 1000,
            LIMITS.max_rows,
            LIMITS.pg_concurrent_calls,
            result_and_retry()
        ),
    ]
    .join("\n\n")
}

fn lance_query_text() -> String {
    [
        format!(
            "Run one read-only SQL query (DataFusion SQL) on the cold tier: rows that have moved \
             out of Postgres into Lance, kept forever. Joins across tables are allowed. Only rows \
             of users you may see come back; no query can widen that.\n\n\
             Call {CATALOG_TOOL} first: it lists every column, and each table's cold_max (its \
             newest row here)."
        ),
        section(
            "Tables (time column, then key columns with [unit])",
            spec::LANCE_DATASETS.iter().map(dataset_line),
        ),
        section(
            "Join keys",
            spec::JOIN_KEYS
                .iter()
                .map(|k| join_key_line(k.name, k.note, k.lance)),
        ),
        section(
            "Writing queries",
            [
                "Every query must filter each table's time column, e.g. started_at >= TIMESTAMP \
                 '2026-06-01 00:00:00'."
                    .to_string(),
                format!(
                    "When results cover every user (an admin's), a query also needs = or IN on \
                     user_id, agent_id or session_id, or a range of at most {} days on each \
                     table's time column (a lower bound; with no upper bound the range runs to \
                     cold_max), or it is refused (\"narrow the query: add user/agent filter or \
                     shorten the range\").",
                    LIMITS.lance_max_days_without_id_filter
                ),
                "Ids are text here (uuid in Postgres).".to_string(),
                format!(
                    "Usernames are not here: when an answer lists users, look their names up by \
                     user_id in insights.users with {PG_QUERY_TOOL}."
                ),
                "Percentiles: approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms)."
                    .to_string(),
                "= and IN filters on a table's indexed columns are fast; other filters scan."
                    .to_string(),
            ],
        ),
        section(
            "Choosing where to read",
            [
                format!(
                    "{}: nothing after cold_max is here, and older rows can still be in the hot \
                     view; query this tool and {PG_QUERY_TOOL} over the whole range and add the \
                     results: each row is in exactly one. Totals over any range are cheaper from {}.",
                    names_with_split(&[Split::ByTime]),
                    all_history_views()
                ),
                format!(
                    "{}: not split by time; query both tools over the whole range and keep one row \
                     per row_key.",
                    names_with_split(&[Split::BySession, Split::ByFlow])
                ),
                format!("{}: only here.", names_with_split(&[Split::ColdOnly])),
            ],
        ),
        examples_section(LANCE_QUERY_TOOL),
        format!(
            "Arguments: sql, one SELECT or WITH ... SELECT, or EXPLAIN of one to see its plan; \
             validate: true checks it (parse and plan) without running it. {SCOPE_RULE}\n\
             Limits: {} s timeout, waiting for a free slot included, with a bounded-memory \
             engine that spills to disk, and a required time filter so scans stay pruned; a \
             call that scans more than {} rows is stopped; at most {} rows returned, a longer \
             result is cut and marked truncated; {} calls at once per server, more wait for a \
             slot.\n{}",
            LIMITS.lance_timeout_ms / 1000,
            LIMITS.lance_max_scanned_rows,
            LIMITS.max_rows,
            LIMITS.lance_concurrent_calls,
            result_and_retry()
        ),
    ]
    .join("\n\n")
}

/// A titled list, one `- ` line per item.
fn section(title: &str, lines: impl IntoIterator<Item = String>) -> String {
    let body: Vec<String> = lines.into_iter().map(|l| format!("- {l}")).collect();
    format!("{title}:\n{}", body.join("\n"))
}

fn column_text(doc: &ColumnDoc, sql_type: &str) -> String {
    let mut text = format!("{} {sql_type}", doc.name);
    if let Some(unit) = doc.unit {
        text.push_str(&format!(" [{}]", unit.as_str()));
    }
    if let Some(note) = doc.note {
        text.push_str(&format!(" ({note})"));
    }
    text
}

fn key_columns<'a>(
    time_column: &str,
    columns: impl Iterator<Item = (&'a ColumnDoc, String)>,
) -> String {
    columns
        .filter(|(doc, _)| doc.key && doc.name != time_column)
        .map(|(doc, ty)| column_text(doc, &ty))
        .collect::<Vec<_>>()
        .join(", ")
}

fn view_line(v: &PgView) -> String {
    let split = v.dataset.and_then(spec::dataset).map(|d| d.split);
    let coverage = match (v.kind, split) {
        (ViewKind::AllHistory, _) => "all history",
        (ViewKind::TieredRollup, _) => "tiered rows only",
        (ViewKind::Lookup, _) => "names, no usage",
        (ViewKind::Hot, Some(Split::ByTime)) => "hot rows, not yet in Lance",
        (ViewKind::Hot, _) => "hot rows; not split by time",
    };
    let time = v.column(v.time_column).map_or(String::new(), |c| {
        format!(" Time: {} {}.", c.doc.name, c.sql_type)
    });
    let keys = key_columns(
        v.time_column,
        v.columns.iter().map(|c| (&c.doc, c.sql_type.to_string())),
    );
    format!(
        "{} ({coverage}; {}). {}{time} Columns: {keys}.",
        v.name, v.grain, v.note
    )
}

fn dataset_line(d: &LanceDataset) -> String {
    let columns = d.columns();
    let time_type = columns
        .iter()
        .find(|(doc, _)| doc.name == d.time_column)
        .map_or(String::new(), |(_, ty)| lance_sql_type(ty));
    let keys = key_columns(
        d.time_column,
        columns.iter().map(|(doc, ty)| (*doc, lance_sql_type(ty))),
    );
    let hot = d
        .hot_view
        .map_or(String::new(), |v| format!(" Hot rows: {v}."));
    format!(
        "{}. {} Time: {} {time_type}. Columns: {keys}. Indexed: {}.{hot}",
        d.name,
        d.note,
        d.time_column,
        d.filterable().join(", ")
    )
}

fn join_key_line(name: &str, note: &str, columns: &[(&str, &str)]) -> String {
    let carried: Vec<String> = columns.iter().map(|(t, c)| format!("{t}.{c}")).collect();
    format!("{name}: {}. {note}", carried.join(", "))
}

/// The dataset names with any of `splits`, as one phrase.
fn names_with_split(splits: &[Split]) -> String {
    spec::LANCE_DATASETS
        .iter()
        .filter(|d| splits.contains(&d.split))
        .map(|d| d.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The views that cover all history in one query, as one phrase.
fn all_history_views() -> String {
    spec::PG_VIEWS
        .iter()
        .filter(|v| v.kind == ViewKind::AllHistory)
        .map(|v| v.name)
        .collect::<Vec<_>>()
        .join(", ")
}

fn examples_section(tool: &str) -> String {
    let examples: Vec<String> = spec::examples_for(tool)
        .enumerate()
        .map(|(i, e): (usize, &Example)| format!("{}. {}:\n{}", i + 1, e.question, e.sql))
        .collect();
    format!("Examples:\n{}", examples.join("\n\n"))
}

/// Whose rows a query sees, for both query tools (`crate::scope`). Worded so it holds whatever the
/// rule for admins becomes.
const SCOPE_RULE: &str = "There is no other argument: results cover only the users your account \
                          may see (usually just you), and a user_id filter naming anyone else is \
                          refused.";

fn result_and_retry() -> String {
    format!(
        "Result: {{rows, columns, meta, plan?}}; rows are objects keyed by column name. On an \
         error the result is marked isError and its error field holds {{code, message, hint?, \
         position?, sqlstate?}}: fix the query and retry, at most {} times; then call \
         {CATALOG_TOOL} or ask the user.",
        LIMITS.max_retries
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions_are_built_once() {
        assert!(std::ptr::eq(pg_query(), pg_query()));
        assert!(std::ptr::eq(lance_query(), lance_query()));
    }

    #[test]
    fn each_query_description_names_every_relation_it_serves() {
        for v in spec::PG_VIEWS {
            assert!(pg_query().contains(v.name), "{}", v.name);
        }
        for d in spec::LANCE_DATASETS {
            assert!(
                lance_query().contains(&format!("- {}.", d.name)),
                "{}",
                d.name
            );
        }
    }

    #[test]
    fn descriptions_carry_their_examples_and_limits() {
        for e in spec::examples_for(PG_QUERY_TOOL) {
            assert!(pg_query().contains(e.sql));
        }
        for e in spec::examples_for(LANCE_QUERY_TOOL) {
            assert!(lance_query().contains(e.sql));
        }
        assert!(pg_query().contains(&format!("at most {} rows", LIMITS.max_rows)));
        assert!(lance_query().contains(&format!("at most {} times", LIMITS.max_retries)));
    }

    #[test]
    fn excluded_columns_are_never_described() {
        for d in spec::LANCE_DATASETS {
            let line = dataset_line(d);
            let columns = line
                .split_once("Columns: ")
                .and_then(|(_, rest)| rest.split_once(". Indexed:"))
                .map(|(columns, _)| columns)
                .unwrap_or_else(|| panic!("{} has no column list: {line}", d.name));
            let named: Vec<&str> = columns
                .split(", ")
                .filter_map(|c| c.split_whitespace().next())
                .collect();
            assert!(!named.is_empty(), "{}", d.name);
            for excluded in d.excluded {
                assert!(!named.contains(excluded), "{}.{excluded}", d.name);
            }
        }
    }
}
