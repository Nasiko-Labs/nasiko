//! Finding credentials in source about to be shared.
//!
//! A template is copied into every project scaffolded from it, so a key left
//! in one is a key handed to everyone who uses it (PRD §11: "a template
//! contains a secret"). The CLI runs this before it publishes and the registry
//! runs it again on what arrives, because a plain `oras push` never passes
//! through the CLI.
//!
//! The rules are deliberately narrow: each one is a credential format with a
//! fixed, recognisable prefix, so a match is almost always real. A broad
//! "high-entropy string" rule would flag every hash and test fixture, and a
//! check that cries wolf gets switched off. A line that genuinely needs one of
//! these strings — a documented example, a test vector — can carry
//! [`ALLOW_MARKER`] to say so, visibly, in the source itself.
//!
//! Findings never contain the secret: only where it is and what kind it is.

use std::fmt;
use std::io::Read;

/// Put this on a line to accept what is on it, e.g. `# nasiko:allow-secret`.
pub const ALLOW_MARKER: &str = "nasiko:allow-secret";

/// Most decompressed bytes an archive may hold and still be scanned. Source
/// templates are small; one past this is refused rather than passed unscanned.
pub const MAX_SCANNED_ARCHIVE_BYTES: u64 = 64 * 1024 * 1024;

/// How much of each file is read. Larger files are scanned up to here rather
/// than skipped, so size alone cannot hide a key at the top of a file.
pub const MAX_SCANNED_FILE_BYTES: u64 = 1024 * 1024;

/// A NUL byte in the first this-many bytes marks a file as binary — the same
/// heuristic git uses to decide whether to diff a file as text.
const BINARY_SNIFF_BYTES: usize = 8 * 1024;

/// One credential, located but never quoted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SecretFinding {
    pub path: String,
    /// 1-based; 0 when the finding is about the file as a whole.
    pub line: usize,
    pub kind: &'static str,
}

impl fmt::Display for SecretFinding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line == 0 {
            write!(f, "{}: {}", self.path, self.kind)
        } else {
            write!(f, "{}:{}: {}", self.path, self.line, self.kind)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum ScanError {
    /// The archive decompresses past [`MAX_SCANNED_ARCHIVE_BYTES`].
    TooLarge,
    /// Not a readable gzip-compressed tar.
    Unreadable(String),
}

impl fmt::Display for ScanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => write!(
                f,
                "source archive is over {} MiB uncompressed, too large to check for secrets",
                MAX_SCANNED_ARCHIVE_BYTES / (1024 * 1024)
            ),
            Self::Unreadable(why) => write!(f, "source archive could not be read: {why}"),
        }
    }
}

impl std::error::Error for ScanError {}

/// Why a publish was refused, with what to do about it. Shared by the CLI and
/// the registry so a refusal reads the same wherever it happens.
pub fn refusal(findings: &[SecretFinding]) -> String {
    let list: Vec<String> = findings.iter().map(|f| format!("  {f}")).collect();
    format!(
        "refusing to publish: {} possible secret(s) in the source:\n{}\n\
         Move credentials into environment variables, and list their names in a \
         .env.example. If a line is a deliberate example, add `{ALLOW_MARKER}` to it.",
        findings.len(),
        list.join("\n")
    )
}

/// Scans every file in a `.tar.gz` source archive.
pub fn scan_tar_gz(archive: &[u8]) -> Result<Vec<SecretFinding>, ScanError> {
    let unreadable = |e: std::io::Error| ScanError::Unreadable(e.to_string());
    let gz = flate2::read::GzDecoder::new(archive);
    // One byte past the budget is how an over-budget archive is told apart
    // from one that is exactly at it.
    let mut tar = tar::Archive::new(gz.take(MAX_SCANNED_ARCHIVE_BYTES + 1));
    let mut findings = Vec::new();
    let mut total: u64 = 0;

    for entry in tar.entries().map_err(unreadable)? {
        let mut entry = entry.map_err(unreadable)?;
        let size = entry.header().size().map_err(unreadable)?;
        total += size;
        if total > MAX_SCANNED_ARCHIVE_BYTES {
            return Err(ScanError::TooLarge);
        }
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let path = entry
            .path()
            .map_err(unreadable)?
            .to_string_lossy()
            .trim_start_matches("./")
            .to_string();
        let mut bytes = Vec::with_capacity(size.min(MAX_SCANNED_FILE_BYTES) as usize);
        (&mut entry)
            .take(MAX_SCANNED_FILE_BYTES)
            .read_to_end(&mut bytes)
            .map_err(|e| {
                if total > MAX_SCANNED_ARCHIVE_BYTES {
                    ScanError::TooLarge
                } else {
                    unreadable(e)
                }
            })?;
        findings.extend(scan_file(&path, &bytes));
    }
    Ok(findings)
}

