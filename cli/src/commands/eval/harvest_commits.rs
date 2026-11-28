//! `nasiko eval local harvest-commits`: a repository's own commit history → candidate tasks.
//!
//! For a repository with no Claude Code sessions: every single-parent commit reachable from
//! `HEAD` that is not a merge under another name, changes code and its tests, has a fix small
//! enough to be one piece of work, and whose message says enough to state a problem, becomes
//! a candidate task for the same later steps a session's task goes through. The shared
//! harvest steps (`nasiko_evals::harvest`) classify and draft; this module lists the commits,
//! asks local git for what those steps need, and counts what each commit turned out to be.
//!
//! One rule reads words only: a commit with one parent is a merge when its subject says so.
//! The funnel therefore counts those commits apart ([`MergesBySubject`]) and says how many of
//! them every other rule would have kept, so a user can check the rule on their own history.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::Result;
use chrono::{DateTime, Utc};
use nasiko_evals::diff::{DiffError, SplitPatch};
use nasiko_evals::harvest::{self, CommitOutcome, HistoryCommit, Linked};
use nasiko_evals::{TaskInstance, TaskStatus};

use super::git::Repo;
use super::harvest::{Redo, split_inline_tests, write_task};
use super::store::{HarvestLedger, Store};

/// Inputs of one commit-history harvest.
pub struct HarvestCommitsArgs {
    pub repo: PathBuf,
    /// Only commits made at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Look no further back than the commit that makes this many usable tasks, newest first.
    /// Tasks of an earlier harvest count, so the same command run twice adds nothing; rejected
    /// ones do not, so the same command run after `rewrite` rejected some replaces them.
    pub max_tasks: Option<usize>,
    /// Look at commits again even if an earlier harvest already did.
    pub redo: Redo,
    pub writes: Writes,
}

/// Whether a harvest saves what it finds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    Save,
    /// Count and list only: no task and no ledger entry is written.
    DryRun,
}

/// A commit that became a candidate task (in a dry run: would become one).
pub struct CommitTask {
    pub instance_id: String,
    pub committed_at: DateTime<Utc>,
    pub subject: String,
    /// Its fix changes more lines outside Rust than in it. The size limit counts Rust lines
    /// only and the hidden tests judge Rust only, so such a task asks for more than it grades.
    pub fix_mostly_outside_rust: bool,
}

/// The commits with one parent that only their subject turned away as merges
/// ([`harvest::is_merge_by_subject`]), among those counted as
/// [`CommitOutcome::MergeOrRoot`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MergesBySubject {
    pub total: usize,
    /// Of those, the commits every other rule would have kept: what the subject rule costs
    /// wherever it is wrong about a commit.
    pub otherwise_tasks: usize,
    /// Of those, the commits whose change git could not give: what they would be is unknown.
    pub unread: usize,
}

impl MergesBySubject {
    /// Counts one such commit; `without_the_rule` is what it would be had its subject not
    /// been read, or `None` when its change could not be read.
    fn record(&mut self, without_the_rule: Option<CommitOutcome>) {
        self.total += 1;
        match without_the_rule {
            Some(CommitOutcome::Task) => self.otherwise_tasks += 1,
            Some(_) => {}
            None => self.unread += 1,
        }
    }

    /// `  (82 by subject alone; 4 of those pass every other rule)`.
    fn note(&self) -> String {
        if self.total == 0 {
            return "  (0 by subject alone)".to_string();
        }
        let unread = match self.unread {
            0 => String::new(),
            unread => format!(", {unread} could not be read"),
        };
        format!(
            "  ({} by subject alone; {} of those pass every other rule{unread})",
            self.total, self.otherwise_tasks
        )
    }
}

/// Result of one commit-history harvest: what every commit turned out to be.
pub struct CommitHarvestSummary {
    pub repo: String,
    /// The `--since` the listing was cut at.
    pub since: Option<DateTime<Utc>>,
    /// The clone is shallow: its history ends where it was cut, not where the project began.
    pub shallow: bool,
    /// Commits reachable from `HEAD`, within `--since`.
    pub commits_listed: usize,
    /// Left alone: an earlier harvest already looked at them.
    pub skipped_seen: usize,
    /// Left alone: a task on disk already covers the commit (it is the commit the task ends in,
    /// or one of the earlier commits of a session's task).
    pub already_tasks: usize,
    /// Tasks on disk whose commits could not be listed from their base commit to the one they
    /// end in. Only that last commit is known to be covered: an earlier one may be harvested
    /// again as a task of its own.
    pub unread_task_ranges: usize,
    /// The commits looked at this time, by what they turned out to be.
    pub outcomes: BTreeMap<CommitOutcome, usize>,
    /// How many of the merge-or-first commits a text rule alone turned away.
    pub merges_by_subject: MergesBySubject,
    /// How many of the thin-message commits name an issue or pull request.
    pub thin_naming_an_issue: usize,
    /// How many of the new tasks have a message long enough to likely survive the rewrite.
    pub detailed_messages: usize,
    pub new_tasks: Vec<CommitTask>,
    /// The `--max` that ended the walk before the oldest listed commit, when it did.
    pub stopped_at_max: Option<usize>,
    pub writes: Writes,
}

impl CommitHarvestSummary {
    fn new(repo: &str, writes: Writes) -> Self {
        Self {
            repo: repo.to_string(),
            since: None,
            shallow: false,
            commits_listed: 0,
            skipped_seen: 0,
            already_tasks: 0,
            unread_task_ranges: 0,
            outcomes: BTreeMap::new(),
            merges_by_subject: MergesBySubject::default(),
            thin_naming_an_issue: 0,
            detailed_messages: 0,
            new_tasks: Vec::new(),
            stopped_at_max: None,
            writes,
        }
    }

    /// Counts one commit looked at this time, and what its message says about its chances.
    fn record(&mut self, commit: &HistoryCommit, outcome: CommitOutcome) {
        *self.outcomes.entry(outcome).or_default() += 1;
        match outcome {
            CommitOutcome::Task => {
                self.detailed_messages +=
                    usize::from(harvest::is_detailed_message(&commit.message));
            }
            CommitOutcome::ThinMessage => {
                self.thin_naming_an_issue +=
                    usize::from(harvest::references_issue(&commit.message));
            }
            _ => {}
        }
    }

    fn count(&self, outcome: CommitOutcome) -> usize {
        self.outcomes.get(&outcome).copied().unwrap_or_default()
    }

    /// Commits looked at this time: the top of the funnel.
    pub fn commits_scanned(&self) -> usize {
        self.outcomes.values().sum()
    }

    /// `demo: 120 commits reachable from HEAD since 2025-01-01`.
    pub fn headline(&self) -> String {
        let since = self
            .since
            .map(|since| format!(" since {}", since.format("%Y-%m-%d")))
            .unwrap_or_default();
        format!(
            "{}: {} reachable from HEAD{since}",
            self.repo,
            counted(self.commits_listed, "commit")
        )
    }

