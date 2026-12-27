//! Server-side wiring for the LLM router (`nasiko-llm-router`).
//!
//! - [`wiring`] — deploy-time gateway env injection into agent containers.
//! - [`model_registry`] — admin API for the tier→model registry table.
//! - [`providers`] — user-facing provider/model catalog for the UI.
//! - [`custom_providers`] — admin API for DB-registered custom LLM endpoints.
//! - [`chat_models`] — the write-time check that a hand-named model is a chat model.
//! - [`fallback_backend`] — keeps embedding search working while the provider is down.
pub mod chat_models;
pub mod custom_providers;
pub mod fallback_backend;
#[cfg(test)]
mod fallback_cases_tests;
pub mod model_registry;
pub mod platform_backend;
pub mod providers;
pub mod wiring;
