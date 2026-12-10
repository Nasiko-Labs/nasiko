//! A harness's mode map: which of the agent's own modes stands for each Nasiko level, built from the
//! harness's table of modes ([`HarnessModes::mode_map`](super::harness_modes::HarnessModes::mode_map)).
//! An entry is one of three things:
//! - an agent mode id: switch the agent to it;
//! - no switch: the agent's spawn posture plus Nasiko's own gate already implement the level, and
//!   switching natively would only loosen it (a native mode that bundles its own approval policy);
//! - absent: the harness has no mode at that level, which falls back to a stricter one rather than
//!   guessing.
//!
//! Nothing here ever lands on a *more* permissive mode than asked for. A mode an agent cannot be
//! put in resolves to the nearest stricter one the agent has, and says so.

use std::collections::BTreeMap;

use nasiko_types::session_mode::SessionMode;

/// What one Nasiko mode becomes inside the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeEntry {
    /// Switch the agent to this mode id.
    Mode(String),
    /// Leave the agent where it is; posture and gate are the mode.
    NoSwitch,
}

/// A harness's mode map.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ModeMap(BTreeMap<SessionMode, NativeEntry>);

impl FromIterator<(SessionMode, NativeEntry)> for ModeMap {
    fn from_iter<I: IntoIterator<Item = (SessionMode, NativeEntry)>>(entries: I) -> Self {
        Self(entries.into_iter().collect())
    }
}

impl ModeMap {
    /// The entry for `mode`, if the harness has one.
    pub fn get(&self, mode: SessionMode) -> Option<&NativeEntry> {
        self.0.get(&mode)
    }

    /// Whether Nasiko has no mapping for this agent at all.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The most permissive Nasiko mode mapped to `native_id`, or `None` when no mode maps to it.
    /// Several can share an id (Claude Code's `acceptEdits` stands for two), and the loosest wins:
    /// an id must be assumed to allow all that any of its modes does.
    pub fn known_mode_of(&self, native_id: &str) -> Option<SessionMode> {
        self.0
            .iter()
            .filter(|(_, entry)| matches!(entry, NativeEntry::Mode(id) if id == native_id))
            .map(|(mode, _)| *mode)
            .max()
    }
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

/// Maps written as JSON objects (`{"plan": "plan", "ask": null}`: an id switches, `null` does not,
/// a missing level is absent), for tests of what reads a map.
#[cfg(test)]
pub(crate) fn test_map(value: serde_json::Value) -> ModeMap {
    let object = value.as_object().expect("a test map is an object");
    object
        .iter()
        .map(|(level, entry)| {
            let level = level.parse().expect("a test map names levels");
            let entry = match entry.as_str() {
                Some(id) => NativeEntry::Mode(id.to_owned()),
                None => NativeEntry::NoSwitch,
            };
            (level, entry)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::modes::harness_modes::HarnessModes;
    use crate::coding::proxy::CodingAgentKind;
    use serde_json::json;

    fn map(value: serde_json::Value) -> ModeMap {
        test_map(value)
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|id| (*id).to_owned()).collect()
    }

    /// Claude Code's map: Bypass permissions keeps it in `acceptEdits`.
    fn claude() -> ModeMap {
        HarnessModes::of(CodingAgentKind::ClaudeCode).mode_map()
    }

    /// One id standing for two levels (`build` for ask and auto), as OpenCode's catalog map had it.
    fn shared_build() -> ModeMap {
        map(json!({ "plan": "plan", "ask": "build", "auto_edit": "auto-edit", "auto": "build" }))
    }

    /// A harness whose posture and gate are every mode: it is never switched.
    fn no_switch() -> ModeMap {
        map(json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }))
    }

    /// What Claude Code's adapter advertises under the image's managed settings.
    const CLAUDE_MODES: [&str; 3] = ["default", "acceptEdits", "plan"];

    fn switch(id: &str) -> Native {
        Native::Switch(id.to_owned())
    }

    #[test]
    fn a_map_holds_ids_and_no_switches_and_leaves_the_rest_absent() {
        let built = map(json!({ "plan": "plan", "ask": null }));
        assert_eq!(
            built.get(SessionMode::Plan),
            Some(&NativeEntry::Mode("plan".to_owned()))
        );
        assert_eq!(built.get(SessionMode::Ask), Some(&NativeEntry::NoSwitch));
        assert_eq!(built.get(SessionMode::Auto), None);
        assert!(ModeMap::default().is_empty());
    }

    #[test]
    fn an_entry_the_agent_advertises_resolves_exactly_with_no_warning() {
        let resolved = resolve(SessionMode::Auto, &claude(), &ids(&CLAUDE_MODES));
        assert_eq!(resolved.native, switch("acceptEdits"));
        assert_eq!(resolved.warning, None);
        assert_eq!(
            resolve(SessionMode::Plan, &claude(), &ids(&CLAUDE_MODES)).native,
            switch("plan")
        );
    }

    #[test]
    fn an_unadvertised_entry_falls_back_to_the_nearest_stricter_mode() {
        // An adapter that does not advertise acceptEdits: auto (and auto_edit, which shares it)
        // must not reach for anything looser, and says what it used instead.
        let advertised = ids(&["default", "plan"]);
        let resolved = resolve(SessionMode::Auto, &claude(), &advertised);
        assert_eq!(resolved.native, switch("default"));
        let warning = resolved.warning.expect("a fallback warns");
        assert!(
            warning.contains("auto") && warning.contains("stricter ask"),
            "{warning}"
        );
    }

    #[test]
    fn an_explicit_null_means_no_switch_for_every_mode() {
        for mode in SessionMode::ALL {
            let resolved = resolve(mode, &no_switch(), &ids(&["read-only", "auto"]));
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
    fn levels_sharing_an_id_switch_to_it_and_another_level_to_its_own() {
        let advertised = ids(&["build", "plan", "auto-edit"]);
        for mode in [SessionMode::Ask, SessionMode::Auto] {
            assert_eq!(
                resolve(mode, &shared_build(), &advertised).native,
                switch("build")
            );
        }
        let auto_edit = resolve(SessionMode::AutoEdit, &shared_build(), &advertised);
        assert_eq!(auto_edit.native, switch("auto-edit"));
        assert_eq!(auto_edit.warning, None);
        assert_eq!(
            resolve(SessionMode::Plan, &shared_build(), &advertised).native,
            switch("plan")
        );
    }

    #[test]
    fn an_unadvertised_agent_mode_falls_back_to_the_stricter_levels_and_says_so() {
        // A sandbox started before the posture defined `auto-edit` does not advertise it.
        let resolved = resolve(
            SessionMode::AutoEdit,
            &shared_build(),
            &ids(&["build", "plan"]),
        );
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
        assert_eq!(
            shared_build().known_mode_of("build"),
            Some(SessionMode::Auto)
        );
        assert_eq!(
            shared_build().known_mode_of("auto-edit"),
            Some(SessionMode::AutoEdit)
        );
        assert_eq!(
            claude().known_mode_of("acceptEdits"),
            Some(SessionMode::Auto)
        );
        assert_eq!(claude().known_mode_of("default"), Some(SessionMode::Ask));
        assert_eq!(claude().known_mode_of("plan"), Some(SessionMode::Plan));
        assert_eq!(claude().known_mode_of("dontAsk"), None);
    }
}
