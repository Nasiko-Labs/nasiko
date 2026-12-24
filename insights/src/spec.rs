//! What the insights tools may query: the Postgres views, the Lance datasets, how they join and
//! how a time range splits between them. Data only, no I/O.
//!
//! Content is never exposed (TECH-2026-050 INS-8): message text, tool arguments and output,
//! prompts, flow titles and free-text errors. Every column of a Lance dataset is listed as
//! exposed or excluded, and a test fails on any column that is neither, so a column the event
//! store adds stays hidden until someone decides what it is.

use arrow_schema::{DataType, SchemaRef};
use nasiko_event_store::{
    chat_messages, context_reports, flow_participants, flows, token_savings, token_usage,
    tool_calls, trace_usage, user_setting_changes,
};
use schemars::JsonSchema;
use serde::Serialize;

use crate::{LANCE_QUERY_TOOL, PG_QUERY_TOOL};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unit {
    Usd,
    Tokens,
    Ms,
    Bytes,
    Count,
}

impl Unit {
    /// The unit as it is serialized.
    pub const fn as_str(self) -> &'static str {
        match self {
            Unit::Usd => "usd",
            Unit::Tokens => "tokens",
            Unit::Ms => "ms",
            Unit::Bytes => "bytes",
            Unit::Count => "count",
        }
    }
}

/// How a dataset's rows move from Postgres to Lance, which decides how a range is queried.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Split {
    /// Rows move by age, but an old row can stay hot after newer ones have moved: read both tiers
    /// over the whole range and add the results, since each row is in exactly one.
    ByTime,
    /// A session moves whole once idle and can take new messages after, so old rows can still be
    /// hot: read both tiers over the whole range and keep one row per `row_key`.
    BySession,
    /// A flow moves once finished and past the hot window, and a long-running one stays hot: read
    /// both tiers over the whole range and keep one row per `row_key`.
    ByFlow,
    /// There is no Postgres table: every row is in Lance.
    ColdOnly,
}

/// What a Postgres view holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ViewKind {
    /// Raw rows still in Postgres: every recent row, and any older one not moved to Lance yet.
    Hot,
    /// Daily totals of rows already moved to Lance; the rows still in Postgres are not in them.
    TieredRollup,
    /// Every day there is, hot rows and tiered totals together.
    AllHistory,
    /// Names for the ids in the other views; it holds no usage.
    Lookup,
}

/// One documented column: what an agent cannot tell from its name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnDoc {
    pub name: &'static str,
    pub unit: Option<Unit>,
    pub note: Option<&'static str>,
    /// Named in the query tools' descriptions; every column is in the catalog.
    pub key: bool,
}

impl ColumnDoc {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            unit: None,
            note: None,
            key: false,
        }
    }

    pub const fn unit(self, unit: Unit) -> Self {
        Self {
            unit: Some(unit),
            ..self
        }
    }

    pub const fn note(self, note: &'static str) -> Self {
        Self {
            note: Some(note),
            ..self
        }
    }

    pub const fn key(self) -> Self {
        Self { key: true, ..self }
    }

    /// This column in a Postgres view, of SQL type `sql_type`.
    pub const fn pg(self, sql_type: &'static str) -> PgColumn {
        PgColumn {
            doc: self,
            sql_type,
        }
    }
}

const fn c(name: &'static str) -> ColumnDoc {
    ColumnDoc::new(name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PgColumn {
    pub doc: ColumnDoc,
    pub sql_type: &'static str,
}

/// A Lance dataset, as `insights_lance_query` registers it: a table of the same name holding
/// the exposed columns of the caller's rows that have reached the cold tier.
#[derive(Debug, Clone, Copy)]
pub struct LanceDataset {
    pub name: &'static str,
    pub note: &'static str,
    /// The `tier_batches.table_name` whose newest live batch is this dataset's `cold_max`.
    pub bounds_table: &'static str,
    pub time_column: &'static str,
    pub split: Split,
    /// The `insights.*` view holding the same rows while they are hot.
    pub hot_view: Option<&'static str>,
    /// The columns naming one row, to keep one copy when both tiers are read.
    pub row_key: &'static [&'static str],
    pub exposed: &'static [ColumnDoc],
    pub excluded: &'static [&'static str],
    /// The dataset's BTREE scalar indexes.
    pub indexes: &'static [&'static str],
    pub schema: fn() -> SchemaRef,
}

impl LanceDataset {
    pub fn doc(&self, column: &str) -> Option<&'static ColumnDoc> {
        self.exposed.iter().find(|d| d.name == column)
    }

    /// The exposed columns with their Arrow types, in the dataset's own column order.
    pub fn columns(&self) -> Vec<(&'static ColumnDoc, DataType)> {
        (self.schema)()
            .fields()
            .iter()
            .filter_map(|f| Some((self.doc(f.name())?, f.data_type().clone())))
            .collect()
    }

    /// Exposed columns with a BTREE index: equality and `IN` filters on them are pushed into the
    /// scan instead of reading every row.
    pub fn filterable(&self) -> Vec<&'static str> {
        self.indexes
            .iter()
            .copied()
            .filter(|i| self.doc(i).is_some())
            .collect()
    }
}

/// A view in the `insights` schema. The views' migration creates exactly these, each limited
/// to the rows of the users the caller may see (TECH-2026-050 §7: a member's own, every row for
/// a superuser; rows with no user for admins only); rollup views map the nil UUID and `''` keys
/// back to NULL, as `trace_spend` does.
#[derive(Debug, Clone, Copy)]
pub struct PgView {
    pub name: &'static str,
    pub note: &'static str,
    pub kind: ViewKind,
    pub grain: &'static str,
    /// Empty for a lookup view, which has no time to filter on.
    pub time_column: &'static str,
    /// The Lance dataset holding these rows once tiered; `None` for an all-history or lookup view.
    pub dataset: Option<&'static str>,
    pub columns: &'static [PgColumn],
}

impl PgView {
    pub fn column(&self, name: &str) -> Option<&'static PgColumn> {
        self.columns.iter().find(|c| c.doc.name == name)
    }
}

