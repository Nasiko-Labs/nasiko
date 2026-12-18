//! Decides whether an embedding call tries the provider or goes straight to the local model.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

// tokio's clock reads the system clock, except in a test that pauses it, so a test can run out a
// real window without waiting for it.
use tokio::time::Instant;

/// After a provider failure, sends every call to the local model for `open_for`, so no one waits
/// on a provider that is down. After that window one call, the first, tries the provider again
/// (the probe) while every other call stays on the local model: success closes the breaker,
/// another failure opens a new window. Calls arriving together after a window would otherwise
/// all try a provider that may still hang, and each would wait out its timeout.
#[derive(Debug)]
pub struct Breaker {
    open_for: Duration,
    state: Mutex<State>,
}

#[derive(Debug, Clone, Copy)]
enum State {
    /// Calls try the provider.
    Closed,
    /// The provider failed at `since`: calls go to the local model until the window ends.
    Open { since: Instant },
    /// One call has been trying the provider since `since`; the others go to the local model. A
    /// probe that never reports (its request was cancelled) expires after a window, so the next
    /// call probes instead.
    Probing { since: Instant },
}

impl Breaker {
    pub fn new(open_for: Duration) -> Self {
        Self {
            open_for,
            state: Mutex::new(State::Closed),
        }
    }

    /// Whether this call should try the provider. After a window the first call that asks is the
    /// probe, and every other call is told no until it reports.
    pub fn should_try_provider(&self) -> bool {
        self.should_try_provider_at(Instant::now())
    }

    /// The provider failed or timed out: open (or reopen) the window.
    pub fn record_failure(&self) {
        self.record_failure_at(Instant::now());
    }

    /// The provider answered: close the breaker.
    pub fn record_success(&self) {
        *self.state() = State::Closed;
    }

    /// Whether the breaker holds nothing a new one wouldn't: closed, or past its window with no
    /// probe out. Unlike [`Self::should_try_provider`], asking claims nothing.
    pub fn is_idle(&self) -> bool {
        self.is_idle_at(Instant::now())
    }

    fn should_try_provider_at(&self, now: Instant) -> bool {
        let mut state = self.state();
        match *state {
            State::Closed => true,
            State::Open { since } | State::Probing { since } if self.over(since, now) => {
                *state = State::Probing { since: now };
                true
            }
            State::Open { .. } | State::Probing { .. } => false,
        }
    }

    fn record_failure_at(&self, now: Instant) {
        *self.state() = State::Open { since: now };
    }

    fn is_idle_at(&self, now: Instant) -> bool {
        match *self.state() {
            State::Closed => true,
            State::Open { since } | State::Probing { since } => self.over(since, now),
        }
    }

    /// Whether a window that started at `since` is over at `now`.
    fn over(&self, since: Instant, now: Instant) -> bool {
        now.saturating_duration_since(since) >= self.open_for
    }

    /// The state is one small `Copy` value, which no panic can leave half-written, so a poisoned
    /// lock is still safe to use.
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(60);

    #[test]
    fn a_closed_breaker_tries_the_provider() {
        let breaker = Breaker::new(WINDOW);
        assert!(breaker.should_try_provider());
        assert!(breaker.should_try_provider(), "every call, while closed");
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
    fn after_the_window_only_the_first_call_probes_the_provider() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        let probe_at = failed_at + WINDOW;
        assert!(breaker.should_try_provider_at(probe_at), "the probe");
        assert!(
            !breaker.should_try_provider_at(probe_at),
            "a call arriving with it stays local"
        );
        assert!(!breaker.should_try_provider_at(probe_at + Duration::from_secs(10)));
    }

    #[test]
    fn a_successful_probe_closes_the_breaker() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        assert!(breaker.should_try_provider_at(failed_at + WINDOW));
        breaker.record_success();
        assert!(breaker.should_try_provider_at(failed_at + WINDOW));
        assert!(
            breaker.should_try_provider_at(failed_at + WINDOW),
            "every call again"
        );
    }

    #[test]
    fn a_failed_probe_opens_a_new_window() {
        let breaker = Breaker::new(WINDOW);
        let first = Instant::now();
        breaker.record_failure_at(first);
        let probe = first + WINDOW;
        assert!(breaker.should_try_provider_at(probe));
        breaker.record_failure_at(probe);
        assert!(!breaker.should_try_provider_at(probe + Duration::from_secs(30)));
        assert!(
            breaker.should_try_provider_at(probe + WINDOW),
            "the next probe"
        );
    }

    #[test]
    fn a_probe_that_never_reports_expires_after_a_window() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        let probe_at = failed_at + WINDOW;
        assert!(breaker.should_try_provider_at(probe_at));
        assert!(!breaker.should_try_provider_at(probe_at + Duration::from_secs(59)));
        assert!(
            breaker.should_try_provider_at(probe_at + WINDOW),
            "a new probe replaces the lost one"
        );
        assert!(!breaker.should_try_provider_at(probe_at + WINDOW));
    }

    #[test]
    fn a_success_closes_the_breaker() {
        let breaker = Breaker::new(WINDOW);
        let failed_at = Instant::now();
        breaker.record_failure_at(failed_at);
        breaker.record_success();
        assert!(breaker.should_try_provider_at(failed_at));
    }

    #[test]
    fn idleness_is_read_without_claiming_the_probe() {
        let breaker = Breaker::new(WINDOW);
        let now = Instant::now();
        assert!(breaker.is_idle_at(now), "closed");
        breaker.record_failure_at(now);
        assert!(!breaker.is_idle_at(now), "open, in its window");
        assert!(breaker.is_idle_at(now + WINDOW), "past its window");
        assert!(
            breaker.should_try_provider_at(now + WINDOW),
            "asking about idleness didn't claim the probe"
        );
        assert!(
            !breaker.is_idle_at(now + WINDOW),
            "a probe is out: other calls depend on it"
        );
    }
}
