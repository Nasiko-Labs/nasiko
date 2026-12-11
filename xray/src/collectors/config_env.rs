use std::collections::BTreeMap;

use crate::context::AnalysisContext;
use crate::facts::{CodeFacts, Fact};
use crate::rules::id;
use crate::schema::{Finding, Outcome};

/// Absolute path prefixes outside the platform's writable-volume convention
/// (`/workspace`, or a caller-chosen `writable_path` — but a hardcoded
/// absolute path can't know about that override either way, which is exactly
/// the bug this flags). `/tmp` is excluded — every container has one, so
/// referencing it isn't a platform-specific assumption.
///
/// Matched against *value* strings only (the parser excludes docstrings and
/// bare string statements), so prose describing a path can't trigger a
/// blocking gap.
const SUSPECT_PATH_PREFIXES: &[&str] = &["/data", "/var/", "/home/", "/mnt/"];

/// Both rules here are warnings. A hardcoded path guess must never make an
/// agent `CannotRun`: confirmed live, an agent referencing
/// "/var/log/agent-audit.log" served a valid card while X-ray called it
/// unrunnable, because `/var/log` exists in every Linux image. A path that
/// really does not resolve stops the container serving, which the live check
/// catches as a measured failure.
pub fn collect(code: &CodeFacts, context: &AnalysisContext) -> Vec<Finding> {
    let paths = hardcoded_paths(code).into_iter().map(|path| {
        Finding::in_source(
            id::HARDCODED_FILESYSTEM_PATH,
            Outcome::Gap,
            format!(
                "The code uses the path {}, which may not exist in the container or \
                 survive a restart.",
                path.value
            ),
        )
        .at(path.at.clone())
    });
    // Only concrete env var names readable from source. A dynamically built
    // key (`os.getenv(some_var)`) isn't a literal and is not flagged.
    let env_vars = code.required_env_reads.iter().filter_map(|read| {
        unset_env_var(&read.value, context).map(|finding| finding.at(read.at.clone()))
    });
    paths.chain(env_vars).collect()
}

/// A finding for a read of `name` the deploy env does not cover: a `Gap` when
/// the server says the container will not have it, `Unknown` when the deploy
/// env is not known (a local check).
fn unset_env_var(name: &str, context: &AnalysisContext) -> Option<Finding> {
    match context.sets_env(name) {
        Some(true) => None,
        Some(false) => Some(Finding::in_source(
            id::UNKNOWN_ENV_VAR,
            Outcome::Gap,
            format!(
                "Reads environment variable \"{name}\", which the deployed agent will not have."
            ),
        )),
        None => Some(Finding::in_source(
            id::UNKNOWN_ENV_VAR,
            Outcome::Unknown,
            format!("Reads environment variable \"{name}\"."),
        )),
    }
}

