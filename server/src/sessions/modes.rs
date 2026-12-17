//! What a harness session's mode comes to: one of its harness's own modes (`harness_modes`), the one
//! a user picked or the harness's default, held under an administrator's ceiling; and what the modes
//! API reports and accepts.
//!
//! Everything here is a pure function over values the caller loaded, so the rules can be tested
//! without a database. Where a stored value cannot be read, the reading is the stricter one: a
//! mode that cannot be trusted must not widen what an agent may do.
//!
//! Each harness mode counts as one Nasiko level, and the level is what is enforced. `auto` can be
//! picked by default (replacing TECH-2026-019 §3's "off until an administrator allows it"), and an
//! agent runs unrestricted only in a session picked into a mode at `auto`, where everything it does
//! runs inside the session's sandbox:
//! - a pick is held to the agent's ceiling: an administrator's cap, or with none what the agent's
//!   own configuration allows ([`legacy_level`]): `auto`, or `ask` while its HITL flag makes a
//!   person approve every tool call. A workspace admin's cap lowers it (or raises it past the HITL flag);
//!   a mode above it runs as the loosest mode at or below it;
//! - a session that never picked a mode (every session opened from the web chat or over A2A, which
//!   carry none) runs in its harness's default mode, held under the ceiling like a pick.
//!
//! A pick names a harness mode by its id (stored as `agent:<id>`), or, for CLI and A2A callers, by
//! one of the four level names, which stands for the harness's mode at that level and is stored as
//! that name.
//!
//! Every harness session is therefore held to a mode, and Nasiko's gate runs for every turn.

use nasiko_types::session_mode::{ModeSelection, SessionMode, ceiling_for};
use serde::{Deserialize, Serialize};

use crate::coding::modes::harness_modes::{HarnessMode, HarnessModes};
use crate::coding::modes::mapping::ModeMap;
use crate::coding::proxy::{CodexPosture, HarnessTarget};

use super::catalog::Harness;

/// The mode the agent's own HITL flag amounts to: with it on every request goes to a person
/// (`ask`); with it off nothing does (`auto`). What the agent's owner allows it, before any cap.
pub fn legacy_level(hitl_enabled: bool) -> SessionMode {
    if hitl_enabled {
        SessionMode::Ask
    } else {
        SessionMode::Auto
    }
}

/// What a session's mode is decided from: its agent's settings, as the agent row stores them, and
/// its harness's own modes.
#[derive(Debug, Clone)]
pub struct ModeContext {
    pub hitl_enabled: bool,
    pub max_session_mode: Option<SessionMode>,
    /// The harness's own modes; `None` for a harness Nasiko cannot drive, which it cannot gate
    /// either, so a session on it can be picked into `auto` only.
    pub modes: Option<&'static HarnessModes>,
}

impl ModeContext {
    /// The context for `target`'s harness.
    pub fn new(target: &HarnessTarget, harness: &Harness) -> Self {
        Self::with_settings(target.hitl_enabled, target.max_session_mode, harness)
    }

    /// The context for a user's harness agent of `harness` that does not exist yet, as opening a
    /// session will create it: approvals off and no administrator cap (`own_agent::ensure`).
    pub fn for_new_agent(harness: &Harness) -> Self {
        Self::with_settings(false, None, harness)
    }

    fn with_settings(
        hitl_enabled: bool,
        max_session_mode: Option<SessionMode>,
        harness: &Harness,
    ) -> Self {
        Self {
            hitl_enabled,
            max_session_mode,
            modes: HarnessModes::for_harness(&harness.id),
        }
    }

    /// The highest mode a session on this agent may be picked into: the administrator's cap, or
    /// with none the level the agent's own configuration allows ([`ceiling_of`]).
    pub fn ceiling(&self) -> SessionMode {
        ceiling_of(self.hitl_enabled, self.max_session_mode)
    }

    /// The adapter mode that stands for each level; empty for a harness with no modes of its own.
    pub fn map(&self) -> ModeMap {
        self.modes.map(HarnessModes::mode_map).unwrap_or_default()
    }
}

/// The highest mode a session on an agent with these settings may be picked into: `max_session_mode`,
/// or with none what `hitl_enabled` allows (`auto`, or `ask` while it is on). The one formula behind
/// [`ModeContext::ceiling`] and the cap the MCP gateway holds a running session to.
pub fn ceiling_of(hitl_enabled: bool, max_session_mode: Option<SessionMode>) -> SessionMode {
    ceiling_for(max_session_mode, legacy_level(hitl_enabled))
}

/// The level a session that never picked one runs in on a harness with no modes of its own (on any
/// other, its harness's default mode).
pub const DEFAULT_MODE: SessionMode = SessionMode::Ask;

/// What a session's mode comes to for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMode {
    /// What the user picked, when they did.
    pub requested: Option<ModeSelection>,
    /// The harness mode the session runs in: the pick's, or the harness's default, held under the
    /// ceiling. `None` on a harness with no modes of its own.
    pub harness_mode: Option<&'static HarnessMode>,
    /// The level Nasiko enforces: the harness mode's (on a harness with none, the pick or
    /// [`DEFAULT_MODE`]), held under the ceiling.
    pub effective: SessionMode,
    /// The highest mode the agent allows.
    pub ceiling: SessionMode,
    /// Things worth telling the user: a pick held down by the ceiling, an unreadable stored mode.
    pub warnings: Vec<String>,
}

