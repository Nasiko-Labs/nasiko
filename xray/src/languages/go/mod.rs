//! The Go reader: parses every `.go` file once (`ast`), then turns Go idioms
//! — `http.ListenAndServe(":8000", mux)`, `flag.Int("port", ...)`,
//! `os.Getenv`, a package-level map written in a handler — into the same
//! `CodeFacts` the other readers produce.
//!
//! As in the other readers, each idiom list is data, so supporting another
//! framework is one entry and one test.

mod ast;

use std::collections::BTreeMap;
use std::path::Path;

use ast::{CallInfo, Composite, GoFile, Literal};

use super::{LanguageReader, STATE_URL_VAR};
use crate::facts::{CodeFacts, Fact, LogSink, PortUse, Tracing, first_per_value};
use crate::schema::Language;
use crate::walk;

/// Files that mark a Go module or program.
const PROJECT_FILES: &[&str] = &["go.mod", "main.go"];

pub struct GoReader;

impl LanguageReader for GoReader {
    fn language(&self) -> Language {
        Language::Go
    }

    fn detect(&self, dir: &Path) -> bool {
        PROJECT_FILES.iter().any(|p| dir.join(p).exists())
    }

    fn read(&self, dir: &Path) -> CodeFacts {
        let tree = walk::source_files(dir, &["go"]);
        let mut facts = facts_from_files(
            tree.files
                .iter()
                .map(|f| (f.path.as_str(), f.text.as_str())),
        );
        facts.unread = tree.stopped;
        facts
    }
}

/// Parses `(path, source)` pairs and gathers their facts. Test files
/// (`_test.go`) are not part of the agent's program and are skipped.
pub(crate) fn facts_from_files<'a>(
    files: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> CodeFacts {
    let go = GoSources {
        files: files
            .into_iter()
            .filter(|(path, _)| !path.ends_with("_test.go"))
            .filter_map(|(path, source)| ast::parse_go(path, source))
            .collect(),
    };
    CodeFacts {
        unparsed_files: go
            .files
            .iter()
            .filter(|f| !f.parse_ok)
            .map(|f| f.path.clone())
            .collect(),
        value_strings: go
            .files
            .iter()
            .flat_map(|f| f.strings.iter().cloned())
            .collect(),
        bind_hosts: bind_hosts(&go),
        ports: port_uses(&go),
        required_env_reads: required_env_reads(&go),
        tracing: tracing(&go),
        log_sinks: log_sinks(&go),
        agent_card_construction: go
            .composites()
            .find(|c| c.type_tail() == CARD_TYPE)
            .map(|c| c.at.clone()),
        llm_client_calls: client_calls(&go, LLM_PACKAGES),
        http_client_calls: client_calls(&go, HTTP_PACKAGES),
        propagates_trace_context: propagates_trace_context(&go),
        a2a_client_urls: a2a_client_urls(&go),
        mcp_client_urls: mcp_client_urls(&go),
        env_read_defaults: env_read_defaults(&go),
        shared_state_writes: shared_state_writes(&go),
        uses_state_api: go
            .files
            .iter()
            .flat_map(|f| f.strings.iter())
            .any(|s| s.value == STATE_URL_VAR),
        unread: None,
    }
}

struct GoSources {
    files: Vec<GoFile>,
}

impl GoSources {
    fn calls(&self) -> impl Iterator<Item = &CallInfo> {
        self.files.iter().flat_map(|f| f.calls.iter())
    }

    fn composites(&self) -> impl Iterator<Item = &Composite> {
        self.files.iter().flat_map(|f| f.composites.iter())
    }

    fn calls_with_file(&self) -> impl Iterator<Item = (&GoFile, &CallInfo)> {
        self.files
            .iter()
            .flat_map(|f| f.calls.iter().map(move |c| (f, c)))
    }

    fn imports_prefixed(&self, prefix: &str) -> bool {
        self.files
            .iter()
            .flat_map(|f| f.imports.iter())
            .any(|i| i.path.starts_with(prefix))
    }
}

/// Import paths whose package name is not their last segment.
const PACKAGE_NAMES: &[(&str, &str)] = &[("github.com/anthropics/anthropic-sdk-go", "anthropic")];

