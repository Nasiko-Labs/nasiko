//! Masking secrets in tool input, by field name, before a view leaves the server.
//!
//! `nasiko_utils::redact::is_sensitive_name` matches name *parts* (`key` in `issue_key`), which is
//! right for log lines but would hide ordinary tool arguments. Tool input is matched by whole
//! words of the name instead: `api_key`, `apiKey`, `API_KEY`, `token`, `password`, … are masked;
//! `issue_key` and `monkey` are not.

use serde_json::Value;

use super::MASK;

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
    let words = words(name);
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
pub(super) fn mask_value(value: &mut Value, redacted: &mut Vec<String>) {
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

/// A shell command with secrets masked: the value after a secret flag (`--token x`,
/// `--password=x`), a secret variable assignment (`API_KEY=x cmd`), and the word after `Bearer`.
pub(super) fn mask_command(cmd: &str, redacted: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(cmd.len());
    let mut mask_next: Option<String> = None;
    for piece in cmd.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        let space = &piece[word.len()..];
        if word.is_empty() {
            out.push_str(piece);
            continue;
        }
        if let Some(name) = mask_next.take() {
            note(redacted, &name);
            out.push_str(MASK);
            // Keep a closing quote, so the command still reads as quoted.
            out.push_str(&word[word.trim_end_matches(['\'', '"']).len()..]);
            out.push_str(space);
            continue;
        }
        out.push_str(&mask_word(word, redacted, &mut mask_next));
        out.push_str(space);
    }
    out
}

/// One word of a command; sets `mask_next` when the word is a flag whose value follows it.
fn mask_word(word: &str, redacted: &mut Vec<String>, mask_next: &mut Option<String>) -> String {
    if word.eq_ignore_ascii_case("bearer") {
        *mask_next = Some("authorization".to_owned());
        return word.to_owned();
    }
    let flag = word.strip_prefix("--").or_else(|| word.strip_prefix('-'));
    if let Some(flag) = flag {
        match flag.split_once('=') {
            Some((name, value)) if is_secret_name(name) && !value.is_empty() => {
                note(redacted, name);
                return format!("{}={MASK}", &word[..word.len() - value.len() - 1]);
            }
            None if is_secret_name(flag) => *mask_next = Some(flag.to_owned()),
            _ => {}
        }
        return word.to_owned();
    }
    if let Some((name, value)) = word.split_once('=')
        && is_secret_name(name)
        && !value.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        note(redacted, name);
        return format!("{name}={MASK}");
    }
    word.to_owned()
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
    fn command_secrets_are_masked() {
        let mut redacted = Vec::new();
        let cmd =
            "API_KEY=abc deploy --token xyz --password=p -H 'Authorization: Bearer t0k' --env prod";
        assert_eq!(
            mask_command(cmd, &mut redacted),
            "API_KEY=•••• deploy --token •••• --password=•••• -H 'Authorization: Bearer ••••' --env prod"
        );
        assert_eq!(redacted, ["API_KEY", "token", "password", "authorization"]);
    }
}
