//! The Python reader: parses every `.py` file once (`ast`), then turns Python
//! idioms — which call starts a server, which reads the environment, which
//! sets up a tracer — into the language-neutral `CodeFacts` the rules read.
//!
//! Each idiom list is data here, so supporting another framework is one entry
//! and one test, never a change to a rule.

mod ast;

use std::collections::BTreeMap;
use std::path::Path;

use ast::{CallInfo, Literal, PySources};

use super::{LanguageReader, STATE_URL_VAR};
use crate::facts::{CodeFacts, Fact, LogSink, PortUse, Tracing, first_per_value};
use crate::schema::Language;
use crate::walk;

/// Matches the entrypoint set `validate_agent_zip` already accepts
/// (`oss/server/src/agents/upload.rs`), plus the manifest files a Python
/// project would plausibly ship without one of those exact entrypoint names
/// yet (e.g. a GitHub import mid-restructure).
pub(crate) const ENTRYPOINTS: &[&str] =
    &["main.py", "src/main.py", "src/__main__.py", "__main__.py"];
const MANIFESTS: &[&str] = &[
    "pyproject.toml",
    "requirements.txt",
    "setup.py",
    "setup.cfg",
];

pub struct PythonReader;

impl LanguageReader for PythonReader {
    fn language(&self) -> Language {
        Language::Python
    }

    fn detect(&self, dir: &Path) -> bool {
        ENTRYPOINTS.iter().any(|p| dir.join(p).exists())
            || MANIFESTS.iter().any(|p| dir.join(p).exists())
    }

    fn read(&self, dir: &Path) -> CodeFacts {
        let tree = walk::source_files(dir, &["py"]);
        let mut facts = facts_from_files(
            tree.files
                .iter()
                .map(|f| (f.path.as_str(), f.text.as_str())),
        );
        facts.unread = tree.stopped;
        facts
    }
}

/// Parses `(path, source)` pairs and gathers their facts.
pub(crate) fn facts_from_files<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> CodeFacts {
    let py = PySources {
        files: files
            .into_iter()
            .filter_map(|(path, source)| ast::parse_python(path, source))
            .collect(),
    };
    CodeFacts {
        unparsed_files: py
            .files
            .iter()
            .filter(|f| !f.parse_ok)
            .map(|f| f.path.clone())
            .collect(),
        value_strings: py.strings().cloned().collect(),
        bind_hosts: bind_hosts(&py),
        ports: port_uses(&py),
        required_env_reads: required_env_reads(&py),
        tracing: tracing(&py),
        log_sinks: log_sinks(&py),
        // The a2a SDK's own pattern (`oss/agents/translator/__main__.py`): the
        // type imported *and* constructed, under whatever name the import
        // bound. A class definition named `AgentCard` is never a call.
        agent_card_construction: py.imported_and_called("AgentCard").map(|c| c.at.clone()),
        llm_client_calls: client_calls(&py, LLM_MODULES, LLM_CONSTRUCTORS),
        http_client_calls: client_calls(&py, HTTP_MODULES, HTTP_CONSTRUCTORS),
        propagates_trace_context: propagates_trace_context(&py),
        a2a_client_urls: urls_passed_to(&py, A2A_CLIENTS),
        mcp_client_urls: urls_passed_to(&py, MCP_CLIENTS),
        env_read_defaults: env_read_defaults(&py),
        shared_state_writes: shared_state_writes(&py),
        uses_state_api: uses_state_api(&py),
        unread: None,
    }
}

// ---------------------------------------------------------------- ports ----

/// Server-start callees whose `port=` kwarg is a real bind port.
const SERVE_CALLS: &[&str] = &["run", "serve", "run_app", "create_server"];

/// CLI-flag registration callees whose `default=` is the effective port when
/// the flag is omitted — which is always, under the platform.
const FLAG_CALLS: &[&str] = &["option", "add_argument", "argument"];

