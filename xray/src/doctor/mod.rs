//! Doctor (PRD 009, Phase 2): X-ray finds a problem, Doctor proposes the
//! change that removes it, and the developer chooses.
//!
//! One proposal per finding, of the kind its rule allows (`rules::DoctorHelp`):
//!
//! - **Fix**: a complete change, made at the code the finding points at. It is
//!   proved first: applied to a copy of the agent, X-ray runs again, and it is
//!   offered only if the finding is gone, no new blocking finding appeared and
//!   every file still parses. Otherwise it becomes a Guide.
//! - **Draft**: a change the developer finishes (a Dockerfile, an agent card
//!   with a skill to describe). Never applied by Doctor.
//! - **Guide**: steps only.
//!
//! Every proposal carries the steps, so "fix it myself" reads the same as a
//! Guide. Built images are never patched: Doctor only edits source.

mod docker;
mod edit;
mod fixes;
mod steps;
mod syntax;
mod verify;

pub use edit::{EditError, FileEdit, apply};

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::context::AnalysisContext;
use crate::languages;
use crate::rules::{self, DoctorHelp, Stage};
use crate::schema::{Finding, Location, Outcome, XrayReport};

/// What Doctor offers for one finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proposal {
    pub rule_id: String,
    pub kind: DoctorHelp,
    /// The finding's own detail, so a proposal reads on its own.
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<Location>,
    /// Empty for a Guide.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub edits: Vec<FileEdit>,
    /// The edits as a unified diff (`a/` and `b/` paths, for `git apply`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// What to do by hand.
    pub steps: Vec<String>,
}

/// A proposal for every finding of `report` that is a problem and that
/// Doctor can help with, in the report's order.
///
/// `report` is X-ray's report on `dir` with the same `context`: a finding it
/// lists that the files no longer show is never proved, so it gets steps only.
pub fn propose(dir: &Path, report: &XrayReport, context: &AnalysisContext) -> Vec<Proposal> {
    let code = languages::reader_for(dir).map(|reader| reader.read(dir));
    let inputs = fixes::Inputs {
        dir,
        language: report.language,
        code: code.as_ref(),
        context,
    };
    let mut sandbox: Option<Option<verify::Sandbox>> = None;
    report
        .effective_findings()
        .filter(|finding| finding.outcome != Outcome::Pass)
        .filter_map(|finding| {
            let help = rules::rule(&finding.rule_id)?.doctor?;
            let edits = fixes::edits_for(&inputs, finding).unwrap_or_default();
            let (kind, edits) = match help {
                DoctorHelp::Fix if !edits.is_empty() && can_prove(finding) => {
                    let proved = sandbox
                        .get_or_insert_with(|| verify::Sandbox::of(dir, context))
                        .as_ref()
                        .is_some_and(|sandbox| sandbox.removes(finding, &edits, context));
                    if proved {
                        (DoctorHelp::Fix, edits)
                    } else {
                        (DoctorHelp::Guide, Vec::new())
                    }
                }
                DoctorHelp::Draft if !edits.is_empty() => (DoctorHelp::Draft, edits),
                _ => (DoctorHelp::Guide, Vec::new()),
            };
            Some(Proposal {
                rule_id: finding.rule_id.clone(),
                kind,
                detail: finding.detail.clone(),
                location: finding.location.clone(),
                diff: diff_of(dir, &edits),
                edits,
                steps: steps::for_rule(&finding.rule_id, context),
            })
        })
        .collect()
}

/// Steps only, one per finding that is a problem: for an agent whose files Doctor cannot change
/// (a pushed or imported image, an external agent). Built images are never patched.
pub fn guides(report: &XrayReport, context: &AnalysisContext) -> Vec<Proposal> {
    report
        .effective_findings()
        .filter(|finding| finding.outcome != Outcome::Pass)
        .filter(|finding| rules::rule(&finding.rule_id).is_some_and(|spec| spec.doctor.is_some()))
        .map(|finding| Proposal {
            rule_id: finding.rule_id.clone(),
            kind: DoctorHelp::Guide,
            detail: finding.detail.clone(),
            location: finding.location.clone(),
            edits: Vec::new(),
            diff: None,
            steps: steps::for_rule(&finding.rule_id, context),
        })
        .collect()
}

