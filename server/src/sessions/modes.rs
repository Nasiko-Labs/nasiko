//! What a harness session's mode comes to: the one a user picked, held under an administrator's
//! ceiling, and what the modes API reports and accepts.
//!
//! Everything here is a pure function over values the caller loaded, so the rules can be tested
//! without a database. Where a stored value cannot be read, the reading is the stricter one: a
//! mode that cannot be trusted must not widen what an agent may do.
//!
//! `auto` is off by default (TECH-2026-019 §3), and an agent runs unrestricted only in a session
//! picked into `auto`:
//! - a pick is held to the agent's ceiling: an administrator's cap, or with none
//!   [`DEFAULT_PICK_CEILING`] and what the agent's own configuration already allows
//!   ([`legacy_level`]), whichever is lower. A harness agent is its user's own, and so is its HITL
//!   flag, so the flag alone cannot keep `auto` off; only a workspace admin's cap can let it in. An agent
//!   that makes a person approve every tool call stays at `ask` until an administrator raises its
//!   cap;
//! - a session that never picked a mode (every session opened from the web chat or over A2A, which
//!   carry none) runs in [`DEFAULT_MODE`], `ask`, held under the ceiling like a pick.
//!
//! Every harness session is therefore held to a mode, and Nasiko's gate runs for every turn.

use nasiko_types::session_mode::{ModeSelection, SessionMode, ceiling_for};
use serde::{Deserialize, Serialize};

use crate::coding::modes::mapping::{ModeMap, ModeMapError};
use crate::coding::proxy::{CodexPosture, CodingAgentKind, HarnessTarget};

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

/// What a harness's agent says about modes, as the catalog and the agent row store it.
#[derive(Debug, Clone)]
pub struct ModeContext {
    pub hitl_enabled: bool,
    pub max_session_mode: Option<SessionMode>,
    pub map: ModeMap,
    /// Whether Nasiko knows how to force this harness to ask before it acts, which any mode below
    /// `auto` needs.
    pub gateable: bool,
}

impl ModeContext {
    /// The context for `target`'s harness. A catalog `mode_map` that cannot be read leaves an empty
    /// map, which only ever guesses stricter modes and forbids agent-mode selection.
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
        let map = ModeMap::from_json(&harness.mode_map).unwrap_or_else(|error: ModeMapError| {
            tracing::error!(harness = %harness.id, %error, "unreadable mode_map; using none");
            ModeMap::default()
        });
        Self {
            hitl_enabled,
            max_session_mode,
            map,
            gateable: CodingAgentKind::from_harness_id(&harness.id).is_ok(),
        }
    }

    /// The highest mode a session on this agent may be picked into: the administrator's cap, or
    /// with none [`DEFAULT_PICK_CEILING`] held to the level the agent's own configuration already
    /// allows, so `auto` is off by default.
    pub fn ceiling(&self) -> SessionMode {
        ceiling_of(self.hitl_enabled, self.max_session_mode)
    }
}

/// The highest mode a session on an agent with these settings may be picked into: `max_session_mode`,
/// or with none [`DEFAULT_PICK_CEILING`] held to what `hitl_enabled` already allows. The one formula
/// behind [`ModeContext::ceiling`] and the cap the MCP gateway holds a running session to.
pub fn ceiling_of(hitl_enabled: bool, max_session_mode: Option<SessionMode>) -> SessionMode {
    ceiling_for(
        max_session_mode,
        DEFAULT_PICK_CEILING.min(legacy_level(hitl_enabled)),
    )
}

/// The highest mode a session may be picked into on an agent with no administrator cap: everything
/// but `auto`, which an administrator has to allow (TECH-2026-019 §3).
pub const DEFAULT_PICK_CEILING: SessionMode = SessionMode::AutoEdit;

/// The mode a session that never picked one runs in.
pub const DEFAULT_MODE: SessionMode = SessionMode::Ask;