/// Each distinct value string that looks like an absolute path under a
/// prefix the runtime doesn't provide, at its first use, sorted by path so
/// the report is stable.
fn hardcoded_paths(code: &CodeFacts) -> Vec<&Fact<String>> {
    let mut first_use: BTreeMap<&str, &Fact<String>> = BTreeMap::new();
    for string in &code.value_strings {
        if SUSPECT_PATH_PREFIXES
            .iter()
            .any(|prefix| string.value.starts_with(prefix))
        {
            first_use.entry(string.value.as_str()).or_insert(string);
        }
    }
    first_use.into_values().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collectors::{outcome, rule_ids};
    use crate::languages::python::facts_from_files;
    use crate::languages::python::facts_from_source as sources_from;

    /// The names a typical deploy env holds: the OTel, LLM-router, MCP and
    /// port keys the platform adds to every agent. The server supplies the
    /// real set per agent; this fixture stands in for it.
    const DEPLOY_ENV: &[&str] = &[
        "OTEL_EXPORTER_OTLP_ENDPOINT",
        "OTEL_EXPORTER_OTLP_PROTOCOL",
        "OTEL_SERVICE_NAME",
        "OTEL_RESOURCE_ATTRIBUTES",
        "OTEL_TRACES_EXPORTER",
        "OTEL_LOGS_EXPORTER",
        "OTEL_SEMCONV_STABILITY_OPT_IN",
        "OTEL_INSTRUMENTATION_GENAI_CAPTURE_MESSAGE_CONTENT",
        "OPENAI_BASE_URL",
        "OPENAI_API_KEY",
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_API_KEY",
        "GOOGLE_GEMINI_BASE_URL",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "OPENAI_MODEL",
        "PORT",
        "MCP_GATEWAY_URL",
    ];

    fn deploy() -> AnalysisContext {
        AnalysisContext::for_deploy(DEPLOY_ENV.iter().map(|n| n.to_string()).collect(), vec![])
    }

    fn check(py: &CodeFacts) -> Vec<Finding> {
        collect(py, &deploy())
    }

    fn details(findings: &[Finding]) -> String {
        findings
            .iter()
            .map(|f| f.detail.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// One file per source, named `f0.py`, `f1.py`, ...
    fn sources_from_files(srcs: &[&str]) -> CodeFacts {
        let names: Vec<String> = (0..srcs.len()).map(|i| format!("f{i}.py")).collect();
        facts_from_files(names.iter().map(String::as_str).zip(srcs.iter().copied()))
    }

    #[test]
    fn gap_on_hardcoded_data_path() {
        let py = sources_from("open(\"/data/state.json\")\n");
        assert_eq!(outcome(&check(&py)), Outcome::Gap);
    }

    /// Regression for a confirmed live false "cannot run": an agent referencing
    /// `/var/log/...` served HTTP 200 and a valid agent card while X-ray called
    /// it unrunnable. A path this check cannot evaluate must never make an
    /// agent `CannotRun`, so the rule is a warning.
    #[test]
    fn a_hardcoded_path_is_a_warning_not_a_blocking_gap() {
        for src in [
            "open(\"/var/log/agent-audit.log\", \"w\")\n",
            "open(\"/data/state.json\")\n",
            "P = \"/home/agent/cache\"\n",
            "P = \"/mnt/shared/x\"\n",
        ] {
            let findings = check(&sources_from(src));
            assert_eq!(
                rule_ids(&findings),
                [id::HARDCODED_FILESYSTEM_PATH],
                "{src}"
            );
            assert!(
                !findings[0].blocks_running(),
                "a path guess must not decide runnability: {src}"
            );
        }
    }

    /// The finding names the path, and hedges rather than asserting the path
    /// is missing, which this check cannot know.
    #[test]
    fn a_path_finding_names_the_path_and_hedges() {
        let detail = details(&check(&sources_from("open(\"/data/state.json\")\n")));
        assert!(detail.contains("/data/state.json"), "{detail}");
        assert!(detail.contains("may not exist"), "{detail}");
    }

    #[test]
    fn every_distinct_path_is_reported_once() {
        let py =
            sources_from_files(&["A = \"/data/a\"\nB = \"/data/a\"\n", "C = \"/var/lib/c\"\n"]);
        let detail = details(&check(&py));
        assert_eq!(detail.matches("/data/a").count(), 1, "{detail}");
        assert!(detail.contains("/var/lib/c"), "{detail}");
    }

    #[test]
    fn gap_when_a_var_the_deploy_lacks_is_read() {
        let py = sources_from("import os\nos.getenv(\"MY_API_KEY\")\n");
        assert_eq!(outcome(&check(&py)), Outcome::Gap);
    }

    #[test]
    fn pass_when_neither_pattern_present() {
        assert_eq!(
            outcome(&check(&sources_from("print('hello')\n"))),
            Outcome::Pass
        );
    }

    #[test]
    fn pass_when_only_platform_injected_vars_referenced() {
        let py = sources_from("import os\nport = os.getenv(\"PORT\")\n");
        assert_eq!(outcome(&check(&py)), Outcome::Pass);
    }

    /// Regression for the confirmed live inaccuracy: an agent whose only env
    /// reads are the LLM gateway vars is fully provisioned by the platform and
    /// must reach a confident `Pass`, not `Unknown`.
    ///
    /// This is the exact shape of `doc-reader` and 10 other real agents, all of
    /// which were serving HTTP 200 while being reported "could not fully verify".
    #[test]
    fn an_agent_reading_only_gateway_vars_passes() {
        let py = sources_from(
            "import os\n\
             key = os.getenv(\"OPENAI_API_KEY\")\n\
             base = os.getenv(\"OPENAI_BASE_URL\")\n\
             model = os.environ.get(\"OPENAI_MODEL\", \"gpt-4o-mini\")\n\
             gw = os.environ[\"MCP_GATEWAY_URL\"]\n\
             port = int(os.getenv(\"PORT\", \"8000\"))\n",
        );
        assert_eq!(outcome(&check(&py)), Outcome::Pass);
    }

    /// The Anthropic and Gemini dialects must be covered too — which names get
    /// injected depends on `agents.inbound_format`, a database column X-ray
    /// cannot see, so all three dialects have to be treated alike.
    #[test]
    fn the_anthropic_and_gemini_dialects_are_also_platform_provided() {
        for src in [
            "import os\nos.getenv(\"ANTHROPIC_API_KEY\")\nos.getenv(\"ANTHROPIC_BASE_URL\")\n",
            "import os\nos.getenv(\"GEMINI_API_KEY\")\nos.getenv(\"GOOGLE_GEMINI_BASE_URL\")\n",
            "import os\nos.getenv(\"GOOGLE_API_KEY\")\n",
        ] {
            assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass, "{src}");
        }
    }

    /// ...but a genuinely unprovided variable read with *no fallback* is still
    /// reported. Widening the list must not turn the check off. `MODEL` is the
    /// real case: verified absent from a live container while `OPENAI_MODEL`
    /// was present.
    #[test]
    fn a_variable_the_platform_does_not_provide_is_still_reported() {
        let py = sources_from(
            "import os\n\
             os.getenv(\"OPENAI_API_KEY\")\n\
             os.getenv(\"MODEL\")\n\
             os.getenv(\"HOST_OVERRIDE\")\n",
        );
        let result = check(&py);
        assert_eq!(outcome(&result), Outcome::Gap);
        let what = details(&result);
        assert!(what.contains("\"MODEL\""), "{what}");
        assert!(what.contains("\"HOST_OVERRIDE\""), "{what}");
        assert!(
            !what.contains("OPENAI_API_KEY"),
            "a platform-provided var must not be listed: {what}"
        );
    }

    /// A read with a fallback cannot fail on absence, so there is nothing to
    /// report. Confirmed against the platform's own agents: every variable
    /// still being flagged after the injected-list fix had a default, in one of
    /// these four shapes.
    #[test]
    fn an_env_read_with_a_fallback_is_not_reported() {
        for src in [
            // literal default
            "import os\nos.environ.get(\"MODEL\", \"deepseek-v4-flash\")\n",
            // f-string default
            "import os\nos.getenv(\"HOST_OVERRIDE\", f\"http://{host}:{port}/\")\n",
            // nested-call default
            "import os\nos.environ.get(\"MODEL\", os.environ.get(\"OPENAI_MODEL\", \"x\"))\n",
            // keyword default — os.getenv accepts it
            "import os\nos.getenv(\"MODEL\", default=\"x\")\n",
        ] {
            assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass, "{src}");
        }
    }

    /// The two forms that genuinely can fail: no fallback at all, and the
    /// subscript form, which raises `KeyError` when unset.
    #[test]
    fn reads_that_can_actually_fail_are_still_reported() {
        for src in [
            "import os\nos.getenv(\"NEEDED\")\n",
            "import os\nos.environ.get(\"NEEDED\")\n",
            "import os\nos.environ[\"NEEDED\"]\n",
        ] {
            let r = check(&sources_from(src));
            assert_eq!(outcome(&r), Outcome::Gap, "{src}");
            assert!(details(&r).contains("\"NEEDED\""), "{src}");
        }
    }

    /// A splat means arity proves nothing about whether a default was passed,
    /// so the conservative answer is to keep reporting.
    #[test]
    fn a_splatted_env_read_is_still_reported() {
        let py = sources_from("import os\nos.getenv(\"NEEDED\", **opts)\n");
        assert_eq!(outcome(&check(&py)), Outcome::Gap);
    }

    /// `None` sits in the default position but supplies nothing —
    /// `os.getenv("K", None)` is exactly `os.getenv("K")`. Counting arity alone
    /// treated it as a fallback and silently stopped reporting the variable;
    /// this is the hole that check introduced.
    #[test]
    fn an_explicit_none_default_is_not_a_fallback() {
        for src in [
            "import os\nos.getenv(\"NEEDED\", None)\n",
            "import os\nos.environ.get(\"NEEDED\", None)\n",
            "import os\nos.getenv(\"NEEDED\", default=None)\n",
        ] {
            let r = check(&sources_from(src));
            assert_eq!(outcome(&r), Outcome::Gap, "{src}");
            assert!(details(&r).contains("\"NEEDED\""), "{src}");
        }
    }

    /// ...while a falsy-but-real default still counts. Empty string and `0` are
    /// values the code can proceed with; `None` is not.
    #[test]
    fn a_falsy_but_real_default_still_counts_as_a_fallback() {
        for src in [
            "import os\nos.getenv(\"K\", \"\")\n",
            "import os\nos.getenv(\"K\", 0)\n",
            "import os\nos.getenv(\"K\", False)\n",
        ] {
            assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass, "{src}");
        }
    }

    /// The same variable read twice — once safely, once not — must still be
    /// reported. The risky call site is the one that matters.
    #[test]
    fn a_variable_read_both_ways_is_reported() {
        let py = sources_from(
            "import os\n\
             a = os.getenv(\"MODEL\", \"fallback\")\n\
             b = os.getenv(\"MODEL\")\n",
        );
        let r = check(&py);
        assert_eq!(outcome(&r), Outcome::Gap);
        assert!(details(&r).contains("\"MODEL\""));
    }

    /// All three read forms must be recognised, including the subscript one
    /// that isn't a call at all.
    #[test]
    fn recognises_getenv_environ_get_and_subscript_forms() {
        let py = sources_from(
            "import os\n\
             a = os.getenv(\"ALPHA\")\n\
             b = os.environ.get(\"BRAVO\")\n\
             c = os.environ[\"CHARLIE\"]\n",
        );
        let what = details(&check(&py));
        for name in ["ALPHA", "BRAVO", "CHARLIE"] {
            assert!(what.contains(name), "{name} missing from: {what}");
        }
    }

    /// Regression for a confirmed accuracy gap on a real multi-file agent:
    /// first-match-wins surfaced whichever var the OS listed first.
    #[test]
    fn reports_every_distinct_var_across_files_sorted() {
        let py = sources_from_files(&[
            "import os\nos.getenv(\"HOST_OVERRIDE\")\n",
            "import os\nos.environ.get(\"AWS_BEARER_TOKEN_BEDROCK\")\n",
        ]);
        let what = details(&check(&py));
        assert!(what.contains("\"AWS_BEARER_TOKEN_BEDROCK\""), "{what}");
        assert!(what.contains("\"HOST_OVERRIDE\""), "{what}");
        assert!(
            what.find("AWS_BEARER_TOKEN_BEDROCK") < what.find("HOST_OVERRIDE"),
            "must be sorted, not discovery-ordered: {what}"
        );
    }

    #[test]
    fn dedupes_the_same_var_referenced_in_multiple_files() {
        let py =
            sources_from_files(&["os.getenv(\"MY_API_KEY\")\n", "os.getenv(\"MY_API_KEY\")\n"]);
        let what = details(&check(&py));
        assert_eq!(
            what,
            "Reads environment variable \"MY_API_KEY\", which the deployed agent will not have."
        );
    }

    /// Found by an unhappy-path probe: an empty literal is still a literal, so
    /// it was reported as `Reads environment variable ""` and dragged the
    /// dimension to `Unknown` over a call that cannot read anything.
    #[test]
    fn an_empty_env_var_name_is_not_reported() {
        for src in [
            "import os\nos.getenv(\"\")\n",
            "import os\nos.environ.get(\"\")\n",
            "import os\nos.environ[\"\"]\n",
        ] {
            assert_eq!(outcome(&check(&sources_from(src))), Outcome::Pass, "{src}");
        }
    }

    /// A dynamically-built key is not a literal and must not be reported as
    /// a known variable name.
    #[test]
    fn a_dynamic_env_key_is_not_reported() {
        let py = sources_from("import os\nkey = build()\nos.getenv(key)\n");
        assert_eq!(outcome(&check(&py)), Outcome::Pass);
    }

    /// Regression: the marker was matched with a bare `ends_with`, so any
    /// identifier merely *finishing* with the marker text counted. A
    /// user-defined helper is not `os.getenv`, and its argument is not an
    /// environment variable this agent depends on.
    #[test]
    fn a_user_function_ending_in_getenv_is_not_an_env_read() {
        let py = sources_from("def force_getenv(k):\n    pass\nforce_getenv(\"NOT_AN_ENV_VAR\")\n");
        assert_eq!(outcome(&check(&py)), Outcome::Pass);
    }

    /// The dotted marker `environ.get` must still match across segments — it's
    /// the one shape `callee_tail()` alone cannot see (its tail is just `get`),
    /// so the boundary fix has to keep it working rather than trade one error
    /// for another.
    ///
    /// `my_environ.get` is deliberately *not* a match: matching is
    /// segment-aligned, and `my_environ` is a different identifier from
    /// `environ`. That gives up one exotic aliasing shape
    /// (`from os import environ as my_environ`) to close the whole class of
    /// substring collisions — the same trade the other collectors already make.
    #[test]
    fn the_dotted_environ_get_marker_matches_on_segment_boundaries() {
        for (src, expected) in [
            ("os.environ.get(\"ALPHA\")\n", Outcome::Gap),
            ("cfg.environ.get(\"BRAVO\")\n", Outcome::Gap),
            ("getenv(\"DELTA\")\n", Outcome::Gap),
            ("my_environ.get(\"ECHO\")\n", Outcome::Pass),
            ("d.get(\"FOXTROT\")\n", Outcome::Pass),
        ] {
            assert_eq!(outcome(&check(&sources_from(src))), expected, "{src}");
        }
    }

    /// A docstring naming a path must not raise a blocking gap — this was
    /// live false-positive surface before the parser excluded docstrings.
    #[test]
    fn a_docstring_naming_a_path_is_not_a_hardcoded_path() {
        let py = sources_from(
            "def load():\n\
             \x20\x20\x20\x20\"\"\"Historically this read /data/state.json; now it uses the API.\"\"\"\n\
             \x20\x20\x20\x20pass\n",
        );
        assert_eq!(outcome(&check(&py)), Outcome::Pass);
    }

    /// With no server behind the check, nothing is known about the deploy env:
    /// every read is reported as unconfirmed, platform names included, rather
    /// than guessed from a list that goes stale.
    #[test]
    fn a_local_check_leaves_every_env_read_unconfirmed() {
        let py = sources_from("import os\nos.getenv(\"PORT\")\nos.getenv(\"MY_TOKEN\")\n");
        let findings = collect(&py, &AnalysisContext::local());
        assert_eq!(findings.len(), 2);
        assert!(findings.iter().all(|f| f.outcome == Outcome::Unknown));
    }

    /// A secret the developer added is in the deploy env, so reading it is fine.
    #[test]
    fn a_var_the_deploy_sets_is_not_reported() {
        let names = ["MY_TOKEN".to_string()].into_iter().collect();
        let context = AnalysisContext::for_deploy(names, vec![]);
        let py = sources_from("import os\nos.environ[\"MY_TOKEN\"]\n");
        assert!(collect(&py, &context).is_empty());
    }
}
