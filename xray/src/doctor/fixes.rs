//! The change Doctor makes for each rule, one template per language. No model:
//! the same files and context always give the same edits. Every value written
//! comes from the context or the platform's own names, never a guess.
//!
//! A template returns `None` when it cannot make the change with certainty;
//! the proposal is then steps only.

use std::path::Path;

use super::docker as dockerfile;
use super::edit::FileEdit;
use super::syntax::{Literal, Wanted, sole_value};
use crate::collectors::packaging::declares_a_routed_port;
use crate::collectors::urls::host_and_path;
use crate::context::AnalysisContext;
use crate::facts::{CodeFacts, PortUse};
use crate::rules::id;
use crate::schema::{Finding, Language, Location};

/// What a template reads.
pub(crate) struct Inputs<'a> {
    pub dir: &'a Path,
    pub language: Language,
    pub code: Option<&'a CodeFacts>,
    pub context: &'a AnalysisContext,
}

impl Inputs<'_> {
    fn read(&self, file: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.join(file)).ok()
    }
}

/// The edits for `finding`, or `None` when this rule has no template for the
/// agent's language or the template cannot be sure.
pub(crate) fn edits_for(inputs: &Inputs, finding: &Finding) -> Option<Vec<FileEdit>> {
    match finding.rule_id.as_str() {
        id::BINDS_LOCALHOST_ONLY => listen_on_all(inputs, finding.location.as_ref()?),
        id::PORT_MISMATCH => listen_on_routed_port(inputs, finding.location.as_ref()?),
        id::NO_START_COMMAND => start_command(inputs),
        id::NO_TRACEPARENT | id::NO_SPAN_EXPORT => auto_instrument(inputs),
        id::LLM_BYPASSES_GATEWAY => gateway_base_url(inputs, finding.location.as_ref()?),
        id::MCP_BYPASSES_GATEWAY => mcp_gateway_url(inputs, finding.location.as_ref()?),
        id::HARDCODED_FILESYSTEM_PATH => under_workspace(inputs, finding.location.as_ref()?),
        id::DOCKERFILE_MISSING => new_dockerfile(inputs),
        id::NO_AGENT_CARD => new_agent_card(inputs),
        _ => None,
    }
}

// ------------------------------------------------------------ packaging ----

const LOOPBACK_HOSTS: &[&str] = &["127.0.0.1", "localhost", "::1"];

/// `packaging.binds_localhost_only`: the loopback address in the listen call
/// becomes `0.0.0.0`.
fn listen_on_all(inputs: &Inputs, at: &Location) -> Option<Vec<FileEdit>> {
    let source = inputs.read(&at.file)?;
    let mut places = LOOPBACK_HOSTS.iter().filter_map(|host| {
        sole_value(
            &at.file,
            &source,
            at.start_byte,
            at.end_byte,
            &Wanted::Host(host),
        )
    });
    let (start, end) = places.next()?;
    if places.next().is_some() {
        return None;
    }
    Some(vec![FileEdit::replace(
        &at.file,
        &source,
        start,
        end,
        "0.0.0.0".to_string(),
    )])
}

/// `packaging.port_mismatch`: the port written in the code (a literal, a
/// flag's default, an env var's fallback) becomes the port the platform calls,
/// and the Dockerfile declares it when it does not yet.
fn listen_on_routed_port(inputs: &Inputs, at: &Location) -> Option<Vec<FileEdit>> {
    let written = inputs.code?.ports.iter().find(|port| &port.at == at)?;
    let port = match &written.value {
        PortUse::Literal(port) => *port,
        PortUse::Flag { default, .. } | PortUse::EnvFallback { default, .. } => *default,
        PortUse::Unresolvable(_) => return None,
    };
    let routed = inputs.context.primary_port();
    let source = inputs.read(&at.file)?;
    let (start, end) = sole_value(
        &at.file,
        &source,
        at.start_byte,
        at.end_byte,
        &Wanted::Port(port),
    )?;
    let mut edits = vec![FileEdit::replace(
        &at.file,
        &source,
        start,
        end,
        routed.to_string(),
    )];
    if let Some(dockerfile) = inputs.read(DOCKERFILE)
        && !declares_a_routed_port(&dockerfile, inputs.context)
    {
        let expose = format!("EXPOSE {routed}");
        edits.push(match dockerfile::before_start_command(&dockerfile) {
            Some(line) => FileEdit::insert(DOCKERFILE, line, format!("{expose}\n")),
            None => FileEdit::insert(
                DOCKERFILE,
                dockerfile.len(),
                dockerfile::appended(&dockerfile, &expose),
            ),
        });
    }
    Some(edits)
}

