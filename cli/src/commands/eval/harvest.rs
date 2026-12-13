//! `nasiko eval local harvest`: finished Claude Code sessions → candidate tasks.
//!
//! For each session log of the repo: read it, find the commits made during it (or up to two
//! hours after), and let the shared harvest steps (`nasiko_evals::harvest`) link and draft the
//! task. This module only reads the logs and asks local git for what those steps need.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use nasiko_evals::diff::SplitPatch;
pub use nasiko_evals::harvest::Outcome;
use nasiko_evals::harvest::{self, FileVersions};
use nasiko_evals::link::{self, LinkDecision};
use nasiko_evals::session::claude_code::parse_claude_code_log;
use nasiko_evals::spec::Language;
use serde::Serialize;

use super::git::{Repo, TimeWindow};
use super::store::Store;

/// Inputs of one harvest.
pub struct HarvestArgs {
    pub repo: PathBuf,
    /// Only sessions that started at or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Where Claude Code keeps its logs; default `~/.claude/projects`.
    pub log_dir: Option<PathBuf>,
    /// Look at sessions again even if an earlier harvest already did.
    pub redo: Redo,
}

/// Whether to revisit sessions an earlier harvest already looked at.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Redo {
    Skip,
    All,
}

/// Result of one harvest.
pub struct HarvestSummary {
    pub repo: String,
    /// Session logs, or commits, looked at.
    pub found: usize,
    pub skipped_seen: usize,
    pub outcomes: BTreeMap<Outcome, usize>,
    pub new_tasks: Vec<String>,
}

/// Runs one harvest and writes its tasks.
pub fn harvest(store: &Store, args: &HarvestArgs) -> Result<HarvestSummary> {
    let repo = Repo::open(&args.repo)?;
    let slug = repo.slug();
    let roots: Vec<String> = repo
        .worktree_roots()?
        .iter()
        .map(|r| r.to_string_lossy().into_owned())
        .collect();
    let log_root = match &args.log_dir {
        Some(dir) => dir.clone(),
        None => default_log_root()?,
    };
    let logs = find_logs(&log_root)?;
    let target = HarvestRepo {
        repo: &repo,
        language: repo_language(store, &repo)?,
    };
    let mut ledger = store.load_ledger(&slug)?;
    let mut summary = HarvestSummary {
        repo: slug.clone(),
        found: logs.len(),
        skipped_seen: 0,
        outcomes: BTreeMap::new(),
        new_tasks: Vec::new(),
    };
    let _status =
        nasiko_utils::term::start_status(format!("harvesting {} session logs", logs.len()));
    for log in &logs {
        let key = log
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        if args.redo == Redo::Skip && ledger.contains_key(&key) {
            summary.skipped_seen += 1;
            continue;
        }
        let outcome = match harvest_one(store, &target, &roots, log, args.since) {
            Ok(Some((outcome, task_ids))) => {
                summary.new_tasks.extend(task_ids);
                outcome
            }
            Ok(None) => continue,
            Err(e) => {
                eprintln!("warning: {}: {e:#}", log.display());
                Outcome::Unreadable
            }
        };
        *summary.outcomes.entry(outcome).or_default() += 1;
        ledger.insert(key, outcome.label().to_string());
    }
    store.save_ledger(&slug, &ledger)?;
    Ok(summary)
}

fn default_log_root() -> Result<PathBuf> {
    Ok(dirs::home_dir()
        .context("no home folder")?
        .join(".claude")
        .join("projects"))
}

/// Every session log under `log_root` (one folder per project). A session started anywhere may
/// have edited this repo, so all are read; the ones without edits here are dropped later.
fn find_logs(log_root: &Path) -> Result<Vec<PathBuf>> {
    let mut logs = Vec::new();
    let Ok(entries) = fs::read_dir(log_root) else {
        return Ok(logs);
    };
    for entry in entries.flatten().filter(|e| e.path().is_dir()) {
        for file in fs::read_dir(entry.path())?.flatten() {
            let path = file.path();
            if path.extension().is_some_and(|e| e == "jsonl") {
                logs.push(path);
            }
        }
    }
    logs.sort();
    Ok(logs)
}

