//! The JavaScript and TypeScript reader: parses every `.js .mjs .cjs .jsx .ts
//! .mts .cts .tsx` file once (`ast`), then turns Node idioms — `app.listen`,
//! `process.env`, `new OpenAI()`, a winston file transport — into the same
//! `CodeFacts` the Python reader produces.
//!
//! As in the Python reader, each idiom list is data, so supporting another
//! framework is one entry and one test.

mod ast;

use std::collections::BTreeMap;
use std::path::Path;

use ast::{Binding, CallInfo, DEFAULT_EXPORT, Dialect, JsFile, Literal, NAMESPACE, SPREAD_KEY};

use super::{LanguageReader, STATE_URL_VAR};
use crate::facts::{CodeFacts, Fact, LogSink, PortUse, Tracing, first_per_value};
use crate::schema::Language;
use crate::walk;

/// Files that mark a JavaScript or TypeScript project. Python is tried
/// first, so a Python agent that ships a `package.json` for a front end is
/// still read as Python.
const PROJECT_FILES: &[&str] = &["package.json", "tsconfig.json", "deno.json", "deno.jsonc"];

/// Entry files a project without a manifest would plausibly start from.
const ENTRYPOINTS: &[&str] = &[
    "index.js",
    "index.mjs",
    "index.ts",
    "server.js",
    "server.ts",
    "main.js",
    "main.ts",
    "app.js",
    "app.ts",
    "src/index.js",
    "src/index.ts",
    "src/server.ts",
    "src/main.ts",
];

const EXTENSIONS: &[&str] = &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx"];

pub struct JavaScriptReader;

impl LanguageReader for JavaScriptReader {
    fn language(&self) -> Language {
        Language::JavaScript
    }

    fn detect(&self, dir: &Path) -> bool {
        PROJECT_FILES
            .iter()
            .chain(ENTRYPOINTS)
            .any(|p| dir.join(p).exists())
    }

    fn read(&self, dir: &Path) -> CodeFacts {
        let tree = walk::source_files(dir, EXTENSIONS);
        let package_json = std::fs::read_to_string(dir.join("package.json")).ok();
        let mut facts = facts_from_files(
            tree.files
                .iter()
                .map(|f| (f.path.as_str(), f.text.as_str())),
            package_json.as_deref(),
        );
        facts.unread = tree.stopped;
        facts
    }
}

/// Parses `(path, source)` pairs and gathers their facts. `package_json` is
/// the project's manifest, read for the scripts that start the agent.
pub(crate) fn facts_from_files<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
    package_json: Option<&str>,
) -> CodeFacts {
    let js = JsSources {
        files: files
            .into_iter()
            .filter_map(|(path, source)| ast::parse(path, source, Dialect::for_path(path)?))
            .collect(),
    };
    let launcher = scripts_auto_instrument(package_json);
    CodeFacts {
        unparsed_files: js
            .files
            .iter()
            .filter(|f| !f.parse_ok)
            .map(|f| f.path.clone())
            .collect(),
        value_strings: js.strings().cloned().collect(),
        bind_hosts: bind_hosts(&js),
        ports: port_uses(&js),
        required_env_reads: required_env_reads(&js),
        tracing: tracing(&js, launcher),
        log_sinks: log_sinks(&js),
        agent_card_construction: js
            .files
            .iter()
            .flat_map(|f| f.agent_cards.first())
            .next()
            .cloned(),
        llm_client_calls: client_calls(&js, LLM_CLIENTS),
        http_client_calls: http_client_calls(&js),
        propagates_trace_context: launcher || propagates_trace_context(&js),
        a2a_client_urls: urls_passed_to(&js, A2A_CLIENTS),
        mcp_client_urls: urls_passed_to(&js, MCP_CLIENTS),
        env_read_defaults: js
            .files
            .iter()
            .flat_map(|f| f.env_defaults.iter().cloned())
            .collect(),
        shared_state_writes: shared_state_writes(&js),
        uses_state_api: uses_state_api(&js),
        unread: None,
    }
}

/// Every parsed file of one agent.
struct JsSources {
    files: Vec<JsFile>,
}

impl JsSources {
    fn calls(&self) -> impl Iterator<Item = &CallInfo> {
        self.files.iter().flat_map(|f| f.calls.iter())
    }

    fn strings(&self) -> impl Iterator<Item = &Fact<String>> {
        self.files.iter().flat_map(|f| f.strings.iter())
    }

    /// Does any file load `module`, or a path inside it (`openai/resources`)?
    fn imports(&self, module: &str) -> bool {
        self.files
            .iter()
            .flat_map(|f| f.imports.iter())
            .any(|m| is_module(m, module))
    }

