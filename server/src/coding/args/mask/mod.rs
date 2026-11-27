//! Masking secrets in what a coding session sends out, before a copy leaves the server.
//!
//! Two kinds of secret are masked:
//! - **by name**: a field, flag or variable called `token`, `api_key`, `password`, …. Tool input is
//!   matched by whole words of the name (`nasiko_utils::redact::is_sensitive_name` matches name
//!   *parts*, `key` in `issue_key`, which is right for log lines but would hide ordinary tool
//!   arguments): `api_key`, `apiKey`, `API_KEY`, `token`, `password`, … are masked; `issue_key` and
//!   `monkey` are not.
//! - **by value**: text that looks like a credential wherever it appears ([`text`]): `sk-…` keys,
//!   `Authorization: Basic …`, `curl -u user:pass`, `scheme://user:pass@host`, provider tokens,
//!   JWTs and PEM private keys.
//!
//! `nasiko_utils::redact` is deliberately not used: its name-part matching (`code`, `state`, `key`,
//! `session`, `auth`) would mask `exit code=0` and `state=idle`, and it rewrites emails and URLs.
//!
//! Masking only ever makes an outbound *copy*. Nothing here is applied to what is written to the
//! workspace, to the approvals ledger, to a `base_hash` input, or to what the agent receives.
//! Every masker is idempotent (a masked text masks to itself), never adds or removes a line, and
//! is linear in its input.

mod command;
mod diff;
mod text;

use serde_json::Value;

use super::MASK;

pub(crate) use command::mask_title;
pub(super) use command::{mask_argv, mask_command};
pub(crate) use diff::mask_files;
pub(crate) use text::mask_text;

/// Words that make a name secret on their own.
const SECRET_WORDS: &[&str] = &[
    "token",
    "tokens",
    "secret",
    "secrets",
    "password",
    "passwd",
    "passphrase",
    "credential",
    "credentials",
    "cookie",
    "jwt",
    "apikey",
    "authorization",
    "bearer",
];
/// Secret words that more often count things in free text (`max_tokens=4096`) than name a value.
const COUNTING_WORDS: &[&str] = &["tokens", "secrets", "credentials"];
/// `<word> key` pairs that name a secret.
const KEY_PREFIXES: &[&str] = &[
    "api",
    "private",
    "access",
    "secret",
    "signing",
    "encryption",
];

/// Whether a field called `name` holds a secret.
pub(super) fn is_secret_name(name: &str) -> bool {
    names_a_secret(&words(name))
}

/// [`is_secret_name`] for a `NAME=value` found in free text, where `tokens`, `secrets` and
/// `credentials` alone are taken as counts, not values.
pub(super) fn is_secret_name_in_text(name: &str) -> bool {
    let words: Vec<String> = words(name)
        .into_iter()
        .filter(|w| !COUNTING_WORDS.contains(&w.as_str()))
        .collect();
    names_a_secret(&words)
}

fn names_a_secret(words: &[String]) -> bool {
    words.iter().any(|w| SECRET_WORDS.contains(&w.as_str()))
        || words
            .windows(2)
            .any(|p| p[1] == "key" && KEY_PREFIXES.contains(&p[0].as_str()))
}

/// `name` split into lowercase words at `_`, `-`, `.` and camelCase boundaries.
pub(super) fn words(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            push_word(&mut words, &mut cur);
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower {
            push_word(&mut words, &mut cur);
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        cur.push(c.to_ascii_lowercase());
    }
    push_word(&mut words, &mut cur);
    words
}

fn push_word(words: &mut Vec<String>, cur: &mut String) {
    if !cur.is_empty() {
        words.push(std::mem::take(cur));
    }
}

/// Mask every value under a secret name, at any depth, and note the name once.
fn mask_value(value: &mut Value, redacted: &mut Vec<String>) {
    match value {
        Value::Object(map) => {
            for (name, v) in map.iter_mut() {
                if is_secret_name(name) && !v.is_null() {
                    *v = Value::String(MASK.to_owned());
                    note(redacted, name);
                } else {
                    mask_value(v, redacted);
                }
            }
        }
        Value::Array(items) => items.iter_mut().for_each(|v| mask_value(v, redacted)),
        _ => {}
    }
}

/// Mask JSON by name ([`mask_value`]) and by value: every string in it goes through
/// [`mask_text`], and a string under `command` or `cmd` (or a list of them) through
/// [`mask_command`], since it is a shell command.
pub(crate) fn mask_json(value: &mut Value, redacted: &mut Vec<String>) {
    mask_value(value, redacted);
    mask_strings(value, redacted);
}

