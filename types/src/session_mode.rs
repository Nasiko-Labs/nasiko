//! The four session modes, and the one policy that says what each lets an agent do.
//!
//! A coding harness session runs in one canonical mode whichever agent drives it, so a user learns
//! four words instead of three agents' vocabularies. The modes form a ladder from the least an agent
//! may do on its own to the most (`Plan < Ask < AutoEdit < Auto`): an administrator's ceiling is a
//! rung, and "stricter" always means "lower".
//!
//! [`decide`] is the single definition of what each rung permits. Everything that enforces a mode —
//! the gate on an agent's permission requests, the MCP gateway — calls it instead of restating the
//! table, so they cannot disagree.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Prefix of a selection that names one of the agent's own modes (`agent:acceptEdits`).
const AGENT_MODE_PREFIX: &str = "agent:";

/// A session's mode, ordered by how much the agent may do without asking a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    /// Read and search only; anything that changes state is refused.
    Plan,
    /// Every change, command and fetch waits for a person's approval.
    Ask,
    /// File changes inside the workspace go ahead; commands and fetches still ask.
    AutoEdit,
    /// Nothing is asked of a person; the sandbox and administrator policy are the limits.
    Auto,
}

impl SessionMode {
    /// Every mode, strictest first.
    pub const ALL: [SessionMode; 4] = [Self::Plan, Self::Ask, Self::AutoEdit, Self::Auto];

    /// The wire and storage name (`plan`, `ask`, `auto_edit`, `auto`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plan => "plan",
            Self::Ask => "ask",
            Self::AutoEdit => "auto_edit",
            Self::Auto => "auto",
        }
    }

    /// The modes below this one, nearest first: where to fall back when a mode cannot be applied.
    pub fn stricter(self) -> impl Iterator<Item = SessionMode> {
        Self::ALL.into_iter().rev().filter(move |mode| *mode < self)
    }
}

impl fmt::Display for SessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A string that names no session mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownSessionMode(pub String);

impl fmt::Display for UnknownSessionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown session mode {:?}; expected plan, ask, auto_edit, auto or {AGENT_MODE_PREFIX}<id>",
            self.0
        )
    }
}

impl std::error::Error for UnknownSessionMode {}

impl FromStr for SessionMode {
    type Err = UnknownSessionMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|mode| mode.as_str() == value)
            .ok_or_else(|| UnknownSessionMode(value.to_owned()))
    }
}

/// What a caller asks for when it picks a mode: one of the four, or one of the agent's own.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum ModeSelection {
    /// A canonical mode.
    Canonical(SessionMode),
    /// The id of a mode the agent advertises itself (`agent:<id>`).
    Agent(String),
}

impl FromStr for ModeSelection {
    type Err = UnknownSessionMode;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.strip_prefix(AGENT_MODE_PREFIX) {
            Some(id) if !id.is_empty() => Ok(Self::Agent(id.to_owned())),
            Some(_) => Err(UnknownSessionMode(value.to_owned())),
            None => value.parse().map(Self::Canonical),
        }
    }
}

impl fmt::Display for ModeSelection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Canonical(mode) => f.write_str(mode.as_str()),
            Self::Agent(id) => write!(f, "{AGENT_MODE_PREFIX}{id}"),
        }
    }
}

impl TryFrom<String> for ModeSelection {
    type Error = UnknownSessionMode;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        value.parse()
    }
}

impl From<ModeSelection> for String {
    fn from(selection: ModeSelection) -> Self {
        selection.to_string()
    }
}

/// What a tool call does, as far as a mode cares. The first ten mirror ACP's tool kinds; the MCP
/// three come from classifying a gateway tool by its annotations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Action {
    Read,
    Search,
    Think,
    Fetch,
    Edit,
    Delete,
    Move,
    Execute,
    SwitchMode,
    /// A tool whose kind the agent did not say, or that no rule names. Never silently allowed.
    Other,
    McpRead,
    McpWrite,
    McpDestructive,
}

impl Action {
    /// The name shown to people and carried in events (`edit`, `execute`, `mcp_write`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Search => "search",
            Self::Think => "think",
            Self::Fetch => "fetch",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Execute => "execute",
            Self::SwitchMode => "switch_mode",
            Self::Other => "other",
            Self::McpRead => "mcp_read",
            Self::McpWrite => "mcp_write",
            Self::McpDestructive => "mcp_destructive",
        }
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Where the paths a call touches sit relative to the session's workspace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathScope {
    /// Every path is inside the workspace.
    Within,
    /// At least one path is outside it, or the workspace is not yet known.
    Outside,
    /// The call named no path, so there is nothing to check; for a mutation that is unknown.
    NoPaths,
}

/// What to do with a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Verdict {
    /// Let it run without asking.
    Allow,
    /// Ask a person first.
    Ask,
    /// Refuse it.
    Deny,
}