/// A key that joins datasets or views, and the columns carrying it.
#[derive(Debug, Clone, Copy)]
pub struct JoinKey {
    pub name: &'static str,
    pub note: &'static str,
    /// `(dataset, column)` pairs.
    pub lance: &'static [(&'static str, &'static str)],
    /// `(view, column)` pairs.
    pub postgres: &'static [(&'static str, &'static str)],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Example {
    pub tool: &'static str,
    pub question: &'static str,
    pub sql: &'static str,
}

pub fn dataset(name: &str) -> Option<&'static LanceDataset> {
    LANCE_DATASETS.iter().find(|d| d.name == name)
}

pub fn view(name: &str) -> Option<&'static PgView> {
    PG_VIEWS.iter().find(|v| v.name == name)
}

pub fn examples_for(tool: &str) -> impl Iterator<Item = &'static Example> {
    EXAMPLES.iter().filter(move |e| e.tool == tool)
}

// ─── Lance datasets ─────────────────────────────────────────────────────────

pub const LANCE_DATASETS: &[LanceDataset] = &[
    LanceDataset {
        name: trace_usage::TABLE,
        note: "Spend and latency per trace: one row per (trace, agent).",
        bounds_table: trace_usage::TABLE,
        time_column: trace_usage::TIME_COLUMN,
        split: Split::ByTime,
        hot_view: Some("insights.trace_usage"),
        row_key: &["trace_id", "agent_name"],
        exposed: &[
            c("trace_id").key(),
            c("agent_name").key(),
            c("session_id").key().note(PLATFORM_SESSION_NOTE),
            c("agent_id").key().note(PLATFORM_AGENT_NOTE),
            c("user_id").key().note(UNATTRIBUTED_NOTE),
            c("model").key(),
            c("provider"),
            c("input_tokens").unit(Unit::Tokens).key(),
            c("output_tokens").unit(Unit::Tokens).key(),
            c("cache_read_tokens").unit(Unit::Tokens),
            c("cache_creation_tokens").unit(Unit::Tokens),
            c("cost_usd").unit(Unit::Usd).key(),
            c("prompt_cost_usd").unit(Unit::Usd),
            c("completion_cost_usd").unit(Unit::Usd),
            c("latency_ms").unit(Unit::Ms).key(),
            c("tool_call_count").unit(Unit::Count),
            c("error_count").unit(Unit::Count),
            c("cost_estimated").note("true when the cost is an estimate"),
            c("started_at").key(),
            c("materialized_at"),
            c("source").key().note(SOURCE_NOTE),
        ],
        excluded: &["row_key", "batch_id", "metadata"],
        indexes: &trace_usage::INDEXES,
        schema: trace_usage::schema,
    },
    LanceDataset {
        name: tool_calls::TABLE,
        note: "One row per MCP tool call. Arguments, output and error text are never exposed.",
        bounds_table: tool_calls::TABLE,
        time_column: tool_calls::TIME_COLUMN,
        split: Split::ByTime,
        hot_view: Some("insights.tool_calls"),
        row_key: &["trace_id", "call_id"],
        exposed: &[
            c("trace_id").key(),
            c("call_id"),
            c("user_id").key().note(UNATTRIBUTED_NOTE),
            c("agent_id").key(),
            c("agent_name").key(),
            c("session_id").key(),
            c("tool_name").key(),
            c("tool_kind"),
            c("status").key().note(TOOL_STATUS_NOTE),
            c("duration_ms").unit(Unit::Ms).key(),
            c("started_at").key(),
            c("created_at"),
        ],
        excluded: &[
            "row_key",
            "error",
            "arguments",
            "output",
            "body_external",
            "batch_id",
        ],
        indexes: &tool_calls::INDEXES,
        schema: tool_calls::schema,
    },
    LanceDataset {
        name: token_savings::TABLE,
        note: "One row per saving the platform made on a model call: tokens and cost saved, by layer and program.",
        bounds_table: token_savings::TABLE,
        time_column: token_savings::TIME_COLUMN,
        split: Split::ByTime,
        hot_view: Some("insights.token_savings"),
        row_key: &["id"],
        exposed: &[
            c("id"),
            c("user_id").key(),
            c("agent_id").key(),
            c("flow_id").key().note(FLOW_ID_NOTE),
            c("session_id").key(),
            c("provider"),
            c("model").key(),
            c("layer").key(),
            c("program"),
            c("method"),
            c("context_tier"),
            c("bytes_before").unit(Unit::Bytes),
            c("bytes_after").unit(Unit::Bytes),
            c("saved_input_tokens").unit(Unit::Tokens).key(),
            c("saved_output_tokens").unit(Unit::Tokens).key(),
            c("saved_cost_usd").unit(Unit::Usd).key(),
            c("token_estimated").note("true when the tokens were estimated from bytes"),
            c("created_at").key(),
        ],
        excluded: &["batch_id"],
        indexes: &token_savings::INDEXES,
        schema: token_savings::schema,
    },
    LanceDataset {
        name: context_reports::TABLE,
        note: "One row per request that ran history selection: how much conversation history it chose from and how much it kept. Tokens are estimated from bytes.",
        bounds_table: context_reports::TABLE,
        time_column: context_reports::TIME_COLUMN,
        split: Split::ByTime,
        hot_view: Some("insights.context_reports"),
        row_key: &["id"],
        exposed: &[
            c("id"),
            c("user_id").key(),
            c("agent_id").key(),
            c("session_id").key(),
            c("trace_id").key(),
            c("span_id"),
            c("strategy").key().note(STRATEGY_NOTE),
            c("level").key().note(LEVEL_NOTE),
            c("budget").unit(Unit::Tokens).note(BUDGET_NOTE),
            c("fallback").note(FALLBACK_NOTE),
            c("pool_messages").unit(Unit::Count).key().note(POOL_NOTE),
            c("pool_tokens").unit(Unit::Tokens).key().note(POOL_NOTE),
            c("kept_messages").unit(Unit::Count).key().note(KEPT_NOTE),
            c("kept_tokens").unit(Unit::Tokens).key().note(KEPT_NOTE),
            c("compressed_bytes_saved").unit(Unit::Bytes),
            c("created_at").key(),
        ],
        excluded: &["batch_id"],
        indexes: &context_reports::INDEXES,
        schema: context_reports::schema,
    },
    LanceDataset {
        name: user_setting_changes::TABLE,
        note: "One row per change a user made to their chat-context settings.",
        bounds_table: user_setting_changes::TABLE,
        time_column: user_setting_changes::TIME_COLUMN,
        split: Split::ByTime,
        hot_view: Some("insights.user_setting_changes"),
        row_key: &["id"],
        exposed: &[
            c("id"),
            c("user_id").key(),
            c("field").key().note(SETTING_FIELD_NOTE),
            c("from_value").key(),
            c("to_value").key(),
            c("changed_at").key(),
        ],
        excluded: &["batch_id"],
        indexes: &user_setting_changes::INDEXES,
        schema: user_setting_changes::schema,
    },
    LanceDataset {
        name: flows::TABLE,
        note: "One row per multi-agent flow: one request as it passed through agents.",
        bounds_table: flows::TABLE,
        time_column: flows::TIME_COLUMN,
        split: Split::ByFlow,
        hot_view: Some("insights.flows"),
        row_key: &["flow_id"],
        exposed: &[
            c("id"),
            c("flow_id").key().note(FLOW_ID_NOTE),
            c("user_id").key(),
            c("session_id").key(),
            c("parent_flow_id"),
            c("root_agent_id")
                .key()
                .note("the agent the flow started at"),
            c("root_agent_name").key(),
            c("status").key().note(FLOW_STATUS_NOTE),
            c("max_depth_reached").unit(Unit::Count),
            c("total_invocations").unit(Unit::Count).key(),
            c("total_tokens_used").unit(Unit::Tokens).key(),
            c("total_cost_usd").unit(Unit::Usd).key(),
            c("duration_ms").unit(Unit::Ms).key(),
            c("created_at").key(),
            c("completed_at").note("null while the flow runs"),
        ],
        excluded: &["title", "error_message", "metadata", "batch_id"],
        indexes: &flows::INDEXES,
        schema: flows::schema,
    },
    LanceDataset {
        name: flow_participants::TABLE,
        note: "One row per agent taking part in a flow.",
        // Participants tier in their flow's batch, which records only `flows`.
        bounds_table: flows::TABLE,
        time_column: flow_participants::TIME_COLUMN,
        split: Split::ByFlow,
        hot_view: Some("insights.flow_participants"),
        row_key: &["flow_id", "agent_id"],
        exposed: &[
            c("flow_id").key().note(FLOW_ID_NOTE),
            c("agent_id").key(),
            c("user_id").key(),
            c("created_at").key(),
        ],
        excluded: &["row_key", "batch_id"],
        indexes: &flow_participants::INDEXES,
        schema: flow_participants::schema,
    },
    LanceDataset {
        name: chat_messages::TABLE,
        note: "Chat message metadata: role, time, tokens and cost per message. Message text is never exposed.",
        bounds_table: chat_messages::TABLE,
        time_column: chat_messages::TIME_COLUMN,
        split: Split::BySession,
        hot_view: Some("insights.chat_messages"),
        row_key: &["id"],
        exposed: &[
            c("id"),
            c("session_id").key(),
            c("user_id").key(),
            c("role").key(),
            c("has_file_parts"),
            c("timestamp").key(),
            c("input_tokens").unit(Unit::Tokens).key(),
            c("output_tokens").unit(Unit::Tokens).key(),
            c("model").key(),
            c("duration_ms").unit(Unit::Ms),
            c("cost_usd")
                .unit(Unit::Usd)
                .key()
                .note("decimal text here: CAST(cost_usd AS DOUBLE) before arithmetic"),
            c("usage_estimated"),
            c("trace_id").key().note(CHAT_TRACE_NOTE),
            c("cache_read_tokens").unit(Unit::Tokens),
            c("cache_creation_tokens").unit(Unit::Tokens),
        ],
        excluded: &[
            "content",
            "content_external",
            "file_parts",
            "metadata",
            "external_turn_id",
            "batch_id",
        ],
        indexes: &chat_messages::INDEXES,
        schema: chat_messages::schema,
    },
    LanceDataset {
        name: token_usage::TABLE,
        note: "The retired per-call model log: one row per model call until migration 0079 retired it; no new rows are written. For spend use insights.trace_spend.",
        bounds_table: token_usage::TABLE,
        time_column: token_usage::TIME_COLUMN,
        split: Split::ColdOnly,
        hot_view: None,
        row_key: &["id"],
        exposed: &[
            c("id"),
            c("user_id").key(),
            c("agent_id").key(),
            c("operation_type").key(),
            c("request_id"),
            c("session_id").key(),
            c("provider"),
            c("model").key(),
            c("input_tokens").unit(Unit::Tokens).key(),
            c("output_tokens").unit(Unit::Tokens).key(),
            c("total_tokens").unit(Unit::Tokens),
            c("cache_creation_input_tokens").unit(Unit::Tokens),
            c("cache_read_input_tokens").unit(Unit::Tokens),
            c("cached_tokens").unit(Unit::Tokens),
            c("audio_tokens").unit(Unit::Tokens),
            c("reasoning_tokens").unit(Unit::Tokens),
            c("accepted_prediction_tokens").unit(Unit::Tokens),
            c("rejected_prediction_tokens").unit(Unit::Tokens),
            c("latency_ms").unit(Unit::Ms),
            c("ttft_ms").unit(Unit::Ms).note("time to first token"),
            c("cost_usd").unit(Unit::Usd).key(),
            c("streaming"),
            c("finish_reason"),
            c("created_at").key(),
        ],
        excluded: &[
            "completion_tokens_details",
            "prompt_tokens_details",
            "metadata",
            "batch_id",
        ],
        indexes: &token_usage::INDEXES,
        schema: token_usage::schema,
    },
];

