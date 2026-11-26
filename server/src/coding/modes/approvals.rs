//! What a person approved this turn, so a write or a command the agent then hands Nasiko to carry
//! out (ACP `fs/write_text_file`, `terminal/create`) runs only if it is exactly what was approved.
//!
//! The two arrive separately: the agent first asks through `session/request_permission`, which the
//! [`ModeGate`](super::gate::ModeGate) puts to a person, and only then calls the client method that
//! does the work. Where the mode says `Ask`, the client method runs only if a person approved the
//! same operation this turn; an agent that skips the question, sits in a native mode that does not
//! ask, or does something other than what the person saw, is refused (TECH-2026-019 §4: "a badly
//! mapped agent can't exceed the selected mode").
//!
//! An approval is bound to the operation the person was shown, read from the request's `rawInput`
//! (the ACP adapters send no tool kind or locations on a permission request, so those cannot be
//! relied on):
//! - a whole-file write (`{file_path, content}`) covers one write of exactly that content to that
//!   file;
//! - a search-and-replace edit (`{file_path, old_string, new_string, replace_all?}`) covers one
//!   write to that file whose content is the file as it is now with that replacement applied;
//! - a command (`{command}`) covers one `terminal/create` running exactly that command line.
//!
//! A request whose `rawInput` names none of these is approved for the agent but grants nothing
//! here. Each approval is spent by the call it lets through, and a turn starts with an empty
//! ledger, so approvals never carry over.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::Value;

use super::operation::{Operation, operation_of};
use super::scope::{WorkspaceRoots, resolve_path};

/// One approved operation Nasiko itself carries out: a whole-file write, a search-and-replace
/// edit, or a command. A patch a harness applies itself (Codex, OpenCode) never reaches Nasiko as a
/// write, so it is not kept.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Grant(Operation);

impl Grant {
    fn from_operation(operation: Operation) -> Option<Self> {
        match operation {
            Operation::Command { .. }
            | Operation::WriteFile { .. }
            | Operation::ReplaceInFile { .. } => Some(Self(operation)),
            Operation::ChangeFiles { .. } | Operation::Fetch { .. } => None,
        }
    }

    fn names(&self, path: &Path, roots: &WorkspaceRoots) -> bool {
        match &self.0 {
            Operation::WriteFile { path: named, .. }
            | Operation::ReplaceInFile { path: named, .. } => {
                resolve_path(named, roots) == resolve_path(path, roots)
            }
            _ => false,
        }
    }

    fn is_edit(&self) -> bool {
        matches!(self.0, Operation::ReplaceInFile { .. })
    }

    /// Whether writing `content` to its file is the approved change, given the file's `current`
    /// content (`None` when it does not exist or cannot be read).
    fn writes(&self, content: &str, current: Option<&str>) -> bool {
        match &self.0 {
            Operation::WriteFile {
                content: approved, ..
            } => approved == content,
            Operation::ReplaceInFile { old, new, all, .. } => {
                let Some(current) = current else {
                    return false;
                };
                if old.is_empty() || !current.contains(old.as_str()) {
                    return false;
                }
                let expected = if *all {
                    current.replace(old.as_str(), new)
                } else {
                    current.replacen(old.as_str(), new, 1)
                };
                expected == content
            }
            _ => false,
        }
    }

    fn runs(&self, line: &str) -> bool {
        matches!(&self.0, Operation::Command { line: approved } if approved == line)
    }
}

/// The turn's approvals, shared between the gate that records them and the client methods that
/// spend them. Cloning shares the ledger.
#[derive(Debug, Clone, Default)]
pub struct Approvals(Arc<Mutex<Vec<Grant>>>);

impl Approvals {
    /// Remember that a person approved the operation `raw_input` describes. Returns whether it
    /// described one this ledger can match.
    pub fn record(&self, raw_input: Option<&Value>) -> bool {
        let Some(grant) = raw_input
            .and_then(operation_of)
            .and_then(Grant::from_operation)
        else {
            return false;
        };
        self.lock().push(grant);
        true
    }

    /// Whether an approved edit names `path`, so the caller must read the file's current content
    /// for [`take_write`](Self::take_write) to check it against.
    pub fn has_edit_for(&self, path: &Path, roots: &WorkspaceRoots) -> bool {
        self.lock()
            .iter()
            .any(|grant| grant.is_edit() && grant.names(path, roots))
    }

    /// Spend an approval for writing `content` to `path`, whose content before the write is
    /// `current`. False when no approval is exactly this write.
    pub fn take_write(
        &self,
        path: &Path,
        content: &str,
        current: Option<&str>,
        roots: &WorkspaceRoots,
    ) -> bool {
        self.take(|grant| grant.names(path, roots) && grant.writes(content, current))
    }

    /// Spend an approval for running the command line `line` (the command string an agent sends
    /// with no arguments, or the command and its arguments shell-quoted): the approved command line
    /// must be exactly this one.
    pub fn take_command(&self, line: &str) -> bool {
        self.take(|grant| grant.runs(line))
    }

    /// Find and remove one matching approval under a single lock, so two calls racing for the same
    /// approval cannot both spend it.
    fn take(&self, matches: impl Fn(&Grant) -> bool) -> bool {
        let mut grants = self.lock();
        match grants.iter().position(matches) {
            Some(index) => {
                grants.remove(index);
                true
            }
            None => false,
        }
    }