const DOCKERFILE: &str = "Dockerfile";

/// The command that starts the agent, as a Dockerfile exec form, when it can
/// be told from the files: Python's entry file, a Node `start` script or entry
/// file. Compiled languages name a binary only their build knows.
fn start_argv(inputs: &Inputs) -> Option<Vec<String>> {
    let exists = |file: &&&str| inputs.dir.join(file).is_file();
    match inputs.language {
        Language::Python => crate::languages::python::ENTRYPOINTS
            .iter()
            .find(exists)
            .map(|entry| vec!["python".to_string(), entry.to_string()]),
        Language::JavaScript => {
            let package: Option<serde_json::Value> = inputs
                .read("package.json")
                .and_then(|text| serde_json::from_str(&text).ok());
            if package.is_some_and(|p| p["scripts"]["start"].is_string()) {
                return Some(vec!["npm".to_string(), "start".to_string()]);
            }
            ["index.js", "server.js", "main.js", "app.js", "index.mjs"]
                .iter()
                .find(exists)
                .map(|entry| vec!["node".to_string(), entry.to_string()])
        }
        _ => None,
    }
}

fn exec_form(argv: &[String]) -> String {
    serde_json::to_string(argv)
        .unwrap_or_default()
        .replace("\",\"", "\", \"")
}

/// `packaging.no_start_command`: a `CMD` that starts the agent's entry, when
/// the image copies the agent's folder in.
fn start_command(inputs: &Inputs) -> Option<Vec<FileEdit>> {
    let dockerfile = inputs.read(DOCKERFILE)?;
    if !dockerfile::copies_the_agent(&dockerfile) {
        return None;
    }
    let cmd = format!("CMD {}", exec_form(&start_argv(inputs)?));
    Some(vec![FileEdit::insert(
        DOCKERFILE,
        dockerfile.len(),
        dockerfile::appended(&dockerfile, &cmd),
    )])
}

/// A Dockerfile for an agent that has none, from the files it has: a draft,
/// since the base image and the install steps are the developer's choice.
fn new_dockerfile(inputs: &Inputs) -> Option<Vec<FileEdit>> {
    if inputs.dir.join(DOCKERFILE).exists() {
        return None;
    }
    let cmd = exec_form(&start_argv(inputs)?);
    let port = inputs.context.primary_port();
    let install = match inputs.language {
        Language::Python if inputs.dir.join("requirements.txt").is_file() => {
            "COPY requirements.txt .\nRUN pip install --no-cache-dir -r requirements.txt\n"
        }
        Language::Python => "",
        _ => "COPY package*.json ./\nRUN npm ci --omit=dev\n",
    };
    let base = match inputs.language {
        Language::Python => "python:3.12-slim",
        _ => "node:20-slim",
    };
    let text = format!("FROM {base}\nWORKDIR /app\n{install}COPY . .\nEXPOSE {port}\nCMD {cmd}\n");
    Some(vec![FileEdit::insert(DOCKERFILE, 0, text)])
}

// ------------------------------------------------------------- tracing ----

/// Python's OpenTelemetry launcher and what it needs installed.
const PYTHON_OTEL_INSTALL: &str = "RUN pip install --no-cache-dir opentelemetry-distro \
                                   opentelemetry-exporter-otlp && opentelemetry-bootstrap -a install\n";
const PYTHON_LAUNCHER: &str = "opentelemetry-instrument";

/// Node's auto-instrumentation, loaded before the agent's own code.
const NODE_OTEL_INSTALL: &str = "RUN npm install --no-save @opentelemetry/api @opentelemetry/auto-instrumentations-node\n\
     ENV NODE_OPTIONS=\"--require @opentelemetry/auto-instrumentations-node/register\"\n";

/// `calls.no_traceparent` and `observability.no_span_export`: start the agent
/// under OpenTelemetry's launcher, which propagates `traceparent` on every
/// outbound call and exports spans to the endpoint the platform injects
/// (`OTEL_EXPORTER_OTLP_ENDPOINT`), with no change to the agent's code.
///
/// Only where the Dockerfile already installs with pip or npm, so the launcher
/// lands in the environment the agent runs in.
fn auto_instrument(inputs: &Inputs) -> Option<Vec<FileEdit>> {
    let dockerfile = inputs.read(DOCKERFILE)?;
    let before_start = dockerfile::before_start_command(&dockerfile)?;
    match inputs.language {
        Language::Python if dockerfile::runs(&dockerfile, "pip install") => {
            let (at, exec) = dockerfile::launcher_position(&dockerfile)?;
            let launcher = if exec {
                format!("\"{PYTHON_LAUNCHER}\", ")
            } else {
                format!("{PYTHON_LAUNCHER} ")
            };
            Some(vec![
                FileEdit::insert(DOCKERFILE, before_start, PYTHON_OTEL_INSTALL.to_string()),
                FileEdit::insert(DOCKERFILE, at, launcher),
            ])
        }
        Language::JavaScript
            if (dockerfile::runs(&dockerfile, "npm ci")
                || dockerfile::runs(&dockerfile, "npm install"))
                && !dockerfile::sets_env(&dockerfile, "NODE_OPTIONS") =>
        {
            Some(vec![FileEdit::insert(
                DOCKERFILE,
                before_start,
                NODE_OTEL_INSTALL.to_string(),
            )])
        }
        _ => None,
    }
}

