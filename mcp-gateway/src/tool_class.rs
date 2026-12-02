//! MCP tool classes, stored and applied (TECH-2026-019 §6).
//!
//! Each tool's class (read, write or destructive) comes from the pure
//! [`nasiko_types::mcp_class::classify`]: the server's `ToolAnnotations` (kept on the catalog row at
//! every sync, which is the per-tool cache the TRD asks for), whether an administrator trusts that
//! server's hints (`mcp_connectors.hints_trusted`, default no), and an administrator's per-tool
//! override (`mcp_connector_tools.class_override`). A tool with no catalog row has no hints, so it is
//! destructive like any tool on an untrusted server.
//!
//! [`ModeLimits`] is how a harness session's mode reaches the gateway: the session's mode and the
//! classes of the tools it can reach, loaded once per request. [`crate::permissions::EffectiveAccess`]
//! applies it on every tool decision, listing and calling alike, through
//! [`nasiko_types::session_mode::decide`]: in `plan` a write or destructive tool is refused, below
//! `auto` a destructive one asks, and the stricter of the mode and the agent's own stance wins.

use std::collections::HashMap;

use nasiko_types::mcp_class::{McpClass, ToolClass, ToolHints, classify};
use nasiko_types::session_mode::{Action, PathScope, SessionMode, Verdict, decide};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::error::Result;

/// What a tool's class is decided from, as its catalog row holds it: the hints its server sent, and
/// an administrator's override. The one reading of those two columns, for [`class_from_row`] and
/// for whoever shows a tool the way it was classed.
pub fn tool_inputs(
    annotations: Option<&Value>,
    class_override: Option<&str>,
) -> (ToolHints, Option<McpClass>) {
    let hints = annotations.map_or_else(ToolHints::default, ToolHints::from_annotations);
    // The column's CHECK keeps an override readable; an unreadable one is no override.
    let class_override = class_override.and_then(|c| c.parse::<McpClass>().ok());
    (hints, class_override)
}

/// A tool's class from what its catalog row holds.
pub fn class_from_row(
    hints_trusted: bool,
    annotations: Option<&Value>,
    class_override: Option<&str>,
) -> ToolClass {
    let (hints, class_override) = tool_inputs(annotations, class_override);
    classify(&hints, hints_trusted, class_override)
}

/// A harness session's mode, and the classes of the tools its agent can reach.
#[derive(Debug, Clone)]
pub struct ModeLimits {
    pub mode: SessionMode,
    classes: HashMap<(Uuid, String), ToolClass>,
}

impl ModeLimits {
    pub fn new(mode: SessionMode, classes: HashMap<(Uuid, String), ToolClass>) -> Self {
        Self { mode, classes }
    }

    /// The tool's class; one not in the catalog is destructive.
    pub fn class_of(&self, connector_id: Uuid, tool: &str) -> ToolClass {
        self.classes
            .get(&(connector_id, tool.to_owned()))
            .copied()
            .unwrap_or_else(|| classify(&ToolHints::default(), false, None))
    }

    /// What the mode says about calling the tool.
    pub fn verdict(&self, connector_id: Uuid, tool: &str) -> Verdict {
        let class = self.class_of(connector_id, tool).class;
        decide(self.mode, Action::from(class), PathScope::NoPaths)
    }

    /// What a cached tool list built under these limits depends on: the mode and every known
    /// tool's verdict, in a fixed order. A change of mode, of a class override or of a server's
    /// trust changes it, so a list filtered for one is never served for another.
    pub fn cache_signal(&self) -> String {
        let mut verdicts: Vec<String> = self
            .classes
            .keys()
            .map(|(connector, tool)| {
                format!("{connector}/{tool}={:?}", self.verdict(*connector, tool))
            })
            .collect();
        verdicts.sort_unstable();
        format!("mode={};{}", self.mode, verdicts.join(","))
    }
}

/// What one tool's class is decided from.
#[derive(sqlx::FromRow)]
struct ClassRow {
    connector_id: Uuid,
    tool_name: String,
    annotations: Option<Value>,
    class_override: Option<String>,
    hints_trusted: bool,
}