/// Resolve the stored pick (`chat_sessions.desired_mode`) against the agent's settings.
pub fn resolve(stored_pick: Option<&str>, context: &ModeContext) -> ResolvedMode {
    let mut warnings = Vec::new();
    let ceiling = context.ceiling();
    let requested = read_pick(stored_pick, &mut warnings);
    let harness_mode = context
        .modes
        .map(|modes| held_mode(modes, requested.as_ref(), ceiling, &mut warnings));
    let base = match harness_mode {
        Some(mode) => mode.level,
        None => level_without_modes(requested.as_ref()),
    };
    let effective = base.min(ceiling);
    if effective < base {
        warnings.push(format!(
            "this agent allows at most {ceiling}, so {base} runs as {effective}"
        ));
    }
    ResolvedMode {
        requested,
        harness_mode,
        effective,
        ceiling,
        warnings,
    }
}

/// The harness mode the session runs in: the one the pick names (or the harness's default), or,
/// when the ceiling does not allow it, the loosest one it does.
fn held_mode(
    modes: &'static HarnessModes,
    requested: Option<&ModeSelection>,
    ceiling: SessionMode,
    warnings: &mut Vec<String>,
) -> &'static HarnessMode {
    let wanted = picked_mode(modes, requested, warnings);
    if wanted.level <= ceiling {
        return wanted;
    }
    let held = modes.held_under(ceiling);
    warnings.push(format!(
        "this agent allows at most {ceiling}, so {} runs as {}",
        wanted.name, held.name
    ));
    held
}

/// The harness mode a stored pick names, or the harness's default without one. A level name stands
/// for the harness's mode at that level, or, when the harness has none there, the nearest stricter
/// mode. An id the harness has no mode with (one it no longer has) runs at the strictest level:
/// nothing says what it allowed.
fn picked_mode(
    modes: &'static HarnessModes,
    requested: Option<&ModeSelection>,
    warnings: &mut Vec<String>,
) -> &'static HarnessMode {
    let (level, named) = match requested {
        None => return modes.default_row(),
        Some(ModeSelection::Agent(id)) => match modes.row(id) {
            Some(mode) => return mode,
            None => (SessionMode::Plan, id.as_str()),
        },
        Some(ModeSelection::Canonical(level)) => match modes.row_at(*level) {
            Some(mode) => return mode,
            None => (*level, level.as_str()),
        },
    };
    let held = modes.held_under(level);
    warnings.push(format!(
        "this harness has no mode {named}; running as {}",
        held.name
    ));
    held
}

/// The level a session runs in on a harness with no modes of its own: a stored mode id names none
/// of them, so it runs at the strictest level.
fn level_without_modes(requested: Option<&ModeSelection>) -> SessionMode {
    match requested {
        Some(ModeSelection::Canonical(level)) => *level,
        Some(ModeSelection::Agent(_)) => SessionMode::Plan,
        None => DEFAULT_MODE,
    }
}

/// The stored pick, or the strictest mode when it cannot be read: an unreadable value must not
/// fall back to a default.
fn read_pick(stored: Option<&str>, warnings: &mut Vec<String>) -> Option<ModeSelection> {
    let stored = stored?;
    match stored.parse() {
        Ok(selection) => Some(selection),
        Err(error) => {
            tracing::error!(stored, %error, "unreadable desired_mode; treating it as plan");
            warnings.push("the stored session mode could not be read; running as plan".to_owned());
            Some(ModeSelection::Canonical(SessionMode::Plan))
        }
    }
}

/// Whether the session's sandbox must start with the agent forced to ask before it acts: HITL does
/// it already, and any mode below `auto` needs it, since Nasiko can only gate what an agent asks
/// about.
pub fn needs_ask_posture(hitl_enabled: bool, mode: &ResolvedMode) -> bool {
    hitl_enabled || mode.effective < SessionMode::Auto
}

/// The posture key recorded for the ask posture of every harness but Codex.
pub const ASK_POSTURE_KEY: &str = "ask";

/// What the session's sandbox must have been started with for this turn, as the text a session
/// records (`chat_sessions.sandbox_posture`): Codex's posture (its web search), which it always runs
/// with; for every other harness [`ASK_POSTURE_KEY`] when it must ask, else `None` (its own
/// defaults, which any sandbox will do).
pub fn posture_key(asks: bool, codex: Option<CodexPosture>) -> Option<String> {
    match codex {
        Some(posture) => Some(posture.key()),
        None => asks.then(|| ASK_POSTURE_KEY.to_owned()),
    }
}

/// The posture a session's sandbox is known to carry: its recorded key, or, for a row written
/// before the key was recorded, the ask posture its flag says it has.
pub fn recorded_posture(sandbox_posture: Option<&str>, ask_posture: bool) -> Option<&str> {
    sandbox_posture.or(ask_posture.then_some(ASK_POSTURE_KEY))
}