fn mask_strings(value: &mut Value, redacted: &mut Vec<String>) {
    match value {
        Value::String(s) => *s = mask_text(s),
        Value::Array(items) => items.iter_mut().for_each(|v| mask_strings(v, redacted)),
        Value::Object(map) => {
            for (name, v) in map.iter_mut() {
                if matches!(name.as_str(), "command" | "cmd") {
                    mask_shell(v, redacted);
                } else {
                    mask_strings(v, redacted);
                }
            }
        }
        _ => {}
    }
}

/// A shell command given as one string, or as an argument list.
fn mask_shell(value: &mut Value, redacted: &mut Vec<String>) {
    match value {
        Value::String(cmd) => *cmd = mask_command(cmd, redacted),
        Value::Array(items) if items.iter().all(Value::is_string) => {
            let argv = items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            *items = mask_argv(argv, redacted)
                .into_iter()
                .map(Value::String)
                .collect();
        }
        other => mask_strings(other, redacted),
    }
}

pub(super) fn note(redacted: &mut Vec<String>, name: &str) {
    if !redacted.iter().any(|n| n == name) {
        redacted.push(name.to_owned());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_are_whole_words_not_parts() {
        for name in [
            "token",
            "api_key",
            "apiKey",
            "API_KEY",
            "githubToken",
            "password",
            "client-secret",
            "Authorization",
        ] {
            assert!(is_secret_name(name), "{name} should be masked");
        }
        for name in [
            "issue_key",
            "monkey",
            "key",
            "tokenizer",
            "path",
            "keyboard",
        ] {
            assert!(!is_secret_name(name), "{name} should not be masked");
        }
    }

    #[test]
    fn in_text_a_plural_name_alone_is_a_count() {
        for name in ["token", "API_KEY", "client_secret", "db_password"] {
            assert!(is_secret_name_in_text(name), "{name} should be masked");
        }
        for name in ["tokens", "max_tokens", "secrets", "state", "issue_key"] {
            assert!(!is_secret_name_in_text(name), "{name} should stay");
        }
        assert!(is_secret_name("max_tokens"), "tool input still masks it");
    }

    #[test]
    fn nested_values_are_masked_and_named_once() {
        let mut v = serde_json::json!({
            "target": "staging",
            "token": "abc",
            "auth": {"password": "p", "user": "me"},
            "list": [{"token": "x"}],
            "api_key": null
        });
        let mut redacted = Vec::new();
        mask_value(&mut v, &mut redacted);
        assert_eq!(v["token"], MASK);
        assert_eq!(v["auth"]["password"], MASK);
        assert_eq!(v["auth"]["user"], "me");
        assert_eq!(v["list"][0]["token"], MASK);
        assert!(v["api_key"].is_null(), "an empty value hides nothing");
        redacted.sort();
        assert_eq!(redacted, ["password", "token"]);
    }

    #[test]
    fn mask_json_masks_by_name_and_by_value() {
        let key = "sk-proj-abcdefghijklmnopqrstuvwx";
        let mut v = serde_json::json!({
            "token": "plain",
            "note": format!("use {key} for it"),
            "rows": [{"header": "Authorization: Basic dXNlcjpwYXNzd29yZA=="}],
            "count": 3,
            "ok": true
        });
        let mut redacted = Vec::new();
        mask_json(&mut v, &mut redacted);
        assert_eq!(v["token"], MASK);
        assert_eq!(v["note"], "use •••• for it");
        assert_eq!(v["rows"][0]["header"], "Authorization: Basic ••••");
        assert_eq!(v["count"], 3);
        assert_eq!(v["ok"], true);
        assert_eq!(redacted, ["token"]);
    }

    #[test]
    fn command_keyed_strings_use_the_command_masker() {
        let mut v = serde_json::json!({
            "command": "curl -u admin:hunter2 https://x.test --token abc",
            "args": {"cmd": ["curl", "--user", "admin:hunter2", "https://x.test"]},
            "title": "Fix --token flag handling"
        });
        mask_json(&mut v, &mut Vec::new());
        assert_eq!(
            v["command"],
            "curl -u admin:•••• https://x.test --token ••••"
        );
        assert_eq!(
            v["args"]["cmd"],
            serde_json::json!(["curl", "--user", "admin:••••", "https://x.test"])
        );
        assert_eq!(
            v["title"], "Fix --token flag handling",
            "other strings are text, not commands"
        );
    }
}
