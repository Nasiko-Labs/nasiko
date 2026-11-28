//! Whether switching a team from a reference model to a candidate keeps its results: the check
//! behind `nasiko eval gate`, which blocks a model switch that would make results worse.
//!
//! Only first attempts count, paired by task. A run with an unfinished or unpriced attempt is
//! not evidence either way, and neither is one with too few paired tasks.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::report::{Rate, mean_with_range, rate};

/// One first attempt of a run, as the run API reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub task: String,
    pub model: String,
    /// `None` until the attempt has been graded.
    pub resolved: Option<bool>,
    /// The router's cost; `None` until the run is finalized, or when the model has no price.
    pub cost_usd: Option<f64>,
}

/// `nasiko eval gate` and the Evals page's defaults.
pub const DEFAULT_MAX_QUALITY_LOSS: f64 = 0.05;
pub const DEFAULT_MIN_SAVINGS: f64 = 0.0;
pub const DEFAULT_MIN_TASKS: u32 = 10;

/// What a switch must keep.
#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub candidate: String,
    pub reference: String,
    /// The largest drop in resolved rate allowed, as a share (`0.05` = five points). The low end
    /// of the paired difference's 95% range must stay above minus this.
    pub max_quality_loss: f64,
    /// The smallest saving that makes a switch worth it, as a share of the reference's cost.
    pub min_savings: f64,
    /// Fewer paired tasks than this is no evidence.
    pub min_tasks: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Pass,
    Block,
    InsufficientEvidence,
}

