//! The rule checks. Each collector is a pure function over the agent's
//! directory and the facts its language reader gathered — no execution of
//! agent code, no network, no DB — and returns every finding it makes, so a
//! developer sees all their problems at once.
//!
//! Collectors read language-neutral `CodeFacts`, never a syntax tree, so a
//! new language needs a reader and no new rules.

mod calls;
mod config_env;
mod gateways;
mod invocation;
mod logging;
mod observability;
pub(crate) mod packaging;
mod state;
pub(crate) mod urls;

use std::path::Path;

use crate::context::AnalysisContext;
use crate::facts::CodeFacts;
use crate::schema::Finding;

/// Runs every collector, for an agent whose code was read.
pub fn collect_all(dir: &Path, code: &CodeFacts, context: &AnalysisContext) -> Vec<Finding> {
    let mut findings = collect_without_code(dir, code, context);
    findings.extend(calls::collect(dir, code));
    findings.extend(gateways::collect(code));
    findings.extend(state::collect(code));
    findings.extend(observability::collect(dir, code));
    findings.extend(logging::collect(code));
    findings.extend(config_env::collect(code, context));
    findings
}

/// The rules that need no code — the Dockerfile, port and agent card — which
/// run for an agent in any language. For an agent whose code X-ray cannot
/// read, `code` is empty and these are the only checks made.
pub fn collect_without_code(
    dir: &Path,
    code: &CodeFacts,
    context: &AnalysisContext,
) -> Vec<Finding> {
    let mut findings = packaging::collect(dir, code, context);
    findings.extend(invocation::collect(dir, code));
    findings
}

/// Test helper: the worst outcome among `findings`, `Pass` when there are none.
#[cfg(test)]
pub(crate) fn outcome(findings: &[Finding]) -> crate::schema::Outcome {
    use crate::schema::Outcome;
    if findings.iter().any(|f| f.outcome == Outcome::Gap) {
        Outcome::Gap
    } else if findings.iter().any(|f| f.outcome == Outcome::Unknown) {
        Outcome::Unknown
    } else {
        Outcome::Pass
    }
}

/// Test helper: the rule ids of `findings`, in the order they were made.
#[cfg(test)]
pub(crate) fn rule_ids(findings: &[Finding]) -> Vec<&str> {
    findings.iter().map(|f| f.rule_id.as_str()).collect()
}