/// What `mode` does with `action`, given where its paths sit.
///
/// Reads are always allowed; `plan` refuses every change and command; `ask` puts a person in front
/// of everything that changes or fetches; `auto_edit` lets file changes through only when they stay
/// inside the workspace (a change with no named path is unknown, so it asks); `auto` allows all.
/// A tool the agent did not classify asks everywhere below `auto`, including in `plan`: a person
/// decides what no rule covers.
pub fn decide(mode: SessionMode, action: Action, scope: PathScope) -> Verdict {
    use Verdict::{Allow, Ask, Deny};
    match action {
        Action::Read | Action::Search | Action::Think | Action::McpRead => Allow,
        Action::Fetch => by_mode(mode, [Allow, Ask, Ask, Allow]),
        Action::Edit | Action::Delete | Action::Move => mutation(mode, scope),
        Action::Execute | Action::McpDestructive => by_mode(mode, [Deny, Ask, Ask, Allow]),
        Action::McpWrite => by_mode(mode, [Deny, Ask, Allow, Allow]),
        Action::SwitchMode | Action::Other => by_mode(mode, [Ask, Ask, Ask, Allow]),
    }
}

/// A file change: `auto_edit` is the only mode whose answer depends on where the path is.
fn mutation(mode: SessionMode, scope: PathScope) -> Verdict {
    match (mode, scope) {
        (SessionMode::AutoEdit, PathScope::Within) => Verdict::Allow,
        _ => by_mode(
            mode,
            [Verdict::Deny, Verdict::Ask, Verdict::Ask, Verdict::Allow],
        ),
    }
}

/// Pick the verdict for `mode` from one per mode, strictest first.
fn by_mode(mode: SessionMode, [plan, ask, auto_edit, auto]: [Verdict; 4]) -> Verdict {
    match mode {
        SessionMode::Plan => plan,
        SessionMode::Ask => ask,
        SessionMode::AutoEdit => auto_edit,
        SessionMode::Auto => auto,
    }
}