const SOURCE_NOTE: &str =
    "'agent' (platform agents), 'coding' (local coding agents) or 'acp' (harness sessions)";
const TOOL_STATUS_NOTE: &str = "platform agents write 'ok', 'error' or 'unknown'; coding agents 'succeeded', 'failed', 'timed_out', 'denied', 'cancelled', 'pending', 'running' or 'unknown'. A failure is status IN ('error', 'failed', 'timed_out')";
const FLOW_STATUS_NOTE: &str = "a finished flow is 'completed' or 'failed'";
const FLOW_ID_NOTE: &str = "the flow's trace id: equal to trace_id";
/// The trace materializer can write a row it cannot attribute to a user (TECH-2026-050 §7).
const UNATTRIBUTED_NOTE: &str =
    "missing when the platform could not tell whose call it was; only admins see those rows";
// Join-key nulls found by the A4 audit (NAS-2061); each note says which join loses rows.
const PLATFORM_AGENT_NOTE: &str = "null for the platform's own calls (titling, history embedding, the orchestrator); group by agent_name to keep them";
const PLATFORM_SESSION_NOTE: &str =
    "null for platform calls outside a conversation (titling, history embedding)";
const CHAT_TRACE_NOTE: &str = "set on agent replies only, never on the user's messages; join a whole conversation on session_id";
const STRATEGY_NOTE: &str = "'pacms', 'topk' or 'lastk'";
const LEVEL_NOTE: &str = "'low', 'medium' or 'high'";
const BUDGET_NOTE: &str = "the token budget applied; pacms only";
const FALLBACK_NOTE: &str = "true when selection fell back to the most recent messages";
const POOL_NOTE: &str = "the history selection chose from";
const KEPT_NOTE: &str = "the history the request carried";
const SETTING_FIELD_NOTE: &str =
    "'strategy' (pacms, topk, lastk), 'level' (low, medium, high) or 'enabled' (true, false)";

