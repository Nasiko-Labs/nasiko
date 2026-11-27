//! Secrets recognized by their value, in free text: tool output, terminal output, file text and
//! diff lines.
//!
//! [`mask_text`] works a line at a time and never adds or removes a line, so a caller that counts
//! lines (a diff's hunks, a terminal's `stderr_lines`) still can. Every rule finds the byte ranges
//! of the secret in the *original* line and all of them are replaced at once by [`MASK`], so no
//! rule sees another's output and a masked text masks to itself. The rules are hand-written
//! scanners, linear in the line, and match only ASCII, so a range never splits a character.
//!
//! The rules (see each function): provider keys (`sk-…`, `ghp_…`, `AKIA…`, JWTs), the credential in
//! an `Authorization: Basic|Bearer` header and a bare `Basic <base64>`, the password in
//! `scheme://user:pass@host`, a secret-named `NAME=value`, `curl -u user:pass`, and PEM private keys
//! (a state machine over lines, [`LineMasker`]).

use std::ops::Range;

use super::{MASK, is_secret_name_in_text};

/// `text` with the secrets it holds masked, line for line.
pub(crate) fn mask_text(text: &str) -> String {
    let mut masker = LineMasker::default();
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive('\n') {
        let (body, newline) = match piece.strip_suffix('\n') {
            Some(body) => (body, "\n"),
            None => (piece, ""),
        };
        let (body, carriage_return) = match body.strip_suffix('\r') {
            Some(body) => (body, "\r"),
            None => (body, ""),
        };
        out.push_str(&masker.line(body));
        out.push_str(carriage_return);
        out.push_str(newline);
    }
    out
}

/// Masks text one line at a time, remembering whether it is inside a PEM private key, whose body
/// lines carry no marker of their own. One masker per run of consecutive lines.
#[derive(Debug, Default)]
pub(super) struct LineMasker {
    in_pem_block: bool,
}

impl LineMasker {
    /// `line` (without its line ending) with secrets masked.
    pub(super) fn line(&mut self, line: &str) -> String {
        if self.in_pem_block {
            return self.inside_pem_block(line);
        }
        if let Some(marker) = pem_marker(line) {
            let rest = &line[marker.end..];
            if rest.trim().is_empty() {
                self.in_pem_block = true;
                return pem_line(line, marker, "");
            }
            if rest.starts_with("\\n") || rest.starts_with("\\r") {
                return pem_line(line, marker, rest);
            }
        }
        mask_plain(line)
    }

    fn inside_pem_block(&mut self, line: &str) -> String {
        match line.find(PEM_END) {
            Some(end) => {
                self.in_pem_block = false;
                format!(
                    "{}{}",
                    mask_pem_body(&line[..end]),
                    mask_plain(&line[end..])
                )
            }
            None => mask_pem_body(line),
        }
    }
}

const PEM_END: &str = "-----END";
const PEM_BEGIN: &str = "-----BEGIN ";
const PEM_KEY: &str = "PRIVATE KEY-----";

/// Where a `-----BEGIN … PRIVATE KEY-----` marker sits in `line`.
fn pem_marker(line: &str) -> Option<Range<usize>> {
    let start = line.find(PEM_BEGIN)?;
    let key = line[start..].find(PEM_KEY)?;
    Some(start..start + key + PEM_KEY.len())
}

/// A line with a PEM begin marker: the marker stays, and what follows it up to an end marker (a
/// key written on one line with `\n` escapes) is masked.
fn pem_line(line: &str, marker: Range<usize>, rest: &str) -> String {
    let (body, tail) = rest.split_at(rest.find(PEM_END).unwrap_or(rest.len()));
    format!(
        "{}{}{}{}",
        mask_plain(&line[..marker.start]),
        &line[marker],
        mask_pem_body(body),
        mask_plain(tail)
    )
}

/// A key's body replaced by the mask; blank stays blank.
fn mask_pem_body(body: &str) -> String {
    if body.trim().is_empty() {
        body.to_owned()
    } else {
        MASK.to_owned()
    }
}

