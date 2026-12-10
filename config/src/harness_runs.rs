//! How long a harness session's work may run: one turn, and the background phase after it, in
//! which the turn's subagents go on working on the turn's own connection while nobody prompts.
//!
//! A harness turn carries the session's sandbox token, not a per-turn token, so it is not held to
//! `AGENT_CALL_TIMEOUT_SECS` (which stays the budget of every other agent call, and of the wait for
//! a session's sandbox to start). The sandbox token is renewed only when a turn starts, and only
//! when it is within a day of expiry (`sessions::token::RENEW_WITHIN_SECS`), so a turn and the
//! background phase after it must end within that day, or the harness's model and tool calls would
//! be refused part-way through.

use nasiko_utils::env_parse;

/// The longest a harness turn and the background phase after it may run together, in seconds: the
/// day a sandbox token is guaranteed to outlive when its turn starts.
pub const HARNESS_RUN_MAX_SECS: u64 = 24 * 60 * 60;

/// Default harness turn deadline: eight hours.
const DEFAULT_TURN_TIMEOUT_SECS: u64 = 8 * 60 * 60;
/// Default cap on one background phase: eight hours.
const DEFAULT_BACKGROUND_MAX_SECS: u64 = 8 * 60 * 60;
/// Default idle cap on a background phase: half an hour with no frame from the agent.
const DEFAULT_BACKGROUND_IDLE_SECS: u64 = 30 * 60;

/// The deadlines of a harness session's work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HarnessRunLimits {
    /// A harness turn's deadline, from `HARNESS_TURN_TIMEOUT_SECS` (default 28800, at most
    /// [`HARNESS_RUN_MAX_SECS`]). Past it the turn is cancelled and ends failed.
    pub turn_timeout_secs: u64,
    /// The longest one background phase listens, from `HARNESS_BACKGROUND_MAX_SECS` (default
    /// 28800). At it the phase stops listening and releases the session; the subagents go on. `0`
    /// turns background phases off: a turn ends at its answer whatever its subagents do.
    pub background_max_secs: u64,
    /// How long a background phase listens with no frame from the root session or any subagent,
    /// from `HARNESS_BACKGROUND_IDLE_SECS` (default 1800), at most the phase's own cap. Not counted
    /// while a person is asked something.
    pub background_idle_secs: u64,
}

impl Default for HarnessRunLimits {
    fn default() -> Self {
        Self {
            turn_timeout_secs: DEFAULT_TURN_TIMEOUT_SECS,
            background_max_secs: DEFAULT_BACKGROUND_MAX_SECS,
            background_idle_secs: DEFAULT_BACKGROUND_IDLE_SECS,
        }
    }
}

impl HarnessRunLimits {
    /// Read from the environment. Checked by [`validate`](Self::validate) at startup.
    pub fn from_env() -> Self {
        let defaults = Self::default();
        Self {
            turn_timeout_secs: env_parse("HARNESS_TURN_TIMEOUT_SECS", defaults.turn_timeout_secs),
            background_max_secs: env_parse(
                "HARNESS_BACKGROUND_MAX_SECS",
                defaults.background_max_secs,
            ),
            background_idle_secs: env_parse(
                "HARNESS_BACKGROUND_IDLE_SECS",
                defaults.background_idle_secs,
            ),
        }
    }

    /// Whether a turn's subagents still at work when its prompt is answered are followed in a
    /// background phase: `HARNESS_BACKGROUND_MAX_SECS` is not `0`.
    pub fn background_enabled(&self) -> bool {
        self.background_max_secs > 0
    }

