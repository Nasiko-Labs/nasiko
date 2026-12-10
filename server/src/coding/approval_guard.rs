//! Holding an approval to the files its diff was shown for (TECH-2026-019 §8: the person is told if
//! the file changed since the preview).
//!
//! What matters is the wait between the card being shown and the person answering, which can last
//! until the turn's deadline. In that time the agent's other calls, an earlier approved edit of the
//! same file, or anything in the sandbox can change it. The guard remembers what each file of a
//! call's diff held when the diff was made and when the card was shown, and the permission
//! delegate asks it, as the person's yes arrives and before the agent hears it, whether any file
//! differs now (`HitlPermissionDelegate`). One that does makes the answer no: "I approved this
//! diff" is only ever true of the files the diff was shown for.
//!
//! **What a file is compared with** is what a read of it found, never the diff's `base_hash`. An
//! agent's own `old_text` is not the file: Claude Code's adapter sends an `Edit`'s snippet
//! (`old_string`) as the diff's old text, so a hash of it is a hash of the snippet.
//!
//! **Unreadable fails open, a difference fails closed.** The check withholds a yes only when it
//! sees the file differ: it held something and now holds something else, or it is gone, or it was
//! absent and now exists. A file that cannot be read (the sandbox did not answer in time, binary,
//! too large, a shim from before reads) says nothing either way; refusing every approval whenever
//! the sandbox is slow would make a person's answer depend on its health, so the answer stands.
//! The person's decision is the authority; this check only keeps it from being applied to a
//! different change than the one they judged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use super::args::{FileRead, base_hash};
use super::files::SessionFiles;

/// How long the check at answer time may take in all; past it the answer stands.
const ANSWER_CHECK_BUDGET: Duration = Duration::from_secs(10);

/// What a read found of a file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Hash(String),
    Missing,
}

impl Seen {
    /// What `read` found, or `None` when it found nothing to remember.
    fn of(read: &FileRead) -> Option<Self> {
        match read {
            FileRead::Text(text) => Some(Self::Hash(base_hash(text))),
            FileRead::Missing => Some(Self::Missing),
            FileRead::Unreadable => None,
        }
    }

    /// Whether `now` is a different file than this. A read that found nothing differs from nothing.
    fn differs_from(&self, now: &FileRead) -> bool {
        Self::of(now).is_some_and(|now| now != *self)
    }
}

/// What each call's approval was made against, shared by the turn's stream (which records it) and
/// the permission delegate (which checks it).
#[derive(Default)]
pub struct ApprovalGuard {
    /// The session's workspace, bound once the turn has reached its sandbox: the delegate is built
    /// before that.
    files: OnceLock<Arc<dyn SessionFiles>>,
    /// By call, then by path.
    seen: Mutex<HashMap<String, HashMap<String, Seen>>>,
}

impl ApprovalGuard {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// Read files through `files` from now on.
    pub fn bind(&self, files: Arc<dyn SessionFiles>) {
        let _ = self.files.set(files);
    }

    /// The call's diff was made from `reads`. That is what the diff is about, so it replaces
    /// anything seen before.
    pub(super) fn made_from(&self, tool_id: &str, reads: &HashMap<String, FileRead>) {
        let mut seen = self.lock();
        let call = seen.entry(tool_id.to_owned()).or_default();
        for (path, read) in reads {
            if let Some(found) = Seen::of(read) {
                call.insert(path.clone(), found);
            }
        }
    }

    /// The card was shown with the files as `reads` found them. The files that differ from what
    /// the diff was made from, sorted, which the person is warned of; and `reads` become what they
    /// saw, so a later change is measured from there: a person who approves a card that warned
    /// them has judged the file as it was then. A file with nothing remembered of it is taken as
    /// it is.
    pub(super) fn shown_with(
        &self,
        tool_id: &str,
        reads: &HashMap<String, FileRead>,
    ) -> Vec<String> {
        let mut seen = self.lock();
        let call = seen.entry(tool_id.to_owned()).or_default();
        let mut changed = Vec::new();
        for (path, read) in reads {
            let Some(found) = Seen::of(read) else {
                continue;
            };
            match call.insert(path.clone(), found) {
                Some(before) if before.differs_from(read) => changed.push(path.clone()),
                _ => {}
            }
        }
        changed.sort();
        changed
    }