impl Verdict {
    /// `nasiko eval gate`'s exit code: 0 pass, 1 block, 2 insufficient evidence.
    pub fn exit_code(self) -> i32 {
        match self {
            Verdict::Pass => 0,
            Verdict::Block => 1,
            Verdict::InsufficientEvidence => 2,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PairedModel {
    pub model: String,
    pub resolved: Rate,
    pub cost_per_task_usd: Option<f64>,
    pub share_of_reference: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Decision {
    pub models: Vec<PairedModel>,
    pub verdict: Verdict,
    pub reasons: Vec<&'static str>,
    /// Tasks both models attempted and were graded on.
    pub paired: u32,
    /// Candidate's resolved rate minus the reference's, over the paired tasks, with its range.
    pub difference: Option<Rate>,
    /// 1 − candidate cost ÷ reference cost over the paired tasks.
    pub savings: Option<f64>,
    pub candidate_usd: f64,
    pub reference_usd: f64,
}

pub fn insufficient(reason: &'static str) -> Decision {
    Decision {
        models: Vec::new(),
        verdict: Verdict::InsufficientEvidence,
        reasons: vec![reason],
        paired: 0,
        difference: None,
        savings: None,
        candidate_usd: 0.0,
        reference_usd: 0.0,
    }
}

/// Apply the native gate to the public run representation used by both HTTP and the CLI.
pub fn decide_run(run: &serde_json::Value, policy: &Policy) -> Decision {
    if run["status"] != "done" || !run["report"].is_object() || !run["error"].is_null() {
        return insufficient("run_not_finalized");
    }
    let model_id = |wanted: &str| {
        let mut matches = run["models"]
            .as_array()?
            .iter()
            .filter(|m| m["name"].as_str() == Some(wanted) || m["id"].as_str() == Some(wanted));
        let id = matches.next()?["id"].as_str()?;
        matches.next().is_none().then(|| id.to_string())
    };
    let (Some(candidate), Some(reference)) =
        (model_id(&policy.candidate), model_id(&policy.reference))
    else {
        return insufficient("unknown_or_ambiguous_model");
    };
    let mut policy = policy.clone();
    policy.candidate = candidate;
    policy.reference = reference;
    let Some(results) = run["results"].as_array() else {
        return insufficient("missing_results");
    };
    let mut cells = Vec::new();
    for r in results {
        let Some(model) = r["model_id"].as_str() else {
            return insufficient("missing_model_id");
        };
        if model != policy.reference && model != policy.candidate {
            continue;
        }
        let Some(attempt) = r["attempt"].as_u64().filter(|v| *v > 0) else {
            return insufficient("missing_attempt_number");
        };
        if attempt != 1 {
            continue;
        }
        let Some(task) = r["task_id"].as_str() else {
            return insufficient("missing_task_id");
        };
        if r["status"] != "done" || r["failure"] == "infra_error" || !r["error"].is_null() {
            return insufficient("ungraded_attempt");
        }
        cells.push(Cell {
            task: task.to_string(),
            model: model.to_string(),
            resolved: r["resolved"].as_bool(),
            cost_usd: r["cost_usd"].as_f64(),
        });
    }
    decide(&cells, &policy)
}

pub fn decide(cells: &[Cell], policy: &Policy) -> Decision {
    if policy.candidate.trim().is_empty()
        || policy.reference.trim().is_empty()
        || policy.candidate == policy.reference
        || policy.min_tasks == 0
        || !(0.0..=1.0).contains(&policy.max_quality_loss)
        || !(0.0..=1.0).contains(&policy.min_savings)
    {
        return insufficient("invalid_policy");
    }
    let mut by_task: BTreeMap<&str, [Option<&Cell>; 2]> = BTreeMap::new();
    for row in cells {
        let arm = if row.model == policy.candidate {
            0
        } else if row.model == policy.reference {
            1
        } else {
            continue;
        };
        if row.task.trim().is_empty() {
            return insufficient("missing_task_id");
        }
        if by_task.entry(&row.task).or_default()[arm]
            .replace(row)
            .is_some()
        {
            return insufficient("duplicate_first_attempt");
        }
    }
    let mut reasons = Vec::new();
    let (mut differences, mut candidate_usd, mut reference_usd) = (Vec::new(), 0.0, 0.0);
    let (mut candidate_hits, mut reference_hits) = (Vec::new(), Vec::new());
    for pair in by_task.into_values() {
        let [Some(cand), Some(refr)] = pair else {
            reasons.push("unpaired_task");
            continue;
        };
        let (Some(c), Some(r)) = (cand.resolved, refr.resolved) else {
            reasons.push("ungraded_attempt");
            continue;
        };
        match (cand.cost_usd, refr.cost_usd) {
            (Some(cc), Some(rc)) if cc.is_finite() && rc.is_finite() && cc >= 0.0 && rc >= 0.0 => {
                candidate_usd += cc;
                reference_usd += rc;
            }
            _ => reasons.push("unpriced_attempt"),
        }
        candidate_hits.push(c);
        reference_hits.push(r);
        differences.push(f64::from(u8::from(c)) - f64::from(u8::from(r)));
    }
    if !candidate_usd.is_finite() || !reference_usd.is_finite() {
        return insufficient("invalid_price_total");
    }
    let paired = differences.len() as u32;
    if paired < policy.min_tasks.max(1) {
        reasons.push("too_few_tasks");
    }
    if reasons.is_empty() && reference_usd <= 0.0 {
        reasons.push("zero_reference_cost");
    }
    reasons.sort_unstable();
    reasons.dedup();
    let difference = (!differences.is_empty()).then(|| mean_with_range(&differences));
    let savings =
        (reasons.is_empty() && reference_usd > 0.0).then(|| 1.0 - candidate_usd / reference_usd);
    if savings.is_some_and(|v| !v.is_finite()) {
        return insufficient("invalid_price_total");
    }
    let complete = paired > 0
        && reasons
            .iter()
            .all(|r| matches!(*r, "too_few_tasks" | "zero_reference_cost"));
    let model = |id: &str, hits: &[bool], total: f64| PairedModel {
        model: id.to_owned(),
        resolved: rate(hits),
        cost_per_task_usd: complete.then(|| total / f64::from(paired)),
        share_of_reference: (complete && reference_usd > 0.0)
            .then(|| total / reference_usd)
            .filter(|value| value.is_finite()),
    };
    let models = if paired > 0 {
        vec![
            model(&policy.reference, &reference_hits, reference_usd),
            model(&policy.candidate, &candidate_hits, candidate_usd),
        ]
    } else {
        vec![]
    };
    let decision = |verdict, reasons| Decision {
        models,
        verdict,
        reasons,
        paired,
        difference,
        savings,
        candidate_usd,
        reference_usd,
    };
    if !reasons.is_empty() {
        return decision(Verdict::InsufficientEvidence, reasons);
    }
    let mut block = Vec::new();
    if difference.is_some_and(|d| d.low95 < -policy.max_quality_loss) {
        block.push("quality_loss");
    }
    if savings.is_some_and(|s| s < policy.min_savings) {
        block.push("savings_below_minimum");
    }
    if block.is_empty() {
        decision(Verdict::Pass, block)
    } else {
        decision(Verdict::Block, block)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_and_cli_run_evidence_rejects_unfinished_failed_and_unpriced_attempts() {
        use serde_json::json;
        let policy = Policy {
            candidate: "a".into(),
            reference: "b".into(),
            min_tasks: 1,
            max_quality_loss: 0.05,
            min_savings: 0.0,
        };
        let mut run = json!({"status":"done","report":{},"models":[{"id":"left","name":"a"},{"id":"right","name":"b"}],
            "results":[{"model_id":"left","task_id":"one","attempt":1,"status":"done","resolved":true,"cost_usd":1.0},
                       {"model_id":"right","task_id":"one","attempt":1,"status":"done","resolved":true,"cost_usd":2.0}]});
        assert_eq!(decide_run(&run, &policy).verdict, Verdict::Pass);
        run["status"] = json!("running");
        assert_eq!(decide_run(&run, &policy).reasons, ["run_not_finalized"]);
        run["status"] = json!("done");
        run["results"][0]["failure"] = json!("infra_error");
        assert_eq!(decide_run(&run, &policy).reasons, ["ungraded_attempt"]);
        run["results"][0]["failure"] = json!(null);
        run["results"][0]["cost_usd"] = json!(null);
        let incomplete = decide_run(&run, &policy);
        assert_eq!(incomplete.reasons, ["unpriced_attempt"]);
        assert_eq!(incomplete.savings, None);
        assert!(
            incomplete
                .models
                .iter()
                .all(|m| m.cost_per_task_usd.is_none() && m.share_of_reference.is_none())
        );
        run["models"][1]["name"] = json!("a");
        assert_eq!(
            decide_run(&run, &policy).reasons,
            ["unknown_or_ambiguous_model"]
        );
    }

    fn cell(task: &str, model: &str, resolved: bool, cost: f64) -> Cell {
        Cell {
            task: task.into(),
            model: model.into(),
            resolved: Some(resolved),
            cost_usd: Some(cost),
        }
    }

    fn policy() -> Policy {
        Policy {
            candidate: "small".into(),
            reference: "big".into(),
            max_quality_loss: 0.2,
            min_savings: 0.5,
            min_tasks: 4,
        }
    }

    /// Ten tasks: both solve eight, the small model costs a tenth.
    fn run() -> Vec<Cell> {
        (0..10)
            .flat_map(|i| {
                let task = format!("t{i}");
                let solved = i < 8;
                [
                    cell(&task, "big", solved, 1.0),
                    cell(&task, "small", solved, 0.1),
                ]
            })
            .collect()
    }

    #[test]
    fn an_equal_and_cheaper_candidate_passes() {
        let d = decide(&run(), &policy());
        assert_eq!(d.verdict, Verdict::Pass, "{d:?}");
        assert_eq!(d.paired, 10);
        assert!((d.savings.unwrap() - 0.9).abs() < 1e-9);
        assert_eq!(d.difference.unwrap().value, 0.0);
        assert_eq!(Verdict::Pass.exit_code(), 0);
    }

    #[test]
    fn a_worse_candidate_is_blocked_even_when_cheaper() {
        let mut cells = run();
        for c in cells.iter_mut().filter(|c| c.model == "small") {
            c.resolved = Some(c.task == "t0");
        }
        let d = decide(&cells, &policy());
        assert_eq!(d.verdict, Verdict::Block);
        assert_eq!(d.reasons, ["quality_loss"]);
        assert_eq!(d.verdict.exit_code(), 1);
    }

    #[test]
    fn a_saving_below_the_minimum_is_blocked() {
        let mut cells = run();
        for c in cells.iter_mut().filter(|c| c.model == "small") {
            c.cost_usd = Some(0.9);
        }
        assert_eq!(decide(&cells, &policy()).reasons, ["savings_below_minimum"]);
    }

    #[test]
    fn incomplete_runs_are_no_evidence() {
        let check = |change: &dyn Fn(&mut Vec<Cell>), reason: &str| {
            let mut cells = run();
            change(&mut cells);
            let d = decide(&cells, &policy());
            assert_eq!(d.verdict, Verdict::InsufficientEvidence, "{reason}");
            assert!(d.reasons.contains(&reason), "{reason}: {:?}", d.reasons);
            assert_eq!(d.verdict.exit_code(), 2);
        };
        check(&|c| c[1].cost_usd = None, "unpriced_attempt");
        check(&|c| c[1].resolved = None, "ungraded_attempt");
        check(
            &|c| {
                c.remove(1);
            },
            "unpaired_task",
        );
        check(&|c| c.truncate(6), "too_few_tasks");
        check(
            &|c| c.iter_mut().for_each(|x| x.cost_usd = Some(0.0)),
            "zero_reference_cost",
        );
    }

    #[test]
    fn refuses_invalid_thresholds_identity_duplicates_and_negative_charges() {
        let mut p = policy();
        p.min_savings = f64::NAN;
        assert_eq!(decide(&run(), &p).verdict, Verdict::InsufficientEvidence);
        p = policy();
        p.candidate = p.reference.clone();
        assert_eq!(decide(&run(), &p).reasons, ["invalid_policy"]);
        let mut cells = run();
        cells.push(cells[0].clone());
        assert_eq!(
            decide(&cells, &policy()).reasons,
            ["duplicate_first_attempt"]
        );
        cells.pop();
        cells[0].cost_usd = Some(-1.0);
        let d = decide(&cells, &policy());
        assert_eq!(d.verdict, Verdict::InsufficientEvidence);
        assert_eq!(d.savings, None);
    }
    #[test]
    fn other_models_in_the_run_do_not_count() {
        let mut cells = run();
        cells.push(cell("t0", "third", false, 5.0));
        cells.push(cell("extra", "third", false, 5.0));
        assert_eq!(decide(&cells, &policy()).verdict, Verdict::Pass);
    }
}