/// `line` with every secret the value rules find masked.
fn mask_plain(line: &str) -> String {
    let lower = line.to_ascii_lowercase();
    let mut ranges = Vec::new();
    token_ranges(line, &mut ranges);
    header_ranges(line, &lower, &mut ranges);
    basic_ranges(line, &lower, &mut ranges);
    url_ranges(line, &mut ranges);
    assignment_ranges(line, &mut ranges);
    http_user_ranges(line, &mut ranges);
    replace(line, ranges)
}

/// `line` with each range (overlaps merged) replaced by one mask.
fn replace(line: &str, mut ranges: Vec<Range<usize>>) -> String {
    ranges.retain(|r| r.start < r.end);
    if ranges.is_empty() {
        return line.to_owned();
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut out = String::with_capacity(line.len());
    let mut at = 0;
    for range in ranges {
        if range.start >= at {
            out.push_str(&line[at..range.start]);
            out.push_str(MASK);
        }
        at = at.max(range.end);
    }
    out.push_str(&line[at..]);
    out
}

// ---------------------------------------------------------------------------------------------
// Provider keys

/// A key with a fixed prefix: the prefix, then at least `min_tail` characters of `tail`
/// (`exact`: exactly that many).
struct KeyShape {
    prefix: &'static str,
    min_tail: usize,
    exact: bool,
    tail: fn(u8) -> bool,
}

const fn key(prefix: &'static str, min_tail: usize, tail: fn(u8) -> bool) -> KeyShape {
    KeyShape {
        prefix,
        min_tail,
        exact: false,
        tail,
    }
}

fn alnum(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}
fn alnum_dash_underscore(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'-' || b == b'_'
}
fn alnum_underscore(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn upper_digit(b: u8) -> bool {
    b.is_ascii_uppercase() || b.is_ascii_digit()
}

/// `sk-…` covers OpenAI's `sk-`, `sk-proj-` and Anthropic's `sk-ant-`: their tails hold `-` and `_`.
/// `ngt_` is Nasiko's own gateway credential (`ngt_` and 64 hex).
const KEYS: &[KeyShape] = &[
    key("sk-", 20, alnum_dash_underscore),
    key("ghp_", 30, alnum),
    key("gho_", 30, alnum),
    key("ghu_", 30, alnum),
    key("ghs_", 30, alnum),
    key("ghr_", 30, alnum),
    key("github_pat_", 40, alnum_underscore),
    key("xoxa-", 10, alnum_dash_underscore),
    key("xoxb-", 10, alnum_dash_underscore),
    key("xoxp-", 10, alnum_dash_underscore),
    key("xoxr-", 10, alnum_dash_underscore),
    key("xoxs-", 10, alnum_dash_underscore),
    KeyShape {
        prefix: "AKIA",
        min_tail: 16,
        exact: true,
        tail: upper_digit,
    },
    key("AIza", 35, alnum_dash_underscore),
    key("ngt_", 20, alnum),
];

/// The ranges of provider keys and JWTs. A key starts a word: the character before it is not
/// alphanumeric, so `task-list-item-with-a-long-name` (which holds `sk-`) is not a key.
fn token_ranges(line: &str, out: &mut Vec<Range<usize>>) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if matches!(bytes[i], b's' | b'g' | b'x' | b'A' | b'n' | b'e')
            && starts_word(line, i)
            && let Some(end) = key_end(&line[i..]).or_else(|| jwt_end(&line[i..]))
        {
            out.push(i..i + end);
            i += end;
            continue;
        }
        i += 1;
    }
}

/// Whether a word can start at byte `i` of `line`: it is a character boundary and the character
/// before is not alphanumeric.
fn starts_word(line: &str, i: usize) -> bool {
    line.is_char_boundary(i)
        && line[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric())
}