    /// The files of the call that differ from what was remembered of them, read now, sorted. Reads
    /// that take too long, or fail, count as no difference (see the module's note).
    pub async fn changed_since_shown(&self, tool_id: &str) -> Vec<String> {
        let Some(files) = self.files.get() else {
            return Vec::new();
        };
        let remembered: Vec<(String, Seen)> = self
            .lock()
            .get(tool_id)
            .map(|call| call.iter().map(|(p, s)| (p.clone(), s.clone())).collect())
            .unwrap_or_default();
        if remembered.is_empty() {
            return Vec::new();
        }
        let compare = async {
            let mut changed = Vec::new();
            for (path, before) in remembered {
                if before.differs_from(&files.read(&path).await) {
                    changed.push(path);
                }
            }
            changed.sort();
            changed
        };
        match tokio::time::timeout(ANSWER_CHECK_BUDGET, compare).await {
            Ok(changed) => changed,
            Err(_) => {
                tracing::warn!(tool_id, "approval check timed out; the answer stands");
                Vec::new()
            }
        }
    }

    /// The call is settled; what was remembered of it is no longer needed.
    pub fn forget(&self, tool_id: &str) {
        self.lock().remove(tool_id);
    }

    /// What is remembered of the call's files, as a card that outlives its connection keeps it:
    /// each path with the hash a read found, or `null` for a file found missing. `None` when
    /// nothing is remembered.
    pub(super) fn kept(&self, tool_id: &str) -> Option<serde_json::Value> {
        let seen = self.lock();
        let call = seen.get(tool_id).filter(|call| !call.is_empty())?;
        let kept: serde_json::Map<String, serde_json::Value> = call
            .iter()
            .map(|(path, seen)| {
                let value = match seen {
                    Seen::Hash(hash) => hash.clone().into(),
                    Seen::Missing => serde_json::Value::Null,
                };
                (path.clone(), value)
            })
            .collect();
        Some(serde_json::Value::Object(kept))
    }

    /// Remember of the call what [`kept`](Self::kept) recorded on its card, as a new connection
    /// takes the card over: its answer is held to the same files.
    pub(super) fn restore(&self, tool_id: &str, kept: &serde_json::Value) {
        let Some(paths) = kept.as_object() else {
            return;
        };
        let restored: HashMap<String, Seen> = paths
            .iter()
            .filter_map(|(path, value)| {
                let seen = match value {
                    serde_json::Value::String(hash) => Seen::Hash(hash.clone()),
                    serde_json::Value::Null => Seen::Missing,
                    _ => return None,
                };
                Some((path.clone(), seen))
            })
            .collect();
        self.lock().insert(tool_id.to_owned(), restored);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, HashMap<String, Seen>>> {
        self.seen
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// A workspace that changes under a test, for the tests of what holds an answer to a card.
#[cfg(test)]
pub(super) mod changing_files {
    use super::*;
    use futures::future::BoxFuture;

    use crate::coding::files::GitDiff;

    /// Each read finds the file's content as the test last set it; a file never set is missing.
    #[derive(Default)]
    pub(in crate::coding) struct Files(Mutex<HashMap<String, FileRead>>);

    impl Files {
        pub(in crate::coding) fn set(&self, path: &str, read: FileRead) {
            self.0.lock().unwrap().insert(path.to_owned(), read);
        }
    }

    impl SessionFiles for Files {
        fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FileRead> {
            let read = self
                .0
                .lock()
                .unwrap()
                .get(path)
                .cloned()
                .unwrap_or(FileRead::Missing);
            Box::pin(async move { read })
        }

        fn git_diff<'a>(&'a self, _paths: &'a [String]) -> BoxFuture<'a, GitDiff> {
            Box::pin(async { GitDiff::Unavailable })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::changing_files::Files;
    use super::*;
    use futures::future::BoxFuture;

    use crate::coding::files::GitDiff;

    fn text(t: &str) -> FileRead {
        FileRead::Text(t.to_owned())
    }

    fn reads(path: &str, read: FileRead) -> HashMap<String, FileRead> {
        HashMap::from([(path.to_owned(), read)])
    }

    /// What a card keeps of its call's files comes back as it was: an answer on the next
    /// connection is held to the same files.
    #[tokio::test]
    async fn what_a_card_keeps_is_restored_on_the_next_connection() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        let first = guard(
            &files,
            &[("a.rs", text("one")), ("gone.rs", FileRead::Missing)],
        );
        let kept = first.kept("tool").expect("something is remembered");
        assert!(ApprovalGuard::new().kept("tool").is_none());

        let next = ApprovalGuard::new();
        next.bind(files.clone());
        next.restore("tool", &kept);
        assert!(next.changed_since_shown("tool").await.is_empty());
        files.set("a.rs", text("two"));
        assert_eq!(next.changed_since_shown("tool").await, ["a.rs"]);
    }

    /// A guard over `files`, with what a diff of `tool` was made from remembered.
    fn guard(files: &Arc<Files>, made_from: &[(&str, FileRead)]) -> Arc<ApprovalGuard> {
        let guard = ApprovalGuard::new();
        guard.bind(files.clone());
        for (path, read) in made_from {
            guard.made_from("tool", &reads(path, read.clone()));
        }
        guard
    }

    #[tokio::test]
    async fn a_file_that_still_holds_what_the_diff_was_made_from_is_unchanged() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        let guard = guard(&files, &[("a.rs", text("one"))]);
        assert!(guard.changed_since_shown("tool").await.is_empty());
    }

    #[tokio::test]
    async fn a_file_edited_since_is_changed() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        let guard = guard(&files, &[("a.rs", text("one"))]);
        files.set("a.rs", text("two"));
        assert_eq!(guard.changed_since_shown("tool").await, ["a.rs"]);
    }

    #[tokio::test]
    async fn a_file_that_is_gone_is_changed() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        let guard = guard(&files, &[("a.rs", text("one"))]);
        files.set("a.rs", FileRead::Missing);
        assert_eq!(guard.changed_since_shown("tool").await, ["a.rs"]);
    }

    #[tokio::test]
    async fn a_file_that_was_absent_and_now_exists_is_changed_and_one_still_absent_is_not() {
        let files = Arc::new(Files::default());
        let guard = guard(&files, &[("new.rs", FileRead::Missing)]);
        assert!(guard.changed_since_shown("tool").await.is_empty());
        files.set("new.rs", text("someone made it"));
        assert_eq!(guard.changed_since_shown("tool").await, ["new.rs"]);
    }

    #[tokio::test]
    async fn a_file_that_cannot_be_read_now_is_not_reported_as_changed() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        let guard = guard(&files, &[("a.rs", text("one"))]);
        files.set("a.rs", FileRead::Unreadable);
        assert!(guard.changed_since_shown("tool").await.is_empty());
    }

