//! Task-aware model recommendation: from the stored results of past eval runs, predict which
//! model (or cheap-first cascade) to use for a new request. It never reads a task's solution.

mod cascade;
mod features;
mod history;
#[cfg(test)]
mod test_support;

pub use cascade::{EscalationSignal, ProductionView, escalation_signal};
pub use features::{Features, Request, WorkType, features};
pub use history::{FirstAttempt, ModelOutcome, PastTask, history};