/// The name an import binds: its alias, a known name, or the last path
/// segment with Go's naming habits removed (`go-openai` and `openai-go/v3`
/// are package `openai`, `lumberjack.v2` is `lumberjack`).
fn package_name(path: &str) -> String {
    if let Some((_, name)) = PACKAGE_NAMES.iter().find(|(p, _)| *p == path) {
        return (*name).to_string();
    }
    let mut segments = path.rsplit('/');
    let mut last = segments.next().unwrap_or(path);
    if is_major_version(last) {
        last = segments.next().unwrap_or(last);
    }
    let last = last.split_once(".v").map_or(last, |(name, _)| name);
    last.trim_start_matches("go-")
        .trim_end_matches("-go")
        .replace('-', "")
}

fn is_major_version(segment: &str) -> bool {
    segment
        .strip_prefix('v')
        .is_some_and(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
}

/// The import path a call goes through, when its callee starts at an
/// imported package: `openai.NewClient(...)` after importing
/// `github.com/sashabaranov/go-openai`.
fn package_of<'f>(file: &'f GoFile, call: &CallInfo) -> Option<&'f str> {
    let root = call.callee_root();
    file.imports
        .iter()
        .find(|i| match &i.alias {
            Some(alias) => alias == root,
            None => package_name(&i.path) == root,
        })
        .map(|i| i.path.as_str())
}

// ---------------------------------------------------------------- ports ----

/// Calls that take a listen address: `net/http`, gin's `Run`, echo's
/// `Start`, fiber's `Listen`, `net.Listen("tcp", addr)`.
const LISTEN_CALLS: &[&str] = &[
    "ListenAndServe",
    "ListenAndServeTLS",
    "Listen",
    "Run",
    "RunTLS",
    "Start",
    "StartTLS",
];

/// Struct types whose `Addr` field is the listen address: `http.Server`.
const SERVER_TYPES: &[&str] = &["Server"];
const ADDR_FIELD: &str = "Addr";

/// `flag` and pflag registrations: `flag.Int(name, default, usage)`,
/// `flag.IntVar(&p, name, default, usage)`, and pflag's `...P` forms with a
/// shorthand before the default.
const FLAG_CALLS: &[&str] = &[
    "Int",
    "String",
    "Uint",
    "IntVar",
    "StringVar",
    "UintVar",
    "IntP",
    "StringP",
    "IntVarP",
    "StringVarP",
];

/// Every place a port reaches a server, in reading order: calls, then struct
/// literals, then `port := 5000` / `addr := ":5000"`. A port read from the
/// environment is not here: the platform always sets `PORT`.
fn port_uses(go: &GoSources) -> Vec<Fact<PortUse>> {
    let from_calls = go.calls().filter_map(|call| {
        call_port(call).map(|value| Fact {
            value,
            at: call.at.clone(),
        })
    });
    let from_composites = go.composites().filter_map(|c| {
        server_addr(c)
            .and_then(|addr| address_port(&addr))
            .map(|port| Fact {
                value: PortUse::Literal(port),
                at: c.at.clone(),
            })
    });
    let from_bindings = go.files.iter().flat_map(|file| {
        let env_vars = env_held(file);
        file.bindings.iter().filter_map(move |b| {
            let is_port = b.name.eq_ignore_ascii_case("port");
            if !is_port && !is_addr_name(&b.name) {
                return None;
            }
            let as_port = |value: &str| {
                if is_port {
                    value.trim().parse().ok()
                } else {
                    address_port(value)
                }
            };
            let value = match (&b.value, env_vars.get(b.name.as_str())) {
                // `port = "5000"` after `if port == "" {`: the fallback.
                (Literal::Str(s), Some(var)) => PortUse::EnvFallback {
                    var: (*var).to_string(),
                    default: as_port(s)?,
                },
                (Literal::EnvDefault { var, default }, _) => PortUse::EnvFallback {
                    var: var.clone(),
                    default: as_port(default)?,
                },
                (Literal::Str(s), None) => PortUse::Literal(as_port(s)?),
                (Literal::Int(n), _) if is_port => PortUse::Literal(*n),
                _ => return None,
            };
            Some(Fact {
                value,
                at: b.at.clone(),
            })
        })
    });
    from_calls
        .chain(from_composites)
        .chain(from_bindings)
        .collect()
}

/// Variables that hold an env read and are tested for being unset, by the
/// env var they hold: `port := os.Getenv("APP_PORT"); if port == "" {...}`.
fn env_held(file: &GoFile) -> std::collections::HashMap<&str, &str> {
    file.env_reads
        .iter()
        .filter_map(|r| {
            let variable = r.stored_in.as_deref()?;
            file.checked_for_empty
                .contains(variable)
                .then_some((variable, r.name.as_str()))
        })
        .collect()
}

