//! Built-in regex rules for common PII and secret shapes.
//!
//! A data table, kept separate from the code that walks it, so a new pattern is one array entry
//! rather than a change to matching logic (the same idiom `nasiko-llm-router`'s own query
//! classifier uses for its request-category patterns).

use std::sync::LazyLock;

use regex::{Captures, Regex};

use super::{GuardrailFinding, RuleAction};

/// One compiled built-in rule: a stable name (used as [`GuardrailFinding::rule_name`] and in
/// logs, prefixed `pii_`/`secret_` so a reader can tell the two families apart without looking
/// anything up) plus the regex that detects it.
struct BuiltinRule {
    name: &'static str,
    pattern: Regex,
}

/// Built-in PII and secret patterns, compiled once.
///
/// These are deliberately conservative shape-matchers, not validators: an email-shaped string is
/// flagged whether or not its domain resolves, and a 16-digit sequence is flagged whether or not
/// it passes a Luhn check. False positives are an accepted v1 trade-off — redacting a non-PII
/// match costs a placeholder in the text; missing a real one costs a leak. A stricter check can
/// replace an entry here without touching [`scan_and_redact`].
///
/// Known v1 gap: the payment-card pattern matches only unbroken digit runs (a card number written
/// with spaces or dashes is not caught). Phone numbers and national ID numbers are covered per
/// country rather than generically — each is its own rule, named with the country it matches, so
/// adding another country is one more entry rather than a change to an existing one.
static BUILTIN_RULES: LazyLock<Vec<BuiltinRule>> = LazyLock::new(|| {
    let rule = |name: &'static str, pattern: &str| BuiltinRule {
        name,
        pattern: Regex::new(pattern).expect("built-in guardrail pattern must compile"),
    };
    vec![
        rule(
            "pii_email",
            r"(?i)\b[a-z0-9._%+-]+@[a-z0-9.-]+\.[a-z]{2,}\b",
        ),
        rule("pii_ssn", r"\b\d{3}-\d{2}-\d{4}\b"),
        // Requires a country code, parentheses, or a separator between groups — a bare 10-digit
        // run with none of those is left to `pii_phone_number_in`, since nothing distinguishes it
        // as US-shaped over Indian-shaped otherwise.
        rule(
            "pii_phone_number_us",
            r"(?:\+1[-. ]?\d{3}[-. ]?\d{3}[-. ]?\d{4}\b|\(\d{3}\)[-. ]?\d{3}[-. ]?\d{4}\b|\b\d{3}[-. ]\d{3}[-. ]\d{4}\b)",
        ),
        // Indian mobile numbers: 10 digits starting 6-9, optional +91/91 country code and an
        // optional separator between the code and the number.
        rule("pii_phone_number_in", r"\b(?:\+?91[-.\s]?)?[6-9]\d{9}\b"),
        // Aadhaar — India's 12-digit national ID, conventionally printed in groups of 4.
        rule("pii_aadhaar", r"\b\d{4}[-\s]?\d{4}[-\s]?\d{4}\b"),
        // PAN — India's 10-character tax ID: 5 letters, 4 digits, 1 letter, fixed positions.
        rule("pii_pan_in", r"\b[A-Z]{5}[0-9]{4}[A-Z]\b"),
        // Visa / Mastercard / Amex / Discover number shapes, unbroken digits only.
        rule(
            "pii_credit_card",
            r"\b(?:4[0-9]{12}(?:[0-9]{3})?|5[1-5][0-9]{14}|3[47][0-9]{13}|6(?:011|5[0-9]{2})[0-9]{12})\b",
        ),
        rule("secret_openai_api_key", r"\bsk-[A-Za-z0-9]{20,}\b"),
        rule("secret_github_token", r"\bgh[pousr]_[A-Za-z0-9]{36,}\b"),
        rule("secret_aws_access_key_id", r"\bAKIA[0-9A-Z]{16}\b"),
    ]
});

/// Every built-in rule's stable name, for validating a per-rule override's target (a caller
/// cannot name an override that isn't one of these) and for seeding a built-in-rule store at
/// migration time.
pub fn builtin_rule_names() -> impl Iterator<Item = &'static str> {
    BUILTIN_RULES.iter().map(|r| r.name)
}

