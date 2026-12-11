use std::path::Path;

use super::calls::starts_auto_instrumented;
use crate::facts::CodeFacts;
use crate::rules::id;
use crate::schema::{Finding, Outcome};

/// A warning, never blocking: a missing tracer costs visibility, not startup.
/// The agent runs, serves A2A and answers requests; it just can't be traced.
///
/// A start command under an OpenTelemetry launcher (`opentelemetry-instrument`,
/// or Node's `--require @opentelemetry/auto-instrumentations-node/register`,
/// the setup `oss/docs/AGENT_LIFECYCLE.md` tells Node agents to use) exports
/// spans with no tracing code at all.
pub fn collect(dir: &Path, code: &CodeFacts) -> Vec<Finding> {
    if starts_auto_instrumented(dir) {
        return Vec::new();
    }
    span_export_problem(code).into_iter().collect()
}

fn span_export_problem(code: &CodeFacts) -> Option<Finding> {
    if !code.tracing.sdk_imported {
        return Some(Finding::in_source(
            id::NO_SPAN_EXPORT,
            Outcome::Gap,
            "The code never imports the OpenTelemetry SDK.",
        ));
    }
    if !code.tracing.initialized {
        return Some(Finding::in_source(
            id::NO_SPAN_EXPORT,
            Outcome::Unknown,
            "OpenTelemetry is imported but never set up with a tracer provider.",
        ));
    }
    // A file that didn't parse cleanly may simply not contain the evidence,
    // so a confident pass isn't available.
    if !code.read_completely() {
        return Some(Finding::in_source(
            id::NO_SPAN_EXPORT,
            Outcome::Unknown,
            "Tracing setup was found, but some source could not be fully read or parsed.",
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::outcome;
    use crate::languages::python::facts_from_source as sources_from;

    /// Checks code with a Dockerfile that starts it plainly.
    fn check(code: &CodeFacts) -> Vec<Finding> {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Dockerfile"),
            "FROM p\nCMD [\"python\", \"main.py\"]\n",
        )
        .unwrap();
        collect(dir.path(), code)
    }

    /// The setup the platform's docs give Node agents: no tracing code, the
    /// launcher in the Dockerfile.
    #[test]
    fn an_auto_instrumenting_dockerfile_exports_spans() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("Dockerfile"),
            "FROM node:20\nENV NODE_OPTIONS=\"--require @opentelemetry/auto-instrumentations-node/register\"\nCMD [\"node\", \"index.js\"]\n",
        )
        .unwrap();
        assert!(collect(dir.path(), &sources_from("print('hello')\n")).is_empty());
    }

    #[test]
    fn gap_when_no_otel_import_anywhere() {
        assert_eq!(
            outcome(&check(&sources_from("print('hello')\n"))),
            Outcome::Gap
        );
    }

    #[test]
    fn unknown_when_imported_but_never_initialized() {
        assert_eq!(
            outcome(&check(&sources_from("from opentelemetry import trace\n"))),
            Outcome::Unknown
        );
    }

    #[test]
    fn pass_when_imported_and_initialized() {
        let src = "from opentelemetry.sdk.trace import TracerProvider\n\
                   tracer_provider = TracerProvider()\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass);
    }

    #[test]
    fn pass_via_set_tracer_provider_on_an_imported_module() {
        let src = "from opentelemetry import trace\n\
                   from opentelemetry.sdk.trace import TracerProvider\n\
                   trace.set_tracer_provider(TracerProvider())\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass);
    }

    /// Regression: a confirmed false pass. A `#` comment naming the init call
    /// read identically to the call under substring search.
    #[test]
    fn a_comment_mentioning_the_init_call_does_not_count_as_initialized() {
        let src = "# TODO: wire up real tracing.\n\
                   # Something like: TracerProvider() should be created and\n\
                   # set_global_textmap(...) configured.\n\
                   import opentelemetry\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Unknown);
    }

    /// Regression: the second confirmed false pass, and the one that survived
    /// the comment-stripping fix. A triple-quoted docstring describing planned
    /// work is not code; only a parse can tell the difference.
    #[test]
    fn a_docstring_mentioning_the_init_call_does_not_count_as_initialized() {
        let src = "import opentelemetry\n\
                   \n\
                   def setup_telemetry():\n\
                   \x20\x20\x20\x20\"\"\"\n\
                   \x20\x20\x20\x20Planned, not implemented yet:\n\
                   \x20\x20\x20\x20\n\
                   \x20\x20\x20\x20\x20\x20\x20\x20from opentelemetry.sdk.trace import TracerProvider\n\
                   \x20\x20\x20\x20\x20\x20\x20\x20TracerProvider()\n\
                   \x20\x20\x20\x20\"\"\"\n\
                   \x20\x20\x20\x20pass\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Unknown);
    }

    /// A vendored class definition named `TracerProvider` is a definition,
    /// not a call — must not read as initialization.
    #[test]
    fn a_class_definition_named_like_the_init_call_does_not_count() {
        let src = "import opentelemetry\n\
                   class TracerProvider:\n\
                   \x20\x20\x20\x20pass\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Unknown);
    }

    /// An unrelated module whose name merely contains the prefix must not
    /// satisfy the import check — segment-aware matching, not substring.
    #[test]
    fn a_lookalike_module_name_is_not_an_otel_import() {
        let src = "import opentelemetry_shim_helper\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Gap);
    }

    #[test]
    fn unparsed_source_never_reaches_a_confident_pass() {
        let src = "from opentelemetry.sdk.trace import TracerProvider\n\
                   TracerProvider()\n\
                   def broken(:\n";
        assert_eq!(outcome(&check(&sources_from(src))), Outcome::Unknown);
    }
}