    #[tokio::test]
    async fn a_file_never_read_has_nothing_to_differ_from() {
        let files = Arc::new(Files::default());
        files.set("a.rs", text("one"));
        // The read of it failed when the diff was made, and when the card was shown.
        let guard = guard(&files, &[("a.rs", FileRead::Unreadable)]);
        assert!(
            guard
                .shown_with("tool", &reads("a.rs", FileRead::Unreadable))
                .is_empty()
        );
        files.set("a.rs", text("two"));
        assert!(guard.changed_since_shown("tool").await.is_empty());
    }

    #[tokio::test]
    async fn without_a_workspace_the_answer_stands() {
        let guard = ApprovalGuard::new();
        guard.made_from("tool", &reads("a.rs", text("one")));
        assert!(guard.changed_since_shown("tool").await.is_empty());
    }

    #[test]
    fn the_card_warns_of_a_change_since_the_diff_was_made_and_then_takes_the_file_as_shown() {
        let guard = ApprovalGuard::new();
        guard.made_from("tool", &reads("a.rs", text("one")));
        let changed = guard.shown_with("tool", &reads("a.rs", text("two")));
        assert_eq!(changed, ["a.rs"]);
        // Shown the same again, nothing is news.
        assert!(
            guard
                .shown_with("tool", &reads("a.rs", text("two")))
                .is_empty()
        );
    }

    #[test]
    fn a_file_the_diff_was_not_read_from_is_taken_as_it_is_shown() {
        let guard = ApprovalGuard::new();
        assert!(
            guard
                .shown_with("tool", &reads("a.rs", text("one")))
                .is_empty()
        );
    }

    #[tokio::test]
    async fn what_the_diff_was_made_from_replaces_what_the_card_saw() {
        // The card's read finished first; the diff's own read, of an older file, finishes after.
        let guard = ApprovalGuard::new();
        guard.shown_with("tool", &reads("a.rs", text("two")));
        guard.made_from("tool", &reads("a.rs", text("one")));
        let files = Arc::new(Files::default());
        files.set("a.rs", text("two"));
        guard.bind(files);
        let changed = guard.changed_since_shown("tool").await;
        assert_eq!(
            changed,
            ["a.rs"],
            "the diff the person saw is of the file as it was"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_workspace_that_never_answers_does_not_hold_the_answer_up_and_it_stands() {
        struct Hung;
        impl SessionFiles for Hung {
            fn read<'a>(&'a self, _path: &'a str) -> BoxFuture<'a, FileRead> {
                Box::pin(std::future::pending())
            }
            fn git_diff<'a>(&'a self, _paths: &'a [String]) -> BoxFuture<'a, GitDiff> {
                Box::pin(std::future::pending())
            }
        }
        let guard = ApprovalGuard::new();
        guard.bind(Arc::new(Hung));
        guard.made_from("tool", &reads("a.rs", text("one")));
        let started = tokio::time::Instant::now();
        assert!(guard.changed_since_shown("tool").await.is_empty());
        assert_eq!(started.elapsed(), ANSWER_CHECK_BUDGET);
    }

    #[test]
    fn a_settled_call_is_forgotten() {
        let guard = ApprovalGuard::new();
        guard.made_from("tool", &reads("a.rs", text("one")));
        guard.forget("tool");
        assert!(guard.lock().is_empty());
    }
}