fn call_port(call: &CallInfo) -> Option<PortUse> {
    let tail = call.callee_tail();
    if LISTEN_CALLS.contains(&tail) {
        return call
            .positional
            .iter()
            .filter_map(Literal::as_str)
            .find_map(address_port)
            .map(PortUse::Literal);
    }
    let (name, default) = flag_registration(call)?;
    if is_port_flag(name) {
        let default = default.as_int_lenient()?;
        return Some(PortUse::Flag {
            name: name.to_string(),
            default,
        });
    }
    if is_addr_name(name) {
        let default = default.as_str().and_then(address_port)?;
        return Some(PortUse::Flag {
            name: name.to_string(),
            default,
        });
    }
    None
}

/// The name and default of a `flag` or pflag registration.
fn flag_registration(call: &CallInfo) -> Option<(&str, &Literal)> {
    let tail = call.callee_tail();
    if !FLAG_CALLS.contains(&tail) {
        return None;
    }
    let (index, name) = call.first_str()?;
    let shorthand = usize::from(tail.ends_with('P'));
    let default = call.positional.get(index + 1 + shorthand)?;
    Some((name, default))
}

/// Literal listen hosts, in reading order: from listen calls, `Server{Addr}`,
/// host and address flags, and `host := "..."` / `addr := "..."`. An address
/// built with `fmt.Sprintf("0.0.0.0:%d", port)` names its host too. `":8000"`
/// names none: Go listens on every interface.
fn bind_hosts(go: &GoSources) -> Vec<Fact<String>> {
    let from_calls = go.calls().filter_map(|call| {
        let host = if LISTEN_CALLS.contains(&call.callee_tail()) {
            call.positional.iter().find_map(address_host)
        } else {
            flag_registration(call).and_then(|(name, default)| {
                if is_host_flag(name) {
                    default.as_str().map(str::to_string)
                } else if is_addr_name(name) {
                    address_host(default)
                } else {
                    None
                }
            })
        };
        host.map(|value| Fact {
            value,
            at: call.at.clone(),
        })
    });
    let from_composites = go.composites().filter_map(|c| {
        let host = c
            .field(ADDR_FIELD)
            .filter(|_| SERVER_TYPES.contains(&c.type_tail()));
        host.and_then(address_host).map(|value| Fact {
            value,
            at: c.at.clone(),
        })
    });
    let from_bindings = go
        .files
        .iter()
        .flat_map(|f| f.bindings.iter())
        .filter_map(|b| {
            let host = if b.name.eq_ignore_ascii_case("host") {
                b.value.as_str().map(str::to_string)
            } else if is_addr_name(&b.name) {
                address_host(&b.value)
            } else {
                None
            };
            host.map(|value| Fact {
                value,
                at: b.at.clone(),
            })
        });
    from_calls
        .chain(from_composites)
        .chain(from_bindings)
        .collect()
}

fn server_addr(c: &Composite) -> Option<String> {
    if !SERVER_TYPES.contains(&c.type_tail()) {
        return None;
    }
    c.field(ADDR_FIELD)?.as_str().map(str::to_string)
}

/// `addr`, `address`, `listenAddr`, `http-addr`.
fn is_addr_name(name: &str) -> bool {
    let name = name.trim_start_matches('-').to_ascii_lowercase();
    name == "address" || name.ends_with("addr")
}

fn is_port_flag(name: &str) -> bool {
    name == "port" || name.ends_with("-port") || name.ends_with("_port")
}

fn is_host_flag(name: &str) -> bool {
    name == "host" || name.ends_with("-host") || name.ends_with("_host")
}

/// The port of a listen address: `":8000"`, `"0.0.0.0:8000"`. `None` for a
/// URL, a format string or anything else.
fn address_port(addr: &str) -> Option<i64> {
    let (_, port) = split_address(addr)?;
    port.parse().ok()
}

/// The host of a listen address, as a literal or as a `Sprintf` format:
/// `"127.0.0.1:8000"` and `fmt.Sprintf("localhost:%d", port)` both give the
/// host. `":8000"` gives none.
fn address_host(value: &Literal) -> Option<String> {
    let addr = match value {
        Literal::Str(s) => s.as_str(),
        Literal::Call {
            callee,
            first_str: Some(format),
        } if callee.ends_with("Sprintf") => format,
        _ => return None,
    };
    let (host, port) = split_address(addr)?;
    // Port 0: the OS picks a free port, so it is a helper the platform never routes to, not the agent's server.
    (!host.is_empty() && port != "0").then(|| host.to_string())
}