/// [`ModeLimits`] for `mode` over the tools of `connector_ids`, in one query. What a tool list is
/// filtered on; a single call needs only [`load_call_limits`].
pub async fn load_limits(
    db: &PgPool,
    mode: SessionMode,
    connector_ids: &[Uuid],
) -> Result<ModeLimits> {
    let rows: Vec<ClassRow> = sqlx::query_as(
        "SELECT t.connector_id, t.tool_name, t.annotations, t.class_override, c.hints_trusted \
         FROM mcp_connector_tools t JOIN mcp_connectors c ON c.id = t.connector_id \
         WHERE t.connector_id = ANY($1)",
    )
    .bind(connector_ids)
    .fetch_all(db)
    .await?;
    Ok(limits_from_rows(mode, rows))
}

/// [`ModeLimits`] for `mode` over only the tools named `tool_names` on `connector_ids`: what one
/// `tools/call` is decided on, without reading every tool of every connector. A tool left out
/// reads as destructive ([`ModeLimits::class_of`]), so naming too few can only make a call
/// stricter, never looser.
pub async fn load_call_limits(
    db: &PgPool,
    mode: SessionMode,
    connector_ids: &[Uuid],
    tool_names: &[String],
) -> Result<ModeLimits> {
    if tool_names.is_empty() {
        return Ok(ModeLimits::new(mode, HashMap::new()));
    }
    let rows: Vec<ClassRow> = sqlx::query_as(
        "SELECT t.connector_id, t.tool_name, t.annotations, t.class_override, c.hints_trusted \
         FROM mcp_connector_tools t JOIN mcp_connectors c ON c.id = t.connector_id \
         WHERE t.connector_id = ANY($1) AND t.tool_name = ANY($2)",
    )
    .bind(connector_ids)
    .bind(tool_names)
    .fetch_all(db)
    .await?;
    Ok(limits_from_rows(mode, rows))
}

fn limits_from_rows(mode: SessionMode, rows: Vec<ClassRow>) -> ModeLimits {
    let classes = rows
        .into_iter()
        .map(|row| {
            let class = class_from_row(
                row.hints_trusted,
                row.annotations.as_ref(),
                row.class_override.as_deref(),
            );
            ((row.connector_id, row.tool_name), class)
        })
        .collect();
    ModeLimits::new(mode, classes)
}