    /// The turn timeout within 1..=[`HARNESS_RUN_MAX_SECS`]; a background phase off (`0`) or with
    /// its idle cap positive and within its own; and the wait for a session's sandbox to start
    /// (`AGENT_CALL_TIMEOUT_SECS`, `call_timeout_secs`), the turn and the background phase after it
    /// together within [`HARNESS_RUN_MAX_SECS`] (see the module docs for why).
    pub fn validate(&self, call_timeout_secs: u64) -> Result<(), String> {
        if self.turn_timeout_secs == 0 || self.turn_timeout_secs > HARNESS_RUN_MAX_SECS {
            return Err(format!(
                "HARNESS_TURN_TIMEOUT_SECS ({}) must be between 1 and {HARNESS_RUN_MAX_SECS}",
                self.turn_timeout_secs
            ));
        }
        if self.background_enabled()
            && (self.background_idle_secs == 0
                || self.background_idle_secs > self.background_max_secs)
        {
            return Err(format!(
                "HARNESS_BACKGROUND_IDLE_SECS ({}) must be positive and at most \
                 HARNESS_BACKGROUND_MAX_SECS ({})",
                self.background_idle_secs, self.background_max_secs
            ));
        }
        let run = call_timeout_secs
            .saturating_add(self.turn_timeout_secs)
            .saturating_add(self.background_max_secs);
        if run > HARNESS_RUN_MAX_SECS {
            return Err(format!(
                "AGENT_CALL_TIMEOUT_SECS ({call_timeout_secs}) plus HARNESS_TURN_TIMEOUT_SECS ({}) \
                 plus HARNESS_BACKGROUND_MAX_SECS ({}) must not exceed {HARNESS_RUN_MAX_SECS}s: the \
                 session's sandbox token is renewed only when a turn starts, a day before it \
                 expires, and a turn whose sandbox took that long to start, or a background phase \
                 still running after that, would have its model and tool calls refused",
                self.turn_timeout_secs, self.background_max_secs
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits(turn: u64, max: u64, idle: u64) -> HarnessRunLimits {
        HarnessRunLimits {
            turn_timeout_secs: turn,
            background_max_secs: max,
            background_idle_secs: idle,
        }
    }

    #[test]
    fn the_defaults_are_eight_hours_eight_hours_and_half_an_hour_and_valid() {
        let defaults = HarnessRunLimits::default();
        assert_eq!(defaults, limits(28_800, 28_800, 1_800));
        assert_eq!(defaults.validate(600), Ok(()));
    }

    #[test]
    fn a_turn_timeout_of_zero_or_over_a_day_is_refused() {
        assert!(limits(0, 60, 60).validate(600).is_err());
        let err = limits(HARNESS_RUN_MAX_SECS + 1, 60, 60)
            .validate(600)
            .unwrap_err();
        assert!(err.contains("HARNESS_TURN_TIMEOUT_SECS"), "{err}");
    }

    #[test]
    fn the_idle_cap_must_be_positive_and_within_the_phases_own() {
        assert!(limits(60, 600, 0).validate(600).is_err());
        let err = limits(60, 600, 601).validate(600).unwrap_err();
        assert!(err.contains("HARNESS_BACKGROUND_IDLE_SECS"), "{err}");
        assert_eq!(limits(60, 600, 600).validate(600), Ok(()));
    }

    #[test]
    fn a_background_max_of_zero_turns_the_phase_off() {
        let off = limits(60, 0, 0);
        assert!(!off.background_enabled());
        assert_eq!(off.validate(600), Ok(()), "the idle cap means nothing then");
        assert!(HarnessRunLimits::default().background_enabled());
    }

    #[test]
    fn the_start_wait_a_turn_and_its_background_phase_must_fit_in_the_sandbox_tokens_last_day() {
        assert_eq!(
            limits(HARNESS_RUN_MAX_SECS - 4_200, 3_600, 600).validate(600),
            Ok(())
        );
        let err = limits(HARNESS_RUN_MAX_SECS - 3_600, 3_600, 600)
            .validate(600)
            .unwrap_err();
        assert!(err.contains("sandbox token"), "{err}");
        assert!(err.contains("AGENT_CALL_TIMEOUT_SECS"), "{err}");
    }
}