/// `host:port` with brackets around an IPv6 host removed. Refuses anything
/// with a scheme, a path or spaces, which a listen address never has.
fn split_address(addr: &str) -> Option<(&str, &str)> {
    if addr.contains("://") || addr.contains('/') || addr.contains(char::is_whitespace) {
        return None;
    }
    let (host, port) = addr.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    let host_ok = host
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    host_ok.then_some((host, port))
}

// ------------------------------------------------------------ env reads ----

/// Env var names read with nothing to fall back to, one per name at its
/// first read, sorted by name. A value stored in a variable that is tested
/// against `""` has a fallback.
fn required_env_reads(go: &GoSources) -> Vec<Fact<String>> {
    let reads = go
        .files
        .iter()
        .flat_map(|f| f.env_reads.iter().map(move |r| (f, r)))
        .filter(|(file, read)| !is_guarded(file, read))
        .map(|(_, read)| Fact {
            value: read.name.clone(),
            at: read.at.clone(),
        })
        .collect();
    first_per_value(reads)
}

fn is_guarded(file: &GoFile, read: &ast::EnvRead) -> bool {
    read.guarded
        || read
            .stored_in
            .as_ref()
            .is_some_and(|v| file.checked_for_empty.contains(v))
}

/// The string fallbacks of env reads: `cmp.Or`'s last argument, and the
/// literals assigned to a variable that holds an env read and is tested
/// against `""` (`if base == "" { base = "https://..." }`).
fn env_read_defaults(go: &GoSources) -> Vec<String> {
    go.files
        .iter()
        .flat_map(|file| {
            let fallback_vars: Vec<&str> = file
                .env_reads
                .iter()
                .filter_map(|r| r.stored_in.as_deref())
                .filter(|v| file.checked_for_empty.contains(*v))
                .collect();
            let assigned = file
                .bindings
                .iter()
                .filter(move |b| fallback_vars.contains(&b.name.as_str()))
                .filter_map(|b| b.value.as_str().map(str::to_string));
            file.env_defaults.iter().cloned().chain(assigned)
        })
        .collect()
}

// --------------------------------------------------------------- tracing ----

const OTEL_MODULE_PREFIX: &str = "go.opentelemetry.io/otel";

/// Calls that set up span export.
const OTEL_INIT_CALLS: &[&str] = &[
    "NewTracerProvider",
    "SetTracerProvider",
    "SetTextMapPropagator",
];

fn tracing(go: &GoSources) -> Tracing {
    Tracing {
        sdk_imported: go.imports_prefixed(OTEL_MODULE_PREFIX),
        initialized: go
            .calls()
            .any(|c| OTEL_INIT_CALLS.contains(&c.callee_tail())),
    }
}

/// The OpenTelemetry instrumentation for outbound `net/http` calls.
const OTELHTTP_PACKAGE: &str = "go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp";

/// otelhttp's outbound helpers. `NewHandler` instruments the server side,
/// which does not propagate anything outward.
const OTELHTTP_OUTBOUND: &[&str] = &["NewTransport", "Get", "Post", "PostForm", "Head"];

/// Evidence the code propagates trace context on outbound calls: an otelhttp
/// transport, or an OpenTelemetry propagator's `Inject`.
fn propagates_trace_context(go: &GoSources) -> bool {
    let transport = go.calls_with_file().any(|(file, call)| {
        package_of(file, call) == Some(OTELHTTP_PACKAGE)
            && OTELHTTP_OUTBOUND.contains(&call.callee_tail())
    });
    let manual_inject =
        go.imports_prefixed(OTEL_MODULE_PREFIX) && go.calls().any(|c| c.callee_tail() == "Inject");
    transport || manual_inject
}

// --------------------------------------------------------------- logging ----

/// Calls whose first argument is where log records go: `log.SetOutput(w)`,
/// logrus' `SetOutput`, `slog.NewJSONHandler(w, ...)`.
const LOG_OUTPUT_CALLS: &[&str] = &["SetOutput", "NewJSONHandler", "NewTextHandler"];

/// Writers that are the process's own streams.
const STREAMS: &[&str] = &["os.Stdout", "os.Stderr"];

/// A writer that fans out, almost always to a stream and a file.
const MULTI_WRITER: &str = "io.MultiWriter";

/// Calls that open a file to write to.
const FILE_OPENERS: &[&str] = &["os.Create", "os.OpenFile"];

/// Rotating file loggers, used as the writer.
const FILE_LOGGER_TYPES: &[&str] = &["lumberjack.Logger"];

