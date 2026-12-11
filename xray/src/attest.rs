//! Folds a live probe of the deployed container into a report that was, until
//! that moment, entirely prediction.
//!
//! Two probes settle five rules directly: *is it listening where the
//! platform calls it* (`packaging.port_mismatch`,
//! `packaging.binds_localhost_only`), *did it start in time*
//! (`packaging.slow_startup`), and *does it serve an agent card that lists
//! skills* (`invocation.no_agent_card`, `invocation.card_without_skills`).
//! For those rules the live finding replaces what the files showed, in both
//! directions:
//!
//! - Files that looked fine but a container that does not answer becomes
//!   `CannotRun`. This catches the port and bind spellings source analysis
//!   cannot enumerate: a `--port` in a Dockerfile `CMD`, a bare `app.run()`
//!   whose real address appears nowhere in the source.
//! - A file finding the probe refutes stops counting, and stays in the report
//!   as a false alarm. Confirmed against a real agent: a CORS allowlist entry
//!   `http://127.0.0.1:3000` read as a loopback bind while the agent served
//!   traffic.
//!
//! Every other rule is left as the files showed it. A connection says nothing
//! about traces, log handlers or paths.

use crate::rules::{Stage, id};
use crate::schema::{
    Attestation, Finding, Outcome, StartupTime, Verdict, XrayReport, static_verdict,
};

/// The rules a successful connection proves hold.
const LISTENING_RULES: &[&str] = &[id::PORT_MISMATCH, id::BINDS_LOCALHOST_ONLY];

/// Records the live check's findings and re-rolls the verdict.
///
/// Idempotent: earlier live findings are replaced, not added to, and
/// `static_verdict` is captured only on the first application, so a re-probe
/// cannot overwrite the prediction being measured.
pub fn apply_attestation(report: &mut XrayReport, attestation: Attestation) {
    if report.static_verdict.is_none() {
        report.static_verdict = Some(report.verdict);
    }
    report.findings.retain(|f| f.stage != Stage::AfterDeploy);

    let live = live_findings(report, &attestation);
    report.findings.extend(live);
    report.attestation = Some(attestation);
    report.verdict = verdict_after_live_check(report);
}

fn live_findings(report: &XrayReport, attestation: &Attestation) -> Vec<Finding> {
    let mut findings = Vec::new();
    if attestation.reachable {
        findings.extend(LISTENING_RULES.iter().map(|rule_id| {
            Finding::after_deploy(
                rule_id,
                Outcome::Pass,
                format!(
                    "The deployed agent accepted a connection at {}.",
                    attestation.endpoint
                ),
            )
        }));
        findings.extend(attestation.startup.map(startup_finding));
    } else {
        findings.push(not_listening(report, &attestation.endpoint));
    }

    if attestation.card_served {
        findings.push(Finding::after_deploy(
            id::NO_AGENT_CARD,
            Outcome::Pass,
            "The deployed agent served a valid agent card.",
        ));
        findings.extend(attestation.card_skills.map(skills_finding));
    } else if attestation.reachable {
        // Listening but not answering as an A2A agent: a different fix from
        // "nothing is listening", and one no file check can see.
        findings.push(Finding::after_deploy(
            id::NO_AGENT_CARD,
            Outcome::Gap,
            "The deployed agent is listening but served no valid agent card.",
        ));
    }
    // When nothing is listening, the failed card fetch proves nothing more:
    // the listening finding already carries the failure, and a second
    // blocking finding for one cause would report it twice.
    findings
}

/// An agent slower to start than the platform waits is refused on every wake
/// from parking, and on Kubernetes its pod is restarted before it answers.
fn startup_finding(startup: StartupTime) -> Finding {
    let StartupTime {
        took_secs,
        budget_secs,
    } = startup;
    if startup.too_slow() {
        Finding::after_deploy(
            id::SLOW_STARTUP,
            Outcome::Gap,
            format!(
                "The deployed agent first answered {took_secs} seconds after its deploy; \
                 the platform waits {budget_secs} seconds for an agent to start."
            ),
        )
    } else {
        Finding::after_deploy(
            id::SLOW_STARTUP,
            Outcome::Pass,
            format!("The deployed agent answered {took_secs} seconds after its deploy."),
        )
    }
}