/// `Ok(None)` when the session is outside the `--since` window (not recorded in the ledger).
fn harvest_one(
    store: &Store,
    target: &HarvestRepo,
    roots: &[String],
    log: &Path,
    since: Option<DateTime<Utc>>,
) -> Result<Option<(Outcome, Vec<String>)>> {
    let repo = target.repo;
    let text =
        fs::read_to_string(log).with_context(|| format!("failed to read {}", log.display()))?;
    let session = parse_claude_code_log(&text)?;
    if since.is_some_and(|s| session.started_at < s) {
        return Ok(None);
    }
    let edited = match harvest::precheck(&session, roots) {
        Ok(edited) => edited,
        Err(outcome) => return Ok(Some((outcome, Vec::new()))),
    };
    let window = TimeWindow {
        from: session.started_at,
        to: session.ended_at + link::window_after_end(),
    };
    let mut candidates = Vec::new();
    for (sha, files) in repo.commits_in(&window)? {
        if harvest::touches_edits(&files, &edited) {
            candidates.push(repo.commit_facts(&sha)?);
        }
    }
    let tasks = match harvest::link_tasks(&session, roots, candidates) {
        Ok(tasks) => tasks,
        Err(outcome) => return Ok(Some((outcome, Vec::new()))),
    };
    let mut ids = Vec::new();
    let mut skips = Vec::new();
    for linked in tasks {
        match save_task(store, target, &session, linked)? {
            Ok(id) => ids.push(id),
            Err(skip) => skips.push(skip),
        }
    }
    let outcome = match skips.first() {
        Some(skip) if ids.is_empty() => *skip,
        _ => Outcome::Task,
    };
    Ok(Some((outcome, ids)))
}

/// Writes one linked piece of work's task; or why its commits cannot be one
/// ([`harvest::check`]).
fn save_task(
    store: &Store,
    target: &HarvestRepo,
    session: &nasiko_evals::SessionRecord,
    linked: harvest::Linked,
) -> Result<std::result::Result<String, Outcome>> {
    let (base, gold) = (linked.first().parent.clone(), linked.last().sha.clone());
    let split = match split_commits(target, &base, &gold)? {
        Ok(split) => split,
        Err(skip) => return Ok(Err(skip)),
    };
    let task = harvest::draft_task(&target.repo.full_name(), &linked, split);
    let id = task.instance_id.clone();
    let layout = store.layout();
    store.save_task(&task)?;
    let commits: Vec<&nasiko_evals::CommitFacts> = linked.commits.iter().collect();
    store.save_json(
        &layout.source_file(&id),
        &nasiko_evals::TaskSource::new(session, &linked.slice, &commits),
    )?;
    store.save_json(
        &layout.link_file(&id),
        &LinkFile {
            decision: linked.decision,
            candidates: linked.candidates,
        },
    )?;
    Ok(Ok(id))
}

/// The diff `base..gold` split into fix and tests by the repo's language, Rust inline test
/// modules moved over, and checked ([`harvest::check`]); or why it cannot be a task.
fn split_commits(
    target: &HarvestRepo,
    base: &str,
    gold: &str,
) -> Result<std::result::Result<SplitPatch, Outcome>> {
    let (repo, language) = (target.repo, target.language);
    let mut split = harvest::split(&repo.diff(base, gold)?, language)?;
    let mut versions = BTreeMap::new();
    for path in harvest::inline_test_paths(&split, language) {
        versions.insert(
            path.clone(),
            FileVersions {
                base: repo.file_at(base, &path)?,
                gold: repo.file_at(gold, &path)?.unwrap_or_default(),
            },
        );
    }
    harvest::split_inline_rust_tests(&mut split, &versions)?;
    Ok(harvest::check(&split, language).map(|()| split))
}

/// Inputs of one harvest of a repository's commit history, with no coding sessions.
pub struct CommitHarvestArgs {
    pub repo: PathBuf,
    /// Only commits made on or after this time.
    pub since: Option<DateTime<Utc>>,
    /// Look at no more than this many commits, newest first.
    pub limit: Option<usize>,
    /// Look again at commits an earlier harvest already looked at.
    pub redo: Redo,
}

