//! The session's mode during a background phase: a mode the person picks while the subagents
//! work applies to them at once, as the session's current mode, not at the next turn.
//!
//! The phase reads the session's pick on every heartbeat. When the mode it comes to differs from
//! the one in force (decided as a turn decides it, under the agent's ceiling), the phase holds the
//! agent to it from its next request (the level the turn's gate, file and terminal methods and MCP
//! tools share) and puts the root session in the native mode that stands for it, as a turn does
//! when it starts. What only a restart of the harness can change (the ask posture its sandbox was
//! started with, Codex's web search) follows at the next turn, which restarts it when it must.

use nasiko_acp_client::SessionId;

use crate::coding::modes::apply::{Applied, ModeAgent, Wanted, apply_session_mode};
use crate::coding::modes::gate::ModeLevel;
use crate::coding::modes::mapping::ModeMap;
use crate::sessions::modes::{self as session_modes, ModeContext, ResolvedMode};

/// What a background phase needs to follow the session's mode.
pub(crate) struct LiveMode {
    /// What the mode is decided from: the agent's settings and its harness's modes.
    context: ModeContext,
    /// The harness's adapter mode for each level.
    map: ModeMap,
    /// The level in force, shared with everything that judges the agent's requests.
    level: ModeLevel,
    /// The pick the level in force was decided from.
    pick: Option<String>,
    /// Whether the sandbox runs with the ask posture, which only a restart changes.
    asks: bool,
}

/// A mode the phase put in force.
pub(crate) struct Followed {
    pub resolved: ResolvedMode,
    pub applied: Applied,
}

impl LiveMode {
    /// Follow from the mode a turn started in: decided from `pick` in `context`, held at `level`,
    /// on a sandbox that `asks` (or not) before it acts.
    pub(crate) fn new(
        context: ModeContext,
        map: ModeMap,
        level: ModeLevel,
        pick: Option<String>,
        asks: bool,
    ) -> Self {
        Self {
            context,
            map,
            level,
            pick,
            asks,
        }
    }

    /// The session's pick is now `pick`: when the mode it comes to differs from the one in force,
    /// hold the agent to it from its next request and switch the root session's native mode on
    /// `agent`. `None` when nothing changed.
    pub(crate) async fn follow(
        &mut self,
        pick: Option<&str>,
        agent: &dyn ModeAgent,
        root: &SessionId,
    ) -> Option<Followed> {
        if self.pick.as_deref() == pick {
            return None;
        }
        self.pick = pick.map(str::to_owned);
        let resolved = session_modes::resolve(pick, &self.context);
        if resolved.effective == self.level.get() {
            return None;
        }
        self.level.set(resolved.effective);
        let wanted = Wanted {
            effective: resolved.effective,
            map: &self.map,
        };
        let mut applied = apply_session_mode(agent, root, &wanted).await;
        if session_modes::needs_ask_posture(self.context.hitl_enabled, &resolved) != self.asks {
            let later = "the harness's own ask-before-acting settings change at the next turn";
            applied.warning = Some(match applied.warning.take() {
                Some(warning) => format!("{warning}; {later}"),
                None => later.to_owned(),
            });
        }
        Some(Followed { resolved, applied })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use nasiko_acp_client::{AcpError, AgentMode, ModeSurface, SessionModes, SetModeOutcome};
    use nasiko_types::session_mode::SessionMode;

    use super::*;
    use crate::coding::modes::harness_modes::HarnessModes;
    use crate::coding::proxy::CodingAgentKind;

    /// Claude Code's root, which switches to whatever it is asked.
    #[derive(Default)]
    struct Root {
        switched_to: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl ModeAgent for Root {
        fn modes(&self, _: &SessionId) -> Option<SessionModes> {
            Some(SessionModes {
                current: Some("default".into()),
                available: ["default", "acceptEdits", "plan"]
                    .iter()
                    .map(|id| AgentMode {
                        id: (*id).into(),
                        name: (*id).into(),
                        description: None,
                    })
                    .collect(),
                surface: ModeSurface::Legacy,
            })
        }

        async fn set_mode(
            &self,
            session: &SessionId,
            mode_id: &str,
        ) -> Result<SetModeOutcome, AcpError> {
            self.switched_to.lock().unwrap().push(mode_id.to_owned());
            let mut modes = self.modes(session).expect("modes");
            modes.current = Some(mode_id.to_owned());
            Ok(SetModeOutcome {
                modes,
                confirmed: false,
            })
        }
    }

    fn claude(max: Option<SessionMode>) -> (LiveMode, ModeLevel) {
        let context = ModeContext {
            hitl_enabled: false,
            max_session_mode: max,
            modes: Some(HarnessModes::of(CodingAgentKind::ClaudeCode)),
        };
        let level = ModeLevel::new(SessionMode::Ask);
        let live = LiveMode::new(context.clone(), context.map(), level.clone(), None, true);
        (live, level)
    }

    #[tokio::test]
    async fn a_mode_tightened_during_the_phase_holds_the_agent_at_once() {
        let (mut live, level) = claude(None);
        let root = Root::default();
        let followed = live
            .follow(Some("plan"), &root, &SessionId::new("root"))
            .await
            .expect("plan is stricter than ask");
        assert_eq!(followed.resolved.effective, SessionMode::Plan);
        assert_eq!(
            level.get(),
            SessionMode::Plan,
            "the gate holds the next request to it"
        );
        assert_eq!(
            *root.switched_to.lock().unwrap(),
            ["plan"],
            "and the agent is put in it"
        );
        assert_eq!(
            followed.applied.warning, None,
            "plan asks too: nothing waits for a restart"
        );
        assert!(
            live.follow(Some("plan"), &root, &SessionId::new("root"))
                .await
                .is_none(),
            "the same pick again changes nothing"
        );
    }

    #[tokio::test]
    async fn a_mode_is_held_under_the_agents_ceiling() {
        let (mut live, level) = claude(Some(SessionMode::Ask));
        let root = Root::default();
        assert!(
            live.follow(Some("auto"), &root, &SessionId::new("root"))
                .await
                .is_none(),
            "auto is held to ask, the mode in force"
        );
        assert_eq!(level.get(), SessionMode::Ask);
        assert!(root.switched_to.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn what_needs_a_restart_is_left_to_the_next_turn() {
        let (mut live, level) = claude(None);
        let root = Root::default();
        let followed = live
            .follow(Some("auto"), &root, &SessionId::new("root"))
            .await
            .expect("auto is looser than ask");
        assert_eq!(level.get(), SessionMode::Auto);
        let warning = followed.applied.warning.expect("the posture waits");
        assert!(warning.contains("next turn"), "{warning}");
    }
}
