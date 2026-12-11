//! Agent X-ray: static compatibility check of an extracted agent source tree
//! against the platform's rules (`rules::RULES`). Never executes agent code —
//! every check is file presence, a parse, or a manifest read.
//!
//! Code rules read Python, JavaScript, TypeScript, Go and Rust; `languages::reader_for`
//! is a registry, so a new language adds a reader rather than new rules. An
//! agent in any other language still gets the Dockerfile, port and agent card
//! rules, and a `PartlyChecked` verdict that says so.

mod attest;
mod collectors;
pub mod context;
pub mod doctor;
mod facts;
pub mod image;
mod languages;
mod manifest;
pub mod render;
pub mod rules;
pub mod schema;
mod walk;

pub use attest::apply_attestation;
pub use context::AnalysisContext;
pub use walk::Limits;

use std::path::Path;

use rules::RULE_VERSION;
use schema::{Finding, Language, Outcome, XrayReport};

/// Analyzes an already-extracted agent source tree against what the platform
/// will give it (`context`) and returns a full report.
///
/// Callers own extraction and cleanup — this function only reads.
pub fn analyze(dir: &Path, context: &AnalysisContext) -> XrayReport {
    let mut source_not_read = None;
    let (language, findings) = match languages::reader_for(dir) {
        Some(reader) => {
            let code = reader.read(dir);
            source_not_read = code.unread.clone();
            (
                reader.language(),
                collectors::collect_all(dir, &code, context),
            )
        }
        None => {
            let mut findings =
                collectors::collect_without_code(dir, &facts::CodeFacts::default(), context);
            findings.push(Finding::in_source(
                rules::id::UNSUPPORTED_LANGUAGE,
                Outcome::Gap,
                "No Python, JavaScript, TypeScript, Go or Rust entry point or project file was found.",
            ));
            (Language::Unknown, findings)
        }
    };
    XrayReport {
        language,
        verdict: schema::static_verdict(&findings),
        findings,
        facts: schema::AgentFacts {
            source_not_read,
            ..manifest::collect_facts(dir)
        },
        rule_version: RULE_VERSION.to_string(),
        attestation: None,
        static_verdict: None,
    }
}

/// An agent that arrives as an image: its config blob, its layers in order
/// (base first), and the platforms its index lists (empty for a single-platform
/// image, whose config names its own).
pub struct ImageInput {
    pub config: Vec<u8>,
    pub layers: Vec<Vec<u8>>,
    pub platforms: Vec<image::Platform>,
}

/// Checks an image: writes the agent's own folder into `dest` (an empty folder
/// the caller owns and removes), runs every rule on it as on an upload, and
/// adds the platform rule. An image whose folder holds no code X-ray reads (a
/// compiled binary) is partly checked: its code rules are skipped, not passed.
pub fn analyze_image(
    input: &ImageInput,
    dest: &Path,
    context: &AnalysisContext,
) -> Result<XrayReport, String> {
    let config = image::ImageConfig::parse(&input.config)?;
    let unpacked = image::unpack_app(&config, &input.layers, dest, Limits::DEFAULT)?;
    let mut report = analyze(dest, context);

    let platforms = if input.platforms.is_empty() {
        config.platform.iter().cloned().collect()
    } else {
        input.platforms.clone()
    };
    let platform = image::platform_finding(&platforms);
    if platform.outcome != Outcome::Pass {
        report.findings.insert(0, platform);
    }
    for finding in &mut report.findings {
        if finding.rule_id == rules::id::UNSUPPORTED_LANGUAGE {
            finding.detail = "The image holds no source code X-ray reads (a compiled binary, \
                              or no folder of its own), so its code was not checked."
                .to_string();
        }
    }
    if unpacked.stopped.is_some() && report.facts.source_not_read.is_none() {
        report.facts.source_not_read = unpacked.stopped;
    }
    report.verdict = schema::static_verdict(&report.findings);
    Ok(report)
}