fn log_sinks(go: &GoSources) -> Vec<Fact<LogSink>> {
    let from_calls = go.calls_with_file().filter_map(|(file, call)| {
        if !LOG_OUTPUT_CALLS.contains(&call.callee_tail()) {
            return None;
        }
        let sink = writer_sink(file, call.positional.first()?)?;
        Some(Fact {
            value: match sink {
                Writer::Stream => LogSink::Stream,
                Writer::File => LogSink::File(call.callee.clone()),
            },
            at: call.at.clone(),
        })
    });
    let from_composites = go
        .composites()
        .filter(|c| FILE_LOGGER_TYPES.contains(&c.type_name.as_str()))
        .map(|c| Fact {
            value: LogSink::File(c.type_name.clone()),
            at: c.at.clone(),
        });
    from_calls.chain(from_composites).collect()
}

enum Writer {
    Stream,
    File,
}

/// Where a log writer goes: a stream, a file just opened, or a variable the
/// same file sets to one of those. Any other writer is not claimed either
/// way: the observability example in the a2a-go SDK passes a variable that
/// holds `os.Stderr`, and calling that a file was a false finding.
fn writer_sink(file: &GoFile, writer: &Literal) -> Option<Writer> {
    if let Some(sink) = writer_sink_direct(writer) {
        return Some(sink);
    }
    let Literal::Name(variable) = writer else {
        return None;
    };
    let values: Vec<Writer> = file
        .bindings
        .iter()
        .filter(|b| &b.name == variable)
        .filter_map(|b| writer_sink_direct(&b.value))
        .collect();
    // A stream anywhere among the values means records can reach stdout.
    if values.iter().any(|w| matches!(w, Writer::Stream)) {
        Some(Writer::Stream)
    } else {
        values.into_iter().next()
    }
}

/// `writer_sink` for a value written out, without following a variable.
fn writer_sink_direct(value: &Literal) -> Option<Writer> {
    match value {
        Literal::Name(name) if STREAMS.contains(&name.as_str()) => Some(Writer::Stream),
        Literal::Call { callee, .. } if callee == MULTI_WRITER => Some(Writer::Stream),
        Literal::Call { callee, .. } if FILE_OPENERS.contains(&callee.as_str()) => {
            Some(Writer::File)
        }
        _ => None,
    }
}

// --------------------------------------------------------------- clients ----

/// A package import path prefix and the calls through it that count; an
/// empty list means any.
type ClientTable = &'static [(&'static str, &'static [&'static str])];

/// Model provider SDKs and the frameworks that call providers themselves.
const LLM_PACKAGES: ClientTable = &[
    ("github.com/sashabaranov/go-openai", &[]),
    ("github.com/openai/openai-go", &[]),
    ("github.com/anthropics/anthropic-sdk-go", &[]),
    ("google.golang.org/genai", &[]),
    ("github.com/google/generative-ai-go/genai", &[]),
    ("github.com/tmc/langchaingo/llms/", &[]),
];

/// `net/http`'s outbound calls (it also serves), and resty.
const HTTP_PACKAGES: ClientTable = &[
    (
        "net/http",
        &[
            "Get",
            "Post",
            "PostForm",
            "Head",
            "NewRequest",
            "NewRequestWithContext",
        ],
    ),
    ("github.com/go-resty/resty", &[]),
];

/// Calls through a package in `table`, in reading order. A call further
/// down a chain (`openai.NewClient(key).CreateChatCompletion`) is the same
/// client as the first call in it, which is reported instead.
fn client_calls(go: &GoSources, table: ClientTable) -> Vec<Fact<String>> {
    go.calls_with_file()
        .filter(|(_, call)| !call.callee.contains("()"))
        .filter(|(file, call)| {
            package_of(file, call).is_some_and(|path| {
                table.iter().any(|(package, names)| {
                    in_package(path, package)
                        && (names.is_empty() || names.contains(&call.callee_tail()))
                })
            })
        })
        .map(|(_, call)| Fact {
            value: call.callee.clone(),
            at: call.at.clone(),
        })
        .collect()
}

/// `path` is `package`, a version of it (`.../openai-go/v3`) or a package
/// inside it. A `package` ending in `/` matches only inside.
fn in_package(path: &str, package: &str) -> bool {
    path == package
        || path
            .strip_prefix(package)
            .is_some_and(|rest| package.ends_with('/') || rest.starts_with('/'))
}

