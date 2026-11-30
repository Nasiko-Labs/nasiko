//! A harness's `mode_map`: which of the agent's own modes stands for each Nasiko mode.
//!
//! The map is data on `harness_catalog`, so correcting an entry (or following an adapter upgrade)
//! needs no release. An entry is one of three things:
//! - an agent mode id: switch the agent to it;
//! - an explicit `null`: deliberately no switch — the agent's spawn posture plus Nasiko's own gate
//!   already implement the mode, and switching natively would only loosen it (Codex's presets
//!   bundle an approval policy);
//! - absent: unmapped, which falls back to a stricter mode rather than guessing.
//!
//! Nothing here ever lands on a *more* permissive mode than asked for. A mode an agent cannot be
//! put in resolves to the nearest stricter one the agent has, and says so.

use std::collections::BTreeMap;

use nasiko_types::session_mode::SessionMode;
use serde_json::Value;

/// What one Nasiko mode becomes inside the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeEntry {
    /// Switch the agent to this mode id.
    Mode(String),
    /// Leave the agent where it is; posture and gate are the mode.
    NoSwitch,
}

/// A harness's `mode_map`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeMap(BTreeMap<SessionMode, NativeEntry>);

/// A `mode_map` that is not the shape the catalog promises.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModeMapError {
    #[error("mode_map must be a JSON object")]
    NotAnObject,
    #[error("mode_map names {0:?}, which is not a session mode")]
    UnknownMode(String),
    #[error("mode_map entry for {0} must be an agent mode id or null")]
    BadEntry(String),
}

impl ModeMap {
    /// Parse the catalog's JSON. An absent column value (`null`) is an empty map: an agent
    /// Nasiko has no mapping for.
    pub fn from_json(value: &Value) -> Result<Self, ModeMapError> {
        let object = match value {
            Value::Null => return Ok(Self::default()),
            Value::Object(object) => object,
            _ => return Err(ModeMapError::NotAnObject),
        };
        object
            .iter()
            .map(|(key, entry)| parse_entry(key, entry))
            .collect::<Result<_, _>>()
            .map(Self)
    }

    /// The entry for `mode`, if the harness has one.
    pub fn get(&self, mode: SessionMode) -> Option<&NativeEntry> {
        self.0.get(&mode)
    }

    /// Whether Nasiko has no mapping for this agent at all.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Whether every Nasiko mode maps to a real agent mode, so the agent can always be put back
    /// where a Nasiko mode wants it. Only then may a user park it in a mode of its own.
    pub fn resets_natively(&self) -> bool {
        SessionMode::ALL
            .iter()
            .all(|mode| matches!(self.0.get(mode), Some(NativeEntry::Mode(_))))
    }

    /// The most permissive Nasiko mode mapped to `native_id`, or `None` when no mode maps to it.
    /// Several can share an id (OpenCode's `build` stands for three), and the loosest wins: an id
    /// must be assumed to allow all that any of its modes does.
    pub fn known_mode_of(&self, native_id: &str) -> Option<SessionMode> {
        self.0
            .iter()
            .filter(|(_, entry)| matches!(entry, NativeEntry::Mode(id) if id == native_id))
            .map(|(mode, _)| *mode)
            .max()
    }

    /// The Nasiko mode an agent mode counts as **against a ceiling**: [`known_mode_of`](Self::known_mode_of),
    /// or `Auto` for an id Nasiko cannot place, because an unknown mode must be assumed to allow
    /// anything. Only for deciding whether a pick is allowed; never the mode a gate enforces (see
    /// [`gate_mode_of`](Self::gate_mode_of)).
    pub fn canonical_for_native(&self, native_id: &str) -> SessionMode {
        self.known_mode_of(native_id).unwrap_or(SessionMode::Auto)
    }