/// Whether an existing sandbox must take a new env before this turn: the session needs a
/// posture, the sandbox is not known to carry that one, and there is a sandbox to change.
pub fn posture_is_stale(
    wanted: Option<&str>,
    recorded: Option<&str>,
    sandbox_exists: bool,
) -> bool {
    sandbox_exists && wanted.is_some() && wanted != recorded
}

/// Why a mode cannot be selected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    #[error("unknown session mode")]
    Unknown,
    #[error("the harness has no mode with that id")]
    UnknownAgentMode,
    /// The harness has no mode at that level, or is one Nasiko cannot gate below `auto`.
    #[error("this harness cannot be held to that session mode")]
    UnsupportedHarness,
    #[error("above what this agent allows")]
    AboveCeiling {
        mode: SessionMode,
        ceiling: SessionMode,
    },
}

/// Check a pick against the harness's modes and the agent's settings, and return what to store.
/// Nothing is stored here.
///
/// On a harness with modes of its own, `agent:<id>` or a bare id names one of them and is stored as
/// `agent:<id>`; a level name (`plan`, `ask`, `auto_edit`, `auto`) stands for its mode at that level
/// and is stored as that name. A bare name is read as a level name first, so on a harness with a
/// mode of its own named like a level, the level name picks the mode at that level and `agent:<id>`
/// the mode itself.
pub fn validate_pick(raw: &str, context: &ModeContext) -> Result<ModeSelection, ModeError> {
    let pick = match context.modes {
        Some(modes) => pick_of_harness(raw, modes)?,
        None => pick_of_level(raw)?,
    };
    let ceiling = context.ceiling();
    if pick.level > ceiling {
        return Err(ModeError::AboveCeiling {
            mode: pick.level,
            ceiling,
        });
    }
    // Only `auto` asks nothing of the agent; any other mode needs it forced to ask, which Nasiko
    // knows how to do only for a harness it has modes for.
    if pick.level < SessionMode::Auto && context.modes.is_none() {
        return Err(ModeError::UnsupportedHarness);
    }
    Ok(pick.stored)
}

/// A checked pick: what to store, and the level it counts as.
struct Pick {
    stored: ModeSelection,
    level: SessionMode,
}

fn pick_of_harness(raw: &str, modes: &HarnessModes) -> Result<Pick, ModeError> {
    let mode = match raw.parse::<ModeSelection>() {
        Ok(ModeSelection::Canonical(level)) => {
            let mode = modes.row_at(level).ok_or(ModeError::UnsupportedHarness)?;
            return Ok(Pick {
                stored: ModeSelection::Canonical(level),
                level: mode.level,
            });
        }
        Ok(ModeSelection::Agent(id)) => modes.row(&id).ok_or(ModeError::UnknownAgentMode)?,
        Err(_) => modes.row(raw).ok_or(ModeError::Unknown)?,
    };
    Ok(Pick {
        stored: ModeSelection::Agent(mode.id.to_owned()),
        level: mode.level,
    })
}

/// A pick on a harness with no modes of its own: a level name only.
fn pick_of_level(raw: &str) -> Result<Pick, ModeError> {
    match raw.parse::<ModeSelection>() {
        Ok(ModeSelection::Canonical(level)) => Ok(Pick {
            stored: ModeSelection::Canonical(level),
            level,
        }),
        Ok(ModeSelection::Agent(_)) => Err(ModeError::UnknownAgentMode),
        Err(_) => Err(ModeError::Unknown),
    }
}

/// One mode as stored in `chat_sessions.available_modes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAgentMode {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// The advertised modes as stored in `chat_sessions.available_modes`.
pub fn stored_modes_json(modes: &nasiko_acp_client::SessionModes) -> serde_json::Value {
    let stored: Vec<StoredAgentMode> = modes
        .available
        .iter()
        .map(|mode| StoredAgentMode {
            id: mode.id.clone(),
            name: mode.name.clone(),
            description: mode.description.clone(),
        })
        .collect();
    serde_json::to_value(stored).unwrap_or_else(|_| serde_json::json!([]))
}

/// Everything `GET /api/sessions/{id}/modes` reports. `modes` and `current_mode_id` are the
/// harness's own modes, which a pick names; the rest is derived from them for older clients (the
/// CLI).
#[derive(Debug, Serialize)]
pub struct ModesView {
    pub modes: Vec<ModeChoice>,
    /// The harness mode the session runs in; null on a harness with no modes of its own.
    pub current_mode_id: Option<&'static str>,
    pub desired: Option<String>,
    pub effective: SessionMode,
    pub ceiling: SessionMode,
    pub canonical: Vec<CanonicalChoice>,
    /// The harness's modes in the shape older clients read.
    pub agent_modes: Vec<AgentModeChoice>,
    /// The adapter mode the agent last reported being in.
    pub current_agent_mode_id: Option<String>,
    pub warnings: Vec<String>,
}

/// One of a harness's own modes, as the harness catalog lists it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct HarnessModeView {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// The Nasiko level it counts as.
    pub level: SessionMode,
    /// Whether a session that never picked a mode runs in it.
    pub default: bool,
}

