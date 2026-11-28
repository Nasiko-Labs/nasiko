//! Task-aware model recommendation: from the stored results of past eval runs, predict which
//! model (or cheap-first cascade) to use for a new request. It never reads a task's solution.

mod features;
#[cfg(test)]
mod test_support;

pub use features::{Features, Request, WorkType, features};