    /// The funnel as lines: every outcome with its count, in the order a commit is judged.
    pub fn funnel(&self) -> String {
        let became = match self.writes {
            Writes::Save => "became a candidate task",
            Writes::DryRun => "would become a candidate task",
        };
        let thin = self.note(
            CommitOutcome::ThinMessage,
            self.thin_naming_an_issue,
            "name an issue or pull request",
        );
        let detailed = self.candidates_note();
        let by_subject = match self.count(CommitOutcome::MergeOrRoot) {
            0 => String::new(),
            _ => self.merges_by_subject.note(),
        };
        let large_fix = large_fix_label();
        let mut lines = String::new();
        if self.skipped_seen > 0 {
            lines += &funnel_row("already harvested", self.skipped_seen, "");
        }
        if self.already_tasks > 0 {
            lines += &funnel_row("already a task", self.already_tasks, "");
        }
        if self.unread_task_ranges > 0 {
            lines += &funnel_row(
                "tasks whose commits are unknown",
                self.unread_task_ranges,
                "  (only the last commit of each is left alone)",
            );
        }
        lines += &funnel_row("commits scanned", self.commits_scanned(), "");
        for (outcome, label, note) in [
            (
                CommitOutcome::MergeOrRoot,
                "merge or first commit",
                by_subject.as_str(),
            ),
            (CommitOutcome::TooLarge, "too many files", ""),
            (CommitOutcome::NoCodeChange, "no Rust code change", ""),
            (CommitOutcome::NoTests, "no tests", ""),
            (CommitOutcome::FixTooLarge, large_fix.as_str(), ""),
            (
                CommitOutcome::ThinMessage,
                "message too short",
                thin.as_str(),
            ),
            (CommitOutcome::IdTaken, "task id taken", ""),
            (CommitOutcome::Unreadable, "could not be read", ""),
            (CommitOutcome::Task, became, detailed.as_str()),
        ] {
            // A clash of ids is too rare to show a row of zeroes for.
            if outcome == CommitOutcome::IdTaken && self.count(outcome) == 0 {
                continue;
            }
            lines += &funnel_row(&format!("  {label}"), self.count(outcome), note);
        }
        lines
    }

    /// What the candidates' row says after its count: how many have a detailed message, and,
    /// when there are any, how many have a fix mostly outside Rust
    /// ([`CommitTask::fix_mostly_outside_rust`]). Nothing for an empty row.
    fn candidates_note(&self) -> String {
        if self.count(CommitOutcome::Task) == 0 {
            return String::new();
        }
        let outside_rust = self
            .new_tasks
            .iter()
            .filter(|task| task.fix_mostly_outside_rust)
            .count();
        let outside_rust = match outside_rust {
            0 => String::new(),
            count => format!("; {count} with a fix mostly outside Rust"),
        };
        format!(
            "  ({} with a detailed message{outside_rust})",
            self.detailed_messages
        )
    }

    /// `  (3 name an issue)` for a row that has commits; nothing for an empty one.
    fn note(&self, row: CommitOutcome, count: usize, what: &str) -> String {
        if self.count(row) == 0 {
            String::new()
        } else {
            format!("  ({count} {what})")
        }
    }
}

fn funnel_row(label: &str, count: usize, note: &str) -> String {
    format!("  {label:<32} {count:>6}{note}\n")
}

/// The funnel's name for [`CommitOutcome::FixTooLarge`]. It says "Rust" because only the
/// Rust lines of a fix are counted ([`harvest::fix_lines`]).
fn large_fix_label() -> String {
    format!("Rust fix over {} lines", harvest::MAX_FIX_LINES)
}

/// `1 commit`, `2 commits`.
pub fn counted(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// Reads the repo's history and writes a candidate task for every commit that can be one.
pub fn harvest_commits(store: &Store, args: &HarvestCommitsArgs) -> Result<CommitHarvestSummary> {
    let repo = Repo::open(&args.repo)?;
    let slug = repo.slug();
    let history = repo.history(args.since)?;
    let on_disk = TasksOnDisk::load(store, &repo)?;
    let mut walk = Walk {
        redo: args.redo,
        ledger: store.load_ledger(&slug)?,
        summary: CommitHarvestSummary {
            since: args.since,
            shallow: repo.is_shallow()?,
            commits_listed: history.len(),
            unread_task_ranges: on_disk.unread_ranges,
            ..CommitHarvestSummary::new(&slug, args.writes)
        },
        usable_tasks: 0,
        harvester: CommitHarvester {
            store,
            repo_full_name: repo.full_name(),
            repo,
            writes: args.writes,
            on_disk,
            new_tasks: Vec::new(),
        },
    };
    let _status = nasiko_utils::term::start_status(format!("reading {} commits", history.len()));
    for commit in &history {
        if args.max_tasks.is_some_and(|max| walk.usable_tasks >= max) {
            walk.summary.stopped_at_max = args.max_tasks;
            break;
        }
        walk.visit(commit)?;
    }
    if args.writes == Writes::Save {
        store.save_ledger(&slug, &walk.ledger)?;
    }
    Ok(CommitHarvestSummary {
        new_tasks: walk.harvester.new_tasks,
        ..walk.summary
    })
}

/// The reproducible tasks that `screen` and `review` leave out because their statement is
/// still a raw commit message: a reviewer's verdict must be on what a model will be shown.
pub fn awaiting_rewrite(store: &Store) -> Result<Vec<String>> {
    Ok(store
        .tasks()?
        .into_iter()
        .filter(|t| t.x_nasiko.status == TaskStatus::Reproducible && t.x_nasiko.needs_rewrite())
        .map(|t| t.instance_id)
        .collect())
}

/// A commit's key in the repo's harvest ledger, which it shares with sessions (keyed by their
/// id).
fn ledger_key(sha: &str) -> String {
    format!("commit:{sha}")
}

/// One pass over the history, newest commit first: what is known of each commit from earlier
/// harvests, and what this one adds.
struct Walk<'a> {
    redo: Redo,
    /// Every commit an earlier harvest looked at, with what it turned out to be.
    ledger: HarvestLedger,
    summary: CommitHarvestSummary,
    /// Commits passed so far that are a task `--max` counts: saved by this harvest or an
    /// earlier one, and not rejected since.
    usable_tasks: usize,
    harvester: CommitHarvester<'a>,
}