fn skills_finding(skills: usize) -> Finding {
    if skills == 0 {
        Finding::after_deploy(
            id::CARD_WITHOUT_SKILLS,
            Outcome::Gap,
            "The deployed agent's card lists no skills.",
        )
    } else {
        Finding::after_deploy(
            id::CARD_WITHOUT_SKILLS,
            Outcome::Pass,
            format!("The deployed agent's card lists {skills} skills."),
        )
    }
}

/// Nothing answered. A connection failure is either a wrong port or a
/// loopback bind; when the files already pointed at one, that is the rule the
/// developer must fix, so the live finding confirms it and quotes the cause.
fn not_listening(report: &XrayReport, endpoint: &str) -> Finding {
    let suspected = LISTENING_RULES.iter().rev().find_map(|rule_id| {
        report
            .findings
            .iter()
            .find(|f| f.rule_id == *rule_id && f.outcome != Outcome::Pass)
    });
    let (rule_id, cause) = match suspected {
        Some(finding) => (
            finding.rule_id.as_str(),
            format!(" The files showed: {}", finding.detail),
        ),
        None => (id::PORT_MISMATCH, String::new()),
    };
    Finding::after_deploy(
        rule_id,
        Outcome::Gap,
        format!("The deployed agent accepted no connection at {endpoint}.{cause}"),
    )
}

/// The live check can only confirm a verdict the files allow: a blocking
/// problem in any rule it does not cover still stops the agent, and code rules
/// skipped for an unreadable language stay unchecked.
fn verdict_after_live_check(report: &XrayReport) -> Verdict {
    match static_verdict(report.effective_findings()) {
        Verdict::CanRunUnconfirmed if live_check_passed(report) => Verdict::CanRunConfirmed,
        verdict => verdict,
    }
}