/// Calls that take a peer agent's address: trpc-a2a-go's
/// `client.NewA2AClient(url)`, a2a-go's card resolver.
const A2A_CLIENT_CALLS: &[&str] = &["NewA2AClient"];
const CARD_RESOLVER: &str = "Resolver.Resolve";

fn a2a_client_urls(go: &GoSources) -> Vec<Fact<String>> {
    urls_in_calls(go, |call| {
        A2A_CLIENT_CALLS.contains(&call.callee_tail()) || call.callee.ends_with(CARD_RESOLVER)
    })
}

/// mcp-go's client constructors, and the official SDK's transport structs
/// (`&mcp.StreamableClientTransport{Endpoint: url}`).
const MCP_CLIENT_CALLS: &[&str] = &["NewStreamableHttpClient", "NewSSEMCPClient"];
const MCP_TRANSPORT_TYPES: &[&str] = &["StreamableClientTransport", "SSEClientTransport"];
const ENDPOINT_FIELD: &str = "Endpoint";

fn mcp_client_urls(go: &GoSources) -> Vec<Fact<String>> {
    let from_calls = urls_in_calls(go, |call| MCP_CLIENT_CALLS.contains(&call.callee_tail()));
    let from_transports = go.composites().filter_map(|c| {
        let url = c
            .field(ENDPOINT_FIELD)
            .filter(|_| MCP_TRANSPORT_TYPES.contains(&c.type_tail()))?
            .as_str()
            .filter(|s| is_http_url(s))?;
        Some(Fact {
            value: url.to_string(),
            at: c.at.clone(),
        })
    });
    from_calls.into_iter().chain(from_transports).collect()
}

/// Literal `http(s)://` arguments of calls `takes_address` accepts.
fn urls_in_calls(go: &GoSources, takes_address: impl Fn(&CallInfo) -> bool) -> Vec<Fact<String>> {
    go.calls()
        .filter(|call| takes_address(call))
        .flat_map(|call| {
            call.positional
                .iter()
                .filter_map(Literal::as_str)
                .filter(|s| is_http_url(s))
                .map(|url| Fact {
                    value: url.to_string(),
                    at: call.at.clone(),
                })
        })
        .collect()
}

fn is_http_url(s: &str) -> bool {
    s.starts_with("http://") || s.starts_with("https://")
}

/// a2a-go's and trpc-a2a-go's card type.
const CARD_TYPE: &str = "AgentCard";

// ----------------------------------------------------------------- state ----

