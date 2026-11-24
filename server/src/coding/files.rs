//! What a turn's event stream can learn from the session's workspace (TECH-2026-019 §7, §8): one
//! file's content, to make an edit's diff exact, and git's diff of the paths an edit touched, for
//! an agent that sent no diff. A harness session answers through its sandbox's shim
//! (`sessions::files::ShimFiles`); a turn without a [`SessionFiles`] keeps its diffs as the agent
//! sent them.

use futures::future::BoxFuture;

pub use super::args::FileRead;

/// What git said about some paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitDiff {
    /// The paths' changes against `HEAD`, new files included; empty when nothing changed.
    Patch { patch: String, truncated: bool },
    /// The workspace isn't a git repository.
    NoRepo,
    /// The sandbox couldn't answer: a shim from before these reads, or an error.
    Unavailable,
}

/// Read-only access to the session's workspace. Never fails: what can't be read is
/// [`FileRead::Unreadable`] or [`GitDiff::Unavailable`], and the stream carries on without it.
pub trait SessionFiles: Send + Sync {
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FileRead>;
    fn git_diff<'a>(&'a self, paths: &'a [String]) -> BoxFuture<'a, GitDiff>;
}