    fn imports_prefixed(&self, prefix: &str) -> bool {
        self.files
            .iter()
            .flat_map(|f| f.imports.iter())
            .any(|m| m.starts_with(prefix))
    }

    /// Calls paired with the file they are in, for idioms bound per file.
    fn calls_with_file(&self) -> impl Iterator<Item = (&JsFile, &CallInfo)> {
        self.files
            .iter()
            .flat_map(|f| f.calls.iter().map(move |c| (f, c)))
    }
}

/// `m` is `module` or a path inside it. Node's `node:` prefix is ignored.
fn is_module(m: &str, module: &str) -> bool {
    let m = m.strip_prefix("node:").unwrap_or(m);
    m == module
        || m.strip_prefix(module)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The module and exported name a call goes through, when its callee starts
/// at an imported binding: `new OpenAI()` after `import OpenAI from
/// "openai"` is `("openai", "default")`; `http.request()` after `import http
/// from "node:http"` is `("http", "request")`, the member a default or
/// namespace import is called through.
fn resolve<'f>(file: &'f JsFile, call: &'f CallInfo) -> Option<(&'f str, &'f str)> {
    let root = call.callee_root();
    let binding: &Binding = file.bindings.iter().find(|b| b.local == root)?;
    let module = binding
        .module
        .strip_prefix("node:")
        .unwrap_or(&binding.module);
    let through_member = binding.imported == DEFAULT_EXPORT || binding.imported == NAMESPACE;
    let name = match call.callee.split('.').nth(1) {
        Some(member) if through_member => member,
        _ => binding.imported.as_str(),
    };
    Some((module, name))
}

// ---------------------------------------------------------------- ports ----

/// `server.listen(port, host)` and `server.listen({ port, host })`: Node's
/// `http`, Express, Koa, Fastify, NestJS.
const LISTEN_CALLS: &[&str] = &["listen"];

/// `serve({ fetch, port, hostname })`: Hono's Node server, `Bun.serve`,
/// `Deno.serve`.
const SERVE_CALLS: &[&str] = &["serve"];

/// Flag registrations whose default is the port when the flag is omitted,
/// which is always under the platform: commander's `.option(flags, desc,
/// default)` and yargs' `.option(name, { default })`.
const FLAG_CALLS: &[&str] = &["option"];

/// The keys a listen or serve options object names its address with.
const HOST_KEYS: &[&str] = &["host", "hostname"];

/// Every place a port reaches a server, in reading order: calls first, then
/// `const port = <number>`. A port read from `process.env.PORT`, with or
/// without a fallback, is not here: the platform always sets `PORT`
/// (`oss/server/src/agents/mod.rs`).
fn port_uses(js: &JsSources) -> Vec<Fact<PortUse>> {
    let from_calls = js.calls().filter_map(|call| {
        port_use_in_call(call).map(|value| Fact {
            value,
            at: call.at.clone(),
        })
    });
    let from_declarations = js
        .files
        .iter()
        .flat_map(|f| f.declarations.iter())
        .filter(|d| d.name.eq_ignore_ascii_case("port"))
        .filter_map(|d| {
            let value = match &d.value {
                Literal::EnvDefault { .. } => port_of(&d.value),
                other => other.as_int().map(PortUse::Literal),
            }?;
            Some(Fact {
                value,
                at: d.at.clone(),
            })
        });
    from_calls.chain(from_declarations).collect()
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
    if LISTEN_CALLS.contains(&tail) || SERVE_CALLS.contains(&tail) {
        if let Some(options) = call.object_arg() {
            return match options.property("port") {
                Some(port) => port_of(port),
                None if options.property(SPREAD_KEY).is_some() => Some(PortUse::Unresolvable(
                    "the listen options are spread from another object",
                )),
                None => None,
            };
        }
        if LISTEN_CALLS.contains(&tail) {
            // `listen(5000)`: Node's first argument is the port. A path (a
            // Unix socket) is not a number and is not here.
            if let Some(port) = call.positional.first().and_then(port_of) {
                return Some(port);
            }
            if call.has_spread {
                return Some(PortUse::Unresolvable(
                    "the listen call spreads its arguments",
                ));
            }
        }
        return None;
    }
    if FLAG_CALLS.contains(&tail) {
        let (name, default) = flag_default(call, is_port_flag)?;
        return default.as_int_lenient().map(|default| PortUse::Flag {
            name: name.to_string(),
            default,
        });
    }
    None
}