/// The length of the key `rest` starts with, if it starts with one.
fn key_end(rest: &str) -> Option<usize> {
    KEYS.iter().find_map(|shape| {
        let tail = rest.strip_prefix(shape.prefix)?;
        let run = tail.bytes().take_while(|b| (shape.tail)(*b)).count();
        let long_enough = if shape.exact {
            run == shape.min_tail
        } else {
            run >= shape.min_tail
        };
        long_enough.then_some(shape.prefix.len() + run)
    })
}

/// The length of the JWT `rest` starts with: `eyJ…` header, payload and signature, dot-separated.
fn jwt_end(rest: &str) -> Option<usize> {
    let segment = |s: &str| {
        s.bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'-' || *b == b'_')
            .count()
    };
    if !rest.starts_with("eyJ") {
        return None;
    }
    let first = segment(rest);
    let after_first = rest[first..].strip_prefix('.')?;
    let second = segment(after_first);
    let after_second = after_first[second..].strip_prefix('.')?;
    let third = segment(after_second);
    (first >= 10 && second > 0 && third > 0).then_some(first + 1 + second + 1 + third)
}

// ---------------------------------------------------------------------------------------------
// Credentials in headers and URLs

/// The credential after `Authorization: Basic|Bearer` (or `Proxy-Authorization`, `=` for `:`, a
/// quoted JSON key), whatever its length: the header names it.
fn header_ranges(line: &str, lower: &str, out: &mut Vec<Range<usize>>) {
    for (at, name) in lower.match_indices("authorization") {
        let sep = skip(line, at + name.len(), b" \t'\"");
        if !matches!(line.as_bytes().get(sep), Some(b':' | b'=')) {
            continue;
        }
        let scheme_at = skip(line, sep + 1, b" \t'\"");
        let Some(scheme) = ["basic", "bearer"]
            .into_iter()
            .find(|s| lower[scheme_at..].starts_with(s))
        else {
            continue;
        };
        let after_scheme = scheme_at + scheme.len();
        let start = skip(line, after_scheme, b" \t");
        if start > after_scheme {
            out.push(start..start + credential_len(&line[start..]));
        }
    }
}

/// The index of the first byte at or after `from` that is not in `set`.
fn skip(line: &str, from: usize, set: &[u8]) -> usize {
    let skipped = line.as_bytes()[from..]
        .iter()
        .take_while(|b| set.contains(b))
        .count();
    from + skipped
}

/// The length of the credential at the start of `rest`: up to a space, quote, `,`, `;` or `\`.
fn credential_len(rest: &str) -> usize {
    rest.find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | ';' | '\\'))
        .unwrap_or(rest.len())
}

/// A bare `Basic <base64>`: at least 16 base64 characters that are not all lowercase letters, so
/// `Basic usage` and `Basic internationalization` stay, and a word followed by more word does not
/// count.
fn basic_ranges(line: &str, lower: &str, out: &mut Vec<Range<usize>>) {
    for (at, word) in lower.match_indices("basic") {
        if !starts_word(line, at) {
            continue;
        }
        let spaces = line[at + word.len()..]
            .bytes()
            .take_while(|b| *b == b' ')
            .count();
        if spaces == 0 {
            continue;
        }
        let start = at + word.len() + spaces;
        let rest = &line[start..];
        let run = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/'))
            .count();
        let padding = rest[run..]
            .bytes()
            .take_while(|b| *b == b'=')
            .count()
            .min(2);
        let credential = &rest[..run];
        let not_a_word = credential.bytes().any(|b| !b.is_ascii_lowercase());
        let ends_cleanly = rest[run + padding..].chars().next().is_none_or(|c| {
            c.is_whitespace() || matches!(c, '\'' | '"' | '`' | ',' | ';' | ')' | ']' | '}' | '>')
        });
        if run >= 16 && not_a_word && ends_cleanly {
            out.push(start..start + run + padding);
        }
    }
}

