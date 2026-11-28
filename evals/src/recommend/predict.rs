//! Per-model predictions for a request from similar past tasks, and the recommendation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::recommend::features::Request;
use crate::recommend::history::{ModelOutcome, PastTask};
use crate::stats::{Rate, wilson};
use crate::text::{Corpus, cosine};

/// Past tasks used per model.
pub const DEFAULT_NEIGHBOURS: usize = 10;
/// How many pseudo-tasks at the model's overall rate a prediction is shrunk toward.
pub const DEFAULT_PRIOR_STRENGTH: f64 = 5.0;
/// Below this much similar history the recommendation falls back to the best overall model.
pub const MIN_EFFECTIVE_NEIGHBOURS: f64 = 1.0;
/// Without a target, aim for the best single model's predicted success minus this.
pub const TARGET_SLACK: f64 = 0.10;
/// A past task in another repository counts this much.
pub const OTHER_REPO_WEIGHT: f64 = 0.5;
/// A past task of another known kind of work counts this much.
pub const OTHER_WORK_TYPE_WEIGHT: f64 = 0.5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    pub neighbours: usize,
    pub prior_strength: f64,
    pub min_effective_neighbours: f64,
    pub target_success: Option<f64>,
    pub human_cost_usd: Option<f64>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            neighbours: DEFAULT_NEIGHBOURS,
            prior_strength: DEFAULT_PRIOR_STRENGTH,
            min_effective_neighbours: MIN_EFFECTIVE_NEIGHBOURS,
            target_success: None,
            human_cost_usd: None,
        }
    }
}

/// One model's predicted success and cost per attempt for a request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelPrediction {
    pub model: String,
    /// `n` is the number of neighbours; the range uses Σ weights + prior strength.
    pub success: Rate,
    pub cost_usd: Option<f64>,
    pub neighbours: u32,
    /// Σ of the neighbours' weights.
    pub effective_neighbours: f64,
    pub global_success: f64,
}

/// `(Σ w·s + a·global) / (Σ w + a)` over `(weight, success)` pairs.
pub fn shrunk_success(neighbours: &[(f64, f64)], prior_strength: f64, global: f64) -> f64 {
    let (weighted, total) = neighbours
        .iter()
        .fold((0.0, 0.0), |(ws, w), (wi, si)| (ws + wi * si, w + wi));
    (weighted + prior_strength * global) / (total + prior_strength)
}

/// Each past task's weight for the request: text similarity, halved for another repository
/// and for another known kind of work.
pub fn similarity_weights(request: &Request, past: &[PastTask]) -> Vec<f64> {
    let statements: Vec<&str> = past.iter().map(|p| p.request.statement.as_str()).collect();
    let corpus = Corpus::new(&statements);
    let query = corpus.vector(&request.statement);
    past.iter()
        .map(|p| {
            let repo = if p.request.repo == request.repo {
                1.0
            } else {
                OTHER_REPO_WEIGHT
            };
            let work = match (p.request.work_type, request.work_type) {
                (Some(a), Some(b)) if a != b => OTHER_WORK_TYPE_WEIGHT,
                _ => 1.0,
            };
            cosine(&query, &corpus.vector(&p.request.statement)) * repo * work
        })
        .collect()
}

/// The weighted mean of the priced neighbours' costs, else `global`.
pub fn weighted_cost(neighbours: &[(f64, Option<f64>)], global: Option<f64>) -> Option<f64> {
    let (spent, total) = neighbours
        .iter()
        .filter_map(|(w, c)| Some((w, (*c)?)))
        .fold((0.0, 0.0), |(s, t), (w, c)| (s + w * c, t + w));
    if total > 0.0 {
        Some(spent / total)
    } else {
        global
    }
}

/// One prediction per label in the history, sorted by label.
pub fn predict(request: &Request, past: &[PastTask], settings: &Settings) -> Vec<ModelPrediction> {
    let weights = similarity_weights(request, past);
    let labels: BTreeSet<&str> = past
        .iter()
        .flat_map(|p| p.outcomes.keys().map(String::as_str))
        .collect();
    labels
        .into_iter()
        .map(|label| predict_label(label, past, &weights, settings))
        .collect()
}

