//! Content guardrails: PII/secrets detection and redaction on plain text.
//!
//! This crate knows nothing about any particular wire format — it scans and redacts/rejects
//! `String`s, not a chat request or a response. A caller with its own shape (an LLM gateway's
//! chat IR, an MCP tool call, anything else with text in it) collects the text it wants scanned
//! into a batch and hands it to [`ContentGuardrail::scan_texts`], then writes the (possibly
//! redacted) strings back wherever they came from. That split is what makes this crate reusable
//! outside the one call site it was built for (`nasiko-llm-router`'s `oss/llm-router/src/guardrail.rs`
//! is the adapter for that call site, not part of this crate).
//!
//! This crate wires [`NoGuardrail`], which never acts, so an unconfigured build is
//! byte-identical to one without this seam. A distribution that inspects content supplies a real
//! [`ContentGuardrail`] at its composition root — the same "OSS inert trait + EE real impl"
//! pattern used elsewhere in this codebase (`DelegationPolicy`, `SpendGate`, `SharedCallPayer`).

use async_trait::async_trait;

pub mod patterns;

/// What a matching rule does to the text it caught — shared by built-in rules
/// ([`patterns::BuiltinRuleOverride`]) and a caller's own custom-rule store, so there is one
/// definition of the three actions rather than several copies that could drift apart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RuleAction {
    Redact,
    Reject,
    Log,
}

impl RuleAction {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Redact => "redact",
            Self::Reject => "reject",
            Self::Log => "log",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "redact" => Some(Self::Redact),
            "reject" => Some(Self::Reject),
            "log" => Some(Self::Log),
            _ => None,
        }
    }
}

/// One rule that matched, and how many times, in a single scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardrailFinding {
    /// The rule that matched — a built-in name (see [`patterns::BUILTIN_RULES`]) or a custom
    /// rule's caller-given name.
    pub rule_name: String,
    pub match_count: usize,
}

/// What a scan did to the content it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardrailOutcome {
    /// Nothing matched, or the feature is off: the content is unchanged.
    Pass,
    /// At least one match was redacted in place; the content the caller holds already carries
    /// the redaction. Carries every finding, redacted or merely logged alongside it.
    Redacted(Vec<GuardrailFinding>),
    /// A rule configured to reject matched. The content may have been partially mutated before
    /// the reject was found; callers must discard it and never dispatch or return it.
    Rejected(String),
}

impl GuardrailOutcome {
    /// Merges the outcome of scanning one more batch into this one, for a caller that scans
    /// several independent pieces of content (several requests in a fan-out, say) and needs a
    /// single outcome back. A reject anywhere wins outright — the caller must discard everything,
    /// so which piece it came from no longer matters; otherwise redacted findings accumulate.
    pub fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Rejected(reason), _) | (_, Self::Rejected(reason)) => Self::Rejected(reason),
            (Self::Pass, Self::Pass) => Self::Pass,
            (Self::Pass, Self::Redacted(findings)) | (Self::Redacted(findings), Self::Pass) => {
                Self::Redacted(findings)
            }
            (Self::Redacted(mut findings), Self::Redacted(more)) => {
                findings.extend(more);
                Self::Redacted(findings)
            }
        }
    }
}

/// Inspects and redacts/rejects text content.
///
/// Every method has a do-nothing default so an implementation states only the half it actually
/// does — the default, [`NoGuardrail`], implements none of them and never acts.
#[async_trait]
pub trait ContentGuardrail: Send + Sync {
    /// Scans (and redacts in place, if configured) a caller-collected batch of text fragments
    /// from one request, reply, or whatever else the caller is scanning — as a single call, so a
    /// store-backed implementation (settings, rules) reads it once per batch, not once per
    /// fragment. This is the primitive; [`Self::scan_text`] is a convenience built on it.
    async fn scan_texts(&self, _texts: &mut Vec<String>) -> GuardrailOutcome {
        GuardrailOutcome::Pass
    }

