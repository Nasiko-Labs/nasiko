//! The Rust reader: parses every `.rs` file of the agent once (`ast`), then
//! turns Rust idioms — `TcpListener::bind(...)`, `std::env::var(..)?`, a
//! `static` map written in a handler, a `tracing_appender` file — into the
//! same `CodeFacts` the other readers produce.
//!
//! As in the other readers, each idiom list is data, so supporting another
//! crate is one entry and one test.

mod ast;

use std::collections::BTreeMap;
use std::path::Path;

use ast::{CallInfo, Literal, RsFile};

use super::{LanguageReader, STATE_URL_VAR};
use crate::facts::{CodeFacts, Fact, LogSink, PortUse, Tracing, first_per_value};
use crate::schema::Language;
use crate::walk;

pub struct RustReader;

impl LanguageReader for RustReader {
    fn language(&self) -> Language {
        Language::Rust
    }

    fn detect(&self, dir: &Path) -> bool {
        dir.join("Cargo.toml").exists()
    }

    fn read(&self, dir: &Path) -> CodeFacts {
        let tree = walk::source_files(dir, &["rs"]);
        let mut facts = facts_from_files(
            tree.files
                .iter()
                .map(|f| (f.path.as_str(), f.text.as_str())),
        );
        facts.unread = tree.stopped;
        facts
    }
}

/// Paths that are not the agent's program: integration tests, benches,
/// examples, and the build script.
const NOT_THE_PROGRAM: &[&str] = &["tests/", "benches/", "examples/"];
const BUILD_SCRIPT: &str = "build.rs";

/// Parses `(path, source)` pairs and gathers their facts.
pub(crate) fn facts_from_files<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> CodeFacts {
    let rs = RsSources {
        files: files
            .into_iter()
            .filter(|(path, _)| {
                *path != BUILD_SCRIPT && !NOT_THE_PROGRAM.iter().any(|p| path.starts_with(p))
            })
            .filter_map(|(path, source)| ast::parse_rust(path, source))
            .collect(),
    };
    CodeFacts {
        unparsed_files: rs
            .files
            .iter()
            .filter(|f| !f.parse_ok)
            .map(|f| f.path.clone())
            .collect(),
        value_strings: rs
            .files
            .iter()
            .flat_map(|f| f.strings.iter().cloned())
            .collect(),
        bind_hosts: bind_hosts(&rs),
        ports: port_uses(&rs),
        required_env_reads: first_per_value(
            rs.files
                .iter()
                .flat_map(|f| f.env_reads.iter())
                .filter(|r| r.required)
                .map(|r| Fact {
                    value: r.name.clone(),
                    at: r.at.clone(),
                })
                .collect(),
        ),
        tracing: tracing(&rs),
        log_sinks: log_sinks(&rs),
        agent_card_construction: rs
            .files
            .iter()
            .flat_map(|f| f.composites.iter())
            .find(|c| c.type_tail() == CARD_TYPE)
            .map(|c| c.at.clone()),
        llm_client_calls: calls_through(&rs, LLM_PATHS),
        http_client_calls: calls_through(&rs, HTTP_PATHS),
        propagates_trace_context: propagates_trace_context(&rs),
        a2a_client_urls: urls_in_calls(&rs, A2A_CLIENTS),
        mcp_client_urls: urls_in_calls(&rs, MCP_CLIENTS),
        env_read_defaults: rs
            .files
            .iter()
            .flat_map(|f| f.env_defaults.iter().cloned())
            .collect(),
        shared_state_writes: shared_state_writes(&rs),
        uses_state_api: rs
            .files
            .iter()
            .flat_map(|f| f.strings.iter())
            .any(|s| s.value == STATE_URL_VAR),
        unread: None,
    }
}

struct RsSources {
    files: Vec<RsFile>,
}

impl RsSources {
    fn calls_with_file(&self) -> impl Iterator<Item = (&RsFile, &CallInfo)> {
        self.files
            .iter()
            .flat_map(|f| f.calls.iter().map(move |c| (f, c)))
    }

    fn calls(&self) -> impl Iterator<Item = &CallInfo> {
        self.files.iter().flat_map(|f| f.calls.iter())
    }
}

