//! The machine-readable shape of an X-ray result: one finding per rule that
//! fired, and one verdict over all of them.
//!
//! `Outcome` and `Verdict` are separate types on purpose: `Outcome` belongs to
//! one finding, `Verdict` to the whole report, and folding them into one enum
//! would make it easy to compare a finding against a report-level verdict.

use serde::{Deserialize, Serialize};

use crate::rules::{self, Effect, Stage};

/// What X-ray concluded about one rule. Three states, not two, so that "not
/// sure" is never counted as a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Checked, and the rule holds. Only the live check records these, so a
    /// report can say which rules were confirmed after deploy.
    Pass,
    /// The rule fired.
    Gap,
    /// The rule could not be decided: a value built at runtime, a file that
    /// could not be read, a construct the reader does not know.
    Unknown,
}

/// Where in the agent's files a finding points. Doctor edits exactly the
/// `start_byte..end_byte` range, so the range is kept beside the line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    /// Relative to the agent's root directory.
    pub file: String,
    /// 1-based.
    pub line: u32,
    pub start_byte: usize,
    pub end_byte: usize,
    /// The matching code, at most one line and `MAX_SNIPPET_CHARS` long. Never
    /// a secret value: env rules record variable names only.
    pub snippet: String,
}

/// The longest snippet a finding stores.
pub const MAX_SNIPPET_CHARS: usize = 200;

/// One rule's result for this agent. The rule's effect and its message to the
/// developer come from `rules::RULES` by `rule_id`, so they are not copied
/// into every stored report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Finding {
    pub rule_id: String,
    pub outcome: Outcome,
    /// Where X-ray saw it: in the files, in the image, or in the live check.
    pub stage: Stage,
    /// What exactly was seen, for this agent: "hardcodes port 5000", "reads
    /// MY_TOKEN". The rule's message says what to do about it.
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
}

impl Finding {
    /// A finding seen in the agent's files, with no position yet.
    pub fn in_source(rule_id: &str, outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            rule_id: rule_id.to_string(),
            outcome,
            stage: Stage::Source,
            detail: detail.into(),
            location: None,
        }
    }

    /// A finding the live check made about the deployed agent.
    pub fn after_deploy(rule_id: &str, outcome: Outcome, detail: impl Into<String>) -> Self {
        Self {
            stage: Stage::AfterDeploy,
            ..Self::in_source(rule_id, outcome, detail)
        }
    }

    /// The same finding, pointing at `location`.
    pub fn at(self, location: Location) -> Self {
        Self {
            location: Some(location),
            ..self
        }
    }

    /// The effect of this finding's rule. A rule id missing from the registry
    /// (a report stored under rules that were since retired) is treated as
    /// blocking, so an unexplained finding can never let an agent pass.
    pub fn effect(&self) -> Effect {
        rules::rule(&self.rule_id).map_or(Effect::Blocks, |spec| spec.effect)
    }

    /// Does this finding, on its own, mean the agent cannot run?
    pub fn blocks_running(&self) -> bool {
        self.outcome == Outcome::Gap && self.effect() == Effect::Blocks
    }
}

/// The languages X-ray reads code in. Agents in any other language still get
/// the Dockerfile, port and agent card checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Python,
    /// JavaScript or TypeScript: one reader reads both.
    #[serde(rename = "javascript")]
    JavaScript,
    Go,
    Rust,
    Unknown,
}

/// Declarative facts about what the agent does, read from its manifest as-is
/// and never inferred. Kept apart from the findings: this answers "what is
/// it", not "can it run". An absent field means the manifest did not declare
/// it, not that X-ray failed to find it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentFacts {
    pub entry_point: Option<String>,
    pub skills: Vec<String>,
    pub capabilities: Vec<String>,
    /// `AgentCard.json` is on disk but its contents could not be used: bad
    /// JSON, or an I/O error reading it.
    ///
    /// Without this, "the card declared no skills" and "the card is broken"
    /// produced identical facts. This is a fact, not a finding: the broken
    /// card is already an `invocation.no_agent_card` finding, and a second
    /// finding for one cause would report it twice.
    #[serde(default)]
    pub card_unreadable: bool,
    /// Why only part of the source was read (a size limit). Rules that read
    /// code say "not sure" instead of passing on what was not seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_not_read: Option<String>,
}

/// The four verdicts the PRD defines. Blocking rules decide the verdict;
/// warnings are listed under it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// No blocking rule fired, and the live check after deploy passed.
    CanRunConfirmed,
    /// No blocking rule fired in the files; the live check has not run yet,
    /// or could not confirm every rule it covers.
    CanRunUnconfirmed,
    /// At least one blocking rule fired, in the files or in the live check.
    CannotRun,
    /// Code rules were skipped (a language X-ray cannot read yet); the
    /// Dockerfile, port and agent card rules still ran.
    PartlyChecked,
}

