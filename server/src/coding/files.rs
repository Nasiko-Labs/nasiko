//! What a turn's event stream can learn from the session's workspace (TECH-2026-019 §7, §8): one
//! file's content, to make an edit's diff exact, and git's diff of the paths an edit touched, for
//! an agent that sent no diff. A harness session answers through its sandbox's shim
//! (`sessions::files::ShimFiles`); a turn without a [`SessionFiles`] keeps its diffs as the agent
//! sent them.
//!
//! [`SessionCommands`] is the other half: writes and commands the agent asks Nasiko to do for it
//! (TECH-2026-019 §4, ACP client methods), through the same shim.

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

/// Most paths one [`SessionFiles::git_diff`] answers for. A caller that asks about more is told
/// nothing about the rest, and must not read their absence as "unchanged".
pub const GIT_DIFF_PATH_LIMIT: usize = 200;

/// Read-only access to the session's workspace. Never fails: what can't be read is
/// [`FileRead::Unreadable`] or [`GitDiff::Unavailable`], and the stream carries on without it.
pub trait SessionFiles: Send + Sync {
    fn read<'a>(&'a self, path: &'a str) -> BoxFuture<'a, FileRead>;
    fn git_diff<'a>(&'a self, paths: &'a [String]) -> BoxFuture<'a, GitDiff>;
}

/// A command to run in the session's workspace on the agent's behalf (ACP `terminal/create`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSpec {
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Where to run it; `None` is the workspace.
    pub cwd: Option<String>,
    /// Output kept, in bytes, cut from the front; `None` takes the sandbox's default.
    pub output_byte_limit: Option<u64>,
    /// The agent's request that asks for it (its JSON-RPC id), so the same request handed over
    /// again starts one command; `None` when it is not known.
    pub once_key: Option<String>,
}

/// How a command ended: an exit code, or the signal that stopped it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct TerminalExit {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

/// What a command has written so far: one stream in the order written, the 1-based lines that
/// came from stderr, and how it ended once it has.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalOutput {
    pub output: String,
    pub truncated: bool,
    pub stderr_lines: Vec<usize>,
    pub exit: Option<TerminalExit>,
}

/// Writes and commands in the session's workspace, done for the agent once the mode allows them
/// (ACP `fs/write_text_file`, `terminal/*`). Every call says why it failed, as text the agent sees.
pub trait SessionCommands: Send + Sync {
    fn write<'a>(&'a self, path: &'a str, content: &'a str) -> BoxFuture<'a, Result<(), String>>;
    /// Start `spec`; its terminal id.
    fn create_terminal<'a>(
        &'a self,
        spec: &'a TerminalSpec,
    ) -> BoxFuture<'a, Result<String, String>>;
    fn terminal_output<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<TerminalOutput, String>>;
    /// How the command ended, waiting a while for it; `None` while it still runs.
    fn wait_terminal<'a>(
        &'a self,
        id: &'a str,
    ) -> BoxFuture<'a, Result<Option<TerminalExit>, String>>;
    fn kill_terminal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    fn release_terminal<'a>(&'a self, id: &'a str) -> BoxFuture<'a, Result<(), String>>;
    /// The terminal the agent's request `once_key` started here already, if any. `None` from a
    /// workspace that cannot tell.
    fn started_terminal<'a>(&'a self, once_key: &'a str) -> BoxFuture<'a, Option<String>> {
        let _ = once_key;
        Box::pin(async { None })
    }
}