/// What a session's mode comes to for one turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedMode {
    /// What the user picked, when they did.
    pub requested: Option<ModeSelection>,
    /// The mode Nasiko enforces: the pick, or [`DEFAULT_MODE`], held under the ceiling.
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
    let requested = read_pick(stored_pick, &mut warnings)
        .map(|pick| hold_agent_pick(pick, context, ceiling, &mut warnings));
    let base = match &requested {
        Some(ModeSelection::Canonical(mode)) => *mode,
        // The gate holds an agent mode to the strictest reading of it, never the loosest.
        Some(ModeSelection::Agent(id)) => context.map.gate_mode_of(id),
        None => DEFAULT_MODE,
    };
    let effective = base.min(ceiling);
    if effective < base {
        warnings.push(format!(
            "this agent allows at most {ceiling}, so {base} runs as {effective}"
        ));
    }
    ResolvedMode {
        requested,
        effective,
        ceiling,
        warnings,
    }
}

/// A stored pick of one of the agent's own modes that the agent's ceiling no longer allows (the cap
/// was lowered after the pick) becomes the ceiling itself. Left as an agent pick, the turn would
/// switch the agent into its own looser mode, where it never asks and the gate cannot hold it.
fn hold_agent_pick(
    pick: ModeSelection,
    context: &ModeContext,
    ceiling: SessionMode,
    warnings: &mut Vec<String>,
) -> ModeSelection {
    match pick {
        ModeSelection::Agent(id) if context.map.canonical_for_native(&id) > ceiling => {
            warnings.push(format!(
                "this agent allows at most {ceiling}, so its own mode {id} runs as {ceiling}"
            ));
            ModeSelection::Canonical(ceiling)
        }
        other => other,
    }
}

/// The stored pick, or the strictest mode when it cannot be read: an unreadable value must not
/// fall back to `ask`.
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

/// The mode Codex's own approval policy and sandbox are chosen for (TECH-2026-019 §4): the
/// session's mode, held to `ask` while the agent's HITL flag makes a person approve every action.
pub fn codex_posture_mode(hitl_enabled: bool, mode: &ResolvedMode) -> SessionMode {
    if hitl_enabled {
        mode.effective.min(SessionMode::Ask)
    } else {
        mode.effective
    }
}

/// What the session's sandbox must have been started with for this turn, as the text a session
/// records (`chat_sessions.sandbox_posture`): Codex's posture for the mode, which it always runs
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
    #[error("the agent has no mode with that id")]
    UnknownAgentMode,
    /// The agent's own modes are not known until a turn has opened its session, so an id cannot
    /// be checked yet; storing it unchecked would let a typo run unverified.
    #[error("the agent's own modes are not known until the session's first turn")]
    AgentModesUnknown,
    #[error("this harness's own modes cannot be selected")]
    AgentModeNotSelectable,
    #[error("this harness has no known way to gate a mode")]
    UnsupportedHarness,
    #[error("above what this agent allows")]
    AboveCeiling {
        mode: SessionMode,
        ceiling: SessionMode,
    },
}

/// Check a pick against the agent's settings and the modes it advertised (`advertised`, empty
/// until a turn has opened a session), and return it parsed. Nothing is stored here.
pub fn validate_pick(
    raw: &str,
    context: &ModeContext,
    advertised: &[String],
) -> Result<ModeSelection, ModeError> {
    let selection: ModeSelection = raw.parse().map_err(|_| ModeError::Unknown)?;
    let counts_as = match &selection {
        ModeSelection::Canonical(mode) => *mode,
        ModeSelection::Agent(id) => {
            check_agent_mode(id, context, advertised)?;
            context.map.canonical_for_native(id)
        }
    };
    let ceiling = context.ceiling();
    if counts_as > ceiling {
        return Err(ModeError::AboveCeiling {
            mode: counts_as,
            ceiling,
        });
    }
    // Only `auto` asks nothing of the agent; any other mode needs it forced to ask.
    if counts_as < SessionMode::Auto && !context.gateable {
        return Err(ModeError::UnsupportedHarness);
    }
    Ok(selection)
}

