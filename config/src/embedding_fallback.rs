//! The embedding fallback: search at 384 numbers, and an in-process model that embeds while the
//! embedding provider is down. It runs only in a binary that carries the model and matrices (the
//! server hands them to `nasiko-embedder`); a binary without them keeps today's behaviour whatever
//! these settings say.

use std::ops::RangeInclusive;
use std::time::Duration;

use nasiko_utils::env_parse;

/// Default wait for the provider before a call falls back to the local model.
const DEFAULT_PROVIDER_TIMEOUT_SECS: u64 = 10;
/// Default time every call stays on the local model after a provider failure.
const DEFAULT_BREAKER_OPEN_SECS: u64 = 60;
/// Extra time a call that stores items gets for each item, on top of the provider timeout. A
/// healthy provider took 4.6-7.8 s for a 256-text batch (about 0.03 s per text), so a full batch
/// gets 10 s + 25.6 s = 35.6 s before the provider counts as down.
pub const STORAGE_TIME_PER_TEXT: Duration = Duration::from_millis(100);
/// Accepted provider timeouts: under a second fails healthy calls, and past two minutes a dead
/// provider holds every request that long.
const PROVIDER_TIMEOUT_SECS_RANGE: RangeInclusive<u64> = 1..=120;
/// Accepted open windows: at least a second, at most an hour before the provider is tried again.
const BREAKER_OPEN_SECS_RANGE: RangeInclusive<u64> = 1..=3600;
/// Whether the fallback is on when `EMBEDDING_FALLBACK` is unset: off until the rollout is done.
const DEFAULT_ENABLED: bool = false;
/// What `EMBEDDING_FALLBACK` accepts, in any case: the words for on, and for off.
const SWITCH_ON: [&str; 5] = ["true", "1", "on", "yes", "enabled"];
const SWITCH_OFF: [&str; 5] = ["false", "0", "off", "no", "disabled"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingFallbackConfig {
    /// Whether search shrinks to 384 numbers and falls back to the local model.
    /// `EMBEDDING_FALLBACK`, default `false` (today's behaviour), so an install takes it on only
    /// when its operator sets `true`. Also `on`/`off`, `yes`/`no`, `enabled`/`disabled` and
    /// `1`/`0`; empty is off, as for every other boolean; any other value stops startup.
    pub enabled: bool,
    /// How long a question waits for the provider before it falls back; a call that stores items
    /// also gets a little time per item, so a large healthy batch isn't taken for an outage.
    /// `EMBEDDING_PROVIDER_TIMEOUT_SECS`, default 10, clamped to 1-120.
    pub provider_timeout: Duration,
    /// How long calls of one kind (questions, or items to store) go straight to the local model
    /// after one of them failed, before the provider is tried again; each kind keeps its own
    /// window. `EMBEDDING_BREAKER_OPEN_SECS`, default 60, clamped to 1-3600.
    pub breaker_open: Duration,
}

impl Default for EmbeddingFallbackConfig {
    fn default() -> Self {
        Self {
            enabled: DEFAULT_ENABLED,
            provider_timeout: Duration::from_secs(DEFAULT_PROVIDER_TIMEOUT_SECS),
            breaker_open: Duration::from_secs(DEFAULT_BREAKER_OPEN_SECS),
        }
    }
}

impl EmbeddingFallbackConfig {
    /// Fails on an `EMBEDDING_FALLBACK` it can't read, which stops startup.
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            enabled: switch_from(std::env::var("EMBEDDING_FALLBACK").ok().as_deref())?,
            provider_timeout: seconds_within(
                env_parse(
                    "EMBEDDING_PROVIDER_TIMEOUT_SECS",
                    DEFAULT_PROVIDER_TIMEOUT_SECS,
                ),
                PROVIDER_TIMEOUT_SECS_RANGE,
            ),
            breaker_open: seconds_within(
                env_parse("EMBEDDING_BREAKER_OPEN_SECS", DEFAULT_BREAKER_OPEN_SECS),
                BREAKER_OPEN_SECS_RANGE,
            ),
        })
    }
}

/// The switch: unset is the default (off), empty is off as for every other boolean, and
/// otherwise one of [`SWITCH_ON`] or [`SWITCH_OFF`]. Any other value is an error rather than the
/// default: reading `on` or a typo as the default would leave the fallback off when an operator
/// asked for it.
fn switch_from(raw: Option<&str>) -> anyhow::Result<bool> {
    let Some(raw) = raw else {
        return Ok(DEFAULT_ENABLED);
    };
    let word = raw.trim().to_ascii_lowercase();
    if word.is_empty() || SWITCH_OFF.contains(&word.as_str()) {
        return Ok(false);
    }
    if SWITCH_ON.contains(&word.as_str()) {
        return Ok(true);
    }
    anyhow::bail!(
        "EMBEDDING_FALLBACK={raw:?} is not valid: use true or false \
         (on/off, yes/no, enabled/disabled and 1/0 also work)"
    )
}

/// How long a call storing `texts` items may wait for the provider before it counts as down:
/// `provider_timeout` plus [`STORAGE_TIME_PER_TEXT`] for each item.
pub fn embedding_storage_timeout(provider_timeout: Duration, texts: usize) -> Duration {
    let per_text = u32::try_from(texts).unwrap_or(u32::MAX);
    provider_timeout.saturating_add(STORAGE_TIME_PER_TEXT.saturating_mul(per_text))
}

fn seconds_within(secs: u64, range: RangeInclusive<u64>) -> Duration {
    Duration::from_secs(secs.clamp(*range.start(), *range.end()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_off_ten_seconds_and_a_minute() {
        let config = EmbeddingFallbackConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.provider_timeout, Duration::from_secs(10));
        assert_eq!(config.breaker_open, Duration::from_secs(60));
    }

    #[test]
    fn the_switch_reads_on_and_off_in_any_usual_word() {
        assert!(!switch_from(None).unwrap(), "unset is the default: off");
        for on in ["true", "1", "on", "yes", "enabled", "TRUE", " On "] {
            assert!(switch_from(Some(on)).unwrap(), "{on:?}");
        }
        for off in ["false", "0", "off", "no", "disabled", "FALSE", " Off ", ""] {
            assert!(!switch_from(Some(off)).unwrap(), "{off:?}");
        }
    }

    #[test]
    fn a_switch_value_it_cant_read_is_an_error_not_the_default() {
        for bad in ["flase", "nope", "2", "maybe"] {
            let error = switch_from(Some(bad)).unwrap_err().to_string();
            assert!(error.contains(bad), "{error}");
            assert!(error.contains("use true or false"), "{error}");
        }
    }

    #[test]
    fn out_of_range_values_are_clamped() {
        assert_eq!(
            seconds_within(0, PROVIDER_TIMEOUT_SECS_RANGE),
            Duration::from_secs(1)
        );
        assert_eq!(
            seconds_within(900, PROVIDER_TIMEOUT_SECS_RANGE),
            Duration::from_secs(120)
        );
        assert_eq!(
            seconds_within(86_400, BREAKER_OPEN_SECS_RANGE),
            Duration::from_secs(3600)
        );
        assert_eq!(
            seconds_within(45, BREAKER_OPEN_SECS_RANGE),
            Duration::from_secs(45)
        );
    }
}