/// A call's callee with its first segment expanded through the file's `use`
/// items: `Client::new()` after `use async_openai::Client;` is
/// `async_openai::Client::new`. A method call on a variable stays as written.
fn resolved(file: &RsFile, call: &CallInfo) -> String {
    let callee = call.callee.trim_start_matches("::");
    let root = call.callee_root();
    match file.uses.iter().find(|u| u.local == root) {
        Some(binding) => format!("{}{}", binding.path, &callee[root.len()..]),
        None => callee.to_string(),
    }
}

// ---------------------------------------------------------------- ports ----

/// Calls that take a listen address: tokio's and std's
/// `TcpListener::bind(addr)`, actix's `HttpServer::bind(addr)`, warp's
/// `serve(routes).run(addr)`, `SocketAddr::from(([0, 0, 0, 0], port))`.
const LISTEN_CALLS: &[&str] = &[
    "bind",
    "bind_rustls",
    "bind_rustls_0_22",
    "bind_rustls_0_23",
    "bind_openssl",
    "run",
];
const SOCKET_ADDR: &str = "SocketAddr";

/// The address a listen call is given.
fn listen_address(call: &CallInfo) -> Option<Address> {
    let tail = call.callee_tail();
    let listens = LISTEN_CALLS.contains(&tail)
        || (call.callee.contains(SOCKET_ADDR) && matches!(tail, "from" | "new"));
    if !listens {
        return None;
    }
    let address = match call.positional[..] {
        [ref one] => address(one),
        // `SocketAddr::new(ip, port)`.
        [ref ip, ref port] => address(&Literal::Tuple(vec![ip.clone(), port.clone()])),
        _ => None,
    };
    // Port 0: the OS picks a free port, so it is a helper the platform never routes to, not the agent's server.
    address.filter(|a| a.port != Some(EPHEMERAL_PORT))
}

/// The port that asks the OS for any free one.
const EPHEMERAL_PORT: i64 = 0;

/// A listen address: the host when it names one, the port when it is a
/// number.
struct Address {
    host: Option<String>,
    port: Option<i64>,
}

/// `"0.0.0.0:8000"`, `format!("0.0.0.0:{port}")`, `("127.0.0.1", 8080)`,
/// `([0, 0, 0, 0], 3000)`, `(Ipv4Addr::LOCALHOST, 8080)`.
fn address(value: &Literal) -> Option<Address> {
    match value {
        Literal::Str(s) | Literal::Format(s) => {
            let (host, port) = split_address(s)?;
            Some(Address {
                host: (!host.is_empty()).then(|| host.to_string()),
                port: port.parse().ok(),
            })
        }
        Literal::Tuple(parts) => match &parts[..] {
            [host, port] => Some(Address {
                host: ip_text(host),
                port: port.as_int(),
            }),
            _ => None,
        },
        _ => None,
    }
}

/// The well-known addresses `std::net` names.
const NAMED_IPS: &[(&str, &str)] = &[
    ("Ipv4Addr::LOCALHOST", "127.0.0.1"),
    ("Ipv4Addr::UNSPECIFIED", "0.0.0.0"),
    ("Ipv6Addr::LOCALHOST", "::1"),
    ("Ipv6Addr::UNSPECIFIED", "::"),
];

/// An IP written as a string, as four octets, or by its `std::net` name.
fn ip_text(value: &Literal) -> Option<String> {
    match value {
        Literal::Str(s) => Some(s.clone()),
        Literal::Array(octets) if octets.len() == 4 => {
            let octets: Option<Vec<String>> = octets
                .iter()
                .map(|o| o.as_int().map(|n| n.to_string()))
                .collect();
            octets.map(|o| o.join("."))
        }
        Literal::Path(path) => NAMED_IPS
            .iter()
            .find(|(name, _)| path.ends_with(name))
            .map(|(_, ip)| (*ip).to_string()),
        _ => None,
    }
}

/// `host:port`, brackets around an IPv6 host removed. Refuses anything with
/// a scheme, a path or spaces, which a listen address never has. The port
/// may be a format placeholder (`{port}`).
fn split_address(addr: &str) -> Option<(&str, &str)> {
    if addr.contains("://") || addr.contains('/') || addr.contains(char::is_whitespace) {
        return None;
    }
    let (host, port) = addr.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'))
        .then_some((host, port))
}

fn is_addr_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "address" || name.ends_with("addr")
}

fn is_port_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "port" || name.ends_with("-port") || name.ends_with("_port")
}

