//! Task-aware model recommendation: from the stored results of past eval runs, predict which
//! model (or cheap-first cascade) to use for a new request. It never reads a task's solution.

mod backtest;
mod cascade;
mod features;
mod history;
mod predict;
#[cfg(test)]
pub(crate) mod test_support;

pub use backtest::{
    Backtest, BacktestInput, PolicyKind, PolicyResult, WARM_UP_TASKS, backtest, recommender_choices,
};
pub use cascade::{
    CascadeResult, CascadeStep, EscalationSignal, ProductionView, cascade_step, escalation_signal,
    simulate_cascade,
};
pub use features::{Features, Request, WorkType, features};
pub use history::{FirstAttempt, ModelOutcome, PastTask, history};
pub use predict::{
    Choice, DEFAULT_NEIGHBOURS, DEFAULT_PRIOR_STRENGTH, MIN_EFFECTIVE_NEIGHBOURS, ModelPrediction,
    Neighbour, OTHER_REPO_WEIGHT, OTHER_WORK_TYPE_WEIGHT, Policy, RecommendError, Recommendation,
    Settings, TARGET_SLACK, choose, human_cost, options, predict, recommend, shrunk_success,
    similarity_weights, weighted_cost,
};
