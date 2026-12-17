//! Each harness's own session modes, under the harness's own names. Each counts as one Nasiko level
//! ([`SessionMode`]), which is what the approval gate, the MCP gateway's tool limits and an
//! administrator's cap (`max_session_mode`) work on.
//!
//! The tables are code, not catalog data (`harness_catalog.mode_map` is no longer read): a row's
//! level decides what an agent may do unasked, and the adapter it describes is pinned in the
//! harness's image (`oss/agents/harnesses/*/Dockerfile`), so the two change together. A turn
//! compares what the adapter advertises with its table and logs any [`ModeDrift`].

use nasiko_types::session_mode::SessionMode;

use super::mapping::{ModeMap, NativeEntry};
use crate::coding::proxy::{CodingAgentKind, OPENCODE_AUTO_EDIT_AGENT};

/// One of a harness's own modes.
#[derive(Debug, PartialEq, Eq)]
pub struct HarnessMode {
    /// Stable id: what a pick of this mode stores (`agent:<id>`).
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// The Nasiko level it counts as.
    pub level: SessionMode,
    /// The adapter mode to switch the agent to; `None` leaves it where it is (its spawn posture
    /// and Nasiko's gate are the mode).
    pub native: Option<&'static str>,
}

/// A harness's modes: one row per Nasiko level at most, so a level names one row.
#[derive(Debug)]
pub struct HarnessModes {
    rows: &'static [HarnessMode],
    /// The row a session that never picked one runs in.
    default: &'static HarnessMode,
    /// Modes the adapter advertises that Nasiko deliberately does not offer: not drift.
    withheld: &'static [&'static str],
}

/// Claude Code behind `@agentclientprotocol/claude-agent-acp` 0.115.1, which advertises `default`
/// "Manual", `acceptEdits` "Accept edits" and `plan` "Plan": the image's managed settings turn its
/// `auto` and `bypassPermissions` off. "Bypass permissions" therefore keeps Claude in `acceptEdits`
/// and Nasiko's gate approves the rest (`oss/migrations/0140_claude_agent_acp.sql`).
static CLAUDE_CODE_ROWS: [HarnessMode; 4] = [
    HarnessMode {
        id: "plan",
        name: "Plan",
        description: "Create a plan before making changes",
        level: SessionMode::Plan,
        native: Some("plan"),
    },
    HarnessMode {
        id: "default",
        name: "Manual",
        description: "Always ask before making changes",
        level: SessionMode::Ask,
        native: Some("default"),
    },
    HarnessMode {
        id: "acceptEdits",
        name: "Accept edits",
        description: "Automatically accept all file edits",
        level: SessionMode::AutoEdit,
        native: Some("acceptEdits"),
    },
    HarnessMode {
        id: "bypassPermissions",
        name: "Bypass permissions",
        description: "Accepts all permissions",
        level: SessionMode::Auto,
        native: Some("acceptEdits"),
    },
];

static CLAUDE_CODE: HarnessModes = HarnessModes {
    rows: &CLAUDE_CODE_ROWS,
    default: &CLAUDE_CODE_ROWS[1],
    withheld: &[],
};

/// OpenCode 1.19.5 advertises its primary agents with the agent's name as both id and name
/// (`packages/opencode/src/acp/service.ts`): its own `build` and `plan`, and the `auto-edit` agent
/// Nasiko's ask posture defines (`proxy::opencode_ask_agents`).
static OPENCODE_ROWS: [HarnessMode; 3] = [
    HarnessMode {
        id: "plan",
        name: "plan",
        description: "Plan mode. Disallows all edit tools.",
        level: SessionMode::Plan,
        native: Some("plan"),
    },
    HarnessMode {
        id: OPENCODE_AUTO_EDIT_AGENT,
        name: OPENCODE_AUTO_EDIT_AGENT,
        description: "Edits the workspace without asking; commands still ask",
        level: SessionMode::AutoEdit,
        native: Some(OPENCODE_AUTO_EDIT_AGENT),
    },
    HarnessMode {
        id: "build",
        name: "build",
        description: "The default agent. Executes tools based on configured permissions.",
        level: SessionMode::Auto,
        native: Some("build"),
    },
];

static OPENCODE: HarnessModes = HarnessModes {
    rows: &OPENCODE_ROWS,
    default: &OPENCODE_ROWS[1],
    withheld: &[],
};