impl Walk<'_> {
    /// Gives one commit its outcome: left alone when an earlier harvest saw it or a task for it
    /// exists, harvested otherwise.
    fn visit(&mut self, commit: &HistoryCommit) -> Result<()> {
        let key = ledger_key(&commit.sha);
        let on_disk = &self.harvester.on_disk;
        if self.redo == Redo::Skip && self.ledger.contains_key(&key) {
            self.summary.skipped_seen += 1;
            self.usable_tasks += usize::from(on_disk.has_usable_task(&commit.sha));
            return Ok(());
        }
        let outcome = if on_disk.has_task(&commit.sha) {
            self.summary.already_tasks += 1;
            self.usable_tasks += usize::from(on_disk.has_usable_task(&commit.sha));
            CommitOutcome::Task
        } else {
            let outcome = self.harvester.harvest(commit)?;
            self.summary.record(commit, outcome);
            self.audit_subject_rule(commit);
            self.usable_tasks += usize::from(outcome == CommitOutcome::Task);
            outcome
        };
        self.ledger.insert(key, outcome.label().to_string());
        Ok(())
    }

    /// For a commit its subject alone turned away as a merge: counts it, with what it would
    /// have been otherwise. The outcome stays a merge; this only shows what the rule cost.
    fn audit_subject_rule(&mut self, commit: &HistoryCommit) {
        if harvest::is_merge_by_subject(commit) {
            let without_the_rule = self.harvester.without_the_subject_rule(commit);
            self.summary.merges_by_subject.record(without_the_rule);
        }
    }
}

/// What is already under `tasks/`, so that no commit becomes a second task.
struct TasksOnDisk {
    ids: BTreeSet<String>,
    /// Every commit a task's fix is made of: those after its base commit, up to the one it
    /// ends in. A session's task can span several, and none of them must be harvested again
    /// from the history as a task of its own.
    covered_commits: BTreeSet<String>,
    /// The commit each task that was not rejected ends in: one per task.
    usable_gold_commits: BTreeSet<String>,
    /// Tasks of this repository whose commits git could not list
    /// ([`CommitHarvestSummary::unread_task_ranges`]).
    unread_ranges: usize,
}

impl TasksOnDisk {
    fn load(store: &Store, repo: &Repo) -> Result<Self> {
        let tasks = store.tasks()?;
        let usable = tasks
            .iter()
            .filter(|t| t.x_nasiko.status != TaskStatus::Rejected);
        let mut on_disk = Self {
            ids: tasks.iter().map(|t| t.instance_id.clone()).collect(),
            covered_commits: BTreeSet::new(),
            usable_gold_commits: usable.map(|t| t.x_nasiko.gold_commit.clone()).collect(),
            unread_ranges: 0,
        };
        for task in &tasks {
            on_disk.cover(repo, task);
        }
        Ok(on_disk)
    }

    /// Notes the commits of one task. When git cannot list them, only the commit the task
    /// ends in is noted and the task is counted as unread, unless neither end of it is in this
    /// repository: the task is then another repository's, and nothing here is its.
    fn cover(&mut self, repo: &Repo, task: &TaskInstance) {
        let (base, gold) = (&task.base_commit, &task.x_nasiko.gold_commit);
        self.covered_commits.insert(gold.clone());
        match repo.commits_between(base, gold) {
            Ok(commits) => self.covered_commits.extend(commits),
            Err(_) if !repo.has_commit(gold) && !repo.has_commit(base) => {}
            Err(e) => {
                eprintln!(
                    "warning: task {}: the commits it covers could not be listed: {e:#}",
                    task.instance_id
                );
                self.unread_ranges += 1;
            }
        }
    }

    fn has_task(&self, sha: &str) -> bool {
        self.covered_commits.contains(sha)
    }

    /// Whether a task that `--max` asks for ends in this commit. A rejected task still stops
    /// its commits from being harvested again, but is not one of them; and a task of several
    /// commits is one task, counted at its last commit.
    fn has_usable_task(&self, sha: &str) -> bool {
        self.usable_gold_commits.contains(sha)
    }
}

/// Turns commits into saved tasks, one at a time.
struct CommitHarvester<'a> {
    store: &'a Store,
    repo: Repo,
    repo_full_name: String,
    writes: Writes,
    on_disk: TasksOnDisk,
    /// The tasks made so far, newest commit first.
    new_tasks: Vec<CommitTask>,
}

impl CommitHarvester<'_> {
    /// What the commit turned out to be. A task is saved (unless this is a dry run) and added
    /// to `new_tasks`. A commit git cannot read is an outcome with a warning; only a failed
    /// save is an error.
    fn harvest(&mut self, commit: &HistoryCommit) -> Result<CommitOutcome> {
        let drafted = match draft(&self.repo, &self.repo_full_name, commit) {
            Ok(drafted) => drafted,
            Err(NotDrafted::Verdict(outcome)) => return Ok(outcome),
            Err(NotDrafted::Failed(e)) => {
                eprintln!("warning: commit {}: {e:#}", commit.sha);
                return Ok(CommitOutcome::Unreadable);
            }
        };
        let instance_id = drafted.task.instance_id.clone();
        // Ids carry eight sha characters, so two commits can share one; the second is skipped
        // rather than written over the first.
        if !self.on_disk.ids.insert(instance_id.clone()) {
            eprintln!(
                "warning: commit {}: its task id {instance_id} is taken by another commit",
                commit.sha
            );
            return Ok(CommitOutcome::IdTaken);
        }
        if self.writes == Writes::Save {
            let stand_in_session = drafted.linked.slice.clone();
            write_task(self.store, &drafted.task, &stand_in_session, drafted.linked)?;
        }
        self.new_tasks.push(CommitTask {
            instance_id,
            committed_at: commit.committed_at,
            subject: commit.subject().to_string(),
            fix_mostly_outside_rust: drafted.fix_mostly_outside_rust,
        });
        Ok(CommitOutcome::Task)
    }

    /// What a commit that its subject turned away would be by its change alone:
    /// [`CommitOutcome::Task`] when every other rule keeps it. `None` when git or the diff
    /// failed, with a warning: then nothing is known, and nothing is guessed.
    fn without_the_subject_rule(&self, commit: &HistoryCommit) -> Option<CommitOutcome> {
        let [parent] = commit.parents.as_slice() else {
            return Some(CommitOutcome::MergeOrRoot);
        };
        match task_change(&self.repo, parent, commit) {
            Ok(_) => Some(CommitOutcome::Task),
            Err(NotDrafted::Verdict(outcome)) => Some(outcome),
            Err(NotDrafted::Failed(e)) => {
                eprintln!(
                    "warning: commit {}: its change could not be read to check the merge \
                     rule: {e:#}",
                    commit.sha
                );
                None
            }
        }
    }
}

/// A commit's task and the stand-in link it was drafted from.
struct Drafted {
    task: TaskInstance,
    linked: Linked,
    /// [`CommitTask::fix_mostly_outside_rust`].
    fix_mostly_outside_rust: bool,
}