// ------------------------------------------------------------ gateways ----

/// The env var the platform sets to its gateway for a provider's base URL
/// (`nasiko_llm_router::inject_llm_env`), for a literal that is exactly that
/// base URL. A full endpoint URL is left to the developer: its path is the
/// SDK's business.
fn base_url_var(url: &str) -> Option<&'static str> {
    let (host, path) = host_and_path(url)?;
    let path = path.trim_end_matches('/');
    match (host, path) {
        ("api.openai.com", "/v1") => Some("OPENAI_BASE_URL"),
        ("api.anthropic.com", "") => Some("ANTHROPIC_BASE_URL"),
        ("generativelanguage.googleapis.com", "") => Some("GOOGLE_GEMINI_BASE_URL"),
        _ => None,
    }
}

/// `llm.bypasses_gateway`: a provider's base URL written in the code reads
/// the platform's env var instead, keeping the URL as the fallback so the
/// agent still runs where the variable is unset.
fn gateway_base_url(inputs: &Inputs, at: &Location) -> Option<Vec<FileEdit>> {
    let source = inputs.read(&at.file)?;
    let (literal, var) = sole_url(&source, at, base_url_var)?;
    read_env_instead(inputs, &at.file, &source, literal, var)
}

/// The env var through which the platform gives an agent its MCP gateway,
/// credential included, for clients that take only a URL
/// (`oss/server/src/sessions/identity.rs`).
const MCP_GATEWAY_URL_VAR: &str = "MCP_GATEWAY_CONNECT_URL";

/// `mcp.bypasses_gateway`, a draft: the MCP server's address reads the
/// gateway's env var. The developer registers the server as a connector
/// first, or the agent loses its tools.
fn mcp_gateway_url(inputs: &Inputs, at: &Location) -> Option<Vec<FileEdit>> {
    let source = inputs.read(&at.file)?;
    let (literal, var) = sole_url(&source, at, |_| Some(MCP_GATEWAY_URL_VAR))?;
    read_env_instead(inputs, &at.file, &source, literal, var)
}

/// The one URL string inside the code `at` points at (the string itself, or
/// the client call it is passed to) for which `var_for` names an env var.
fn sole_url(
    source: &str,
    at: &Location,
    var_for: impl Fn(&str) -> Option<&'static str>,
) -> Option<(Literal, &'static str)> {
    let mut urls = super::syntax::literals_within(&at.file, source, at.start_byte, at.end_byte)?
        .into_iter()
        .filter(|literal| literal.is_string)
        .filter_map(|literal| {
            let url = source.get(literal.value_start..literal.value_end)?;
            host_and_path(url)?;
            var_for(url).map(|var| (literal, var))
        });
    let first = urls.next()?;
    urls.next().is_none().then_some(first)
}

/// Replaces `literal` with a read of `var` that falls back to the literal,
/// in the file's language.
fn read_env_instead(
    inputs: &Inputs,
    file: &str,
    source: &str,
    literal: Literal,
    var: &str,
) -> Option<Vec<FileEdit>> {
    let written = source.get(literal.start..literal.end)?;
    let (read, import) = match inputs.language {
        Language::Python if file.ends_with(".py") => (
            format!("os.environ.get(\"{var}\", {written})"),
            python_import_os(file, source),
        ),
        Language::JavaScript => (format!("(process.env.{var} ?? {written})"), None),
        _ => return None,
    };
    let mut edits = vec![FileEdit::replace(
        file,
        source,
        literal.start,
        literal.end,
        read,
    )];
    edits.extend(import);
    Some(edits)
}

/// Where the platform keeps an agent's files across restarts, when the agent
/// is deployed with `--writable`.
const WORKSPACE: &str = "/workspace";