/// Codex 0.172 behind `@agentclientprotocol/codex-acp` 2.13, whose modes the image patches
/// (`oss/agents/harnesses/codex/patch-modes.mjs`): Read-only and Workspace access run Codex without
/// its own sandbox and ask before every patch and every command the image's rules do not allow, so
/// the two differ only in the level Nasiko's gate holds them to; Full access asks for nothing. The
/// adapter switches modes per turn, with no restart. Its Auto review is not offered: there Codex's
/// own model answers the approval requests instead of Nasiko's gate ([`CODEX_WITHHELD`]).
static CODEX_ROWS: [HarnessMode; 3] = [
    HarnessMode {
        id: "read-only",
        name: "Read-only",
        description: "Requires approval to edit files and access the internet.",
        level: SessionMode::Plan,
        native: Some("read-only"),
    },
    HarnessMode {
        id: "workspace-write",
        name: "Workspace access",
        description: "Edit workspace files; ask before writing outside the workspace or \
                      accessing the network.",
        level: SessionMode::AutoEdit,
        native: Some("workspace-write"),
    },
    HarnessMode {
        id: "agent-full-access",
        name: "Full access",
        description: "Unrestricted access to the internet and any file on your computer",
        level: SessionMode::Auto,
        native: Some("agent-full-access"),
    },
];

/// The Codex adapter's modes Nasiko leaves out on purpose: `agent` (Auto review), where Codex's own
/// model approves what it asks about.
const CODEX_WITHHELD: &[&str] = &["agent"];

static CODEX: HarnessModes = HarnessModes {
    rows: &CODEX_ROWS,
    default: &CODEX_ROWS[1],
    withheld: CODEX_WITHHELD,
};

/// Nasiko's own harness has no modes of its own and never asks, so each row is a level alone
/// (`native: None`, no switch): what holds it to the session's level is the gateway, which runs a
/// tool only as that level allows.
static NASIKO_ROWS: [HarnessMode; 4] = [
    HarnessMode {
        id: "plan",
        name: "Plan",
        description: "Read only; no tool that changes anything",
        level: SessionMode::Plan,
        native: None,
    },
    HarnessMode {
        id: "ask",
        name: "Ask",
        description: "Ask before every tool that changes anything",
        level: SessionMode::Ask,
        native: None,
    },
    HarnessMode {
        id: "auto_edit",
        name: "Auto edit",
        description: "Edit without asking; ask before anything else",
        level: SessionMode::AutoEdit,
        native: None,
    },
    HarnessMode {
        id: "auto",
        name: "Auto",
        description: "Run every tool without asking",
        level: SessionMode::Auto,
        native: None,
    },
];

static NASIKO: HarnessModes = HarnessModes {
    rows: &NASIKO_ROWS,
    default: &NASIKO_ROWS[1],
    withheld: &[],
};

impl HarnessModes {
    /// The modes of a harness of `kind`.
    pub fn of(kind: CodingAgentKind) -> &'static Self {
        match kind {
            CodingAgentKind::ClaudeCode => &CLAUDE_CODE,
            CodingAgentKind::OpenCode => &OPENCODE,
            CodingAgentKind::Codex => &CODEX,
            CodingAgentKind::Nasiko => &NASIKO,
        }
    }

    /// The modes of the harness with catalog id `harness_id`; `None` for a harness Nasiko cannot
    /// drive.
    pub fn for_harness(harness_id: &str) -> Option<&'static Self> {
        CodingAgentKind::from_harness_id(harness_id)
            .ok()
            .map(Self::of)
    }

    /// Every mode, strictest first.
    pub fn rows(&self) -> &'static [HarnessMode] {
        self.rows
    }

    /// The mode a session that never picked one runs in.
    pub fn default_row(&self) -> &'static HarnessMode {
        self.default
    }

    pub fn is_default(&self, row: &HarnessMode) -> bool {
        row.id == self.default.id
    }

    /// The mode with this id.
    pub fn row(&self, id: &str) -> Option<&'static HarnessMode> {
        self.rows.iter().find(|row| row.id == id)
    }

    /// The mode that counts as exactly `level`.
    pub fn row_at(&self, level: SessionMode) -> Option<&'static HarnessMode> {
        self.rows.iter().find(|row| row.level == level)
    }

    /// The loosest mode no looser than `level`, or the strictest mode when every one is looser:
    /// where a mode that cannot be had lands, never anywhere looser than the nearest.
    pub fn held_under(&self, level: SessionMode) -> &'static HarnessMode {
        self.rows
            .iter()
            .filter(|row| row.level <= level)
            .max_by_key(|row| row.level)
            .unwrap_or_else(|| self.strictest())
    }

    fn strictest(&self) -> &'static HarnessMode {
        self.rows
            .iter()
            .min_by_key(|row| row.level)
            .unwrap_or(self.default)
    }

    /// Which adapter mode stands for each level, for aligning the agent with a session's level
    /// (`apply::apply_session_mode`).
    pub fn mode_map(&self) -> ModeMap {
        self.rows
            .iter()
            .map(|row| {
                let entry = match row.native {
                    Some(id) => NativeEntry::Mode(id.to_owned()),
                    None => NativeEntry::NoSwitch,
                };
                (row.level, entry)
            })
            .collect()
    }

    /// Where what the adapter advertises (`advertised`) parts from this table. An advertised id is
    /// known when a row switches to it, or names it and switches to nothing, or it is one the table
    /// withholds (Codex's Auto review): Claude Code advertising `bypassPermissions` is drift, since
    /// no row puts it there and the image's managed settings are meant to keep it off.
    pub fn drift(&self, advertised: &[String]) -> ModeDrift {
        let known = |id: &str| {
            self.withheld.contains(&id)
                || self
                    .rows
                    .iter()
                    .any(|row| row.native.unwrap_or(row.id) == id)
        };
        let mut not_advertised: Vec<&'static str> = Vec::new();
        for native in self.rows.iter().filter_map(|row| row.native) {
            if !advertised.iter().any(|id| id == native) && !not_advertised.contains(&native) {
                not_advertised.push(native);
            }
        }
        ModeDrift {
            unknown: advertised.iter().filter(|id| !known(id)).cloned().collect(),
            not_advertised,
        }
    }
}