/// The report of an agent that runs elsewhere (an external agent): no files to
/// read, only what the platform saw when it reached the agent's address. It
/// carries no `static_verdict`, because no file was read to predict one, so it
/// never counts toward X-ray's own accuracy.
pub fn check_external(attestation: schema::Attestation) -> XrayReport {
    let mut report = XrayReport {
        language: Language::Unknown,
        verdict: schema::Verdict::CanRunUnconfirmed,
        findings: Vec::new(),
        facts: schema::AgentFacts::default(),
        rule_version: RULE_VERSION.to_string(),
        attestation: None,
        static_verdict: None,
    };
    apply_attestation(&mut report, attestation);
    report.static_verdict = None;
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use schema::Verdict;
    use std::fs;
    use tempfile::tempdir;

    const GOOD_DOCKERFILE: &str =
        "FROM python:3.12-slim\nENV PORT=8000\nEXPOSE 8000\nCMD [\"python\", \"main.py\"]\n";
    const GOOD_CARD: &str = r#"{"protocolVersion": "0.2.9", "preferredTransport": "JSONRPC", "skills": [{"id": "echo", "description": "Echoes the message"}]}"#;

    /// An agent in a language X-ray cannot read still gets the Dockerfile,
    /// port and card checks, and is told the code checks were skipped.
    #[test]
    fn an_unreadable_language_is_partly_checked() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AgentCard.json"), GOOD_CARD).unwrap();
        fs::write(dir.path().join("Dockerfile"), GOOD_DOCKERFILE).unwrap();
        fs::write(dir.path().join("main.rb"), "puts 1\n").unwrap();

        let report = analyze(dir.path(), &AnalysisContext::local());
        assert_eq!(report.language, Language::Unknown);
        assert_eq!(report.verdict, Verdict::PartlyChecked);
        assert_eq!(
            report
                .findings
                .iter()
                .map(|f| f.rule_id.as_str())
                .collect::<Vec<_>>(),
            [rules::id::UNSUPPORTED_LANGUAGE]
        );
    }

    /// ...and those checks can still find a blocking problem.
    #[test]
    fn an_unreadable_language_without_a_dockerfile_cannot_run() {
        let dir = tempdir().unwrap();
        let report = analyze(dir.path(), &AnalysisContext::local());
        assert_eq!(report.verdict, Verdict::CannotRun);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule_id == rules::id::DOCKERFILE_MISSING)
        );
    }

    /// End-to-end against a source tree shaped like the platform's own
    /// reference agent (`oss/agents/test-agent`): real OTel init, real
    /// AgentCard.json fields, 0.0.0.0 binding, a CMD in the Dockerfile.
    /// More files than are read: the report says so, and a rule that found
    /// no problem in the part read does not pass on the rest.
    #[test]
    fn an_upload_too_large_to_read_whole_says_so() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AgentCard.json"), GOOD_CARD).unwrap();
        fs::write(dir.path().join("Dockerfile"), GOOD_DOCKERFILE).unwrap();
        fs::write(
            dir.path().join("main.py"),
            "from opentelemetry.sdk.trace import TracerProvider\n\
             tracer_provider = TracerProvider()\n",
        )
        .unwrap();
        let many = dir.path().join("pkg");
        fs::create_dir(&many).unwrap();
        for n in 0..walk::Limits::DEFAULT.files {
            fs::write(many.join(format!("m{n}.py")), "x = 1\n").unwrap();
        }

        let report = analyze(dir.path(), &AnalysisContext::local());

        let reason = report.facts.source_not_read.as_deref().expect("a stop");
        assert!(reason.contains("5000 files"), "{reason}");
        assert!(
            render::render_report(&report).contains("Only part of the source was read"),
            "{}",
            render::render_report(&report)
        );
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule_id == rules::id::NO_SPAN_EXPORT && f.outcome == Outcome::Unknown),
            "{:?}",
            report.findings
        );
    }

    #[test]
    fn well_formed_python_agent_can_run_pending_the_live_check() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AgentCard.json"), GOOD_CARD).unwrap();
        fs::write(dir.path().join("Dockerfile"), GOOD_DOCKERFILE).unwrap();
        fs::write(
            dir.path().join("main.py"),
            "from opentelemetry.sdk.trace import TracerProvider\n\
             import logging\n\
             logger = logging.getLogger(__name__)\n\
             tracer_provider = TracerProvider()\n\
             host = \"0.0.0.0\"\n",
        )
        .unwrap();

        let report = analyze(dir.path(), &AnalysisContext::local());
        assert_eq!(report.language, Language::Python);
        assert!(report.findings.is_empty(), "{:?}", report.findings);
        assert_eq!(report.verdict, Verdict::CanRunUnconfirmed);
        assert_eq!(
            render::render_report(&report),
            "No blocking problems found. We'll confirm once it is deployed."
        );
        assert_eq!(report.facts.entry_point.as_deref(), Some("main.py"));
        assert_eq!(report.rule_version, RULE_VERSION);
    }

    fn seen(reachable: bool, card_skills: Option<usize>) -> schema::Attestation {
        schema::Attestation {
            reachable,
            card_served: card_skills.is_some(),
            endpoint: "https://agent.example.com/a2a".into(),
            card_skills,
            startup: None,
        }
    }

    /// An external agent that answers with a card listing skills runs; one
    /// that does not answer cannot. Neither is a prediction X-ray made.
    #[test]
    fn an_external_agent_is_judged_by_what_the_platform_saw() {
        let answers = check_external(seen(true, Some(2)));
        assert_eq!(answers.verdict, Verdict::CanRunConfirmed);
        assert_eq!(answers.static_verdict, None);
        assert!(answers.attestation.is_some());

        let silent = check_external(seen(false, None));
        assert_eq!(silent.verdict, Verdict::CannotRun);
        assert_eq!(silent.static_verdict, None);
    }

    /// A card with no skills is a warning, not a reason it cannot run.
    #[test]
    fn an_external_agent_without_skills_still_runs() {
        let report = check_external(seen(true, Some(0)));
        assert_eq!(report.verdict, Verdict::CanRunConfirmed);
        assert!(
            report
                .findings
                .iter()
                .any(|f| f.rule_id == rules::id::CARD_WITHOUT_SKILLS && f.outcome == Outcome::Gap)
        );
    }
}
