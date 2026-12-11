//! Unhappy-path probes for the seven code-review fixes.
//!
//! Every case here is a *hostile or malformed* input rather than a realistic
//! agent: the happy paths already have unit coverage, and the review's findings
//! were all about inputs at the edge of what a matcher recognises. Anything
//! that panics, or that reaches a confident answer it hasn't earned, fails.

use std::fs;
use std::path::Path;

use nasiko_xray::AnalysisContext;
use nasiko_xray::rules::id;
use nasiko_xray::schema::{Finding, Outcome, Verdict, XrayReport};
use tempfile::{TempDir, tempdir};

/// A minimal tree that is otherwise clean, so each probe isolates one input.
fn tree(files: &[(&str, &[u8])]) -> TempDir {
    let dir = tempdir().unwrap();
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("AgentCard.json"),
        br#"{"protocolVersion": "0.2.9", "preferredTransport": "JSONRPC", "skills": [{"id": "echo", "description": "Echoes"}]}"#,
    )
    .unwrap();
    fs::write(dir.path().join("main.py"), "host = \"0.0.0.0\"\n").unwrap();
    for (name, body) in files {
        let path = dir.path().join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, body).unwrap();
    }
    dir
}

/// A check with no server behind it, as most probes here need.
fn analyze(dir: &Path) -> XrayReport {
    nasiko_xray::analyze(dir, &AnalysisContext::local())
}

/// The first finding for `rule_id`, if the rule fired.
fn finding<'a>(report: &'a XrayReport, rule_id: &str) -> Option<&'a Finding> {
    report.findings.iter().find(|f| f.rule_id == rule_id)
}

fn rule_outcome(report: &XrayReport, rule_id: &str) -> Option<Outcome> {
    finding(report, rule_id).map(|f| f.outcome)
}

/// True when no finding in the rule group (`packaging`, `config_env`, ...) fired.
fn group_is_clean(report: &XrayReport, group: &str) -> bool {
    let prefix = format!("{group}.");
    !report
        .findings
        .iter()
        .any(|f| f.rule_id.starts_with(&prefix))
}

fn analyze_py(src: &str) -> XrayReport {
    let dir = tree(&[("main.py", src.as_bytes())]);
    analyze(dir.path())
}

// ---------------------------------------------------------------- item 2 ----

/// The boundary fix must reject look-alike identifiers and still accept every
/// real spelling. Over-reporting here is `Unknown`, which is safe but wrong;
/// under-reporting a genuine env read is the more expensive error.
#[test]
fn env_read_detection_at_the_boundary() {
    let cases: &[(&str, bool, &str)] = &[
        // (source, should_report_an_env_var, why)
        (
            "def force_getenv(k):\n    return k\nforce_getenv(\"NOPE\")\n",
            false,
            "a user helper merely ending in the marker text",
        ),
        ("mygetenv(\"NOPE\")\n", false, "no dot boundary at all"),
        ("d.get(\"NOPE\")\n", false, "a plain dict get"),
        (
            "my_environ.get(\"NOPE\")\n",
            false,
            "segment-misaligned dotted marker",
        ),
        ("import os\nos.getenv(\"YES\")\n", true, "canonical form"),
        (
            "import os\nos.environ.get(\"YES\")\n",
            true,
            "dotted marker, tail is only `get`",
        ),
        ("getenv(\"YES\")\n", true, "bare call"),
        (
            "import os\nos.environ[\"YES\"]\n",
            true,
            "subscript form, collected by the parser",
        ),
        (
            "a.b.c.getenv(\"YES\")\n",
            true,
            "deeply dotted, still a real tail",
        ),
        ("self.getenv(\"YES\")\n", true, "method call on self"),
    ];

    for (src, should_report, why) in cases {
        let report = analyze_py(src);
        let reported = finding(&report, id::UNKNOWN_ENV_VAR).is_some();
        assert_eq!(reported, *should_report, "{why}\n--- source ---\n{src}");
    }
}

/// Shapes that must not panic and must not invent a variable name.
#[test]
fn malformed_env_reads_never_panic_or_invent_a_name() {
    for src in [
        "import os\nos.getenv()\n",
        "import os\nos.getenv(key)\n",
        "import os\nos.getenv(f\"PREFIX_{x}\")\n",
        "import os\nos.getenv(*args)\n",
        "import os\nos.getenv(**kw)\n",
        "import os\nos.environ.get(1)\n",
        "import os\nos.getenv(\"\")\n",
    ] {
        let report = analyze_py(src);
        // Either a clean pass, or an honest unknown — never a fabricated name.
        for env_read in report
            .findings
            .iter()
            .filter(|f| f.rule_id == id::UNKNOWN_ENV_VAR)
        {
            assert!(
                !env_read.detail.contains("\"\""),
                "reported an empty variable name for: {src}\n{}",
                env_read.detail
            );
        }
    }
}