fn is_host_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name == "host" || name.ends_with("-host") || name.ends_with("_host")
}

/// Every place a port reaches a server, in reading order: listen calls,
/// clap flags, then `let port = 5000;` / `const ADDR: &str = ":5000";`. A
/// port read from `PORT` is not here: the platform always sets it.
fn port_uses(rs: &RsSources) -> Vec<Fact<PortUse>> {
    let from_calls = rs.calls().filter_map(|call| {
        let port = listen_address(call)?.port?;
        Some(Fact {
            value: PortUse::Literal(port),
            at: call.at.clone(),
        })
    });
    let from_flags = rs
        .files
        .iter()
        .flat_map(|f| f.flag_fields.iter())
        .filter_map(|flag| {
            let default = if is_port_name(&flag.name) {
                flag.default
                    .as_int()
                    .or_else(|| flag.default.as_str()?.parse().ok())
            } else if is_addr_name(&flag.name) {
                address(&flag.default)?.port
            } else {
                None
            }?;
            Some(Fact {
                value: PortUse::Flag {
                    name: flag.name.clone(),
                    default,
                },
                at: flag.at.clone(),
            })
        });
    let from_bindings = rs
        .files
        .iter()
        .flat_map(|f| f.bindings.iter())
        .filter_map(|b| {
            let is_port = is_port_name(&b.name);
            if !is_port && !is_addr_name(&b.name) {
                return None;
            }
            let as_port = |value: &Literal| {
                if is_port {
                    value
                        .as_int()
                        .or_else(|| value.as_str()?.trim().parse().ok())
                } else {
                    address(value)?.port
                }
            };
            let value = match &b.value {
                Literal::EnvDefault { var, default } => PortUse::EnvFallback {
                    var: var.clone(),
                    default: as_port(&Literal::Str(default.clone()))?,
                },
                other if is_port => PortUse::Literal(other.as_int()?),
                other => PortUse::Literal(as_port(other)?),
            };
            Some(Fact {
                value,
                at: b.at.clone(),
            })
        });
    from_calls.chain(from_flags).chain(from_bindings).collect()
}

/// Literal listen hosts, from the same places as the ports.
fn bind_hosts(rs: &RsSources) -> Vec<Fact<String>> {
    let from_calls = rs.calls().filter_map(|call| {
        Some(Fact {
            value: listen_address(call)?.host?,
            at: call.at.clone(),
        })
    });
    let from_flags = rs
        .files
        .iter()
        .flat_map(|f| f.flag_fields.iter())
        .filter_map(|flag| {
            let host = if is_host_name(&flag.name) {
                flag.default.as_str().map(str::to_string)
            } else if is_addr_name(&flag.name) {
                address(&flag.default)?.host
            } else {
                None
            }?;
            Some(Fact {
                value: host,
                at: flag.at.clone(),
            })
        });
    let from_bindings = rs
        .files
        .iter()
        .flat_map(|f| f.bindings.iter())
        .filter_map(|b| {
            let host = if is_host_name(&b.name) {
                b.value.as_str().map(str::to_string)
            } else if is_addr_name(&b.name) {
                address(&b.value)?.host
            } else {
                None
            }?;
            Some(Fact {
                value: host,
                at: b.at.clone(),
            })
        });
    from_calls.chain(from_flags).chain(from_bindings).collect()
}

// --------------------------------------------------------------- tracing ----

const OTEL_CRATES: &[&str] = &[
    "opentelemetry",
    "opentelemetry_sdk",
    "opentelemetry_otlp",
    "tracing_opentelemetry",
];

/// Calls that set up span export.
const OTEL_INIT_CALLS: &[&str] = &[
    "set_tracer_provider",
    "with_batch_exporter",
    "with_simple_exporter",
    "install_batch",
    "install_simple",
];

fn uses_otel(rs: &RsSources) -> bool {
    let crate_of = |path: &str| {
        path.trim_start_matches("::")
            .split("::")
            .next()
            .map(str::to_string)
    };
    rs.files.iter().any(|f| {
        f.uses
            .iter()
            .filter_map(|u| crate_of(&u.path))
            .chain(f.calls.iter().map(|c| c.callee_root().to_string()))
            .any(|krate| OTEL_CRATES.contains(&krate.as_str()))
    })
}

