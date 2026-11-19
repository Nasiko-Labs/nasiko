//! Step dependency graph + parallel driver for multi-step agent runs.
//!
//! Pure scheduling logic, no DB / HTTP: `dag` decides which steps may run,
//! `scheduler` drives a caller-supplied step runner with bounded fan-out.

pub mod dag;
pub mod scheduler;

pub use dag::{DagError, StepDag};
pub use scheduler::{DriveOutcome, StepEnd, drive, max_parallel_from_env, scoped};
