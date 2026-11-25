//! Aligning the agent with the session's mode.
//!
//! Once the ACP session is open, the agent is put in the native mode that stands for the session's
//! Nasiko mode (the harness's `mode_map`). That is alignment, not enforcement — the gate is what
//! holds an agent to a mode — but it matters for safety in one way: an agent left in a native mode
//! that never asks (`bypassPermissions`, `acceptEdits`) cannot be gated. So below `auto`, a switch
//! that fails, or an agent known to sit in a looser mode with nowhere stricter to go, stops the turn
//! rather than run it ungated. At `auto` nothing is held back, so a failed switch only warns.
//!
//! The switch is made every turn, even when the agent already reports the right mode: what it
//! reports can lag (a legacy `set_mode` reply is empty and confirms nothing), and one cheap request
//! is not worth trusting a stale reading for.

use async_trait::async_trait;
use nasiko_acp_client::{
    AcpConnection, AcpError, ModeSurface, SessionId, SessionModes, SetModeOutcome,
};
use nasiko_types::session_mode::{ModeSelection, SessionMode};

use super::mapping::{ModeMap, Native, Resolution, resolve};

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
    /// The Nasiko mode the session runs in.
    pub effective: SessionMode,
    /// What the user picked, when they did: a pick of one of the agent's own modes wins over the
    /// harness's mapping.
    pub requested: Option<&'a ModeSelection>,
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

/// The agent cannot be held to the session's mode, so the turn must not run.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("the session's {wanted} mode cannot be enforced on this agent right now: {reason}")]
pub struct NotEnforceable {
    pub wanted: SessionMode,
    pub reason: String,
}

/// Put the agent in the native mode that stands for `wanted`, or say why that cannot be done.
pub async fn apply_session_mode(
    agent: &dyn ModeAgent,
    session: &SessionId,
    wanted: &Wanted<'_>,
) -> Result<Applied, NotEnforceable> {
    let Some(modes) = agent.modes(session) else {
        // An agent with no modes has nothing to switch and nothing to be stuck in.
        return Ok(Applied {
            agent_mode_id: None,
            modes: None,
            warning: None,
        });
    };
    let target = target_for(wanted, &modes);
    match target.native {
        Native::Switch(id) => {
            switch(agent, session, wanted.effective, modes, id, target.warning).await
        }
        Native::NoSwitch | Native::Unavailable => stay(wanted, modes, target.warning),
    }
}

/// The native mode to switch to. A pick of one of the agent's own modes is used as is, unless the
/// agent no longer offers it: then the agent is left where it is rather than moved to whatever an
/// id Nasiko can no longer place was counted as.
fn target_for(wanted: &Wanted<'_>, modes: &SessionModes) -> Resolution {
    let advertised = modes.advertised_ids();
    match wanted.requested {
        Some(ModeSelection::Agent(id)) if advertised.contains(id) => Resolution {
            native: Native::Switch(id.clone()),
            warning: None,
        },
        Some(ModeSelection::Agent(id)) => Resolution {
            native: Native::NoSwitch,
            warning: Some(format!(
                "the agent no longer offers {id}; it was left as it is"
            )),
        },
        _ => resolve(wanted.effective, wanted.map, &advertised),
    }
}