fn tracing(rs: &RsSources) -> Tracing {
    Tracing {
        sdk_imported: uses_otel(rs),
        initialized: rs
            .calls()
            .any(|c| OTEL_INIT_CALLS.contains(&c.callee_tail())),
    }
}

/// Crates that put the trace context on outbound requests.
const PROPAGATING_PATHS: &[&str] = &["reqwest_tracing::", "opentelemetry_http::"];

/// Evidence the code propagates trace context on outbound calls: a
/// propagator's `inject_context`, or a crate that injects it.
fn propagates_trace_context(rs: &RsSources) -> bool {
    let injects = uses_otel(rs)
        && rs
            .calls()
            .any(|c| matches!(c.callee_tail(), "inject_context" | "inject"));
    let middleware = rs.calls_with_file().any(|(file, call)| {
        let path = resolved(file, call);
        PROPAGATING_PATHS.iter().any(|p| path.starts_with(p))
    }) || rs
        .files
        .iter()
        .flat_map(|f| f.uses.iter())
        .any(|u| PROPAGATING_PATHS.iter().any(|p| u.path.starts_with(p)));
    injects || middleware
}

// --------------------------------------------------------------- logging ----

/// Logging set-ups, by the path they are called through, and where they
/// send records.
const LOG_SETUPS: &[(&str, Sink)] = &[
    ("tracing_appender::rolling::", Sink::File),
    ("tracing_appender::rolling::RollingFileAppender", Sink::File),
    ("log4rs::append::file::FileAppender", Sink::File),
    ("log4rs::append::console::ConsoleAppender", Sink::Stream),
    ("simplelog::WriteLogger", Sink::File),
    ("simplelog::TermLogger", Sink::Stream),
    ("simplelog::SimpleLogger", Sink::Stream),
    ("fern::log_file", Sink::File),
    ("env_logger::", Sink::Stream),
    ("pretty_env_logger::", Sink::Stream),
];

/// `tracing_subscriber`'s formatter, which writes to stdout unless given a
/// writer.
const FORMATTERS: &[&str] = &[
    "tracing_subscriber::fmt",
    "tracing_subscriber::fmt::layer",
    "tracing_subscriber::fmt::init",
    "tracing_subscriber::fmt::Layer::default",
    "tracing_subscriber::fmt::Layer::new",
];

/// Writers that are the process's own streams.
const STREAM_WRITERS: &[&str] = &["stdout", "stderr"];

#[derive(Clone, Copy)]
enum Sink {
    File,
    Stream,
}

fn log_sinks(rs: &RsSources) -> Vec<Fact<LogSink>> {
    rs.files
        .iter()
        .flat_map(|file| {
            file.calls
                .iter()
                .zip(&file.call_nodes)
                .filter_map(move |(call, node)| {
                    let path = resolved(file, call);
                    let sink = if FORMATTERS.contains(&path.as_str()) {
                        (!file.redirected_formatters.contains(node)).then_some(Sink::Stream)
                    } else if call.callee_tail() == "with_writer" {
                        // A stream writer is a stream; a file writer is
                        // recorded where it is made, any other writer is not
                        // claimed either way.
                        call.positional
                            .first()
                            .and_then(|w| is_stream_writer(w).then_some(Sink::Stream))
                    } else {
                        LOG_SETUPS
                            .iter()
                            .find(|(prefix, _)| path.starts_with(prefix))
                            .map(|(_, sink)| *sink)
                    }?;
                    Some(Fact {
                        value: match sink {
                            Sink::File => LogSink::File(call.callee.clone()),
                            Sink::Stream => LogSink::Stream,
                        },
                        at: call.at.clone(),
                    })
                })
        })
        .collect()
}

fn is_stream_writer(writer: &Literal) -> bool {
    let path = match writer {
        Literal::Path(p) | Literal::Call(p) => p,
        _ => return false,
    };
    let tail = path.rsplit([':', '.']).next().unwrap_or(path);
    STREAM_WRITERS.contains(&tail)
}

// --------------------------------------------------------------- clients ----

/// Model provider SDKs and the frameworks that call providers themselves:
/// any call through them.
const LLM_PATHS: &[&str] = &[
    "async_openai::",
    "openai_api_rs::",
    "openai::",
    "async_anthropic::",
    "anthropic::",
    "anthropic_sdk::",
    "misanthropy::",
    "rig::",
    "genai::",
    "langchain_rust::",
    "mistralai_client::",
];

