//! `insights_catalog` (TECH-2026-050 A5): what an agent needs before it writes a query. It lists
//! the views and datasets with their columns, types and units, how to read each dataset's two tiers,
//! the join keys, the limits and worked examples.
//!
//! It holds no user data, so it is the same for every caller.

use std::collections::HashMap;

use arrow_schema::DataType;
use chrono::{DateTime, TimeDelta, Utc};
use schemars::JsonSchema;
use serde::Serialize;
use sqlx::PgPool;
use uuid::Uuid;

use crate::limits::{LIMITS, Limits};
use crate::spec::{self, ColumnDoc, Example, JoinKey, LanceDataset, PgView, Split, Unit, ViewKind};

/// What each `tier_batches.table_name` has in Lance, read at once (`EventStore::cold_max`
/// generalised, TECH-2026-050 INS-11).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TierBounds {
    /// The newest tiered row per table: every cold dataset's `cold_max`.
    cold_max: HashMap<String, DateTime<Utc>>,
    /// Batches still being tiered: their rows may be in Lance already but are still in Postgres,
    /// so a Lance read leaves them out.
    writing: HashMap<String, Vec<Uuid>>,
}

impl TierBounds {
    pub fn new(bounds: impl IntoIterator<Item = (String, DateTime<Utc>)>) -> Self {
        Self {
            cold_max: bounds.into_iter().collect(),
            writing: HashMap::new(),
        }
    }

    /// The same bounds with `batches` of `table` still being tiered.
    pub fn with_writing(mut self, table: &str, batches: Vec<Uuid>) -> Self {
        self.writing.insert(table.to_string(), batches);
        self
    }

    /// Only `live` batches count: a `writing` batch may not be in Lance yet.
    pub async fn load(db: &PgPool) -> Result<Self, sqlx::Error> {
        let rows: Vec<(String, Option<DateTime<Utc>>, Vec<Uuid>)> = sqlx::query_as(
            "SELECT table_name, max(max_ts) FILTER (WHERE state = 'live'), \
                    coalesce(array_agg(batch_id) FILTER (WHERE state = 'writing'), '{}') \
             FROM tier_batches GROUP BY table_name",
        )
        .fetch_all(db)
        .await?;
        let mut bounds = Self::default();
        for (table, cold_max, writing) in rows {
            if let Some(at) = cold_max {
                bounds.cold_max.insert(table.clone(), at);
            }
            if !writing.is_empty() {
                bounds.writing.insert(table, writing);
            }
        }
        Ok(bounds)
    }

    pub fn cold_max(&self, table: &str) -> Option<DateTime<Utc>> {
        self.cold_max.get(table).copied()
    }

