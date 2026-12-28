//! Aligning the agent with the session's mode.
//!
//! Once the ACP session is open, the agent is put in the native mode of the harness mode the session
//! runs in (the harness's table, `harness_modes`). That is alignment, not enforcement: Nasiko's gate is what
//! holds an agent to a mode (TECH-2026-019 §4). So a switch that fails or does not take, or an
//! agent that sits in a looser mode with nowhere stricter to go, never stops the turn (§11): it runs
//! under the gate for the session's mode, with a warning saying the agent is not where it was asked
//! to be. What the gate still holds then: every permission request the agent sends, the writes and
//! commands it hands Nasiko to carry out (Claude Code's, refused without an approval whatever its
//! native mode), and the ask-before-acting settings the sandbox was started with (OpenCode's
//! permission rules), which a native mode does not undo.
//!
//! The switch is made every turn, even when the agent already reports the right mode: what it
//! reports can lag (a legacy `set_mode` reply is empty and confirms nothing), and one cheap request
//! is not worth trusting a stale reading for.

use async_trait::async_trait;
use nasiko_acp_client::{
    AcpConnection, AcpError, ModeSurface, SessionId, SessionModes, SetModeOutcome,
};
use nasiko_types::session_mode::SessionMode;

use super::mapping::{ModeMap, Native, resolve};

/// The agent side of a mode switch: what it advertises, and a way to switch it.
#[async_trait]
pub trait ModeAgent: Send + Sync {
    /// What the agent says about `session`'s modes; `None` when it advertised none.
    fn modes(&self, session: &SessionId) -> Option<SessionModes>;

    /// Switch `session` to the agent mode `mode_id`.
    async fn set_mode(
        &self,
        session: &SessionId,
        mode_id: &str,
    ) -> Result<SetModeOutcome, AcpError>;
}

#[async_trait]
impl ModeAgent for AcpConnection {
    fn modes(&self, session: &SessionId) -> Option<SessionModes> {
        AcpConnection::modes(self, session)
    }

    async fn set_mode(
        &self,
        session: &SessionId,
        mode_id: &str,
    ) -> Result<SetModeOutcome, AcpError> {
        AcpConnection::set_mode(self, session.clone(), mode_id).await
    }
}

/// What to align the agent with.
pub struct Wanted<'a> {
    /// The Nasiko mode the session runs in: the level of its harness mode.
    pub effective: SessionMode,
    /// The harness's adapter mode for each level; a level names one harness mode, so its entry is
    /// that mode's.
    pub map: &'a ModeMap,
}

/// What came of aligning the agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The agent's own mode afterwards, when known.
    pub agent_mode_id: Option<String>,
    /// What the agent advertises, for the session row; `None` when it advertises no modes.
    pub modes: Option<SessionModes>,
    /// Why the result is not exactly what was asked for.
    pub warning: Option<String>,
}

/// Put the agent in the native mode that stands for `wanted`, as far as it goes: what does not go
/// as asked is said in the result's warning, and the turn runs under the gate either way.
pub async fn apply_session_mode(
    agent: &dyn ModeAgent,
    session: &SessionId,
    wanted: &Wanted<'_>,
) -> Applied {
    let Some(modes) = agent.modes(session) else {
        // An agent with no modes has nothing to switch and nothing to be stuck in.
        return Applied {
            agent_mode_id: None,
            modes: None,
            warning: None,
        };
    };
    let target = resolve(wanted.effective, wanted.map, &modes.advertised_ids());
    match target.native {
        Native::Switch(id) => {
            switch(agent, session, wanted.effective, modes, id, target.warning).await
        }
        Native::NoSwitch | Native::Unavailable => stay(wanted, modes, target.warning),
    }
}

/// Put the agent in its native mode for `ask`, and fail unless it ends in a mode `map` knows to
/// allow no more than that. For an agent nothing else makes ask (no gate holds its own tools), so
/// a turn is refused rather than run with the agent acting unasked. The error says why.
pub async fn hold_to_asking(
    agent: &dyn ModeAgent,
    session: &SessionId,
    map: &ModeMap,
) -> Result<(), String> {
    let wanted = Wanted {
        effective: SessionMode::Ask,
        map,
    };
    let applied = apply_session_mode(agent, session, &wanted).await;
    let asks = applied
        .agent_mode_id
        .as_deref()
        .and_then(|id| map.known_mode_of(id))
        .is_some_and(|level| level <= SessionMode::Ask);
    if asks {
        return Ok(());
    }
    Err(applied
        .warning
        .unwrap_or_else(|| "it advertised no modes".to_owned()))
}

