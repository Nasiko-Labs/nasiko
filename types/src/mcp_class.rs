//! How dangerous an MCP tool is, from what its server says about it.
//!
//! A tool call through the MCP gateway reaches a coding agent's permission prompt as ACP kind
//! `other`, which says nothing about what the tool does. The server describes each tool with MCP
//! `ToolAnnotations` hints (spec 2025-06-18), and the spec tells clients to treat them as untrusted
//! unless the server is. [`classify`] turns those hints, a per-server trust flag and an
//! administrator's override into one of three classes; the class then stands in for an ACP kind
//! ([`Action::from`]): a `Read` is a read, a `Write` an edit, a `Destructive` a delete.
//!
//! The function fails toward the dangerous end on purpose. A hint left out is not a hint, a hint of
//! the wrong type is left out, and an untrusted server's hints are not read at all: the only way to
//! a class below `Destructive` is a trusted server (or an administrator) saying so explicitly.
//! Notably the spec's *defaults* are not applied: the spec reads a tool with only
//! `destructiveHint: false` as a write, and this reads it as destructive.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session_mode::Action;

/// What a tool does to the world, as far as a session mode cares.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpClass {
    /// Changes nothing.
    Read,
    /// Changes something, only by adding to it.
    Write,
    /// May change or remove what is there, or nothing is known about it.
    Destructive,
}

impl McpClass {
    /// The wire and storage name (`read`, `write`, `destructive`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Destructive => "destructive",
        }
    }
}

impl fmt::Display for McpClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A string that names no tool class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownMcpClass(pub String);

impl fmt::Display for UnknownMcpClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown tool class {:?}; expected read, write or destructive",
            self.0
        )
    }
}

impl std::error::Error for UnknownMcpClass {}

impl FromStr for McpClass {
    type Err = UnknownMcpClass;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        [Self::Read, Self::Write, Self::Destructive]
            .into_iter()
            .find(|class| class.as_str() == value)
            .ok_or_else(|| UnknownMcpClass(value.to_owned()))
    }
}

impl From<McpClass> for Action {
    fn from(class: McpClass) -> Self {
        match class {
            McpClass::Read => Self::McpRead,
            McpClass::Write => Self::McpWrite,
            McpClass::Destructive => Self::McpDestructive,
        }
    }
}

/// The three `ToolAnnotations` hints a class is decided from. `None` is "the server did not say":
/// absent, or present with a value that is not a boolean.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ToolHints {
    /// `readOnlyHint`: the tool does not modify its environment.
    pub read_only: Option<bool>,
    /// `destructiveHint`: the tool may update its environment destructively (meaningful only when
    /// the tool is not read-only).
    pub destructive: Option<bool>,
    /// `openWorldHint`: the tool may reach external entities (the web, another service).
    pub open_world: Option<bool>,
}

impl ToolHints {
    /// The hints in a tool's `annotations` object. Anything that is not an object, and any hint that
    /// is not a boolean, reads as "did not say".
    pub fn from_annotations(annotations: &Value) -> Self {
        let hint = |key: &str| annotations.get(key).and_then(Value::as_bool);
        Self {
            read_only: hint("readOnlyHint"),
            destructive: hint("destructiveHint"),
            open_world: hint("openWorldHint"),
        }
    }
}

/// A tool's class, and whether it may reach outside the platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolClass {
    pub class: McpClass,
    /// Whether to show a network badge: the tool may reach external entities. True unless a trusted
    /// server said `openWorldHint: false`, so a server that says nothing, or is not trusted, is
    /// shown as external.
    pub external: bool,
}

/// Classify a tool. The first rule that applies wins:
///
/// 1. an administrator's override for this `(server, tool)`;
/// 2. an untrusted server: `Destructive`, its hints ignored;
/// 3. `readOnlyHint: true`: `Read`;
/// 4. `readOnlyHint: false` and `destructiveHint: false`, both said outright: `Write`;
/// 5. anything else, including no annotations at all: `Destructive`.
pub fn classify(hints: &ToolHints, trusted: bool, class_override: Option<McpClass>) -> ToolClass {
    ToolClass {
        class: class_override.unwrap_or_else(|| class_from_hints(hints, trusted)),
        external: !trusted || hints.open_world != Some(false),
    }
}