/// A variable the deploy env sets must never be reported, however it's spelled.
#[test]
fn vars_the_deploy_sets_stay_silent() {
    let context = AnalysisContext::for_deploy(
        ["PORT".to_string(), "OTEL_SERVICE_NAME".to_string()].into(),
        vec![],
    );
    for src in [
        "import os\nos.getenv(\"PORT\")\n",
        "import os\nos.environ.get(\"PORT\")\n",
        "import os\nos.environ[\"OTEL_SERVICE_NAME\"]\n",
    ] {
        let dir = tree(&[("main.py", src.as_bytes())]);
        let report = nasiko_xray::analyze(dir.path(), &context);
        assert!(group_is_clean(&report, "config_env"), "{src}");
    }
}

// ---------------------------------------------------------------- item 3 ----

/// Dockerfiles that are legal but awkward. The two failure modes to avoid are a
/// panic (multi-byte boundaries) and a false *blocking* gap on a valid file.
#[test]
fn awkward_but_legal_dockerfiles_are_read_correctly() {
    let cases: &[(&str, &str)] = &[
        ("FROM p\r\nEXPOSE 8000\r\nCMD [\"python\"]\r\n", "CRLF"),
        (
            "FROM p\nEXPOSE 8000\nCMD [\"python\"]",
            "no trailing newline",
        ),
        (
            "FROM p\n\tCMD [\"python\"]\nEXPOSE 8000\n",
            "tab-indented CMD",
        ),
        (
            "FROM p\nexpose 8000\ncmd [\"python\"]\n",
            "lowercase keywords",
        ),
        (
            "FROM p\nCMD [\"python\"]\nEXPOSE 8000\n",
            "EXPOSE after CMD",
        ),
        (
            "FROM p\n# ünïcödé comment 8000\nEXPOSE 8000\nCMD [\"python\"]\n",
            "multi-byte characters in a comment",
        ),
        (
            "FROM p\nENVOY=1\nEXPOSE 8000\nCMD [\"python\"]\n",
            "a name that starts with ENV",
        ),
    ];

    for (dockerfile, why) in cases {
        let dir = tree(&[]);
        fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
        let report = analyze(dir.path());
        assert!(
            group_is_clean(&report, "packaging"),
            "{why}: {:?}\n{dockerfile}",
            report.findings
        );
    }
}

/// A genuinely missing CMD must still be caught — the case-insensitivity fix
/// must not have turned the check into something that always passes.
#[test]
fn a_dockerfile_with_no_cmd_is_still_a_blocking_gap() {
    for dockerfile in [
        "FROM p\nEXPOSE 8000\n",
        "FROM p\nRUN CMDLINE --entrypointish\n",
        "FROM p\n# CMD [\"python\"]\n",
        "",
    ] {
        let dir = tree(&[]);
        fs::write(dir.path().join("Dockerfile"), dockerfile).unwrap();
        assert_eq!(
            rule_outcome(&analyze(dir.path()), id::NO_START_COMMAND),
            Some(Outcome::Gap),
            "{dockerfile:?}"
        );
    }
}

/// A look-alike exposed port leaves the port unconfirmed, and a real hardcoded
/// mismatch is a definite gap instead.
#[test]
fn port_declaration_and_hardcoding_interact_correctly() {
    let dir = tree(&[(
        "main.py",
        b"import os\nuvicorn.run(app, host=\"0.0.0.0\", port=int(os.getenv(\"PORT\", \"8000\")))\n",
    )]);
    fs::write(
        dir.path().join("Dockerfile"),
        "FROM p\nEXPOSE 18000\nCMD [\"python\", \"main.py\"]\n",
    )
    .unwrap();
    let report = analyze(dir.path());
    assert_eq!(
        rule_outcome(&report, id::PORT_MISMATCH),
        Some(Outcome::Unknown),
        "a look-alike port must leave the port unconfirmed"
    );

    // A real mismatch is blocking, and must be reported instead of the warning.
    fs::write(
        dir.path().join("main.py"),
        b"uvicorn.run(app, host=\"0.0.0.0\", port=5000)\n",
    )
    .unwrap();
    assert_eq!(
        rule_outcome(&analyze(dir.path()), id::PORT_MISMATCH),
        Some(Outcome::Gap),
        "a hardcoded mismatch is a definite gap"
    );
}

