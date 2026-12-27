//! A subagent's whole transcript, read on demand from the files its harness keeps in the
//! session's sandbox. Nasiko stores only a subagent's task, its tool calls and its report
//! (`coding::subagents`); the conversation itself is the harness's, so it is read where the harness
//! wrote it, through the sandbox's shim, and nothing more is stored.
//!
//! A subagent is named by the id the turn's `subagent` events carry (its ACP session id), never by
//! a path. [`SubagentRef::parse`] reads the harness's own id out of it, strictly, and the path is
//! built here, in the harness's `home`: the one place in it this reads, and only the named
//! subagent's file. Where each harness keeps one:
//!
//! - Claude Code: `home/.claude/projects/<cwd slug>/<session>/subagents/agent-<agent id>.jsonl`
//!   ([`claude_code`]);
//! - Codex: `home/.codex/sessions/YYYY/MM/DD/rollout-<time>-<thread>.jsonl` ([`codex`]);
//! - OpenCode 1.19 keeps its sessions in a SQLite database
//!   (`home/.local/share/opencode/opencode.db`, written through a WAL), which is not read here:
//!   [`TranscriptError::Unavailable`].
//!
//! Each format is read into one shape ([`entries`]), masked and cut to a budget.

mod claude_code;
mod codex;
mod entries;

use std::time::Duration;

use futures::StreamExt;
use uuid::Uuid;

pub(crate) use entries::Entry;
use entries::TranscriptBuilder;

use super::files::{BrowseError, ShimFiles};
use crate::coding::proxy::CodingAgentKind;

/// Longest subagent id taken, in bytes.
const MAX_ID_BYTES: usize = 256;
/// Most bytes of a transcript file read; past it the transcript is `truncated`.
const MAX_READ_BYTES: usize = 8 * 1024 * 1024;
/// How long finding and reading a transcript may take, every shim request included. (The shim
/// client allows a Files panel download ten minutes.)
const READ_TIMEOUT: Duration = Duration::from_secs(30);

/// A subagent as its harness's files name it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SubagentRef {
    /// Claude Code's agent id.
    ClaudeCode { agent_id: String },
    /// The Codex thread the subagent runs as.
    Codex { thread: Uuid },
}

impl SubagentRef {
    /// The subagent the child session `subagent_id` of a `kind` session is. `BadId` for an id that
    /// is not one of that harness's (or holds anything but ASCII letters, digits, `-`, `_` and
    /// `:`); `Unavailable` for a harness whose transcripts are not read.
    pub(crate) fn parse(kind: CodingAgentKind, subagent_id: &str) -> Result<Self, TranscriptError> {
        if !is_id(subagent_id) {
            return Err(TranscriptError::BadId);
        }
        match kind {
            CodingAgentKind::ClaudeCode => claude_code::agent_id(subagent_id)
                .map(|agent_id| Self::ClaudeCode {
                    agent_id: agent_id.to_owned(),
                })
                .ok_or(TranscriptError::BadId),
            CodingAgentKind::Codex => codex::thread(subagent_id)
                .map(|thread| Self::Codex { thread })
                .ok_or(TranscriptError::BadId),
            CodingAgentKind::OpenCode | CodingAgentKind::Nasiko => {
                Err(TranscriptError::Unavailable)
            }
        }
    }
}

/// A subagent's transcript as the route answers it.
#[derive(Debug)]
pub(crate) struct Transcript {
    pub(crate) entries: Vec<Entry>,
    /// Part of the transcript is not here: the file, or what was read of it, was past the budget.
    pub(crate) truncated: bool,
}

/// Why there is no transcript to show.
#[derive(Debug)]
pub(crate) enum TranscriptError {
    /// The id is not one this harness gives a subagent.
    BadId,
    /// The harness kept no transcript under that id (or none the session's sandbox still has).
    NotFound,
    /// This harness's transcripts are not read.
    Unavailable,
    /// The transcript is larger than the shim sends.
    TooLarge,
    /// The sandbox could not be asked.
    Sandbox(BrowseError),
}

/// What Claude Code files a session's subagents under.
#[derive(Clone, Copy)]
pub(crate) struct SessionNames<'a> {
    /// The session's ACP session id, once a turn has opened one.
    pub(crate) root: Option<&'a str>,
    /// The session's folder where several share a sandbox, which its working directory ends in.
    pub(crate) own_folder: &'a str,
}

/// The transcript of `subagent`, one of the session `session` names, read through `shim` within
/// [`READ_TIMEOUT`].
pub(crate) async fn read(
    shim: &ShimFiles,
    session: SessionNames<'_>,
    subagent: &SubagentRef,
) -> Result<Transcript, TranscriptError> {
    tokio::time::timeout(READ_TIMEOUT, read_untimed(shim, session, subagent))
        .await
        .unwrap_or_else(|_| {
            Err(TranscriptError::Sandbox(BrowseError::Failed(
                "reading the transcript took too long".to_owned(),
            )))
        })
}

async fn read_untimed(
    shim: &ShimFiles,
    session: SessionNames<'_>,
    subagent: &SubagentRef,
) -> Result<Transcript, TranscriptError> {
    let file = match subagent {
        SubagentRef::ClaudeCode { agent_id } => {
            let root = session
                .root
                .filter(|root| is_id(root))
                .ok_or(TranscriptError::NotFound)?;
            claude_code::open(shim, session.own_folder, root, agent_id).await?
        }
        SubagentRef::Codex { thread } => codex::open(shim, *thread).await?,
    };
    let (text, cut) = read_head(file).await?;
    let mut builder = TranscriptBuilder::default();
    match subagent {
        SubagentRef::ClaudeCode { .. } => claude_code::read_into(&text, &mut builder),
        SubagentRef::Codex { .. } => codex::read_into(&text, &mut builder),
    }
    let (entries, full) = builder.finish();
    Ok(Transcript {
        entries,
        truncated: full || cut,
    })
}

/// Whether `id` could be a harness's id: ASCII letters, digits, `-`, `_` and `:`, never empty or
/// too long, so it can never leave a folder or name another.
fn is_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':'))
}

/// Whether `name` (an entry of a listing) is one path component: no separator, not `.` or `..`.
fn is_path_component(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// The file at `path` in the workspace, opened to be read; `None` when there is no file there, or
/// only a link the shim will not follow (one leading out of the workspace).
async fn open_file(
    shim: &ShimFiles,
    path: &str,
) -> Result<Option<reqwest::Response>, TranscriptError> {
    match shim.download(path).await {
        Ok(file) => Ok(Some(file)),
        Err(BrowseError::NotFound | BrowseError::NotAFile | BrowseError::BadPath) => Ok(None),
        Err(BrowseError::TooLarge) => Err(TranscriptError::TooLarge),
        Err(e) => Err(TranscriptError::Sandbox(e)),
    }
}

/// The text of `file`'s first [`MAX_READ_BYTES`], and whether there was more. A line the cut runs
/// through is left out by the readers, which skip what does not parse.
async fn read_head(file: reqwest::Response) -> Result<(String, bool), TranscriptError> {
    let failed = |e: reqwest::Error| {
        TranscriptError::Sandbox(BrowseError::Failed(format!(
            "the transcript could not be read: {e}"
        )))
    };
    let mut bytes = Vec::new();
    let mut stream = file.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(failed)?;
        let room = MAX_READ_BYTES - bytes.len();
        if chunk.len() > room {
            bytes.extend_from_slice(&chunk[..room]);
            return Ok((String::from_utf8_lossy(&bytes).into_owned(), true));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok((String::from_utf8_lossy(&bytes).into_owned(), false))
}

#[cfg(test)]
mod tests;
