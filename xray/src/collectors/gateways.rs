//! Rules about model and tool calls going through the platform's gateways,
//! where their cost and use are recorded. Both are warnings: the call works,
//! it just escapes FinOps and the MCP gateway's permissions.

use super::calls::distinct;
use super::urls::host_and_path;
use crate::facts::{CodeFacts, Fact};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

pub fn collect(code: &CodeFacts) -> Vec<Finding> {
    let mut findings = provider_addresses(code);
    findings.extend(key_literals(code));
    findings.extend(mcp_server_addresses(code));
    findings
}

// ------------------------------------------------------------- models ----

/// Model provider API hosts. The platform injects `OPENAI_BASE_URL` and the
/// other base URLs pointing at its own `/v1` gateway; a hardcoded provider
/// host goes around it.
const PROVIDER_HOSTS: &[&str] = &[
    "api.openai.com",
    "api.anthropic.com",
    "generativelanguage.googleapis.com",
];

/// How provider keys begin: OpenAI (`sk-`, `sk-proj-`), Anthropic
/// (`sk-ant-`), Google (`AIza`).
const KEY_PREFIXES: &[&str] = &["sk-", "AIza"];

/// Shorter strings with a key prefix are names or placeholders, not keys.
const MIN_KEY_LENGTH: usize = 20;

/// Shown in place of the line that holds a key: a finding never stores one.
const HIDDEN_SNIPPET: &str = "(line hidden: it holds a key)";

/// A provider host only used as an env var's default is fine on the
/// platform, which sets the variable.
fn provider_addresses(code: &CodeFacts) -> Vec<Finding> {
    let hardcoded = code.value_strings.iter().filter(|s| {
        !code.env_read_defaults.contains(&s.value)
            && host_and_path(&s.value).is_some_and(|(host, _)| PROVIDER_HOSTS.contains(&host))
    });
    distinct(hardcoded)
        .into_iter()
        .map(|url| {
            Finding::in_source(
                id::LLM_BYPASSES_GATEWAY,
                Outcome::Gap,
                format!("The code calls {} directly.", url.value),
            )
            .at(url.at.clone())
        })
        .collect()
}

/// A provider key written into the code bypasses the gateway's key, and is a
/// leaked secret besides. The finding names only the prefix, and hides the
/// line.
fn key_literals(code: &CodeFacts) -> Vec<Finding> {
    distinct(
        code.value_strings
            .iter()
            .filter(|s| looks_like_key(&s.value)),
    )
    .into_iter()
    .map(|key| {
        let prefix = KEY_PREFIXES
            .iter()
            .find(|p| key.value.starts_with(**p))
            .copied()
            .unwrap_or_default();
        let mut at = key.at.clone();
        at.snippet = HIDDEN_SNIPPET.to_string();
        Finding::in_source(
            id::LLM_BYPASSES_GATEWAY,
            Outcome::Gap,
            format!(
                "The code contains a provider key ({prefix}…) instead of using the injected one."
            ),
        )
        .at(at)
    })
    .collect()
}

fn looks_like_key(s: &str) -> bool {
    s.len() >= MIN_KEY_LENGTH
        && KEY_PREFIXES.iter().any(|p| s.starts_with(p))
        && !s.contains(char::is_whitespace)
}

// --------------------------------------------------------------- MCP ----

/// The MCP gateway's own path (`/api/mcp`, `MCP_GATEWAY_PATH` in
/// `oss/server/src/agents/deploy_env.rs`): an address on it is not a bypass.
const GATEWAY_MCP_PATH: &str = "/api/mcp";

/// Paths MCP servers are conventionally served on, for addresses written into
/// a client's config rather than passed to its constructor.
const MCP_PATH_ENDINGS: &[&str] = &["/mcp", "/mcp/", "/sse", "/sse/"];

fn mcp_server_addresses(code: &CodeFacts) -> Vec<Finding> {
    let configured = code
        .value_strings
        .iter()
        .filter(|s| looks_like_mcp_server(&s.value));
    distinct(code.mcp_client_urls.iter().chain(configured))
        .into_iter()
        .filter(|url| !is_gateway_or_default(url, code))
        .map(|url| {
            Finding::in_source(
                id::MCP_BYPASSES_GATEWAY,
                Outcome::Gap,
                format!(
                    "The code connects to the MCP server at {} directly.",
                    url.value
                ),
            )
            .at(url.at.clone())
        })
        .collect()
}

fn looks_like_mcp_server(s: &str) -> bool {
    host_and_path(s).is_some_and(|(_, path)| MCP_PATH_ENDINGS.iter().any(|end| path.ends_with(end)))
}

fn is_gateway_or_default(url: &Fact<String>, code: &CodeFacts) -> bool {
    url.value.contains(GATEWAY_MCP_PATH) || code.env_read_defaults.contains(&url.value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::rule_ids;
    use crate::languages::python::facts_from_source;

    fn check(src: &str) -> Vec<Finding> {
        collect(&facts_from_source(src))
    }

    #[test]
    fn a_hardcoded_provider_host_bypasses_the_gateway() {
        let findings = check("client = OpenAI(base_url=\"https://api.openai.com/v1\")\n");
        assert_eq!(rule_ids(&findings), [id::LLM_BYPASSES_GATEWAY]);
        assert!(findings[0].detail.contains("api.openai.com"));
    }

    /// The platform sets `OPENAI_BASE_URL`, so the default is never used.
    #[test]
    fn a_provider_host_as_an_env_default_is_fine() {
        let src =
            "import os\nbase = os.getenv(\"OPENAI_BASE_URL\", \"https://api.openai.com/v1\")\n";
        assert!(check(src).is_empty());
    }

    #[test]
    fn a_key_literal_is_reported_without_storing_it() {
        let key = "sk-proj-abcdefghijklmnopqrstuvwxyz0123";
        let findings = check(&format!("client = OpenAI(api_key=\"{key}\")\n"));
        assert_eq!(rule_ids(&findings), [id::LLM_BYPASSES_GATEWAY]);
        let finding = &findings[0];
        assert!(!finding.detail.contains(key));
        let at = finding.location.as_ref().unwrap();
        assert!(!at.snippet.contains(key));
        assert_eq!(at.line, 1);
    }

    #[test]
    fn short_or_spaced_strings_are_not_keys() {
        assert!(check("A = \"sk-short\"\nB = \"sk- this is a sentence of words\"\n").is_empty());
    }

    #[test]
    fn an_mcp_client_at_a_literal_address_bypasses_the_gateway() {
        let findings = check(
            "async with streamablehttp_client(\"http://tools.internal:9000/mcp\") as s:\n    pass\n",
        );
        assert_eq!(rule_ids(&findings), [id::MCP_BYPASSES_GATEWAY]);
    }

    #[test]
    fn an_mcp_address_in_client_config_is_found() {
        let src = "client = MultiServerMCPClient({\"t\": {\"url\": \"http://localhost:8931/sse\", \"transport\": \"sse\"}})\n";
        assert_eq!(rule_ids(&check(src)), [id::MCP_BYPASSES_GATEWAY]);
    }

    #[test]
    fn the_gateway_and_env_defaults_are_fine() {
        for src in [
            "streamablehttp_client(\"https://nasiko.example/api/mcp\")\n",
            "import os\nurl = os.getenv(\"MCP_GATEWAY_URL\", \"http://localhost:8080/mcp\")\n",
        ] {
            assert!(check(src).is_empty(), "{src}");
        }
    }
}