/// The password of `scheme://user:password@host`. The authority ends at a `/`, `?`, `#`, space,
/// quote, bracket or `\`, so `http://localhost:8080/x@y` and `ssh://git@github.com/o/r` hold none.
fn url_ranges(line: &str, out: &mut Vec<Range<usize>>) {
    for (at, _) in line.match_indices("://") {
        if !line[..at].ends_with(|c: char| c.is_ascii_alphabetic()) {
            continue;
        }
        let start = at + 3;
        let authority = &line[start..];
        let end = authority
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        '/' | '?' | '#' | '\'' | '"' | '`' | '<' | '>' | ')' | ']' | '}' | '\\'
                    )
            })
            .unwrap_or(authority.len());
        let authority = &authority[..end];
        let Some(at_sign) = authority.rfind('@') else {
            continue;
        };
        let userinfo = &authority[..at_sign];
        if let Some(colon) = userinfo.find(':') {
            let password = start + colon + 1..start + at_sign;
            if password.start < password.end && &line[password.clone()] != MASK {
                out.push(password);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Assignments and `-u`

/// The value of a secret-named `NAME=value`: to the closing quote when quoted, else to a space,
/// `&`, `;` or quote. A value starting `$` is a variable, not a secret; `==` is a comparison; and
/// `authorization=Basic <credential>` names a scheme, whose credential [`header_ranges`] masks.
fn assignment_ranges(line: &str, out: &mut Vec<Range<usize>>) {
    let bytes = line.as_bytes();
    for (eq, _) in line.match_indices('=') {
        let before = eq.checked_sub(1).map(|i| bytes[i]);
        if bytes.get(eq + 1) == Some(&b'=') || matches!(before, Some(b'=' | b'!' | b'<' | b'>')) {
            continue;
        }
        let name_len = line[..eq]
            .bytes()
            .rev()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            .count();
        if !is_secret_name_in_text(&line[eq - name_len..eq]) {
            continue;
        }
        let value = &line[eq + 1..];
        let (offset, len) = match value.chars().next() {
            Some(quote @ ('"' | '\'')) => (1, value[1..].find(quote).unwrap_or(value.len() - 1)),
            _ => (
                0,
                value
                    .find(|c: char| c.is_whitespace() || matches!(c, '&' | ';' | '"' | '\''))
                    .unwrap_or(value.len()),
            ),
        };
        let range = eq + 1 + offset..eq + 1 + offset + len;
        let text = &line[range.clone()];
        let scheme = text.eq_ignore_ascii_case("basic") || text.eq_ignore_ascii_case("bearer");
        if !text.starts_with('$') && text != MASK && !scheme {
            out.push(range);
        }
    }
}

/// The commands whose `-u user:password` is a login.
const HTTP_CLIENTS: &[&str] = &["curl", "wget", "http", "https", "xh", "httpie"];

/// Whether `word` runs an HTTP client: its name, ignoring directories, quotes and the shell
/// punctuation a command can sit in (`$(curl`, `` `curl ``).
pub(super) fn is_http_client(word: &str) -> bool {
    let word = word.trim_matches(['\'', '"', '`', '(', ')', '$', '{', '}', ';', '&', '|']);
    HTTP_CLIENTS.contains(&word.rsplit('/').next().unwrap_or(word))
}

/// Where the password of a `user:password` argument sits in `value`; `None` when there is nothing
/// to mask: no colon, no password, a variable (`$PASS`), or a password already masked. Quotes
/// around the argument are not part of it.
fn password_range(value: &str) -> Option<Range<usize>> {
    let lead = value.len() - value.trim_start_matches(['\'', '"']).len();
    let end = value.trim_end_matches(['\'', '"']).len();
    let colon = value.get(lead..end)?.find(':')?;
    let password = lead + colon + 1..end;
    let text = &value[password.clone()];
    (!text.is_empty() && !text.starts_with('$') && text != MASK).then_some(password)
}

/// `user:password` with the password masked, quotes kept; `None` when [`password_range`] finds none.
pub(super) fn mask_user_pair(value: &str) -> Option<String> {
    let password = password_range(value)?;
    Some(format!(
        "{}{MASK}{}",
        &value[..password.start],
        &value[password.end..]
    ))
}

/// `-u user:password`, `--user user:password` and `--user=user:password` on a line that runs an
/// HTTP client. `docker run -u 1000:1000`, `git push -u origin main` and `sort -u` run none.
fn http_user_ranges(line: &str, out: &mut Vec<Range<usize>>) {
    let words = words_with_offsets(line);
    if !words.iter().any(|(_, w)| is_http_client(w)) {
        return;
    }
    for (k, (start, word)) in words.iter().enumerate() {
        let value = match *word {
            "-u" | "--user" => words.get(k + 1).copied(),
            _ => word
                .strip_prefix("--user=")
                .map(|v| (start + word.len() - v.len(), v)),
        };
        if let Some((at, value)) = value
            && let Some(password) = password_range(value)
        {
            out.push(at + password.start..at + password.end);
        }
    }
}

/// The whitespace-separated words of `line`, each with its byte offset.
fn words_with_offsets(line: &str) -> Vec<(usize, &str)> {
    let mut words = Vec::new();
    let mut start = None;
    for (i, c) in line.char_indices() {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                words.push((s, &line[s..i]));
                start = None;
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        words.push((s, &line[s..]));
    }
    words
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx";

    // Key-shaped fixtures are assembled from pieces, so that no source file holds text the
    // repository's credential scan would take for a real key.
    fn begin(kind: &str) -> String {
        format!("-----BEGIN {kind}PRIVATE KEY-----")
    }
    fn end(kind: &str) -> String {
        format!("-----END {kind}PRIVATE KEY-----")
    }

    #[test]
    fn sk_keys_are_masked_in_all_three_shapes() {
        for key in [
            "sk-abcdefghijklmnopqrstuvwxyz0123456789",
            "sk-proj-AbCdEfGhIjKlMnOpQrStUvWx_yz-0123",
            "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz",
        ] {
            assert_eq!(mask_text(&format!("OPENAI={key}")), "OPENAI=••••", "{key}");
            assert_eq!(mask_text(&format!("use {key}.")), "use ••••.", "{key}");
            assert_eq!(mask_text(&format!("(\"{key}\")")), "(\"••••\")", "{key}");
        }
    }

    #[test]
    fn a_word_ending_in_sk_is_not_a_key() {
        for text in [
            "task-list-item-with-a-long-name",
            "the disk-usage-statistics-report-for-2026",
            "sk-abc",
            "sk-short-key",
            "risk-assessment-framework-document",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn basic_credentials_are_masked_in_headers_and_bare() {
        let b64 = "dXNlcjpwYXNzd29yZDEyMzQ=";
        assert_eq!(
            mask_text(&format!("Authorization: Basic {b64}")),
            "Authorization: Basic ••••"
        );
        assert_eq!(
            mask_text(&format!("authorization=basic {b64}")),
            "authorization=basic ••••"
        );
        assert_eq!(
            mask_text(&format!("-H 'Proxy-Authorization: Basic {b64}'")),
            "-H 'Proxy-Authorization: Basic ••••'"
        );
        assert_eq!(
            mask_text(&format!("sent Basic {b64} to the proxy")),
            "sent Basic •••• to the proxy"
        );
        assert_eq!(
            mask_text("Authorization: Basic abc"),
            "Authorization: Basic ••••"
        );
    }

    #[test]
    fn basic_prose_is_untouched() {
        for text in [
            "Basic usage",
            "Basic internationalization of the app",
            "basic authentication-required-header",
            "Authorization: none",
            "Basic",
            "Basic AuthenticationRequired-Header",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn bearer_in_header_contexts_is_masked() {
        assert_eq!(
            mask_text("Authorization: Bearer abc.def-ghi"),
            "Authorization: Bearer ••••"
        );
        assert_eq!(
            mask_text("{\"Authorization\":\"Bearer t0ken\"}"),
            "{\"Authorization\":\"Bearer ••••\"}"
        );
        assert_eq!(
            mask_text("the bearer of the token"),
            "the bearer of the token"
        );
    }

    #[test]
    fn url_passwords_are_masked_and_the_user_kept() {
        assert_eq!(
            mask_text("git clone https://admin:hunter2@example.com/org/repo.git"),
            "git clone https://admin:••••@example.com/org/repo.git"
        );
        assert_eq!(
            mask_text("postgres://app:p%40ss@db:5432/app?sslmode=disable"),
            "postgres://app:••••@db:5432/app?sslmode=disable"
        );
    }

    #[test]
    fn urls_without_credentials_are_untouched() {
        for text in [
            "https://example.com/path?x=1",
            "http://localhost:8080/x@y",
            "ssh://git@github.com/org/repo.git",
            "see https://example.com:8443/a and mail me@example.com",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn provider_tokens_are_masked() {
        let hex64 = "0123456789abcdef".repeat(4);
        for secret in [
            ["ghp", "_0123456789abcdefghijklmnopqrstuvwxyz"].concat(),
            [
                "github",
                "_pat_11ABCDEFG0123456789_abcdefghijklmnopqrstuvwxyz",
            ]
            .concat(),
            ["xox", "b-1234567890-abcdefghij"].concat(),
            ["AK", "IAIOSFODNN7EXAMPLE"].concat(),
            ["AI", "zaSyA-0123456789abcdefghijklmnopqrstuv"].concat(),
            format!("ngt_{hex64}"),
        ] {
            assert_eq!(
                mask_text(&format!("token is {secret} ok")),
                "token is •••• ok"
            );
        }
    }

    #[test]
    fn lookalikes_are_untouched() {
        let sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let long_aws = ["AK", "IAIOSFODNN7EXAMPLE12"].concat();
        for text in [
            sha256,
            "AKIAIOSFODNN7",
            long_aws.as_str(),
            "ghp_short",
            "xoxb-1",
            "a.b.c",
            "eyJ.a.b",
            "my_ngt_value",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn a_jwt_is_masked() {
        let jwt = "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(mask_text(&format!("jwt {jwt}\n")), "jwt ••••\n");
    }

    #[test]
    fn a_pem_block_is_masked_per_line_and_keeps_its_line_count() {
        let (begin, end) = (begin("RSA "), end("RSA "));
        let pem = format!("before\n{begin}\nMIIEowIBAAKCAQEA\n\nxyz123==\n{end}\nafter\n");
        let masked = mask_text(&pem);
        assert_eq!(
            masked,
            format!("before\n{begin}\n••••\n\n••••\n{end}\nafter\n")
        );
        assert_eq!(masked.matches('\n').count(), pem.matches('\n').count());
    }

    #[test]
    fn a_pem_key_written_on_one_line_is_masked_and_a_mention_is_not() {
        let (begin, end) = (begin(""), end(""));
        assert_eq!(
            mask_text(&format!(
                "{{\"k\":\"{begin}\\nMIIEvQIBADANBg\\n{end}\\n\"}}"
            )),
            format!("{{\"k\":\"{begin}••••{end}\\n\"}}")
        );
        let mention = format!("if line == \"{begin}\" {{\nnext line\n");
        assert_eq!(mask_text(&mention), mention);
    }

    #[test]
    fn secret_named_assignments_are_masked_in_text() {
        assert_eq!(mask_text("DB_PASSWORD=hunter2"), "DB_PASSWORD=••••");
        assert_eq!(
            mask_text("API_KEY=\"two words\" next"),
            "API_KEY=\"••••\" next"
        );
        assert_eq!(
            mask_text("GET /x?api_key=abc&page=2"),
            "GET /x?api_key=••••&page=2"
        );
        assert_eq!(mask_text("--token=abc run"), "--token=•••• run");
        assert_eq!(mask_text("API_KEY=$FROM_ENV"), "API_KEY=$FROM_ENV");
    }

    #[test]
    fn state_exit_code_issue_key_and_token_counts_stay() {
        for text in [
            "state=idle",
            "exit code=0",
            "issue_key=ABC-1",
            "max_tokens=4096",
            "tokens=12",
            "if token == other",
            "key=value",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn http_user_passwords_are_masked_on_a_client_line_only() {
        assert_eq!(
            mask_text("+ curl -u admin:hunter2 https://x.test"),
            "+ curl -u admin:•••• https://x.test"
        );
        assert_eq!(
            mask_text("wget --user=bob:pw --no-check-certificate url"),
            "wget --user=bob:•••• --no-check-certificate url"
        );
        for text in [
            "docker run -u 1000:1000 img",
            "git push -u origin main",
            "sort -u file",
            "curl -u root https://x.test",
        ] {
            assert_eq!(mask_text(text), text);
        }
    }

    #[test]
    fn masking_is_idempotent() {
        let samples = [
            format!("OPENAI_API_KEY={KEY} Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ="),
            "curl -u admin:hunter2 https://u:p@h.test/x?token=abc".to_owned(),
            format!("{}\nAAA\n{}", begin(""), end("")),
            "plain text, nothing to hide".to_owned(),
            format!(
                "{} and eyJhbGciOiJIUzI1NiJ9.e30.abc_def",
                ["AK", "IAIOSFODNN7EXAMPLE"].concat()
            ),
        ];
        for sample in samples {
            let once = mask_text(&sample);
            assert_eq!(mask_text(&once), once, "{sample}");
        }
    }

    #[test]
    fn masking_never_changes_the_line_count() {
        let (begin, end) = (begin(""), end(""));
        let text = format!("a\n{KEY}\n\n{begin}\nAAA\nBBB\n{end}\r\nAPI_KEY=x\n\nend");
        let masked = mask_text(&text);
        assert_eq!(masked.matches('\n').count(), text.matches('\n').count());
        assert_eq!(masked.lines().count(), text.lines().count());
    }

    #[test]
    fn non_ascii_neighbours_do_not_panic() {
        for text in [
            format!("🔑{KEY}é"),
            format!("🔑{KEY}🔑"),
            format!("clé: {KEY} — fin"),
            "ééé=ééé API_KEY=é Authorization: Basic é".to_owned(),
            "https://é:ü@host.test/".to_owned(),
            "curl -u é:ü url".to_owned(),
            "🔑=🔑 token=🔑".to_owned(),
        ] {
            let masked = mask_text(&text);
            assert!(!masked.contains("AbCdEfGhIjKl"), "{masked}");
        }
        assert_eq!(mask_text(&format!("🔑{KEY}🔑")), "🔑••••🔑");
        assert_eq!(
            mask_text(&format!("é{KEY}")),
            format!("é{KEY}"),
            "a letter before is no boundary"
        );
    }

    #[test]
    fn empty_input_is_empty() {
        assert_eq!(mask_text(""), "");
        assert_eq!(mask_text("\n"), "\n");
        assert_eq!(LineMasker::default().line(""), "");
    }

    #[test]
    fn a_very_long_line_masks_in_linear_time() {
        let started = std::time::Instant::now();
        let repeated = "sk-".repeat(350_000);
        assert_eq!(
            mask_text(&repeated),
            MASK,
            "one long run of key characters is one key"
        );
        let near_misses = "sk-short ".repeat(100_000);
        assert_eq!(mask_text(&near_misses), near_misses);
        let plain = "a".repeat(1_000_000);
        assert_eq!(mask_text(&plain), plain);
        let keys = format!("{KEY} ").repeat(20_000);
        assert_eq!(mask_text(&keys), "•••• ".repeat(20_000));
        let equals = "a=".repeat(500_000);
        assert_eq!(mask_text(&equals), equals);
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }
}
