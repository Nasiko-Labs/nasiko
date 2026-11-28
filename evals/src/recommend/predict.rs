//! Per-model predictions for a request from similar past tasks, and the recommendation.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::recommend::features::{Features, Request, features};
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

/// What to run for a request: one model, or a cheap one first and a bigger one if it fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Policy {
    Single { model: String },
    Cascade { first: String, then: String },
}

/// One option with its predicted success and its expected cost, a failure priced at the
/// human cost.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Choice {
    pub policy: Policy,
    pub success: f64,
    pub expected_cost_usd: f64,
}

/// A similar past task and its weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Neighbour {
    pub instance_id: String,
    pub weight: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Recommendation {
    pub policy: Policy,
    pub predicted_success: Rate,
    pub expected_cost_usd: Option<f64>,
    pub target_success: f64,
    pub meets_target: bool,
    pub neighbours: u32,
    /// The largest Σ of neighbour weights over the models.
    pub effective_neighbours: f64,
    pub fallback_used: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_reason: Option<String>,
    pub human_cost_usd: f64,
    /// `flag`, `history` or `none`.
    pub human_cost_source: String,
    pub features: Features,
    pub models: Vec<ModelPrediction>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unpriced_models: Vec<String>,
    /// Up to five most similar past tasks, highest weight first.
    pub nearest: Vec<Neighbour>,
    pub history_tasks: u32,
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RecommendError {
    #[error("no finished eval runs to learn from")]
    NoHistory,
    #[error("no model in the history has a priced attempt")]
    NoPricedModel,
}

/// Past tasks listed in a recommendation.
const NEAREST_SHOWN: usize = 5;

/// The cost of a failed attempt to a person: the flag, else the original sessions' cost per
/// typed message, else nothing.
pub fn human_cost(past: &[PastTask], settings: &Settings) -> (f64, &'static str) {
    if let Some(flag) = settings.human_cost_usd {
        return (flag, "flag");
    }
    let (cost, turns) = past
        .iter()
        .filter(|p| p.human_turns > 0)
        .filter_map(|p| Some((p.original_cost_usd?, f64::from(p.human_turns))))
        .fold((0.0, 0.0), |(c, t), (pc, pt)| (c + pc, t + pt));
    if turns > 0.0 {
        (cost / turns, "history")
    } else {
        (0.0, "none")
    }
}

/// Every priced model alone, and every cascade from a cheaper model to a dearer one.
pub fn options(models: &[ModelPrediction], human_cost: f64) -> Vec<Choice> {
    let priced: Vec<(&ModelPrediction, f64)> = models
        .iter()
        .filter_map(|m| Some((m, m.cost_usd?)))
        .collect();
    let singles = priced.iter().map(|(m, c)| Choice {
        policy: Policy::Single {
            model: m.model.clone(),
        },
        success: m.success.value,
        expected_cost_usd: c + (1.0 - m.success.value) * human_cost,
    });
    let cascades = priced.iter().flat_map(|(a, ca)| {
        priced
            .iter()
            .filter(move |(_, cb)| ca < cb)
            .map(move |(b, cb)| {
                let (pa, pb) = (a.success.value, b.success.value);
                Choice {
                    policy: Policy::Cascade {
                        first: a.model.clone(),
                        then: b.model.clone(),
                    },
                    success: 1.0 - (1.0 - pa) * (1.0 - pb),
                    expected_cost_usd: ca + (1.0 - pa) * (cb + human_cost),
                }
            })
    });
    singles.chain(cascades).collect()
}

/// The cheapest option meeting the target, else the most likely to succeed (`false`); `None`
/// when there is no option.
pub fn choose(options: &[Choice], target: f64) -> Option<(&Choice, bool)> {
    let meeting = options
        .iter()
        .filter(|c| c.success >= target)
        .min_by(|a, b| a.expected_cost_usd.total_cmp(&b.expected_cost_usd));
    if let Some(choice) = meeting {
        return Some((choice, true));
    }
    options
        .iter()
        .max_by(|a, b| a.success.total_cmp(&b.success))
        .map(|choice| (choice, false))
}

/// The cheapest option likely to succeed, or, with too little similar history, the model with
/// the best overall success, saying so.
pub fn recommend(
    request: &Request,
    past: &[PastTask],
    settings: &Settings,
) -> Result<Recommendation, RecommendError> {
    if past.is_empty() {
        return Err(RecommendError::NoHistory);
    }
    let models = predict(request, past, settings);
    let (priced, unpriced): (Vec<ModelPrediction>, Vec<ModelPrediction>) =
        models.iter().cloned().partition(|m| m.cost_usd.is_some());
    if priced.is_empty() {
        return Err(RecommendError::NoPricedModel);
    }
    let (human_cost_usd, human_cost_source) = human_cost(past, settings);
    let all = options(&priced, human_cost_usd);
    let best_single = priced
        .iter()
        .map(|m| m.success.value)
        .fold(f64::NEG_INFINITY, f64::max);
    let target_success = settings
        .target_success
        .unwrap_or(best_single - TARGET_SLACK);
    let effective_neighbours = models
        .iter()
        .map(|m| m.effective_neighbours)
        .fold(0.0, f64::max);
    let fallback = effective_neighbours < settings.min_effective_neighbours;
    let choice = if fallback {
        best_overall(&priced).and_then(|model| {
            let single = Policy::Single {
                model: model.model.clone(),
            };
            all.iter().find(|c| c.policy == single)
        })
    } else {
        choose(&all, target_success).map(|(choice, _)| choice)
    }
    .ok_or(RecommendError::NoPricedModel)?;
    let (predicted_success, neighbours) =
        policy_rate(&choice.policy, choice.success, &priced, settings);
    Ok(Recommendation {
        policy: choice.policy.clone(),
        predicted_success,
        expected_cost_usd: Some(choice.expected_cost_usd),
        target_success,
        meets_target: choice.success >= target_success,
        neighbours,
        effective_neighbours,
        fallback_used: fallback,
        fallback_reason: fallback.then(|| {
            format!(
                "only {effective_neighbours:.2} effective similar past tasks, below the threshold of {}; using the model with the best overall success",
                settings.min_effective_neighbours
            )
        }),
        human_cost_usd,
        human_cost_source: human_cost_source.to_string(),
        features: features(request),
        unpriced_models: unpriced.into_iter().map(|m| m.model).collect(),
        nearest: nearest(request, past),
        models,
        history_tasks: past.len() as u32,
    })
}

/// The highest overall success; ties go to the cheaper model, then the name.
fn best_overall(priced: &[ModelPrediction]) -> Option<&ModelPrediction> {
    priced.iter().min_by(|a, b| {
        b.global_success
            .total_cmp(&a.global_success)
            .then(
                a.cost_usd
                    .unwrap_or(0.0)
                    .total_cmp(&b.cost_usd.unwrap_or(0.0)),
            )
            .then(a.model.cmp(&b.model))
    })
}

/// The policy's predicted success with its range, and its neighbour count. A cascade uses the
/// smaller of its two models' counts.
fn policy_rate(
    policy: &Policy,
    success: f64,
    priced: &[ModelPrediction],
    settings: &Settings,
) -> (Rate, u32) {
    let find = |name: &str| priced.iter().find(|m| m.model == name);
    let members: Vec<&ModelPrediction> = match policy {
        Policy::Single { model } => find(model).into_iter().collect(),
        Policy::Cascade { first, then } => find(first).into_iter().chain(find(then)).collect(),
    };
    let neighbours = members.iter().map(|m| m.neighbours).min().unwrap_or(0);
    let effective = members
        .iter()
        .map(|m| m.effective_neighbours)
        .fold(f64::INFINITY, f64::min);
    let n_eff = if effective.is_finite() {
        effective
    } else {
        0.0
    } + settings.prior_strength;
    let range = wilson(success * n_eff, n_eff);
    let rate = Rate {
        value: success,
        low95: range.low95,
        high95: range.high95,
        n: neighbours,
    };
    (rate, neighbours)
}

fn nearest(request: &Request, past: &[PastTask]) -> Vec<Neighbour> {
    let mut all: Vec<Neighbour> = past
        .iter()
        .zip(similarity_weights(request, past))
        .filter(|(_, w)| *w > 0.0)
        .map(|(p, weight)| Neighbour {
            instance_id: p.instance_id.clone(),
            weight,
        })
        .collect();
    all.sort_by(|a, b| b.weight.total_cmp(&a.weight));
    all.truncate(NEAREST_SHOWN);
    all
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

    fn prediction(model: &str, success: f64, cost: Option<f64>) -> ModelPrediction {
        ModelPrediction {
            model: model.into(),
            success: Rate {
                value: success,
                low95: 0.0,
                high95: 1.0,
                n: 3,
            },
            cost_usd: cost,
            neighbours: 3,
            effective_neighbours: 2.0,
            global_success: success,
        }
    }

    fn two_models() -> Vec<ModelPrediction> {
        vec![
            prediction("big", 0.9, Some(1.00)),
            prediction("cheap", 0.6, Some(0.10)),
        ]
    }

    #[test]
    fn expected_cost_known_answer() {
        let all = options(&two_models(), 0.5);
        let find = |p: &Policy| all.iter().find(|c| &c.policy == p).expect("option");
        let cheap = find(&Policy::Single {
            model: "cheap".into(),
        });
        let big = find(&Policy::Single {
            model: "big".into(),
        });
        let cascade = find(&Policy::Cascade {
            first: "cheap".into(),
            then: "big".into(),
        });
        assert!((cheap.expected_cost_usd - 0.30).abs() < 1e-12);
        assert!((big.expected_cost_usd - 1.05).abs() < 1e-12);
        assert!((cascade.expected_cost_usd - 0.70).abs() < 1e-12);
        assert!((cascade.success - 0.96).abs() < 1e-12);
        assert_eq!(all.len(), 3, "big → cheap is not an option");
        let pick = |target| &choose(&all, target).expect("options exist").0.policy;
        assert_eq!(pick(0.8), &cascade.policy);
        assert_eq!(pick(0.5), &cheap.policy);
        assert_eq!(choose(&[], 0.5), None);
    }

    #[test]
    fn no_option_meeting_the_target_picks_the_most_likely() {
        let all = options(&two_models(), 0.5);
        let (choice, meets) = choose(&all, 0.99).expect("options exist");
        assert!(!meets);
        assert!((choice.success - 0.96).abs() < 1e-12);

        let settings = Settings {
            target_success: Some(0.99),
            ..Settings::default()
        };
        let rec = recommend(
            &request("o/r", "retry upload"),
            &simple_history(),
            &settings,
        )
        .expect("recommends");
        assert!(!rec.meets_target);
        assert!((rec.target_success - 0.99).abs() < 1e-12);
    }

    #[test]
    fn human_cost_comes_from_the_flag_then_history() {
        let flagged = Settings {
            human_cost_usd: Some(2.0),
            ..Settings::default()
        };
        assert_eq!(human_cost(&[], &flagged), (2.0, "flag"));
        let mut a = task("a", "o/r", "s", 1);
        a.x_nasiko.orig.user_turns = 5;
        let mut b = task("b", "o/r", "s", 2);
        b.x_nasiko.orig.user_turns = 3;
        let mut ra = attempt("a", "m", 1, None, Some(0.1));
        ra.original_cost_usd = Some(8.0);
        let mut rb = attempt("b", "m", 1, None, Some(0.1));
        rb.original_cost_usd = Some(4.0);
        let past = history(&[a, b], &[ra, rb]);
        assert_eq!(human_cost(&past, &Settings::default()), (1.5, "history"));
        assert_eq!(
            human_cost(&simple_history(), &Settings::default()),
            (0.0, "none")
        );
    }

    /// Four upload tasks: `big` ($1.00) solves three, `cheap` ($0.10) solves half.
    fn simple_history() -> Vec<PastTask> {
        let mut tasks = Vec::new();
        let mut records = Vec::new();
        for i in 0..4 {
            let id = format!("t{i}");
            tasks.push(task(&id, "o/r", "retry the upload", i));
            let big_failure = (i == 3).then_some(FailureClass::TestsFailed);
            records.push(attempt(&id, "big", 1, big_failure, Some(1.0)));
            let failure = (i % 2 == 1).then_some(FailureClass::TestsFailed);
            records.push(attempt(&id, "cheap", 1, failure, Some(0.1)));
        }
        history(&tasks, &records)
    }

    #[test]
    fn few_similar_tasks_fall_back() {
        let rec = recommend(
            &request("o/r", "zebra quantum lattice"),
            &simple_history(),
            &Settings::default(),
        )
        .expect("recommends");
        assert!(rec.fallback_used);
        assert!(rec.fallback_reason.is_some());
        assert_eq!(
            rec.policy,
            Policy::Single {
                model: "big".into()
            }
        );
        assert_eq!(rec.effective_neighbours, 0.0);
    }

    #[test]
    fn an_empty_history_and_an_unpriced_one_are_errors() {
        let req = request("o/r", "retry the upload");
        assert_eq!(
            recommend(&req, &[], &Settings::default()),
            Err(RecommendError::NoHistory)
        );
        let tasks = vec![task("a", "o/r", "retry the upload", 1)];
        let unpriced = history(&tasks, &[attempt("a", "m", 1, None, None)]);
        assert_eq!(
            recommend(&req, &unpriced, &Settings::default()),
            Err(RecommendError::NoPricedModel)
        );
        let mixed = history(
            &tasks,
            &[
                attempt("a", "m", 1, None, None),
                attempt("a", "n", 1, None, Some(0.2)),
            ],
        );
        let rec = recommend(&req, &mixed, &Settings::default()).expect("n is priced");
        assert_eq!(rec.unpriced_models, ["m"]);
    }

    #[test]
    fn recommendations_never_carry_the_solution() {
        use crate::recommend::test_support::{LEAK, leaky};
        let tasks: Vec<_> = (0..4)
            .map(|i| leaky(task(&format!("t{i}"), "o/r", "retry the upload", i)))
            .collect();
        let records: Vec<_> = (0..4)
            .map(|i| attempt(&format!("t{i}"), "m", 1, None, Some(0.1)))
            .collect();
        let past = history(&tasks, &records);
        let rec = recommend(
            &request("o/r", "retry the upload"),
            &past,
            &Settings::default(),
        )
        .expect("recommends");
        let json = serde_json::to_string(&rec).expect("serialises");
        assert!(!json.contains(LEAK), "{json}");
    }
}