/// A harness's modes, for the harness catalog (`GET /api/harnesses`).
pub fn harness_mode_views(modes: &HarnessModes) -> Vec<HarnessModeView> {
    modes
        .rows()
        .iter()
        .map(|mode| HarnessModeView {
            id: mode.id,
            name: mode.name,
            description: mode.description,
            level: mode.level,
            default: modes.is_default(mode),
        })
        .collect()
}

/// One of a harness's own modes and whether a session can be picked into it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ModeChoice {
    #[serde(flatten)]
    pub mode: HarnessModeView,
    pub selectable: bool,
    /// Why it cannot be picked (`above_ceiling`); null when it can.
    pub reason: Option<&'static str>,
}

/// One of the four Nasiko modes and whether it can be picked.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CanonicalChoice {
    pub mode: SessionMode,
    pub enabled: bool,
    /// Why it cannot be picked (`above_ceiling`, `mode_unsupported_harness`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// One of the harness's own modes and whether it can be picked, as older clients read it.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AgentModeChoice {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub selectable: bool,
    /// The Nasiko mode it counts as for the ceiling and the gate.
    pub counts_as: SessionMode,
    /// Why it cannot be picked (`above_ceiling`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// What the view needs beyond the resolution.
pub struct ViewInputs<'a> {
    pub stored_pick: Option<&'a str>,
    pub current_agent_mode_id: Option<&'a str>,
}

/// Build the modes view.
pub fn view(inputs: &ViewInputs<'_>, context: &ModeContext) -> ModesView {
    let resolved = resolve(inputs.stored_pick, context);
    let ceiling = resolved.ceiling;
    let rows = context.modes.map(HarnessModes::rows).unwrap_or_default();
    ModesView {
        modes: context
            .modes
            .map(|modes| mode_choices(modes, ceiling))
            .unwrap_or_default(),
        current_mode_id: resolved.harness_mode.map(|mode| mode.id),
        desired: inputs.stored_pick.map(str::to_owned),
        effective: resolved.effective,
        ceiling,
        canonical: SessionMode::ALL
            .map(|level| canonical_choice(level, ceiling, context.modes))
            .into(),
        agent_modes: rows
            .iter()
            .map(|mode| agent_mode_choice(mode, ceiling))
            .collect(),
        current_agent_mode_id: inputs.current_agent_mode_id.map(str::to_owned),
        warnings: resolved.warnings,
    }
}

fn mode_choices(modes: &HarnessModes, ceiling: SessionMode) -> Vec<ModeChoice> {
    harness_mode_views(modes)
        .into_iter()
        .map(|mode| {
            let reason = above_ceiling(mode.level, ceiling);
            ModeChoice {
                mode,
                selectable: reason.is_none(),
                reason,
            }
        })
        .collect()
}

/// Why a mode at `level` cannot be picked under `ceiling`, if it cannot.
fn above_ceiling(level: SessionMode, ceiling: SessionMode) -> Option<&'static str> {
    (level > ceiling).then_some("above_ceiling")
}

/// A level name can be picked when the ceiling allows it and the harness has a mode at it.
fn canonical_choice(
    level: SessionMode,
    ceiling: SessionMode,
    modes: Option<&HarnessModes>,
) -> CanonicalChoice {
    let reason = above_ceiling(level, ceiling).or_else(|| {
        modes
            .is_some_and(|modes| modes.row_at(level).is_none())
            .then_some("mode_unsupported_harness")
    });
    CanonicalChoice {
        mode: level,
        enabled: reason.is_none(),
        reason,
    }
}