/// Why a commit has no drafted task.
enum NotDrafted {
    /// The commit cannot be a task: this is its outcome.
    Verdict(CommitOutcome),
    /// git or the diff failed, which says nothing about the commit.
    Failed(anyhow::Error),
}

impl From<CommitOutcome> for NotDrafted {
    fn from(outcome: CommitOutcome) -> Self {
        Self::Verdict(outcome)
    }
}

impl From<anyhow::Error> for NotDrafted {
    fn from(error: anyhow::Error) -> Self {
        Self::Failed(error)
    }
}

impl From<DiffError> for NotDrafted {
    fn from(error: DiffError) -> Self {
        Self::Failed(error.into())
    }
}

/// The commit's task, or why there is none.
fn draft(
    repo: &Repo,
    repo_full_name: &str,
    commit: &HistoryCommit,
) -> std::result::Result<Drafted, NotDrafted> {
    let parent = harvest::change_base(commit)?;
    let split = task_change(repo, parent, commit)?;
    let linked = harvest::linked_from_commit(commit, &split)?;
    let fix_mostly_outside_rust =
        harvest::fix_lines_outside_rust(&split) > harvest::fix_lines(&split);
    let task = harvest::draft_task(repo_full_name, &linked, split);
    Ok(Drafted {
        task,
        linked,
        fix_mostly_outside_rust,
    })
}