// ─── Postgres views ─────────────────────────────────────────────────────────

const UUID: &str = "uuid";
const TEXT: &str = "text";
const INT: &str = "integer";
const BIGINT: &str = "bigint";
const DOUBLE: &str = "double precision";
const NUMERIC: &str = "numeric";
const BOOL: &str = "boolean";
const TSTZ: &str = "timestamptz";
const DATE: &str = "date";

pub const PG_VIEWS: &[PgView] = &[
    PgView {
        name: "insights.trace_spend",
        note: "All spend history in one view: hot trace_usage rows plus the daily totals of tiered ones. Prefer it for spend, token and trace totals over any range.",
        kind: ViewKind::AllHistory,
        grain: "one row per (trace, agent) while hot; one per (day, user, agent, model, provider, source) once tiered",
        time_column: "ts",
        dataset: None,
        columns: &[
            c("ts")
                .key()
                .note("the trace's start while hot, the day's midnight UTC once tiered")
                .pg(TSTZ),
            c("user_id").key().note(UNATTRIBUTED_NOTE).pg(UUID),
            c("agent_id").key().pg(UUID),
            c("agent_name").key().pg(TEXT),
            c("model").key().pg(TEXT),
            c("provider").pg(TEXT),
            c("source").key().note(SOURCE_NOTE).pg(TEXT),
            c("traces").unit(Unit::Count).key().pg(BIGINT),
            c("input_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("output_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("cache_read_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("cache_creation_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("cost_usd").unit(Unit::Usd).key().pg(DOUBLE),
            c("prompt_cost_usd").unit(Unit::Usd).pg(DOUBLE),
            c("completion_cost_usd").unit(Unit::Usd).pg(DOUBLE),
            c("latency_sum")
                .unit(Unit::Ms)
                .key()
                .note("average latency = sum(latency_sum) / sum(latency_count)")
                .pg(BIGINT),
            c("latency_count").unit(Unit::Count).pg(BIGINT),
            c("tool_call_count").unit(Unit::Count).pg(BIGINT),
            c("error_count").unit(Unit::Count).pg(BIGINT),
        ],
    },
    PgView {
        name: "insights.trace_usage",
        note: "Hot spend and latency rows, for detail the totals do not keep (per trace, per session, percentiles).",
        kind: ViewKind::Hot,
        grain: "one row per (trace, agent)",
        time_column: "started_at",
        dataset: Some(trace_usage::TABLE),
        columns: &[
            c("trace_id").key().pg(TEXT),
            c("agent_name").key().pg(TEXT),
            c("session_id").key().note(PLATFORM_SESSION_NOTE).pg(TEXT),
            c("agent_id").key().note(PLATFORM_AGENT_NOTE).pg(UUID),
            c("user_id").key().note(UNATTRIBUTED_NOTE).pg(UUID),
            c("model").key().pg(TEXT),
            c("provider").pg(TEXT),
            c("input_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("output_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("cache_read_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("cache_creation_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("cost_usd").unit(Unit::Usd).key().pg(DOUBLE),
            c("prompt_cost_usd").unit(Unit::Usd).pg(DOUBLE),
            c("completion_cost_usd").unit(Unit::Usd).pg(DOUBLE),
            c("latency_ms").unit(Unit::Ms).key().pg(BIGINT),
            c("tool_call_count").unit(Unit::Count).pg(BIGINT),
            c("error_count").unit(Unit::Count).pg(INT),
            c("cost_estimated")
                .note("true when the cost is an estimate")
                .pg(BOOL),
            c("source").key().note(SOURCE_NOTE).pg(TEXT),
            c("started_at").key().pg(TSTZ),
            c("materialized_at").pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.tool_calls",
        note: "Hot MCP tool calls. Arguments, output and error text are never exposed.",
        kind: ViewKind::Hot,
        grain: "one row per MCP tool call",
        time_column: "started_at",
        dataset: Some(tool_calls::TABLE),
        columns: &[
            c("trace_id").key().pg(TEXT),
            c("call_id").pg(TEXT),
            c("user_id").key().note(UNATTRIBUTED_NOTE).pg(UUID),
            c("agent_id").key().pg(UUID),
            c("agent_name").key().pg(TEXT),
            c("session_id").key().pg(TEXT),
            c("tool_name").key().pg(TEXT),
            c("tool_kind").pg(TEXT),
            c("status").key().note(TOOL_STATUS_NOTE).pg(TEXT),
            c("duration_ms").unit(Unit::Ms).key().pg(BIGINT),
            c("started_at").key().pg(TSTZ),
            c("created_at").pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.token_savings",
        note: "Hot token savings, one row per saving.",
        kind: ViewKind::Hot,
        grain: "one row per saving",
        time_column: "created_at",
        dataset: Some(token_savings::TABLE),
        columns: &[
            c("id").pg(UUID),
            c("user_id").key().pg(UUID),
            c("agent_id").key().pg(UUID),
            c("flow_id").key().note(FLOW_ID_NOTE).pg(TEXT),
            c("session_id").key().pg(TEXT),
            c("provider").pg(TEXT),
            c("model").key().pg(TEXT),
            c("layer").key().pg(TEXT),
            c("program").pg(TEXT),
            c("method").pg(TEXT),
            c("context_tier").pg(TEXT),
            c("bytes_before").unit(Unit::Bytes).pg(BIGINT),
            c("bytes_after").unit(Unit::Bytes).pg(BIGINT),
            c("saved_input_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("saved_output_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("saved_cost_usd").unit(Unit::Usd).key().pg(DOUBLE),
            c("token_estimated")
                .note("true when the tokens were estimated from bytes")
                .pg(BOOL),
            c("created_at").key().pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.token_savings_daily",
        note: "Daily totals of tiered savings only; add insights.token_savings over the same range for the rest.",
        kind: ViewKind::TieredRollup,
        grain: "one row per (day, user, agent, layer, program, provider, model, context_tier)",
        time_column: "day",
        dataset: Some(token_savings::TABLE),
        columns: &[
            c("day").key().pg(DATE),
            c("user_id").key().pg(UUID),
            c("agent_id").key().pg(UUID),
            c("layer").key().pg(TEXT),
            c("program").pg(TEXT),
            c("provider").pg(TEXT),
            c("model").key().pg(TEXT),
            c("context_tier").pg(TEXT),
            c("rows")
                .unit(Unit::Count)
                .key()
                .note("savings rolled into this row")
                .pg(BIGINT),
            c("saved_input_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("saved_output_tokens").unit(Unit::Tokens).key().pg(BIGINT),
            c("calibrated_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("uncalibrated_tokens").unit(Unit::Tokens).pg(BIGINT),
            c("raw_cost_usd").unit(Unit::Usd).pg(DOUBLE),
            c("priced_cost_usd").unit(Unit::Usd).key().pg(DOUBLE),
            c("unpriced_tokens").unit(Unit::Tokens).pg(BIGINT),
        ],
    },
    PgView {
        name: "insights.tool_calls_daily",
        note: "Daily totals of tiered tool calls only; add insights.tool_calls over the same range for the rest.",
        kind: ViewKind::TieredRollup,
        grain: "one row per (day, user, agent, tool_kind, tool_name, status)",
        time_column: "day",
        dataset: Some(tool_calls::TABLE),
        columns: &[
            c("day").key().pg(DATE),
            c("user_id").key().note(UNATTRIBUTED_NOTE).pg(UUID),
            c("agent_id").key().pg(UUID),
            c("agent_name").key().pg(TEXT),
            c("tool_kind").pg(TEXT),
            c("tool_name").key().pg(TEXT),
            c("status").key().note(TOOL_STATUS_NOTE).pg(TEXT),
            c("calls")
                .unit(Unit::Count)
                .key()
                .note("tool calls rolled into this row")
                .pg(BIGINT),
            c("failures").unit(Unit::Count).key().pg(BIGINT),
            c("total_ms")
                .unit(Unit::Ms)
                .note("mean duration = sum(total_ms) / sum(timed_calls)")
                .pg(BIGINT),
            c("timed_calls")
                .unit(Unit::Count)
                .note("calls that recorded a duration")
                .pg(BIGINT),
        ],
    },
    // Built like `context_reports_spend` (migration 0079), plus the strategy, level and fallback
    // both of its sources carry, and without its frozen costs (null on hot rows).
    // `context_reports_daily` is not exposed on its own: with this view it would count twice.
    PgView {
        name: "insights.context_reports_spend",
        note: "Every history-selection report in one view: hot context_reports rows plus the daily totals of tiered ones. Prefer it for selection totals over any range.",
        kind: ViewKind::AllHistory,
        grain: "one row per request while hot; one per (day, user, agent, strategy, level, fallback) once tiered",
        time_column: "created_at",
        dataset: None,
        columns: &[
            c("created_at")
                .key()
                .note("the request's time while hot, the day's midnight UTC once tiered")
                .pg(TSTZ),
            c("user_id").key().pg(UUID),
            c("agent_id").key().pg(UUID),
            c("session_id").note("null once tiered").pg(TEXT),
            c("trace_id").note("null once tiered").pg(TEXT),
            c("span_id").note("null once tiered").pg(TEXT),
            c("strategy").key().note(STRATEGY_NOTE).pg(TEXT),
            c("level").key().note(LEVEL_NOTE).pg(TEXT),
            c("fallback").note(FALLBACK_NOTE).pg(BOOL),
            c("reports")
                .unit(Unit::Count)
                .key()
                .note("requests in this row")
                .pg(BIGINT),
            c("pool_messages")
                .unit(Unit::Count)
                .key()
                .note("messages dropped = sum(pool_messages) - sum(kept_messages); tiered rows keep only that difference")
                .pg(BIGINT),
            c("kept_messages").unit(Unit::Count).key().pg(BIGINT),
            c("pool_tokens").unit(Unit::Tokens).key().note(POOL_NOTE).pg(BIGINT),
            c("kept_tokens").unit(Unit::Tokens).key().note(KEPT_NOTE).pg(BIGINT),
            c("compressed_bytes_saved").unit(Unit::Bytes).pg(BIGINT),
        ],
    },
    PgView {
        name: "insights.context_reports",
        note: "Hot history-selection reports, one per request: how much conversation history it chose from and how much it kept. Tokens are estimated from bytes.",
        kind: ViewKind::Hot,
        grain: "one row per request",
        time_column: "created_at",
        dataset: Some(context_reports::TABLE),
        columns: &[
            c("id").pg(UUID),
            c("user_id").key().pg(UUID),
            c("agent_id").key().pg(UUID),
            c("session_id").key().pg(TEXT),
            c("trace_id").key().pg(TEXT),
            c("span_id").pg(TEXT),
            c("strategy").key().note(STRATEGY_NOTE).pg(TEXT),
            c("level").key().note(LEVEL_NOTE).pg(TEXT),
            c("budget").unit(Unit::Tokens).note(BUDGET_NOTE).pg(INT),
            c("fallback").note(FALLBACK_NOTE).pg(BOOL),
            c("pool_messages")
                .unit(Unit::Count)
                .key()
                .note(POOL_NOTE)
                .pg(INT),
            c("pool_tokens")
                .unit(Unit::Tokens)
                .key()
                .note(POOL_NOTE)
                .pg(BIGINT),
            c("kept_messages")
                .unit(Unit::Count)
                .key()
                .note(KEPT_NOTE)
                .pg(INT),
            c("kept_tokens")
                .unit(Unit::Tokens)
                .key()
                .note(KEPT_NOTE)
                .pg(BIGINT),
            c("compressed_bytes_saved").unit(Unit::Bytes).pg(BIGINT),
            c("created_at").key().pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.user_setting_changes",
        note: "A user's changes to their chat-context settings still in Postgres.",
        kind: ViewKind::Hot,
        grain: "one row per change",
        time_column: "changed_at",
        dataset: Some(user_setting_changes::TABLE),
        columns: &[
            c("id").pg(UUID),
            c("user_id").key().pg(UUID),
            c("field").key().note(SETTING_FIELD_NOTE).pg(TEXT),
            c("from_value").key().pg(TEXT),
            c("to_value").key().pg(TEXT),
            c("changed_at").key().pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.flows",
        note: "Multi-agent flows still in Postgres: running ones and recently finished ones.",
        kind: ViewKind::Hot,
        grain: "one row per flow",
        time_column: "created_at",
        dataset: Some(flows::TABLE),
        columns: &[
            c("id").pg(UUID),
            c("flow_id").key().note(FLOW_ID_NOTE).pg(TEXT),
            c("user_id").key().pg(UUID),
            c("session_id").key().pg(TEXT),
            c("parent_flow_id").pg(TEXT),
            c("root_agent_id")
                .key()
                .note("the agent the flow started at")
                .pg(UUID),
            c("root_agent_name").key().pg(TEXT),
            c("status").key().note(FLOW_STATUS_NOTE).pg(TEXT),
            c("max_depth_reached").unit(Unit::Count).pg(INT),
            c("total_invocations").unit(Unit::Count).key().pg(INT),
            c("total_tokens_used").unit(Unit::Tokens).key().pg(BIGINT),
            c("total_cost_usd").unit(Unit::Usd).key().pg(NUMERIC),
            c("duration_ms").unit(Unit::Ms).key().pg(BIGINT),
            c("created_at").key().pg(TSTZ),
            c("completed_at").note("null while the flow runs").pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.flow_participants",
        note: "Agents taking part in the flows of insights.flows.",
        kind: ViewKind::Hot,
        grain: "one row per (flow, agent)",
        time_column: "created_at",
        dataset: Some(flow_participants::TABLE),
        columns: &[
            c("flow_id").key().note(FLOW_ID_NOTE).pg(TEXT),
            c("agent_id").key().pg(UUID),
            c("user_id").key().note("the flow's user").pg(UUID),
            c("created_at").key().pg(TSTZ),
        ],
    },
    PgView {
        name: "insights.chat_messages",
        note: "Metadata of chat messages still in Postgres: role, time, tokens and cost. Message text is never exposed.",
        kind: ViewKind::Hot,
        grain: "one row per message",
        time_column: "timestamp",
        dataset: Some(chat_messages::TABLE),
        columns: &[
            c("id").pg(UUID),
            c("session_id").key().pg(TEXT),
            c("user_id").key().note("the session's owner").pg(UUID),
            c("role").key().pg(TEXT),
            c("has_file_parts").pg(BOOL),
            c("timestamp").key().pg(TSTZ),
            c("input_tokens").unit(Unit::Tokens).key().pg(INT),
            c("output_tokens").unit(Unit::Tokens).key().pg(INT),
            c("model").key().pg(TEXT),
            c("duration_ms").unit(Unit::Ms).pg(INT),
            c("cost_usd").unit(Unit::Usd).key().pg(NUMERIC),
            c("usage_estimated").pg(BOOL),
            c("trace_id").key().note(CHAT_TRACE_NOTE).pg(TEXT),
            c("cache_read_tokens").unit(Unit::Tokens).pg(INT),
            c("cache_creation_tokens").unit(Unit::Tokens).pg(INT),
        ],
    },
    PgView {
        name: "insights.users",
        note: "The username behind each user_id, to join to any other view. A username missing here is unknown or not one your account may see.",
        kind: ViewKind::Lookup,
        grain: "one row per user",
        time_column: "",
        dataset: None,
        columns: &[
            c("user_id").key().pg(UUID),
            c("username").key().pg(TEXT),
        ],
    },
];

// ─── Join keys ──────────────────────────────────────────────────────────────

pub const JOIN_KEYS: &[JoinKey] = &[
    JoinKey {
        name: "trace_id",
        note: "One request through the platform; every hop of a multi-agent call shares it. A flow's flow_id is the same value.",
        lance: &[
            ("trace_usage", "trace_id"),
            ("tool_calls", "trace_id"),
            ("context_reports", "trace_id"),
            ("chat_messages", "trace_id"),
        ],
        postgres: &[
            ("insights.trace_usage", "trace_id"),
            ("insights.tool_calls", "trace_id"),
            ("insights.context_reports", "trace_id"),
            ("insights.context_reports_spend", "trace_id"),
            ("insights.chat_messages", "trace_id"),
        ],
    },
    JoinKey {
        name: "flow_id",
        note: "One multi-agent flow. It equals trace_id, so it also joins the trace_id columns.",
        lance: &[
            ("flows", "flow_id"),
            ("flow_participants", "flow_id"),
            ("token_savings", "flow_id"),
        ],
        postgres: &[
            ("insights.flows", "flow_id"),
            ("insights.flow_participants", "flow_id"),
            ("insights.token_savings", "flow_id"),
        ],
    },
    JoinKey {
        name: "session_id",
        note: "One conversation (the A2A contextId).",
        lance: &[
            ("trace_usage", "session_id"),
            ("tool_calls", "session_id"),
            ("token_savings", "session_id"),
            ("context_reports", "session_id"),
            ("flows", "session_id"),
            ("chat_messages", "session_id"),
            ("token_usage", "session_id"),
        ],
        postgres: &[
            ("insights.trace_usage", "session_id"),
            ("insights.tool_calls", "session_id"),
            ("insights.token_savings", "session_id"),
            ("insights.context_reports", "session_id"),
            ("insights.context_reports_spend", "session_id"),
            ("insights.flows", "session_id"),
            ("insights.chat_messages", "session_id"),
        ],
    },
    JoinKey {
        name: "agent_id",
        note: "One agent; flows call it root_agent_id. Ids are text in Lance and uuid in Postgres.",
        lance: &[
            ("trace_usage", "agent_id"),
            ("tool_calls", "agent_id"),
            ("token_savings", "agent_id"),
            ("context_reports", "agent_id"),
            ("flow_participants", "agent_id"),
            ("flows", "root_agent_id"),
            ("token_usage", "agent_id"),
        ],
        postgres: &[
            ("insights.trace_spend", "agent_id"),
            ("insights.trace_usage", "agent_id"),
            ("insights.tool_calls", "agent_id"),
            ("insights.token_savings", "agent_id"),
            ("insights.token_savings_daily", "agent_id"),
            ("insights.tool_calls_daily", "agent_id"),
            ("insights.context_reports_spend", "agent_id"),
            ("insights.context_reports", "agent_id"),
            ("insights.flow_participants", "agent_id"),
            ("insights.flows", "root_agent_id"),
        ],
    },
];

// ─── Examples ───────────────────────────────────────────────────────────────

pub const EXAMPLES: &[Example] = &[
    Example {
        tool: PG_QUERY_TOOL,
        question: "Spend per agent over the last 90 days (all history, no split needed)",
        sql: "SELECT agent_name, sum(cost_usd) AS cost_usd, sum(traces) AS traces
FROM insights.trace_spend
WHERE ts >= now() - interval '90 days'
GROUP BY agent_name
ORDER BY cost_usd DESC
LIMIT 10",
    },
    Example {
        tool: PG_QUERY_TOOL,
        question: "Usage per user by username over the last 30 days (LEFT JOIN keeps the calls no user is known for)",
        sql: "SELECT u.username, sum(s.traces) AS traces, sum(s.input_tokens + s.output_tokens) AS tokens,
       sum(s.cost_usd) AS cost_usd
FROM insights.trace_spend s
LEFT JOIN insights.users u ON u.user_id = s.user_id
WHERE s.ts >= now() - interval '30 days'
GROUP BY u.username
ORDER BY cost_usd DESC
LIMIT 100",
    },
    Example {
        tool: PG_QUERY_TOOL,
        question: "Tools that failed most in the last 7 days (hot rows)",
        sql: "SELECT tool_name, count(*) AS calls, count(*) FILTER (WHERE status IN ('error', 'failed', 'timed_out')) AS failures
FROM insights.tool_calls
WHERE started_at >= now() - interval '7 days'
GROUP BY tool_name
ORDER BY failures DESC
LIMIT 20",
    },
    Example {
        tool: LANCE_QUERY_TOOL,
        question: "p95 tool latency of tiered calls, June to mid-November (calls still hot are in insights.tool_calls)",
        sql: "SELECT tool_name, count(*) AS calls,
       approx_percentile_cont(0.95) WITHIN GROUP (ORDER BY duration_ms) AS p95_ms
FROM tool_calls
WHERE started_at >= TIMESTAMP '2026-06-01 00:00:00'
  AND started_at < TIMESTAMP '2026-11-15 00:00:00'
GROUP BY tool_name
ORDER BY calls DESC
LIMIT 20",
    },
    Example {
        tool: LANCE_QUERY_TOOL,
        question: "Agents in failed flows since January (flows split by flow: also read insights.flows and keep one row per flow_id)",
        sql: "SELECT p.agent_id, count(DISTINCT f.flow_id) AS failed_flows
FROM flows f
JOIN flow_participants p ON p.flow_id = f.flow_id
WHERE f.status = 'failed'
  AND f.created_at >= TIMESTAMP '2026-01-01 00:00:00'
  AND p.created_at >= TIMESTAMP '2026-01-01 00:00:00'
GROUP BY p.agent_id
ORDER BY failed_flows DESC
LIMIT 10",
    },
];

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::*;

    fn schema_columns(d: &LanceDataset) -> Vec<String> {
        (d.schema)()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    }

    fn lance_type(dataset: &str, column: &str) -> DataType {
        let d = super::dataset(dataset).unwrap_or_else(|| panic!("no dataset {dataset}"));
        (d.schema)()
            .field_with_name(column)
            .unwrap_or_else(|_| panic!("{dataset} has no column {column}"))
            .data_type()
            .clone()
    }

    #[test]
    fn every_lance_column_is_exposed_or_excluded() {
        for d in LANCE_DATASETS {
            for col in schema_columns(d) {
                assert!(
                    d.doc(&col).is_some() || d.excluded.contains(&col.as_str()),
                    "{}.{col} is neither exposed nor excluded: decide whether it is content",
                    d.name
                );
            }
        }
    }

    #[test]
    fn exposed_and_excluded_columns_exist_and_never_overlap() {
        for d in LANCE_DATASETS {
            let cols = schema_columns(d);
            for doc in d.exposed {
                assert!(
                    cols.iter().any(|c| c == doc.name),
                    "{}.{}",
                    d.name,
                    doc.name
                );
                assert!(!d.excluded.contains(&doc.name), "{}.{}", d.name, doc.name);
            }
            for name in d.excluded {
                assert!(cols.iter().any(|c| c == name), "{}.{name}", d.name);
            }
        }
    }

    #[test]
    fn content_columns_are_never_exposed() {
        let content = [
            ("chat_messages", "content"),
            ("chat_messages", "file_parts"),
            ("tool_calls", "arguments"),
            ("tool_calls", "output"),
            ("tool_calls", "error"),
            ("flows", "title"),
            ("flows", "error_message"),
        ];
        for (dataset, column) in content {
            assert!(super::dataset(dataset).unwrap().doc(column).is_none());
        }
        for view in PG_VIEWS {
            for (_, column) in content {
                assert!(view.column(column).is_none(), "{}.{column}", view.name);
            }
        }
    }

    #[test]
    fn time_and_row_key_columns_are_exposed() {
        for d in LANCE_DATASETS {
            assert!(d.doc(d.time_column).is_some(), "{} time", d.name);
            for key in d.row_key {
                assert!(d.doc(key).is_some(), "{}.{key}", d.name);
            }
        }
        for v in PG_VIEWS {
            let timeless = v.kind == ViewKind::Lookup && v.time_column.is_empty();
            assert!(
                timeless || v.column(v.time_column).is_some(),
                "{} time",
                v.name
            );
        }
    }

    #[test]
    fn time_columns_are_timestamps_in_lance() {
        for d in LANCE_DATASETS {
            let ty = lance_type(d.name, d.time_column);
            assert!(matches!(ty, DataType::Timestamp(..)), "{}: {ty}", d.name);
        }
    }

    #[test]
    fn indexes_name_real_columns() {
        for d in LANCE_DATASETS {
            let cols = schema_columns(d);
            for i in d.indexes {
                assert!(cols.iter().any(|c| c == i), "{}.{i}", d.name);
            }
        }
    }

    #[test]
    fn names_are_unique() {
        let datasets: HashSet<_> = LANCE_DATASETS.iter().map(|d| d.name).collect();
        assert_eq!(datasets.len(), LANCE_DATASETS.len());
        let views: HashSet<_> = PG_VIEWS.iter().map(|v| v.name).collect();
        assert_eq!(views.len(), PG_VIEWS.len());
        for v in PG_VIEWS {
            let cols: HashSet<_> = v.columns.iter().map(|c| c.doc.name).collect();
            assert_eq!(cols.len(), v.columns.len(), "{}", v.name);
        }
    }

    #[test]
    fn hot_views_and_datasets_point_at_each_other() {
        for d in LANCE_DATASETS {
            match d.hot_view {
                Some(name) => {
                    let v = view(name).unwrap_or_else(|| panic!("{}: no view {name}", d.name));
                    assert_eq!(v.kind, ViewKind::Hot, "{name}");
                    assert_eq!(v.dataset, Some(d.name), "{name}");
                }
                None => assert_eq!(d.split, Split::ColdOnly, "{}", d.name),
            }
        }
        for v in PG_VIEWS {
            match v.dataset {
                Some(name) => assert!(dataset(name).is_some(), "{}: {name}", v.name),
                None => assert!(
                    matches!(v.kind, ViewKind::AllHistory | ViewKind::Lookup),
                    "{}",
                    v.name
                ),
            }
        }
    }

    #[test]
    fn every_view_is_under_the_insights_schema() {
        for v in PG_VIEWS {
            assert!(v.name.starts_with("insights."), "{}", v.name);
        }
    }

    #[test]
    fn join_key_columns_exist_with_one_type_per_store() {
        for key in JOIN_KEYS {
            let lance: HashSet<DataType> = key
                .lance
                .iter()
                .map(|(d, col)| lance_type(d, col))
                .collect();
            assert_eq!(lance.len(), 1, "{} has Lance types {lance:?}", key.name);
            let pg: HashSet<&str> = key
                .postgres
                .iter()
                .map(|(v, col)| {
                    let view = view(v).unwrap_or_else(|| panic!("{}: no view {v}", key.name));
                    let column = view
                        .column(col)
                        .unwrap_or_else(|| panic!("{}: {v} has no {col}", key.name));
                    column.sql_type
                })
                .collect();
            assert_eq!(pg.len(), 1, "{} has Postgres types {pg:?}", key.name);
        }
    }

    /// The join keys' column names, and the key each belongs to (`flows.root_agent_id` is an agent).
    const KEY_COLUMNS: &[(&str, &str)] = &[
        ("trace_id", "trace_id"),
        ("flow_id", "flow_id"),
        ("session_id", "session_id"),
        ("agent_id", "agent_id"),
        ("root_agent_id", "agent_id"),
    ];

    fn join_key(name: &str) -> &'static JoinKey {
        JOIN_KEYS
            .iter()
            .find(|k| k.name == name)
            .unwrap_or_else(|| panic!("no join key {name}"))
    }

    /// A4 (NAS-2061): the join-key table is complete. Every key column a Lance dataset or a
    /// Postgres view has is listed under its key, so the catalog and descriptions miss no join, and
    /// every listed Lance column is exposed, so a query can actually use it.
    #[test]
    fn every_key_column_is_listed_and_usable() {
        let mut gaps = Vec::new();
        for d in LANCE_DATASETS {
            for field in (d.schema)().fields() {
                let Some((col, key)) = KEY_COLUMNS.iter().find(|(c, _)| c == field.name()) else {
                    continue;
                };
                if !join_key(key).lance.contains(&(d.name, *col)) {
                    gaps.push(format!("Lance {}.{col} is not listed under {key}", d.name));
                }
            }
        }
        for key in JOIN_KEYS {
            for (d, col) in key.lance {
                let dataset = dataset(d).unwrap_or_else(|| panic!("{}: no dataset {d}", key.name));
                if !dataset.exposed.iter().any(|c| c.name == *col) {
                    gaps.push(format!("{}: Lance {d}.{col} is not exposed", key.name));
                }
            }
        }
        for v in PG_VIEWS {
            for c in v.columns {
                let Some((col, key)) = KEY_COLUMNS.iter().find(|(n, _)| *n == c.doc.name) else {
                    continue;
                };
                if !join_key(key).postgres.contains(&(v.name, *col)) {
                    gaps.push(format!(
                        "Postgres {}.{col} is not listed under {key}",
                        v.name
                    ));
                }
            }
        }
        assert!(gaps.is_empty(), "join-key gaps:\n{}", gaps.join("\n"));
    }

    fn relations(sql: &str) -> Vec<&str> {
        let words: Vec<&str> = sql.split_whitespace().collect();
        words
            .windows(2)
            .filter(|w| w[0].eq_ignore_ascii_case("FROM") || w[0].eq_ignore_ascii_case("JOIN"))
            .map(|w| w[1])
            .collect()
    }

    #[test]
    fn examples_query_real_views_and_datasets() {
        for (tool, count) in [(PG_QUERY_TOOL, 3), (LANCE_QUERY_TOOL, 2)] {
            assert_eq!(examples_for(tool).count(), count, "{tool}");
        }
        for e in EXAMPLES {
            let rels = relations(e.sql);
            assert!(!rels.is_empty(), "{}", e.question);
            for rel in rels {
                let known = match e.tool {
                    PG_QUERY_TOOL => view(rel).is_some(),
                    _ => dataset(rel).is_some(),
                };
                assert!(known, "{}: unknown relation {rel}", e.question);
            }
        }
    }

    #[test]
    fn filterable_columns_are_exposed_indexes() {
        let tool_calls = dataset("tool_calls").unwrap();
        assert_eq!(tool_calls.filterable(), ["user_id", "session_id"]);
    }
}
