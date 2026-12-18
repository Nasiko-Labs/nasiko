//! Decides whether an embedding call tries the provider or goes straight to the local model.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// After a provider failure, sends every call to the local model for `open_for`, so no one waits
/// on a provider that is down. The first call after that window tries the provider again: success
/// closes the breaker, another failure opens a new window.
#[derive(Debug)]
pub struct Breaker {
    open_for: Duration,
    opened_at: Mutex<Option<Instant>>,
}

impl Breaker {
    pub fn new(open_for: Duration) -> Self {
        Self {
            open_for,
            opened_at: Mutex::new(None),
        }
    }

    /// Whether the next call should try the provider.
    pub fn should_try_provider(&self) -> bool {
        self.should_try_provider_at(Instant::now())
    }

    /// The provider failed or timed out: open (or reopen) the window.
    pub fn record_failure(&self) {
        self.record_failure_at(Instant::now());
    }

    /// The provider answered: close the breaker.
    pub fn record_success(&self) {
        *self.opened_at() = None;
    }

    fn should_try_provider_at(&self, now: Instant) -> bool {
        match *self.opened_at() {
            None => true,
            Some(opened_at) => now.saturating_duration_since(opened_at) >= self.open_for,
        }
    }

    fn record_failure_at(&self, now: Instant) {
        *self.opened_at() = Some(now);
    }

    /// The state holds only an `Option<Instant>`, which no panic can leave half-written, so a
    /// poisoned lock is still safe to use.
    fn opened_at(&self) -> MutexGuard<'_, Option<Instant>> {
        self.opened_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(60);

    #[test]
    fn a_closed_breaker_tries_the_provider() {
        assert!(Breaker::new(WINDOW).should_try_provider());
    }

    #[test]
    fn a_failure_sends_calls_local_for_the_whole_window() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        assert!(!breaker.should_try_provider_at(failed_at));
        assert!(!breaker.should_try_provider_at(failed_at + Duration::from_secs(59)));
    }

    #[test]
    fn after_the_window_the_next_call_probes_the_provider() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        assert!(breaker.should_try_provider_at(failed_at + WINDOW));
    }

    #[test]
    fn a_failed_probe_opens_a_new_window() {
        let breaker = Breaker::new(WINDOW);
        let first = Instant::now();
        breaker.record_failure_at(first);
        let probe = first + WINDOW;
        breaker.record_failure_at(probe);
        assert!(!breaker.should_try_provider_at(probe + Duration::from_secs(30)));
    }

    #[test]
    fn a_success_closes_the_breaker() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        breaker.record_success();
        assert!(breaker.should_try_provider_at(failed_at));
    }
}