/// Every place a port reaches a server, in reading order: calls first, then
/// `port = <literal>` assignments. A port that is an expression (an env read,
/// a variable) is not here — that is what the platform's own agents do. One
/// the parse cannot evaluate is `Unresolvable`, never a guessed value: both
/// shapes below were confirmed false passes when read as clean.
fn port_uses(py: &PySources) -> Vec<Fact<PortUse>> {
    let from_calls = py.calls().filter_map(|call| {
        port_use_in_call(call).map(|value| Fact {
            value,
            at: call.at.clone(),
        })
    });
    let from_assignments = py
        .assignments()
        .filter(|a| a.name == "port")
        .filter_map(|a| {
            let value = match &a.value {
                Literal::EnvDefault { .. } => port_of(&a.value),
                other => other.as_int().map(PortUse::Literal),
            }?;
            Some(Fact {
                value,
                at: a.at.clone(),
            })
        });
    from_calls.chain(from_assignments).collect()
}

/// The port a value gives: a number, or an env var with a numeric fallback.
fn port_of(value: &Literal) -> Option<PortUse> {
    match value {
        Literal::EnvDefault { var, default } => Some(PortUse::EnvFallback {
            var: var.clone(),
            default: *default,
        }),
        other => other.as_int_lenient().map(PortUse::Literal),
    }
}

fn port_use_in_call(call: &CallInfo) -> Option<PortUse> {
    let tail = call.callee_tail();
    if SERVE_CALLS.contains(&tail) {
        // `uvicorn.run(app, port=5000)` / `app.run(port="5000")`
        if let Some(value) = call.kwarg("port") {
            return port_of(value);
        }
        if call.has_splat {
            // `uvicorn.run(app, **CONFIG)` — the port may be in CONFIG.
            return Some(PortUse::Unresolvable("the server call forwards **kwargs"));
        }
        if call
            .positional
            .iter()
            .any(|p| p.as_int().is_some_and(is_plausible_port))
        {
            // `app.run("0.0.0.0", 5000)` — which positional is the port
            // depends on the callee's signature, which isn't knowable here.
            return Some(PortUse::Unresolvable(
                "the server call passes a port-like number positionally",
            ));
        }
    }
    // `@click.option("--port", default=5000)` / `default="5000"` — only when
    // this registration is for a port flag, so an unrelated `default=` can't
    // trip it. A quoted default is as hardcoded as a bare one.
    if FLAG_CALLS.contains(&tail)
        && let Some(flag) = call
            .positional
            .iter()
            .filter_map(Literal::as_str)
            .find(|s| is_port_flag(s))
    {
        return call
            .kwarg("default")
            .and_then(Literal::as_int_lenient)
            .map(|default| PortUse::Flag {
                name: flag.trim_start_matches('-').to_string(),
                default,
            });
    }
    None
}

/// Excludes small integers that are far more likely to be a worker count or a
/// backlog size than a port, keeping the positional heuristic from firing on
/// `app.run(app, 4)`.
fn is_plausible_port(n: i64) -> bool {
    (1024..=65535).contains(&n)
}

/// Literal listen addresses, in reading order: `uvicorn.run(app, host=...)`,
/// `@click.option("--host", default=...)`, then `host = "..."`. A host that is
/// an expression is not here.
fn bind_hosts(py: &PySources) -> Vec<Fact<String>> {
    let from_calls = py.calls().filter_map(|call| {
        let tail = call.callee_tail();
        // Port 0: the OS picks a free port, so it is a helper the platform never routes to, not the agent's server.
        let ephemeral = call.kwarg("port").and_then(Literal::as_int_lenient) == Some(0);
        let host = if ephemeral {
            None
        } else if SERVE_CALLS.contains(&tail) {
            call.kwarg("host")
        } else if FLAG_CALLS.contains(&tail)
            && call
                .positional
                .iter()
                .filter_map(Literal::as_str)
                .any(is_host_flag)
        {
            call.kwarg("default")
        } else {
            None
        };
        host.and_then(Literal::as_str).map(|value| Fact {
            value: value.to_string(),
            at: call.at.clone(),
        })
    });
    let from_assignments = py
        .assignments()
        .filter(|a| a.name.eq_ignore_ascii_case("host"))
        .filter_map(|a| {
            a.value.as_str().map(|value| Fact {
                value: value.to_string(),
                at: a.at.clone(),
            })
        });
    from_calls.chain(from_assignments).collect()
}

