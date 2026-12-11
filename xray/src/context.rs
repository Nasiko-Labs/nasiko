//! What the platform will give an agent, as the server knows it at analysis
//! time. The rules compare the agent's files against these values instead of
//! hardcoded copies of platform behaviour, which went stale as the platform
//! moved (the branch's env list missed four variables every agent receives).

use std::collections::BTreeSet;

/// The container port the platform routes to when an agent declares none
/// (`build_agent_spec` in `oss/server/src/agents/upload.rs`).
pub const PLATFORM_DEFAULT_PORT: u16 = 8000;

/// Values the server fills in before running X-ray on an agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnalysisContext {
    /// Every environment variable name the deployed container will have:
    /// the platform's own keys, the agent's secrets and the upload's env.
    /// Names only, never values.
    ///
    /// `None` when X-ray runs without a server (a local check), so nothing is
    /// known about the deploy env and every env read stays `Unknown` rather
    /// than being guessed either way.
    deploy_env_names: Option<BTreeSet<String>>,
    /// The container ports the platform routes to, in declared order. Never
    /// empty: an agent that declares none is routed on
    /// `PLATFORM_DEFAULT_PORT`.
    ports: Vec<u16>,
}

impl AnalysisContext {
    /// A check with no server behind it: the default port, and an unknown
    /// deploy env.
    pub fn local() -> Self {
        Self {
            deploy_env_names: None,
            ports: vec![PLATFORM_DEFAULT_PORT],
        }
    }

    /// A check with no server behind it, for an agent that will be routed on
    /// `ports` (the CLI's `--port`): the deploy env is still unknown. An empty
    /// `ports` is the platform default, as a deploy makes it.
    pub fn local_on(ports: Vec<u16>) -> Self {
        Self {
            deploy_env_names: None,
            ..Self::for_deploy(Default::default(), ports)
        }
    }

    /// The context for a deploy the server is about to make. An empty `ports`
    /// becomes the platform default, as the deploy itself does.
    pub fn for_deploy(deploy_env_names: BTreeSet<String>, ports: Vec<u16>) -> Self {
        Self {
            deploy_env_names: Some(deploy_env_names),
            ports: if ports.is_empty() {
                vec![PLATFORM_DEFAULT_PORT]
            } else {
                ports
            },
        }
    }

    /// Will the deployed container have `name` set? `None` when the deploy env
    /// is not known.
    pub fn sets_env(&self, name: &str) -> Option<bool> {
        self.deploy_env_names
            .as_ref()
            .map(|names| names.contains(name))
    }

    /// Does the platform route to `port`?
    pub fn routes_to(&self, port: i64) -> bool {
        self.ports.iter().any(|routed| i64::from(*routed) == port)
    }

    /// The routed ports, in declared order; never empty.
    pub fn ports(&self) -> &[u16] {
        &self.ports
    }

    /// The port named in findings: the first declared one.
    pub fn primary_port(&self) -> u16 {
        self.ports[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deploy_with_no_declared_port_is_routed_on_the_default() {
        let context = AnalysisContext::for_deploy(BTreeSet::new(), vec![]);
        assert_eq!(context.ports, [PLATFORM_DEFAULT_PORT]);
        assert!(context.routes_to(8000));
    }

    #[test]
    fn declared_ports_replace_the_default() {
        let context = AnalysisContext::for_deploy(BTreeSet::new(), vec![9000, 9001]);
        assert!(context.routes_to(9001));
        assert!(!context.routes_to(8000));
        assert_eq!(context.primary_port(), 9000);
    }

    #[test]
    fn a_local_check_on_a_port_still_knows_nothing_about_the_env() {
        let context = AnalysisContext::local_on(vec![9000]);
        assert!(context.routes_to(9000));
        assert_eq!(context.sets_env("PORT"), None);
        assert_eq!(
            AnalysisContext::local_on(vec![]).primary_port(),
            PLATFORM_DEFAULT_PORT
        );
    }

    #[test]
    fn a_local_check_knows_nothing_about_the_deploy_env() {
        assert_eq!(AnalysisContext::local().sets_env("PORT"), None);
    }

    #[test]
    fn a_deploy_knows_which_names_are_set() {
        let names = BTreeSet::from(["PORT".to_string(), "MY_TOKEN".to_string()]);
        let context = AnalysisContext::for_deploy(names, vec![]);
        assert_eq!(context.sets_env("MY_TOKEN"), Some(true));
        assert_eq!(context.sets_env("OTHER"), Some(false));
    }
}