impl Verdict {
    /// The stored and API spelling, the same as the serde one.
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::CanRunConfirmed => "can_run_confirmed",
            Verdict::CanRunUnconfirmed => "can_run_unconfirmed",
            Verdict::CannotRun => "cannot_run",
            Verdict::PartlyChecked => "partly_checked",
        }
    }
}

/// What a live probe of the deployed container observed: the only part of a
/// report that is measured rather than read from files.
///
/// Static analysis can only predict which address a process listens on; there
/// is always one more spelling it does not recognise (a `--port` in a
/// Dockerfile `CMD`, a framework default that appears nowhere in the source).
/// A connection either succeeds or it does not.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attestation {
    /// A TCP connection to the address the platform routes to was accepted.
    pub reachable: bool,
    /// A parseable A2A agent card came back from that address.
    pub card_served: bool,
    /// The endpoint actually probed, recorded so a verdict stays explainable:
    /// the host-side port differs from the container port.
    pub endpoint: String,
    /// How long the agent took to answer, against how long the platform waits.
    /// Absent when it never answered, or when the start could not be timed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub startup: Option<StartupTime>,
    /// How many skills the served card lists. Absent when no card was served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card_skills: Option<usize>,
}

/// How long a deployed agent took to answer its first request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartupTime {
    /// Seconds from the deploy to the first answer.
    pub took_secs: u64,
    /// Seconds the platform waits for an agent to start: past this, a woken
    /// agent's caller is refused and a Kubernetes pod is restarted.
    pub budget_secs: u64,
}