    /// The batches of `table` still being tiered.
    pub fn writing(&self, table: &str) -> &[Uuid] {
        self.writing.get(table).map_or(&[], Vec::as_slice)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct Catalog {
    /// What `insights_pg_query` reads.
    pub postgres: Vec<ViewEntry>,
    /// What `insights_lance_query` reads, each dataset with how to read its two tiers.
    pub lance: Vec<DatasetEntry>,
    pub join_keys: Vec<JoinKeyEntry>,
    pub limits: Limits,
    pub examples: Vec<Example>,
    /// When the tier boundaries were read.
    pub generated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ColumnEntry {
    pub name: &'static str,
    #[serde(rename = "type")]
    pub data_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<Unit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<&'static str>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ViewEntry {
    pub name: &'static str,
    pub note: &'static str,
    pub kind: ViewKind,
    pub grain: &'static str,
    pub time_column: &'static str,
    /// The Lance dataset holding these rows once tiered.
    pub lance_dataset: Option<&'static str>,
    pub columns: Vec<ColumnEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct DatasetEntry {
    pub name: &'static str,
    pub note: &'static str,
    pub time_column: &'static str,
    pub split: Split,
    /// The newest row in Lance; `null` until the first batch is tiered. Nothing after it is here,
    /// but older rows can still be in `hot_view`, so it is not a boundary between the tiers.
    pub cold_max: Option<DateTime<Utc>>,
    /// The `insights.*` view holding this dataset's hot rows.
    pub hot_view: Option<&'static str>,
    /// How to cover a time range with this dataset and its hot view.
    pub how_to_query: &'static str,
    /// The columns naming one row, to keep one copy when both tiers are read.
    pub row_key: Vec<&'static str>,
    /// Columns whose equality and `IN` filters are pushed into the scan.
    pub filterable: Vec<&'static str>,
    pub columns: Vec<ColumnEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct JoinKeyEntry {
    pub name: &'static str,
    pub note: &'static str,
    /// `dataset.column` for each Lance dataset carrying the key.
    pub lance: Vec<String>,
    /// `view.column` for each Postgres view carrying the key.
    pub postgres: Vec<String>,
}

/// The catalog with the tier boundaries as they are now.
pub async fn load(db: &PgPool) -> Result<Catalog, sqlx::Error> {
    Ok(build(&TierBounds::load(db).await?, Utc::now()))
}

/// The catalog for the given tier boundaries.
pub fn build(bounds: &TierBounds, generated_at: DateTime<Utc>) -> Catalog {
    Catalog {
        postgres: spec::PG_VIEWS.iter().map(view_entry).collect(),
        lance: spec::LANCE_DATASETS
            .iter()
            .map(|d| dataset_entry(d, bounds.cold_max(d.bounds_table)))
            .collect(),
        join_keys: spec::JOIN_KEYS.iter().map(join_key_entry).collect(),
        limits: LIMITS,
        examples: spec::EXAMPLES.to_vec(),
        generated_at,
    }
}

/// A Lance column type as `insights_lance_query`'s SQL names it.
pub(crate) fn lance_sql_type(ty: &DataType) -> String {
    match ty {
        DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => "text".into(),
        DataType::Int32 => "int".into(),
        DataType::Int64 => "bigint".into(),
        DataType::Float64 => "double".into(),
        DataType::Boolean => "boolean".into(),
        DataType::Decimal128(precision, scale) => format!("decimal({precision},{scale})"),
        DataType::Timestamp(_, Some(tz)) => format!("timestamp ({tz})"),
        DataType::Timestamp(_, None) => "timestamp".into(),
        other => other.to_string(),
    }
}

fn how_to_query(split: Split, tiered: bool) -> &'static str {
    match (split, tiered) {
        (Split::ByTime, true) => {
            "For a range reaching back to cold_max or earlier, query this dataset and hot_view over \
             the whole range and add the results: each row is in exactly one of them, and older \
             rows can still be hot. For a range wholly after cold_max, query hot_view only."
        }
        (Split::ByTime, false) => "Nothing has reached Lance yet: query hot_view only.",
        (Split::BySession | Split::ByFlow, _) => {
            "Rows are not split by time: query this dataset and hot_view over the whole range \
             and keep one row per row_key."
        }
        (Split::ColdOnly, _) => "Every row is here; there is no hot view.",
    }
}

fn column_entry(doc: &ColumnDoc, data_type: String) -> ColumnEntry {
    ColumnEntry {
        name: doc.name,
        data_type,
        unit: doc.unit,
        note: doc.note,
    }
}

fn view_entry(v: &PgView) -> ViewEntry {
    ViewEntry {
        name: v.name,
        note: v.note,
        kind: v.kind,
        grain: v.grain,
        time_column: v.time_column,
        lance_dataset: v.dataset,
        columns: v
            .columns
            .iter()
            .map(|c| column_entry(&c.doc, c.sql_type.into()))
            .collect(),
    }
}

fn dataset_entry(d: &LanceDataset, cold_max: Option<DateTime<Utc>>) -> DatasetEntry {
    DatasetEntry {
        name: d.name,
        note: d.note,
        time_column: d.time_column,
        split: d.split,
        cold_max,
        hot_view: d.hot_view,
        how_to_query: how_to_query(d.split, cold_max.is_some()),
        row_key: d.row_key.to_vec(),
        filterable: d.filterable(),
        columns: d
            .columns()
            .into_iter()
            .map(|(doc, ty)| column_entry(doc, lance_sql_type(&ty)))
            .collect(),
    }
}

/// The first instant after `cold_max`, where a Lance read ends (exclusive). It is not where Postgres
/// starts: tiering can leave older rows hot (a `TieringHold`, a batch cut at equal timestamps, a row
/// written late), so the hot tier overlaps the cold one in time.
pub fn cold_end(cold_max: DateTime<Utc>) -> DateTime<Utc> {
    cold_max + TimeDelta::microseconds(1)
}

fn join_key_entry(k: &JoinKey) -> JoinKeyEntry {
    let qualified =
        |pairs: &[(&str, &str)]| pairs.iter().map(|(t, c)| format!("{t}.{c}")).collect();
    JoinKeyEntry {
        name: k.name,
        note: k.note,
        lance: qualified(k.lance),
        postgres: qualified(k.postgres),
    }
}

#[cfg(test)]
mod tests {
    use chrono::TimeZone;

    use super::*;

    fn at(day: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, day, 3, 0, 0).unwrap()
    }

    fn entry<'a>(catalog: &'a Catalog, name: &str) -> &'a DatasetEntry {
        catalog.lance.iter().find(|d| d.name == name).unwrap()
    }

    fn bounds(tables: &[(&str, u32)]) -> TierBounds {
        TierBounds::new(tables.iter().map(|(t, day)| (t.to_string(), at(*day))))
    }

    #[test]
    fn a_by_time_dataset_is_read_from_both_tiers_over_the_whole_range() {
        let catalog = build(&bounds(&[("tool_calls", 14)]), at(15));
        let tool_calls = entry(&catalog, "tool_calls");
        assert_eq!(tool_calls.cold_max, Some(at(14)));
        assert_eq!(tool_calls.hot_view, Some("insights.tool_calls"));
        assert!(tool_calls.how_to_query.contains("over the whole range"));
    }

    #[test]
    fn a_dataset_with_nothing_tiered_is_all_hot() {
        let catalog = build(&TierBounds::default(), at(15));
        let trace_usage = entry(&catalog, "trace_usage");
        assert_eq!(trace_usage.cold_max, None);
        assert!(trace_usage.how_to_query.contains("hot_view only"));
    }

    #[test]
    fn session_and_flow_datasets_keep_one_row_per_key() {
        let catalog = build(&bounds(&[("chat_messages", 2), ("flows", 3)]), at(15));
        for (name, cold_max) in [
            ("chat_messages", at(2)),
            ("flows", at(3)),
            ("flow_participants", at(3)),
        ] {
            let d = entry(&catalog, name);
            assert_eq!(d.cold_max, Some(cold_max), "{name}");
            assert!(
                d.how_to_query.contains("keep one row per row_key"),
                "{name}"
            );
        }
    }

    #[test]
    fn token_usage_is_cold_only() {
        let catalog = build(&bounds(&[("token_usage", 1)]), at(15));
        let token_usage = entry(&catalog, "token_usage");
        assert_eq!(token_usage.split, Split::ColdOnly);
        assert_eq!(token_usage.hot_view, None);
    }

    #[test]
    fn lance_columns_carry_their_query_types_and_units() {
        let catalog = build(&TierBounds::default(), at(15));
        let tool_calls = entry(&catalog, "tool_calls");
        let duration = tool_calls
            .columns
            .iter()
            .find(|c| c.name == "duration_ms")
            .unwrap();
        assert_eq!(duration.data_type, "bigint");
        assert_eq!(duration.unit, Some(Unit::Ms));
        let started = tool_calls
            .columns
            .iter()
            .find(|c| c.name == "started_at")
            .unwrap();
        assert_eq!(started.data_type, "timestamp (UTC)");
    }

    #[test]
    fn excluded_columns_never_reach_the_catalog() {
        let catalog = build(&TierBounds::default(), at(15));
        for d in spec::LANCE_DATASETS {
            let names: Vec<&str> = entry(&catalog, d.name)
                .columns
                .iter()
                .map(|c| c.name)
                .collect();
            for excluded in d.excluded {
                assert!(!names.contains(excluded), "{}.{excluded}", d.name);
            }
        }
    }

    #[test]
    fn join_keys_are_qualified_by_their_table() {
        let catalog = build(&TierBounds::default(), at(15));
        let trace_id = catalog
            .join_keys
            .iter()
            .find(|k| k.name == "trace_id")
            .unwrap();
        assert!(trace_id.lance.contains(&"tool_calls.trace_id".to_string()));
        assert!(
            trace_id
                .postgres
                .contains(&"insights.tool_calls.trace_id".to_string())
        );
    }

    #[test]
    fn the_catalog_serializes_with_its_documented_fields() {
        let catalog = build(&bounds(&[("tool_calls", 14)]), at(15));
        let json = serde_json::to_value(&catalog).unwrap();
        for field in [
            "postgres",
            "lance",
            "join_keys",
            "limits",
            "examples",
            "generated_at",
        ] {
            assert!(json.get(field).is_some(), "missing {field}");
        }
        let tool_calls = json["lance"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["name"] == "tool_calls")
            .unwrap();
        assert_eq!(tool_calls["split"], "by_time");
        assert_eq!(tool_calls["cold_max"], "2026-11-14T03:00:00Z");
        assert!(tool_calls.get("hot_from").is_none());
        assert_eq!(json["limits"]["max_rows"], LIMITS.max_rows);
    }

    #[test]
    fn the_catalog_has_an_output_schema() {
        let schema = serde_json::to_value(schemars::schema_for!(Catalog)).unwrap();
        for field in ["postgres", "lance", "join_keys", "limits", "examples"] {
            assert!(
                schema["properties"].get(field).is_some(),
                "schema lacks {field}"
            );
        }
    }
}