/// The commit's diff against `parent`, split into fix and tests, when every rule about the
/// change itself keeps it ([`harvest::classify_change`]); else why it is no task. Whether the
/// commit is a merge is the caller's question, not this one's.
fn task_change(
    repo: &Repo,
    parent: &str,
    commit: &HistoryCommit,
) -> std::result::Result<SplitPatch, NotDrafted> {
    let mut split = harvest::split(&repo.diff(parent, &commit.sha)?)?;
    harvest::commit_precheck(&split)?;
    split_inline_tests(repo, parent, &commit.sha, &mut split)?;
    match harvest::classify_change(commit, &split) {
        CommitOutcome::Task => Ok(split),
        outcome => Err(outcome.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::process::Command;

    use nasiko_evals::{EvalLayout, SessionSource, TaskSource};

    use super::super::screen;
    use super::*;

    const LIB: &str = "pub fn b() -> u8 {\n    1\n}\n";
    const CLEAR: &str =
        "Fix b returning the wrong value\n\nCallers of b() got 1 where the documented result is 2.";

    fn git(dir: &Path, args: &[&str]) -> String {
        git_at(dir, args, None)
    }

    /// Runs git, as if at `date` (author and committer) when one is given.
    fn git_at(dir: &Path, args: &[&str], date: Option<&str>) -> String {
        let mut command = Command::new("git");
        command
            .current_dir(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args);
        if let Some(date) = date {
            command
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date);
        }
        let out = command.output().expect("git runs");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// Writes `files`, commits them all with `message`, and returns the new sha.
    fn commit(dir: &Path, files: &[(&str, &str)], message: &str) -> String {
        commit_at(dir, files, message, None)
    }

    fn commit_at(dir: &Path, files: &[(&str, &str)], message: &str, date: Option<&str>) -> String {
        for (path, text) in files {
            let path = dir.join(path);
            fs::create_dir_all(path.parent().expect("a file has a folder")).expect("folder");
            fs::write(path, text).expect("writes");
        }
        git(dir, &["add", "-A"]);
        git_at(dir, &["commit", "-q", "-m", message], date);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// A new repository on `main` with the library as its root commit.
    fn init_repo(dir: &Path) {
        git(dir, &["init", "-q"]);
        git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        commit(dir, &[("src/lib.rs", LIB)], "Add the library with b");
    }

    /// Commits a fix of `b` to return `value` together with a test of it.
    fn commit_fix_with_tests(dir: &Path, value: u8, date: Option<&str>) -> String {
        let lib = format!("pub fn b() -> u8 {{\n    {value}\n}}\n");
        let test = format!("#[test]\nfn b_is_{value}() {{}}\n");
        commit_at(
            dir,
            &[("src/lib.rs", &lib), (&format!("tests/b{value}.rs"), &test)],
            &format!("Fix b returning the wrong value\n\nCallers of b() expect {value}."),
            date,
        )
    }

    fn args_for(repo: &Path, writes: Writes) -> HarvestCommitsArgs {
        HarvestCommitsArgs {
            repo: repo.to_path_buf(),
            since: None,
            max_tasks: None,
            redo: Redo::Skip,
            writes,
        }
    }

    /// The commits a test asserts on.
    struct History {
        fix_with_tests: String,
        tests_only: String,
        code_only: String,
        thin: String,
        merge: String,
    }

    /// A repository whose history has a commit of every kind, oldest first: the root, a fix
    /// with its tests, tests only, code only, a fix with tests under a thin message, and the
    /// merge of a side branch whose one commit is also a fix with tests.
    fn repo_with_history(dir: &Path) -> History {
        init_repo(dir);
        let fix_with_tests = commit(
            dir,
            &[
                ("src/lib.rs", "pub fn b() -> u8 {\n    2\n}\n"),
                ("tests/b.rs", "#[test]\nfn b_is_two() {}\n"),
            ],
            CLEAR,
        );
        let tests_only = commit(
            dir,
            &[("tests/more.rs", "#[test]\nfn still_two() {}\n")],
            "Cover b with one more test of its value",
        );
        let code_only = commit(
            dir,
            &[("src/c.rs", "pub fn c() -> u8 {\n    3\n}\n")],
            "Add c, which callers asked for last week",
        );
        let thin = commit(
            dir,
            &[
                ("src/c.rs", "pub fn c() -> u8 {\n    4\n}\n"),
                ("tests/c.rs", "#[test]\nfn c_is_four() {}\n"),
            ],
            "Fix #7",
        );
        git(dir, &["checkout", "-q", "-b", "side"]);
        commit(
            dir,
            &[
                ("src/d.rs", "pub fn d() -> u8 {\n    5\n}\n"),
                ("tests/d.rs", "#[test]\nfn d_is_five() {}\n"),
            ],
            "Add d so that callers can read the fifth value",
        );
        git(dir, &["checkout", "-q", "main"]);
        git(dir, &["merge", "-q", "--no-ff", "-m", "Merge side", "side"]);
        History {
            fix_with_tests,
            tests_only,
            code_only,
            thin,
            merge: git(dir, &["rev-parse", "HEAD"]),
        }
    }

    /// A repository with that history, an empty eval home, and the temp folders holding them.
    struct Fixture {
        repo_dir: tempfile::TempDir,
        home: tempfile::TempDir,
        history: History,
        store: Store,
    }

    fn fixture() -> Fixture {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        Fixture {
            history: repo_with_history(repo_dir.path()),
            store: Store::new(EvalLayout::new(home.path())),
            repo_dir,
            home,
        }
    }

    impl Fixture {
        fn args(&self, writes: Writes) -> HarvestCommitsArgs {
            args_for(self.repo_dir.path(), writes)
        }
    }

    fn task_id(slug: &str, sha: &str) -> String {
        format!("{slug}__{}", &sha[..8])
    }

    #[test]
    fn every_commit_gets_one_outcome_and_fixes_with_tests_become_tasks() {
        let f = fixture();
        let summary = harvest_commits(&f.store, &f.args(Writes::Save)).expect("harvests");

        assert_eq!(summary.commits_listed, 7);
        assert_eq!(summary.commits_scanned(), 7, "each commit has one outcome");
        let counts: Vec<(CommitOutcome, usize)> =
            summary.outcomes.iter().map(|(o, n)| (*o, *n)).collect();
        assert_eq!(
            counts,
            [
                (CommitOutcome::Task, 2),
                (CommitOutcome::MergeOrRoot, 2),
                (CommitOutcome::NoCodeChange, 1),
                (CommitOutcome::NoTests, 1),
                (CommitOutcome::ThinMessage, 1),
            ]
        );
        assert_eq!(summary.thin_naming_an_issue, 1);

        let slug = &summary.repo;
        let tasks = f.store.tasks().expect("loads");
        assert_eq!(tasks.len(), 2, "the fix on main and the side branch's");
        let task = tasks
            .iter()
            .find(|t| t.instance_id == task_id(slug, &f.history.fix_with_tests))
            .expect("the fix with tests is a task named by its sha");
        assert_eq!(task.x_nasiko.source, SessionSource::CommitHistory);
        assert_eq!(task.x_nasiko.status, TaskStatus::Candidate);
        assert_eq!(task.x_nasiko.gold_commit, f.history.fix_with_tests);
        assert_eq!(task.problem_statement, CLEAR);
        assert!(task.x_nasiko.needs_rewrite());
        assert!(task.patch.contains("src/lib.rs") && !task.patch.contains("tests/b.rs"));
        assert!(task.test_patch.contains("b_is_two"));

        let layout = f.store.layout();
        let source: TaskSource = serde_json::from_str(
            &fs::read_to_string(layout.source_file(&task.instance_id)).expect("source.json"),
        )
        .expect("parses");
        assert_eq!(source.source, SessionSource::CommitHistory);
        assert_eq!(source.context_messages[0].text, CLEAR);
        assert!(layout.link_file(&task.instance_id).exists());

        let ledger = f.store.load_ledger(slug).expect("ledger");
        let recorded = |sha: &str| ledger.get(&ledger_key(sha)).map(String::as_str);
        assert_eq!(recorded(&f.history.fix_with_tests), Some("task"));
        assert_eq!(recorded(&f.history.tests_only), Some("no_code_change"));
        assert_eq!(recorded(&f.history.code_only), Some("no_tests"));
        assert_eq!(recorded(&f.history.thin), Some("thin_message"));
        assert_eq!(recorded(&f.history.merge), Some("merge_or_root"));
    }

    #[test]
    fn a_dry_run_lists_the_tasks_and_writes_nothing() {
        let f = fixture();
        let summary = harvest_commits(&f.store, &f.args(Writes::DryRun)).expect("harvests");

        // Newest first: the side branch's commit, then the fix on main.
        let [_, older] = summary.new_tasks.as_slice() else {
            panic!("two tasks, got {}", summary.new_tasks.len());
        };
        assert_eq!(
            older.instance_id,
            task_id(&summary.repo, &f.history.fix_with_tests)
        );
        assert_eq!(older.subject, "Fix b returning the wrong value");
        let funnel = summary.funnel();
        assert!(funnel.contains("would become a candidate task"), "{funnel}");
        let written: Vec<_> = fs::read_dir(f.home.path()).expect("lists").collect();
        assert!(written.is_empty(), "a dry run wrote {written:?}");
    }

    #[test]
    fn a_second_run_adds_nothing_and_redo_keeps_a_task_that_has_moved_on() {
        let f = fixture();
        let mut run = f.args(Writes::Save);
        let first = harvest_commits(&f.store, &run).expect("first");
        assert_eq!(first.new_tasks.len(), 2);

        let second = harvest_commits(&f.store, &run).expect("second");
        assert_eq!((second.skipped_seen, second.commits_scanned()), (7, 0));
        assert!(second.new_tasks.is_empty());
        assert_eq!(f.store.tasks().expect("loads").len(), 2);

        let mut built = f.store.tasks().expect("loads").remove(0);
        built.x_nasiko.status = TaskStatus::Reproducible;
        f.store.save_task(&built).expect("saves");
        run.redo = Redo::All;
        let redone = harvest_commits(&f.store, &run).expect("redo");
        assert_eq!((redone.already_tasks, redone.new_tasks.len()), (2, 0));
        assert_eq!(redone.commits_scanned(), 5);
        let kept = f.store.tasks().expect("loads").remove(0);
        assert_eq!(kept.x_nasiko.status, TaskStatus::Reproducible);
    }

    #[test]
    fn max_stops_at_the_newest_tasks_and_counts_those_already_harvested() {
        let f = fixture();
        let mut run = f.args(Writes::Save);
        run.max_tasks = Some(1);

        let first = harvest_commits(&f.store, &run).expect("first");
        assert_eq!(first.new_tasks.len(), 1);
        assert_eq!(first.stopped_at_max, Some(1));
        assert!(
            first.commits_scanned() < first.commits_listed,
            "older commits were not looked at"
        );
        let older = task_id(&first.repo, &f.history.fix_with_tests);
        assert_ne!(first.new_tasks[0].instance_id, older, "newest first");

        let again = harvest_commits(&f.store, &run).expect("again");
        assert!(again.new_tasks.is_empty(), "the same command adds nothing");
        assert_eq!(f.store.tasks().expect("loads").len(), 1);
    }

    #[test]
    fn a_rejected_task_does_not_count_toward_max_so_the_same_command_replaces_it() {
        let f = fixture();
        let mut run = f.args(Writes::Save);
        run.max_tasks = Some(1);
        let first = harvest_commits(&f.store, &run).expect("first");
        let mut newest = f.store.tasks().expect("loads").remove(0);
        assert_eq!(newest.instance_id, first.new_tasks[0].instance_id);
        newest.x_nasiko.status = TaskStatus::Rejected;
        f.store.save_task(&newest).expect("saves");

        let again = harvest_commits(&f.store, &run).expect("again");
        let [replacement] = again.new_tasks.as_slice() else {
            panic!("one replacement, got {}", again.new_tasks.len());
        };
        assert_eq!(
            replacement.instance_id,
            task_id(&again.repo, &f.history.fix_with_tests),
            "the next older commit that can be a task"
        );
        assert_eq!(f.store.tasks().expect("loads").len(), 2);

        run.redo = Redo::All;
        let redone = harvest_commits(&f.store, &run).expect("redo");
        assert_eq!((redone.already_tasks, redone.new_tasks.len()), (2, 0));
        let rejected = f.store.tasks().expect("loads");
        let rejected = rejected
            .iter()
            .find(|t| t.instance_id == newest.instance_id)
            .expect("kept");
        assert_eq!(
            rejected.x_nasiko.status,
            TaskStatus::Rejected,
            "a rejected task is not made again"
        );
    }

    #[test]
    fn since_keeps_every_commit_from_that_time_on_even_behind_an_older_one() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        let dir = repo_dir.path();
        git(dir, &["init", "-q"]);
        let long_ago = Some("2024-01-01T00:00:00Z");
        commit_at(dir, &[("src/lib.rs", LIB)], "Add the library", long_ago);
        // Oldest first. The fourth is dated before the third: `git log --since` would stop
        // there and never reach the third.
        let dates = [
            "2024-06-01T12:00:00Z",
            "2024-12-31T23:59:59Z",
            "2025-01-01T00:00:00Z",
            "2024-12-31T20:00:00Z",
            "2025-06-01T12:00:00Z",
        ];
        let shas: Vec<String> = (2u8..)
            .zip(dates)
            .map(|(value, date)| commit_fix_with_tests(dir, value, Some(date)))
            .collect();

        let mut run = args_for(dir, Writes::DryRun);
        run.since = Some("2025-01-01T00:00:00Z".parse().expect("timestamp"));
        let summary =
            harvest_commits(&Store::new(EvalLayout::new(home.path())), &run).expect("harvests");
        assert_eq!(summary.commits_listed, 2, "the boundary is inclusive");
        let ids: Vec<&str> = summary
            .new_tasks
            .iter()
            .map(|t| t.instance_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                task_id(&summary.repo, &shas[4]),
                task_id(&summary.repo, &shas[2])
            ]
        );
        assert!(
            summary
                .headline()
                .ends_with("2 commits reachable from HEAD since 2025-01-01"),
            "{}",
            summary.headline()
        );
    }

    #[test]
    fn a_fix_that_is_not_code_and_a_revert_that_only_removes_tests_are_not_tasks() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        let dir = repo_dir.path();
        init_repo(dir);
        let test = "#[test]\nfn documented() {}\n";
        commit(
            dir,
            &[("README.md", "b returns 2\n"), ("tests/doc.rs", test)],
            "Document what b returns and check the documented value in a test",
        );
        fs::write(dir.join("logo.png"), [0u8, 159, 146, 150, 0, 1, 2]).expect("writes");
        commit(
            dir,
            &[("tests/logo.rs", "#[test]\nfn has_a_logo() {}\n")],
            "Add the logo that the packaging step reported as missing",
        );
        let fix = commit_fix_with_tests(dir, 2, None);
        git(dir, &["revert", "--no-edit", &fix]);

        let store = Store::new(EvalLayout::new(home.path()));
        let summary = harvest_commits(&store, &args_for(dir, Writes::DryRun)).expect("harvests");
        let counts: Vec<(CommitOutcome, usize)> =
            summary.outcomes.iter().map(|(o, n)| (*o, *n)).collect();
        assert_eq!(
            counts,
            [
                (CommitOutcome::Task, 1),
                (CommitOutcome::MergeOrRoot, 1),
                (CommitOutcome::NoCodeChange, 2),
                (CommitOutcome::NoTests, 1),
            ]
        );
        assert_eq!(
            summary.new_tasks[0].instance_id,
            task_id(&summary.repo, &fix)
        );
    }

    /// Starts `branch` at `main`, commits a fix of `b` with its test there, and goes back to
    /// `main`. Returns the fix's sha.
    fn fix_on_a_branch(dir: &Path, branch: &str, value: u8) -> String {
        git(dir, &["checkout", "-q", "-b", branch]);
        let fix = commit_fix_with_tests(dir, value, None);
        git(dir, &["checkout", "-q", "main"]);
        fix
    }

    /// Brings `branch` into `main` as one commit with one parent, under `message`: what a
    /// squash merge makes, and what is left of a merge commit once a history is rewritten
    /// into a line of first parents.
    fn land_as_one_commit(dir: &Path, branch: &str, message: &str) -> String {
        git(dir, &["merge", "-q", "--squash", branch]);
        git(dir, &["commit", "-q", "-m", message]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// The four ways a branch's fix reaches `main`, each with the same kind of diff (a fix and
    /// its test): only the parents and the subject tell them apart.
    #[test]
    fn a_merge_is_told_from_a_squash_merge_by_its_parents_and_its_subject() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        let dir = repo_dir.path();
        init_repo(dir);

        let merged_fix = fix_on_a_branch(dir, "fix-two", 2);
        let pr_subject = "Merge pull request #1 from o/fix-two";
        git(
            dir,
            &["merge", "-q", "--no-ff", "-m", pr_subject, "fix-two"],
        );
        let true_merge = git(dir, &["rev-parse", "HEAD"]);

        fix_on_a_branch(dir, "fix-three", 3);
        let squash = land_as_one_commit(
            dir,
            "fix-three",
            "Fix b returning the wrong value (#2)\n\nCallers of b() expect 3.",
        );
        fix_on_a_branch(dir, "fix-four", 4);
        let flattened = land_as_one_commit(
            dir,
            "fix-four",
            "Merge pull request #3 from o/fix-four\n\nCallers of b() expect 4, and got 3.",
        );
        fix_on_a_branch(dir, "development", 5);
        let sync = land_as_one_commit(
            dir,
            "development",
            "Merge development into main for the release\n\nCallers of b() expect 5, and got 4.",
        );

        // A merge by its subject that no other rule would keep either: it changes no code.
        let docs_only = commit(
            dir,
            &[("README.md", "b returns 5\n")],
            "Merge branch 'docs' into main",
        );

        let store = Store::new(EvalLayout::new(home.path()));
        let summary = harvest_commits(&store, &args_for(dir, Writes::Save)).expect("harvests");
        // The root, the fix merged with two parents, its merge, the three landed as one, and
        // the documentation commit.
        assert_eq!(summary.commits_listed, 7);
        assert_eq!(summary.commits_scanned(), 7, "each commit has one outcome");
        let ids: Vec<&str> = summary
            .new_tasks
            .iter()
            .map(|t| t.instance_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                task_id(&summary.repo, &squash),
                task_id(&summary.repo, &merged_fix)
            ],
            "the squash merge, and the commit the true merge brought in"
        );
        let ledger = store.load_ledger(&summary.repo).expect("ledger");
        let recorded = |sha: &str| ledger.get(&ledger_key(sha)).map(String::as_str);
        assert_eq!(recorded(&true_merge), Some("merge_or_root"));
        assert_eq!(recorded(&squash), Some("task"));
        assert_eq!(recorded(&flattened), Some("merge_or_root"));
        assert_eq!(recorded(&sync), Some("merge_or_root"));
        assert_eq!(recorded(&docs_only), Some("merge_or_root"));
        assert_eq!(summary.count(CommitOutcome::MergeOrRoot), 5);

        // The funnel tells apart what the subject alone turned away, so the text rule can be
        // checked: three of the five (the root and the true merge are known by their
        // parents), and two of those three have a fix and tests that every other rule keeps.
        assert_eq!(
            summary.merges_by_subject,
            MergesBySubject {
                total: 3,
                otherwise_tasks: 2,
                unread: 0
            }
        );
        let funnel = summary.funnel();
        let row = funnel.lines().find(|line| line.contains("merge or first"));
        let row = row.map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "));
        assert_eq!(
            row.as_deref(),
            Some("merge or first commit 5 (3 by subject alone; 2 of those pass every other rule)"),
            "{funnel}"
        );
    }

    #[test]
    fn a_merge_by_subject_whose_change_cannot_be_read_is_counted_as_not_read() {
        let mut by_subject = MergesBySubject::default();
        by_subject.record(Some(CommitOutcome::Task));
        by_subject.record(Some(CommitOutcome::NoTests));
        by_subject.record(None);
        assert_eq!(
            by_subject.note(),
            "  (3 by subject alone; 1 of those pass every other rule, 1 could not be read)"
        );
        assert_eq!(MergesBySubject::default().note(), "  (0 by subject alone)");
    }

    #[test]
    fn a_fix_too_large_to_be_one_task_is_counted_in_its_own_row_and_not_drafted() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        let dir = repo_dir.path();
        init_repo(dir);
        let many = |what: &str, count: usize| -> String {
            (0..count).map(|i| format!("{what}{i}() {{}}\n")).collect()
        };
        let test = "#[test]\nfn the_feature_works() {}\n";
        let feature = commit(
            dir,
            &[
                (
                    "src/feature.rs",
                    &many("pub fn f", harvest::MAX_FIX_LINES + 1),
                ),
                ("tests/feature.rs", test),
            ],
            "Add the feature that callers asked for, with everything it needs",
        );
        // As many lines again, but in tests: the fix itself is one line.
        let well_tested = commit(
            dir,
            &[
                ("src/lib.rs", "pub fn b() -> u8 {\n    2\n}\n"),
                (
                    "tests/b.rs",
                    &many("#[test]\nfn t", harvest::MAX_FIX_LINES + 1),
                ),
            ],
            CLEAR,
        );
        // As many lines again in another language beside a one-line Rust fix: only the Rust
        // lines are the fix a task asks for, so this is a small fix too.
        let with_a_page = commit(
            dir,
            &[
                ("src/lib.rs", "pub fn b() -> u8 {\n    3\n}\n"),
                (
                    "ui/src/Page.tsx",
                    &many("export function row", harvest::MAX_FIX_LINES + 1),
                ),
                ("tests/b3.rs", "#[test]\nfn b_is_three() {}\n"),
            ],
            "Fix b returning the wrong value\n\nCallers of b() expect 3, and the page shows it.",
        );

        let store = Store::new(EvalLayout::new(home.path()));
        let summary = harvest_commits(&store, &args_for(dir, Writes::Save)).expect("harvests");
        assert_eq!(summary.commits_scanned(), 4, "each commit has one outcome");
        assert_eq!(summary.count(CommitOutcome::FixTooLarge), 1);
        let ids: Vec<&str> = summary
            .new_tasks
            .iter()
            .map(|t| t.instance_id.as_str())
            .collect();
        assert_eq!(
            ids,
            [
                task_id(&summary.repo, &with_a_page),
                task_id(&summary.repo, &well_tested)
            ]
        );
        // The limit let the page through, so the funnel says how many candidates are like it.
        let mostly_outside: Vec<bool> = summary
            .new_tasks
            .iter()
            .map(|t| t.fix_mostly_outside_rust)
            .collect();
        assert_eq!(mostly_outside, [true, false]);
        assert!(
            summary
                .funnel()
                .contains("(0 with a detailed message; 1 with a fix mostly outside Rust)"),
            "{}",
            summary.funnel()
        );
        let ledger = store.load_ledger(&summary.repo).expect("ledger");
        assert_eq!(
            ledger.get(&ledger_key(&feature)).map(String::as_str),
            Some("fix_too_large")
        );
        let row = large_fix_label();
        assert_eq!(row, "Rust fix over 500 lines");
        let funnel = summary.funnel();
        let counted = funnel.lines().find(|line| line.contains(&row));
        assert!(
            counted.is_some_and(|line| line.trim_end().ends_with(" 1")),
            "{funnel}"
        );
    }

    #[test]
    fn a_commit_whose_task_id_is_taken_is_counted_and_overwrites_nothing() {
        let f = fixture();
        let slug = harvest_commits(&f.store, &f.args(Writes::DryRun))
            .expect("harvests")
            .repo;
        let mut other: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        other.instance_id = task_id(&slug, &f.history.fix_with_tests);
        f.store.save_task(&other).expect("saves");

        let summary = harvest_commits(&f.store, &f.args(Writes::Save)).expect("harvests");
        assert_eq!(summary.count(CommitOutcome::IdTaken), 1);
        assert_eq!(summary.new_tasks.len(), 1, "the side branch's fix");
        assert!(summary.funnel().contains("task id taken"));
        let kept = f.store.tasks().expect("loads");
        let kept = kept
            .iter()
            .find(|t| t.instance_id == other.instance_id)
            .expect("still there");
        assert_eq!(kept.x_nasiko.gold_commit, other.x_nasiko.gold_commit);
    }

    #[test]
    fn a_commit_a_sessions_task_already_ends_in_is_not_harvested_again() {
        let f = fixture();
        let mut from_session: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        from_session.x_nasiko.gold_commit = f.history.fix_with_tests.clone();
        f.store.save_task(&from_session).expect("saves");

        let summary = harvest_commits(&f.store, &f.args(Writes::Save)).expect("harvests");
        assert_eq!((summary.already_tasks, summary.new_tasks.len()), (1, 1));
        assert_eq!(f.store.tasks().expect("loads").len(), 2);
    }

    /// A session's task as `harvest` saves it: its fix runs from `base` to `gold`.
    fn session_task(id: &str, base: &str, gold: &str) -> TaskInstance {
        let mut task: TaskInstance =
            serde_json::from_str(include_str!("testdata/task.json")).expect("task");
        task.instance_id = id.into();
        task.base_commit = base.into();
        task.x_nasiko.gold_commit = gold.into();
        task
    }

    #[test]
    fn no_commit_inside_a_sessions_task_is_harvested_again() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        let dir = repo_dir.path();
        init_repo(dir);
        let root = git(dir, &["rev-parse", "HEAD"]);
        let in_session: Vec<String> = (2u8..=4)
            .map(|value| commit_fix_with_tests(dir, value, None))
            .collect();
        let after_it = commit_fix_with_tests(dir, 5, None);
        // One session made the first three commits: its task runs from the root to the third.
        let store = Store::new(EvalLayout::new(home.path()));
        store
            .save_task(&session_task("repo__session1", &root, &in_session[2]))
            .expect("saves");

        let mut run = args_for(dir, Writes::Save);
        let summary = harvest_commits(&store, &run).expect("harvests");
        let new: Vec<&str> = summary
            .new_tasks
            .iter()
            .map(|t| t.instance_id.as_str())
            .collect();
        assert_eq!(
            new,
            [task_id(&summary.repo, &after_it)],
            "only the commit made after the session's"
        );
        assert_eq!(summary.already_tasks, 3, "{}", summary.funnel());
        assert_eq!(summary.unread_task_ranges, 0);
        assert_eq!(store.tasks().expect("loads").len(), 2);

        // `--max` counts the session's task once, not once for each of its commits: two
        // usable tasks do not end a walk that asks for three.
        run.redo = Redo::All;
        run.max_tasks = Some(3);
        let again = harvest_commits(&store, &run).expect("again");
        assert!(again.new_tasks.is_empty());
        assert_eq!((again.already_tasks, again.stopped_at_max), (4, None));
    }

    #[test]
    fn a_task_whose_commits_cannot_be_listed_is_said_in_the_funnel_not_guessed() {
        let f = fixture();
        let not_here = "0123456789abcdef0123456789abcdef01234567";
        for task in [
            // The commit it ends in is here; the one it starts from is not, or is not named.
            session_task("repo__lostbase", not_here, &f.history.fix_with_tests),
            session_task("repo__nobase", "", &f.history.thin),
            // The other way round: it starts here and ends in a commit that is gone.
            session_task("repo__lostgold", &f.history.code_only, not_here),
            // Another repository's task: none of its commits is here, so nothing is unknown.
            session_task("other__elsewhere", "aaaaaaaaaaaa", "bbbbbbbbbbbb"),
        ] {
            f.store.save_task(&task).expect("saves");
        }

        let summary = harvest_commits(&f.store, &f.args(Writes::DryRun)).expect("harvests");
        assert_eq!(summary.unread_task_ranges, 3);
        // The commit each ends in is still left alone; what lies before it is not known.
        assert_eq!((summary.already_tasks, summary.new_tasks.len()), (2, 1));
        let rows: Vec<String> = summary
            .funnel()
            .lines()
            .map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            rows[..2],
            [
                "already a task 2",
                "tasks whose commits are unknown 3 (only the last commit of each is left alone)"
            ]
        );
    }

    #[test]
    fn a_built_task_is_not_offered_for_review_until_its_statement_is_rewritten() {
        let f = fixture();
        harvest_commits(&f.store, &f.args(Writes::Save)).expect("harvests");
        for mut task in f.store.tasks().expect("loads") {
            task.x_nasiko.status = TaskStatus::Reproducible;
            f.store.save_task(&task).expect("saves");
        }
        assert!(screen::needing_people(&f.store).expect("lists").is_empty());
        assert_eq!(awaiting_rewrite(&f.store).expect("lists").len(), 2);

        let mut rewritten = f.store.tasks().expect("loads").remove(0);
        rewritten.x_nasiko.statement_rewritten = true;
        f.store.save_task(&rewritten).expect("saves");
        let reviewable = screen::needing_people(&f.store).expect("lists");
        assert_eq!(reviewable.len(), 1);
        assert_eq!(reviewable[0].instance_id, rewritten.instance_id);
        assert_eq!(awaiting_rewrite(&f.store).expect("lists").len(), 1);
    }

    #[test]
    fn a_repository_without_commits_is_an_error_not_a_panic() {
        let repo_dir = tempfile::tempdir().expect("repo folder");
        let home = tempfile::tempdir().expect("eval home");
        git(repo_dir.path(), &["init", "-q"]);
        let args = args_for(repo_dir.path(), Writes::DryRun);
        let Err(error) = harvest_commits(&Store::new(EvalLayout::new(home.path())), &args) else {
            panic!("there are no commits to list");
        };
        assert!(
            format!("{error:#}").contains("does the repository have any?"),
            "{error:#}"
        );
    }

    #[test]
    fn the_funnel_names_every_outcome_in_the_order_commits_are_judged() {
        let mut summary = CommitHarvestSummary::new("demo", Writes::Save);
        summary.commits_listed = 20;
        summary.skipped_seen = 3;
        summary.outcomes = BTreeMap::from([
            (CommitOutcome::MergeOrRoot, 2),
            (CommitOutcome::NoTests, 9),
            (CommitOutcome::ThinMessage, 2),
            (CommitOutcome::Task, 4),
        ]);
        summary.thin_naming_an_issue = 1;
        summary.detailed_messages = 3;
        let rows: Vec<String> = summary
            .funnel()
            .lines()
            .map(|row| row.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect();
        assert_eq!(
            rows,
            [
                "already harvested 3",
                "commits scanned 17",
                "merge or first commit 2 (0 by subject alone)",
                "too many files 0",
                "no Rust code change 0",
                "no tests 9",
                "Rust fix over 500 lines 0",
                "message too short 2 (1 name an issue or pull request)",
                "could not be read 0",
                "became a candidate task 4 (3 with a detailed message)",
            ]
        );
        assert_eq!(summary.headline(), "demo: 20 commits reachable from HEAD");
    }

    #[test]
    fn counts_are_singular_for_one() {
        assert_eq!(counted(1, "new candidate task"), "1 new candidate task");
        assert_eq!(counted(0, "commit"), "0 commits");
        assert_eq!(counted(2, "commit"), "2 commits");
    }

    #[test]
    fn the_command_line_takes_since_max_redo_and_dry_run() {
        use clap::Parser;

        #[derive(Parser)]
        struct Cli {
            #[command(subcommand)]
            command: crate::EvalLocalCommands,
        }
        let cli = Cli::try_parse_from([
            "local",
            "harvest-commits",
            "--repo",
            "/r",
            "--since",
            "2025-01-01",
            "--max",
            "25",
            "--dry-run",
        ])
        .map_err(|e| e.to_string())
        .expect("parses");
        let crate::EvalLocalCommands::HarvestCommits {
            repo,
            since,
            max,
            redo,
            dry_run,
        } = cli.command
        else {
            panic!("expected harvest-commits");
        };
        assert_eq!(repo, PathBuf::from("/r"));
        assert_eq!(since.map(|d| d.to_string()).as_deref(), Some("2025-01-01"));
        assert_eq!((max, redo, dry_run), (Some(25), false, true));
    }
}
