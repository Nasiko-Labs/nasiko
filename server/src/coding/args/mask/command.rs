//! Masking secrets in a shell command: by name (`--token x`, `--password=x`, `API_KEY=x cmd`, the
//! word after `Bearer`) and by value (`curl -u user:pass`, then every pattern of [`mask_text`]).

use super::text::{is_http_client, mask_text, mask_user_pair};
use super::{MASK, is_secret_name, note};

/// Quote characters a command word may carry: a whole command line passed to a shell as one
/// argument (Claude Code's terminal command) arrives single-quoted.
const QUOTES: [char; 2] = ['\'', '"'];

/// What the next word of a command is, when the word before it says so.
enum Next {
    /// The value of the secret flag with this name.
    Secret(String),
    /// A `user:password` pair: the argument of `-u` or `--user` on an HTTP client.
    UserPair,
}

/// A shell command with secrets masked: the value after a secret flag (`--token x`,
/// `--password=x`), a secret variable assignment (`API_KEY=x cmd`), the word after `Bearer`, the
/// password of `-u user:pass` / `--user user:pass` when the command runs curl, wget or httpie,
/// and any secret [`mask_text`] recognizes by its value.
pub(in super::super) fn mask_command(cmd: &str, redacted: &mut Vec<String>) -> String {
    let mut masker = Masker {
        redacted,
        has_client: cmd.split_whitespace().any(is_http_client),
        next: None,
    };
    let mut out = String::with_capacity(cmd.len());
    for piece in cmd.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        if word.is_empty() {
            out.push_str(piece);
            continue;
        }
        out.push_str(&masker.word(word));
        out.push_str(&piece[word.len()..]);
    }
    mask_text(&out)
}

/// [`mask_command`] for a title or label that may be a command line (Codex titles an `execute`
/// call with the command it runs), when no list of masked names is wanted.
pub(crate) fn mask_title(title: &str) -> String {
    mask_command(title, &mut Vec::new())
}

/// An argument list with secrets masked item by item: a secret flag's value is the next item.
pub(in super::super) fn mask_argv(argv: Vec<String>, redacted: &mut Vec<String>) -> Vec<String> {
    let has_client = argv.iter().any(|arg| is_http_client(arg));
    let mut masked = Vec::with_capacity(argv.len());
    let mut next: Option<Next> = None;
    for arg in argv {
        match next.take() {
            Some(Next::Secret(flag)) => {
                note(redacted, &flag);
                masked.push(MASK.to_owned());
                continue;
            }
            Some(Next::UserPair) => {
                masked.push(mask_user_pair(&arg).unwrap_or(arg));
                continue;
            }
            None => {}
        }
        let flag = arg.trim_start_matches('-');
        if arg.starts_with('-') && !flag.contains('=') {
            if has_client && matches!(arg.as_str(), "-u" | "--user") {
                next = Some(Next::UserPair);
            } else if is_secret_name(flag) {
                next = Some(Next::Secret(flag.to_owned()));
            }
        }
        let user_pair = arg
            .strip_prefix("--user=")
            .filter(|_| has_client)
            .and_then(mask_user_pair);
        masked.push(match user_pair {
            Some(pair) => format!("--user={pair}"),
            None => mask_command(&arg, redacted),
        });
    }
    masked
}

/// Walks a command word by word, remembering what the previous word asked to mask.
struct Masker<'a> {
    redacted: &'a mut Vec<String>,
    /// Whether the command runs an HTTP client, so `-u` takes a login rather than a user id.
    has_client: bool,
    next: Option<Next>,
}

impl Masker<'_> {
    fn word(&mut self, word: &str) -> String {
        if let Some(next) = self.next.take() {
            return self.value(word, next);
        }
        if word.eq_ignore_ascii_case("bearer") {
            self.next = Some(Next::Secret("authorization".to_owned()));
            return word.to_owned();
        }
        match word.strip_prefix("--").or_else(|| word.strip_prefix('-')) {
            Some(flag) => self.flag(word, flag),
            None => self.assignment(word),
        }
    }

    /// The word a flag or `Bearer` asked to have masked, closing quote kept so the command still
    /// reads as quoted.
    fn value(&mut self, word: &str, next: Next) -> String {
        match next {
            Next::Secret(name) => {
                note(self.redacted, &name);
                format!("{MASK}{}", &word[word.trim_end_matches(QUOTES).len()..])
            }
            Next::UserPair => mask_user_pair(word).unwrap_or_else(|| word.to_owned()),
        }
    }

    /// A flag word; sets `next` when the flag's value follows it.
    fn flag(&mut self, word: &str, flag: &str) -> String {
        match flag.split_once('=') {
            Some(("user", value)) if self.has_client => match mask_user_pair(value) {
                Some(pair) => format!("{}={pair}", &word[..word.len() - value.len() - 1]),
                None => word.to_owned(),
            },
            Some((name, value))
                if is_secret_name(name) && !value.trim_matches(QUOTES).is_empty() =>
            {
                note(self.redacted, name);
                format!(
                    "{}={}",
                    &word[..word.len() - value.len() - 1],
                    mask_assigned(value)
                )
            }
            None if self.has_client && matches!(word, "-u" | "--user") => {
                self.next = Some(Next::UserPair);
                word.to_owned()
            }
            None if is_secret_name(flag) => {
                self.next = Some(Next::Secret(flag.to_owned()));
                word.to_owned()
            }
            _ => word.to_owned(),
        }
    }

    /// A `NAME=value` word: masked when the name is secret. A leading quote (the whole command
    /// line quoted) is not part of the name.
    fn assignment(&mut self, word: &str) -> String {
        let (quote, bare) = word.split_at(word.len() - word.trim_start_matches(QUOTES).len());
        if let Some((name, value)) = bare.split_once('=')
            && is_secret_name(name)
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !value.trim_matches(QUOTES).is_empty()
        {
            note(self.redacted, name);
            return format!("{quote}{name}={}", mask_assigned(value));
        }
        word.to_owned()
    }
}