/// HTTP clients, by the calls that make one or send a request. Paths, not
/// crates: `reqwest::header::HeaderValue::from_str` sends nothing.
const HTTP_PATHS: &[&str] = &[
    "reqwest::Client",
    "reqwest::ClientBuilder",
    "reqwest::get",
    "reqwest::blocking::Client",
    "reqwest::blocking::get",
    "ureq::get",
    "ureq::post",
    "ureq::put",
    "ureq::delete",
    "ureq::request",
    "ureq::agent",
    "ureq::Agent",
    "ureq::AgentBuilder",
    "hyper::Client",
    "hyper::client",
    "hyper_util::client",
    "surf::",
    "isahc::",
    "awc::Client",
    "attohttpc::",
];

/// Calls whose resolved path starts with one of `paths`, in reading order.
/// A call further down a chain (`reqwest::Client::builder().build()`) is
/// the same client as the first call in it, which is reported instead.
fn calls_through(rs: &RsSources, paths: &[&str]) -> Vec<Fact<String>> {
    rs.calls_with_file()
        .filter(|(_, call)| !call.callee.contains("()"))
        .filter(|(file, call)| {
            let path = resolved(file, call);
            paths.iter().any(|p| path.starts_with(p))
        })
        .map(|(_, call)| Fact {
            value: call.callee.clone(),
            at: call.at.clone(),
        })
        .collect()
}

/// Calls that take a peer agent's address.
const A2A_CLIENTS: &[&str] = &["A2AClient::new", "A2aClient::new", "from_card_url"];

/// rmcp's client transports.
const MCP_CLIENTS: &[&str] = &[
    "StreamableHttpClientTransport::from_uri",
    "SseClientTransport::start",
    "StreamableHttpClientTransportConfig::with_uri",
];

/// Literal `http(s)://` arguments of calls whose callee ends with one of
/// `callees`.
fn urls_in_calls(rs: &RsSources, callees: &[&str]) -> Vec<Fact<String>> {
    rs.calls()
        .filter(|call| callees.iter().any(|c| call.callee.ends_with(c)))
        .flat_map(|call| {
            call.positional
                .iter()
                .filter_map(Literal::as_str)
                .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
                .map(|url| Fact {
                    value: url.to_string(),
                    at: call.at.clone(),
                })
        })
        .collect()
}

/// The A2A card struct (`a2a-rs`).
const CARD_TYPE: &str = "AgentCard";

// ----------------------------------------------------------------- state ----

/// Writes inside a function into a collection a `static` holds, one per
/// static at its first write. A static is one item for the whole program,
/// so it is matched by name across files, unlike the other readers'
/// module-level names.
fn shared_state_writes(rs: &RsSources) -> Vec<Fact<String>> {
    let statics: Vec<&str> = rs
        .files
        .iter()
        .flat_map(|f| f.static_containers.iter())
        .map(|s| s.value.as_str())
        .collect();
    let mut first_write: BTreeMap<String, Fact<String>> = BTreeMap::new();
    for write in rs.files.iter().flat_map(|f| f.function_writes.iter()) {
        if statics.contains(&write.value.as_str()) {
            first_write
                .entry(write.value.clone())
                .or_insert_with(|| write.clone());
        }
    }
    first_write.into_values().collect()
}