/// The name and default of a flag registration for a flag `is_flag`
/// accepts: commander's third argument, or yargs' `default` option.
fn flag_default(call: &CallInfo, is_flag: fn(&str) -> bool) -> Option<(&str, &Literal)> {
    let flags = call.positional.first().and_then(Literal::as_str)?;
    let name = flag_names(flags).find(|name| is_flag(name))?;
    let default = call
        .positional
        .get(2)
        .or_else(|| call.positional.get(1).and_then(|o| o.property("default")))?;
    Some((name, default))
}

/// The names in a commander flags string: `"-p, --port <number>"` names `p`
/// and `port`.
fn flag_names(flags: &str) -> impl Iterator<Item = &str> {
    flags
        .split([',', ' ', '|'])
        .filter(|part| !part.starts_with('<') && !part.starts_with('['))
        .map(|part| part.trim_start_matches('-'))
        .filter(|name| !name.is_empty())
}

fn is_port_flag(name: &str) -> bool {
    name == "port" || name.ends_with("-port") || name.ends_with("_port")
}

fn is_host_flag(name: &str) -> bool {
    name == "host" || name.ends_with("-host") || name.ends_with("_host")
}

/// Literal listen addresses, in reading order: `listen(port, "127.0.0.1")`,
/// a listen or serve options object's `host`, a host flag's default, then
/// `const host = "..."`.
///
/// Fastify is the one server here whose default is not every interface: its
/// `listen` binds `localhost` unless given a host, the best-known way a Node
/// agent works on a laptop and not in a container. A call with no host in a
/// file that loads Fastify is recorded as `localhost`.
fn bind_hosts(js: &JsSources) -> Vec<Fact<String>> {
    let from_calls = js.calls_with_file().filter_map(|(file, call)| {
        let host = call_bind_host(file, call)?;
        Some(Fact {
            value: host,
            at: call.at.clone(),
        })
    });
    let from_declarations = js
        .files
        .iter()
        .flat_map(|f| f.declarations.iter())
        .filter(|d| d.name.eq_ignore_ascii_case("host"))
        .filter_map(|d| {
            d.value.as_str().map(|value| Fact {
                value: value.to_string(),
                at: d.at.clone(),
            })
        });
    from_calls.chain(from_declarations).collect()
}

/// The module whose `listen` binds `localhost` by default.
const LOCALHOST_DEFAULT_SERVER: &str = "fastify";
const LOCALHOST: &str = "localhost";

fn call_bind_host(file: &JsFile, call: &CallInfo) -> Option<String> {
    let tail = call.callee_tail();
    // Port 0: the OS picks a free port, so it is a helper the platform never routes to, not the agent's server.
    if port_use_in_call(call) == Some(PortUse::Literal(0)) {
        return None;
    }
    if LISTEN_CALLS.contains(&tail) || SERVE_CALLS.contains(&tail) {
        let options = call.object_arg();
        let named = options.and_then(|o| HOST_KEYS.iter().find_map(|k| o.property(k)));
        let positional = LISTEN_CALLS
            .contains(&tail)
            .then(|| call.positional.get(1))
            .flatten()
            .filter(|_| options.is_none());
        if let Some(host) = named.or(positional) {
            return host.as_str().map(str::to_string);
        }
        let may_set_host =
            call.has_spread || options.and_then(|o| o.property(SPREAD_KEY)).is_some();
        let fastify_listen = LISTEN_CALLS.contains(&tail)
            && file
                .imports
                .iter()
                .any(|m| is_module(m, LOCALHOST_DEFAULT_SERVER));
        return (fastify_listen && !may_set_host).then(|| LOCALHOST.to_string());
    }
    if FLAG_CALLS.contains(&tail) {
        return flag_default(call, is_host_flag)
            .and_then(|(_, default)| default.as_str())
            .map(str::to_string);
    }
    None
}

// ------------------------------------------------------------ env reads ----

/// Env var names read with nothing to fall back to, one per name at its
/// first read, sorted by name.
fn required_env_reads(js: &JsSources) -> Vec<Fact<String>> {
    let reads = js
        .files
        .iter()
        .flat_map(|f| f.env_reads.iter())
        .filter(|r| !r.guarded)
        .map(|r| Fact {
            value: r.name.clone(),
            at: r.at.clone(),
        })
        .collect();
    first_per_value(reads)
}

// --------------------------------------------------------------- tracing ----

const OTEL_PACKAGE_PREFIX: &str = "@opentelemetry/";

/// Node's zero-code setup: loading this module starts the OpenTelemetry SDK
/// with every instrumentation, configured from the env the platform injects.
const AUTO_INSTRUMENT_REGISTER: &str = "@opentelemetry/auto-instrumentations-node/register";