fn class_from_hints(hints: &ToolHints, trusted: bool) -> McpClass {
    if !trusted {
        return McpClass::Destructive;
    }
    match (hints.read_only, hints.destructive) {
        (Some(true), _) => McpClass::Read,
        (Some(false), Some(false)) => McpClass::Write,
        _ => McpClass::Destructive,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_mode::{PathScope, SessionMode, Verdict, decide};
    use serde_json::json;

    fn hints(read_only: Option<bool>, destructive: Option<bool>) -> ToolHints {
        ToolHints {
            read_only,
            destructive,
            open_world: None,
        }
    }

    fn class_of(hints: ToolHints, trusted: bool) -> McpClass {
        classify(&hints, trusted, None).class
    }

    #[test]
    fn a_trusted_read_only_tool_is_a_read_whatever_else_it_says() {
        assert_eq!(class_of(hints(Some(true), None), true), McpClass::Read);
        assert_eq!(
            class_of(hints(Some(true), Some(true)), true),
            McpClass::Read
        );
        assert_eq!(
            class_of(hints(Some(true), Some(false)), true),
            McpClass::Read
        );
    }

    #[test]
    fn a_trusted_tool_that_says_it_only_adds_is_a_write() {
        assert_eq!(
            class_of(hints(Some(false), Some(false)), true),
            McpClass::Write
        );
    }

    #[test]
    fn a_trusted_tool_that_may_destroy_is_destructive() {
        assert_eq!(
            class_of(hints(Some(false), Some(true)), true),
            McpClass::Destructive
        );
        assert_eq!(
            class_of(hints(None, Some(true)), true),
            McpClass::Destructive
        );
    }

    #[test]
    fn no_annotations_is_destructive() {
        assert_eq!(class_of(ToolHints::default(), true), McpClass::Destructive);
        assert_eq!(
            class_of(ToolHints::from_annotations(&Value::Null), true),
            McpClass::Destructive
        );
    }

    #[test]
    fn a_hint_left_out_is_not_a_hint() {
        // The spec defaults `destructiveHint` to true, so this is destructive under it too...
        assert_eq!(
            class_of(hints(Some(false), None), true),
            McpClass::Destructive
        );
        // ...but the spec reads this as a write (`readOnlyHint` defaults to false): not taken here.
        assert_eq!(
            class_of(hints(None, Some(false)), true),
            McpClass::Destructive
        );
    }

    #[test]
    fn an_untrusted_server_is_destructive_and_its_hints_are_not_read() {
        for read_only in [Some(true), Some(false), None] {
            for destructive in [Some(true), Some(false), None] {
                assert_eq!(
                    class_of(hints(read_only, destructive), false),
                    McpClass::Destructive,
                    "readOnlyHint {read_only:?}, destructiveHint {destructive:?}"
                );
            }
        }
    }

    #[test]
    fn an_override_wins_over_trust_and_hints_alike() {
        let read_only = hints(Some(true), None);
        for class in [McpClass::Read, McpClass::Write, McpClass::Destructive] {
            assert_eq!(classify(&read_only, true, Some(class)).class, class);
            assert_eq!(classify(&read_only, false, Some(class)).class, class);
            assert_eq!(
                classify(&ToolHints::default(), false, Some(class)).class,
                class
            );
        }
    }

    #[test]
    fn external_unless_a_trusted_server_says_the_world_is_closed() {
        let open = |open_world| ToolHints {
            open_world,
            ..ToolHints::default()
        };
        assert!(classify(&open(Some(true)), true, None).external);
        assert!(classify(&open(None), true, None).external);
        assert!(!classify(&open(Some(false)), true, None).external);
        // An untrusted server's claim of a closed world is not believed.
        assert!(classify(&open(Some(false)), false, None).external);
        // An override changes the class, not whether the tool reaches out.
        assert!(!classify(&open(Some(false)), true, Some(McpClass::Read)).external);
    }

    #[test]
    fn hints_are_read_from_an_annotations_object() {
        let annotations = json!({
            "title": "Search issues",
            "readOnlyHint": true,
            "destructiveHint": false,
            "idempotentHint": true,
            "openWorldHint": false,
        });
        assert_eq!(
            ToolHints::from_annotations(&annotations),
            ToolHints {
                read_only: Some(true),
                destructive: Some(false),
                open_world: Some(false),
            }
        );
    }

    #[test]
    fn a_hint_that_is_not_a_boolean_is_not_a_hint() {
        let annotations =
            json!({ "readOnlyHint": "true", "destructiveHint": 0, "openWorldHint": null });
        assert_eq!(
            ToolHints::from_annotations(&annotations),
            ToolHints::default()
        );
        assert_eq!(
            ToolHints::from_annotations(&json!([true])),
            ToolHints::default()
        );
        assert_eq!(
            ToolHints::from_annotations(&json!("readOnlyHint")),
            ToolHints::default()
        );
    }

    #[test]
    fn a_class_stands_in_for_the_matching_action() {
        assert_eq!(Action::from(McpClass::Read), Action::McpRead);
        assert_eq!(Action::from(McpClass::Write), Action::McpWrite);
        assert_eq!(Action::from(McpClass::Destructive), Action::McpDestructive);
    }

    #[test]
    fn the_class_names_round_trip_and_unknown_ones_are_refused() {
        for class in [McpClass::Read, McpClass::Write, McpClass::Destructive] {
            assert_eq!(class.as_str().parse::<McpClass>(), Ok(class));
            assert_eq!(class.to_string(), class.as_str());
            assert_eq!(serde_json::to_value(class).unwrap(), json!(class.as_str()));
        }
        assert_eq!(
            "dangerous".parse::<McpClass>(),
            Err(UnknownMcpClass("dangerous".to_owned()))
        );
    }

    /// The class meets the mode policy as TRD §6 says: below `auto` a destructive tool is never
    /// let through unasked, a write waits for `auto_edit`, and `plan` refuses everything that changes.
    #[test]
    fn what_each_class_gets_in_each_mode() {
        use Verdict::{Allow, Ask, Deny};
        let verdicts = |class: McpClass| {
            SessionMode::ALL.map(|mode| decide(mode, Action::from(class), PathScope::NoPaths))
        };
        assert_eq!(verdicts(McpClass::Read), [Allow, Allow, Allow, Allow]);
        assert_eq!(verdicts(McpClass::Write), [Deny, Ask, Allow, Allow]);
        assert_eq!(verdicts(McpClass::Destructive), [Deny, Ask, Ask, Allow]);
    }

    /// Only a trusted server can earn `Write`, so only a trusted server's tools are ever let through
    /// unasked by `auto_edit`: an untrusted one's writes arrive as `Destructive` and ask.
    #[test]
    fn an_untrusted_servers_write_still_asks_in_auto_edit() {
        let said_write = hints(Some(false), Some(false));
        let class = classify(&said_write, false, None).class;
        assert_eq!(
            decide(
                SessionMode::AutoEdit,
                Action::from(class),
                PathScope::NoPaths
            ),
            Verdict::Ask
        );
    }
}