async fn switch(
    agent: &dyn ModeAgent,
    session: &SessionId,
    effective: SessionMode,
    modes: SessionModes,
    id: String,
    warning: Option<String>,
) -> Result<Applied, NotEnforceable> {
    match agent.set_mode(session, &id).await {
        Ok(outcome) if took_effect(&outcome) => Ok(Applied {
            agent_mode_id: Some(id),
            modes: Some(outcome.modes),
            warning,
        }),
        Ok(_) => refuse_below_auto(
            effective,
            modes,
            join(warning, format!("the agent did not switch to {id}")),
        ),
        Err(error) => refuse_below_auto(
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

/// A switch did not happen. Below `auto` that stops the turn; at `auto` nothing is held back, and
/// the agent only stays in the mode it was in.
fn refuse_below_auto(
    effective: SessionMode,
    modes: SessionModes,
    reason: String,
) -> Result<Applied, NotEnforceable> {
    if effective < SessionMode::Auto {
        return Err(NotEnforceable {
            wanted: effective,
            reason,
        });
    }
    Ok(Applied {
        agent_mode_id: modes.current.clone(),
        modes: Some(modes),
        warning: Some(reason),
    })
}

/// No switch to make. That is only safe if the agent is not already in a mode known to allow more
/// than the session's: with no switch available it would stay there, ungated.
fn stay(
    wanted: &Wanted<'_>,
    modes: SessionModes,
    warning: Option<String>,
) -> Result<Applied, NotEnforceable> {
    if let Some(current) = modes.current.as_deref()
        && wanted
            .map
            .known_mode_of(current)
            .is_some_and(|known| known > wanted.effective)
    {
        return Err(NotEnforceable {
            wanted: wanted.effective,
            reason: format!(
                "the agent is in {current}, which allows more than {}, and there is no mode to switch it to",
                wanted.effective
            ),
        });
    }
    Ok(Applied {
        agent_mode_id: modes.current.clone(),
        modes: Some(modes),
        warning,
    })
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

    fn claude_modes(current: &str) -> SessionModes {
        modes(
            ModeSurface::Legacy,
            current,
            &[
                "default",
                "acceptEdits",
                "plan",
                "dontAsk",
                "bypassPermissions",
            ],
        )
    }

    fn opencode_modes(current: &str) -> SessionModes {
        modes(
            ModeSurface::ConfigOption {
                config_id: "mode".to_owned(),
            },
            current,
            &["build", "plan"],
        )
    }

    fn map(value: serde_json::Value) -> ModeMap {
        ModeMap::from_json(&value).unwrap()
    }

    fn claude_map() -> ModeMap {
        map(
            json!({ "plan": "plan", "ask": "default", "auto_edit": "default", "auto": "bypassPermissions" }),
        )
    }

    fn opencode_map() -> ModeMap {
        map(json!({ "plan": "plan", "ask": "build", "auto_edit": "build", "auto": "build" }))
    }

    fn codex_map() -> ModeMap {
        map(json!({ "plan": null, "ask": null, "auto_edit": null, "auto": null }))
    }

    fn session() -> SessionId {
        SessionId::new("s1")
    }

    async fn run(
        agent: &FakeAgent,
        effective: SessionMode,
        requested: Option<&ModeSelection>,
        map: &ModeMap,
    ) -> Result<Applied, NotEnforceable> {
        apply_session_mode(
            agent,
            &session(),
            &Wanted {
                effective,
                requested,
                map,
            },
        )
        .await
    }

    #[tokio::test]
    async fn an_agent_with_no_modes_is_left_alone() {
        let agent = FakeAgent::new(None, Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, None, &claude_map())
            .await
            .unwrap();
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
        let applied = run(&agent, SessionMode::Ask, None, &claude_map())
            .await
            .unwrap();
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
        let agent = FakeAgent::new(Some(claude_modes("bypassPermissions")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, None, &claude_map())
            .await
            .unwrap();
        assert_eq!(agent.calls(), ["plan"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
        assert_eq!(applied.modes.unwrap().current.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn a_failed_switch_below_auto_stops_the_turn_with_the_reason() {
        for effective in [SessionMode::Plan, SessionMode::Ask, SessionMode::AutoEdit] {
            let agent = FakeAgent::new(Some(claude_modes("bypassPermissions")), Reply::Rejects);
            let refused = run(&agent, effective, None, &claude_map())
                .await
                .unwrap_err();
            assert_eq!(refused.wanted, effective);
            assert!(refused.reason.contains("failed"), "{}", refused.reason);
        }
    }

    #[tokio::test]
    async fn a_failed_switch_at_auto_only_warns() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Rejects);
        let applied = run(&agent, SessionMode::Auto, None, &claude_map())
            .await
            .unwrap();
        assert_eq!(applied.agent_mode_id.as_deref(), Some("default"));
        assert!(applied.warning.unwrap().contains("failed"));
    }

    #[tokio::test]
    async fn a_config_option_reply_that_did_not_take_counts_as_failed_below_auto() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::IgnoresIt);
        let refused = run(&agent, SessionMode::Plan, None, &opencode_map())
            .await
            .unwrap_err();
        assert!(
            refused.reason.contains("did not switch"),
            "{}",
            refused.reason
        );
    }

    #[tokio::test]
    async fn a_confirmed_config_option_switch_succeeds() {
        let agent = FakeAgent::new(Some(opencode_modes("build")), Reply::Accepts);
        let applied = run(&agent, SessionMode::Plan, None, &opencode_map())
            .await
            .unwrap();
        assert_eq!(agent.calls(), ["plan"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn a_legacy_switch_that_was_accepted_succeeds_though_it_confirms_nothing() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Accepts);
        // The fake confirms only config-option replies, like a real legacy reply.
        let applied = run(&agent, SessionMode::Plan, None, &claude_map())
            .await
            .unwrap();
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
        for effective in SessionMode::ALL {
            let applied = run(&agent, effective, None, &codex_map()).await.unwrap();
            assert_eq!(applied.agent_mode_id.as_deref(), Some("read-only"));
        }
        assert!(agent.calls().is_empty());
    }

    #[tokio::test]
    async fn an_agent_known_to_be_looser_with_nowhere_to_go_stops_the_turn() {
        // A map that names `bypassPermissions` for `auto` but nothing for the stricter modes, and an
        // agent that is in it: below auto there is no way down.
        let only_auto = map(json!({ "auto": "bypassPermissions" }));
        let agent = FakeAgent::new(Some(claude_modes("bypassPermissions")), Reply::Accepts);
        let refused = run(&agent, SessionMode::Ask, None, &only_auto)
            .await
            .unwrap_err();
        assert!(
            refused.reason.contains("bypassPermissions"),
            "{}",
            refused.reason
        );
        assert!(agent.calls().is_empty());
        // At auto it is exactly where the session wants it.
        assert!(
            run(&agent, SessionMode::Auto, None, &only_auto)
                .await
                .is_ok()
        );
    }

    #[tokio::test]
    async fn a_pick_of_the_agents_own_mode_is_switched_to_whatever_the_map_says() {
        let agent = FakeAgent::new(Some(claude_modes("default")), Reply::Accepts);
        let pick = ModeSelection::Agent("plan".to_owned());
        let applied = run(&agent, SessionMode::Plan, Some(&pick), &claude_map())
            .await
            .unwrap();
        assert_eq!(agent.calls(), ["plan"]);
        assert_eq!(applied.agent_mode_id.as_deref(), Some("plan"));
    }

    #[tokio::test]
    async fn a_picked_agent_mode_that_is_gone_leaves_the_agent_alone_not_in_bypass() {
        // `dontAsk` counts as auto for an unplaced id; if it vanishes the agent must not be moved to
        // the mode mapped for auto.
        let agent = FakeAgent::new(
            Some(modes(
                ModeSurface::Legacy,
                "default",
                &["default", "bypassPermissions"],
            )),
            Reply::Accepts,
        );
        let pick = ModeSelection::Agent("dontAsk".to_owned());
        let applied = run(&agent, SessionMode::Auto, Some(&pick), &claude_map())
            .await
            .unwrap();
        assert!(agent.calls().is_empty());
        assert_eq!(applied.agent_mode_id.as_deref(), Some("default"));
        assert!(applied.warning.unwrap().contains("dontAsk"));
    }

    #[tokio::test]
    async fn a_mode_with_nothing_usable_warns_and_relies_on_the_gate() {
        let agent = FakeAgent::new(
            Some(modes(ModeSurface::Legacy, "weird", &["weird"])),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Plan, None, &claude_map())
            .await
            .unwrap();
        assert!(agent.calls().is_empty());
        assert!(applied.warning.is_some());
    }

    #[tokio::test]
    async fn an_unadvertised_mapped_mode_falls_back_to_a_stricter_one_and_says_so() {
        // The image does not advertise bypassPermissions (it runs as root): auto uses `default`.
        let agent = FakeAgent::new(
            Some(modes(
                ModeSurface::Legacy,
                "default",
                &["default", "plan", "acceptEdits"],
            )),
            Reply::Accepts,
        );
        let applied = run(&agent, SessionMode::Auto, None, &claude_map())
            .await
            .unwrap();
        assert_eq!(agent.calls(), ["default"]);
        assert!(applied.warning.unwrap().contains("stricter"));
    }
}