/// Calls that set up span export: the Node SDK, a tracer provider, or
/// registering one.
const OTEL_INIT_CALLS: &[&str] = &[
    "NodeSDK",
    "NodeTracerProvider",
    "BasicTracerProvider",
    "setGlobalTracerProvider",
    "setGlobalPropagator",
    "addSpanProcessor",
];

fn tracing(js: &JsSources, launcher: bool) -> Tracing {
    let registered = js.imports(AUTO_INSTRUMENT_REGISTER);
    Tracing {
        sdk_imported: launcher || js.imports_prefixed(OTEL_PACKAGE_PREFIX),
        initialized: launcher
            || registered
            || js
                .calls()
                .any(|c| OTEL_INIT_CALLS.contains(&c.callee_tail())),
    }
}

/// A `package.json` script that starts node with the auto-instrumentation
/// launcher: `node --require @opentelemetry/auto-instrumentations-node/register
/// index.js`. The Dockerfile's own launcher is checked by the rules.
fn scripts_auto_instrument(package_json: Option<&str>) -> bool {
    let Some(manifest) =
        package_json.and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
    else {
        return false;
    };
    manifest
        .get("scripts")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|scripts| {
            scripts
                .values()
                .filter_map(serde_json::Value::as_str)
                .any(|script| script.contains(AUTO_INSTRUMENT_REGISTER))
        })
}

/// Evidence the code propagates trace context on outbound calls: Node's
/// auto-instrumentations (which include `http` and `undici`, so `fetch`), an
/// instrumentation constructed (`new HttpInstrumentation()`), an OpenTelemetry
/// `propagation.inject`, or a `traceparent` key set by hand.
fn propagates_trace_context(js: &JsSources) -> bool {
    let auto = js.imports("@opentelemetry/auto-instrumentations-node");
    let instrumentation = js.calls().any(|c| {
        let tail = c.callee_tail();
        tail.ends_with("Instrumentation")
            || tail == "getNodeAutoInstrumentations"
            || tail == "registerInstrumentations"
    });
    let manual_inject = js.imports_prefixed(OTEL_PACKAGE_PREFIX)
        && js
            .calls()
            .any(|c| c.callee_tail() == "inject" && c.callee.contains("propagation"));
    let by_hand = js.files.iter().any(|f| f.sets_traceparent);
    auto || instrumentation || manual_inject || by_hand
}

// --------------------------------------------------------------- logging ----

fn log_sinks(js: &JsSources) -> Vec<Fact<LogSink>> {
    js.calls_with_file()
        .filter_map(|(file, call)| {
            log_sink(file, call).map(|value| Fact {
                value,
                at: call.at.clone(),
            })
        })
        .collect()
}

/// winston's transports (`new winston.transports.File(...)`, the
/// daily-rotate-file transport) and pino (`pino()` writes to stdout,
/// `pino.destination("/path")` to a file). `console.log` is not a sink here,
/// as `print()` is not in Python: the rule fires on a file sink with no
/// stream sink set up beside it.
fn log_sink(file: &JsFile, call: &CallInfo) -> Option<LogSink> {
    let callee = call.callee.as_str();
    if callee.ends_with("transports.File") || callee.ends_with("transports.DailyRotateFile") {
        return Some(LogSink::File(callee.to_string()));
    }
    if callee.ends_with("transports.Console") || callee.ends_with("transports.Stream") {
        return Some(LogSink::Stream);
    }
    match resolve(file, call)? {
        ("winston-daily-rotate-file", _) => Some(LogSink::File(callee.to_string())),
        ("pino", "destination") => match call.positional.first() {
            Some(Literal::Str(path)) if path.parse::<i64>().is_err() => {
                Some(LogSink::File(callee.to_string()))
            }
            _ => Some(LogSink::Stream),
        },
        ("pino", "transport") => {
            let options = call.object_arg()?;
            let to_file = options.property("target").and_then(Literal::as_str) == Some("pino/file")
                && options
                    .property("options")
                    .and_then(|o| o.property("destination"))
                    .and_then(Literal::as_str)
                    .is_some_and(|d| d.parse::<i64>().is_err());
            Some(if to_file {
                LogSink::File(callee.to_string())
            } else {
                LogSink::Stream
            })
        }
        // `pino()` / `pino({ level })`: stdout, unless a destination is
        // passed, which is a call of its own and recorded there.
        ("pino", DEFAULT_EXPORT)
            if call
                .positional
                .iter()
                .all(|a| matches!(a, Literal::Object(_))) =>
        {
            Some(LogSink::Stream)
        }
        _ => None,
    }
}