/// Turns the repo's commits that change code together with its tests into candidate tasks
/// ([`harvest::draft_commit_task`]); every other commit is counted with the reason it is none.
pub fn harvest_commits(store: &Store, args: &CommitHarvestArgs) -> Result<HarvestSummary> {
    let repo = Repo::open(&args.repo)?;
    let slug = repo.slug();
    let target = HarvestRepo {
        repo: &repo,
        language: repo_language(store, &repo)?,
    };
    let commits: Vec<String> = repo
        .history(args.since)?
        .into_iter()
        .take(args.limit.unwrap_or(usize::MAX))
        .collect();
    let mut ledger = store.load_ledger(&slug)?;
    let mut summary = HarvestSummary {
        repo: slug.clone(),
        found: commits.len(),
        skipped_seen: 0,
        outcomes: BTreeMap::new(),
        new_tasks: Vec::new(),
    };
    let _status = nasiko_utils::term::start_status(format!("harvesting {} commits", commits.len()));
    for sha in &commits {
        let key = format!("commit:{sha}");
        if args.redo == Redo::Skip && ledger.contains_key(&key) {
            summary.skipped_seen += 1;
            continue;
        }
        let outcome = match harvest_commit(store, &target, sha) {
            Ok(Ok(id)) => {
                summary.new_tasks.push(id);
                Outcome::Task
            }
            Ok(Err(skip)) => skip,
            Err(e) => {
                eprintln!("warning: commit {sha}: {e:#}");
                Outcome::Unreadable
            }
        };
        *summary.outcomes.entry(outcome).or_default() += 1;
        ledger.insert(key, outcome.label().to_string());
    }
    store.save_ledger(&slug, &ledger)?;
    Ok(summary)
}

/// One commit's task, written; or why it cannot be one.
fn harvest_commit(
    store: &Store,
    target: &HarvestRepo,
    sha: &str,
) -> Result<std::result::Result<String, Outcome>> {
    let repo = target.repo;
    let commit = repo.commit_facts(sha)?;
    if commit.parent.is_empty() || !link::is_eligible(&commit) {
        return Ok(Err(Outcome::NotEligible));
    }
    let split = match split_commits(target, &commit.parent, sha)? {
        Ok(split) => split,
        Err(skip) => return Ok(Err(skip)),
    };
    let message = repo.commit_message(sha)?;
    let (task, source) = harvest::draft_commit_task(&repo.full_name(), &commit, &message, split);
    store.save_task(&task)?;
    store.save_json(&store.layout().source_file(&task.instance_id), &source)?;
    Ok(Ok(task.instance_id))
}

/// The repository being harvested, with the language its commits are split by.
struct HarvestRepo<'a> {
    repo: &'a Repo,
    language: Language,
}

/// The repo's language: its saved spec's, else what `spec detect` would propose, else Rust (as
/// before Python was supported).
fn repo_language(store: &Store, repo: &Repo) -> Result<Language> {
    if let Some(spec) = store.load_spec(&repo.slug())? {
        return Ok(spec.language);
    }
    Ok(super::build::detect_spec(repo)?.map_or(Language::Rust, |s| s.language))
}

#[derive(Serialize)]
struct LinkFile {
    decision: LinkDecision,
    candidates: Vec<nasiko_evals::LinkScore>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_logs_in_every_project_folder() {
        let dir = tempfile::tempdir().expect("temp dir");
        for (folder, file) in [("-a", "s1.jsonl"), ("-b", "s2.jsonl"), ("-b", "notes.txt")] {
            fs::create_dir_all(dir.path().join(folder)).expect("folder");
            fs::write(dir.path().join(folder).join(file), "").expect("file");
        }
        let logs = find_logs(dir.path()).expect("lists");
        let names: Vec<_> = logs.iter().filter_map(|p| p.file_name()).collect();
        assert_eq!(names, vec!["s1.jsonl", "s2.jsonl"]);
    }

