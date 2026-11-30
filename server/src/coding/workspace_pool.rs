//! The reads a turn's stream asks of the session's workspace, run beside the stream instead of in
//! it (TECH-2026-019 §7, §8).
//!
//! A read waits on the sandbox's shim for up to 5 s and a git diff for up to 25 s, and the shim
//! may be slow or hung. The stream's loop never awaits one: it hands the work to a
//! [`WorkspacePool`], keeps taking the turn's events, and folds each answer in when it arrives,
//! so reply text, tool events and the approval card go out on time and `seq` still counts in
//! sending order (every event is made by the stream's one task).
//!
//! The pool's load on the sandbox is bounded: at most [`READS_IN_FLIGHT`] file reads and one git
//! diff at a time. Git diffs run one at a time in the order asked, because each one replaces the
//! "Changes" panel's entries for its files with git's view *then*; an older answer arriving after
//! a newer one would put the panel back.
//!
//! The pool owns its in-flight work as futures, so dropping it (the stream ended, or its consumer
//! went away) cancels every read.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use uuid::Uuid;

use super::events::FileWork;
use super::files::{FileRead, GitDiff, SessionFiles};

/// Most file reads in flight at once for one turn.
const READS_IN_FLIGHT: usize = 4;

/// What a piece of [`FileWork`] found.
pub(super) enum Finished {
    /// The files of a call's diff, read to make it exact.
    Read {
        tool_id: String,
        reads: HashMap<String, FileRead>,
    },
    /// The files of a call's diff as they are when its approval card is shown.
    Check {
        tool_id: String,
        hitl_id: Uuid,
        reads: HashMap<String, FileRead>,
    },
    /// Git's diff of the paths an edit touched.
    GitDiff {
        tool_id: String,
        paths: Vec<String>,
        diff: GitDiff,
    },
}

/// A file read waiting its turn.
struct ReadJob {
    tool_id: String,
    /// Set when the read is an approval's [`Finished::Check`].
    hitl_id: Option<Uuid>,
    paths: Vec<String>,
}

pub(super) struct WorkspacePool {
    files: Option<Arc<dyn SessionFiles>>,
    reads: VecDeque<ReadJob>,
    diffs: VecDeque<(String, Vec<String>)>,
    reading: FuturesUnordered<BoxFuture<'static, Finished>>,
    diffing: FuturesUnordered<BoxFuture<'static, Finished>>,
}

impl WorkspacePool {
    /// A pool over `files`; without a workspace, work is dropped.
    pub(super) fn new(files: Option<Arc<dyn SessionFiles>>) -> Self {
        Self {
            files,
            reads: VecDeque::new(),
            diffs: VecDeque::new(),
            reading: FuturesUnordered::new(),
            diffing: FuturesUnordered::new(),
        }
    }

    /// Queue `work`, oldest first.
    pub(super) fn push(&mut self, work: Vec<FileWork>) {
        if self.files.is_none() {
            return;
        }
        for item in work {
            match item {
                FileWork::Read { tool_id, paths } => self.reads.push_back(ReadJob {
                    tool_id,
                    hitl_id: None,
                    paths,
                }),
                FileWork::Check {
                    tool_id,
                    hitl_id,
                    paths,
                } => self.reads.push_back(ReadJob {
                    tool_id,
                    hitl_id: Some(hitl_id),
                    paths,
                }),
                FileWork::GitDiff { tool_id, paths } => self.diffs.push_back((tool_id, paths)),
            }
        }
    }

    /// Whether nothing is queued or running.
    pub(super) fn is_idle(&self) -> bool {
        self.reads.is_empty()
            && self.diffs.is_empty()
            && self.reading.is_empty()
            && self.diffing.is_empty()
    }

    /// The next piece of work to finish, starting queued work as room allows; `None` when the
    /// pool is idle. Safe to drop and call again: nothing is lost.
    pub(super) async fn next(&mut self) -> Option<Finished> {
        self.start_ready();
        tokio::select! {
            biased;
            Some(done) = self.diffing.next(), if !self.diffing.is_empty() => Some(done),
            Some(done) = self.reading.next(), if !self.reading.is_empty() => Some(done),
            else => None,
        }
    }

    /// The turn is over. Reads, which only decorate, are dropped; the git diffs, which keep the
    /// "Changes" panel's last state, are waited for up to `grace`. What finished, and whether any
    /// git diff did not.
    pub(super) async fn finish(&mut self, grace: Duration) -> (Vec<Finished>, bool) {
        self.reads.clear();
        self.reading = FuturesUnordered::new();
        if self.diffs.is_empty() && self.diffing.is_empty() {
            return (Vec::new(), false);
        }
        let mut done = Vec::new();
        let drained = tokio::time::timeout(grace, async {
            loop {
                self.start_ready();
                match self.diffing.next().await {
                    Some(finished) => done.push(finished),
                    None => break,
                }
            }
        })
        .await
        .is_ok();
        (done, !drained)
    }

    /// Start queued work that fits: reads up to [`READS_IN_FLIGHT`], and the next git diff once
    /// none is running.
    fn start_ready(&mut self) {
        let Some(files) = self.files.clone() else {
            return;
        };
        while self.reading.len() < READS_IN_FLIGHT
            && let Some(job) = self.reads.pop_front()
        {
            self.reading.push(read_files(files.clone(), job));
        }
        if self.diffing.is_empty()
            && let Some((tool_id, paths)) = self.diffs.pop_front()
        {
            self.diffing.push(diff_files(files, tool_id, paths));
        }
    }
}

/// Read each of the job's files, one after another, so a call never has more than one read in
/// flight.
fn read_files(files: Arc<dyn SessionFiles>, job: ReadJob) -> BoxFuture<'static, Finished> {
    Box::pin(async move {
        let mut reads = HashMap::new();
        for path in job.paths {
            let read = files.read(&path).await;
            reads.insert(path, read);
        }
        match job.hitl_id {
            Some(hitl_id) => Finished::Check {
                tool_id: job.tool_id,
                hitl_id,
                reads,
            },
            None => Finished::Read {
                tool_id: job.tool_id,
                reads,
            },
        }
    })
}

fn diff_files(
    files: Arc<dyn SessionFiles>,
    tool_id: String,
    paths: Vec<String>,
) -> BoxFuture<'static, Finished> {
    Box::pin(async move {
        let diff = files.git_diff(&paths).await;
        Finished::GitDiff {
            tool_id,
            paths,
            diff,
        }
    })
}