async fn switch(
    agent: &dyn ModeAgent,
    session: &SessionId,
    effective: SessionMode,
    modes: SessionModes,
    id: String,
    warning: Option<String>,
) -> Applied {
    match agent.set_mode(session, &id).await {
        Ok(outcome) if took_effect(&outcome) => Applied {
            agent_mode_id: Some(id),
            modes: Some(outcome.modes),
            warning,
        },
        Ok(_) => left_as_is(
            effective,
            modes,
            join(warning, format!("the agent did not switch to {id}")),
        ),
        Err(error) => left_as_is(
            effective,
            modes,
            join(
                warning,
                format!("switching the agent to {id} failed: {error}"),
            ),
        ),
    }
}

/// A switch the agent reported success for: a config-option reply that shows the new mode, or a
/// legacy reply, which is empty, so success is all there is to see.
fn took_effect(outcome: &SetModeOutcome) -> bool {
    outcome.confirmed || outcome.modes.surface == ModeSurface::Legacy
}

/// A switch did not happen: the agent stays in the mode it was in. Below `auto` the warning says
/// the gate holds the session for its mode anyway.
fn left_as_is(effective: SessionMode, modes: SessionModes, reason: String) -> Applied {
    let warning = if effective < SessionMode::Auto {
        format!("{reason}; Nasiko holds the session to {effective} itself")
    } else {
        reason
    };
    Applied {
        agent_mode_id: modes.current.clone(),
        modes: Some(modes),
        warning: Some(warning),
    }
}

/// No switch to make: the agent stays where it is. An agent already in a mode known to allow more
/// than the session's is said so; the gate holds the session for its mode anyway.
fn stay(wanted: &Wanted<'_>, modes: SessionModes, warning: Option<String>) -> Applied {
    let looser = modes.current.as_deref().filter(|current| {
        wanted
            .map
            .known_mode_of(current)
            .is_some_and(|known| known > wanted.effective)
    });
    let warning = match looser {
        Some(current) => Some(join(
            warning,
            format!(
                "the agent is in {current}, which allows more than {}, and there is no mode to \
                 switch it to; Nasiko holds the session to {} itself",
                wanted.effective, wanted.effective
            ),
        )),
        None => warning,
    };
    Applied {
        agent_mode_id: modes.current.clone(),
        modes: Some(modes),
        warning,
    }
}