/// A caller-configured override for one built-in rule: whether it runs at all, and what it does
/// when it matches. Absent from the list a caller passes in (an unrecognized name, or simply not
/// included) means "run it, and redact" — the behavior before this override existed, and the
/// safe fallback when the store backing it can't be read.
pub struct BuiltinRuleOverride {
    pub name: String,
    pub enabled: bool,
    pub action: RuleAction,
}

fn lookup(overrides: &[BuiltinRuleOverride], name: &str) -> (bool, RuleAction) {
    overrides
        .iter()
        .find(|o| o.name == name)
        .map(|o| (o.enabled, o.action))
        .unwrap_or((true, RuleAction::Redact))
}

/// Scans `text` against every built-in rule whose override (if any) leaves it enabled, applying
/// each one's configured action: `redact` rewrites the match in place with
/// `[REDACTED:<rule name>]`, `reject` sets (but does not stop the scan for) the returned reason,
/// and `log` only contributes a finding. Returns one [`GuardrailFinding`] per rule that matched
/// at least once, with its match count from before any redaction, plus the first reject reason
/// found, if any.
pub fn scan_and_apply(
    text: &mut String,
    overrides: &[BuiltinRuleOverride],
) -> (Vec<GuardrailFinding>, Option<String>) {
    let mut findings = Vec::new();
    let mut rejected = None;
    for rule in BUILTIN_RULES.iter() {
        let (enabled, action) = lookup(overrides, rule.name);
        if !enabled {
            continue;
        }
        let match_count = rule.pattern.find_iter(text).count();
        if match_count == 0 {
            continue;
        }
        findings.push(GuardrailFinding {
            rule_name: rule.name.to_string(),
            match_count,
        });
        match action {
            RuleAction::Reject => {
                rejected.get_or_insert_with(|| {
                    format!(
                        "content guardrail rule '{}' refused this request",
                        rule.name
                    )
                });
            }
            RuleAction::Redact => {
                *text = rule
                    .pattern
                    .replace_all(text, |_: &Captures| format!("[REDACTED:{}]", rule.name))
                    .into_owned();
            }
            RuleAction::Log => {}
        }
    }
    (findings, rejected)
}

