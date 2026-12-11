//! The rule registry: every rule X-ray checks, defined once.
//!
//! The collectors, the report text, the upload page's checklist and Doctor all
//! read this list, so a rule's effect or wording changes in one place. The
//! effects and messages are the ones product signed off in the PRD's check list.

use serde::{Deserialize, Serialize};

/// Bump whenever a rule is added, removed, or its pass/gap logic or effect
/// changes. Stored with every report so a verdict from months ago can still be
/// read against the rules that produced it, and compared at startup to decide
/// whether deployed agents need a re-check.
pub const RULE_VERSION: &str = "2026.12.1";

/// What a failing rule means for the agent on Nasiko.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Effect {
    /// The agent cannot work on Nasiko.
    Blocks,
    /// The agent runs, but loses data, is harder to operate, or spends
    /// outside FinOps.
    Warns,
    /// Tells the developer what X-ray could not check; never a problem.
    Info,
}

/// Where X-ray can see a rule fire, and where a finding was seen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// In the uploaded or cloned files.
    Source,
    /// In a built image's manifest.
    Image,
    /// Only once the agent runs, through the live check.
    AfterDeploy,
}

/// How Doctor can help with a failing rule, and the kind of a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoctorHelp {
    /// A complete change Doctor makes itself.
    Fix,
    /// A change the developer must finish.
    Draft,
    /// Steps only: the right change depends on the developer's design.
    Guide,
}

/// One rule, as the report, the UI and Doctor see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RuleSpec {
    pub id: &'static str,
    pub effect: Effect,
    pub seen_in: &'static [Stage],
    /// `None` only for information that needs no change.
    pub doctor: Option<DoctorHelp>,
    /// What the developer is told when the rule fires.
    pub message: &'static str,
}

/// Every rule id, so code that emits or reads a finding names its rule
/// instead of retyping the string.
pub mod id {
    pub const DOCKERFILE_MISSING: &str = "packaging.dockerfile_missing";
    pub const NO_START_COMMAND: &str = "packaging.no_start_command";
    pub const IMAGE_WRONG_ARCH: &str = "packaging.image_wrong_arch";
    pub const PORT_MISMATCH: &str = "packaging.port_mismatch";
    pub const BINDS_LOCALHOST_ONLY: &str = "packaging.binds_localhost_only";
    pub const SLOW_STARTUP: &str = "packaging.slow_startup";
    pub const NO_AGENT_CARD: &str = "invocation.no_agent_card";
    pub const CARD_WITHOUT_SKILLS: &str = "invocation.card_without_skills";
    pub const NO_TRACEPARENT: &str = "calls.no_traceparent";
    pub const DIRECT_PEER_URL: &str = "calls.direct_peer_url";
    pub const LLM_BYPASSES_GATEWAY: &str = "llm.bypasses_gateway";
    pub const MCP_BYPASSES_GATEWAY: &str = "mcp.bypasses_gateway";
    pub const STATE_MEMORY_ONLY: &str = "state.memory_only";
    pub const HARDCODED_FILESYSTEM_PATH: &str = "config_env.hardcoded_filesystem_path";
    pub const LOGGING_FILE_ONLY: &str = "logging.file_only";
    pub const NO_SPAN_EXPORT: &str = "observability.no_span_export";
    pub const UNKNOWN_ENV_VAR: &str = "config_env.unknown_env_var";
    pub const UNSUPPORTED_LANGUAGE: &str = "analysis.unsupported_language";
}