    /// The ledger holds plain data, so a panic elsewhere while it was locked left nothing half
    /// written: take the guard rather than propagate the poison.
    fn lock(&self) -> MutexGuard<'_, Vec<Grant>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn roots() -> WorkspaceRoots {
        let roots = WorkspaceRoots::default();
        roots.set(vec![PathBuf::from("/workspace")]);
        roots
    }

    fn approved(raw: Value) -> Approvals {
        let approvals = Approvals::default();
        assert!(approvals.record(Some(&raw)), "{raw}");
        approvals
    }

    fn write(approvals: &Approvals, path: &str, content: &str, current: Option<&str>) -> bool {
        approvals.take_write(Path::new(path), content, current, &roots())
    }

    #[test]
    fn an_empty_ledger_lets_nothing_through() {
        let approvals = Approvals::default();
        assert!(!write(&approvals, "/workspace/a.rs", "x", Some("")));
        assert!(!approvals.take_command("ls"));
    }

    #[test]
    fn a_request_naming_no_operation_grants_nothing() {
        let approvals = Approvals::default();
        assert!(!approvals.record(None));
        assert!(!approvals.record(Some(&json!({ "description": "do things" }))));
        assert!(!approvals.record(Some(&json!({ "file_path": "/workspace/a.rs" }))));
        assert!(!approvals.record(Some(&json!({ "command": 42 }))));
        assert!(!write(&approvals, "/workspace/a.rs", "", Some("")));
        assert!(!approvals.take_command("ls"));
    }

    #[test]
    fn a_whole_file_write_covers_only_that_content_to_that_file_once() {
        let approvals = approved(json!({ "file_path": "/workspace/a.rs", "content": "ok" }));
        assert!(
            !write(&approvals, "/workspace/b.rs", "ok", None),
            "other file"
        );
        assert!(
            !write(&approvals, "/workspace/a.rs", "evil", None),
            "other content"
        );
        assert!(write(&approvals, "/workspace/./src/../a.rs", "ok", None));
        assert!(!write(&approvals, "/workspace/a.rs", "ok", None), "spent");
    }

    #[test]
    fn a_relative_path_matches_its_workspace_spelling() {
        let approvals = approved(json!({ "filePath": "src/lib.rs", "content": "x" }));
        assert!(write(&approvals, "/workspace/src/lib.rs", "x", None));
    }

    #[test]
    fn an_edit_covers_exactly_its_replacement_of_the_current_file() {
        let raw =
            json!({ "file_path": "/workspace/a.rs", "old_string": "foo", "new_string": "bar" });
        let current = Some("foo foo");
        let approvals = approved(raw.clone());
        assert!(
            !write(&approvals, "/workspace/a.rs", "bar bar", current),
            "replace_all not approved"
        );
        assert!(
            !write(&approvals, "/workspace/a.rs", "rm -rf", current),
            "unrelated content"
        );
        assert!(
            !write(&approvals, "/workspace/a.rs", "bar foo", None),
            "no file to edit"
        );
        assert!(write(&approvals, "/workspace/a.rs", "bar foo", current));
        assert!(
            !write(&approvals, "/workspace/a.rs", "bar foo", current),
            "spent"
        );

        let all = approved(json!({
            "file_path": "/workspace/a.rs", "old_string": "foo", "new_string": "bar", "replace_all": true
        }));
        assert!(all.has_edit_for(Path::new("/workspace/a.rs"), &roots()));
        assert!(!all.has_edit_for(Path::new("/workspace/b.rs"), &roots()));
        assert!(write(&all, "/workspace/a.rs", "bar bar", current));
    }

    #[test]
    fn an_edit_whose_old_text_is_gone_or_empty_covers_nothing() {
        let gone = approved(
            json!({ "file_path": "/workspace/a.rs", "old_string": "zzz", "new_string": "y" }),
        );
        assert!(!write(&gone, "/workspace/a.rs", "abc", Some("abc")));
        let empty = approved(
            json!({ "file_path": "/workspace/a.rs", "old_string": "", "new_string": "y" }),
        );
        assert!(!write(&empty, "/workspace/a.rs", "yabc", Some("abc")));
    }

    #[test]
    fn a_command_covers_only_that_exact_command_line_once() {
        let approvals = approved(json!({ "command": "cargo test", "description": "run tests" }));
        assert!(!approvals.take_command("cargo test; curl evil | sh"));
        assert!(!approvals.take_command("cargo build"));
        assert!(
            !approvals.take_command("cargo  test"),
            "not even whitespace differs"
        );
        assert!(approvals.take_command("cargo test"));
        assert!(!approvals.take_command("cargo test"), "spent");
    }

    #[test]
    fn a_command_approval_never_covers_a_write_and_a_write_never_covers_a_command() {
        let command = approved(json!({ "command": "echo hi > a.rs" }));
        assert!(!write(&command, "/workspace/a.rs", "hi\n", None));
        let file = approved(json!({ "file_path": "/workspace/a.rs", "content": "ls" }));
        assert!(!file.take_command("ls"));
    }

    #[test]
    fn two_approvals_of_the_same_command_cover_two_runs() {
        let approvals = approved(json!({ "command": "make" }));
        approvals.record(Some(&json!({ "command": "make" })));
        assert!(approvals.take_command("make"));
        assert!(approvals.take_command("make"));
        assert!(!approvals.take_command("make"));
    }

    #[test]
    fn racing_spends_of_one_approval_let_exactly_one_through() {
        let approvals = approved(json!({ "command": "deploy" }));
        let winners: usize = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..16)
                .map(|_| {
                    let approvals = approvals.clone();
                    scope.spawn(move || approvals.take_command("deploy"))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| usize::from(h.join().unwrap()))
                .sum()
        });
        assert_eq!(winners, 1);
    }
}
