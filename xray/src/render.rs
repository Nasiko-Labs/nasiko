//! Renders an `XrayReport` as a checklist under a verdict headline. The
//! headlines are the PRD's; each line's advice is its rule's message from
//! `rules::RULES`, so wording is defined once.

use crate::rules::{self, Effect};
use crate::schema::{Finding, Outcome, Verdict, XrayReport};

/// The languages whose code X-ray reads. Update alongside
/// `languages::READERS` as readers are added.
const SUPPORTED_LANGUAGES: &[&str] = &["Python", "JavaScript", "TypeScript", "Go", "Rust"];

const TO_FIX_HEADER: &str = "To fix:";
const NOT_CONFIRMED_HEADER: &str = "Could not confirm:";
const WARNINGS_HEADER: &str = "Runs, but with a cost:";
const REFUTED_HEADER: &str = "Flagged in the files, but the live check passed:";

pub fn render_report(report: &XrayReport) -> String {
    let mut sections = vec![headline(report)];
    if let Some(reason) = &report.facts.source_not_read {
        sections.push(format!(
            "Only part of the source was read ({reason}), so some code checks are not sure."
        ));
    }
    let effective: Vec<&Finding> = report.effective_findings().collect();

    sections.extend(section(
        TO_FIX_HEADER,
        effective.iter().copied().filter(|f| f.blocks_running()),
    ));
    sections.extend(section(
        NOT_CONFIRMED_HEADER,
        effective
            .iter()
            .copied()
            .filter(|f| f.outcome == Outcome::Unknown),
    ));
    sections.extend(section(
        WARNINGS_HEADER,
        effective
            .iter()
            .copied()
            .filter(|f| f.outcome == Outcome::Gap && f.effect() == Effect::Warns),
    ));
    sections.extend(section(REFUTED_HEADER, report.refuted_findings()));
    sections.join("\n\n")
}

/// The PRD's headline for each verdict. A can-run headline never says
/// "ready": readiness implies behaviour, which X-ray never assesses.
fn headline(report: &XrayReport) -> String {
    match report.verdict {
        Verdict::CanRunConfirmed => "This agent runs on Nasiko.".to_string(),
        Verdict::CanRunUnconfirmed => {
            "No blocking problems found. We'll confirm once it is deployed.".to_string()
        }
        Verdict::CannotRun => {
            let problems = report
                .effective_findings()
                .filter(|f| f.blocks_running())
                .count();
            let plural = if problems == 1 { "" } else { "s" };
            format!("This agent will not work on Nasiko yet: {problems} problem{plural} to fix.")
        }
        Verdict::PartlyChecked => format!(
            "We checked the Dockerfile, port and agent card. Code checks cover {}.",
            SUPPORTED_LANGUAGES.join(", ")
        ),
    }
}

/// A header and one line per finding, or nothing when there are none.
fn section<'a>(header: &str, findings: impl Iterator<Item = &'a Finding>) -> Option<String> {
    let lines: Vec<String> = findings.map(finding_line).collect();
    (!lines.is_empty()).then(|| format!("{header}\n{}", lines.join("\n")))
}

/// The rule's advice, then what was seen and where. A rule no longer in the
/// registry is named by its id, so an old report still renders.
fn finding_line(finding: &Finding) -> String {
    let advice = rules::rule(&finding.rule_id).map_or(finding.rule_id.as_str(), |r| r.message);
    let place = finding
        .location
        .as_ref()
        .map(|at| format!(" ({}:{})", at.file, at.line))
        .unwrap_or_default();
    format!("– {advice}\n  Found: {}{place}", finding.detail)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::id;
    use crate::schema::{AgentFacts, Language, Location, static_verdict};

    fn report(findings: Vec<Finding>) -> XrayReport {
        XrayReport {
            language: Language::Python,
            verdict: static_verdict(&findings),
            findings,
            facts: AgentFacts::default(),
            rule_version: "test".into(),
            attestation: None,
            static_verdict: None,
        }
    }

    fn gap(rule_id: &str, detail: &str) -> Finding {
        Finding::in_source(rule_id, Outcome::Gap, detail)
    }

    #[test]
    fn can_run_never_says_ready() {
        let rendered = render_report(&report(vec![]));
        assert_eq!(
            rendered,
            "No blocking problems found. We'll confirm once it is deployed."
        );
        assert!(!rendered.to_lowercase().contains("ready"));
    }

    /// The PRD's example agent: a loopback bind and an in-memory dict. The
    /// headline counts only the blocking problem; the warning is listed under it.
    #[test]
    fn cannot_run_lists_blocking_problems_then_warnings() {
        let rendered = render_report(&report(vec![
            gap(id::BINDS_LOCALHOST_ONLY, "binds 127.0.0.1"),
            gap(id::STATE_MEMORY_ONLY, "keeps conversations in a dict"),
        ]));
        assert_eq!(
            rendered,
            "This agent will not work on Nasiko yet: 1 problem to fix.\n\n\
             To fix:\n\
             – Your agent listens on 127.0.0.1. Listen on 0.0.0.0.\n  \
             Found: binds 127.0.0.1\n\n\
             Runs, but with a cost:\n\
             – Your agent keeps state in memory, lost when it is parked. \
             Use the agent state API or set parking to resident.\n  \
             Found: keeps conversations in a dict"
        );
    }

    #[test]
    fn a_location_is_shown_beside_what_was_found() {
        let mut finding = gap(id::PORT_MISMATCH, "port 5000");
        finding.location = Some(Location {
            file: "main.py".into(),
            line: 12,
            start_byte: 100,
            end_byte: 130,
            snippet: "app.run(port=5000)".into(),
        });
        assert!(render_report(&report(vec![finding])).contains("Found: port 5000 (main.py:12)"));
    }

    #[test]
    fn unknowns_are_listed_as_not_confirmed() {
        let rendered = render_report(&report(vec![Finding::in_source(
            id::UNKNOWN_ENV_VAR,
            Outcome::Unknown,
            "Reads environment variable \"MY_TOKEN\".",
        )]));
        assert!(rendered.contains("Could not confirm:\n– Your agent reads an environment"));
        assert!(rendered.contains("MY_TOKEN"));
    }

    #[test]
    fn partly_checked_names_the_languages_code_checks_cover() {
        let rendered = render_report(&report(vec![gap(id::UNSUPPORTED_LANGUAGE, "Ruby")]));
        assert_eq!(
            rendered,
            "We checked the Dockerfile, port and agent card. Code checks cover Python, JavaScript, TypeScript, Go, Rust."
        );
    }

    #[test]
    fn a_retired_rule_still_renders_by_its_id() {
        let rendered = render_report(&report(vec![gap("packaging.retired_rule", "seen")]));
        assert!(rendered.contains("– packaging.retired_rule\n  Found: seen"));
    }

    #[test]
    fn a_refuted_file_finding_is_shown_after_the_live_check() {
        let mut r = report(vec![gap(id::BINDS_LOCALHOST_ONLY, "a CORS entry")]);
        r.findings.push(Finding::after_deploy(
            id::BINDS_LOCALHOST_ONLY,
            Outcome::Pass,
            "listening",
        ));
        r.verdict = Verdict::CanRunConfirmed;
        assert_eq!(
            render_report(&r),
            "This agent runs on Nasiko.\n\n\
             Flagged in the files, but the live check passed:\n\
             – Your agent listens on 127.0.0.1. Listen on 0.0.0.0.\n  \
             Found: a CORS entry"
        );
    }
}