fn live_check_passed(report: &XrayReport) -> bool {
    report
        .attestation
        .as_ref()
        .is_some_and(|a| a.reachable && a.card_served)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rules::RULE_VERSION;
    use crate::schema::{AgentFacts, Language};

    fn attestation(reachable: bool, card_served: bool) -> Attestation {
        Attestation {
            reachable,
            card_served,
            endpoint: "localhost:65167".into(),
            ..Default::default()
        }
    }

    fn timed(took_secs: u64, card_skills: usize) -> Attestation {
        Attestation {
            startup: Some(StartupTime {
                took_secs,
                budget_secs: 120,
            }),
            card_skills: Some(card_skills),
            ..attestation(true, true)
        }
    }

    fn report(language: Language, findings: Vec<Finding>) -> XrayReport {
        XrayReport {
            language,
            verdict: static_verdict(&findings),
            findings,
            facts: AgentFacts::default(),
            rule_version: RULE_VERSION.to_string(),
            attestation: None,
            static_verdict: None,
        }
    }

    fn python(findings: Vec<Finding>) -> XrayReport {
        report(Language::Python, findings)
    }

    fn gap(rule_id: &str, detail: &str) -> Finding {
        Finding::in_source(rule_id, Outcome::Gap, detail)
    }

    fn live(report: &XrayReport, rule_id: &str) -> Option<Outcome> {
        report
            .findings
            .iter()
            .find(|f| f.stage == Stage::AfterDeploy && f.rule_id == rule_id)
            .map(|f| f.outcome)
    }

    #[test]
    fn a_passing_live_check_confirms_can_run() {
        let mut r = python(vec![]);
        assert_eq!(r.verdict, Verdict::CanRunUnconfirmed);

        apply_attestation(&mut r, attestation(true, true));

        assert_eq!(r.verdict, Verdict::CanRunConfirmed);
        assert_eq!(r.static_verdict, Some(Verdict::CanRunUnconfirmed));
        assert_eq!(live(&r, id::PORT_MISMATCH), Some(Outcome::Pass));
        assert_eq!(live(&r, id::NO_AGENT_CARD), Some(Outcome::Pass));
    }

    /// The case the whole mechanism exists for: clean files, dead container.
    /// It is counted as a false pass through `static_verdict`.
    #[test]
    fn an_unreachable_container_overrides_clean_files() {
        let mut r = python(vec![]);

        apply_attestation(&mut r, attestation(false, false));

        assert_eq!(r.verdict, Verdict::CannotRun);
        assert_eq!(live(&r, id::PORT_MISMATCH), Some(Outcome::Gap));
        assert_eq!(r.static_verdict, Some(Verdict::CanRunUnconfirmed));
    }

    /// Confirmed against a real deployed agent: a loopback string in a CORS
    /// allowlist read as a bind while the agent served traffic.
    #[test]
    fn a_reachable_container_refutes_a_bind_finding_and_keeps_it() {
        let mut r = python(vec![gap(id::BINDS_LOCALHOST_ONLY, "binds 127.0.0.1")]);
        assert_eq!(r.verdict, Verdict::CannotRun, "precondition");

        apply_attestation(&mut r, attestation(true, true));

        assert_eq!(r.verdict, Verdict::CanRunConfirmed);
        let refuted: Vec<_> = r.refuted_findings().map(|f| f.detail.as_str()).collect();
        assert_eq!(refuted, ["binds 127.0.0.1"], "kept as a false alarm");
    }

    /// The cause the files found is the most useful thing to tell the
    /// developer, so the live failure confirms that rule and quotes it.
    #[test]
    fn a_confirmed_failure_names_the_rule_the_files_suspected() {
        let mut r = python(vec![gap(id::PORT_MISMATCH, "hardcodes port 5000")]);

        apply_attestation(&mut r, attestation(false, false));

        let failure = r
            .findings
            .iter()
            .find(|f| f.stage == Stage::AfterDeploy)
            .expect("live finding");
        assert_eq!(failure.rule_id, id::PORT_MISMATCH);
        assert!(
            failure.detail.contains("hardcodes port 5000"),
            "{}",
            failure.detail
        );
        assert!(
            failure.detail.contains("localhost:65167"),
            "{}",
            failure.detail
        );
    }

    #[test]
    fn a_suspected_loopback_bind_is_the_rule_confirmed() {
        let mut r = python(vec![gap(id::BINDS_LOCALHOST_ONLY, "binds 127.0.0.1")]);
        apply_attestation(&mut r, attestation(false, false));
        assert_eq!(live(&r, id::BINDS_LOCALHOST_ONLY), Some(Outcome::Gap));
        assert_eq!(live(&r, id::PORT_MISMATCH), None);
    }

    /// Listening but not answering as an A2A agent.
    #[test]
    fn reachable_without_a_card_is_the_card_rule() {
        let mut r = python(vec![]);

        apply_attestation(&mut r, attestation(true, false));

        assert_eq!(live(&r, id::PORT_MISMATCH), Some(Outcome::Pass));
        assert_eq!(live(&r, id::NO_AGENT_CARD), Some(Outcome::Gap));
        assert_eq!(r.verdict, Verdict::CannotRun);
    }

    /// One root cause, one finding.
    #[test]
    fn an_unreachable_container_does_not_also_blame_the_card() {
        let mut r = python(vec![]);
        apply_attestation(&mut r, attestation(false, false));
        assert_eq!(live(&r, id::NO_AGENT_CARD), None);
    }

    /// The "not sure" a card built in code leaves behind is settled live.
    #[test]
    fn a_served_card_settles_a_card_built_in_code() {
        let mut r = python(vec![Finding::in_source(
            id::NO_AGENT_CARD,
            Outcome::Unknown,
            "built in code",
        )]);

        apply_attestation(&mut r, attestation(true, true));

        assert_eq!(r.verdict, Verdict::CanRunConfirmed);
    }

    /// A connection says nothing about rules it does not cover, so a blocking
    /// problem there still stops the agent.
    #[test]
    fn rules_the_probe_cannot_see_are_left_alone() {
        let mut r = python(vec![
            gap(id::NO_TRACEPARENT, "no propagation"),
            gap(id::NO_SPAN_EXPORT, "no tracer"),
        ]);

        apply_attestation(&mut r, attestation(true, true));

        assert_eq!(r.verdict, Verdict::CannotRun);
        assert!(r.refuted_findings().next().is_none());
    }

    /// Code rules were never checked, so a live pass cannot confirm them.
    #[test]
    fn a_partly_checked_agent_stays_partly_checked_after_a_live_pass() {
        let mut r = report(
            Language::Unknown,
            vec![gap(id::UNSUPPORTED_LANGUAGE, "Ruby")],
        );
        assert_eq!(r.verdict, Verdict::PartlyChecked);

        apply_attestation(&mut r, attestation(true, true));

        assert_eq!(r.verdict, Verdict::PartlyChecked);
    }

    #[test]
    fn a_partly_checked_agent_that_is_down_cannot_run() {
        let mut r = report(
            Language::Unknown,
            vec![gap(id::UNSUPPORTED_LANGUAGE, "Ruby")],
        );
        apply_attestation(&mut r, attestation(false, false));
        assert_eq!(r.verdict, Verdict::CannotRun);
    }

    /// Re-probing must not lose the original prediction, or add a second set
    /// of live findings.
    #[test]
    fn reapplying_preserves_the_static_verdict_and_replaces_live_findings() {
        let mut r = python(vec![]);

        apply_attestation(&mut r, attestation(false, false));
        assert_eq!(r.verdict, Verdict::CannotRun);

        apply_attestation(&mut r, attestation(true, true));
        assert_eq!(r.verdict, Verdict::CanRunConfirmed);
        assert_eq!(r.static_verdict, Some(Verdict::CanRunUnconfirmed));
        let live_count = r
            .findings
            .iter()
            .filter(|f| f.stage == Stage::AfterDeploy)
            .count();
        assert_eq!(live_count, 3, "two listening rules and the card rule");
    }

    #[test]
    fn the_probed_endpoint_is_recorded_on_the_report() {
        let mut r = python(vec![]);
        apply_attestation(&mut r, attestation(true, true));
        assert_eq!(
            r.attestation.as_ref().map(|a| a.endpoint.as_str()),
            Some("localhost:65167")
        );
    }

    #[test]
    fn an_agent_that_starts_in_time_and_lists_skills_is_confirmed() {
        let mut r = python(vec![]);

        apply_attestation(&mut r, timed(4, 2));

        assert_eq!(live(&r, id::SLOW_STARTUP), Some(Outcome::Pass));
        assert_eq!(live(&r, id::CARD_WITHOUT_SKILLS), Some(Outcome::Pass));
        assert_eq!(r.verdict, Verdict::CanRunConfirmed);
    }

    /// It answered, but later than a wake from parking waits for it.
    #[test]
    fn an_agent_slower_than_the_startup_budget_cannot_run() {
        let mut r = python(vec![]);

        apply_attestation(&mut r, timed(121, 2));

        let slow = r
            .findings
            .iter()
            .find(|f| f.stage == Stage::AfterDeploy && f.rule_id == id::SLOW_STARTUP)
            .expect("live startup finding");
        assert_eq!(slow.outcome, Outcome::Gap);
        assert!(slow.detail.contains("121") && slow.detail.contains("120"));
        assert_eq!(r.verdict, Verdict::CannotRun);
    }

    /// A card without skills only warns, and a live card with skills refutes
    /// the files' finding.
    #[test]
    fn the_served_card_settles_the_skills_rule() {
        let mut r = python(vec![]);
        apply_attestation(&mut r, timed(1, 0));
        assert_eq!(live(&r, id::CARD_WITHOUT_SKILLS), Some(Outcome::Gap));
        assert_eq!(r.verdict, Verdict::CanRunConfirmed, "a warning only");

        let mut r = python(vec![Finding::in_source(
            id::CARD_WITHOUT_SKILLS,
            Outcome::Gap,
            "skills: []",
        )]);
        apply_attestation(&mut r, timed(1, 3));
        let refuted: Vec<_> = r.refuted_findings().map(|f| f.detail.as_str()).collect();
        assert_eq!(refuted, ["skills: []"]);
    }

    /// Nothing answered: there is no start time and no card to judge.
    #[test]
    fn an_unreachable_agent_gets_no_startup_or_skills_finding() {
        let mut r = python(vec![]);
        apply_attestation(
            &mut r,
            Attestation {
                reachable: false,
                card_served: false,
                ..timed(1, 0)
            },
        );
        assert_eq!(live(&r, id::SLOW_STARTUP), None);
        assert_eq!(live(&r, id::CARD_WITHOUT_SKILLS), None);
    }
}
