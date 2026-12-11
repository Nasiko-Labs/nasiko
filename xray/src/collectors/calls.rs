//! Rules about the agent's outbound calls: that they carry the incoming
//! `traceparent`, and that calls to other agents go through the platform.

use std::path::Path;

use super::urls::host_and_path;
use crate::facts::{CodeFacts, Fact};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

pub fn collect(dir: &Path, code: &CodeFacts) -> Vec<Finding> {
    let mut findings: Vec<Finding> = missing_traceparent(dir, code).into_iter().collect();
    findings.extend(direct_peer_urls(code));
    findings
}

// ------------------------------------------------------- traceparent ----

/// Dockerfile tools that turn on OpenTelemetry auto-instrumentation, and with
/// it propagation, without any code: Python's `opentelemetry-instrument`,
/// Node's `--require @opentelemetry/auto-instrumentations-node/register`, and
/// Go's compile-time `otel go build` (loongsuite-go-agent), which the
/// platform's own Go agents use (`oss/agents/weather/Dockerfile`).
const AUTO_INSTRUMENT_LAUNCHERS: &[&str] = &[
    "opentelemetry-instrument",
    "auto-instrumentations-node",
    "otel go build",
    "loongsuite-go-agent",
];

/// The LLM gateway refuses a call without the incoming `traceparent` with a
/// 403 (`oss/llm-router/src/routing/attribution.rs`), so an agent that calls
/// a model and never propagates cannot answer anything.
///
/// A model SDK call is a definite gap. A plain HTTP client call may go
/// anywhere — a weather API needs no `traceparent` — so it is `Unknown`, and
/// says what to check. Neither can be settled live without a real chat turn.
fn missing_traceparent(dir: &Path, code: &CodeFacts) -> Option<Finding> {
    if propagates(dir, code) {
        return None;
    }
    let evidence_may_be_unseen = !code.read_completely();
    if let Some(call) = code.llm_client_calls.first() {
        let outcome = if evidence_may_be_unseen {
            Outcome::Unknown
        } else {
            Outcome::Gap
        };
        return Some(
            Finding::in_source(
                id::NO_TRACEPARENT,
                outcome,
                format!(
                    "The code calls a model through {} and never turns on trace propagation.",
                    call.value
                ),
            )
            .at(call.at.clone()),
        );
    }
    code.http_client_calls.first().map(|call| {
        Finding::in_source(
            id::NO_TRACEPARENT,
            Outcome::Unknown,
            format!(
                "The code makes HTTP calls with {} and never turns on trace propagation. \
                 Calls to the LLM gateway, the MCP gateway or another agent will be refused.",
                call.value
            ),
        )
        .at(call.at.clone())
    })
}

/// Propagation turned on in the code, by an auto-instrumenting start
/// command, or by forwarding the `traceparent` header by hand.
fn propagates(dir: &Path, code: &CodeFacts) -> bool {
    let forwards_header_by_hand = code
        .value_strings
        .iter()
        .any(|s| s.value.eq_ignore_ascii_case("traceparent"));
    code.propagates_trace_context || forwards_header_by_hand || starts_auto_instrumented(dir)
}

/// The Dockerfile starts the agent under an OpenTelemetry launcher, which
/// sets up tracing and propagation from the env the platform injects.
pub(super) fn starts_auto_instrumented(dir: &Path) -> bool {
    std::fs::read_to_string(dir.join("Dockerfile")).is_ok_and(|dockerfile| {
        AUTO_INSTRUMENT_LAUNCHERS
            .iter()
            .any(|launcher| dockerfile.contains(launcher))
    })
}

// ------------------------------------------------------ direct peers ----

/// The path an A2A agent serves its card on. A literal URL to it is an
/// address of another agent.
const AGENT_CARD_PATH: &str = "/.well-known/agent";

/// The platform's agent proxy: the one right way to reach another agent.
const PLATFORM_AGENT_PATH: &str = "/api/agents/";

/// Agents are never reachable at a fixed address on the platform: every
/// agent-to-agent call goes through `/api/agents/{id}`, where flow limits and
/// observability are enforced. An address handed to an A2A client, or a
/// literal agent-card URL, is a fixed address.
///
/// An address that is only an env var's default is `Unknown`: the developer
/// may set the variable to the proxy address.
fn direct_peer_urls(code: &CodeFacts) -> Vec<Finding> {
    let card_urls = code.value_strings.iter().filter(|s| {
        host_and_path(&s.value).is_some_and(|(_, path)| path.starts_with(AGENT_CARD_PATH))
    });
    distinct(code.a2a_client_urls.iter().chain(card_urls))
        .into_iter()
        .filter(|url| !url.value.contains(PLATFORM_AGENT_PATH))
        .map(|url| {
            let is_default = code.env_read_defaults.contains(&url.value);
            let (outcome, detail) = if is_default {
                (
                    Outcome::Unknown,
                    format!(
                        "The code falls back to the fixed agent address {} when an env var is unset.",
                        url.value
                    ),
                )
            } else {
                (
                    Outcome::Gap,
                    format!("The code calls another agent at {}.", url.value),
                )
            };
            Finding::in_source(id::DIRECT_PEER_URL, outcome, detail).at(url.at.clone())
        })
        .collect()
}