// ---------------------------------------------------------------- item 4 ----

/// Every way an AgentCard can be unusable, and the facts flag must be set for
/// all of them so an empty facts block is never ambiguous.
///
/// The outcome deliberately splits by cause: bytes we could read but not parse
/// are a definite defect (a blocking `Gap` — the file is wrong), while bytes
/// we could not read at all leave us unable to judge (`Unknown`, which the
/// live check settles).
#[test]
fn unusable_agent_cards_are_flagged_in_facts_and_verdict() {
    // Readable bytes, invalid JSON → the card is definitively broken.
    let unparseable: &[(&[u8], &str)] = &[
        (b"{\"skills\": [ oops", "truncated JSON"),
        (b"", "empty file"),
        (b"   \n\t ", "whitespace only"),
        (b"not json at all", "plain text"),
        (b"\xef\xbb\xbf{\"protocolVersion\":\"1\"}", "UTF-8 BOM"),
        (b"{\"a\": 1,}", "trailing comma"),
        (b"{'single': 'quotes'}", "Python-style quotes"),
    ];
    for (body, why) in unparseable {
        let dir = tree(&[]);
        fs::write(dir.path().join("AgentCard.json"), body).unwrap();
        let report = analyze(dir.path());
        assert!(
            report.facts.card_unreadable,
            "{why}: facts must say the card was unusable"
        );
        assert_eq!(
            rule_outcome(&report, id::NO_AGENT_CARD),
            Some(Outcome::Gap),
            "{why}: invalid JSON is a definite defect"
        );
        assert_eq!(report.verdict, Verdict::CannotRun, "{why}");
    }

    // Bytes we cannot even decode → we don't know, and must say so.
    let undecodable: &[(&[u8], &str)] = &[
        (b"\xff\xfe\x00invalid", "invalid UTF-8 bytes"),
        (b"\x80\x81\x82", "lone continuation bytes"),
    ];
    for (body, why) in undecodable {
        let dir = tree(&[]);
        fs::write(dir.path().join("AgentCard.json"), body).unwrap();
        let report = analyze(dir.path());
        assert!(
            report.facts.card_unreadable,
            "{why}: facts must say the card was unusable"
        );
        assert_eq!(
            rule_outcome(&report, id::NO_AGENT_CARD),
            Some(Outcome::Unknown),
            "{why}: unreadable is not the same claim as malformed"
        );
        assert_eq!(
            report.verdict,
            Verdict::CanRunUnconfirmed,
            "{why}: an unread file must never produce a confident verdict"
        );
    }
}

/// Cards that *parse* but declare nothing must not be marked unreadable — that
/// is the ambiguity the flag exists to remove, and setting it here would just
/// invert the bug.
#[test]
fn parseable_but_empty_cards_are_not_marked_unreadable() {
    let cases: &[(&[u8], &str)] = &[
        (
            br#"{"protocolVersion":"1","preferredTransport":"J"}"#,
            "no skills key",
        ),
        (
            br#"{"protocolVersion":"1","preferredTransport":"J","skills":[]}"#,
            "empty skills array",
        ),
        (
            br#"{"protocolVersion":"1","preferredTransport":"J","capabilities":{}}"#,
            "empty capabilities object",
        ),
        (
            br#"{"protocolVersion":"1","preferredTransport":"J","skills":"not-an-array"}"#,
            "wrong type for skills",
        ),
    ];

    for (body, why) in cases {
        let dir = tree(&[]);
        fs::write(dir.path().join("AgentCard.json"), body).unwrap();
        let report = analyze(dir.path());
        assert!(
            !report.facts.card_unreadable,
            "{why}: a parseable card must not be reported as unreadable"
        );
    }
}

/// A JSON array parses, so it isn't unreadable — but it has no fields, and
/// reading fields off it must not panic.
#[test]
fn a_json_array_card_parses_without_panicking() {
    let dir = tree(&[]);
    fs::write(dir.path().join("AgentCard.json"), b"[1,2,3]").unwrap();
    let report = analyze(dir.path());
    assert!(!report.facts.card_unreadable);
    assert!(report.facts.skills.is_empty());
    // No protocolVersion/preferredTransport on an array → incomplete card.
    let card = finding(&report, id::NO_AGENT_CARD).expect("card finding");
    assert_eq!(card.outcome, Outcome::Gap);
    assert!(card.detail.contains("missing"), "{}", card.detail);
}