/// The mask in place of an assigned `value`, with the quotes around it kept so the word stays
/// balanced: `"abc"` becomes `"••••"`.
fn mask_assigned(value: &str) -> String {
    let opening = &value[..value.len() - value.trim_start_matches(QUOTES).len()];
    let closing = &value[value.trim_end_matches(QUOTES).len()..];
    format!("{opening}{MASK}{closing}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn masked(cmd: &str) -> String {
        mask_command(cmd, &mut Vec::new())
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

    #[test]
    fn http_user_passwords_are_masked_and_the_user_kept() {
        for (cmd, expected) in [
            (
                "curl -u admin:hunter2 https://x.test",
                "curl -u admin:•••• https://x.test",
            ),
            (
                "curl --user admin:hunter2 https://x.test",
                "curl --user admin:•••• https://x.test",
            ),
            (
                "curl --user=admin:hunter2 https://x.test",
                "curl --user=admin:•••• https://x.test",
            ),
            ("curl -u 'admin:hunter2' url", "curl -u 'admin:••••' url"),
            (
                "cd /w && /usr/bin/curl -s -u admin:p:w https://x.test | jq .",
                "cd /w && /usr/bin/curl -s -u admin:•••• https://x.test | jq .",
            ),
            (
                "curl \\\n  -u admin:hunter2 \\\n  https://x.test",
                "curl \\\n  -u admin:•••• \\\n  https://x.test",
            ),
            ("wget --user=bob:pw url", "wget --user=bob:•••• url"),
            ("http -a x -u admin:pw url", "http -a x -u admin:•••• url"),
        ] {
            assert_eq!(masked(cmd), expected, "{cmd}");
        }
    }

    #[test]
    fn u_flags_of_other_commands_stay() {
        for cmd in [
            "docker run -u 1000:1000 img",
            "git push -u origin main",
            "sort -u file",
            "curl -u root https://x.test",
            "curl -u \"$USER:$PASS\" https://x.test",
            "curl -u admin:••••  https://x.test",
            "useradd --user=1000:1000 bob",
        ] {
            assert_eq!(masked(cmd), cmd);
        }
    }

    #[test]
    fn a_quoted_whole_line_command_is_masked() {
        assert_eq!(
            masked("'API_KEY=abc deploy --token xyz --password=p'"),
            "'API_KEY=•••• deploy --token •••• --password=••••'"
        );
        assert_eq!(
            masked("'curl -u admin:hunter2 https://x.test'"),
            "'curl -u admin:•••• https://x.test'"
        );
        assert_eq!(masked("API_KEY=\"abc\" run"), "API_KEY=\"••••\" run");
        assert_eq!(
            masked("API_KEY='' run"),
            "API_KEY='' run",
            "nothing to hide"
        );
    }

    #[test]
    fn value_patterns_are_masked_in_commands_too() {
        assert_eq!(
            masked("curl -H 'Authorization: Basic dXNlcjpwYXNzd29yZDEyMzQ=' https://u:p@h.test"),
            "curl -H 'Authorization: Basic ••••' https://u:••••@h.test"
        );
        assert_eq!(
            masked("OPENAI=sk-proj-AbCdEfGhIjKlMnOpQrStUvWx run"),
            "OPENAI=•••• run"
        );
    }

    #[test]
    fn argument_lists_are_masked_item_by_item() {
        let argv = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
        let mut redacted = Vec::new();
        assert_eq!(
            mask_argv(
                argv(&["deploy", "--token", "xyz", "--env", "prod"]),
                &mut redacted
            ),
            argv(&["deploy", "--token", MASK, "--env", "prod"])
        );
        assert_eq!(redacted, ["token"]);
        assert_eq!(
            mask_argv(
                argv(&["curl", "-u", "admin:pw", "--user=a:b", "url"]),
                &mut Vec::new()
            ),
            argv(&["curl", "-u", "admin:••••", "--user=a:••••", "url"])
        );
        assert_eq!(
            mask_argv(argv(&["docker", "run", "-u", "1000:1000"]), &mut Vec::new()),
            argv(&["docker", "run", "-u", "1000:1000"])
        );
    }

    #[test]
    fn command_masking_is_idempotent_and_keeps_the_line_count() {
        for cmd in [
            "curl -u admin:hunter2 https://u:p@h.test --token abc API_KEY=x",
            "'a=b API_KEY=abc\n--password=p'",
            "echo héllo 🔑 --token 🔑 API_KEY=é",
            "",
        ] {
            let once = masked(cmd);
            assert_eq!(masked(&once), once, "{cmd}");
            assert_eq!(once.matches('\n').count(), cmd.matches('\n').count());
        }
    }
}