/// The first fact for each distinct value, in order.
pub(super) fn distinct<'a>(facts: impl Iterator<Item = &'a Fact<String>>) -> Vec<&'a Fact<String>> {
    let mut seen = std::collections::HashSet::new();
    facts.filter(|f| seen.insert(f.value.as_str())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::{outcome, rule_ids};
    use crate::languages::python::facts_from_source;
    use std::fs;
    use tempfile::{TempDir, tempdir};

    fn dir_with_cmd(cmd: &str) -> TempDir {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("Dockerfile"),
            format!("FROM p\nCMD {cmd}\n"),
        )
        .unwrap();
        dir
    }

    fn check(src: &str) -> Vec<Finding> {
        let dir = dir_with_cmd("[\"python\", \"main.py\"]");
        collect(dir.path(), &facts_from_source(src))
    }

    /// The PRD's first example: an agent calling GPT with no propagation.
    #[test]
    fn a_model_call_without_propagation_is_a_gap() {
        let findings = check("from openai import OpenAI\nclient = OpenAI()\n");
        assert_eq!(rule_ids(&findings), [id::NO_TRACEPARENT]);
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert_eq!(findings[0].location.as_ref().map(|at| at.line), Some(2));
    }

    #[test]
    fn a_plain_http_call_without_propagation_is_unknown() {
        let findings = check("import requests\nrequests.post(url, json=body)\n");
        assert_eq!(rule_ids(&findings), [id::NO_TRACEPARENT]);
        assert_eq!(outcome(&findings), Outcome::Unknown);
    }

    #[test]
    fn instrumentation_in_code_is_propagation() {
        let src = "from openai import OpenAI\n\
                   from opentelemetry.instrumentation.openai import OpenAIInstrumentor\n\
                   OpenAIInstrumentor().instrument()\n\
                   client = OpenAI()\n";
        assert!(check(src).is_empty());
    }

    #[test]
    fn forwarding_the_header_by_hand_is_propagation() {
        let src = "import requests\n\
                   requests.post(url, headers={\"traceparent\": incoming})\n";
        assert!(check(src).is_empty());
    }

    #[test]
    fn an_auto_instrumenting_start_command_is_propagation() {
        let dir = dir_with_cmd("[\"opentelemetry-instrument\", \"python\", \"main.py\"]");
        let facts = facts_from_source("from openai import OpenAI\nclient = OpenAI()\n");
        assert!(collect(dir.path(), &facts).is_empty());
    }

    #[test]
    fn no_outbound_calls_need_no_propagation() {
        assert!(check("print('hello')\n").is_empty());
    }

    #[test]
    fn an_a2a_client_at_a_fixed_address_is_a_direct_peer_call() {
        let findings =
            check("resolver = A2ACardResolver(http, base_url=\"http://weather-agent:8000\")\n");
        assert_eq!(rule_ids(&findings), [id::DIRECT_PEER_URL]);
        assert_eq!(outcome(&findings), Outcome::Gap);
        assert!(findings[0].detail.contains("weather-agent"));
    }

    #[test]
    fn a_literal_agent_card_url_is_a_direct_peer_call() {
        let findings = check("CARD = \"http://localhost:9001/.well-known/agent-card.json\"\n");
        assert_eq!(rule_ids(&findings), [id::DIRECT_PEER_URL]);
    }

    #[test]
    fn the_platform_proxy_address_is_fine() {
        let src = "A2ACardResolver(http, base_url=\"https://nasiko.example/api/agents/42\")\n";
        assert!(check(src).is_empty());
    }

    #[test]
    fn a_fixed_address_used_only_as_a_default_is_unknown() {
        let src = "import os\n\
                   CARD = os.getenv(\"PEER_CARD\", \"http://peer:8000/.well-known/agent.json\")\n";
        let findings = check(src);
        assert_eq!(rule_ids(&findings), [id::DIRECT_PEER_URL]);
        assert_eq!(outcome(&findings), Outcome::Unknown);
    }
}
