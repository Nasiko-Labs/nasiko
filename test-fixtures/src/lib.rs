//! Test infrastructure for the Nasiko platform.
//!
//! Provides reusable utilities for deterministic, offline testing:
//!
//! - **[`recorder`]** — Record LLM request/response pairs to fixture files.
//! - **[`replayer`]** — Replay recorded fixtures, matching by request shape.
//! - **[`session`]** — Record and replay agent session event sequences.
//! - **[`provider`]** — A fake LLM provider server (echo, fixture-driven, or programmable).
//! - **[`golden`]** — Golden-file assertions for cost/usage computations.
//!
//! # Design Principles
//!
//! 1. **No API keys required** — every test runs offline against fixture data or the
//!    fake provider server.
//! 2. **Deterministic** — fixture replay produces identical responses regardless of
//!    environment or timing.
//! 3. **Fail-fast** — unmatched requests panic with a clear diff, never silently
//!    return a default.
//! 4. **Reuse existing types** — builds on `serde_json::Value` for maximum
//!    compatibility with the llm-router IR.

pub mod golden;
pub mod provider;
pub mod recorder;
pub mod replayer;
pub mod session;