/// Writes inside a function into a container the same file declares at
/// package level, one per container at its first write. Go packages span
/// files, but a name written in one file and declared in another is rare
/// enough that matching within a file keeps a local variable of the same
/// name from reading as shared.
fn shared_state_writes(go: &GoSources) -> Vec<Fact<String>> {
    let mut first_write: BTreeMap<(String, String), Fact<String>> = BTreeMap::new();
    for file in &go.files {
        for write in &file.function_writes {
            if file
                .package_containers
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

/// Test helper: the facts of one `main.go`.
#[cfg(test)]
pub(crate) fn facts_from_source(source: &str) -> CodeFacts {
    facts_from_files([("main.go", source)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One `main.go` with `body` inside `func main()`.
    fn in_main(body: &str) -> CodeFacts {
        facts_from_source(&format!("package main\nfunc main() {{\n{body}\n}}\n"))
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

    fn callees(facts: &[Fact<String>]) -> Vec<&str> {
        facts.iter().map(|f| f.value.as_str()).collect()
    }

    #[test]
    fn package_names_follow_go_habits() {
        assert_eq!(package_name("net/http"), "http");
        assert_eq!(package_name("github.com/sashabaranov/go-openai"), "openai");
        assert_eq!(package_name("github.com/openai/openai-go/v3"), "openai");
        assert_eq!(
            package_name("github.com/anthropics/anthropic-sdk-go"),
            "anthropic"
        );
        assert_eq!(
            package_name("gopkg.in/natefinch/lumberjack.v2"),
            "lumberjack"
        );
        assert_eq!(package_name("github.com/a2aproject/a2a-go/v2/a2a"), "a2a");
    }

    #[test]
    fn listen_addresses_give_ports_and_hosts() {
        assert_eq!(
            ports("http.ListenAndServe(\":5000\", mux)"),
            [PortUse::Literal(5000)]
        );
        assert_eq!(ports("r.Run(\"0.0.0.0:8000\")"), [PortUse::Literal(8000)]);
        assert_eq!(
            ports("net.Listen(\"tcp\", \":9000\")"),
            [PortUse::Literal(9000)]
        );
        assert_eq!(ports("app.Listen(\":3000\")"), [PortUse::Literal(3000)]);
        assert_eq!(hosts("e.Start(\"127.0.0.1:8000\")"), ["127.0.0.1"]);
        assert_eq!(hosts("http.ListenAndServe(\"[::1]:8000\", nil)"), ["::1"]);
        assert!(hosts("http.ListenAndServe(\":8000\", nil)").is_empty());
    }

    /// The platform sets `PORT`, so an address built from it is not a
    /// hardcoded port; gin's `Run()` with no address reads `PORT` itself.
    #[test]
    fn a_port_from_the_env_is_not_a_port_use() {
        for body in [
            "http.ListenAndServe(\":\"+os.Getenv(\"PORT\"), mux)",
            "r.Run()",
            "cmd.Run()",
            "http.ListenAndServe(addr, mux)",
        ] {
            assert!(ports(body).is_empty(), "{body}");
        }
    }

    #[test]
    fn a_port_zero_listener_is_not_the_server() {
        assert!(hosts("net.Listen(\"tcp\", \"127.0.0.1:0\")").is_empty());
    }

    #[test]
    fn an_env_port_with_a_fallback_is_a_port_use() {
        let env = |var: &str, default| PortUse::EnvFallback {
            var: var.into(),
            default,
        };
        assert_eq!(
            ports(
                "\tport := os.Getenv(\"APP_PORT\")\n\tif port == \"\" {\n\t\tport = \"5000\"\n\t}"
            ),
            [env("APP_PORT", 5000)]
        );
        assert_eq!(
            ports("\taddr := cmp.Or(os.Getenv(\"LISTEN_ADDR\"), \":9000\")"),
            [env("LISTEN_ADDR", 9000)]
        );
    }

    #[test]
    fn server_structs_and_address_variables_are_read() {
        assert_eq!(
            ports("srv := &http.Server{Addr: \":5000\", Handler: mux}"),
            [PortUse::Literal(5000)]
        );
        assert_eq!(
            hosts("srv := &http.Server{Addr: \"localhost:8000\"}"),
            ["localhost"]
        );
        assert_eq!(ports("addr := \":7000\""), [PortUse::Literal(7000)]);
        assert_eq!(ports("port := 7001"), [PortUse::Literal(7001)]);
        assert_eq!(
            hosts("addr := fmt.Sprintf(\"0.0.0.0:%d\", *port)"),
            ["0.0.0.0"]
        );
    }

    /// `oss/agents/weather/main.go`: the default is 5001 and the Dockerfile
    /// passes `-port 8000`.
    #[test]
    fn flag_ports_carry_their_flag_name() {
        let facts = facts_from_source(
            "package main\nvar port = flag.Int(\"port\", 5001, \"Port to listen on\")\n",
        );
        assert_eq!(
            facts
                .ports
                .iter()
                .map(|p| p.value.clone())
                .collect::<Vec<_>>(),
            [PortUse::Flag {
                name: "port".into(),
                default: 5001
            }]
        );
        assert_eq!(
            ports("flag.StringVar(&addr, \"addr\", \":8080\", \"listen address\")"),
            [PortUse::Flag {
                name: "addr".into(),
                default: 8080
            }]
        );
        assert_eq!(
            ports("cmd.Flags().IntVarP(&port, \"port\", \"p\", 9000, \"port\")"),
            [PortUse::Flag {
                name: "port".into(),
                default: 9000
            }]
        );
        assert!(ports("flag.Int(\"workers\", 4, \"n\")").is_empty());
    }

    /// The idiom of the platform's own Go agents (`oss/agents/weather/llm.go`).
    #[test]
    fn an_env_var_tested_for_empty_has_a_fallback() {
        let facts = in_main(
            "\tbase := os.Getenv(\"OPENAI_BASE_URL\")\n\
             \tif base == \"\" {\n\
             \t\tbase = \"https://api.openai.com/v1\"\n\
             \t}\n\
             \tkey := os.Getenv(\"OPENAI_API_KEY\")\n\
             \t_ = key",
        );
        assert_eq!(callees(&facts.required_env_reads), ["OPENAI_API_KEY"]);
        assert_eq!(facts.env_read_defaults, ["https://api.openai.com/v1"]);
    }

    #[test]
    fn model_and_http_clients_are_told_apart() {
        let facts = facts_from_source(
            "package main\n\
             import (\n\t\"net/http\"\n\toai \"github.com/sashabaranov/go-openai\"\n)\n\
             func main() {\n\
             \tc := oai.NewClient(key)\n\
             \treq, _ := http.NewRequest(\"GET\", u, nil)\n\
             \tmux := http.NewServeMux()\n\
             }\n",
        );
        assert_eq!(callees(&facts.llm_client_calls), ["oai.NewClient"]);
        assert_eq!(callees(&facts.http_client_calls), ["http.NewRequest"]);
    }

    #[test]
    fn tracing_setup_and_propagation_are_recognised() {
        let facts = facts_from_source(
            "package main\n\
             import (\n\
             \t\"go.opentelemetry.io/otel\"\n\
             \tsdktrace \"go.opentelemetry.io/otel/sdk/trace\"\n\
             \t\"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp\"\n\
             )\n\
             func main() {\n\
             \ttp := sdktrace.NewTracerProvider()\n\
             \totel.SetTracerProvider(tp)\n\
             \tclient := &http.Client{Transport: otelhttp.NewTransport(http.DefaultTransport)}\n\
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

        let handler_only = facts_from_source(
            "package main\nimport \"go.opentelemetry.io/contrib/instrumentation/net/http/otelhttp\"\nfunc main() { otelhttp.NewHandler(mux, \"a\") }\n",
        );
        assert!(!handler_only.propagates_trace_context);
    }

    #[test]
    fn log_outputs_are_told_apart() {
        let sinks = |body: &str| {
            in_main(body)
                .log_sinks
                .into_iter()
                .map(|s| s.value)
                .collect::<Vec<_>>()
        };
        assert!(matches!(
            sinks("f, _ := os.OpenFile(\"/var/log/a.log\", 0, 0)\nlog.SetOutput(f)")[..],
            [LogSink::File(_)]
        ));
        assert_eq!(
            sinks("var out io.Writer = os.Stderr\nlog.SetOutput(out)"),
            [LogSink::Stream]
        );
        assert!(
            sinks("log.SetOutput(w)").is_empty(),
            "an unknown writer is not claimed"
        );
        assert_eq!(sinks("log.SetOutput(os.Stdout)"), [LogSink::Stream]);
        assert_eq!(
            sinks("log.SetOutput(io.MultiWriter(os.Stdout, f))"),
            [LogSink::Stream]
        );
        assert!(matches!(
            sinks("log.SetOutput(&lumberjack.Logger{Filename: \"/var/log/a.log\"})")[..],
            [LogSink::File(_)]
        ));
        assert_eq!(
            sinks("h := slog.NewJSONHandler(os.Stderr, nil)"),
            [LogSink::Stream]
        );
    }

    #[test]
    fn a2a_and_mcp_addresses_are_collected() {
        let facts = in_main(
            "\tc, _ := client.NewA2AClient(\"http://weather-agent:8000\")\n\
             \tt := &mcp.StreamableClientTransport{Endpoint: \"http://tools:9000/mcp\"}\n\
             \tm, _ := mcpclient.NewStreamableHttpClient(\"http://other:9001/mcp\")",
        );
        assert_eq!(
            callees(&facts.a2a_client_urls),
            ["http://weather-agent:8000"]
        );
        assert_eq!(
            callees(&facts.mcp_client_urls),
            ["http://other:9001/mcp", "http://tools:9000/mcp"]
        );
    }

    #[test]
    fn the_agent_card_struct_is_located() {
        let facts = in_main("\tcard := &a2a.AgentCard{Name: \"x\"}");
        assert_eq!(facts.agent_card_construction.map(|at| at.line), Some(3));
    }

    #[test]
    fn a_package_map_written_in_a_handler_is_shared_state() {
        let facts = facts_from_source(
            "package main\n\
             var conversations = map[string][]string{}\n\
             func handle(user, msg string) {\n\
             \tconversations[user] = append(conversations[user], msg)\n\
             }\n",
        );
        assert_eq!(callees(&facts.shared_state_writes), ["conversations"]);
        assert_eq!(facts.shared_state_writes[0].at.line, 4);
    }

    #[test]
    fn test_files_are_not_read() {
        let facts = facts_from_files([
            ("main.go", "package main\n"),
            (
                "main_test.go",
                "package main\nfunc T() { http.ListenAndServe(\"127.0.0.1:1\", nil) }\n",
            ),
        ]);
        assert!(facts.bind_hosts.is_empty());
    }

    #[test]
    fn detects_a_go_module() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!GoReader.detect(dir.path()));
        std::fs::write(dir.path().join("go.mod"), "module x\n").unwrap();
        assert!(GoReader.detect(dir.path()));
    }
}