/// Test helper: the facts of one `src/main.rs`.
#[cfg(test)]
pub(crate) fn facts_from_source(source: &str) -> CodeFacts {
    facts_from_files([("src/main.rs", source)])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_main(body: &str) -> CodeFacts {
        facts_from_source(&format!("fn main() {{\n{body}\n}}\n"))
    }

    fn ports(body: &str) -> Vec<PortUse> {
        in_main(body).ports.into_iter().map(|p| p.value).collect()
    }

    fn hosts(body: &str) -> Vec<String> {
        in_main(body)
            .bind_hosts
            .into_iter()
            .map(|h| h.value)
            .collect()
    }

    fn values(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    #[test]
    fn listen_addresses_give_ports_and_hosts() {
        assert_eq!(
            ports("TcpListener::bind(\"0.0.0.0:5000\");"),
            [PortUse::Literal(5000)]
        );
        assert_eq!(
            ports("HttpServer::new(app).bind((\"0.0.0.0\", 8080));"),
            [PortUse::Literal(8080)]
        );
        assert_eq!(
            ports("warp::serve(r).run(([127, 0, 0, 1], 3030));"),
            [PortUse::Literal(3030)]
        );
        assert_eq!(
            hosts("warp::serve(r).run(([127, 0, 0, 1], 3030));"),
            ["127.0.0.1"]
        );
        assert_eq!(
            hosts("let a = SocketAddr::from((Ipv4Addr::LOCALHOST, 8000));"),
            ["127.0.0.1"]
        );
        assert_eq!(
            hosts("TcpListener::bind(format!(\"0.0.0.0:{port}\"));"),
            ["0.0.0.0"]
        );
        assert!(ports("TcpListener::bind(format!(\"0.0.0.0:{port}\"));").is_empty());
    }

    /// The platform's own Rust agents read `PORT` this way, with 8000.
    #[test]
    fn an_env_port_with_a_fallback_is_a_port_use() {
        let env = |var: &str, default| PortUse::EnvFallback {
            var: var.into(),
            default,
        };
        assert_eq!(
            ports(
                "let port: u16 = std::env::var(\"PORT\").ok().and_then(|p| p.parse().ok()).unwrap_or(8000);"
            ),
            [env("PORT", 8000)]
        );
        assert_eq!(
            ports("let port = std::env::var(\"APP_PORT\").unwrap_or_else(|_| \"5000\".into());"),
            [env("APP_PORT", 5000)]
        );
        assert_eq!(
            ports("let addr = env::var(\"LISTEN_ADDR\").unwrap_or(\"0.0.0.0:9000\".to_string());"),
            [env("LISTEN_ADDR", 9000)]
        );
    }

    /// sqlx's `.bind(value)` is not a listener.
    /// A test fixture or a callback listener on an OS-chosen port is not
    /// the agent's server (a2a-rs's `itk` binds `127.0.0.1:0` for one).
    #[test]
    fn a_port_zero_listener_is_not_the_server() {
        assert!(hosts("TcpListener::bind(\"127.0.0.1:0\");").is_empty());
        assert!(ports("TcpListener::bind((\"127.0.0.1\", 0));").is_empty());
    }

    #[test]
    fn a_query_bind_is_not_a_listen_address() {
        assert!(ports("q.bind(5000).bind(\"name\");").is_empty());
        assert!(hosts("q.bind(\"localhost\");").is_empty());
    }

    #[test]
    fn port_constants_and_clap_flags_are_read() {
        assert_eq!(ports("let port = 9091;"), [PortUse::Literal(9091)]);
        let facts = facts_from_source("const ADDR: &str = \"127.0.0.1:7000\";\n");
        assert_eq!(facts.ports[0].value, PortUse::Literal(7000));
        assert_eq!(facts.bind_hosts[0].value, "127.0.0.1");
        let clap = facts_from_source(
            "struct Args {\n    #[arg(long, default_value_t = 5001)]\n    port: u16,\n}\n",
        );
        assert_eq!(
            clap.ports.into_iter().map(|p| p.value).collect::<Vec<_>>(),
            [PortUse::Flag {
                name: "port".into(),
                default: 5001
            }]
        );
    }

    /// The pattern of the platform's Rust agents (`oss/agents/finance-agent`).
    #[test]
    fn env_reads_with_fallbacks_are_not_required() {
        let facts = in_main(
            "    let base = std::env::var(\"OPENAI_BASE_URL\").unwrap_or_else(|_| \"https://api.openai.com/v1\".into());\n\
             \x20   let key = std::env::var(\"OPENAI_API_KEY\").unwrap_or_default();\n\
             \x20   let token = std::env::var(\"SLACK_BOT_TOKEN\").expect(\"set it\");",
        );
        assert_eq!(values(&facts.required_env_reads), ["SLACK_BOT_TOKEN"]);
        assert_eq!(facts.env_read_defaults, ["https://api.openai.com/v1"]);
    }

    #[test]
    fn model_and_http_clients_are_told_apart() {
        let facts = facts_from_source(
            "use async_openai::Client as Oai;\n\
             fn main() {\n\
             \x20   let ai = Oai::new();\n\
             \x20   let http = reqwest::Client::new();\n\
             \x20   let h = reqwest::header::HeaderValue::from_static(\"x\");\n\
             }\n",
        );
        assert_eq!(values(&facts.llm_client_calls), ["Oai::new"]);
        assert_eq!(values(&facts.http_client_calls), ["reqwest::Client::new"]);
    }

    #[test]
    fn tracing_setup_and_propagation_are_recognised() {
        let facts = facts_from_source(
            "use opentelemetry_sdk::propagation::TraceContextPropagator;\n\
             fn main() {\n\
             \x20   let p = SdkTracerProvider::builder().with_batch_exporter(e).build();\n\
             \x20   opentelemetry::global::set_tracer_provider(p);\n\
             \x20   TraceContextPropagator::new().inject_context(&cx, &mut carrier);\n\
             }\n",
        );
        assert_eq!(
            facts.tracing,
            Tracing {
                sdk_imported: true,
                initialized: true
            }
        );
        assert!(facts.propagates_trace_context);
        let none = in_main("let c = reqwest::Client::new();");
        assert_eq!(none.tracing, Tracing::default());
        assert!(!none.propagates_trace_context);
    }

    #[test]
    fn log_sinks_are_told_apart() {
        let sinks = |src: &str| {
            facts_from_source(src)
                .log_sinks
                .into_iter()
                .map(|s| s.value)
                .collect::<Vec<_>>()
        };
        let file_only = sinks(
            "fn main() {\n\
             \x20   let a = tracing_appender::rolling::daily(\"/var/log\", \"agent.log\");\n\
             \x20   tracing_subscriber::fmt().with_writer(a).init();\n\
             }\n",
        );
        assert!(matches!(file_only[..], [LogSink::File(_)]), "{file_only:?}");
        assert_eq!(
            sinks("fn main() { tracing_subscriber::fmt().init(); }\n"),
            [LogSink::Stream]
        );
        assert_eq!(
            sinks("use tracing_subscriber::fmt;\nfn main() { let l = fmt::layer(); }\n"),
            [LogSink::Stream]
        );
        assert_eq!(
            sinks("fn main() { tracing_subscriber::fmt().with_writer(std::io::stderr).init(); }\n"),
            [LogSink::Stream]
        );
        assert_eq!(
            sinks("fn main() { env_logger::init(); }\n"),
            [LogSink::Stream]
        );
    }

    #[test]
    fn a_static_map_written_in_a_handler_is_shared_state() {
        let facts = facts_from_files([
            (
                "src/state.rs",
                "pub static SESSIONS: LazyLock<Mutex<HashMap<String, String>>> = LazyLock::new(Default::default);\n",
            ),
            (
                "src/main.rs",
                "async fn handle(k: String, v: String) {\n    SESSIONS.lock().unwrap().insert(k, v);\n}\n",
            ),
        ]);
        assert_eq!(values(&facts.shared_state_writes), ["SESSIONS"]);
        assert_eq!(facts.shared_state_writes[0].at.file, "src/main.rs");
    }

    #[test]
    fn a2a_and_mcp_addresses_are_collected() {
        let facts = in_main(
            "    let t = StreamableHttpClientTransport::from_uri(\"http://tools:9000/mcp\");\n\
             \x20   let c = A2AClient::new(\"http://weather-agent:8000\");",
        );
        assert_eq!(values(&facts.mcp_client_urls), ["http://tools:9000/mcp"]);
        assert_eq!(
            values(&facts.a2a_client_urls),
            ["http://weather-agent:8000"]
        );
    }

    #[test]
    fn the_agent_card_struct_is_located() {
        let facts = in_main("    let card = AgentCard { name: \"x\".into(), skills: vec![] };");
        assert_eq!(facts.agent_card_construction.map(|at| at.line), Some(2));
    }

    #[test]
    fn tests_examples_and_the_build_script_are_not_read() {
        let facts = facts_from_files([
            ("src/main.rs", "fn main() {}\n"),
            (
                "tests/it.rs",
                "fn t() { TcpListener::bind(\"127.0.0.1:1\"); }\n",
            ),
            (
                "examples/x.rs",
                "fn main() { TcpListener::bind(\"127.0.0.1:2\"); }\n",
            ),
            ("build.rs", "fn main() { let p = \"/data/x\"; }\n"),
        ]);
        assert!(facts.bind_hosts.is_empty());
        assert!(facts.value_strings.is_empty());
    }

    #[test]
    fn detects_a_cargo_project() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!RustReader.detect(dir.path()));
        std::fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        assert!(RustReader.detect(dir.path()));
    }
}