    /// A Python repo whose history holds one commit of each kind.
    fn python_history(root: &Path) {
        fs::create_dir_all(root.join("pkg")).expect("pkg");
        fs::create_dir_all(root.join("tests")).expect("tests");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(root)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |files: &[(&str, &str)], message: &str| {
            for (path, text) in files {
                fs::write(root.join(path), text).expect("write");
            }
            git(&["add", "-A"]);
            git(&["commit", "-qm", message]);
        };
        git(&["init", "-q"]);
        commit(
            &[
                ("pyproject.toml", "[project]\nname = \"pkg\"\n"),
                ("pkg/__init__.py", "A = 1\n"),
                ("tests/test_a.py", "def test_a():\n    pass\n"),
            ],
            "Start",
        );
        commit(
            &[
                ("pkg/__init__.py", "A = 2\n"),
                ("tests/test_a.py", "def test_a():\n    assert True\n"),
            ],
            "Fix A\n\nA was wrong.\n\nSigned-off-by: t <t@t>",
        );
        commit(&[("pkg/__init__.py", "A = 3\n")], "Change A without tests");
        commit(
            &[("tests/test_a.py", "def test_a():\n    assert 1\n")],
            "Only tests",
        );
    }

    #[test]
    fn commits_with_a_fix_and_its_tests_become_tasks_and_the_rest_say_why() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("proj");
        python_history(&repo);
        let store = Store::new(nasiko_evals::EvalLayout::new(dir.path().join("eval")));
        let args = CommitHarvestArgs {
            repo,
            since: None,
            limit: None,
            redo: Redo::Skip,
        };
        let summary = harvest_commits(&store, &args).expect("harvests");
        assert_eq!(summary.found, 4);
        for (outcome, count) in [
            (Outcome::Task, 1),
            (Outcome::NoTests, 1),
            (Outcome::NoFix, 1),
            (Outcome::NotEligible, 1),
        ] {
            assert_eq!(summary.outcomes.get(&outcome), Some(&count), "{outcome:?}");
        }
        let tasks = store.tasks().expect("tasks");
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].problem_statement, "Fix A\n\nA was wrong.");
        assert_eq!(
            tasks[0].x_nasiko.source,
            nasiko_evals::SessionSource::GitHistory
        );
        assert!(tasks[0].test_patch.contains("tests/test_a.py"));

        let again = harvest_commits(&store, &args).expect("harvests again");
        assert!(again.new_tasks.is_empty());
        assert_eq!(
            again.skipped_seen, 4,
            "seen commits are not looked at twice"
        );
    }

    #[test]
    fn node_commits_with_fix_and_tests_become_tasks_and_reject_helper_only() {
        let dir = tempfile::tempdir().expect("temp dir");
        let root = dir.path().join("node-proj");
        fs::create_dir_all(root.join("src/__tests__")).expect("mkdir");
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .current_dir(&root)
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@t",
                    "-c",
                    "core.autocrlf=false",
                ])
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        };
        let commit = |files: &[(&str, &str)], message: &str| {
            for (path, text) in files {
                fs::write(root.join(path), text).expect("write");
            }
            git(&["add", "-A"]);
            git(&["commit", "-qm", message]);
        };
        git(&["init", "-q"]);
        commit(
            &[
                ("package.json", "{\"name\":\"nh\"}\n"),
                ("src/add.js", "exports.add = (a, b) => a;\n"),
            ],
            "Start",
        );
        commit(
            &[("src/__tests__/helpers.js", "exports.h = 1;\n")],
            "Helper only",
        );
        commit(
            &[
                ("src/add.js", "exports.add = (a, b) => a + b;\n"),
                ("src/__tests__/add.test.js", "test('adds', () => {});\n"),
            ],
            "Fix add\n\nHandle addition.\n\nSigned-off-by: t <t@t>",
        );

        let store = Store::new(nasiko_evals::EvalLayout::new(dir.path().join("eval")));
        let args = CommitHarvestArgs {
            repo: root,
            since: None,
            limit: None,
            redo: Redo::Skip,
        };
        let summary = harvest_commits(&store, &args).expect("harvests");
        assert_eq!(summary.found, 3);
        assert_eq!(summary.outcomes.get(&Outcome::Task), Some(&1));
        assert_eq!(summary.outcomes.get(&Outcome::NoTests), Some(&1));
        assert_eq!(summary.outcomes.get(&Outcome::NotEligible), Some(&1));
        let tasks = store.tasks().expect("tasks");
        assert_eq!(tasks.len(), 1);
        assert!(tasks[0].test_patch.contains("src/__tests__/add.test.js"));
        assert!(tasks[0].patch.contains("src/add.js"));
    }
}