    /// The Nasiko mode Nasiko's own gate enforces while the agent sits in `native_id`. The opposite
    /// reading from [`canonical_for_native`](Self::canonical_for_native): here a doubt must make the
    /// gate stricter, never looser.
    ///
    /// - An id several modes share (Claude's `default` is both `ask` and `auto_edit`) is held to the
    ///   strictest of them.
    /// - An id the map does not name is read from its keywords (TECH-2026-019 §4: `plan`/`read`,
    ///   `accept`, `bypass`, and `default` for `ask`), so `acceptEdits` gates as `auto_edit`, not as
    ///   `auto`.
    /// - An id nothing places (`dontAsk`, a typo) gates as `ask`: a person decides what no rule
    ///   covers.
    pub fn gate_mode_of(&self, native_id: &str) -> SessionMode {
        self.0
            .iter()
            .filter(|(_, entry)| matches!(entry, NativeEntry::Mode(id) if id == native_id))
            .map(|(mode, _)| *mode)
            .min()
            .or_else(|| mode_from_keywords(native_id))
            .unwrap_or(SessionMode::Ask)
    }
}

/// What an agent mode id says about itself (TECH-2026-019 §4's keyword guess), for judging a mode a
/// user picked. Never used to choose a mode to switch an agent *to* — [`guess`] does that, and
/// reaches only for the strict keywords.
fn mode_from_keywords(native_id: &str) -> Option<SessionMode> {
    let id = native_id.to_ascii_lowercase();
    let has = |words: &[&str]| words.iter().any(|word| id.contains(word));
    if has(&["plan", "read"]) {
        Some(SessionMode::Plan)
    } else if has(&["bypass"]) {
        Some(SessionMode::Auto)
    } else if has(&["accept"]) {
        Some(SessionMode::AutoEdit)
    } else if has(&["default"]) {
        Some(SessionMode::Ask)
    } else {
        None
    }
}

fn parse_entry(key: &str, entry: &Value) -> Result<(SessionMode, NativeEntry), ModeMapError> {
    let mode = key
        .parse::<SessionMode>()
        .map_err(|_| ModeMapError::UnknownMode(key.to_owned()))?;
    let entry = match entry {
        Value::Null => NativeEntry::NoSwitch,
        Value::String(id) if !id.is_empty() => NativeEntry::Mode(id.clone()),
        _ => return Err(ModeMapError::BadEntry(key.to_owned())),
    };
    Ok((mode, entry))
}

/// What to do inside the agent for a desired Nasiko mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    pub native: Native,
    /// Set when the answer is not the mode's own entry, so the user can be told.
    pub warning: Option<String>,
}

/// The agent-side action for a desired mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Native {
    /// Switch to this advertised agent mode.
    Switch(String),
    /// Leave the agent where it is.
    NoSwitch,
    /// The agent advertises nothing that maps here or to anything stricter.
    Unavailable,
}

/// Resolve `desired` against the harness's map and the modes the agent advertises.
///
/// With a map: the mode's own entry when it can be acted on, else the nearest stricter mode's.
/// Without one (an agent Nasiko has no mapping for): a conservative guess from the advertised ids.
pub fn resolve(desired: SessionMode, map: &ModeMap, advertised: &[String]) -> Resolution {
    if map.is_empty() {
        return guess(desired, advertised);
    }
    match usable(map, desired, advertised) {
        Some(native) => Resolution {
            native,
            warning: None,
        },
        None => stricter_fallback(desired, map, advertised),
    }
}

/// The entry for `mode` when it can be acted on: a switch to an id the agent advertises, or an
/// explicit no-switch. An entry naming an id the agent does not advertise cannot be.
fn usable(map: &ModeMap, mode: SessionMode, advertised: &[String]) -> Option<Native> {
    match map.get(mode)? {
        NativeEntry::NoSwitch => Some(Native::NoSwitch),
        NativeEntry::Mode(id) if advertised.contains(id) => Some(Native::Switch(id.clone())),
        NativeEntry::Mode(_) => None,
    }
}