fn join(warning: Option<String>, addition: String) -> String {
    match warning {
        Some(existing) => format!("{existing}; {addition}"),
        None => addition,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::modes::harness_modes::HarnessModes;
    use crate::coding::proxy::CodingAgentKind;
    use nasiko_acp_client::AgentMode;
    use serde_json::json;
    use std::sync::Mutex;

    /// How the fake agent answers a switch.
    #[derive(Clone, Copy)]
    enum Reply {
        Accepts,
        Rejects,
        /// A config-option reply that did not take: its resulting state is unchanged.
        IgnoresIt,
    }

    struct FakeAgent {
        modes: Option<SessionModes>,
        reply: Reply,
        calls: Mutex<Vec<String>>,
    }

    impl FakeAgent {
        fn new(modes: Option<SessionModes>, reply: Reply) -> Self {
            Self {
                modes,
                reply,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl ModeAgent for FakeAgent {
        fn modes(&self, _session: &SessionId) -> Option<SessionModes> {
            self.modes.clone()
        }

        async fn set_mode(
            &self,
            _session: &SessionId,
            mode_id: &str,
        ) -> Result<SetModeOutcome, AcpError> {
            self.calls.lock().unwrap().push(mode_id.to_owned());
            let before = self.modes.clone().expect("only called when modes exist");
            match self.reply {
                Reply::Rejects => Err(AcpError::Protocol {
                    code: -32601,
                    message: "method not found".to_owned(),
                }),
                Reply::IgnoresIt => Ok(SetModeOutcome {
                    modes: before,
                    confirmed: false,
                }),
                Reply::Accepts => {
                    let confirmed = matches!(before.surface, ModeSurface::ConfigOption { .. });
                    Ok(SetModeOutcome {
                        modes: SessionModes {
                            current: Some(mode_id.to_owned()),
                            ..before
                        },
                        confirmed,
                    })
                }
            }
        }
    }

    fn modes(surface: ModeSurface, current: &str, ids: &[&str]) -> SessionModes {
        SessionModes {
            current: Some(current.to_owned()),
            available: ids
                .iter()
                .map(|id| AgentMode {
                    id: (*id).to_owned(),
                    name: (*id).to_owned(),
                    description: None,
                })
                .collect(),
            surface,
        }
    }

    /// What Claude Code's adapter advertises under the image's managed settings.
    fn claude_modes(current: &str) -> SessionModes {
        modes(
            ModeSurface::Legacy,
            current,
            &["default", "acceptEdits", "plan"],
        )
    }

    fn opencode_modes(current: &str) -> SessionModes {
        modes(
            ModeSurface::ConfigOption {
                config_id: "mode".to_owned(),
            },
            current,
            &["build", "plan", "auto-edit"],
        )
    }

    fn map(value: serde_json::Value) -> ModeMap {
        crate::coding::modes::mapping::test_map(value)
    }

    fn table(kind: CodingAgentKind) -> ModeMap {
        HarnessModes::of(kind).mode_map()
    }

    /// Claude Code's map: Bypass permissions keeps it in `acceptEdits`.
    fn claude_map() -> ModeMap {
        table(CodingAgentKind::ClaudeCode)
    }

    fn opencode_map() -> ModeMap {
        table(CodingAgentKind::OpenCode)
    }

    fn session() -> SessionId {
        SessionId::new("s1")
    }

    async fn run(agent: &FakeAgent, effective: SessionMode, map: &ModeMap) -> Applied {
        apply_session_mode(agent, &session(), &Wanted { effective, map }).await
    }

    #[tokio::test]
    async fn an_agent_with_no_modes_is_left_alone() {
        let agent = FakeAgent::new(None, Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, &claude_map()).await;
        assert_eq!(
            applied,
            Applied {
                agent_mode_id: None,
                modes: None,
                warning: None
            }
        );
        assert!(agent.calls().is_empty());
    }

    #[tokio::test]
    async fn the_mapped_mode_is_switched_to_even_when_the_agent_already_reports_it() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Ask, &claude_map()).await;
        assert_eq!(
            agent.calls(),
            ["default"],
            "re-applied every turn, not skipped"
        );
        assert_eq!(applied.agent_mode_id.as_deref(), Some("default"));
        assert_eq!(applied.warning, None);
    }

    #[tokio::test]
    async fn an_agent_left_in_a_looser_mode_by_an_earlier_turn_is_switched_back() {
        let agent = FakeAgent::new(Some(claude_modes("acceptEdits")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, &claude_map()).await;
        assert_eq!(agent.calls(), ["plan"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
        assert_eq!(applied.modes.unwrap().current.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn a_failed_switch_below_auto_runs_under_the_gate_and_says_so() {
        for effective in [SessionMode::Plan, SessionMode::Ask, SessionMode::AutoEdit] {
            let agent = FakeAgent::new(Some(claude_modes("acceptEdits")), Reply::Rejects);
            let applied = run(&agent, effective, &claude_map()).await;
            // The agent stays where it was; the warning says why and that the gate holds the mode.
            assert_eq!(applied.agent_mode_id.as_deref(), Some("acceptEdits"));
            let warning = applied.warning.unwrap();
            assert!(warning.contains("failed"), "{warning}");
            assert!(
                warning.contains(&format!("holds the session to {effective}")),
                "{warning}"
            );
        }
    }

    #[tokio::test]
    async fn a_failed_switch_at_auto_only_warns() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Rejects);
        let applied = run(&agent, SessionMode::Auto, &claude_map()).await;
        assert_eq!(applied.agent_mode_id.as_deref(), Some("default"));
        assert!(applied.warning.unwrap().contains("failed"));
    }

    #[tokio::test]
    async fn a_config_option_reply_that_did_not_take_counts_as_failed() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::IgnoresIt);
        let applied = run(&agent, SessionMode::Plan, &opencode_map()).await;
        let warning = applied.warning.unwrap();
        assert!(warning.contains("did not switch"), "{warning}");
        assert!(warning.contains("holds the session to plan"), "{warning}");
    }

    #[tokio::test]
    async fn a_confirmed_config_option_switch_succeeds() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, &opencode_map()).await;
        assert_eq!(agent.calls(), ["plan"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn opencode_in_auto_edit_switches_to_its_auto_edit_agent() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::Accepts);
        let applied = run(&agent, SessionMode::AutoEdit, &opencode_map()).await;
        assert_eq!(agent.calls(), ["auto-edit"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("auto-edit"));
        assert_eq!(applied.warning, None);
    }

    #[tokio::test]
    async fn a_legacy_switch_that_was_accepted_succeeds_though_it_confirms_nothing() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Accepts);
        // The fake confirms only config-option replies, like a real legacy reply.
        let applied = run(&agent, SessionMode::Plan, &claude_map()).await;
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn an_explicit_no_switch_is_left_alone_and_never_calls_the_agent() {
        let agent = FakeAgent::new(
            Some(modes(
                ModeSurface::Legacy,
                "read-only",
                &["read-only", "auto", "full-access"],
            )),
            Reply::Accepts,
        );
        let no_switch = map(json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }));
        for effective in SessionMode::ALL {
            let applied = run(&agent, effective, &no_switch).await;
            assert_eq!(applied.agent_mode_id.as_deref(), Some("read-only"));
        }
        assert!(agent.calls().is_empty());
    }

    #[tokio::test]
    async fn an_agent_known_to_be_looser_with_nowhere_to_go_runs_under_the_gate_and_says_so() {
        // A map that names `bypassPermissions` for `auto` but nothing for the stricter modes, and an
        // agent that is in it: below auto there is no way down.
        let only_auto = map(json!({ "auto": "bypassPermissions" }));
        let agent = FakeAgent::new(
            Some(modes(
                ModeSurface::Legacy,
                "bypassPermissions",
                &["bypassPermissions"],
            )),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Ask, &only_auto).await;
        let warning = applied.warning.unwrap();
        assert!(warning.contains("bypassPermissions"), "{warning}");
        assert!(warning.contains("holds the session to ask"), "{warning}");
        assert!(agent.calls().is_empty());
        // At auto it is exactly where the session wants it, and nothing is said.
        assert_eq!(
            run(&agent, SessionMode::Auto, &only_auto).await.warning,
            None
        );
    }

    #[tokio::test]
    async fn claude_codes_bypass_mode_keeps_it_in_accept_edits() {
        let agent = FakeAgent::new(
            Some(modes(
                ModeSurface::Legacy,
                "default",
                &["default", "acceptEdits", "plan"],
            )),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Auto, &claude_map()).await;
        assert_eq!(agent.calls(), ["acceptEdits"]);
        assert_eq!(applied.warning, None);
    }

    #[tokio::test]
    async fn a_level_opencode_has_no_mode_for_switches_to_a_stricter_one() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Ask, &opencode_map()).await;
        assert_eq!(agent.calls(), ["plan"]);
        assert!(applied.warning.unwrap().contains("stricter"));
    }

    #[tokio::test]
    async fn a_mode_with_nothing_usable_warns_and_relies_on_the_gate() {
        let agent = FakeAgent::new(
            Some(modes(ModeSurface::Legacy, "weird", &["weird"])),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Plan, &claude_map()).await;
        assert!(agent.calls().is_empty());
        assert!(applied.warning.is_some());
    }

    #[tokio::test]
    async fn an_unadvertised_mapped_mode_falls_back_to_a_stricter_one_and_says_so() {
        // An adapter that does not advertise acceptEdits: auto (and auto_edit, which shares it)
        // falls back to ask's `default`.
        let agent = FakeAgent::new(
            Some(modes(ModeSurface::Legacy, "default", &["default", "plan"])),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Auto, &claude_map()).await;
        assert_eq!(agent.calls(), ["default"]);
        assert!(applied.warning.unwrap().contains("stricter"));
    }

    fn codex_modes(current: &str) -> SessionModes {
        modes(
            ModeSurface::Legacy,
            current,
            &["read-only", "workspace-write", "agent-full-access"],
        )
    }

    fn codex_map() -> ModeMap {
        HarnessModes::of(CodingAgentKind::Codex).mode_map()
    }

    #[tokio::test]
    async fn an_agent_held_to_asking_is_switched_to_its_mode_for_ask() {
        let agent = FakeAgent::new(Some(codex_modes("agent-full-access")), Reply::Accepts);
        let session = SessionId::new("s");
        assert_eq!(hold_to_asking(&agent, &session, &codex_map()).await, Ok(()));
        assert_eq!(agent.calls(), ["read-only"]);
    }

    #[tokio::test]
    async fn an_agent_that_cannot_be_held_to_asking_is_refused() {
        let session = SessionId::new("s");
        let no_modes = FakeAgent::new(None, Reply::Accepts);
        assert!(
            hold_to_asking(&no_modes, &session, &codex_map())
                .await
                .is_err()
        );
        let refuses = FakeAgent::new(Some(codex_modes("agent-full-access")), Reply::Rejects);
        assert!(
            hold_to_asking(&refuses, &session, &codex_map())
                .await
                .is_err()
        );
        let unknown = FakeAgent::new(
            Some(modes(ModeSurface::Legacy, "yolo", &["yolo"])),
            Reply::Accepts,
        );
        assert!(
            hold_to_asking(&unknown, &session, &codex_map())
                .await
                .is_err()
        );
    }
}