impl StartupTime {
    pub fn too_slow(self) -> bool {
        self.took_secs > self.budget_secs
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct XrayReport {
    pub language: Language,
    pub verdict: Verdict,
    pub findings: Vec<Finding>,
    pub facts: AgentFacts,
    pub rule_version: String,
    /// `None` until the container is deployed and probed. Everything before
    /// that point is prediction, and the report says so by leaving this empty.
    #[serde(default)]
    pub attestation: Option<Attestation>,
    /// The verdict the files gave, kept after the live check changes it. A
    /// can-run `static_verdict` beside a `CannotRun` verdict is a false pass,
    /// which is how X-ray's own accuracy is counted rather than assumed.
    #[serde(default)]
    pub static_verdict: Option<Verdict>,
}

impl XrayReport {
    /// The findings that decide the verdict: for a rule the live check has
    /// settled, only its live finding; for every other rule, what the files
    /// showed. The superseded file findings stay in the report, because a
    /// file finding the live check passed is a false alarm worth counting.
    pub fn effective_findings(&self) -> impl Iterator<Item = &Finding> + Clone {
        self.findings
            .iter()
            .filter(|finding| finding.stage == Stage::AfterDeploy || !self.settled_live(finding))
    }

    /// File findings whose rule the live check then passed.
    pub fn refuted_findings(&self) -> impl Iterator<Item = &Finding> {
        self.findings.iter().filter(|finding| {
            finding.stage != Stage::AfterDeploy
                && finding.outcome != Outcome::Pass
                && self.live_outcome(&finding.rule_id) == Some(Outcome::Pass)
        })
    }

    fn settled_live(&self, finding: &Finding) -> bool {
        self.live_outcome(&finding.rule_id).is_some()
    }

    fn live_outcome(&self, rule_id: &str) -> Option<Outcome> {
        self.findings
            .iter()
            .find(|f| f.stage == Stage::AfterDeploy && f.rule_id == rule_id)
            .map(|f| f.outcome)
    }
}

/// The verdict the files support, before any live check. Kept as a pure
/// function over the findings, so it is the one place "never a false pass" is
/// enforced and tested.
///
/// A blocking rule that is only `Unknown` does not make the agent
/// `CannotRun`: it stays `CanRunUnconfirmed`, which is never final, and the
/// live check settles it.
pub fn static_verdict<'a, I>(findings: I) -> Verdict
where
    I: IntoIterator<Item = &'a Finding>,
    I::IntoIter: Clone,
{
    let findings = findings.into_iter();
    if findings.clone().any(Finding::blocks_running) {
        return Verdict::CannotRun;
    }
    if findings
        .clone()
        .any(|f| f.rule_id == rules::id::UNSUPPORTED_LANGUAGE)
    {
        return Verdict::PartlyChecked;
    }
    Verdict::CanRunUnconfirmed
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stored spellings: `javascript`, never serde's `java_script`.
    #[test]
    fn languages_serialize_as_their_plain_names() {
        let names: Vec<String> = [
            Language::Python,
            Language::JavaScript,
            Language::Go,
            Language::Rust,
            Language::Unknown,
        ]
        .iter()
        .map(|l| {
            serde_json::to_value(l)
                .unwrap()
                .as_str()
                .unwrap()
                .to_string()
        })
        .collect();
        assert_eq!(names, ["python", "javascript", "go", "rust", "unknown"]);
    }
    use crate::rules::id;

    fn gap(rule_id: &str) -> Finding {
        Finding::in_source(rule_id, Outcome::Gap, "seen")
    }

    fn unknown(rule_id: &str) -> Finding {
        Finding::in_source(rule_id, Outcome::Unknown, "not sure")
    }

    #[test]
    fn no_findings_can_run_but_is_not_yet_confirmed() {
        assert_eq!(static_verdict(&[]), Verdict::CanRunUnconfirmed);
    }

    #[test]
    fn a_blocking_gap_means_cannot_run() {
        let findings = [gap(id::BINDS_LOCALHOST_ONLY)];
        assert_eq!(static_verdict(&findings), Verdict::CannotRun);
    }

    /// A warning says the agent runs with a cost; it never decides the verdict.
    #[test]
    fn warnings_alone_do_not_stop_an_agent() {
        let findings = [
            gap(id::NO_SPAN_EXPORT),
            gap(id::HARDCODED_FILESYSTEM_PATH),
            unknown(id::UNKNOWN_ENV_VAR),
        ];
        assert_eq!(static_verdict(&findings), Verdict::CanRunUnconfirmed);
    }

    /// "Not sure" about a blocking rule is not "cannot run", and it is not a
    /// final pass either: the verdict stays unconfirmed until the live check.
    #[test]
    fn an_unknown_blocking_rule_stays_unconfirmed() {
        let findings = [unknown(id::PORT_MISMATCH)];
        assert_eq!(static_verdict(&findings), Verdict::CanRunUnconfirmed);
    }

    #[test]
    fn an_unsupported_language_is_partly_checked() {
        let findings = [Finding::in_source(
            id::UNSUPPORTED_LANGUAGE,
            Outcome::Gap,
            "Go",
        )];
        assert_eq!(static_verdict(&findings), Verdict::PartlyChecked);
    }

    /// The checks that still run for an unreadable language can still fail.
    #[test]
    fn a_blocking_gap_outranks_partly_checked() {
        let findings = [
            Finding::in_source(id::UNSUPPORTED_LANGUAGE, Outcome::Gap, "Go"),
            gap(id::NO_START_COMMAND),
        ];
        assert_eq!(static_verdict(&findings), Verdict::CannotRun);
    }

    /// A rule retired since the report was stored must not let it pass.
    #[test]
    fn an_unlisted_rule_is_treated_as_blocking() {
        let findings = [gap("packaging.no_longer_a_rule")];
        assert_eq!(static_verdict(&findings), Verdict::CannotRun);
    }

    #[test]
    fn a_live_finding_supersedes_the_file_finding_for_its_rule() {
        let report = XrayReport {
            language: Language::Python,
            verdict: Verdict::CanRunConfirmed,
            findings: vec![
                gap(id::BINDS_LOCALHOST_ONLY),
                gap(id::NO_SPAN_EXPORT),
                Finding::after_deploy(id::BINDS_LOCALHOST_ONLY, Outcome::Pass, "listening"),
            ],
            facts: AgentFacts::default(),
            rule_version: rules::RULE_VERSION.to_string(),
            attestation: None,
            static_verdict: None,
        };
        let effective: Vec<_> = report
            .effective_findings()
            .map(|f| (f.rule_id.as_str(), f.stage))
            .collect();
        assert_eq!(
            effective,
            [
                (id::NO_SPAN_EXPORT, Stage::Source),
                (id::BINDS_LOCALHOST_ONLY, Stage::AfterDeploy)
            ]
        );
        let refuted: Vec<_> = report.refuted_findings().map(|f| &f.rule_id).collect();
        assert_eq!(refuted, [id::BINDS_LOCALHOST_ONLY]);
    }

    #[test]
    fn as_str_matches_the_serde_spelling() {
        for verdict in [
            Verdict::CanRunConfirmed,
            Verdict::CanRunUnconfirmed,
            Verdict::CannotRun,
            Verdict::PartlyChecked,
        ] {
            assert_eq!(
                serde_json::to_value(verdict).unwrap(),
                verdict.as_str(),
                "{verdict:?}"
            );
        }
    }

    #[test]
    fn a_finding_round_trips_without_a_location() {
        let finding = gap(id::PORT_MISMATCH);
        let json = serde_json::to_value(&finding).unwrap();
        assert!(json.get("location").is_none());
        let back: Finding = serde_json::from_value(json).unwrap();
        assert_eq!(back.rule_id, id::PORT_MISMATCH);
        assert_eq!(back.stage, Stage::Source);
    }
}