fn stricter_fallback(desired: SessionMode, map: &ModeMap, advertised: &[String]) -> Resolution {
    for mode in desired.stricter() {
        if let Some(native) = usable(map, mode, advertised) {
            return Resolution {
                native,
                warning: Some(format!(
                    "the agent has no mode for {desired}; using the stricter {mode} instead"
                )),
            };
        }
    }
    Resolution {
        native: Native::Unavailable,
        warning: Some(format!(
            "the agent has no mode for {desired} or anything stricter; \
             relying on Nasiko's own checks"
        )),
    }
}

/// An agent with no map: pick an advertised id by keyword, for the desired mode or a stricter one,
/// never a looser one. `auto_edit` and `auto` have no keyword — an id that merely sounds permissive
/// (`bypass`, `accept`) is exactly what a guess must not reach for — so they land on `default`.
fn guess(desired: SessionMode, advertised: &[String]) -> Resolution {
    for mode in std::iter::once(desired).chain(desired.stricter()) {
        if let Some(id) = advertised_with_keyword(mode, advertised) {
            let warning = if mode == desired {
                format!("guessed the agent's mode for {desired} from its id")
            } else {
                format!(
                    "guessed the agent's mode from its id; using the stricter {mode} for {desired}"
                )
            };
            return Resolution {
                native: Native::Switch(id.clone()),
                warning: Some(warning),
            };
        }
    }
    Resolution {
        native: Native::Unavailable,
        warning: Some(format!(
            "no mode mapping for this agent and none of its modes looks like {desired} or stricter; \
             relying on Nasiko's own checks"
        )),
    }
}