/// An agent's own mode may be picked only if the agent advertised it and can always be put back
/// where a Nasiko mode wants it, which needs every Nasiko mode mapped to a real agent mode. Before
/// any turn has recorded what the agent advertises there is nothing to check an id against, so the
/// pick waits for one.
fn check_agent_mode(
    id: &str,
    context: &ModeContext,
    advertised: &[String],
) -> Result<(), ModeError> {
    if !context.map.resets_natively() {
        return Err(ModeError::AgentModeNotSelectable);
    }
    if advertised.is_empty() {
        return Err(ModeError::AgentModesUnknown);
    }
    if !advertised.iter().any(|offered| offered == id) {
        return Err(ModeError::UnknownAgentMode);
    }
    Ok(())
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

/// The modes a session's agent advertised, read from the stored JSON; none when absent or
/// unreadable.
pub fn stored_agent_modes(stored: Option<&serde_json::Value>) -> Vec<StoredAgentMode> {
    stored
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default()
}

/// Everything `GET /api/sessions/{id}/modes` reports.
#[derive(Debug, Serialize)]
pub struct ModesView {
    pub desired: Option<String>,
    pub effective: SessionMode,
    pub ceiling: SessionMode,
    pub canonical: Vec<CanonicalChoice>,
    pub agent_modes: Vec<AgentModeChoice>,
    pub current_agent_mode_id: Option<String>,
    pub warnings: Vec<String>,
}

/// One of the four Nasiko modes and whether it can be picked.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct CanonicalChoice {
    pub mode: SessionMode,
    pub enabled: bool,
    /// Why it cannot be picked (`above_ceiling`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// One of the agent's own modes and whether it can be picked.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct AgentModeChoice {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub selectable: bool,
    /// The Nasiko mode it counts as for the ceiling and the gate.
    pub counts_as: SessionMode,
    /// Why it cannot be picked (`agent_mode_not_selectable`, `above_ceiling`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
}

/// What the view needs beyond the resolution.
pub struct ViewInputs<'a> {
    pub stored_pick: Option<&'a str>,
    pub current_agent_mode_id: Option<&'a str>,
    pub advertised: &'a [StoredAgentMode],
}

/// Build the modes view.
pub fn view(inputs: &ViewInputs<'_>, context: &ModeContext) -> ModesView {
    let resolved = resolve(inputs.stored_pick, context);
    ModesView {
        desired: inputs.stored_pick.map(str::to_owned),
        effective: resolved.effective,
        ceiling: resolved.ceiling,
        canonical: SessionMode::ALL
            .map(|mode| canonical_choice(mode, resolved.ceiling))
            .into(),
        agent_modes: inputs
            .advertised
            .iter()
            .map(|mode| agent_mode_choice(mode, context, resolved.ceiling))
            .collect(),
        current_agent_mode_id: inputs.current_agent_mode_id.map(str::to_owned),
        warnings: resolved.warnings,
    }
}

fn canonical_choice(mode: SessionMode, ceiling: SessionMode) -> CanonicalChoice {
    let enabled = mode <= ceiling;
    CanonicalChoice {
        mode,
        enabled,
        reason: (!enabled).then_some("above_ceiling"),
    }
}