// --------------------------------------------------------------- clients ----

/// A package and the names called through it that count; an empty list
/// means any.
type ClientTable = &'static [(&'static str, &'static [&'static str])];

/// Model provider SDKs and the framework wrappers that call providers
/// themselves. The Vercel AI SDK's `ai` package also exports helpers that
/// call nothing, so only its model calls count.
const LLM_CLIENTS: ClientTable = &[
    ("openai", &[]),
    ("@anthropic-ai/sdk", &[]),
    ("@google/generative-ai", &[]),
    ("@google/genai", &[]),
    ("@mistralai/mistralai", &[]),
    ("cohere-ai", &[]),
    ("groq-sdk", &[]),
    ("@langchain/openai", &[]),
    ("@langchain/anthropic", &[]),
    ("@langchain/google-genai", &[]),
    // Genkit: a model plugin, or the instance built with one.
    ("genkit", &["genkit"]),
    ("@genkit-ai/google-genai", &[]),
    ("@genkit-ai/googleai", &[]),
    ("@genkit-ai/vertexai", &[]),
    ("genkitx-openai", &[]),
    (
        "ai",
        &[
            "generateText",
            "streamText",
            "generateObject",
            "streamObject",
            "embed",
            "embedMany",
        ],
    ),
];

/// General HTTP clients. Node's `http` and `https` also serve, so only their
/// outbound calls count.
const HTTP_CLIENTS: ClientTable = &[
    ("axios", &[]),
    ("got", &[]),
    ("node-fetch", &[]),
    (
        "undici",
        &["fetch", "request", "stream", "Client", "Pool", "Agent"],
    ),
    ("ky", &[]),
    ("superagent", &[]),
    ("http", &["request", "get"]),
    ("https", &["request", "get"]),
];

/// The global `fetch`, which needs no import.
const GLOBAL_FETCH: &[&str] = &["fetch", "globalThis.fetch"];

/// Calls through a binding imported from one of `table`'s packages, in
/// reading order.
fn client_calls(js: &JsSources, table: ClientTable) -> Vec<Fact<String>> {
    js.calls_with_file()
        .filter(|(file, call)| goes_through(file, call, table))
        .map(|(_, call)| Fact {
            value: call.callee.clone(),
            at: call.at.clone(),
        })
        .collect()
}

fn goes_through(file: &JsFile, call: &CallInfo, table: ClientTable) -> bool {
    resolve(file, call).is_some_and(|(module, name)| {
        table.iter().any(|(package, names)| {
            is_module(module, package) && (names.is_empty() || names.contains(&name))
        })
    })
}

fn http_client_calls(js: &JsSources) -> Vec<Fact<String>> {
    js.calls_with_file()
        .filter(|(file, call)| {
            GLOBAL_FETCH.contains(&call.callee.as_str()) || goes_through(file, call, HTTP_CLIENTS)
        })
        .map(|(_, call)| Fact {
            value: call.callee.clone(),
            at: call.at.clone(),
        })
        .collect()
}

/// The a2a-js SDK's ways to reach a peer by address.
const A2A_CLIENTS: &[&str] = &[
    "A2AClient",
    "fromCardUrl",
    "createFromUrl",
    "createFromAgentCardUrl",
];

/// The MCP TypeScript SDK's client transports.
const MCP_CLIENTS: &[&str] = &["StreamableHTTPClientTransport", "SSEClientTransport"];