fn advertised_with_keyword(mode: SessionMode, advertised: &[String]) -> Option<&String> {
    let keywords: &[&str] = match mode {
        SessionMode::Plan => &["plan", "read"],
        SessionMode::Ask => &["default"],
        SessionMode::AutoEdit | SessionMode::Auto => &[],
    };
    advertised.iter().find(|id| {
        let id = id.to_ascii_lowercase();
        keywords.iter().any(|keyword| id.contains(keyword))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(value: Value) -> ModeMap {
        ModeMap::from_json(&value).expect("test map is valid")
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    fn claude() -> ModeMap {
        map(json!({
            "plan": "plan", "ask": "default", "auto_edit": "acceptEdits", "auto": "bypassPermissions"
        }))
    }

    fn opencode() -> ModeMap {
        map(json!({ "plan": "plan", "ask": "build", "auto_edit": "auto-edit", "auto": "build" }))
    }

    fn codex() -> ModeMap {
        map(json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }))
    }

    const CLAUDE_MODES: [&str; 5] = [
        "default",
        "acceptEdits",
        "plan",
        "dontAsk",
        "bypassPermissions",
    ];

    fn switch(id: &str) -> Native {
        Native::Switch(id.to_owned())
    }

    #[test]
    fn a_map_parses_ids_and_explicit_nulls() {
        let parsed = map(json!({ "plan": "plan", "ask": null }));
        assert_eq!(
            parsed.get(SessionMode::Plan),
            Some(&NativeEntry::Mode("plan".to_owned()))
        );
        assert_eq!(parsed.get(SessionMode::Ask), Some(&NativeEntry::NoSwitch));
        assert_eq!(parsed.get(SessionMode::Auto), None);
    }

    #[test]
    fn a_null_column_or_empty_object_is_an_empty_map() {
        assert!(ModeMap::from_json(&Value::Null).unwrap().is_empty());
        assert!(map(json!({})).is_empty());
    }

    #[test]
    fn a_malformed_map_is_a_typed_error() {
        let parse = |value| ModeMap::from_json(&value);
        assert_eq!(parse(json!([1])), Err(ModeMapError::NotAnObject));
        assert_eq!(
            parse(json!({ "bypass": "x" })),
            Err(ModeMapError::UnknownMode("bypass".to_owned()))
        );
        assert_eq!(
            parse(json!({ "plan": 3 })),
            Err(ModeMapError::BadEntry("plan".to_owned()))
        );
        assert_eq!(
            parse(json!({ "ask": "" })),
            Err(ModeMapError::BadEntry("ask".to_owned()))
        );
    }

    #[test]
    fn an_entry_the_agent_advertises_resolves_exactly_with_no_warning() {
        let resolved = resolve(SessionMode::Auto, &claude(), &ids(&CLAUDE_MODES));
        assert_eq!(resolved.native, switch("bypassPermissions"));
        assert_eq!(resolved.warning, None);
        assert_eq!(
            resolve(SessionMode::Plan, &claude(), &ids(&CLAUDE_MODES)).native,
            switch("plan")
        );
    }

    #[test]
    fn an_unadvertised_entry_falls_back_to_the_nearest_stricter_mode() {
        // A root image does not advertise bypassPermissions: auto must not reach for anything
        // looser, and says what it used instead.
        let advertised = ids(&["default", "acceptEdits", "plan", "dontAsk"]);
        let resolved = resolve(SessionMode::Auto, &claude(), &advertised);
        assert_eq!(resolved.native, switch("acceptEdits"));
        let warning = resolved.warning.expect("a fallback warns");
        assert!(
            warning.contains("auto") && warning.contains("auto_edit"),
            "{warning}"
        );
    }

    #[test]
    fn an_explicit_null_means_no_switch_for_every_mode() {
        for mode in SessionMode::ALL {
            let resolved = resolve(mode, &codex(), &ids(&["read-only", "auto", "full-access"]));
            assert_eq!(resolved.native, Native::NoSwitch, "{mode}");
            assert_eq!(resolved.warning, None);
        }
    }

    #[test]
    fn an_absent_entry_uses_the_nearest_stricter_entry() {
        let partial = map(json!({ "plan": "plan" }));
        let resolved = resolve(SessionMode::Ask, &partial, &ids(&["plan", "build"]));
        assert_eq!(resolved.native, switch("plan"));
        assert!(resolved.warning.is_some());
    }

    #[test]
    fn nothing_usable_is_unavailable_and_warns() {
        let resolved = resolve(SessionMode::Plan, &claude(), &ids(&["something-else"]));
        assert_eq!(resolved.native, Native::Unavailable);
        assert!(resolved.warning.is_some());
        let none_advertised = resolve(SessionMode::Auto, &claude(), &[]);
        assert_eq!(none_advertised.native, Native::Unavailable);
    }

    #[test]
    fn opencode_maps_ask_and_auto_onto_build_and_auto_edit_onto_its_own_agent() {
        let advertised = ids(&["build", "plan", "auto-edit"]);
        for mode in [SessionMode::Ask, SessionMode::Auto] {
            assert_eq!(
                resolve(mode, &opencode(), &advertised).native,
                switch("build")
            );
        }
        let auto_edit = resolve(SessionMode::AutoEdit, &opencode(), &advertised);
        assert_eq!(auto_edit.native, switch("auto-edit"));
        assert_eq!(auto_edit.warning, None);
        assert_eq!(
            resolve(SessionMode::Plan, &opencode(), &advertised).native,
            switch("plan")
        );
    }

    #[test]
    fn opencode_without_the_auto_edit_agent_falls_back_to_build_and_says_so() {
        // A sandbox started before the posture defined `auto-edit` does not advertise it.
        let resolved = resolve(SessionMode::AutoEdit, &opencode(), &ids(&["build", "plan"]));
        assert_eq!(resolved.native, switch("build"));
        assert!(resolved.warning.is_some());
    }

    #[test]
    fn an_unmapped_agent_is_guessed_conservatively_from_ids() {
        let none = ModeMap::default();
        let advertised = ids(&["read-only", "build", "Default"]);
        assert_eq!(
            resolve(SessionMode::Plan, &none, &advertised).native,
            switch("read-only")
        );
        assert_eq!(
            resolve(SessionMode::Ask, &none, &advertised).native,
            switch("Default")
        );
    }

    #[test]
    fn a_guess_never_reaches_for_a_permissive_sounding_id() {
        let none = ModeMap::default();
        let advertised = ids(&["bypassPermissions", "acceptEdits", "default"]);
        for mode in [SessionMode::AutoEdit, SessionMode::Auto] {
            let resolved = resolve(mode, &none, &advertised);
            assert_eq!(resolved.native, switch("default"), "{mode}");
            assert!(resolved.warning.is_some());
        }
        let only_permissive = ids(&["bypassPermissions", "acceptEdits"]);
        assert_eq!(
            resolve(SessionMode::Auto, &none, &only_permissive).native,
            Native::Unavailable
        );
    }

    #[test]
    fn an_id_shared_by_several_modes_counts_as_the_loosest() {
        assert_eq!(opencode().known_mode_of("build"), Some(SessionMode::Auto));
        assert_eq!(
            opencode().known_mode_of("auto-edit"),
            Some(SessionMode::AutoEdit)
        );
        assert_eq!(claude().known_mode_of("default"), Some(SessionMode::Ask));
        assert_eq!(claude().known_mode_of("plan"), Some(SessionMode::Plan));
    }

    #[test]
    fn an_id_nasiko_cannot_place_counts_as_auto() {
        assert_eq!(claude().known_mode_of("dontAsk"), None);
        assert_eq!(claude().canonical_for_native("dontAsk"), SessionMode::Auto);
        assert_eq!(codex().canonical_for_native("read-only"), SessionMode::Auto);
        assert_eq!(claude().canonical_for_native("plan"), SessionMode::Plan);
    }

    #[test]
    fn the_gate_holds_a_shared_id_to_its_strictest_mode() {
        assert_eq!(claude().gate_mode_of("default"), SessionMode::Ask);
        assert_eq!(opencode().gate_mode_of("build"), SessionMode::Ask);
        assert_eq!(opencode().gate_mode_of("auto-edit"), SessionMode::AutoEdit);
        assert_eq!(claude().gate_mode_of("plan"), SessionMode::Plan);
        assert_eq!(
            claude().gate_mode_of("bypassPermissions"),
            SessionMode::Auto
        );
    }

    #[test]
    fn the_gate_reads_an_unmapped_id_by_its_keywords_and_asks_when_none_fit() {
        let claude = claude();
        assert_eq!(claude.gate_mode_of("acceptEdits"), SessionMode::AutoEdit);
        assert_eq!(claude.gate_mode_of("read-only"), SessionMode::Plan);
        assert_eq!(
            ModeMap::default().gate_mode_of("bypassPermissions"),
            SessionMode::Auto
        );
        for unknown in ["dontAsk", "acceptEdtis-typo", "full-access", "x"] {
            let gated = claude.gate_mode_of(unknown);
            assert!(gated <= SessionMode::AutoEdit, "{unknown}: {gated}");
        }
        assert_eq!(claude.gate_mode_of("dontAsk"), SessionMode::Ask);
        assert_eq!(claude.gate_mode_of("x"), SessionMode::Ask);
    }

    #[test]
    fn the_gate_never_reads_an_id_looser_than_the_ceiling_does() {
        for id in CLAUDE_MODES.iter().chain(&["build", "x", "read"]) {
            for map in [claude(), opencode(), codex(), ModeMap::default()] {
                assert!(
                    map.gate_mode_of(id) <= map.canonical_for_native(id),
                    "{id} in {map:?}"
                );
            }
        }
    }

    #[test]
    fn only_a_complete_map_of_real_ids_resets_natively() {
        assert!(claude().resets_natively());
        assert!(opencode().resets_natively());
        assert!(!codex().resets_natively());
        assert!(!map(json!({ "plan": "plan" })).resets_natively());
        assert!(!ModeMap::default().resets_natively());
    }
}