/// Only a problem the files show can be proved gone from the files: not a
/// "not sure", and not what the live check saw.
fn can_prove(finding: &Finding) -> bool {
    finding.outcome == Outcome::Gap && finding.stage == Stage::Source
}

/// The edits as one unified diff, or `None` when there are none (or they no
/// longer fit the files).
fn diff_of(dir: &Path, edits: &[FileEdit]) -> Option<String> {
    if edits.is_empty() {
        return None;
    }
    let planned = edit::plan(dir, edits).ok()?;
    let diff: String = planned
        .iter()
        .map(|(file, before, after)| unified(file, before.as_deref(), after))
        .collect();
    (!diff.is_empty()).then_some(diff)
}

/// One file's change as a unified diff; empty when it did not change.
fn unified(file: &str, before: Option<&str>, after: &str) -> String {
    if before == Some(after) {
        return String::new();
    }
    let mut options = diffy::DiffOptions::new();
    options
        .set_original_filename(match before {
            Some(_) => format!("a/{file}"),
            None => "/dev/null".to_string(),
        })
        .set_modified_filename(format!("b/{file}"));
    options
        .create_patch(before.unwrap_or_default(), after)
        .to_string()
}

/// What choosing Doctor did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorRun {
    /// The Fix proposals applied, in the order they were applied.
    pub fixed: Vec<Proposal>,
    pub changed_files: Vec<String>,
    /// Every change, as one unified diff against the files before Doctor ran.
    pub diff: String,
}

/// At most this many passes; each applies the fixes that touch different
/// files, then X-ray runs again for the next.
const MAX_ROUNDS: usize = 8;

/// Choosing Doctor: applies every Fix proposal to the files in `dir`. Two
/// fixes to one file are applied in turn, each proved against the files the
/// other left, so they never clash. Drafts and Guides are left alone.
///
/// Running it again on the result changes nothing.
pub fn fix_all(dir: &Path, context: &AnalysisContext) -> Result<DoctorRun, EditError> {
    let mut originals: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut fixed = Vec::new();
    for _ in 0..MAX_ROUNDS {
        let report = crate::analyze(dir, context);
        let mut touched: BTreeSet<String> = BTreeSet::new();
        let round: Vec<Proposal> = propose(dir, &report, context)
            .into_iter()
            .filter(|proposal| proposal.kind == DoctorHelp::Fix)
            .filter(|proposal| {
                let files: BTreeSet<String> =
                    proposal.edits.iter().map(|e| e.file.clone()).collect();
                let free = files.is_disjoint(&touched);
                if free {
                    touched.extend(files);
                }
                free
            })
            .collect();
        if round.is_empty() {
            break;
        }
        for file in &touched {
            edit::checked_path(file)?;
            originals
                .entry(file.clone())
                .or_insert_with(|| std::fs::read_to_string(dir.join(file)).ok());
        }
        let edits: Vec<FileEdit> = round.iter().flat_map(|p| p.edits.iter().cloned()).collect();
        edit::apply(dir, &edits)?;
        fixed.extend(round);
    }
    let mut changed_files = Vec::new();
    let mut diff = String::new();
    for (file, before) in &originals {
        let after = std::fs::read_to_string(dir.join(file))
            .map_err(|e| EditError::Io(format!("{file}: {e}")))?;
        let change = unified(file, before.as_deref(), &after);
        if !change.is_empty() {
            changed_files.push(file.clone());
            diff.push_str(&change);
        }
    }
    Ok(DoctorRun {
        fixed,
        changed_files,
        diff,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_file_diffs_from_dev_null() {
        let diff = unified("Dockerfile", None, "FROM x\n");
        assert!(
            diff.starts_with("--- /dev/null\n+++ b/Dockerfile\n"),
            "{diff}"
        );
        assert!(diff.contains("+FROM x"), "{diff}");
    }

    #[test]
    fn an_unchanged_file_has_no_diff() {
        assert_eq!(unified("a.py", Some("x"), "x"), "");
    }
}