fn agent_mode_choice(mode: &HarnessMode, ceiling: SessionMode) -> AgentModeChoice {
    let reason = above_ceiling(mode.level, ceiling);
    AgentModeChoice {
        id: mode.id.to_owned(),
        name: mode.name.to_owned(),
        description: Some(mode.description.to_owned()),
        selectable: reason.is_none(),
        counts_as: mode.level,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::proxy::CodingAgentKind;

    use CodingAgentKind::{ClaudeCode, Codex, OpenCode};

    fn context(hitl: bool, cap: Option<SessionMode>, kind: CodingAgentKind) -> ModeContext {
        ModeContext {
            hitl_enabled: hitl,
            max_session_mode: cap,
            modes: Some(HarnessModes::of(kind)),
        }
    }

    /// A harness Nasiko has no modes for.
    fn unknown_harness(cap: Option<SessionMode>) -> ModeContext {
        ModeContext {
            hitl_enabled: false,
            max_session_mode: cap,
            modes: None,
        }
    }

    fn mode_id(resolved: &ResolvedMode) -> &'static str {
        resolved.harness_mode.expect("a harness with modes").id
    }

    #[test]
    fn a_session_that_never_picked_runs_in_its_harness_default() {
        for (kind, id, level) in [
            (ClaudeCode, "default", SessionMode::Ask),
            (OpenCode, "auto-edit", SessionMode::AutoEdit),
            (Codex, "workspace-write", SessionMode::AutoEdit),
        ] {
            for cap in [None, Some(SessionMode::Auto)] {
                let resolved = resolve(None, &context(false, cap, kind));
                assert_eq!(mode_id(&resolved), id, "{kind:?}, cap {cap:?}");
                assert_eq!(resolved.effective, level, "{kind:?}, cap {cap:?}");
                assert_eq!(resolved.requested, None);
                assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
            }
        }
    }

    #[test]
    fn a_default_above_the_ceiling_runs_as_the_loosest_mode_the_ceiling_allows() {
        // Claude Code's Manual is at ask: a HITL agent keeps it.
        let hitl = resolve(None, &context(true, None, ClaudeCode));
        assert_eq!(mode_id(&hitl), "default");
        // OpenCode has nothing at ask, so under a ceiling of ask it plans.
        let held = resolve(None, &context(true, None, OpenCode));
        assert_eq!(mode_id(&held), "plan");
        assert_eq!(held.effective, SessionMode::Plan);
        assert!(
            held.warnings[0].contains("at most ask"),
            "{:?}",
            held.warnings
        );
        let capped = resolve(None, &context(false, Some(SessionMode::Plan), ClaudeCode));
        assert_eq!(
            (mode_id(&capped), capped.effective),
            ("plan", SessionMode::Plan)
        );
    }

    #[test]
    fn a_picked_harness_mode_is_enforced_at_its_level_when_the_ceiling_allows_it() {
        let allowed = context(false, Some(SessionMode::Auto), ClaudeCode);
        for mode in HarnessModes::of(ClaudeCode).rows() {
            let resolved = resolve(Some(&format!("agent:{}", mode.id)), &allowed);
            assert_eq!(mode_id(&resolved), mode.id);
            assert_eq!(resolved.effective, mode.level);
            assert!(resolved.warnings.is_empty(), "{:?}", resolved.warnings);
        }
    }

    #[test]
    fn a_pick_above_the_ceiling_is_held_down_and_says_so() {
        let resolved = resolve(
            Some("agent:bypassPermissions"),
            &context(false, Some(SessionMode::Ask), ClaudeCode),
        );
        assert_eq!(mode_id(&resolved), "default");
        assert_eq!(resolved.effective, SessionMode::Ask);
        assert_eq!(
            resolved.requested,
            Some(ModeSelection::Agent("bypassPermissions".to_owned()))
        );
        let warning = &resolved.warnings[0];
        assert!(warning.contains("at most ask"), "{warning}");
        assert!(warning.contains("Bypass permissions"), "{warning}");
    }

    #[test]
    fn a_stored_level_name_runs_in_the_harness_mode_at_that_level() {
        let at = |pick: &str, kind| {
            let resolved = resolve(Some(pick), &context(false, None, kind));
            (mode_id(&resolved), resolved.effective)
        };
        assert_eq!(
            at("auto", ClaudeCode),
            ("bypassPermissions", SessionMode::Auto)
        );
        assert_eq!(at("ask", ClaudeCode), ("default", SessionMode::Ask));
        assert_eq!(at("auto", Codex), ("agent-full-access", SessionMode::Auto));
        assert_eq!(at("plan", Codex), ("read-only", SessionMode::Plan));
        assert_eq!(
            at("auto_edit", OpenCode),
            ("auto-edit", SessionMode::AutoEdit)
        );
    }

    #[test]
    fn a_stored_level_the_harness_has_no_mode_at_runs_in_the_nearest_stricter_one() {
        for kind in [OpenCode, Codex] {
            let resolved = resolve(Some("ask"), &context(false, None, kind));
            assert_eq!(resolved.effective, SessionMode::Plan, "{kind:?}");
            assert!(
                resolved.warnings[0].contains("no mode ask"),
                "{:?}",
                resolved.warnings
            );
        }
    }

    #[test]
    fn a_stored_id_the_harness_lacks_runs_at_the_strictest_level() {
        let allowed = context(false, Some(SessionMode::Auto), ClaudeCode);
        for pick in [
            "agent:dontAsk",
            "agent:acceptEdtis",
            "agent:bypass",
            "agent:nonsense",
        ] {
            let resolved = resolve(Some(pick), &allowed);
            assert_eq!(mode_id(&resolved), "plan", "{pick}");
            assert_eq!(resolved.effective, SessionMode::Plan, "{pick}");
            assert!(resolved.warnings[0].contains("no mode"), "{pick}");
        }
        let without_modes = resolve(Some("agent:build"), &unknown_harness(None));
        assert_eq!(without_modes.effective, SessionMode::Plan);
    }

    #[test]
    fn with_no_cap_auto_is_off_for_an_agent_that_asks_a_person() {
        let hitl = context(true, None, ClaudeCode);
        assert_eq!(hitl.ceiling(), SessionMode::Ask);
        for looser in [
            "auto_edit",
            "auto",
            "agent:acceptEdits",
            "bypassPermissions",
        ] {
            assert!(
                matches!(
                    validate_pick(looser, &hitl),
                    Err(ModeError::AboveCeiling {
                        ceiling: SessionMode::Ask,
                        ..
                    })
                ),
                "{looser}"
            );
        }
        assert!(validate_pick("plan", &hitl).is_ok());
        assert!(validate_pick("ask", &hitl).is_ok());
        // A stored `auto` from before the rule is held down to ask, and says so.
        let held = resolve(Some("auto"), &hitl);
        assert_eq!(held.effective, SessionMode::Ask);
        assert!(!held.warnings.is_empty());
    }

    #[test]
    fn with_no_cap_auto_can_be_picked_on_an_agent_that_never_asks() {
        let own = context(false, None, ClaudeCode);
        assert_eq!(own.ceiling(), SessionMode::Auto);
        assert_eq!(
            validate_pick("auto", &own),
            Ok(ModeSelection::Canonical(SessionMode::Auto))
        );
        assert_eq!(
            validate_pick("agent:bypassPermissions", &own),
            Ok(ModeSelection::Agent("bypassPermissions".to_owned()))
        );
        let picked = resolve(Some("auto"), &own);
        assert_eq!(picked.effective, SessionMode::Auto);
        assert!(picked.warnings.is_empty(), "{:?}", picked.warnings);
        // A session that never picked still runs in the harness's default.
        assert_eq!(resolve(None, &own).effective, SessionMode::Ask);
    }

    #[test]
    fn an_administrator_can_still_keep_auto_off() {
        let capped = context(false, Some(SessionMode::AutoEdit), ClaudeCode);
        assert!(matches!(
            validate_pick("auto", &capped),
            Err(ModeError::AboveCeiling {
                ceiling: SessionMode::AutoEdit,
                ..
            })
        ));
        // A stored `auto` from before the cap is held down to it, and says so.
        let held = resolve(Some("auto"), &capped);
        assert_eq!(held.effective, SessionMode::AutoEdit);
        assert_eq!(mode_id(&held), "acceptEdits");
        assert!(held.warnings[0].contains("at most auto_edit"));
    }

    /// The cap the MCP gateway holds a running session to is the same formula as the picker's.
    #[test]
    fn the_ceiling_from_an_agents_settings_is_the_one_the_picker_uses() {
        for hitl in [true, false] {
            for cap in [
                None,
                Some(SessionMode::Plan),
                Some(SessionMode::Ask),
                Some(SessionMode::AutoEdit),
                Some(SessionMode::Auto),
            ] {
                assert_eq!(
                    ceiling_of(hitl, cap),
                    context(hitl, cap, ClaudeCode).ceiling(),
                    "hitl {hitl}, cap {cap:?}"
                );
            }
        }
        assert_eq!(
            ceiling_of(false, Some(SessionMode::Plan)),
            SessionMode::Plan,
            "a lowered cap is the ceiling"
        );
    }

    #[test]
    fn an_administrator_can_still_allow_auto_on_an_agent_that_asks() {
        let raised = context(true, Some(SessionMode::Auto), ClaudeCode);
        assert_eq!(raised.ceiling(), SessionMode::Auto);
        assert_eq!(
            validate_pick("auto", &raised),
            Ok(ModeSelection::Canonical(SessionMode::Auto))
        );
        assert_eq!(resolve(Some("auto"), &raised).effective, SessionMode::Auto);
    }

    #[test]
    fn an_unreadable_stored_pick_is_the_strictest_mode_never_the_default() {
        let resolved = resolve(Some("garbage"), &context(false, None, OpenCode));
        assert_eq!(resolved.effective, SessionMode::Plan);
        assert_eq!(mode_id(&resolved), "plan");
        assert!(!resolved.warnings.is_empty());
    }

    #[test]
    fn a_harness_without_modes_of_its_own_runs_in_ask_and_accepts_only_auto() {
        let resolved = resolve(None, &unknown_harness(None));
        assert_eq!(resolved.effective, DEFAULT_MODE);
        assert_eq!(resolved.harness_mode, None);
        for gated in ["plan", "ask", "auto_edit"] {
            assert_eq!(
                validate_pick(gated, &unknown_harness(Some(SessionMode::Auto))),
                Err(ModeError::UnsupportedHarness),
                "{gated}"
            );
        }
        assert!(validate_pick("auto", &unknown_harness(None)).is_ok());
        assert_eq!(
            validate_pick("agent:plan", &unknown_harness(None)),
            Err(ModeError::UnknownAgentMode)
        );
        assert!(
            view(&no_view_inputs(), &unknown_harness(None))
                .modes
                .is_empty()
        );
    }

    #[test]
    fn a_level_name_picks_the_harness_mode_at_that_level_and_is_stored_as_the_name() {
        let codex = context(false, None, Codex);
        assert_eq!(
            validate_pick("plan", &codex),
            Ok(ModeSelection::Canonical(SessionMode::Plan))
        );
        for kind in [OpenCode, Codex] {
            assert_eq!(
                validate_pick("ask", &context(false, None, kind)),
                Err(ModeError::UnsupportedHarness),
                "{kind:?} has no mode at ask"
            );
        }
        assert!(validate_pick("ask", &context(false, None, ClaudeCode)).is_ok());
    }

    #[test]
    fn a_harness_mode_is_picked_by_id_before_any_turn_and_stored_as_agent_id() {
        let opencode = context(false, None, OpenCode);
        for pick in ["agent:auto-edit", "auto-edit"] {
            assert_eq!(
                validate_pick(pick, &opencode),
                Ok(ModeSelection::Agent("auto-edit".to_owned())),
                "{pick}"
            );
        }
        // A bare level name is the level; Codex's own mode ids pick its modes.
        let codex = context(false, None, Codex);
        assert_eq!(
            resolve(Some("auto"), &codex).effective,
            SessionMode::Auto,
            "`auto` is Full access"
        );
        assert_eq!(
            validate_pick("agent:agent-full-access", &codex),
            Ok(ModeSelection::Agent("agent-full-access".to_owned()))
        );
        // Its Auto review is not offered.
        assert_eq!(
            validate_pick("agent:agent", &codex),
            Err(ModeError::UnknownAgentMode)
        );
    }

    #[test]
    fn an_id_the_harness_lacks_or_no_mode_at_all_is_refused() {
        let claude = context(false, None, ClaudeCode);
        assert_eq!(
            validate_pick("agent:nope", &claude),
            Err(ModeError::UnknownAgentMode)
        );
        assert_eq!(
            validate_pick("agent:dontAsk", &claude),
            Err(ModeError::UnknownAgentMode)
        );
        assert_eq!(validate_pick("turbo", &claude), Err(ModeError::Unknown));
        assert_eq!(validate_pick("agent:", &claude), Err(ModeError::Unknown));
    }

    #[test]
    fn a_harness_mode_is_held_to_the_ceiling_by_its_level() {
        let capped = context(false, Some(SessionMode::Ask), ClaudeCode);
        assert!(validate_pick("agent:plan", &capped).is_ok());
        assert!(validate_pick("default", &capped).is_ok());
        assert_eq!(
            validate_pick("acceptEdits", &capped),
            Err(ModeError::AboveCeiling {
                mode: SessionMode::AutoEdit,
                ceiling: SessionMode::Ask
            })
        );
        assert_eq!(
            validate_pick("agent:bypassPermissions", &capped),
            Err(ModeError::AboveCeiling {
                mode: SessionMode::Auto,
                ceiling: SessionMode::Ask
            })
        );
    }

    fn no_view_inputs() -> ViewInputs<'static> {
        ViewInputs {
            stored_pick: None,
            current_agent_mode_id: None,
        }
    }

    #[test]
    fn the_view_lists_the_harness_modes_with_which_can_be_picked_and_the_default() {
        let shown = view(
            &no_view_inputs(),
            &context(false, Some(SessionMode::AutoEdit), OpenCode),
        );
        let listed: Vec<_> = shown
            .modes
            .iter()
            .map(|m| {
                (
                    m.mode.id,
                    m.mode.level,
                    m.selectable,
                    m.reason,
                    m.mode.default,
                )
            })
            .collect();
        assert_eq!(
            listed,
            [
                ("plan", SessionMode::Plan, true, None, false),
                ("auto-edit", SessionMode::AutoEdit, true, None, true),
                (
                    "build",
                    SessionMode::Auto,
                    false,
                    Some("above_ceiling"),
                    false
                ),
            ]
        );
        assert_eq!(shown.current_mode_id, Some("auto-edit"));
        assert_eq!(shown.modes[0].mode.name, "plan");
        assert_eq!(
            shown.modes[0].mode.description,
            "Plan mode. Disallows all edit tools."
        );
    }

    #[test]
    fn the_view_says_which_mode_a_held_pick_runs_in() {
        let shown = view(
            &ViewInputs {
                stored_pick: Some("agent:bypassPermissions"),
                current_agent_mode_id: Some("default"),
            },
            &context(false, Some(SessionMode::Ask), ClaudeCode),
        );
        assert_eq!(shown.desired.as_deref(), Some("agent:bypassPermissions"));
        assert_eq!(shown.current_mode_id, Some("default"));
        assert_eq!(shown.effective, SessionMode::Ask);
        assert_eq!(shown.current_agent_mode_id.as_deref(), Some("default"));
        assert!(!shown.warnings.is_empty());
    }

    #[test]
    fn the_older_fields_are_derived_from_the_harness_modes() {
        let shown = view(
            &no_view_inputs(),
            &context(false, Some(SessionMode::Ask), OpenCode),
        );
        let enabled: Vec<_> = shown
            .canonical
            .iter()
            .map(|c| (c.mode, c.enabled, c.reason))
            .collect();
        assert_eq!(
            enabled,
            [
                (SessionMode::Plan, true, None),
                (SessionMode::Ask, false, Some("mode_unsupported_harness")),
                (SessionMode::AutoEdit, false, Some("above_ceiling")),
                (SessionMode::Auto, false, Some("above_ceiling")),
            ]
        );
        let agent_modes: Vec<_> = shown
            .agent_modes
            .iter()
            .map(|m| (m.id.as_str(), m.counts_as, m.selectable))
            .collect();
        assert_eq!(
            agent_modes,
            [
                ("plan", SessionMode::Plan, true),
                ("auto-edit", SessionMode::AutoEdit, false),
                ("build", SessionMode::Auto, false),
            ]
        );
        assert_eq!(shown.agent_modes[2].reason, Some("above_ceiling"));
        assert_eq!(shown.ceiling, SessionMode::Ask);
        assert_eq!(shown.effective, SessionMode::Plan);
    }

    #[test]
    fn the_harness_catalog_lists_each_mode_with_its_level_and_the_default() {
        let listed = harness_mode_views(HarnessModes::of(ClaudeCode));
        let defaults: Vec<_> = listed.iter().filter(|m| m.default).map(|m| m.id).collect();
        assert_eq!(defaults, ["default"]);
        assert_eq!(listed[1].name, "Manual");
        assert_eq!(listed[1].level, SessionMode::Ask);
        let json = serde_json::to_value(&listed[3]).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "id": "bypassPermissions", "name": "Bypass permissions",
                "description": "Accepts all permissions", "level": "auto", "default": false
            })
        );
    }

    #[test]
    fn the_ask_posture_is_needed_for_hitl_or_any_mode_below_auto() {
        let posture = |pick: Option<&str>, hitl: bool| {
            let ctx = context(hitl, Some(SessionMode::Auto), ClaudeCode);
            needs_ask_posture(hitl, &resolve(pick, &ctx))
        };
        assert!(posture(None, true), "HITL already forced it");
        assert!(
            posture(None, false),
            "a session that picked nothing runs below auto"
        );
        assert!(posture(Some("plan"), false));
        assert!(posture(Some("auto_edit"), false));
        assert!(!posture(Some("auto"), false), "auto asks for nothing");
    }

    #[test]
    fn a_sandbox_is_recreated_only_when_it_exists_needs_the_posture_and_lacks_it() {
        let ask = Some(ASK_POSTURE_KEY);
        assert!(posture_is_stale(ask, None, true));
        assert!(!posture_is_stale(ask, ask, true), "it already has it");
        assert!(!posture_is_stale(None, None, true), "nothing asks for it");
        assert!(
            !posture_is_stale(None, ask, true),
            "leaving the posture stops nothing"
        );
        assert!(
            !posture_is_stale(ask, None, false),
            "a new sandbox gets it at creation"
        );
    }

    #[test]
    fn a_codex_sandbox_is_changed_only_when_its_session_crosses_into_or_out_of_asking() {
        let key = |asks| posture_key(asks, Some(CodexPosture::for_session(asks)));
        let (asking, unrestricted) = (key(true), key(false));
        assert!(!posture_is_stale(
            asking.as_deref(),
            asking.as_deref(),
            true
        ));
        assert!(posture_is_stale(
            unrestricted.as_deref(),
            asking.as_deref(),
            true
        ));
        assert!(posture_is_stale(
            asking.as_deref(),
            unrestricted.as_deref(),
            true
        ));
        // Sandboxes started under an earlier Codex adapter, whose posture was its argv, take the new one.
        for earlier in [
            "codex:danger-full-access:untrusted",
            "codex:danger-full-access:never",
            "codex:workspace-write:on-request",
        ] {
            assert!(posture_is_stale(asking.as_deref(), Some(earlier), true));
            assert!(posture_is_stale(
                unrestricted.as_deref(),
                Some(earlier),
                true
            ));
        }
        // A Codex sandbox from before postures were recorded carries only the ask flag.
        assert!(posture_is_stale(
            asking.as_deref(),
            recorded_posture(None, true),
            true
        ));
    }

    #[test]
    fn codex_modes_below_auto_and_a_hitl_agent_ask_so_search_is_off() {
        let codex = context(false, None, Codex);
        let asks = |pick: Option<&str>, ctx: &ModeContext| {
            needs_ask_posture(ctx.hitl_enabled, &resolve(pick, ctx))
        };
        assert!(asks(None, &codex), "Workspace access asks before acting");
        assert!(asks(Some("agent:read-only"), &codex));
        assert!(!asks(Some("agent:agent-full-access"), &codex));
        // An administrator's cap can let a HITL agent into auto; it still asks.
        let hitl = context(true, Some(SessionMode::Auto), Codex);
        assert_eq!(resolve(Some("auto"), &hitl).effective, SessionMode::Auto);
        assert!(asks(Some("auto"), &hitl));
    }

    #[test]
    fn only_codex_and_an_asking_session_record_a_posture() {
        assert_eq!(posture_key(false, None), None);
        assert_eq!(posture_key(true, None).as_deref(), Some(ASK_POSTURE_KEY));
        assert_eq!(
            posture_key(false, Some(CodexPosture::for_session(false))).as_deref(),
            Some("codex:web-search-on")
        );
        assert_eq!(
            recorded_posture(Some("codex:web-search-off"), true),
            Some("codex:web-search-off")
        );
        assert_eq!(recorded_posture(None, false), None);
    }

    #[test]
    fn advertised_modes_are_stored_as_id_name_and_description() {
        use nasiko_acp_client::{AgentMode, ModeSurface, SessionModes};
        let modes = SessionModes {
            current: Some("plan".to_owned()),
            available: vec![
                AgentMode {
                    id: "plan".into(),
                    name: "Plan".into(),
                    description: Some("Read only".into()),
                },
                AgentMode {
                    id: "build".into(),
                    name: "Build".into(),
                    description: None,
                },
            ],
            surface: ModeSurface::Legacy,
        };
        assert_eq!(
            stored_modes_json(&modes),
            serde_json::json!([
                { "id": "plan", "name": "Plan", "description": "Read only" },
                { "id": "build", "name": "Build", "description": null }
            ])
        );
    }
}