/// `AgentCard.json` as a *directory* — `exists()` is true but the read fails.
#[test]
fn an_agent_card_directory_is_unreadable_not_missing() {
    let dir = tree(&[]);
    let card = dir.path().join("AgentCard.json");
    fs::remove_file(&card).unwrap();
    fs::create_dir(&card).unwrap();
    let report = analyze(dir.path());
    assert!(
        report.facts.card_unreadable,
        "a directory is not a usable card"
    );
    assert_eq!(
        rule_outcome(&report, id::NO_AGENT_CARD),
        Some(Outcome::Unknown)
    );
}

/// No card at all is a normal shape (agents build one in code) and must *not*
/// be conflated with a broken one.
#[test]
fn a_missing_card_is_not_marked_unreadable() {
    let dir = tree(&[]);
    fs::remove_file(dir.path().join("AgentCard.json")).unwrap();
    let report = analyze(dir.path());
    assert!(!report.facts.card_unreadable);
}

// ---------------------------------------------------------------- item 7 ----

/// The server reads a stored report back to apply the live check, so a report
/// stored without the optional fields (no attestation yet, no location on a
/// finding, no `card_unreadable`) must still load and take the live check.
#[test]
fn a_stored_report_without_optional_fields_loads_and_takes_the_live_check() {
    let stored = serde_json::json!({
        "language": "python",
        "verdict": "cannot_run",
        "findings": [{
            "rule_id": "packaging.binds_localhost_only",
            "outcome": "gap",
            "stage": "source",
            "detail": "The code binds to 127.0.0.1 and never to 0.0.0.0."
        }],
        "facts": {
            "entry_point": "main.py",
            "skills": ["Answer"],
            "capabilities": ["streaming"]
        },
        "rule_version": "2026.08.7"
    });

    let mut report: XrayReport = serde_json::from_value(stored).expect("a stored report must load");
    assert!(report.findings[0].location.is_none());
    assert!(
        !report.facts.card_unreadable,
        "absent flag defaults to false"
    );
    assert!(report.attestation.is_none());

    nasiko_xray::apply_attestation(
        &mut report,
        nasiko_xray::schema::Attestation {
            reachable: true,
            card_served: true,
            endpoint: "localhost:9001".into(),
            ..Default::default()
        },
    );
    assert_eq!(report.verdict, Verdict::CanRunConfirmed);
    assert_eq!(report.static_verdict, Some(Verdict::CannotRun));
    let reserialized = serde_json::to_value(&report).unwrap();
    assert!(
        reserialized["findings"][0].get("location").is_none(),
        "an absent location is not written as null"
    );
}

// ------------------------------------------------------- general robustness --

/// A named probe: what it's called, and how it corrupts the tree.
type Probe = (&'static str, Box<dyn Fn(&Path)>);

/// Nothing in the analyzer may panic on a hostile tree, because it runs in a
/// detached task on the control plane.
#[test]
fn hostile_trees_do_not_panic() {
    let probes: Vec<Probe> = vec![
        (
            "python file that is invalid UTF-8",
            Box::new(|d: &Path| fs::write(d.join("main.py"), b"\xff\xfe\x00\x01").unwrap()),
        ),
        (
            "python file with a null byte",
            Box::new(|d: &Path| fs::write(d.join("main.py"), b"x = \"a\0b\"\n").unwrap()),
        ),
        (
            "unterminated string literal",
            Box::new(|d: &Path| fs::write(d.join("main.py"), b"x = \"unterminated\n").unwrap()),
        ),
        (
            "empty Dockerfile and empty py",
            Box::new(|d: &Path| {
                fs::write(d.join("Dockerfile"), b"").unwrap();
                fs::write(d.join("main.py"), b"").unwrap();
            }),
        ),
        (
            "a .py that is actually a directory",
            Box::new(|d: &Path| {
                fs::remove_file(d.join("main.py")).unwrap();
                fs::create_dir(d.join("main.py")).unwrap();
            }),
        ),
        (
            "very long single line",
            Box::new(|d: &Path| {
                let line = format!("x = \"{}\"\n", "a".repeat(2_000_000));
                fs::write(d.join("main.py"), line).unwrap();
            }),
        ),
    ];

    for (why, setup) in probes {
        let dir = tree(&[]);
        setup(dir.path());
        // The assertion is simply that this returns.
        let report = analyze(dir.path());
        assert!(
            !report.rule_version.is_empty(),
            "{why}: report must still be well-formed"
        );
    }
}
