//! Router picks a provider refused, remembered so later turns stop paying for the refusal.
//!
//! A tier or small-talk pick can name a model the provider will not serve this caller: one
//! that cannot take the request's tools, or one Together lists but serves only from a
//! dedicated endpoint. Nothing in the catalog says so, and the configured model (queued
//! behind every pick as the first fallback) answers instead; without this memory the next
//! turn, often a cache hit on the same pick, fails the same way first. In-process and
//! time-boxed, so a model the provider later serves comes back into rotation.

use std::time::{Duration, Instant};

use dashmap::DashMap;

use crate::usage::FailedAttempt;

/// How long a refused pick stays out of rotation.
pub const REFUSAL_TTL: Duration = Duration::from_secs(60 * 60);

/// `(provider, model)` pairs whose router pick a provider refused, with when it did.
pub struct RefusedPicks {
    ttl: Duration,
    entries: DashMap<(String, String), Instant>,
}

impl RefusedPicks {
    pub fn new(ttl: Duration) -> Self {
        Self {
            ttl,
            entries: DashMap::new(),
        }
    }

    /// Whether `provider` refused `model` as a router pick within the TTL.
    pub fn contains(&self, provider: &str, model: &str) -> bool {
        let key = (provider.to_string(), model.to_string());
        match self.entries.get(&key).map(|at| at.elapsed() < self.ttl) {
            Some(true) => true,
            Some(false) => {
                self.entries.remove(&key);
                false
            }
            None => false,
        }
    }

    /// Remember `pick` when it is among `failed` with a status that refuses the request
    /// itself. A 408, 429 or 5xx says nothing about the model, and neither does a request
    /// too large for it (one long conversation must not take the model away from every
    /// caller), so those are not remembered.
    pub fn note(&self, provider: &str, pick: Option<&str>, failed: &[FailedAttempt]) {
        let Some(pick) = pick else {
            return;
        };
        let refused = failed.iter().any(|attempt| {
            attempt.provider == provider
                && attempt.model == pick
                && !attempt.failure.request_too_large
                && attempt
                    .failure
                    .http_status
                    .is_some_and(|s| (400..500).contains(&s) && s != 408 && s != 429)
        });
        if refused {
            tracing::warn!(
                target: "nasiko::llm_router::routing",
                %provider, model = %pick, ttl_secs = self.ttl.as_secs(),
                "router pick refused by the provider; keeping the configured model instead of it for a while"
            );
            self.entries
                .insert((provider.to_string(), pick.to_string()), Instant::now());
        }
    }
}

impl Default for RefusedPicks {
    fn default() -> Self {
        Self::new(REFUSAL_TTL)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::CallFailure;

    fn failed(model: &str, status: Option<u16>) -> FailedAttempt {
        FailedAttempt {
            provider: "together-demo".into(),
            model: model.into(),
            platform_paid: true,
            key_grant: None,
            latency_ms: 10,
            failure: CallFailure::new("status", status),
        }
    }

    #[test]
    fn a_refused_pick_is_remembered_and_others_are_not() {
        let picks = RefusedPicks::default();
        picks.note("together-demo", Some("qwen"), &[failed("qwen", Some(400))]);
        assert!(picks.contains("together-demo", "qwen"));
        assert!(!picks.contains("together-demo", "llama"));
        assert!(!picks.contains("other", "qwen"), "keyed by provider too");
    }

    #[test]
    fn rate_limits_timeouts_and_server_errors_are_not_refusals() {
        let picks = RefusedPicks::default();
        for status in [Some(408), Some(429), Some(500), Some(503), None] {
            picks.note("together-demo", Some("qwen"), &[failed("qwen", status)]);
        }
        assert!(!picks.contains("together-demo", "qwen"));
    }

    #[test]
    fn a_request_too_large_for_the_model_is_not_a_refusal() {
        let picks = RefusedPicks::default();
        for (status, message) in [
            (400, "This model's maximum context length is 8192 tokens"),
            (400, r#"{"error":{"code":"context_length_exceeded"}}"#),
            (400, "prompt is too long: 210000 tokens > 200000 maximum"),
            (413, "payload too large"),
        ] {
            let attempt = FailedAttempt {
                failure: CallFailure::from_status(status, message),
                ..failed("qwen", None)
            };
            picks.note("together-demo", Some("qwen"), &[attempt]);
        }
        assert!(!picks.contains("together-demo", "qwen"));

        let unsupported = FailedAttempt {
            failure: CallFailure::from_status(400, "tools are not supported for this model"),
            ..failed("qwen", None)
        };
        picks.note("together-demo", Some("qwen"), &[unsupported]);
        assert!(picks.contains("together-demo", "qwen"));
    }

    #[test]
    fn only_the_routers_own_pick_is_remembered() {
        // A configured model that fails is the user's choice, never filtered out.
        let picks = RefusedPicks::default();
        picks.note("together-demo", None, &[failed("configured", Some(400))]);
        picks.note(
            "together-demo",
            Some("qwen"),
            &[failed("configured", Some(400))],
        );
        assert!(!picks.contains("together-demo", "configured"));
        assert!(!picks.contains("together-demo", "qwen"));
    }

    #[test]
    fn a_refusal_expires() {
        let picks = RefusedPicks::new(Duration::from_millis(10));
        picks.note("together-demo", Some("qwen"), &[failed("qwen", Some(400))]);
        std::thread::sleep(Duration::from_millis(20));
        assert!(!picks.contains("together-demo", "qwen"));
    }
}
