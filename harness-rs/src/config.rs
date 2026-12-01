//! Harness configuration, parsed from environment variables given as a map (testable).

use std::collections::HashMap;
use std::path::PathBuf;

use nasiko_react_agent::AgentInfo;

pub const DEFAULT_MODEL: &str = "gpt-4o-mini";
pub const DEFAULT_MAX_TURNS: usize = 25;

#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub model: String,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub workspace: Option<PathBuf>,
    pub read_only: bool,
    pub agents: Vec<AgentInfo>,
    pub max_turns: usize,
}

fn truthy(v: &str) -> bool {
    matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes")
}

impl HarnessConfig {
    pub fn from_map(env: &HashMap<String, String>) -> anyhow::Result<Self> {
        let get = |k: &str| {
            env.get(k)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        };
        let agents = match get("NASIKO_HARNESS_AGENTS") {
            Some(j) => serde_json::from_str(&j).map_err(|e| {
                anyhow::anyhow!("NASIKO_HARNESS_AGENTS is not valid JSON agent list: {e}")
            })?,
            None => Vec::new(),
        };
        let max_turns = match get("NASIKO_HARNESS_MAX_TURNS") {
            Some(v) => v
                .parse()
                .map_err(|e| anyhow::anyhow!("NASIKO_HARNESS_MAX_TURNS: {e}"))?,
            None => DEFAULT_MAX_TURNS,
        };
        Ok(Self {
            // Platform deploys inject `OPENAI_MODEL` (router wiring); honour it when the
            // harness-specific override is absent.
            model: get("NASIKO_HARNESS_MODEL")
                .or_else(|| get("OPENAI_MODEL"))
                .unwrap_or_else(|| DEFAULT_MODEL.to_string()),
            base_url: get("OPENAI_BASE_URL"),
            api_key: get("OPENAI_API_KEY"),
            workspace: get("NASIKO_HARNESS_WORKSPACE").map(PathBuf::from),
            read_only: get("NASIKO_HARNESS_READ_ONLY").is_some_and(|v| truthy(&v)),
            agents,
            max_turns,
        })
    }

    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_map(&std::env::vars().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(p: &[(&str, &str)]) -> HashMap<String, String> {
        p.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn defaults() {
        let c = HarnessConfig::from_map(&m(&[])).unwrap();
        assert_eq!(c.model, DEFAULT_MODEL);
        assert!(c.base_url.is_none() && c.api_key.is_none() && c.workspace.is_none());
        assert!(!c.read_only);
        assert!(c.agents.is_empty());
        assert_eq!(c.max_turns, DEFAULT_MAX_TURNS);
    }

    #[test]
    fn parses_all() {
        let c = HarnessConfig::from_map(&m(&[
            ("NASIKO_HARNESS_MODEL", "m1"),
            ("OPENAI_BASE_URL", "http://x/v1"),
            ("OPENAI_API_KEY", "k"),
            ("NASIKO_HARNESS_WORKSPACE", "/tmp/w"),
            ("NASIKO_HARNESS_READ_ONLY", "TRUE"),
            ("NASIKO_HARNESS_MAX_TURNS", "3"),
        ]))
        .unwrap();
        assert_eq!(c.model, "m1");
        assert_eq!(c.base_url.as_deref(), Some("http://x/v1"));
        assert_eq!(c.api_key.as_deref(), Some("k"));
        assert_eq!(c.workspace, Some(PathBuf::from("/tmp/w")));
        assert!(c.read_only);
        assert_eq!(c.max_turns, 3);
    }

    #[test]
    fn read_only_values() {
        for (v, want) in [("1", true), ("true", true), ("0", false), ("no", false)] {
            let c = HarnessConfig::from_map(&m(&[("NASIKO_HARNESS_READ_ONLY", v)])).unwrap();
            assert_eq!(c.read_only, want, "{v}");
        }
    }

    #[test]
    fn bad_agents_json_errors() {
        assert!(HarnessConfig::from_map(&m(&[("NASIKO_HARNESS_AGENTS", "{nope")])).is_err());
        let c = HarnessConfig::from_map(&m(&[("NASIKO_HARNESS_AGENTS", "[]")])).unwrap();
        assert!(c.agents.is_empty());
    }
}
