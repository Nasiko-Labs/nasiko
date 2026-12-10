//! Making a diff exact by reading the file it changes (TECH-2026-019 §8, "exact upgrade").
//!
//! A snippet edit (Claude Code's `Edit`, OpenCode's `edit`, a `*** Begin Patch` update) names
//! the text it replaces but not where; a whole-file write doesn't say what it replaces; a delete
//! doesn't say what it removes. Reading the file answers all three: the diff is rebuilt from the
//! file's real content, with real line numbers, and records that content's hash as `base_hash`,
//! so a later read can tell the file changed since the preview.

use sha2::{Digest, Sha256};

use super::diff::line_hunks;
use super::{ExactReason, FileDiff, FileOp, Snippet, TEXT_CAP};

/// What reading a file gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileRead {
    Text(String),
    Missing,
    /// Binary, too large, outside the workspace, or the read failed.
    Unreadable,
}

/// The hash a diff records of the content it applies to.
pub fn base_hash(text: &str) -> String {
    format!("sha256:{}", hex::encode(Sha256::digest(text.as_bytes())))
}

impl FileDiff {
    /// The file whose current content the diff applies to: the old path of a move.
    pub fn base_path(&self) -> &str {
        self.old_path.as_deref().unwrap_or(&self.path)
    }

    /// Whether reading [`Self::base_path`] could make this diff exact, or give it a base hash.
    pub fn wants_read(&self) -> bool {
        if self.base_hash.is_some() || self.path.is_empty() {
            return false;
        }
        match self.exact_reason {
            Some(ExactReason::SnippetOnly | ExactReason::BaseUnread) => true,
            // Exact already: read only for the hash. A new file has nothing to hash.
            None => self.op != FileOp::Add,
            _ => false,
        }
    }
}

/// `file` made exact against `read`, the current content of its [`FileDiff::base_path`].
pub fn upgrade(file: &FileDiff, read: &FileRead) -> FileDiff {
    let mut out = file.clone();
    let text = match read {
        FileRead::Text(text) => text,
        FileRead::Missing => return missing(out),
        FileRead::Unreadable => {
            if !out.exact {
                out.exact_reason = Some(ExactReason::FileUnreadable);
            }
            return out;
        }
    };
    match (file.op, file.exact_reason) {
        (_, None) => {
            out.base_hash = Some(base_hash(text));
            out
        }
        (FileOp::Modify | FileOp::Move, Some(ExactReason::SnippetOnly)) => {
            match apply_snippets(text, &file.edits(), file.replace_all) {
                Some(new) => rebuilt(out, text, &new, "snippet"),
                // Not in the file as written: the agent's own loose matching would place it.
                None => {
                    out.exact_reason = Some(ExactReason::FuzzyMatch);
                    out
                }
            }
        }
        // A write over a file that exists: it replaces that file. A file that already holds the
        // write's text was read after the write ran (an agent that doesn't wait for an approval
        // writes before the read comes back): it says nothing of what was there before, so the
        // write stays as the agent sent it.
        (FileOp::Add, Some(ExactReason::BaseUnread)) => match file.new_text.clone() {
            Some(new) if new == *text => out,
            Some(new) => {
                out.op = FileOp::Modify;
                rebuilt(out, text, &new, "write")
            }
            None => out,
        },
        (FileOp::Delete, Some(ExactReason::BaseUnread)) => rebuilt(out, text, "", "delete"),
        _ => out,
    }
}

/// The file isn't there: a write creates it; anything else can't be placed.
fn missing(mut out: FileDiff) -> FileDiff {
    match (out.op, out.exact_reason) {
        (FileOp::Add, Some(ExactReason::BaseUnread)) => {
            out.exact = true;
            out.exact_reason = None;
            out.exact_upgraded_from = Some("write".to_owned());
        }
        _ if !out.exact => out.exact_reason = Some(ExactReason::FileUnreadable),
        _ => {}
    }
    out
}

/// The diff from `old` (the file as read) to `new`, exact, with `old`'s hash.
fn rebuilt(out: FileDiff, old: &str, new: &str, from: &str) -> FileDiff {
    let delete = out.op == FileOp::Delete;
    let mut out = out.with_hunks(line_hunks(old, new, true));
    out.exact = true;
    out.exact_reason = None;
    out.exact_upgraded_from = Some(from.to_owned());
    out.base_hash = Some(base_hash(old));
    let fits = old.len() <= TEXT_CAP && new.len() <= TEXT_CAP;
    out.old_text = fits.then(|| old.to_owned());
    out.new_text = (fits && !delete).then(|| new.to_owned());
    out
}