/// Scans one file's contents. Binary files are skipped: the rules describe
/// text, and a match inside compiled bytes would be noise. Text is read
/// leniently, so a file cut at [`MAX_SCANNED_FILE_BYTES`] mid-character, or
/// one that is not UTF-8, is still scanned.
pub fn scan_file(path: &str, bytes: &[u8]) -> Vec<SecretFinding> {
    if bytes[..bytes.len().min(BINARY_SNIFF_BYTES)].contains(&0) {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(bytes);
    let mut findings = Vec::new();
    if let Some(finding) = env_file_finding(path, &text) {
        findings.push(finding);
    }
    for (index, line) in text.lines().enumerate() {
        if line.contains(ALLOW_MARKER) {
            continue;
        }
        if let Some(kind) = credential_on_line(line) {
            findings.push(SecretFinding {
                path: path.to_string(),
                line: index + 1,
                kind,
            });
        }
    }
    findings
}

/// Whether `file_name` is an environment file meant to hold real values, as
/// opposed to a committed example of which variables to set.
pub fn is_env_file(file_name: &str) -> bool {
    const EXAMPLES: &[&str] = &[".env.example", ".env.sample", ".env.template", ".env.dist"];
    (file_name == ".env" || file_name.starts_with(".env.")) && !EXAMPLES.contains(&file_name)
}

/// An environment file that sets anything is flagged whole: its values are
/// the instance's own configuration, which a template must never carry.
fn env_file_finding(path: &str, text: &str) -> Option<SecretFinding> {
    let file_name = path.rsplit('/').next().unwrap_or(path);
    if !is_env_file(file_name) {
        return None;
    }
    let sets_a_value = text.lines().any(|line| {
        let line = line.trim();
        !line.starts_with('#')
            && line
                .split_once('=')
                .is_some_and(|(key, value)| !key.trim().is_empty() && !value.trim().is_empty())
    });
    sets_a_value.then(|| SecretFinding {
        path: path.to_string(),
        line: 0,
        kind: "environment file with values (publish a .env.example with the names only)",
    })
}

/// A credential format: a fixed prefix, then a body of one character class.
struct Rule {
    kind: &'static str,
    prefixes: &'static [&'static str],
    body: fn(char) -> bool,
    min_body: usize,
    /// `Some(n)` for formats whose body is exactly `n` characters.
    exact_body: Option<usize>,
}

fn upper_alnum(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}
fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}
fn alnum_underscore(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}
fn url_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// Order matters where one prefix begins another: `sk-ant-` and `sk-proj-`
/// are tried before the bare `sk-`.
const RULES: &[Rule] = &[
    Rule {
        kind: "AWS access key ID",
        prefixes: &["AKIA", "ASIA"],
        body: upper_alnum,
        min_body: 16,
        exact_body: Some(16),
    },
    Rule {
        kind: "GitHub token",
        prefixes: &["ghp_", "gho_", "ghu_", "ghs_", "ghr_"],
        body: alnum,
        min_body: 36,
        exact_body: None,
    },
    Rule {
        kind: "GitHub fine-grained token",
        prefixes: &["github_pat_"],
        body: alnum_underscore,
        min_body: 50,
        exact_body: None,
    },
    Rule {
        kind: "Anthropic API key",
        prefixes: &["sk-ant-"],
        body: url_safe,
        min_body: 32,
        exact_body: None,
    },
    Rule {
        kind: "OpenAI API key",
        prefixes: &["sk-proj-", "sk-svcacct-"],
        body: url_safe,
        min_body: 32,
        exact_body: None,
    },
    Rule {
        kind: "OpenAI API key",
        prefixes: &["sk-"],
        body: alnum,
        min_body: 32,
        exact_body: None,
    },
    Rule {
        kind: "Slack token",
        prefixes: &["xoxb-", "xoxp-", "xoxa-", "xoxr-", "xoxs-"],
        body: url_safe,
        min_body: 20,
        exact_body: None,
    },
    Rule {
        kind: "Google API key",
        prefixes: &["AIza"],
        body: url_safe,
        min_body: 35,
        exact_body: Some(35),
    },
    Rule {
        kind: "Stripe secret key",
        prefixes: &["sk_live_", "rk_live_"],
        body: alnum,
        min_body: 24,
        exact_body: None,
    },
    Rule {
        kind: "Docker Hub access token",
        prefixes: &["dckr_pat_"],
        body: url_safe,
        min_body: 20,
        exact_body: None,
    },
    Rule {
        kind: "Hugging Face token",
        prefixes: &["hf_"],
        body: alnum,
        min_body: 34,
        exact_body: None,
    },
];