/// Keep each tool's `annotations` as the server sent them on `tools/list`; a tool that sent none
/// has none kept. Rows that do not exist yet are left alone (the catalog sync writes them first).
pub async fn store_annotations(
    db: &PgPool,
    connector_id: Uuid,
    annotations: &[(String, Option<Value>)],
) -> Result<()> {
    let mut tx = db.begin().await?;
    for (tool, value) in annotations {
        sqlx::query(
            "UPDATE mcp_connector_tools SET annotations = $3 \
             WHERE connector_id = $1 AND tool_name = $2",
        )
        .bind(connector_id)
        .bind(tool)
        .bind(value)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether the connector's tool hints are believed. `false` when there is no such connector.
pub async fn set_hints_trusted(db: &PgPool, connector_id: Uuid, trusted: bool) -> Result<bool> {
    let done = sqlx::query("UPDATE mcp_connectors SET hints_trusted = $2 WHERE id = $1")
        .bind(connector_id)
        .bind(trusted)
        .execute(db)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// An administrator's class for one tool (`None` clears it). `false` when the tool is not in the
/// connector's catalog.
pub async fn set_class_override(
    db: &PgPool,
    connector_id: Uuid,
    tool: &str,
    class: Option<McpClass>,
) -> Result<bool> {
    let done = sqlx::query(
        "UPDATE mcp_connector_tools SET class_override = $3 \
         WHERE connector_id = $1 AND tool_name = $2",
    )
    .bind(connector_id)
    .bind(tool)
    .bind(class.map(McpClass::as_str))
    .execute(db)
    .await?;
    Ok(done.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn limits(mode: SessionMode) -> (ModeLimits, Uuid) {
        let cid = Uuid::new_v4();
        let read_only = json!({"readOnlyHint": true, "openWorldHint": false});
        let write = json!({"readOnlyHint": false, "destructiveHint": false});
        let classes = HashMap::from([
            (
                (cid, "search".into()),
                class_from_row(true, Some(&read_only), None),
            ),
            (
                (cid, "create".into()),
                class_from_row(true, Some(&write), None),
            ),
            ((cid, "drop".into()), class_from_row(true, None, None)),
        ]);
        (ModeLimits::new(mode, classes), cid)
    }

    #[test]
    fn a_row_is_classed_by_the_trd_table() {
        let read_only = json!({"readOnlyHint": true});
        assert_eq!(
            class_from_row(true, Some(&read_only), None).class,
            McpClass::Read
        );
        assert_eq!(
            class_from_row(false, Some(&read_only), None).class,
            McpClass::Destructive,
            "an untrusted server's hints are ignored"
        );
        assert_eq!(
            class_from_row(false, Some(&read_only), Some("read")).class,
            McpClass::Read,
            "an administrator's override wins"
        );
        assert_eq!(
            class_from_row(true, None, None).class,
            McpClass::Destructive
        );
    }

    #[test]
    fn plan_allows_reads_and_refuses_writes_and_destructive_tools() {
        let (l, cid) = limits(SessionMode::Plan);
        assert_eq!(l.verdict(cid, "search"), Verdict::Allow);
        assert_eq!(l.verdict(cid, "create"), Verdict::Deny);
        assert_eq!(l.verdict(cid, "drop"), Verdict::Deny);
    }

    #[test]
    fn auto_edit_allows_trusted_writes_and_asks_for_destructive_ones() {
        let (l, cid) = limits(SessionMode::AutoEdit);
        assert_eq!(l.verdict(cid, "create"), Verdict::Allow);
        assert_eq!(l.verdict(cid, "drop"), Verdict::Ask);
        let (l, cid) = limits(SessionMode::Auto);
        assert_eq!(l.verdict(cid, "drop"), Verdict::Allow);
    }

    #[test]
    fn the_cache_signal_changes_with_the_mode_and_with_a_tool_s_class() {
        let (plan, connector) = limits(SessionMode::Plan);
        let (auto, _) = limits(SessionMode::Auto);
        assert_ne!(plan.cache_signal(), auto.cache_signal());
        assert_eq!(plan.cache_signal(), plan.clone().cache_signal());
        let mut reclassed = plan.classes.clone();
        let read = classify(&ToolHints::default(), true, Some(McpClass::Read));
        reclassed.insert((connector, "drop".to_owned()), read);
        assert_ne!(
            plan.cache_signal(),
            ModeLimits::new(SessionMode::Plan, reclassed).cache_signal()
        );
    }

    #[test]
    fn a_tool_missing_from_the_catalog_is_destructive() {
        let (l, cid) = limits(SessionMode::Ask);
        assert_eq!(l.class_of(cid, "unknown").class, McpClass::Destructive);
        assert!(l.class_of(cid, "unknown").external);
        assert_eq!(l.verdict(cid, "unknown"), Verdict::Ask);
    }

    #[test]
    fn a_rows_inputs_are_what_its_class_is_decided_from() {
        let annotations = json!({"readOnlyHint": true, "openWorldHint": "yes"});
        let (hints, class_override) = tool_inputs(Some(&annotations), Some("write"));
        assert_eq!(hints.read_only, Some(true));
        assert_eq!(
            hints.open_world, None,
            "a hint that is not a boolean did not say"
        );
        assert_eq!(class_override, Some(McpClass::Write));
        // The class of a row is the class of its inputs.
        assert_eq!(
            class_from_row(true, Some(&annotations), Some("write")),
            classify(&hints, true, class_override)
        );
        let (hints, class_override) = tool_inputs(None, Some("no-such-class"));
        assert_eq!(hints, ToolHints::default());
        assert_eq!(
            class_override, None,
            "an unreadable override is no override"
        );
    }
}
