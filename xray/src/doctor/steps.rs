//! What a developer does by hand for each rule: the steps every proposal
//! carries, so "fix it myself" and a Guide say the same thing.

use crate::context::AnalysisContext;
use crate::rules::{self, id};

/// The steps for `rule_id`, written for this deploy's port. A rule with no
/// steps of its own gets its message.
pub(crate) fn for_rule(rule_id: &str, context: &AnalysisContext) -> Vec<String> {
    let port = context.primary_port();
    let steps: &[&str] = match rule_id {
        id::DOCKERFILE_MISSING => &[
            "Add a file named Dockerfile at the root of the agent's folder.",
            "Start it with FROM and a base image for your language.",
            "Copy the agent's files in, install its dependencies, and end with a CMD that starts it.",
        ],
        id::NO_START_COMMAND => &[
            "Add a CMD line to the end of the Dockerfile that starts the agent, for example CMD [\"python\", \"main.py\"].",
        ],
        id::IMAGE_WRONG_ARCH => &[
            "Build the image for linux/amd64: docker build --platform linux/amd64 .",
            "Push it again, then deploy it.",
        ],
        id::PORT_MISMATCH => &[
            "Listen on the port in the PORT environment variable; the platform sets it.",
            "Where a fixed port is needed, use the port the platform calls.",
        ],
        id::BINDS_LOCALHOST_ONLY => {
            &["Listen on 0.0.0.0, not 127.0.0.1 or localhost, so the platform can reach the agent."]
        }
        id::SLOW_STARTUP => &[
            "Start the server first; load models, download files and warm caches after it is listening.",
            "Serve the agent card before any slow work.",
        ],
        id::NO_AGENT_CARD => &[
            "Add an AgentCard.json with name, description, version, protocolVersion, preferredTransport and skills.",
            "Serve it at /.well-known/agent-card.json from the agent's A2A server.",
        ],
        id::CARD_WITHOUT_SKILLS => &[
            "Add at least one skill to the agent card: an id, a name, and a description of a task the agent does.",
        ],
        id::NO_TRACEPARENT => &[
            "Start the agent under OpenTelemetry's launcher (opentelemetry-instrument for Python, \
             @opentelemetry/auto-instrumentations-node/register for Node), or",
            "forward the incoming traceparent header on every call to a model, a tool or another agent.",
        ],
        id::DIRECT_PEER_URL => &[
            "Look up the other agent's id on the platform.",
            "Call it through the platform at /api/agents/{id} instead of its own address.",
        ],
        id::LLM_BYPASSES_GATEWAY => &[
            "Read the provider's base URL from its environment variable (OPENAI_BASE_URL, ANTHROPIC_BASE_URL, \
             GOOGLE_GEMINI_BASE_URL); the platform points it at its gateway.",
            "Read API keys from the environment, never from the code.",
        ],
        id::MCP_BYPASSES_GATEWAY => &[
            "Register the MCP server as a connector on the platform.",
            "Connect to MCP_GATEWAY_URL with the MCP_GATEWAY_TOKEN header, or to MCP_GATEWAY_CONNECT_URL.",
        ],
        id::STATE_MEMORY_ONLY => &[
            "Keep state through the agent state API (NASIKO_STATE_URL), or",
            "set the agent's parking to resident so it is never stopped while idle.",
        ],
        id::HARDCODED_FILESYSTEM_PATH => &[
            "Deploy the agent with --writable.",
            "Write files under /workspace, which is kept across restarts, and create the folders the code expects there.",
        ],
        id::LOGGING_FILE_ONLY => &["Send logs to stdout or stderr, not only to a file."],
        id::NO_SPAN_EXPORT => &[
            "Start the agent under OpenTelemetry's launcher, or set up a tracer provider that exports over OTLP.",
            "The platform sets OTEL_EXPORTER_OTLP_ENDPOINT for every agent.",
        ],
        id::UNKNOWN_ENV_VAR => {
            &["Set the variable with nasiko secrets, or give the read a fallback."]
        }
        _ => &[],
    };
    if steps.is_empty() {
        return rules::rule(rule_id)
            .map(|spec| vec![spec.message.to_string()])
            .unwrap_or_default();
    }
    steps
        .iter()
        .map(|step| step.replace("the port the platform calls", &format!("port {port}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_rule_with_doctor_help_has_steps() {
        for spec in rules::RULES.iter().filter(|spec| spec.doctor.is_some()) {
            assert!(
                !for_rule(spec.id, &AnalysisContext::local()).is_empty(),
                "{}",
                spec.id
            );
        }
    }

    #[test]
    fn the_port_step_names_the_routed_port() {
        let steps = for_rule(id::PORT_MISMATCH, &AnalysisContext::local()).join(" ");
        assert!(steps.contains("port 8000"), "{steps}");
    }
}
