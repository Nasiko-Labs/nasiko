//! What a language reader reports about an agent's code, in a shape that is
//! the same for every language. The rules read only these facts, never a
//! syntax tree, so a new language adds a reader and no rules.
//!
//! Each fact carries where it was seen, so a finding can point at the file,
//! the line and the exact byte range Doctor will edit.

use std::collections::BTreeMap;

use crate::schema::{Location, MAX_SNIPPET_CHARS};

/// A value seen in the code, and where.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fact<T> {
    pub value: T,
    pub at: Location,
}

/// The code facts of one agent, gathered by its language's reader.
#[derive(Debug, Clone, Default)]
pub struct CodeFacts {
    /// Files whose parse had errors. A rule that would otherwise pass falls
    /// back to `Unknown`, since the missing part may hold the evidence.
    pub unparsed_files: Vec<String>,
    /// String literals used as values. Comments, docstrings and other bare
    /// string statements are never here.
    pub value_strings: Vec<Fact<String>>,
    /// Addresses the code tells its server to listen on: `host=` on a server
    /// call, a `--host` flag's default, `host = "..."`. Reading order.
    pub bind_hosts: Vec<Fact<String>>,
    /// Every place a port reaches a server or a port flag, in reading order.
    pub ports: Vec<Fact<PortUse>>,
    /// Env var names read with no fallback, one per name (its first read),
    /// sorted by name. A read with a default cannot fail when the variable is
    /// unset, so it is not here.
    pub required_env_reads: Vec<Fact<String>>,
    pub tracing: Tracing,
    /// Where log records are sent, as set up in code.
    pub log_sinks: Vec<Fact<LogSink>>,
    /// Where the code builds its A2A agent card, if it does.
    pub agent_card_construction: Option<Location>,
    /// Calls into a model provider's SDK: `OpenAI()`, `ChatOpenAI(...)`,
    /// `litellm.completion(...)`. Each carries the callee as written.
    pub llm_client_calls: Vec<Fact<String>>,
    /// Calls through a general HTTP client: `requests.post(...)`,
    /// `httpx.AsyncClient()`. Where they go cannot be told from the call.
    pub http_client_calls: Vec<Fact<String>>,
    /// The code itself turns on trace-context propagation for outbound calls:
    /// an instrumentor, or a manual inject.
    pub propagates_trace_context: bool,
    /// Literal URLs handed to an A2A client or card resolver.
    pub a2a_client_urls: Vec<Fact<String>>,
    /// Literal URLs handed to an MCP client.
    pub mcp_client_urls: Vec<Fact<String>>,
    /// String defaults of env reads, used only when the variable is unset:
    /// `os.getenv("OPENAI_BASE_URL", "https://api.openai.com/v1")`.
    pub env_read_defaults: Vec<String>,
    /// Writes, inside a function, into a container bound at module level:
    /// state every request shares, and a park loses. One per container, at
    /// its first write.
    pub shared_state_writes: Vec<Fact<String>>,
    /// The code keeps its state through the platform's state API: it names
    /// the API's env var, or uses one of the platform's state libraries,
    /// which read that variable themselves.
    pub uses_state_api: bool,
    /// Why reading stopped before every source file was read (a size limit).
    pub unread: Option<String>,
}

impl CodeFacts {
    /// Every source file was read and parsed. When not, a rule that finds no
    /// problem cannot pass: the evidence may be in the part not seen.
    pub fn read_completely(&self) -> bool {
        self.unparsed_files.is_empty() && self.unread.is_none()
    }
}

/// A port the code hands to a server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortUse {
    /// A concrete number, written as a literal (quoted or not).
    Literal(i64),
    /// The default of a command-line flag (`--port`, `-port`): the port only
    /// when the start command does not pass the flag. `name` is the flag
    /// without its dashes.
    Flag { name: String, default: i64 },
    /// An env var's value, or `default` when it is unset:
    /// `process.env.WEBHOOK_PORT || 42424`, `int(os.getenv("APP_PORT", "5000"))`.
    EnvFallback { var: String, default: i64 },
    /// The port arrives by a route the reader cannot evaluate; the reason says
    /// which, for the developer.
    Unresolvable(&'static str),
}

/// Whether the code sets up span export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tracing {
    /// The OpenTelemetry SDK is imported.
    pub sdk_imported: bool,
    /// A tracer provider or propagator is actually set up, not just imported.
    pub initialized: bool,
}

/// Where a logging setup sends records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LogSink {
    /// A file inside the container; the text is the handler as written.
    File(String),
    /// stdout or stderr.
    Stream,
}

/// The first fact for each value in reading order (file, then position),
/// sorted by value. An empty value names nothing and is dropped.
pub fn first_per_value(mut facts: Vec<Fact<String>>) -> Vec<Fact<String>> {
    facts.sort_by(|a, b| (&a.at.file, a.at.start_byte).cmp(&(&b.at.file, b.at.start_byte)));
    let mut first: BTreeMap<String, Fact<String>> = BTreeMap::new();
    for fact in facts {
        if !fact.value.is_empty() {
            first.entry(fact.value.clone()).or_insert(fact);
        }
    }
    first.into_values().collect()
}

/// Builds a location for the code at `start_byte..end_byte` of `source`. The
/// snippet is the whole line the code starts on, trimmed and cut to
/// `MAX_SNIPPET_CHARS`: the line a developer recognises, never more.
pub fn locate(file: &str, source: &str, start_byte: usize, end_byte: usize) -> Location {
    let (line, snippet) = source
        .get(..start_byte)
        .map(|before| line_at(source, before))
        .unwrap_or_default();
    Location {
        file: file.to_string(),
        line,
        start_byte,
        end_byte,
        snippet,
    }
}

/// The 1-based number and the trimmed, cut text of the line that `before`
/// (a prefix of `source`) ends on.
fn line_at(source: &str, before: &str) -> (u32, String) {
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    let line_end = source[before.len()..]
        .find('\n')
        .map_or(source.len(), |newline| before.len() + newline);
    let number = before.matches('\n').count() + 1;
    let text = source[line_start..line_end].trim();
    (
        u32::try_from(number).unwrap_or(u32::MAX),
        text.chars().take(MAX_SNIPPET_CHARS).collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_location_names_its_line_and_keeps_the_exact_range() {
        let source = "import os\nuvicorn.run(app, port=5000)\nprint()\n";
        let start = source.find("5000").unwrap();
        let at = locate("main.py", source, start, start + 4);
        assert_eq!(at.file, "main.py");
        assert_eq!(at.line, 2);
        assert_eq!(&source[at.start_byte..at.end_byte], "5000");
        assert_eq!(at.snippet, "uvicorn.run(app, port=5000)");
    }

    #[test]
    fn the_first_line_and_a_line_with_no_newline_after_it_work() {
        let at = locate("a.py", "x = 1", 4, 5);
        assert_eq!((at.line, at.snippet.as_str()), (1, "x = 1"));
    }

    /// A long line is cut, never stored whole.
    #[test]
    fn a_long_line_is_cut_to_the_snippet_limit() {
        let source = format!("x = \"{}\"\n", "é".repeat(1_000));
        let at = locate("a.py", &source, 4, source.len() - 1);
        assert_eq!(at.snippet.chars().count(), MAX_SNIPPET_CHARS);
    }

    /// A range a reader got wrong must not panic.
    #[test]
    fn a_range_past_the_end_does_not_panic() {
        let at = locate("a.py", "abc", 99, 120);
        assert_eq!((at.line, at.snippet.as_str()), (0, ""));
    }
}