/// Every rule, in the order the PRD lists them.
pub static RULES: &[RuleSpec] = &[
    RuleSpec {
        id: id::DOCKERFILE_MISSING,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Draft),
        message: "Add a Dockerfile with a FROM line at the root of your agent.",
    },
    RuleSpec {
        id: id::NO_START_COMMAND,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Fix),
        message: "Add a CMD or ENTRYPOINT to your Dockerfile.",
    },
    RuleSpec {
        id: id::IMAGE_WRONG_ARCH,
        effect: Effect::Blocks,
        seen_in: &[Stage::Image],
        doctor: Some(DoctorHelp::Guide),
        message: "Your image is not built for linux/amd64. Rebuild with --platform linux/amd64.",
    },
    RuleSpec {
        id: id::PORT_MISMATCH,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source, Stage::AfterDeploy],
        doctor: Some(DoctorHelp::Fix),
        message: "Your agent listens on a different port than it declares. Read the PORT variable.",
    },
    RuleSpec {
        id: id::BINDS_LOCALHOST_ONLY,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source, Stage::AfterDeploy],
        doctor: Some(DoctorHelp::Fix),
        message: "Your agent listens on 127.0.0.1. Listen on 0.0.0.0.",
    },
    RuleSpec {
        id: id::SLOW_STARTUP,
        effect: Effect::Blocks,
        seen_in: &[Stage::AfterDeploy],
        doctor: Some(DoctorHelp::Guide),
        message: "Your agent took too long to start. Move slow work out of startup.",
    },
    RuleSpec {
        id: id::NO_AGENT_CARD,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source, Stage::AfterDeploy],
        doctor: Some(DoctorHelp::Draft),
        message: "Your agent serves no agent card. Serve one at /.well-known/agent-card.json.",
    },
    RuleSpec {
        id: id::CARD_WITHOUT_SKILLS,
        effect: Effect::Warns,
        seen_in: &[Stage::Source, Stage::AfterDeploy],
        doctor: Some(DoctorHelp::Draft),
        message: "Your card lists no skills, so the orchestrator will rarely route to it.",
    },
    RuleSpec {
        id: id::NO_TRACEPARENT,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Fix),
        message: "Your LLM calls will be refused: they do not forward traceparent. \
                  Turn on OpenTelemetry propagation.",
    },
    RuleSpec {
        id: id::DIRECT_PEER_URL,
        effect: Effect::Blocks,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Guide),
        message: "Your agent calls another agent at a fixed address. \
                  Call it through /api/agents/{id}.",
    },
    RuleSpec {
        id: id::LLM_BYPASSES_GATEWAY,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Fix),
        message: "Your agent calls a model provider directly. \
                  Use OPENAI_BASE_URL so its cost is tracked.",
    },
    RuleSpec {
        id: id::MCP_BYPASSES_GATEWAY,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Draft),
        message: "Your agent connects to an MCP server directly. Use MCP_GATEWAY_URL.",
    },
    RuleSpec {
        id: id::STATE_MEMORY_ONLY,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Guide),
        message: "Your agent keeps state in memory, lost when it is parked. \
                  Use the agent state API or set parking to resident.",
    },
    RuleSpec {
        id: id::HARDCODED_FILESYSTEM_PATH,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Draft),
        message: "Your agent writes files outside /tmp and /workspace, lost on restart. \
                  Deploy with --writable and use /workspace.",
    },
    RuleSpec {
        id: id::LOGGING_FILE_ONLY,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Fix),
        message: "Your agent logs only to a file. Log to stdout or stderr.",
    },
    RuleSpec {
        id: id::NO_SPAN_EXPORT,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Fix),
        message: "Your agent exports no traces, so its internal steps will not show \
                  in observability.",
    },
    RuleSpec {
        id: id::UNKNOWN_ENV_VAR,
        effect: Effect::Warns,
        seen_in: &[Stage::Source],
        doctor: Some(DoctorHelp::Guide),
        message: "Your agent reads an environment variable that is not set. \
                  Add it with nasiko secrets.",
    },
    RuleSpec {
        id: id::UNSUPPORTED_LANGUAGE,
        effect: Effect::Info,
        seen_in: &[Stage::Source],
        doctor: None,
        message: "X-ray cannot read this language yet, so code checks were skipped. \
                  Dockerfile, port and card were still checked.",
    },
];

/// The rule with this id, or `None` for an id no longer (or never) in the list.
pub fn rule(id: &str) -> Option<&'static RuleSpec> {
    RULES.iter().find(|spec| spec.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn count(effect: Effect) -> usize {
        RULES.iter().filter(|spec| spec.effect == effect).count()
    }

    #[test]
    fn the_list_has_the_prds_eighteen_rules() {
        assert_eq!(RULES.len(), 18);
        assert_eq!(count(Effect::Blocks), 9);
        assert_eq!(count(Effect::Warns), 8);
        assert_eq!(count(Effect::Info), 1);
    }

    #[test]
    fn rule_ids_are_unique() {
        let ids: HashSet<_> = RULES.iter().map(|spec| spec.id).collect();
        assert_eq!(ids.len(), RULES.len());
    }

    #[test]
    fn every_rule_id_is_group_dot_name() {
        for spec in RULES {
            let (group, name) = spec
                .id
                .split_once('.')
                .unwrap_or_else(|| panic!("{} has no group", spec.id));
            assert!(!group.is_empty() && !name.is_empty(), "{}", spec.id);
        }
    }

    #[test]
    fn every_rule_is_seen_somewhere_and_has_a_message() {
        for spec in RULES {
            assert!(!spec.seen_in.is_empty(), "{}", spec.id);
            assert!(!spec.message.is_empty(), "{}", spec.id);
        }
    }

    #[test]
    fn only_information_goes_without_doctor_help() {
        for spec in RULES {
            assert_eq!(
                spec.doctor.is_none(),
                spec.effect == Effect::Info,
                "{}",
                spec.id
            );
        }
    }

    #[test]
    /// MCP and file paths are drafts, not fixes: applied alone, they would
    /// break a working agent until the server is registered as a connector or
    /// the agent is deployed with `--writable` (decided 2026-12-10).
    fn doctor_fixes_seven_drafts_five_and_guides_five() {
        let count = |help| {
            RULES
                .iter()
                .filter(|spec| spec.doctor == Some(help))
                .count()
        };
        assert_eq!(count(DoctorHelp::Fix), 7);
        assert_eq!(count(DoctorHelp::Draft), 5);
        assert_eq!(count(DoctorHelp::Guide), 5);
    }

    #[test]
    fn rule_finds_a_listed_id_and_nothing_else() {
        assert_eq!(
            rule("packaging.binds_localhost_only").map(|spec| spec.effect),
            Some(Effect::Blocks)
        );
        assert!(rule("packaging.hardcoded_port_mismatch").is_none());
    }
}