/// `text` with each edit's old text replaced by its new one, in order; `None` when an old text
/// isn't in the file as written. Texts are matched as text, so an edit inside a line places.
///
/// With `all`, every occurrence is replaced, as the agents' own tools do (Claude Code's
/// `replace_all`, OpenCode's `replaceAll`): replacing only the first would show one change where
/// the file changes in several places, and call that exact.
fn apply_snippets(text: &str, edits: &[Snippet], all: bool) -> Option<String> {
    let mut out = text.to_owned();
    let mut from = 0;
    for Snippet { old, new } in edits {
        if old.is_empty() {
            // An insertion with no text around it has nothing to place it by.
            return None;
        }
        if all {
            if !out.contains(old.as_str()) {
                return None;
            }
            out = out.replace(old.as_str(), new);
            continue;
        }
        let at = out[from..]
            .find(old.as_str())
            .map(|i| i + from)
            .or_else(|| out.find(old.as_str()))?;
        out.replace_range(at..at + old.len(), new);
        from = at + new.len();
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coding::args::LineKind;
    use crate::coding::args::diff::{line_hunks, written};

    fn snippet(path: &str, old: &str, new: &str) -> FileDiff {
        FileDiff::new(FileOp::Modify, path)
            .with_hunks(line_hunks(old, new, false))
            .inexact(ExactReason::SnippetOnly)
    }

    const FILE: &str = "fn verify() {\n    let claims = decode()?;\n    let user = find().unwrap();\n    Ok(user)\n}\n";

    #[test]
    fn a_snippet_gets_real_line_numbers_and_a_base_hash() {
        let edit = snippet("a.rs", "find().unwrap()", "find()?");
        assert!(edit.wants_read());
        let exact = upgrade(&edit, &FileRead::Text(FILE.to_owned()));
        assert!(exact.exact);
        assert_eq!(exact.exact_reason, None);
        assert_eq!(exact.exact_upgraded_from.as_deref(), Some("snippet"));
        assert_eq!(exact.base_hash, Some(base_hash(FILE)));
        assert_eq!(exact.hunks[0].old_start, Some(1));
        let changed: Vec<(LineKind, &str)> = exact.hunks[0]
            .lines
            .iter()
            .filter(|l| l.t != LineKind::Ctx)
            .map(|l| (l.t, l.s.as_str()))
            .collect();
        assert_eq!(
            changed,
            [
                (LineKind::Del, "    let user = find().unwrap();"),
                (LineKind::Add, "    let user = find()?;")
            ]
        );
        assert_eq!((exact.added, exact.removed), (1, 1));
        assert!(!exact.wants_read(), "read once");
    }

    #[test]
    fn a_snippet_not_in_the_file_stays_approximate() {
        let edit = snippet("a.rs", "nowhere()", "x");
        let out = upgrade(&edit, &FileRead::Text(FILE.to_owned()));
        assert!(!out.exact);
        assert_eq!(out.exact_reason, Some(ExactReason::FuzzyMatch));
        assert_eq!(out.base_hash, None);
    }

    #[test]
    fn a_write_over_an_existing_file_modifies_it() {
        let write = written("a.rs", "fn main() {}\n");
        assert_eq!(write.exact_reason, Some(ExactReason::BaseUnread));
        let out = upgrade(&write, &FileRead::Text("fn old() {}\n".to_owned()));
        assert_eq!(out.op, FileOp::Modify);
        assert!(out.exact);
        assert_eq!(out.exact_upgraded_from.as_deref(), Some("write"));
        assert_eq!((out.added, out.removed), (1, 1));
        assert_eq!(out.old_text.as_deref(), Some("fn old() {}\n"));
    }

    #[test]
    fn a_write_read_after_it_ran_stays_the_write() {
        let write = written("add.ts", "export const add = 1;\n");
        let out = upgrade(
            &write,
            &FileRead::Text("export const add = 1;\n".to_owned()),
        );
        assert_eq!(out, write, "the read saw the write's result, not its base");
        assert_eq!((out.op, out.added, out.removed), (FileOp::Add, 1, 0));
    }

    #[test]
    fn a_write_of_a_missing_file_adds_it() {
        let out = upgrade(&written("new.rs", "x\n"), &FileRead::Missing);
        assert_eq!(out.op, FileOp::Add);
        assert!(out.exact);
        assert_eq!(out.base_hash, None);
    }

    #[test]
    fn a_delete_shows_what_it_removes() {
        let delete = FileDiff::new(FileOp::Delete, "old.rs").inexact(ExactReason::BaseUnread);
        let out = upgrade(&delete, &FileRead::Text("a\nb\n".to_owned()));
        assert!(out.exact);
        assert_eq!((out.added, out.removed), (0, 2));
        assert_eq!(out.new_text, None);
    }

    #[test]
    fn an_exact_diff_only_gains_a_base_hash() {
        let exact =
            FileDiff::new(FileOp::Modify, "a.rs").with_hunks(line_hunks("a\n", "b\n", true));
        assert!(exact.wants_read());
        let out = upgrade(&exact, &FileRead::Text("a\n".to_owned()));
        assert_eq!(out.base_hash, Some(base_hash("a\n")));
        assert_eq!(out.hunks, exact.hunks);
        assert_eq!(out.exact_upgraded_from, None);
    }

    #[test]
    fn an_unreadable_file_says_so() {
        let out = upgrade(&snippet("a.rs", "x", "y"), &FileRead::Unreadable);
        assert_eq!(out.exact_reason, Some(ExactReason::FileUnreadable));
        let out = upgrade(&snippet("a.rs", "x", "y"), &FileRead::Missing);
        assert_eq!(out.exact_reason, Some(ExactReason::FileUnreadable));
    }

    #[test]
    fn a_hash_mismatch_is_seen() {
        let edit = snippet("a.rs", "find().unwrap()", "find()?");
        let previewed = upgrade(&edit, &FileRead::Text(FILE.to_owned()));
        let now = FILE.replace("decode", "decode_v2");
        assert_ne!(previewed.base_hash, Some(base_hash(&now)));
        assert_eq!(previewed.base_hash, Some(base_hash(FILE)));
    }
}