/// Scans `text` against every built-in rule and redacts each match in place. Equivalent to
/// [`scan_and_apply`] with no overrides — every rule enabled, redacting — kept as the simple
/// entry point for callers (and tests) that have no per-rule configuration to apply.
pub fn scan_and_redact(text: &mut String) -> Vec<GuardrailFinding> {
    scan_and_apply(text, &[]).0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_email_is_detected_and_redacted() {
        let mut text = "reach me at jane.doe@example.com for details".to_string();
        let findings = scan_and_redact(&mut text);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].rule_name, "pii_email");
        assert_eq!(findings[0].match_count, 1);
        assert!(!text.contains("jane.doe@example.com"));
        assert!(text.contains("[REDACTED:pii_email]"));
    }

    #[test]
    fn an_ssn_is_detected_and_redacted() {
        let mut text = "SSN: 123-45-6789".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(findings.iter().any(|f| f.rule_name == "pii_ssn"));
        assert!(!text.contains("123-45-6789"));
    }

    #[test]
    fn a_us_phone_number_is_detected() {
        let mut text = "call me at (415) 555-0132".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_name == "pii_phone_number_us")
        );
    }

    #[test]
    fn an_indian_phone_number_is_detected() {
        let mut text = "call me at +91 9876543210".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_name == "pii_phone_number_in")
        );
        assert!(!text.contains("9876543210"));
    }

    #[test]
    fn an_aadhaar_number_is_detected() {
        let mut text = "Aadhaar: 2345 6789 0123".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(findings.iter().any(|f| f.rule_name == "pii_aadhaar"));
        assert!(!text.contains("2345 6789 0123"));
    }

    #[test]
    fn a_pan_number_is_detected() {
        let mut text = "PAN: ABCDE1234F on file".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(findings.iter().any(|f| f.rule_name == "pii_pan_in"));
        assert!(!text.contains("ABCDE1234F"));
    }

    #[test]
    fn a_visa_shaped_number_is_detected() {
        let mut text = "card 4111111111111111 on file".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(findings.iter().any(|f| f.rule_name == "pii_credit_card"));
        assert!(!text.contains("4111111111111111"));
    }

    #[test]
    fn an_openai_shaped_key_is_detected() {
        let mut text = format!("key: sk-{}", "a".repeat(20));
        let findings = scan_and_redact(&mut text);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_name == "secret_openai_api_key")
        );
    }

    #[test]
    fn a_github_token_is_detected() {
        let mut text = format!("token ghp_{}", "a".repeat(36));
        let findings = scan_and_redact(&mut text);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_name == "secret_github_token")
        );
    }

    #[test]
    fn an_aws_access_key_is_detected() {
        let mut text = format!("AKIA{} in the log", "Q".repeat(16));
        let findings = scan_and_redact(&mut text);
        assert!(
            findings
                .iter()
                .any(|f| f.rule_name == "secret_aws_access_key_id")
        );
    }

    #[test]
    fn ordinary_prose_matches_nothing() {
        let mut text = "Please summarize the quarterly report by Friday.".to_string();
        let findings = scan_and_redact(&mut text);
        assert!(findings.is_empty(), "{findings:?}");
        assert_eq!(text, "Please summarize the quarterly report by Friday.");
    }

    #[test]
    fn multiple_matches_of_the_same_rule_are_counted_once_per_rule() {
        let mut text = "a@b.com and c@d.com".to_string();
        let findings = scan_and_redact(&mut text);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].match_count, 2);
    }

    #[test]
    fn a_disabled_builtin_rule_is_skipped() {
        let mut text = "reach me at jane.doe@example.com".to_string();
        let overrides = [BuiltinRuleOverride {
            name: "pii_email".to_string(),
            enabled: false,
            action: RuleAction::Redact,
        }];
        let (findings, rejected) = scan_and_apply(&mut text, &overrides);
        assert!(findings.is_empty());
        assert!(rejected.is_none());
        assert!(text.contains("jane.doe@example.com"));
    }

    #[test]
    fn a_builtin_rule_set_to_reject_sets_the_reason_but_keeps_scanning() {
        let mut text = "SSN 123-45-6789 and email jane@example.com".to_string();
        let overrides = [BuiltinRuleOverride {
            name: "pii_ssn".to_string(),
            enabled: true,
            action: RuleAction::Reject,
        }];
        let (findings, rejected) = scan_and_apply(&mut text, &overrides);
        assert_eq!(
            rejected.as_deref(),
            Some("content guardrail rule 'pii_ssn' refused this request")
        );
        assert!(findings.iter().any(|f| f.rule_name == "pii_email"));
        // The reject rule's own match is still reported, just not redacted.
        assert!(text.contains("123-45-6789"));
        assert!(!text.contains("jane@example.com"));
    }

    #[test]
    fn a_builtin_rule_set_to_log_only_records_a_finding_without_changing_the_text() {
        let mut text = "reach me at jane.doe@example.com".to_string();
        let overrides = [BuiltinRuleOverride {
            name: "pii_email".to_string(),
            enabled: true,
            action: RuleAction::Log,
        }];
        let (findings, rejected) = scan_and_apply(&mut text, &overrides);
        assert!(rejected.is_none());
        assert!(findings.iter().any(|f| f.rule_name == "pii_email"));
        assert_eq!(text, "reach me at jane.doe@example.com");
    }

    #[test]
    fn an_unrecognized_override_name_has_no_effect() {
        let mut text = "reach me at jane.doe@example.com".to_string();
        let overrides = [BuiltinRuleOverride {
            name: "not_a_real_rule".to_string(),
            enabled: false,
            action: RuleAction::Log,
        }];
        let (findings, _) = scan_and_apply(&mut text, &overrides);
        assert!(findings.iter().any(|f| f.rule_name == "pii_email"));
        assert!(!text.contains("jane.doe@example.com"));
    }

    #[test]
    fn builtin_rule_names_lists_every_rule() {
        let names: Vec<_> = builtin_rule_names().collect();
        assert_eq!(names.len(), 10);
        assert!(names.contains(&"pii_email"));
        assert!(names.contains(&"secret_aws_access_key_id"));
    }
}