/// The highest mode a session may use: the agent's configured maximum when an administrator set
/// one, else `unset`, the default the caller derives from the agent's own settings.
///
/// The default is the caller's, not `auto`: "auto off by default" means no session may be picked
/// into more freedom than the agent's own configuration already gives it, so an agent that makes a
/// person approve every tool call cannot be switched to `auto` by whoever owns the session.
pub fn ceiling_for(max: Option<SessionMode>, unset: SessionMode) -> SessionMode {
    max.unwrap_or(unset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Action::*;
    use Verdict::{Allow, Ask, Deny};

    /// One row per action whose verdict does not depend on paths: `[plan, ask, auto_edit, auto]`.
    const PATH_INDEPENDENT: [(Action, [Verdict; 4]); 10] = [
        (Read, [Allow, Allow, Allow, Allow]),
        (Search, [Allow, Allow, Allow, Allow]),
        (Think, [Allow, Allow, Allow, Allow]),
        (McpRead, [Allow, Allow, Allow, Allow]),
        (Fetch, [Allow, Ask, Ask, Allow]),
        (Execute, [Deny, Ask, Ask, Allow]),
        (McpWrite, [Deny, Ask, Allow, Allow]),
        (McpDestructive, [Deny, Ask, Ask, Allow]),
        (SwitchMode, [Ask, Ask, Ask, Allow]),
        (Other, [Ask, Ask, Ask, Allow]),
    ];

    const ALL_SCOPES: [PathScope; 3] = [PathScope::Within, PathScope::Outside, PathScope::NoPaths];

    const ALL_ACTIONS: [Action; 13] = [
        Read,
        Search,
        Think,
        Fetch,
        Edit,
        Delete,
        Move,
        Execute,
        SwitchMode,
        Other,
        McpRead,
        McpWrite,
        McpDestructive,
    ];

    #[test]
    fn every_action_has_a_distinct_snake_case_name() {
        let names: Vec<_> = ALL_ACTIONS.iter().map(|action| action.as_str()).collect();
        let mut unique = names.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), ALL_ACTIONS.len(), "{names:?}");
        assert!(
            names
                .iter()
                .all(|name| { name.chars().all(|c| c.is_ascii_lowercase() || c == '_') })
        );
        assert_eq!(Edit.to_string(), "edit");
        assert_eq!(McpDestructive.to_string(), "mcp_destructive");
    }

    #[test]
    fn modes_are_ordered_strictest_first() {
        assert!(SessionMode::ALL.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn stricter_lists_lower_modes_nearest_first() {
        let below = |mode: SessionMode| mode.stricter().collect::<Vec<_>>();
        assert_eq!(
            below(SessionMode::Auto),
            [SessionMode::AutoEdit, SessionMode::Ask, SessionMode::Plan]
        );
        assert_eq!(below(SessionMode::Ask), [SessionMode::Plan]);
        assert!(below(SessionMode::Plan).is_empty());
    }

    #[test]
    fn every_path_independent_action_matches_its_row_in_every_scope() {
        for (action, expected) in PATH_INDEPENDENT {
            for scope in ALL_SCOPES {
                let got = SessionMode::ALL.map(|mode| decide(mode, action, scope));
                assert_eq!(got, expected, "{action:?} in {scope:?}");
            }
        }
    }

    #[test]
    fn file_changes_depend_on_scope_only_in_auto_edit() {
        for action in [Edit, Delete, Move] {
            let verdicts = |scope| SessionMode::ALL.map(|mode| decide(mode, action, scope));
            assert_eq!(verdicts(PathScope::Within), [Deny, Ask, Allow, Allow]);
            assert_eq!(verdicts(PathScope::Outside), [Deny, Ask, Ask, Allow]);
            assert_eq!(verdicts(PathScope::NoPaths), [Deny, Ask, Ask, Allow]);
        }
    }

    #[test]
    fn plan_never_allows_a_change_a_command_or_an_mcp_write() {
        for action in [Edit, Delete, Move, Execute, McpWrite, McpDestructive] {
            for scope in ALL_SCOPES {
                assert_eq!(decide(SessionMode::Plan, action, scope), Deny, "{action:?}");
            }
        }
    }

    #[test]
    fn auto_allows_everything() {
        for action in ALL_ACTIONS {
            for scope in ALL_SCOPES {
                assert_eq!(
                    decide(SessionMode::Auto, action, scope),
                    Allow,
                    "{action:?}"
                );
            }
        }
    }

    #[test]
    fn only_plan_ever_denies() {
        // `plan` refuses what a person could approve in any other mode, so a refusal outside it
        // would be a policy no one can lift by approving.
        for action in ALL_ACTIONS {
            for scope in ALL_SCOPES {
                for mode in [SessionMode::Ask, SessionMode::AutoEdit, SessionMode::Auto] {
                    assert_ne!(decide(mode, action, scope), Deny, "{mode:?} {action:?}");
                }
            }
        }
    }

    #[test]
    fn mode_names_round_trip() {
        for mode in SessionMode::ALL {
            assert_eq!(mode.as_str().parse::<SessionMode>(), Ok(mode));
            assert_eq!(mode.to_string(), mode.as_str());
        }
        assert_eq!(
            "auto_edit".parse::<SessionMode>(),
            Ok(SessionMode::AutoEdit)
        );
    }

    #[test]
    fn unknown_names_are_rejected_with_the_offending_text() {
        for bad in ["", "Plan", "autoedit", "bypass", "agent:x"] {
            let err = bad.parse::<SessionMode>().unwrap_err();
            assert_eq!(err, UnknownSessionMode(bad.to_owned()));
            assert!(err.to_string().contains("plan, ask, auto_edit, auto"));
        }
    }

    #[test]
    fn a_selection_is_canonical_or_names_an_agent_mode() {
        assert_eq!(
            "ask".parse::<ModeSelection>(),
            Ok(ModeSelection::Canonical(SessionMode::Ask))
        );
        assert_eq!(
            "agent:acceptEdits".parse::<ModeSelection>(),
            Ok(ModeSelection::Agent("acceptEdits".to_owned()))
        );
        // Only the first colon splits, so an id may contain one.
        assert_eq!(
            "agent:a:b".parse::<ModeSelection>(),
            Ok(ModeSelection::Agent("a:b".to_owned()))
        );
    }

    #[test]
    fn an_agent_selection_needs_an_id_and_unknown_names_fail() {
        assert!("agent:".parse::<ModeSelection>().is_err());
        assert!("autopilot".parse::<ModeSelection>().is_err());
    }

    #[test]
    fn a_selection_is_a_plain_string_on_the_wire() {
        let canonical = ModeSelection::Canonical(SessionMode::AutoEdit);
        let agent = ModeSelection::Agent("build".to_owned());
        assert_eq!(serde_json::to_string(&canonical).unwrap(), "\"auto_edit\"");
        assert_eq!(serde_json::to_string(&agent).unwrap(), "\"agent:build\"");
        assert_eq!(
            serde_json::from_str::<ModeSelection>("\"agent:build\"").unwrap(),
            agent
        );
        assert!(serde_json::from_str::<ModeSelection>("\"nope\"").is_err());
    }

    #[test]
    fn a_mode_serializes_as_its_snake_case_name() {
        assert_eq!(
            serde_json::to_string(&SessionMode::AutoEdit).unwrap(),
            "\"auto_edit\""
        );
    }

    #[test]
    fn a_configured_maximum_wins_and_no_maximum_takes_the_callers_default() {
        assert_eq!(ceiling_for(None, SessionMode::Ask), SessionMode::Ask);
        assert_eq!(ceiling_for(None, SessionMode::Auto), SessionMode::Auto);
        assert_eq!(
            ceiling_for(Some(SessionMode::Auto), SessionMode::Ask),
            SessionMode::Auto,
            "an administrator may allow auto explicitly"
        );
        assert_eq!(
            ceiling_for(Some(SessionMode::Plan), SessionMode::Auto),
            SessionMode::Plan
        );
    }
}