fn credential_on_line(line: &str) -> Option<&'static str> {
    if line.contains("-----BEGIN") && line.contains("PRIVATE KEY-----") {
        return Some("private key");
    }
    if has_jwt(line) {
        return Some("JSON Web Token");
    }
    RULES
        .iter()
        .find(|rule| rule.prefixes.iter().any(|p| matches_rule(line, p, rule)))
        .map(|rule| rule.kind)
}

fn matches_rule(line: &str, prefix: &str, rule: &Rule) -> bool {
    line.match_indices(prefix).any(|(start, _)| {
        if !at_token_start(line, start) {
            return false;
        }
        let body: String = line[start + prefix.len()..]
            .chars()
            .take_while(|&c| (rule.body)(c))
            .collect();
        let long_enough = match rule.exact_body {
            Some(n) => body.chars().count() == n,
            None => body.chars().count() >= rule.min_body,
        };
        long_enough && !is_placeholder(&body)
    })
}

/// A match must begin a token, so `TASKIA…` in an identifier is not an AWS key.
fn at_token_start(line: &str, start: usize) -> bool {
    line[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
}

/// Documentation examples and filler, which follow the format on purpose.
fn is_placeholder(body: &str) -> bool {
    let lower = body.to_ascii_lowercase();
    if lower.contains("example") || lower.contains("xxxx") || lower.contains("your") {
        return true;
    }
    let mut chars = body.chars();
    chars.next().is_some_and(|first| chars.all(|c| c == first))
}

/// Three dot-separated base64url segments, the first two opening a JSON
/// object (`eyJ` is `{"` encoded).
fn has_jwt(line: &str) -> bool {
    line.match_indices("eyJ").any(|(start, _)| {
        if !at_token_start(line, start) {
            return false;
        }
        let token: String = line[start..]
            .chars()
            .take_while(|&c| url_safe(c) || c == '.')
            .collect();
        let parts: Vec<&str> = token.split('.').collect();
        parts.len() == 3 && parts[1].starts_with("eyJ") && parts.iter().all(|p| p.len() >= 10)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Built at runtime so this file does not itself trip a scanner.
    fn key(prefix: &str, body: &str) -> String {
        format!("{prefix}{body}")
    }

    fn kinds(text: &str) -> Vec<&'static str> {
        scan_file("src/agent.py", text.as_bytes())
            .into_iter()
            .map(|f| f.kind)
            .collect()
    }

    #[test]
    fn finds_each_credential_format() {
        let cases = [
            (key("AKIA", "Z7Q2M4K8R1T5W3X9"), "AWS access key ID"),
            (key("ghp_", &"a1B2c3D4".repeat(5)[..36]), "GitHub token"),
            (
                key("sk-ant-api03-", &"Ab9_".repeat(10)),
                "Anthropic API key",
            ),
            (key("sk-proj-", &"Qw3rTy9_".repeat(5)), "OpenAI API key"),
            (key("sk-", &"Qw3rTy9Z".repeat(6)), "OpenAI API key"),
            (key("xoxb-", "1234567890-abcdefghijKLMN"), "Slack token"),
            (key("AIza", &"Sy_9-kLm".repeat(5)[..35]), "Google API key"),
            (
                key("sk_live_", &"4eC39HqLyjWDarjt".repeat(2)),
                "Stripe secret key",
            ),
            (
                key("dckr_pat_", "Zq8-vN3_pL0wR5tY7uI2"),
                "Docker Hub access token",
            ),
            (key("hf_", &"AbCdEfGh12".repeat(4)), "Hugging Face token"),
        ];
        for (secret, kind) in cases {
            assert_eq!(kinds(&format!("API_KEY = \"{secret}\"")), [kind], "{kind}");
        }
    }

    #[test]
    fn finds_private_keys_and_jwts() {
        let pem = format!("-----BEGIN {}PRIVATE KEY-----", "RSA ");
        assert_eq!(kinds(&pem), ["private key"]);
        let jwt = format!(
            "token = {}.{}.{}",
            "eyJhbGciOiJFUzI1NiJ9", "eyJzdWIiOiJtYXlhIn0", "c2lnbmF0dXJlLWJ5dGVz"
        );
        assert_eq!(kinds(&jwt), ["JSON Web Token"]);
    }

    #[test]
    fn placeholders_and_documented_examples_are_not_secrets() {
        for text in [
            key("AKIA", "IOSFODNN7EXAMPLE"),
            key("sk-", &"x".repeat(40)),
            key("sk-", "your-openai-key-goes-here-and-it-is-long"),
            key("ghp_", &"xxxx".repeat(9)),
        ] {
            assert!(kinds(&text).is_empty(), "{text} is a placeholder");
        }
    }

    #[test]
    fn a_prefix_inside_a_longer_identifier_is_not_a_match() {
        assert!(kinds(&key("TASKIA", "Z7Q2M4K8R1T5W3X9")).is_empty());
        assert!(kinds(&key("my_sk-", &"Qw3rTy9Z".repeat(6))).is_empty());
    }

    #[test]
    fn a_too_short_body_is_not_a_credential() {
        assert!(kinds(&key("ghp_", "short")).is_empty());
        assert!(kinds("sk-learn is a library").is_empty());
    }

    #[test]
    fn the_allow_marker_accepts_its_line_only() {
        let secret = key("AKIA", "Z7Q2M4K8R1T5W3X9");
        let text = format!("A = '{secret}'  # {ALLOW_MARKER}\nB = '{secret}'\n");
        let findings = scan_file("config.py", text.as_bytes());
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].line, 2);
    }

    #[test]
    fn findings_name_the_place_never_the_value() {
        let secret = key("AKIA", "Z7Q2M4K8R1T5W3X9");
        let finding = &scan_file("src/cfg.py", format!("\n\nk = '{secret}'").as_bytes())[0];
        let shown = finding.to_string();
        assert_eq!(shown, "src/cfg.py:3: AWS access key ID");
        assert!(!shown.contains(&secret[4..]));
    }

    #[test]
    fn an_env_file_with_values_is_flagged_but_an_example_is_not() {
        let with_values = "# local\nOPENAI_API_KEY=abc123\n";
        assert_eq!(scan_file(".env", with_values.as_bytes()).len(), 1);
        assert_eq!(
            scan_file("deploy/.env.production", with_values.as_bytes()).len(),
            1
        );
        assert!(scan_file(".env.example", with_values.as_bytes()).is_empty());
        assert!(scan_file(".env", b"OPENAI_API_KEY=\n# SET_ME=\n").is_empty());
    }

    #[test]
    fn binary_files_are_skipped() {
        let mut bytes = key("AKIA", "Z7Q2M4K8R1T5W3X9").into_bytes();
        bytes.push(0);
        assert!(scan_file("model.bin", &bytes).is_empty());
    }

    fn tar_gz(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        for (path, data) in files {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.into_inner().unwrap().finish().unwrap()
    }

    #[test]
    fn scans_every_file_in_an_archive() {
        let secret = key("ghp_", &"a1B2c3D4".repeat(5)[..36]);
        let archive = tar_gz(&[
            ("./AgentCard.json", b"{}"),
            ("./src/agent.py", format!("TOKEN = '{secret}'").as_bytes()),
        ]);
        let findings = scan_tar_gz(&archive).unwrap();
        assert_eq!(
            findings,
            [SecretFinding {
                path: "src/agent.py".into(),
                line: 1,
                kind: "GitHub token"
            }]
        );
    }

    #[test]
    fn a_large_file_is_scanned_not_skipped() {
        let secret = key("AKIA", "Z7Q2M4K8R1T5W3X9");
        let mut big = format!("KEY = '{secret}'\n").into_bytes();
        big.resize(2 * MAX_SCANNED_FILE_BYTES as usize, b'#');
        let archive = tar_gz(&[("src/huge.py", &big)]);
        assert_eq!(scan_tar_gz(&archive).unwrap().len(), 1);
    }

    #[test]
    fn a_clean_archive_has_no_findings() {
        let archive = tar_gz(&[("main.py", b"print('hello')\n")]);
        assert_eq!(scan_tar_gz(&archive), Ok(Vec::new()));
    }

    #[test]
    fn garbage_is_unreadable_not_clean() {
        assert!(matches!(
            scan_tar_gz(b"not an archive"),
            Err(ScanError::Unreadable(_))
        ));
    }
}