/// Where an adapter's advertised modes part from the harness's table: an adapter upgrade the table
/// has not followed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModeDrift {
    /// Advertised ids the table does not know: none can be picked, and an agent found in one is
    /// still held to its session's level by the gate.
    pub unknown: Vec<String>,
    /// Adapter modes the table switches to that the adapter does not advertise: a session in their
    /// mode has the agent switched to a stricter one (`mapping::resolve`). Expected at times:
    /// OpenCode's `auto-edit` exists only under the ask posture.
    pub not_advertised: Vec<&'static str>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::modes::mapping::Native;

    const KINDS: [CodingAgentKind; 3] = [
        CodingAgentKind::ClaudeCode,
        CodingAgentKind::OpenCode,
        CodingAgentKind::Codex,
    ];

    fn ids(table: &HarnessModes) -> Vec<&'static str> {
        table.rows().iter().map(|row| row.id).collect()
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn claude_code_offers_its_own_four_modes_and_starts_in_manual() {
        let claude = HarnessModes::of(CodingAgentKind::ClaudeCode);
        assert_eq!(
            ids(claude),
            ["plan", "default", "acceptEdits", "bypassPermissions"]
        );
        let names: Vec<_> = claude.rows().iter().map(|row| row.name).collect();
        assert_eq!(
            names,
            ["Plan", "Manual", "Accept edits", "Bypass permissions"]
        );
        assert_eq!(claude.default_row().id, "default");
        assert_eq!(claude.default_row().level, SessionMode::Ask);
        // Bypass keeps Claude in acceptEdits: the image turns real bypass off.
        let bypass = claude.row("bypassPermissions").unwrap();
        assert_eq!(
            (bypass.level, bypass.native),
            (SessionMode::Auto, Some("acceptEdits"))
        );
    }

    #[test]
    fn opencode_offers_its_agents_and_starts_in_auto_edit() {
        let opencode = HarnessModes::of(CodingAgentKind::OpenCode);
        assert_eq!(ids(opencode), ["plan", "auto-edit", "build"]);
        let levels: Vec<_> = opencode.rows().iter().map(|row| row.level).collect();
        assert_eq!(
            levels,
            [SessionMode::Plan, SessionMode::AutoEdit, SessionMode::Auto]
        );
        assert!(opencode.rows().iter().all(|row| row.native == Some(row.id)));
        assert_eq!(opencode.default_row().id, "auto-edit");
    }

    #[test]
    fn codex_offers_its_own_modes_but_auto_review_and_starts_in_workspace_access() {
        let codex = HarnessModes::of(CodingAgentKind::Codex);
        assert_eq!(
            ids(codex),
            ["read-only", "workspace-write", "agent-full-access"]
        );
        let names: Vec<_> = codex.rows().iter().map(|row| row.name).collect();
        assert_eq!(names, ["Read-only", "Workspace access", "Full access"]);
        assert!(codex.rows().iter().all(|row| row.native == Some(row.id)));
        let default = codex.default_row();
        assert_eq!(
            (default.id, default.name),
            ("workspace-write", "Workspace access")
        );
        assert_eq!(default.level, SessionMode::AutoEdit);
        assert_eq!(codex.row("agent"), None, "Auto review is not offered");
    }

    #[test]
    fn every_table_has_unique_ids_one_row_per_level_strictest_first_and_a_default_of_its_own() {
        for kind in KINDS {
            let table = HarnessModes::of(kind);
            let mut unique = ids(table);
            unique.sort_unstable();
            unique.dedup();
            assert_eq!(unique.len(), table.rows().len(), "{kind:?}: ids");
            assert!(
                table
                    .rows()
                    .windows(2)
                    .all(|pair| pair[0].level < pair[1].level),
                "{kind:?}: one row per level, strictest first"
            );
            assert!(
                table.rows().contains(table.default_row()),
                "{kind:?}: default"
            );
            assert!(
                table
                    .rows()
                    .iter()
                    .all(|row| !row.name.is_empty() && !row.description.is_empty()),
                "{kind:?}: names"
            );
            assert_eq!(
                table.row_at(SessionMode::Plan).map(|r| r.level),
                Some(SessionMode::Plan)
            );
        }
    }

    #[test]
    fn a_harness_id_finds_its_table_and_an_unknown_one_none() {
        assert_eq!(
            HarnessModes::for_harness("claude-code").map(ids),
            Some(ids(HarnessModes::of(CodingAgentKind::ClaudeCode)))
        );
        assert!(HarnessModes::for_harness("aider").is_none());
    }

    #[test]
    fn a_level_with_no_row_is_held_to_the_nearest_stricter_row() {
        let opencode = HarnessModes::of(CodingAgentKind::OpenCode);
        assert_eq!(opencode.row_at(SessionMode::Ask), None);
        assert_eq!(opencode.held_under(SessionMode::Ask).id, "plan");
        assert_eq!(opencode.held_under(SessionMode::AutoEdit).id, "auto-edit");
        assert_eq!(opencode.held_under(SessionMode::Auto).id, "build");
        let claude = HarnessModes::of(CodingAgentKind::ClaudeCode);
        assert_eq!(claude.held_under(SessionMode::Ask).id, "default");
    }

    #[test]
    fn each_tables_map_switches_a_level_to_its_rows_adapter_mode() {
        let advertised = strings(&["default", "acceptEdits", "plan"]);
        let claude = HarnessModes::of(CodingAgentKind::ClaudeCode).mode_map();
        let at = |level| crate::coding::modes::mapping::resolve(level, &claude, &advertised);
        assert_eq!(
            at(SessionMode::Ask).native,
            Native::Switch("default".into())
        );
        assert_eq!(
            at(SessionMode::Auto).native,
            Native::Switch("acceptEdits".into())
        );
        assert_eq!(at(SessionMode::Auto).warning, None);

        let advertised = strings(&["read-only", "workspace-write", "agent", "agent-full-access"]);
        let codex = HarnessModes::of(CodingAgentKind::Codex).mode_map();
        let at = |level| crate::coding::modes::mapping::resolve(level, &codex, &advertised).native;
        assert_eq!(at(SessionMode::Plan), Native::Switch("read-only".into()));
        // No Codex mode stands for ask: it is held to the stricter Read-only.
        assert_eq!(at(SessionMode::Ask), Native::Switch("read-only".into()));
        assert_eq!(
            at(SessionMode::AutoEdit),
            Native::Switch("workspace-write".into())
        );
        assert_eq!(
            at(SessionMode::Auto),
            Native::Switch("agent-full-access".into())
        );
    }

    #[test]
    fn what_the_pinned_adapters_advertise_is_no_drift() {
        let cases = [
            (
                CodingAgentKind::ClaudeCode,
                &["default", "acceptEdits", "plan"][..],
            ),
            (
                CodingAgentKind::OpenCode,
                &["build", "plan", "auto-edit"][..],
            ),
            (
                CodingAgentKind::Codex,
                &["read-only", "workspace-write", "agent", "agent-full-access"][..],
            ),
        ];
        for (kind, advertised) in cases {
            let drift = HarnessModes::of(kind).drift(&strings(advertised));
            assert_eq!(drift, ModeDrift::default(), "{kind:?}");
        }
    }

    #[test]
    fn drift_names_unknown_advertised_modes_and_unadvertised_targets() {
        let claude = HarnessModes::of(CodingAgentKind::ClaudeCode);
        let drift = claude.drift(&strings(&[
            "default",
            "plan",
            "dontAsk",
            "bypassPermissions",
        ]));
        // No row switches Claude into bypassPermissions: advertised, the image's managed settings
        // are not in force.
        assert_eq!(drift.unknown, ["dontAsk", "bypassPermissions"]);
        assert_eq!(drift.not_advertised, ["acceptEdits"], "named once");
        // A row id that is no adapter mode of its own is not drift when the adapter lacks it.
        assert!(
            claude
                .drift(&strings(&["default", "acceptEdits", "plan"]))
                .not_advertised
                .is_empty()
        );
        // Codex's withheld Auto review is no drift; a mode it no longer has, or a new one, is.
        let codex = HarnessModes::of(CodingAgentKind::Codex);
        let drift = codex.drift(&strings(&[
            "read-only",
            "agent",
            "agent-full-access",
            "yolo",
        ]));
        assert_eq!(drift.unknown, ["yolo"]);
        assert_eq!(drift.not_advertised, ["workspace-write"]);
    }
}