fn agent_mode_choice(
    mode: &StoredAgentMode,
    context: &ModeContext,
    ceiling: SessionMode,
) -> AgentModeChoice {
    let counts_as = context.map.canonical_for_native(&mode.id);
    let reason = if !context.map.resets_natively() {
        Some("agent_mode_not_selectable")
    } else if counts_as > ceiling {
        Some("above_ceiling")
    } else {
        None
    };
    AgentModeChoice {
        id: mode.id.clone(),
        name: mode.name.clone(),
        description: mode.description.clone(),
        selectable: reason.is_none(),
        counts_as,
        reason,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: serde_json::Value) -> ModeMap {
        ModeMap::from_json(&value).expect("valid map")
    }

    fn claude() -> ModeMap {
        map(json!({
            "plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "bypassPermissions"
        }))
    }

    fn codex() -> ModeMap {
        map(json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }))
    }

    fn context(hitl: bool, cap: Option<SessionMode>, map: ModeMap) -> ModeContext {
        ModeContext {
            hitl_enabled: hitl,
            max_session_mode: cap,
            map,
            gateable: true,
        }
    }

    #[test]
    fn a_session_that_never_picked_runs_in_ask() {
        for hitl in [false, true] {
            for cap in [None, Some(SessionMode::Auto)] {
                let resolved = resolve(None, &context(hitl, cap, claude()));
                assert_eq!(
                    resolved.effective,
                    SessionMode::Ask,
                    "hitl {hitl}, cap {cap:?}"
                );
                assert_eq!(resolved.requested, None);
            }
        }
        // Held under the ceiling like a pick.
        let capped = resolve(None, &context(false, Some(SessionMode::Plan), claude()));
        assert_eq!(capped.effective, SessionMode::Plan);
    }

    #[test]
    fn a_pick_is_enforced_as_picked_when_the_ceiling_allows_it() {
        for mode in SessionMode::ALL {
            let allowed = context(false, Some(SessionMode::Auto), claude());
            let resolved = resolve(Some(mode.as_str()), &allowed);
            assert_eq!(resolved.effective, mode);
            assert!(resolved.warnings.is_empty());
        }
    }

    #[test]
    fn a_pick_above_the_ceiling_is_held_down_and_says_so() {
        let resolved = resolve(
            Some("auto"),
            &context(false, Some(SessionMode::Ask), claude()),
        );
        assert_eq!(resolved.effective, SessionMode::Ask);
        assert_eq!(
            resolved.requested,
            Some(ModeSelection::Canonical(SessionMode::Auto))
        );
        assert!(
            resolved.warnings[0].contains("at most ask"),
            "{:?}",
            resolved.warnings
        );
    }

    #[test]
    fn an_agent_mode_is_gated_as_the_strictest_mode_it_could_stand_for() {
        let allowed = context(false, Some(SessionMode::Auto), claude());
        let at = |pick: &str| resolve(Some(pick), &allowed).effective;
        assert_eq!(at("agent:plan"), SessionMode::Plan);
        // `default` stands for both ask and auto_edit: the gate holds it to ask.
        assert_eq!(at("agent:default"), SessionMode::Ask);
        assert_eq!(at("agent:bypassPermissions"), SessionMode::Auto);
        // Unmapped ids are read by keyword, or asked about: never run as auto.
        assert_eq!(at("agent:acceptEdits"), SessionMode::AutoEdit);
        assert_eq!(at("agent:dontAsk"), SessionMode::Ask);
        assert_eq!(at("agent:acceptEdtis"), SessionMode::AutoEdit);
        assert_eq!(at("agent:nonsense"), SessionMode::Ask);
    }

    #[test]
    fn with_no_cap_auto_is_off_for_an_agent_that_asks_a_person() {
        let hitl = context(true, None, claude());
        assert_eq!(hitl.ceiling(), SessionMode::Ask);
        for looser in ["auto_edit", "auto"] {
            assert!(
                matches!(
                    validate_pick(looser, &hitl, &[]),
                    Err(ModeError::AboveCeiling {
                        ceiling: SessionMode::Ask,
                        ..
                    })
                ),
                "{looser}"
            );
        }
        assert!(validate_pick("plan", &hitl, &[]).is_ok());
        assert!(validate_pick("ask", &hitl, &[]).is_ok());
        // A stored `auto` from before the rule is held down to ask, and says so.
        let held = resolve(Some("auto"), &hitl);
        assert_eq!(held.effective, SessionMode::Ask);
        assert!(!held.warnings.is_empty());
    }

    #[test]
    fn with_no_cap_auto_is_off_even_on_an_agent_that_never_asks() {
        // A harness agent's HITL flag is its owner's own toggle, so it cannot be what keeps auto off.
        let own = context(false, None, claude());
        assert_eq!(own.ceiling(), SessionMode::AutoEdit);
        assert!(matches!(
            validate_pick("auto", &own, &[]),
            Err(ModeError::AboveCeiling {
                ceiling: SessionMode::AutoEdit,
                ..
            })
        ));
        assert!(matches!(
            validate_pick(
                "agent:bypassPermissions",
                &own,
                &["bypassPermissions".into()]
            ),
            Err(ModeError::AboveCeiling { .. })
        ));
        assert!(validate_pick("auto_edit", &own, &[]).is_ok());
        // A stored `auto` is held down to auto_edit, and says so.
        let held = resolve(Some("auto"), &own);
        assert_eq!(held.effective, SessionMode::AutoEdit);
        assert!(held.warnings[0].contains("at most auto_edit"));
        // A session that never picked runs in ask.
        assert_eq!(resolve(None, &own).effective, SessionMode::Ask);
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
                    context(hitl, cap, claude()).ceiling(),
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
        let raised = context(true, Some(SessionMode::Auto), claude());
        assert_eq!(raised.ceiling(), SessionMode::Auto);
        assert_eq!(
            validate_pick("auto", &raised, &[]),
            Ok(ModeSelection::Canonical(SessionMode::Auto))
        );
        assert_eq!(resolve(Some("auto"), &raised).effective, SessionMode::Auto);
    }

    #[test]
    fn an_agent_pick_above_a_lowered_cap_runs_as_the_cap_not_the_agents_own_mode() {
        let capped = context(false, Some(SessionMode::Ask), claude());
        let resolved = resolve(Some("agent:bypassPermissions"), &capped);
        assert_eq!(
            resolved.requested,
            Some(ModeSelection::Canonical(SessionMode::Ask)),
            "the turn must switch the agent by the map, not into bypassPermissions"
        );
        assert_eq!(resolved.effective, SessionMode::Ask);
        assert!(resolved.warnings[0].contains("bypassPermissions"));
        // A pick the cap still allows is kept as the agent's own mode.
        let kept = resolve(Some("agent:plan"), &capped);
        assert_eq!(
            kept.requested,
            Some(ModeSelection::Agent("plan".to_owned()))
        );
    }

    #[test]
    fn an_unreadable_stored_pick_is_the_strictest_mode_never_the_legacy_one() {
        let resolved = resolve(Some("garbage"), &context(false, None, claude()));
        assert_eq!(resolved.effective, SessionMode::Plan);
        assert!(!resolved.warnings.is_empty());
    }

    #[test]
    fn the_ask_posture_is_needed_for_hitl_or_any_mode_below_auto() {
        let posture = |pick: Option<&str>, hitl: bool| {
            let ctx = context(hitl, Some(SessionMode::Auto), claude());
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
    fn a_codex_sandbox_is_changed_whenever_its_mode_needs_another_posture() {
        let key = |mode| posture_key(true, Some(CodexPosture::for_mode(mode)));
        let plan = key(SessionMode::Plan);
        let auto_edit = key(SessionMode::AutoEdit);
        let auto = key(SessionMode::Auto);
        assert!(posture_is_stale(
            auto_edit.as_deref(),
            plan.as_deref(),
            true
        ));
        assert!(posture_is_stale(
            auto.as_deref(),
            auto_edit.as_deref(),
            true
        ));
        assert!(
            !posture_is_stale(key(SessionMode::Ask).as_deref(), plan.as_deref(), true),
            "plan and ask share Codex's read-only posture"
        );
        // A Codex sandbox from before postures were per mode carries only the ask flag.
        assert!(posture_is_stale(
            plan.as_deref(),
            recorded_posture(None, true),
            true
        ));
    }

    #[test]
    fn codex_runs_its_hitl_agent_no_looser_than_ask() {
        let ctx = context(true, Some(SessionMode::Auto), claude());
        let resolved = resolve(Some("auto"), &ctx);
        assert_eq!(
            resolved.effective,
            SessionMode::Auto,
            "the cap lets auto in"
        );
        assert_eq!(codex_posture_mode(true, &resolved), SessionMode::Ask);
        let plan = resolve(Some("plan"), &context(false, None, claude()));
        assert_eq!(codex_posture_mode(false, &plan), SessionMode::Plan);
    }

    #[test]
    fn only_codex_and_an_asking_session_record_a_posture() {
        assert_eq!(posture_key(false, None), None);
        assert_eq!(posture_key(true, None).as_deref(), Some(ASK_POSTURE_KEY));
        assert_eq!(
            posture_key(false, Some(CodexPosture::for_mode(SessionMode::Auto))).as_deref(),
            Some("codex:workspace-write:never")
        );
        assert_eq!(
            recorded_posture(Some("codex:read-only:on-request"), true),
            Some("codex:read-only:on-request")
        );
        assert_eq!(recorded_posture(None, false), None);
    }

    #[test]
    fn a_canonical_pick_is_accepted_up_to_the_ceiling() {
        let ctx = context(false, Some(SessionMode::AutoEdit), claude());
        assert_eq!(
            validate_pick("ask", &ctx, &[]),
            Ok(ModeSelection::Canonical(SessionMode::Ask))
        );
        assert_eq!(
            validate_pick("auto_edit", &ctx, &[]),
            Ok(ModeSelection::Canonical(SessionMode::AutoEdit))
        );
        assert_eq!(
            validate_pick("auto", &ctx, &[]),
            Err(ModeError::AboveCeiling {
                mode: SessionMode::Auto,
                ceiling: SessionMode::AutoEdit
            })
        );
    }

    #[test]
    fn a_harness_nasiko_cannot_gate_accepts_only_auto() {
        let ungateable = ModeContext {
            gateable: false,
            ..context(false, Some(SessionMode::Auto), claude())
        };
        for gated in ["plan", "ask", "auto_edit"] {
            assert_eq!(
                validate_pick(gated, &ungateable, &[]),
                Err(ModeError::UnsupportedHarness),
                "{gated}"
            );
        }
        assert!(validate_pick("auto", &ungateable, &[]).is_ok());
        // Without an administrator's cap even auto is above the default, so nothing can be picked.
        let uncapped = ModeContext {
            gateable: false,
            ..context(false, None, claude())
        };
        assert!(matches!(
            validate_pick("auto", &uncapped, &[]),
            Err(ModeError::AboveCeiling { .. })
        ));
    }

    #[test]
    fn an_unknown_name_is_rejected() {
        let ctx = context(false, None, claude());
        assert_eq!(validate_pick("turbo", &ctx, &[]), Err(ModeError::Unknown));
        assert_eq!(validate_pick("agent:", &ctx, &[]), Err(ModeError::Unknown));
    }

    #[test]
    fn an_agent_mode_needs_a_map_that_resets_the_agent() {
        let advertised = vec!["read-only".to_owned()];
        assert_eq!(
            validate_pick(
                "agent:read-only",
                &context(false, None, codex()),
                &advertised
            ),
            Err(ModeError::AgentModeNotSelectable)
        );
        assert_eq!(
            validate_pick("agent:plan", &context(false, None, ModeMap::default()), &[]),
            Err(ModeError::AgentModeNotSelectable)
        );
    }

    #[test]
    fn an_agent_mode_must_be_one_the_agent_advertised() {
        let ctx = context(false, None, claude());
        let advertised = vec!["default".to_owned(), "plan".to_owned()];
        assert!(validate_pick("agent:plan", &ctx, &advertised).is_ok());
        assert_eq!(
            validate_pick("agent:nope", &ctx, &advertised),
            Err(ModeError::UnknownAgentMode)
        );
        // Before any turn has recorded the advertised modes there is nothing to check an id
        // against, so it is refused rather than stored unchecked.
        assert_eq!(
            validate_pick("agent:nope", &ctx, &[]),
            Err(ModeError::AgentModesUnknown)
        );
        assert_eq!(
            validate_pick("agent:plan", &ctx, &[]),
            Err(ModeError::AgentModesUnknown)
        );
    }

    #[test]
    fn an_agent_mode_is_held_to_the_ceiling_by_what_it_counts_as() {
        let ctx = context(false, Some(SessionMode::Ask), claude());
        let advertised = vec!["plan".to_owned(), "bypassPermissions".to_owned()];
        assert!(validate_pick("agent:plan", &ctx, &advertised).is_ok());
        assert_eq!(
            validate_pick("agent:bypassPermissions", &ctx, &advertised),
            Err(ModeError::AboveCeiling {
                mode: SessionMode::Auto,
                ceiling: SessionMode::Ask
            })
        );
    }

    #[test]
    fn the_view_disables_canonical_modes_above_the_ceiling_with_the_reason() {
        let ctx = context(false, Some(SessionMode::Ask), claude());
        let shown = view(
            &ViewInputs {
                stored_pick: Some("ask"),
                current_agent_mode_id: Some("default"),
                advertised: &[],
            },
            &ctx,
        );
        let enabled: Vec<_> = shown
            .canonical
            .iter()
            .map(|c| (c.mode, c.enabled))
            .collect();
        assert_eq!(
            enabled,
            [
                (SessionMode::Plan, true),
                (SessionMode::Ask, true),
                (SessionMode::AutoEdit, false),
                (SessionMode::Auto, false)
            ]
        );
        assert_eq!(shown.canonical[3].reason, Some("above_ceiling"));
        assert_eq!(shown.canonical[0].reason, None);
        assert_eq!(shown.ceiling, SessionMode::Ask);
        assert_eq!(shown.desired.as_deref(), Some("ask"));
        assert_eq!(shown.current_agent_mode_id.as_deref(), Some("default"));
    }

    #[test]
    fn the_view_lists_agent_modes_with_what_each_counts_as_and_why_one_is_blocked() {
        let advertised = vec![
            StoredAgentMode {
                id: "plan".into(),
                name: "Plan".into(),
                description: None,
            },
            StoredAgentMode {
                id: "bypassPermissions".into(),
                name: "Bypass".into(),
                description: None,
            },
        ];
        let inputs = ViewInputs {
            stored_pick: None,
            current_agent_mode_id: None,
            advertised: &advertised,
        };
        let capped = view(&inputs, &context(false, Some(SessionMode::Ask), claude()));
        assert_eq!(capped.agent_modes[0].counts_as, SessionMode::Plan);
        assert!(capped.agent_modes[0].selectable);
        assert!(!capped.agent_modes[1].selectable);
        assert_eq!(capped.agent_modes[1].reason, Some("above_ceiling"));

        let display_only = view(&inputs, &context(false, None, codex()));
        assert!(display_only.agent_modes.iter().all(|m| !m.selectable));
        assert!(
            display_only
                .agent_modes
                .iter()
                .all(|m| m.reason == Some("agent_mode_not_selectable"))
        );
    }

    #[test]
    fn modes_written_to_the_row_read_back_unchanged() {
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
        let back = stored_agent_modes(Some(&stored_modes_json(&modes)));
        let ids: Vec<_> = back.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, ["plan", "build"]);
        assert_eq!(back[0].description.as_deref(), Some("Read only"));
        assert_eq!(back[1].description, None);
    }

    #[test]
    fn stored_modes_round_trip_and_tolerate_garbage() {
        let stored = json!([{ "id": "plan", "name": "Plan", "description": "Read only" }]);
        let modes = stored_agent_modes(Some(&stored));
        assert_eq!(modes[0].id, "plan");
        assert_eq!(modes[0].description.as_deref(), Some("Read only"));
        assert!(stored_agent_modes(None).is_empty());
        assert!(stored_agent_modes(Some(&json!("nope"))).is_empty());
    }
}