/// `config_env.hardcoded_filesystem_path`, a draft: the path moves under
/// `/workspace`, keeping its own folders. The developer deploys with
/// `--writable` and creates the folders the code expects.
fn under_workspace(inputs: &Inputs, at: &Location) -> Option<Vec<FileEdit>> {
    let source = inputs.read(&at.file)?;
    let literals = super::syntax::literals_within(&at.file, &source, at.start_byte, at.end_byte)?;
    let [literal] = literals.as_slice() else {
        return None;
    };
    let path = source.get(literal.value_start..literal.value_end)?;
    if !literal.is_string || !path.starts_with('/') || path.starts_with(WORKSPACE) {
        return None;
    }
    Some(vec![FileEdit::replace(
        &at.file,
        &source,
        literal.value_start,
        literal.value_end,
        format!("{WORKSPACE}{path}"),
    )])
}

/// `import os` for a Python file that does not have it: before its first
/// import (after any `from __future__`), or at the top after a shebang.
fn python_import_os(file: &str, source: &str) -> Option<FileEdit> {
    let imports_os = source.lines().any(|line| {
        line.strip_prefix("import ")
            .is_some_and(|names| names.split(',').any(|name| name.trim() == "os"))
    });
    if imports_os {
        return None;
    }
    let mut offset = 0;
    let mut at = None;
    let mut after_future = None;
    for line in source.split_inclusive('\n') {
        if line.starts_with("from __future__") {
            after_future = Some(offset + line.len());
        } else if at.is_none() && (line.starts_with("import ") || line.starts_with("from ")) {
            at = Some(offset);
        }
        offset += line.len();
    }
    let shebang_end = source
        .starts_with("#!")
        .then(|| source.find('\n').map_or(source.len(), |n| n + 1));
    let position = after_future.or(at).or(shebang_end).unwrap_or(0);
    Some(FileEdit::insert(file, position, "import os\n".to_string()))
}

// ---------------------------------------------------------- invocation ----

const CARD_FILE: &str = "AgentCard.json";

/// `invocation.no_agent_card`: an `AgentCard.json` with the fields that make
/// the agent routable and one skill for the developer to describe.
fn new_agent_card(inputs: &Inputs) -> Option<Vec<FileEdit>> {
    if inputs.dir.join(CARD_FILE).exists() {
        return None;
    }
    let name = inputs
        .dir
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("my-agent");
    let card = serde_json::json!({
        "name": name,
        "description": "Describe what this agent does.",
        "url": format!("http://localhost:{}/", inputs.context.primary_port()),
        "version": "1.0.0",
        "protocolVersion": "0.3.0",
        "preferredTransport": "JSONRPC",
        "capabilities": { "streaming": false },
        "defaultInputModes": ["text"],
        "defaultOutputModes": ["text"],
        "skills": [{
            "id": "main",
            "name": "Describe the skill",
            "description": "Describe one task this agent does, so the orchestrator can route to it.",
            "tags": []
        }]
    });
    let text = serde_json::to_string_pretty(&card).ok()? + "\n";
    Some(vec![FileEdit::insert(CARD_FILE, 0, text)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_providers_base_url_has_a_gateway_variable() {
        assert_eq!(
            base_url_var("https://api.openai.com/v1"),
            Some("OPENAI_BASE_URL")
        );
        assert_eq!(
            base_url_var("https://api.openai.com/v1/"),
            Some("OPENAI_BASE_URL")
        );
        assert_eq!(
            base_url_var("https://api.openai.com/v1/chat/completions"),
            None
        );
        assert_eq!(
            base_url_var("https://api.anthropic.com"),
            Some("ANTHROPIC_BASE_URL")
        );
        assert_eq!(base_url_var("https://example.com/v1"), None);
    }

    #[test]
    fn import_os_goes_before_the_first_import_and_after_future() {
        let plain = "\"\"\"Doc.\"\"\"\nimport sys\nx = 1\n";
        let edit = python_import_os("a.py", plain).unwrap();
        assert_eq!(edit.start_byte, plain.find("import sys").unwrap());

        let future = "from __future__ import annotations\nimport sys\n";
        let edit = python_import_os("a.py", future).unwrap();
        assert_eq!(edit.start_byte, future.find("import sys").unwrap());

        assert!(python_import_os("a.py", "import sys, os\n").is_none());
        let shebang = "#!/usr/bin/env python\nx = 1\n";
        assert_eq!(python_import_os("a.py", shebang).unwrap().start_byte, 22);
    }

    #[test]
    fn exec_form_is_json_with_spaces() {
        assert_eq!(
            exec_form(&["python".into(), "main.py".into()]),
            "[\"python\", \"main.py\"]"
        );
    }
}