fn predict_label(
    label: &str,
    past: &[PastTask],
    weights: &[f64],
    settings: &Settings,
) -> ModelPrediction {
    let ran: Vec<(f64, &ModelOutcome)> = past
        .iter()
        .zip(weights)
        .filter_map(|(p, w)| Some((*w, p.outcomes.get(label)?)))
        .collect();
    let global_success = ran.iter().map(|(_, o)| o.success).sum::<f64>() / ran.len().max(1) as f64;
    let priced: Vec<f64> = ran.iter().filter_map(|(_, o)| o.cost_usd).collect();
    let global_cost =
        (!priced.is_empty()).then(|| priced.iter().sum::<f64>() / priced.len() as f64);
    let mut nearest: Vec<&(f64, &ModelOutcome)> = ran.iter().filter(|(w, _)| *w > 0.0).collect();
    nearest.sort_by(|a, b| b.0.total_cmp(&a.0));
    nearest.truncate(settings.neighbours);
    let pairs: Vec<(f64, f64)> = nearest.iter().map(|(w, o)| (*w, o.success)).collect();
    let effective_neighbours: f64 = pairs.iter().map(|(w, _)| w).sum();
    let value = shrunk_success(&pairs, settings.prior_strength, global_success);
    let n_eff = effective_neighbours + settings.prior_strength;
    let range = wilson(value * n_eff, n_eff);
    let costs: Vec<(f64, Option<f64>)> = nearest.iter().map(|(w, o)| (*w, o.cost_usd)).collect();
    ModelPrediction {
        model: label.to_string(),
        success: Rate {
            value,
            low95: range.low95,
            high95: range.high95,
            n: pairs.len() as u32,
        },
        cost_usd: weighted_cost(&costs, global_cost),
        neighbours: pairs.len() as u32,
        effective_neighbours,
        global_success,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::grade::FailureClass;
    use crate::recommend::history::history;
    use crate::recommend::test_support::{attempt, task};

    fn request(repo: &str, statement: &str) -> Request {
        Request {
            repo: repo.into(),
            statement: statement.into(),
            work_type: None,
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-3
    }

    #[test]
    fn shrinkage_known_answer() {
        assert!((shrunk_success(&[(0.5, 1.0), (0.5, 0.0)], 5.0, 0.8) - 0.75).abs() < 1e-12);
        assert!((shrunk_success(&[], 5.0, 0.8) - 0.8).abs() < 1e-12);
    }

    #[test]
    fn other_repo_neighbours_count_half() {
        let tasks = vec![
            task("same", "o/r", "retry the flaky upload", 1),
            task("other", "x/y", "retry the flaky upload", 2),
        ];
        let records = vec![
            attempt("same", "m", 1, None, Some(0.1)),
            attempt("other", "m", 1, None, Some(0.1)),
        ];
        let past = history(&tasks, &records);
        let req = request("o/r", "retry the flaky upload");
        let weights = similarity_weights(&req, &past);
        assert!(
            close(weights[0], 1.0) && close(weights[1], 0.5),
            "{weights:?}"
        );
        let p = &predict(&req, &past, &Settings::default())[0];
        assert!(close(p.effective_neighbours, 1.5), "{p:?}");
    }

    /// Two neighbours in another repo (weight 0.5 each, one solved) and eight unrelated tasks,
    /// seven solved: a global success of 0.8.
    fn shrinkage_history() -> Vec<PastTask> {
        let mut tasks = vec![
            task("n1", "x/y", "alpha beta", 1),
            task("n2", "x/y", "alpha beta", 2),
        ];
        let mut records = vec![
            attempt("n1", "m", 1, None, Some(1.0)),
            attempt("n2", "m", 1, Some(FailureClass::TestsFailed), Some(1.0)),
        ];
        for i in 0..8 {
            let id = format!("u{i}");
            tasks.push(task(&id, "o/r", &format!("gamma delta {i}x"), 10 + i));
            let failure = (i == 0).then_some(FailureClass::TestsFailed);
            records.push(attempt(&id, "m", 1, failure, Some(1.0)));
        }
        history(&tasks, &records)
    }

    #[test]
    fn a_prediction_carries_its_range_and_counts() {
        let past = shrinkage_history();
        let p = &predict(&request("o/r", "alpha beta"), &past, &Settings::default())[0];
        assert!(close(p.global_success, 0.8), "{p:?}");
        assert!(close(p.success.value, 0.75), "{p:?}");
        assert!(
            close(p.success.low95, 0.3648) && close(p.success.high95, 0.9400),
            "{p:?}"
        );
        assert_eq!(p.neighbours, 2);
        assert_eq!(p.success.n, 2);
        assert!(close(p.effective_neighbours, 1.0), "{p:?}");
    }

    #[test]
    fn cost_is_the_weighted_mean_of_priced_neighbours() {
        assert!(
            (weighted_cost(&[(0.5, Some(1.0)), (0.25, Some(0.40))], Some(9.0)).expect("priced")
                - 0.80)
                .abs()
                < 1e-12
        );
        assert_eq!(weighted_cost(&[(0.5, None)], Some(0.3)), Some(0.3));
        assert_eq!(weighted_cost(&[(0.5, None)], None), None);

        let tasks = vec![
            task("near", "o/r", "alpha beta", 1),
            task("far", "o/r", "gamma delta", 2),
            task("far2", "o/r", "epsilon zeta", 3),
        ];
        let records = vec![
            attempt("near", "m", 1, None, None),
            attempt("far", "m", 1, None, Some(0.2)),
            attempt("far2", "m", 1, None, Some(0.4)),
            attempt("near", "unpriced", 1, None, None),
        ];
        let past = history(&tasks, &records);
        let predictions = predict(&request("o/r", "alpha beta"), &past, &Settings::default());
        let m = predictions.iter().find(|p| p.model == "m").expect("m");
        assert!(close(m.cost_usd.expect("global mean"), 0.3), "{m:?}");
        let unpriced = predictions
            .iter()
            .find(|p| p.model == "unpriced")
            .expect("unpriced");
        assert_eq!(unpriced.cost_usd, None);
    }
}