fn is_host_flag(s: &str) -> bool {
    let name = s.trim_start_matches('-');
    name == "host" || name.ends_with("-host") || name.ends_with("_host")
}

fn is_port_flag(s: &str) -> bool {
    let name = s.trim_start_matches('-');
    name == "port" || name.ends_with("-port") || name.ends_with("_port")
}

// ------------------------------------------------------------ env reads ----

/// Callees that read an environment variable by name: `os.getenv("X")`,
/// `os.environ.get("X")`. The subscript form `os.environ["X"]` isn't a call
/// and is collected separately by the parser.
const ENV_READ_CALLS: &[&str] = &["getenv", "environ.get"];

/// Does this callee name an env read, matched on dotted-path boundaries?
///
/// A bare `.ends_with(marker)` matched any identifier that merely *finishes*
/// with the marker, so a user-defined `force_getenv()` was reported as an env
/// read. Three accepted shapes, and nothing else:
///   `getenv("X")`         → the callee *is* the marker
///   `os.getenv("X")`      → final dotted segment is the marker
///   `os.environ.get("X")` → the marker is itself dotted, so it must match a
///                           whole trailing run of segments
fn is_env_read(callee: &str) -> bool {
    ENV_READ_CALLS.iter().any(|marker| {
        callee == *marker
            || callee
                .strip_suffix(marker)
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

/// Env var names read with no fallback, one per name at its first read,
/// sorted by name.
fn required_env_reads(py: &PySources) -> Vec<Fact<String>> {
    let from_calls = py
        .calls()
        .filter(|c| is_env_read(&c.callee))
        .filter(|c| !has_fallback(c))
        .filter_map(|call| {
            call.positional
                .first()
                .and_then(Literal::as_str)
                .map(|name| Fact {
                    value: name.to_string(),
                    at: call.at.clone(),
                })
        });
    // `os.environ["X"]` has no fallback by construction — it raises `KeyError`
    // if the variable is unset.
    let from_subscripts = py.env_subscripts().cloned();
    first_per_value(from_calls.chain(from_subscripts).collect())
}

/// A read with a fallback cannot fail on absence: `os.getenv(k, d)` and
/// `os.environ.get(k, d)` both return `d`. Every variable the platform's own
/// agents were flagged for turned out to have one, as a literal, an f-string
/// or a nested call. The parser records every positional (non-literals as
/// `Other`), so the count is a faithful arity check.
///
/// A splat may or may not carry a default, so it is not a fallback. `None`
/// written in the default position supplies nothing, so it is not one either.
fn has_fallback(call: &CallInfo) -> bool {
    !call.has_splat
        && call
            .positional
            .get(1)
            .or_else(|| call.kwarg("default"))
            .is_some_and(Literal::is_usable_default)
}

// --------------------------------------------------------------- tracing ----

/// Importing `opentelemetry` is not proof it is used — the platform's own
/// reference agent (`oss/agents/test-agent/src/telemetry.py`) pairs the
/// import with a real init call. Both halves are structural: a comment or
/// docstring naming `TracerProvider()` is never an import or a call.
const OTEL_IMPORT_PREFIX: &str = "opentelemetry";

/// Callee names that constitute real tracer setup, matched on the dotted
/// path or its final segment.
const OTEL_INIT_CALLS: &[&str] = &[
    "TracerProvider",
    "set_tracer_provider",
    "set_global_textmap",
    "add_span_processor",
];

fn tracing(py: &PySources) -> Tracing {
    Tracing {
        sdk_imported: py.imports_prefixed(OTEL_IMPORT_PREFIX),
        initialized: py.calls_any_named(OTEL_INIT_CALLS),
    }
}

// --------------------------------------------------------------- logging ----

/// Handlers that write log records to a file, matched on the final segment,
/// so `logging.FileHandler(...)` and `logging.handlers.RotatingFileHandler(...)`
/// both count.
const FILE_HANDLERS: &[&str] = &[
    "FileHandler",
    "RotatingFileHandler",
    "TimedRotatingFileHandler",
    "WatchedFileHandler",
];

fn log_sinks(py: &PySources) -> Vec<Fact<LogSink>> {
    py.calls()
        .filter_map(|call| {
            log_sink(call).map(|value| Fact {
                value,
                at: call.at.clone(),
            })
        })
        .collect()
}

/// `basicConfig(filename=...)` writes to a file; `basicConfig()` without one
/// installs a stderr handler.
fn log_sink(call: &CallInfo) -> Option<LogSink> {
    let tail = call.callee_tail();
    if FILE_HANDLERS.contains(&tail) {
        return Some(LogSink::File(call.callee.clone()));
    }
    match tail {
        "StreamHandler" => Some(LogSink::Stream),
        "basicConfig" if call.kwarg("filename").is_some() => {
            Some(LogSink::File(call.callee.clone()))
        }
        "basicConfig" => Some(LogSink::Stream),
        _ => None,
    }
}

// --------------------------------------------------------------- clients ----

/// Model provider SDKs, by the module a call goes through:
/// `openai.chat.completions.create(...)`, `litellm.completion(...)`.
const LLM_MODULES: &[&str] = &[
    "openai",
    "anthropic",
    "litellm",
    "google.generativeai",
    "google.genai",
    "mistralai",
    "cohere",
    "groq",
];

/// Model clients constructed from an imported name, including the
/// framework wrappers that call the provider themselves.
const LLM_CONSTRUCTORS: &[&str] = &[
    "OpenAI",
    "AsyncOpenAI",
    "AzureOpenAI",
    "AsyncAzureOpenAI",
    "Anthropic",
    "AsyncAnthropic",
    "ChatOpenAI",
    "AzureChatOpenAI",
    "ChatAnthropic",
    "ChatGoogleGenerativeAI",
    "GenerativeModel",
    "LiteLlm",
];

const HTTP_MODULES: &[&str] = &["requests", "httpx", "aiohttp", "urllib3", "urllib.request"];
const HTTP_CONSTRUCTORS: &[&str] = &["ClientSession", "AsyncClient"];

/// Calls through one of `modules` (imported) or to one of `constructors`
/// (imported under any name), in reading order.
fn client_calls(py: &PySources, modules: &[&str], constructors: &[&str]) -> Vec<Fact<String>> {
    let imported_modules: Vec<&str> = modules
        .iter()
        .copied()
        .filter(|module| py.imports_prefixed(module))
        .collect();
    let constructor_locals = py.local_names_for(constructors);
    py.calls()
        .filter(|call| {
            imported_modules
                .iter()
                .any(|module| call.callee.starts_with(&format!("{module}.")))
                || constructor_locals
                    .iter()
                    .any(|local| call.callee == *local || call.callee_tail() == *local)
        })
        .map(|call| Fact {
            value: call.callee.clone(),
            at: call.at.clone(),
        })
        .collect()
}

/// Evidence the code propagates trace context on outbound calls: an
/// instrumentor constructed (`RequestsInstrumentor().instrument()`), named
/// for a dynamic import (the platform's own `oss/agents/common/telemetry.py`
/// loads `"opentelemetry.instrumentation.httpx"` by name), imported, or a
/// manual `propagate.inject(headers)`.
fn propagates_trace_context(py: &PySources) -> bool {
    let instrumentor_called = py
        .calls()
        .any(|c| c.callee_tail().ends_with("Instrumentor"));
    let instrumentor_named = py.strings().any(|s| {
        s.value.starts_with("opentelemetry.instrumentation") || s.value.ends_with("Instrumentor")
    });
    let manual_inject = py.imports_prefixed("opentelemetry") && py.calls_named("inject");
    instrumentor_called
        || instrumentor_named
        || manual_inject
        || py.imports_prefixed("opentelemetry.instrumentation")
}

/// A2A clients and card resolvers that take a peer's address.
const A2A_CLIENTS: &[&str] = &["A2AClient", "A2ACardResolver", "RemoteA2aAgent"];

/// MCP clients that take a server's address.
const MCP_CLIENTS: &[&str] = &[
    "streamablehttp_client",
    "streamable_http_client",
    "sse_client",
    "MCPServerStreamableHttp",
    "MCPServerSse",
    "StreamableHTTPConnectionParams",
    "SseConnectionParams",
    "SseServerParams",
];

/// Literal `http(s)://` strings passed, positionally or by keyword, to a call
/// whose final segment is one of `callees`.
fn urls_passed_to(py: &PySources, callees: &[&str]) -> Vec<Fact<String>> {
    py.calls()
        .filter(|call| callees.contains(&call.callee_tail()))
        .flat_map(|call| {
            call.positional
                .iter()
                .chain(call.kwargs.iter().map(|(_, value)| value))
                .filter_map(Literal::as_str)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(|url| Fact {
                    value: url.to_string(),
                    at: call.at.clone(),
                })
        })
        .collect()
}

/// The string defaults of env reads: the value a fallback supplies.
fn env_read_defaults(py: &PySources) -> Vec<String> {
    py.calls()
        .filter(|c| is_env_read(&c.callee))
        .filter_map(|c| c.positional.get(1).or_else(|| c.kwarg("default")))
        .filter_map(Literal::as_str)
        .map(str::to_string)
        .collect()
}

// ----------------------------------------------------------------- state ----

/// Writes inside a function into a container the same file binds at module
/// level, one per container at its first write. A name is matched within its
/// own file only: another file's `history` is a different object.
fn shared_state_writes(py: &PySources) -> Vec<Fact<String>> {
    let mut first_write: BTreeMap<(String, String), Fact<String>> = BTreeMap::new();
    for file in &py.files {
        for write in &file.function_writes {
            let shared = file
                .module_containers
                .iter()
                .any(|c| c.value == write.value);
            if shared {
                first_write
                    .entry((file.path.clone(), write.value.clone()))
                    .or_insert_with(|| write.clone());
            }
        }
    }
    first_write.into_values().collect()
}

/// The platform's Python state libraries, vendored next to an agent's main
/// module (`oss/agents/common/nasiko_state.py`, `nasiko_adk_sessions.py`).
const STATE_LIBRARIES: &[&str] = &["nasiko_state", "nasiko_adk_sessions"];

fn uses_state_api(py: &PySources) -> bool {
    py.strings().any(|s| s.value == STATE_URL_VAR)
        || STATE_LIBRARIES.iter().any(|lib| py.imports_prefixed(lib))
}

/// Test helper: the facts of one `main.py`.
#[cfg(test)]
pub(crate) fn facts_from_source(source: &str) -> CodeFacts {
    facts_from_files([("main.py", source)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hardcoded_port_is_reported_with_its_line() {
        let facts = facts_from_source("import uvicorn\nuvicorn.run(app, port=5000)\n");
        assert_eq!(facts.ports[0].value, PortUse::Literal(5000));
        let at = &facts.ports[0].at;
        assert_eq!((at.file.as_str(), at.line), ("main.py", 2));
    }

    #[test]
    fn an_env_port_with_a_fallback_is_a_port_use() {
        let facts = facts_from_source(
            "uvicorn.run(app, port=int(os.getenv(\"APP_PORT\", \"5000\")))\nport = os.getenv(\"WEB_PORT\") or 7000\n",
        );
        let values: Vec<PortUse> = facts.ports.iter().map(|p| p.value.clone()).collect();
        assert_eq!(
            values,
            [
                PortUse::EnvFallback {
                    var: "APP_PORT".into(),
                    default: 5000
                },
                PortUse::EnvFallback {
                    var: "WEB_PORT".into(),
                    default: 7000
                },
            ]
        );
    }

    #[test]
    fn calls_come_before_assignments_in_port_uses() {
        let facts = facts_from_source("port = 9091\nuvicorn.run(app, port=5000)\n");
        let values: Vec<PortUse> = facts.ports.iter().map(|p| p.value.clone()).collect();
        assert_eq!(values, [PortUse::Literal(5000), PortUse::Literal(9091)]);
    }

    #[test]
    fn an_env_read_is_reported_once_at_its_first_read() {
        let facts = facts_from_files([
            ("a.py", "import os\nos.environ[\"TOKEN\"]\n"),
            (
                "b.py",
                "import os\nos.getenv(\"TOKEN\")\nos.getenv(\"ALPHA\")\n",
            ),
        ]);
        let reads: Vec<(&str, &str)> = facts
            .required_env_reads
            .iter()
            .map(|r| (r.value.as_str(), r.at.file.as_str()))
            .collect();
        assert_eq!(reads, [("ALPHA", "b.py"), ("TOKEN", "a.py")]);
    }

    #[test]
    fn an_agent_card_built_under_an_alias_is_found() {
        let facts =
            facts_from_source("from a2a.types import AgentCard as Card\ncard = Card(name=\"x\")\n");
        assert_eq!(facts.agent_card_construction.map(|at| at.line), Some(2));
    }

    #[test]
    fn a_file_that_does_not_parse_is_named() {
        let facts = facts_from_files([("ok.py", "x = 1\n"), ("bad.py", "def broken(:\n")]);
        assert_eq!(facts.unparsed_files, ["bad.py"]);
    }

    #[test]
    fn model_and_http_clients_are_told_apart() {
        let facts = facts_from_source(
            "import requests\n\
             from openai import OpenAI as Client\n\
             client = Client()\n\
             requests.post(\"https://example.com\")\n",
        );
        let llm: Vec<&str> = facts
            .llm_client_calls
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        let http: Vec<&str> = facts
            .http_client_calls
            .iter()
            .map(|c| c.value.as_str())
            .collect();
        assert_eq!(llm, ["Client"]);
        assert_eq!(http, ["requests.post"]);
    }

    /// A model SDK name that is never imported is someone else's class.
    #[test]
    fn a_constructor_that_is_not_imported_is_not_a_client() {
        let facts = facts_from_source("class OpenAI:\n    pass\nOpenAI()\n");
        assert!(facts.llm_client_calls.is_empty());
    }

    /// The platform's own agents load their instrumentors by name.
    #[test]
    fn propagation_counts_instrumentors_called_named_or_injected() {
        for src in [
            "from opentelemetry.instrumentation.requests import RequestsInstrumentor\nRequestsInstrumentor().instrument()\n",
            "_try_instrument(\"opentelemetry.instrumentation.httpx\", \"HTTPXClientInstrumentor\")\n",
            "from opentelemetry import propagate\npropagate.inject(headers)\n",
        ] {
            assert!(facts_from_source(src).propagates_trace_context, "{src}");
        }
        assert!(!facts_from_source("import requests\nrequests.get(u)\n").propagates_trace_context);
    }

    #[test]
    fn urls_given_to_a2a_and_mcp_clients_are_collected() {
        let facts = facts_from_source(
            "resolver = A2ACardResolver(client, base_url=\"http://weather-agent:8000\")\n\
             async with streamablehttp_client(\"http://localhost:9000/mcp\") as s:\n\
             \x20\x20\x20\x20pass\n",
        );
        assert_eq!(facts.a2a_client_urls[0].value, "http://weather-agent:8000");
        assert_eq!(facts.mcp_client_urls[0].value, "http://localhost:9000/mcp");
    }

    #[test]
    fn a_module_dict_written_in_a_function_is_shared_state() {
        let facts = facts_from_source(
            "SESSIONS = {}\n\
             def handle(user, msg):\n\
             \x20\x20\x20\x20SESSIONS[user] = msg\n\
             \x20\x20\x20\x20SESSIONS[user] = msg\n",
        );
        assert_eq!(facts.shared_state_writes.len(), 1);
        assert_eq!(facts.shared_state_writes[0].at.line, 3);
    }

    #[test]
    fn detects_python_via_requirements_txt() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("requirements.txt"), "fastapi\n").unwrap();
        assert!(PythonReader.detect(dir.path()));
    }
}