/// Literal `http(s)://` addresses passed to a call whose final segment is one
/// of `callees`, as an argument or one level inside an options object.
fn urls_passed_to(js: &JsSources, callees: &[&str]) -> Vec<Fact<String>> {
    js.calls()
        .filter(|call| callees.contains(&call.callee_tail()))
        .flat_map(|call| {
            call.positional
                .iter()
                .flat_map(|arg| match arg {
                    Literal::Object(entries) => entries.iter().map(|(_, v)| v).collect(),
                    other => vec![other],
                })
                .filter_map(Literal::as_str)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(|url| Fact {
                    value: url.to_string(),
                    at: call.at.clone(),
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

// ----------------------------------------------------------------- state ----

/// Writes inside a function into a container the same file binds at module
/// level, one per container at its first write.
fn shared_state_writes(js: &JsSources) -> Vec<Fact<String>> {
    let mut first_write: BTreeMap<(String, String), Fact<String>> = BTreeMap::new();
    for file in &js.files {
        for write in &file.function_writes {
            if file
                .module_containers
                .iter()
                .any(|c| c.value == write.value)
            {
                first_write
                    .entry((file.path.clone(), write.value.clone()))
                    .or_insert_with(|| write.clone());
            }
        }
    }
    first_write.into_values().collect()
}

/// The platform's JavaScript state library (`oss/agents/common/js/nasiko-state`),
/// installed into `node_modules`, which X-ray does not read: its import is
/// the evidence.
const STATE_LIBRARY: &str = "nasiko-state";

fn uses_state_api(js: &JsSources) -> bool {
    js.imports(STATE_LIBRARY) || js.strings().any(|s| s.value == STATE_URL_VAR)
}

/// Test helper: the facts of one `index.js`.
#[cfg(test)]
pub(crate) fn facts_from_source(source: &str) -> CodeFacts {
    facts_from_files([("index.js", source)], None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ports(src: &str) -> Vec<PortUse> {
        facts_from_source(src)
            .ports
            .into_iter()
            .map(|p| p.value)
            .collect()
    }

    fn hosts(src: &str) -> Vec<String> {
        facts_from_source(src)
            .bind_hosts
            .into_iter()
            .map(|h| h.value)
            .collect()
    }

    fn callees(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    #[test]
    fn listen_and_serve_ports_are_read() {
        assert_eq!(ports("app.listen(5000);\n"), [PortUse::Literal(5000)]);
        assert_eq!(
            ports("app.listen(\"5000\", () => {});\n"),
            [PortUse::Literal(5000)]
        );
        assert_eq!(
            ports("fastify.listen({ port: 3000 });\n"),
            [PortUse::Literal(3000)]
        );
        assert_eq!(
            ports("serve({ fetch: app.fetch, port: 8787 });\n"),
            [PortUse::Literal(8787)]
        );
        assert_eq!(
            ports("Bun.serve({ port: 3000, fetch });\n"),
            [PortUse::Literal(3000)]
        );
    }

    /// The platform sets `PORT`, so a read of it is never a hardcoded port,
    /// fallback or not.
    #[test]
    fn a_port_from_a_variable_or_a_socket_is_not_a_port_use() {
        for src in [
            "app.listen(port);\n",
            "app.listen(process.env.PORT);\n",
            "server.listen(\"/tmp/agent.sock\");\n",
        ] {
            assert!(ports(src).is_empty(), "{src}");
        }
    }

    /// The a2a-js push notification sample listens on
    /// `Number(process.env.WEBHOOK_PORT || 42424)`.
    #[test]
    fn an_env_port_with_a_fallback_is_a_port_use() {
        let env = |var: &str, default| PortUse::EnvFallback {
            var: var.into(),
            default,
        };
        assert_eq!(
            ports("app.listen(process.env.PORT || 3000);\n"),
            [env("PORT", 3000)]
        );
        assert_eq!(
            ports("const PORT = Number(process.env.WEBHOOK_PORT || 42424);\napp.listen(PORT);\n"),
            [env("WEBHOOK_PORT", 42424)]
        );
        assert_eq!(
            ports("serve({ fetch, port: parseInt(process.env[\"P\"] ?? \"8787\", 10) });\n"),
            [env("P", 8787)]
        );
    }

    #[test]
    fn a_spread_port_is_unresolvable() {
        assert!(matches!(
            ports("app.listen({ ...config });\n")[..],
            [PortUse::Unresolvable(_)]
        ));
        assert!(matches!(
            ports("server.listen(...args);\n")[..],
            [PortUse::Unresolvable(_)]
        ));
    }

    #[test]
    fn port_flags_and_constants_are_read() {
        assert_eq!(
            ports("program.option(\"-p, --port <number>\", \"port\", \"5000\");\n"),
            [PortUse::Flag {
                name: "port".into(),
                default: 5000
            }]
        );
        assert_eq!(
            ports("yargs.option(\"port\", { default: 4000 });\n"),
            [PortUse::Flag {
                name: "port".into(),
                default: 4000
            }]
        );
        assert_eq!(ports("const PORT = 9091;\n"), [PortUse::Literal(9091)]);
        assert!(ports("program.option(\"--workers <n>\", \"w\", \"4\");\n").is_empty());
    }

    #[test]
    fn a_port_zero_listener_is_not_the_server() {
        assert!(hosts("server.listen(0, \"127.0.0.1\");\n").is_empty());
    }

    #[test]
    fn bind_hosts_are_read_from_listen_serve_and_constants() {
        assert_eq!(hosts("app.listen(8000, \"127.0.0.1\");\n"), ["127.0.0.1"]);
        assert_eq!(
            hosts("app.listen({ port: 8000, host: \"0.0.0.0\" });\n"),
            ["0.0.0.0"]
        );
        assert_eq!(
            hosts("Bun.serve({ hostname: \"localhost\", fetch });\n"),
            ["localhost"]
        );
        assert_eq!(hosts("const HOST = \"::\";\n"), ["::"]);
        assert!(hosts("app.listen(8000);\n").is_empty());
    }

    /// Fastify binds localhost unless told otherwise: the agent works on a
    /// laptop and is unreachable in a container.
    #[test]
    fn fastify_without_a_host_listens_on_localhost() {
        let src = "import Fastify from \"fastify\";\nconst app = Fastify();\napp.listen({ port: 8000 });\n";
        assert_eq!(hosts(src), ["localhost"]);
        let facts = facts_from_source(src);
        assert_eq!(facts.bind_hosts[0].at.line, 3);
        let with_host =
            "import Fastify from \"fastify\";\napp.listen({ port: 8000, host: \"0.0.0.0\" });\n";
        assert_eq!(hosts(with_host), ["0.0.0.0"]);
        let from_env = "import Fastify from \"fastify\";\napp.listen({ port: 8000, host: process.env.HOST });\n";
        assert!(hosts(from_env).is_empty());
    }

    #[test]
    fn required_env_reads_skip_fallbacks_and_keep_the_first_read() {
        let facts = facts_from_files(
            [
                ("a.js", "const t = process.env.TOKEN;\n"),
                (
                    "b.ts",
                    "const t = process.env.TOKEN;\nconst p = process.env.PORT ?? \"8000\";\nconst k = process.env.ALPHA;\n",
                ),
            ],
            None,
        );
        let reads: Vec<(&str, &str)> = facts
            .required_env_reads
            .iter()
            .map(|r| (r.value.as_str(), r.at.file.as_str()))
            .collect();
        assert_eq!(reads, [("ALPHA", "b.ts"), ("TOKEN", "a.js")]);
        assert_eq!(facts.env_read_defaults, ["8000"]);
    }

    #[test]
    fn model_and_http_clients_are_told_apart() {
        let facts = facts_from_source(
            "import OpenAI from \"openai\";\n\
             import axios from \"axios\";\n\
             import { generateText, tool } from \"ai\";\n\
             const client = new OpenAI();\n\
             await generateText({ model });\n\
             tool({});\n\
             import { genkit } from \"genkit\";\n\
             const g = genkit({ plugins: [] });\n\
             await axios.post(\"https://example.com\");\n\
             await fetch(\"https://example.com\");\n",
        );
        assert_eq!(
            callees(&facts.llm_client_calls),
            ["OpenAI", "generateText", "genkit"]
        );
        assert_eq!(callees(&facts.http_client_calls), ["axios.post", "fetch"]);
    }

    /// `http.createServer` serves; only `http.request` and `http.get` call out.
    #[test]
    fn node_http_counts_only_outbound_calls() {
        let facts = facts_from_source(
            "import http from \"node:http\";\nhttp.createServer(h).listen(8000);\nhttp.get(\"http://x\");\n",
        );
        assert_eq!(callees(&facts.http_client_calls), ["http.get"]);
    }

    /// A class named like an SDK client, never imported, is someone else's.
    #[test]
    fn a_constructor_that_is_not_imported_is_not_a_client() {
        let facts = facts_from_source("class OpenAI {}\nnew OpenAI();\n");
        assert!(facts.llm_client_calls.is_empty());
    }

    #[test]
    fn required_clients_are_found() {
        let facts = facts_from_source(
            "const Anthropic = require(\"@anthropic-ai/sdk\");\nconst client = new Anthropic();\n",
        );
        assert_eq!(callees(&facts.llm_client_calls), ["Anthropic"]);
    }

    #[test]
    fn tracing_setup_and_propagation_are_recognised() {
        let sdk = facts_from_source(
            "import { NodeSDK } from \"@opentelemetry/sdk-node\";\n\
             import { getNodeAutoInstrumentations } from \"@opentelemetry/auto-instrumentations-node\";\n\
             new NodeSDK({ instrumentations: [getNodeAutoInstrumentations()] }).start();\n",
        );
        assert_eq!(
            sdk.tracing,
            Tracing {
                sdk_imported: true,
                initialized: true
            }
        );
        assert!(sdk.propagates_trace_context);

        let imported_only = facts_from_source("import { trace } from \"@opentelemetry/api\";\n");
        assert_eq!(
            imported_only.tracing,
            Tracing {
                sdk_imported: true,
                initialized: false
            }
        );
        assert!(!imported_only.propagates_trace_context);

        let register =
            facts_from_source("import \"@opentelemetry/auto-instrumentations-node/register\";\n");
        assert!(register.tracing.initialized && register.propagates_trace_context);

        let by_hand = facts_from_source("fetch(u, { headers: { traceparent } });\n");
        assert!(by_hand.propagates_trace_context);
    }

    #[test]
    fn a_start_script_with_the_launcher_sets_up_tracing() {
        let manifest = r#"{"scripts": {"start": "node --require @opentelemetry/auto-instrumentations-node/register dist/index.js"}}"#;
        let facts = facts_from_files([("index.js", "fetch(u);\n")], Some(manifest));
        assert!(facts.tracing.initialized && facts.propagates_trace_context);
        let plain = facts_from_files(
            [("index.js", "fetch(u);\n")],
            Some(r#"{"scripts": {"start": "node index.js"}}"#),
        );
        assert!(!plain.tracing.initialized);
    }

    #[test]
    fn winston_and_pino_sinks_are_told_apart() {
        let file_only = facts_from_source(
            "import winston from \"winston\";\n\
             winston.createLogger({ transports: [new winston.transports.File({ filename: \"/var/log/a.log\" })] });\n",
        );
        assert!(matches!(
            file_only.log_sinks[..],
            [Fact {
                value: LogSink::File(_),
                ..
            }]
        ));

        let both = facts_from_source(
            "import winston from \"winston\";\n\
             new winston.transports.File({ filename: \"a.log\" });\n\
             new winston.transports.Console();\n",
        );
        assert!(both.log_sinks.iter().any(|s| s.value == LogSink::Stream));

        let pino_file = facts_from_source(
            "import pino from \"pino\";\nconst log = pino(pino.destination(\"/var/log/a.log\"));\n",
        );
        assert!(
            pino_file
                .log_sinks
                .iter()
                .all(|s| matches!(s.value, LogSink::File(_)))
        );
        assert!(!pino_file.log_sinks.is_empty());

        let pino_stdout = facts_from_source(
            "import pino from \"pino\";\nconst log = pino({ level: \"info\" });\n",
        );
        assert_eq!(pino_stdout.log_sinks[0].value, LogSink::Stream);
    }

    #[test]
    fn a2a_and_mcp_addresses_are_collected() {
        let facts = facts_from_source(
            "const peer = await A2AClient.fromCardUrl(\"http://weather-agent:8000/.well-known/agent-card.json\");\n\
             const t = new StreamableHTTPClientTransport(new URL(\"http://tools:9000/mcp\"));\n",
        );
        assert_eq!(
            callees(&facts.a2a_client_urls),
            ["http://weather-agent:8000/.well-known/agent-card.json"]
        );
        assert_eq!(callees(&facts.mcp_client_urls), ["http://tools:9000/mcp"]);
    }

    #[test]
    fn a_module_map_written_in_a_handler_is_shared_state() {
        let facts = facts_from_source(
            "const conversations = new Map();\n\
             app.post(\"/\", async (req, res) => {\n\
             \x20 conversations.set(req.body.user, req.body);\n\
             \x20 conversations.set(req.body.user, req.body);\n\
             });\n",
        );
        assert_eq!(callees(&facts.shared_state_writes), ["conversations"]);
        assert_eq!(facts.shared_state_writes[0].at.line, 3);
    }

    #[test]
    fn the_state_library_is_the_state_api() {
        assert!(
            facts_from_source("import { taskStoreFromEnv } from \"nasiko-state\";\n")
                .uses_state_api
        );
        assert!(facts_from_source("const u = process.env[\"NASIKO_STATE_URL\"];\n").uses_state_api);
        assert!(!facts_from_source("const m = new Map();\n").uses_state_api);
    }

    #[test]
    fn the_first_agent_card_is_located() {
        let facts = facts_from_files(
            [
                ("a.ts", "const x = 1;\n"),
                (
                    "card.ts",
                    "import type { AgentCard } from \"@a2a-js/sdk\";\nexport const card: AgentCard = { name: \"x\", skills: [] };\n",
                ),
            ],
            None,
        );
        let at = facts.agent_card_construction.unwrap();
        assert_eq!((at.file.as_str(), at.line), ("card.ts", 2));
    }

    #[test]
    fn a_file_that_does_not_parse_is_named() {
        let facts = facts_from_files(
            [
                ("ok.js", "const x = 1;\n"),
                ("bad.ts", "function broken( {\n"),
            ],
            None,
        );
        assert_eq!(facts.unparsed_files, ["bad.ts"]);
    }

    #[test]
    fn detects_a_node_project() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!JavaScriptReader.detect(dir.path()));
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert!(JavaScriptReader.detect(dir.path()));
    }
}