    /// Scans (and redacts in place, if configured) exactly one piece of text. The default wraps
    /// it in a one-element batch through [`Self::scan_texts`]; an implementation with a cheaper
    /// single-item path may override this instead.
    async fn scan_text(&self, text: &mut String) -> GuardrailOutcome {
        let mut texts = vec![std::mem::take(text)];
        let outcome = self.scan_texts(&mut texts).await;
        *text = texts.pop().unwrap_or_default();
        outcome
    }

    /// Best-effort, log-only look at one piece of streamed text.
    ///
    /// Streaming content is not redacted or rejected in place: a match can straddle two chunks,
    /// and blocking mid-stream would mean buffering content already sent to the caller. This
    /// exists so a match is still recorded somewhere even though it cannot be acted on — a real
    /// implementation logs or counts a finding here; it never rewrites `text` or the stream.
    async fn scan_stream_chunk(&self, _text: &str) {}
}

/// The inert guardrail: inspects nothing, redacts nothing, rejects nothing.
pub struct NoGuardrail;

impl ContentGuardrail for NoGuardrail {}

#[cfg(test)]
mod tests {
    use super::*;

    fn finding(name: &str) -> GuardrailFinding {
        GuardrailFinding {
            rule_name: name.to_string(),
            match_count: 1,
        }
    }

    #[test]
    fn combine_pass_with_pass_stays_pass() {
        assert_eq!(
            GuardrailOutcome::Pass.combine(GuardrailOutcome::Pass),
            GuardrailOutcome::Pass
        );
    }

    #[test]
    fn combine_pass_with_redacted_keeps_the_findings() {
        let redacted = GuardrailOutcome::Redacted(vec![finding("pii_email")]);
        assert_eq!(
            GuardrailOutcome::Pass.combine(redacted.clone()),
            redacted.clone()
        );
        assert_eq!(redacted.clone().combine(GuardrailOutcome::Pass), redacted);
    }

    #[test]
    fn combine_two_redacted_concatenates_findings() {
        let first = GuardrailOutcome::Redacted(vec![finding("pii_email")]);
        let second = GuardrailOutcome::Redacted(vec![finding("pii_phone_number_in")]);
        assert_eq!(
            first.combine(second),
            GuardrailOutcome::Redacted(vec![finding("pii_email"), finding("pii_phone_number_in")])
        );
    }

    #[test]
    fn combine_reject_wins_over_pass_and_redacted() {
        let rejected = GuardrailOutcome::Rejected("secret_aws_access_key_id".to_string());
        assert_eq!(
            GuardrailOutcome::Pass.combine(rejected.clone()),
            rejected.clone()
        );
        assert_eq!(
            GuardrailOutcome::Redacted(vec![finding("pii_email")]).combine(rejected.clone()),
            rejected.clone()
        );
        assert_eq!(rejected.clone().combine(GuardrailOutcome::Pass), rejected);
    }

    struct Uppercase;

    #[async_trait]
    impl ContentGuardrail for Uppercase {
        async fn scan_texts(&self, texts: &mut Vec<String>) -> GuardrailOutcome {
            for text in texts.iter_mut() {
                *text = text.to_uppercase();
            }
            GuardrailOutcome::Pass
        }
    }

    #[tokio::test]
    async fn scan_text_default_wraps_scan_texts_for_a_single_fragment() {
        let mut text = "hello".to_string();
        Uppercase.scan_text(&mut text).await;
        assert_eq!(text, "HELLO");
    }

    #[tokio::test]
    async fn no_guardrail_never_acts() {
        let mut text = "jane@example.com".to_string();
        let outcome = NoGuardrail.scan_text(&mut text).await;
        assert_eq!(outcome, GuardrailOutcome::Pass);
        assert_eq!(text, "jane@example.com");
        NoGuardrail.scan_stream_chunk("jane@example.com").await;
    }
}
