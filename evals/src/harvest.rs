//! Harvest: one finished session plus the commits made during it → one candidate task.
//!
//! The steps are pure so the CLI (local git) and the server (the GitHub API) share them; each
//! caller fetches what a step asks for and passes it in:
//!
//! 1. [`precheck`]: does the session have typed messages and edits in the repo at all?
//! 2. [`link_tasks`]: given the commits in the session's window, which one (or which unbroken
//!    run) is its work, or, for a long session, which commits are each a task of their own, and
//!    which slice of the session produced each. Steps 3 to 5 then run once per task.
//! 3. [`split`] the linked commits' diff into fix and tests, then
//!    [`split_inline_rust_tests`] with the base and gold text of [`inline_test_paths`].
//! 4. [`has_tests`]: a commit that changes no test cannot be a task.
//! 5. [`draft_task`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::diff::{self, DiffError, FileDiff, SplitPatch};
use crate::instance::{
    self, NasikoExtras, OriginalRun, SessionSource, TaskInstance, TaskStatus, TestSource,
};
use crate::link::{self, CommitFacts, LinkDecision, LinkScore};
use crate::session::{SessionRecord, TaskSource, UserMessage};
use crate::spec::Language;
use crate::{patch, rust_tests};

/// What happened to one session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Task,
    NoTypedMessage,
    NoEditsInRepo,
    NoMatch,
    Ambiguous,
    Unreadable,
    /// The linked commits change no test, so nothing could prove the task was done.
    NoTests,
    /// The linked commits change only tests (and maybe docs): there is no fix for a model to
    /// make, and no test can go from failing to passing.
    NoFix,
    /// A binary file the task needs changes, but the diff does not carry its bytes
    /// (`Binary files … differ`), so the fix or its hidden tests could not be rebuilt.
    BinaryWithoutContent,
    /// A commit harvested on its own that cannot be a task: a merge, a root commit, or one
    /// changing no file or more than [`link::MAX_FILES`].
    NotEligible,
}

impl Outcome {
    pub fn label(self) -> &'static str {
        match self {
            Outcome::Task => "task",
            Outcome::NoTypedMessage => "no_typed_message",
            Outcome::NoEditsInRepo => "no_edits_in_repo",
            Outcome::NoMatch => "no_match",
            Outcome::Ambiguous => "ambiguous",
            Outcome::Unreadable => "unreadable",
            Outcome::NoTests => "no_tests",
            Outcome::NoFix => "no_fix",
            Outcome::BinaryWithoutContent => "binary_without_content",
            Outcome::NotEligible => "not_eligible",
        }
    }
}

/// The repo-relative paths the session edited, or why it cannot be a task.
pub fn precheck(session: &SessionRecord, roots: &[String]) -> Result<Vec<String>, Outcome> {
    if session.user_messages.is_empty() {
        return Err(Outcome::NoTypedMessage);
    }
    let edited = session.edited_paths_in(roots);
    if edited.is_empty() {
        return Err(Outcome::NoEditsInRepo);
    }
    Ok(edited)
}

/// Whether a commit listed in the window is worth fetching in full: it touches a file the
/// session edited.
pub fn touches_edits(commit_files: &[String], edited: &[String]) -> bool {
    commit_files.iter().any(|f| edited.contains(f))
}

/// A session linked to its work.
#[derive(Debug, Clone)]
pub struct Linked {
    pub decision: LinkDecision,
    pub candidates: Vec<LinkScore>,
    /// The linked commits, oldest first (one, or an unbroken run).
    pub commits: Vec<CommitFacts>,
    /// The part of the session that produced the work.
    pub slice: SessionRecord,
    pub link_score: f64,
    /// One of several tasks the session holds ([`link_tasks`]); its id then names its commit.
    pub one_of_several: bool,
}

impl Linked {
    pub fn first(&self) -> &CommitFacts {
        &self.commits[0]
    }

    pub fn last(&self) -> &CommitFacts {
        &self.commits[self.commits.len() - 1]
    }
}

/// Picks the session's work among `candidates` (the commits in its window that touch its edits,
/// fetched in full): one task (a commit, or a short unbroken run of them), or, for a long
/// session whose several matching commits are not one short run, one task per commit
/// ([`link::separate_tasks`]), each with the share of the session that led to it.
pub fn link_tasks(
    session: &SessionRecord,
    roots: &[String],
    candidates: Vec<CommitFacts>,
) -> Result<Vec<Linked>, Outcome> {
    let mut commits: Vec<CommitFacts> = candidates
        .into_iter()
        .filter(|c| link::in_window(session, c) && link::is_eligible(c))
        .collect();
    commits.sort_by_key(|c| c.committed_at);
    let scores: Vec<LinkScore> = commits
        .iter()
        .map(|c| link::score(session, roots, c))
        .collect();
    let Some(separate) = link::separate_tasks(&scores) else {
        return one_task(session, roots, &commits, scores).map(|linked| vec![linked]);
    };
    let mut tasks = Vec::new();
    let mut previous = None;
    for i in separate {
        let commit = &commits[i];
        // The message that led to this commit's first edit since the previous linked commit;
        // a commit whose files were last edited before it starts where the session first
        // edited them.
        let start = session
            .task_start_after(roots, &commit.files, previous)
            .or_else(|| session.task_start(roots, &commit.files));
        tasks.push(Linked {
            slice: session.slice(start, commit.committed_at),
            link_score: scores[i].total,
            decision: LinkDecision::Single {
                link: scores[i].clone(),
            },
            candidates: scores.clone(),
            commits: vec![commit.clone()],
            one_of_several: true,
        });
        previous = Some(commit.committed_at);
    }
    Ok(tasks)
}

/// The session's one task among `commits` (oldest first, scored as `scores`).
fn one_task(
    session: &SessionRecord,
    roots: &[String],
    commits: &[CommitFacts],
    scores: Vec<LinkScore>,
) -> Result<Linked, Outcome> {
    let decision = link::decide(&scores);
    let (first, last) = match &decision {
        LinkDecision::Single { link } => (link.clone(), link.clone()),
        LinkDecision::Range { first, last } => (first.clone(), last.clone()),
        LinkDecision::Ambiguous { .. } => return Err(Outcome::Ambiguous),
        LinkDecision::NoMatch => return Err(Outcome::NoMatch),
    };
    let at = |sha: &str| {
        commits
            .iter()
            .find(|c| c.sha == sha)
            .map(|c| c.committed_at)
    };
    let (Some(from), Some(until)) = (at(&first.sha), at(&last.sha)) else {
        return Err(Outcome::NoMatch);
    };
    let mut linked: Vec<CommitFacts> = commits
        .iter()
        .filter(|c| c.committed_at >= from && c.committed_at <= until)
        .cloned()
        .collect();
    linked.sort_by_key(|c| c.committed_at);
    // A long session often holds several tasks: keep only the part from the message that led
    // to the first edit of the commits' files up to the last commit.
    let files: Vec<String> = linked.iter().flat_map(|c| c.files.clone()).collect();
    let start = session.task_start(roots, &files);
    Ok(Linked {
        slice: session.slice(start, until),
        link_score: first.total.min(last.total),
        decision,
        candidates: scores,
        commits: linked,
        one_of_several: false,
    })
}

/// The linked commits' full diff (`first.parent..last`), split into fix and test files by the
/// repository's language. A non-code fix file whose bytes the diff lacks (a doc image) is
/// dropped: no test reads it, and its bytes-less diff could not be applied.
pub fn split(full_diff: &str, language: Language) -> Result<SplitPatch, DiffError> {
    let mut split = diff::split_tests(diff::parse_unified(full_diff)?, &language.test_path_rules());
    split
        .gold
        .retain(|f| !(f.lacks_content() && is_non_code(f.path())));
    Ok(split)
}

/// Gold Rust files whose base and gold text [`split_inline_rust_tests`] needs; none for a
/// language without inline test modules.
pub fn inline_test_paths(split: &SplitPatch, language: Language) -> Vec<String> {
    if language != Language::Rust {
        return Vec::new();
    }
    split
        .gold
        .iter()
        .filter(|f| f.path().ends_with(".rs") && f.new_path.is_some())
        .map(|f| f.path().to_string())
        .collect()
}

/// Whether a split commit can be a task, or the reason it cannot: every file must be
/// rebuildable from the diff, it must change a real test ([`Language::has_tests`]), and it must
/// change code: a commit of tests (and docs) alone leaves the model nothing to fix.
pub fn check(split: &SplitPatch, language: Language) -> Result<(), Outcome> {
    if split
        .gold
        .iter()
        .chain(&split.test)
        .any(FileDiff::lacks_content)
    {
        return Err(Outcome::BinaryWithoutContent);
    }
    if !language.has_tests(split) {
        return Err(Outcome::NoTests);
    }
    if !split.gold.iter().any(|f| !is_non_code(f.path())) {
        return Err(Outcome::NoFix);
    }
    Ok(())
}

/// Folders of documentation and release notes (towncrier's news fragments among them).
const DOC_DIRS: [&str; 5] = ["docs", "doc", "changelog.d", "newsfragments", ".github"];
/// Extensions of prose files.
const DOC_EXTENSIONS: [&str; 3] = ["md", "rst", "adoc"];
/// File names (without extension, any case) of a project's prose files.
const DOC_NAMES: [&str; 9] = [
    "README",
    "CHANGELOG",
    "CHANGES",
    "HISTORY",
    "NEWS",
    "AUTHORS",
    "CONTRIBUTORS",
    "LICENSE",
    "COPYING",
];

/// A change no test can depend on: documentation, release notes, licences, CI settings.
fn is_non_code(path: &str) -> bool {
    let (folders, name) = path.rsplit_once('/').unwrap_or(("", path));
    let in_doc_dir = folders.split('/').any(|f| DOC_DIRS.contains(&f));
    let (stem, extension) = name.split_once('.').unwrap_or((name, ""));
    let prose_extension = DOC_EXTENSIONS
        .iter()
        .any(|e| extension.eq_ignore_ascii_case(e));
    // `NEWS`, `CHANGES.txt`, `README.md`: but `news.py` is code.
    let text_file = extension.is_empty() || extension.eq_ignore_ascii_case("txt");
    let prose_name =
        (text_file || prose_extension) && DOC_NAMES.iter().any(|n| stem.eq_ignore_ascii_case(n));
    in_doc_dir || prose_extension || prose_name
}

/// One file at the base commit (`None` = the fix creates it) and at the gold commit.
#[derive(Debug, Clone, Default)]
pub struct FileVersions {
    pub base: Option<String>,
    pub gold: String,
}

/// Moves each changed Rust file's inline `#[cfg(test)]` module change into the test patch.
/// `versions` holds every path of [`inline_test_paths`]. Files that cannot be split (several
/// test modules) stay in `mixed`.
pub fn split_inline_rust_tests(
    split: &mut SplitPatch,
    versions: &BTreeMap<String, FileVersions>,
) -> Result<(), DiffError> {
    let mut gold_files = Vec::new();
    let mut unsplit = Vec::new();
    for file in std::mem::take(&mut split.gold) {
        let path = file.path().to_string();
        if !path.ends_with(".rs") || file.new_path.is_none() {
            gold_files.push(file);
            continue;
        }
        // A file the fix creates keeps its tests: hidden tests in it could only ever apply to a
        // fix that creates the very same file, which would punish a correct fix laid out
        // differently. Hidden tests come from files that already existed, as in SWE-bench.
        let Some(FileVersions {
            base: Some(old),
            gold: new,
        }) = versions.get(&path)
        else {
            gold_files.push(file);
            continue;
        };
        let Some(middle) = rust_tests::code_with_old_tests(old, new) else {
            if split.mixed.contains(&path) {
                unsplit.push(path);
            }
            gold_files.push(file);
            continue;
        };
        if &middle == new {
            gold_files.push(file);
            continue;
        }
        gold_files.extend(diff::parse_unified(&patch::diff_texts(
            &path,
            Some(old),
            &middle,
        ))?);
        split.test.extend(diff::parse_unified(&patch::diff_texts(
            &path,
            Some(&middle),
            new,
        ))?);
    }
    split.gold = gold_files;
    split.mixed = unsplit;
    Ok(())
}

/// Whether the test patch changes a test, not just test helpers: a commit whose only test
/// changes are in shared helpers (`tests/common/mod.rs`) or that has none cannot yield a test
/// that fails before the fix and passes after it. A test file counts when it is an integration
/// test target (`tests/<name>.rs`, `tests/<name>/main.rs`), lies outside a `tests/` folder (an
/// inline test module moved here, a `*_test.rs`), or adds a `#[…test…]` attribute.
pub fn has_tests(split: &SplitPatch) -> bool {
    split
        .test
        .iter()
        .any(|f| !in_tests_folder(f.path()) || is_test_target(f.path()) || adds_test_attr(f))
}

fn in_tests_folder(path: &str) -> bool {
    path.starts_with("tests/") || path.contains("/tests/")
}

/// `…/tests/<name>.rs` or `…/tests/<name>/main.rs`.
fn is_test_target(path: &str) -> bool {
    let rest = match path.rsplit_once("tests/") {
        Some((before, rest)) if before.is_empty() || before.ends_with('/') => rest,
        _ => return false,
    };
    match rest.split('/').collect::<Vec<_>>().as_slice() {
        [file] => file.ends_with(".rs"),
        [_, "main.rs"] => true,
        _ => false,
    }
}

/// Adds an attribute whose last path segment names a test: `#[test]`, `#[tokio::test]`,
/// `#[sqlx::test(...)]`, `#[rstest]`, `#[test_case(...)]`.
fn adds_test_attr(file: &FileDiff) -> bool {
    file.added.iter().any(|line| {
        let Some(attr) = line.trim_start().strip_prefix("#[") else {
            return false;
        };
        let path = attr.split(['(', ']']).next().unwrap_or_default().trim();
        let last = path.rsplit("::").next().unwrap_or_default();
        matches!(last, "test" | "rstest" | "test_case")
    })
}

/// Until prompt P1 rewrites it: the first typed message is the statement, later ones are hints.
pub fn statement_and_hints(session: &SessionRecord) -> (String, String) {
    let mut messages = session.user_messages.iter().map(|m| m.text.as_str());
    let statement = messages.next().unwrap_or_default().to_string();
    let hints = messages.collect::<Vec<_>>().join("\n\n---\n\n");
    (statement, hints)
}

/// The candidate task. `repo_full_name` is `owner/name`; `slice` is [`Linked::slice`].
pub fn draft_task(repo_full_name: &str, linked: &Linked, split: SplitPatch) -> TaskInstance {
    let (first, last, session) = (linked.first(), linked.last(), &linked.slice);
    let base = first.parent.clone();
    let slug = repo_full_name.rsplit('/').next().unwrap_or(repo_full_name);
    let (statement, hints) = statement_and_hints(session);
    TaskInstance {
        instance_id: if linked.one_of_several {
            instance::commit_instance_id(slug, &session.session_id, &last.sha)
        } else {
            instance::instance_id(slug, &session.session_id)
        },
        repo: repo_full_name.to_string(),
        base_commit: base.clone(),
        environment_setup_commit: base,
        version: last.committed_at.format("%Y.%m").to_string(),
        created_at: last.committed_at,
        problem_statement: statement,
        hints_text: hints,
        patch: diff::join(&split.gold),
        test_patch: diff::join(&split.test),
        fail_to_pass: Vec::new(),
        pass_to_pass: Vec::new(),
        image: String::new(),
        eval_script: String::new(),
        log_parser: String::new(),
        eval_type: String::new(),
        difficulty: None,
        x_nasiko: NasikoExtras {
            status: TaskStatus::Candidate,
            source: session.source,
            source_session_id: session.session_id.clone(),
            gold_commit: last.sha.clone(),
            link_score: linked.link_score,
            test_source: if split.test.is_empty() {
                TestSource::None
            } else {
                TestSource::Commit
            },
            orig: OriginalRun {
                model: session.main_model().unwrap_or_default(),
                usage: session.total_usage(),
                user_turns: session.user_messages.len() as u32,
            },
            mixed_files: split.mixed,
            reject_reason: None,
            statement_rewritten: false,
            test_scope: Vec::new(),
        },
    }
}

/// A task from one commit with no coding session behind it: its message, trailers dropped, is
/// the request, which the rewriter (P1) turns into an issue as it does a session's. The task is
/// marked [`SessionSource::GitHistory`] and has no original run, so a report compares models
/// with each other rather than with an original session. The commit must have passed
/// [`check`] already.
pub fn draft_commit_task(
    repo_full_name: &str,
    commit: &CommitFacts,
    message: &str,
    split: SplitPatch,
) -> (TaskInstance, TaskSource) {
    let session = commit_as_session(commit, message);
    let linked = Linked {
        decision: LinkDecision::Single {
            link: LinkScore {
                sha: commit.sha.clone(),
                total: 1.0,
                file_overlap: 1.0,
                line_overlap: 1.0,
                has_ai_trailer: false,
                same_branch: true,
            },
        },
        candidates: Vec::new(),
        commits: vec![commit.clone()],
        slice: session.clone(),
        link_score: 1.0,
        one_of_several: true,
    };
    let source = TaskSource::new(&session, &session, &[commit]);
    (draft_task(repo_full_name, &linked, split), source)
}

/// A commit seen as a session of one typed message (its message), no edits and no usage.
fn commit_as_session(commit: &CommitFacts, message: &str) -> SessionRecord {
    SessionRecord {
        session_id: commit.sha.clone(),
        source: SessionSource::GitHistory,
        cwd: String::new(),
        git_branch: None,
        git_branches: Vec::new(),
        started_at: commit.committed_at,
        ended_at: commit.committed_at,
        user_messages: vec![UserMessage {
            at: commit.committed_at,
            text: without_trailers(message, &commit.trailers),
        }],
        edits: Vec::new(),
        usage: Vec::new(),
    }
}

/// A commit message without its trailer block: the last paragraph, when it is not the only one
/// and all its lines are trailers (`Signed-off-by: …`). Only there can git trailers sit, so a
/// subject shaped like one (`fileutils: keep …`) is kept.
fn without_trailers(message: &str, trailers: &[String]) -> String {
    let message = message.trim();
    let is_trailer = |line: &str| trailers.iter().any(|t| t.trim() == line.trim());
    match message.rsplit_once("\n\n") {
        Some((body, last)) if last.lines().all(is_trailer) => body.trim().to_string(),
        _ => message.to_string(),
    }
}

/// Rust files of a model's patch that [`graded_files`] needs the base text of.
pub fn graded_paths(files: &[FileDiff]) -> Vec<String> {
    files
        .iter()
        .filter(|f| f.path().ends_with(".rs") && f.old_path.is_some() && f.old_path == f.new_path)
        .map(|f| f.path().to_string())
        .collect()
}

/// A model's patch with its edits to inline Rust test modules undone. Hidden tests often sit
/// as unit tests inside the code's own file, so without this a test the model added under a
/// hidden test's name breaks the build, and a model that rewrote a file's tests makes the
/// hidden test patch unappliable, both failing a fix whose code may be right. Files the model
/// created, renamed or deleted, files missing from `base_texts`, and files whose test modules
/// cannot be told apart, are kept as they are.
pub fn graded_files(
    files: Vec<FileDiff>,
    base_texts: &BTreeMap<String, String>,
) -> Result<Vec<FileDiff>, DiffError> {
    let mut kept = Vec::with_capacity(files.len());
    for file in files {
        let path = file.path().to_string();
        let same_file = file.old_path.is_some() && file.old_path == file.new_path;
        let base = base_texts.get(&path);
        let (true, true, Some(base)) = (path.ends_with(".rs"), same_file, base) else {
            kept.push(file);
            continue;
        };
        let Ok(changed) = patch::apply_to_text(base, &file.text) else {
            kept.push(file);
            continue;
        };
        let Some(graded) = rust_tests::restore_old_tests(base, &changed) else {
            kept.push(file);
            continue;
        };
        if graded == changed {
            kept.push(file);
        } else if &graded == base {
            // Only test edits in this file: none of it is graded.
        } else {
            kept.extend(diff::parse_unified(&patch::diff_texts(
                &path,
                Some(base),
                &graded,
            ))?);
        }
    }
    Ok(kept)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::*;
    use crate::cost::TokenUsage;
    use crate::instance::SessionSource;
    use crate::session::{FileEdit, ModelUsage, UserMessage};

    fn at(s: &str) -> DateTime<Utc> {
        s.parse().expect("timestamp")
    }

    fn session() -> SessionRecord {
        SessionRecord {
            session_id: "abcdef1234".into(),
            source: SessionSource::ClaudeCode,
            cwd: "/r".into(),
            git_branch: Some("main".into()),
            git_branches: vec!["main".into()],
            started_at: at("2026-11-01T10:00:00Z"),
            ended_at: at("2026-11-01T11:00:00Z"),
            user_messages: vec![
                UserMessage {
                    at: at("2026-11-01T10:00:00Z"),
                    text: "make b return 2".into(),
                },
                UserMessage {
                    at: at("2026-11-01T10:20:00Z"),
                    text: "and keep a".into(),
                },
            ],
            edits: vec![FileEdit {
                at: at("2026-11-01T10:10:00Z"),
                path: "/r/src/lib.rs".into(),
                added_lines: vec!["pub fn b() -> u8 { 2 }".into()],
            }],
            usage: vec![ModelUsage {
                at: at("2026-11-01T10:05:00Z"),
                message_id: "m1".into(),
                model: "claude-opus".into(),
                usage: TokenUsage {
                    input: 10,
                    output: 20,
                    ..TokenUsage::default()
                },
            }],
        }
    }

    fn commit(sha: &str, when: &str) -> CommitFacts {
        CommitFacts {
            sha: sha.into(),
            parent: "base".into(),
            committed_at: at(when),
            subject: "b returns 2".into(),
            files: vec!["src/lib.rs".into()],
            added_lines: vec!["pub fn b() -> u8 { 2 }".into()],
            trailers: vec!["Co-Authored-By: Claude".into()],
            branches: vec!["main".into()],
            is_merge: false,
        }
    }

    #[test]
    fn a_session_without_edits_in_the_repo_is_not_a_task() {
        let mut s = session();
        s.edits[0].path = "/elsewhere/x.rs".into();
        assert_eq!(precheck(&s, &["/r".into()]), Err(Outcome::NoEditsInRepo));
        s.user_messages.clear();
        assert_eq!(precheck(&s, &["/r".into()]), Err(Outcome::NoTypedMessage));
    }

    #[test]
    fn links_the_commit_and_drafts_a_task() {
        let s = session();
        let roots = vec!["/r".to_string()];
        assert_eq!(precheck(&s, &roots), Ok(vec!["src/lib.rs".to_string()]));
        let tasks =
            link_tasks(&s, &roots, vec![commit("c1", "2026-11-01T10:30:00Z")]).expect("links");
        let [linked] = tasks.as_slice() else {
            panic!("one task")
        };
        assert_eq!(linked.first().sha, "c1");
        let diff = patch::diff_texts(
            "src/lib.rs",
            Some("pub fn b() -> u8 { 1 }\n"),
            "pub fn b() -> u8 { 2 }\n",
        );
        let task = draft_task("o/r", linked, split(&diff, Language::Rust).expect("splits"));
        assert_eq!(task.instance_id, "r__abcdef12");
        assert_eq!(task.base_commit, "base");
        assert_eq!(task.problem_statement, "make b return 2");
        assert_eq!(task.hints_text, "and keep a");
        assert_eq!(task.x_nasiko.orig.model, "claude-opus");
        assert_eq!(task.x_nasiko.test_source, TestSource::None);
    }

    #[test]
    fn commits_outside_the_window_do_not_link() {
        let s = session();
        let late = commit("c1", "2026-11-02T10:30:00Z");
        assert_eq!(
            link_tasks(&s, &["/r".into()], vec![late]).err(),
            Some(Outcome::NoMatch)
        );
    }

    #[test]
    fn a_long_session_gives_a_task_per_commit_each_from_its_own_request() {
        let mut s = session();
        s.ended_at = at("2026-11-01T14:00:00Z");
        s.user_messages = vec![
            UserMessage {
                at: at("2026-11-01T10:00:00Z"),
                text: "make b return 2".into(),
            },
            UserMessage {
                at: at("2026-11-01T12:00:00Z"),
                text: "now add c".into(),
            },
        ];
        s.edits.push(FileEdit {
            at: at("2026-11-01T12:10:00Z"),
            path: "/r/src/c.rs".into(),
            added_lines: vec!["pub fn c() -> u8 { 3 }".into()],
        });
        let first = commit("c1aaaaaaaa", "2026-11-01T10:30:00Z");
        let unrelated = CommitFacts {
            files: vec!["README.md".into()],
            added_lines: vec!["someone else's words".into()],
            trailers: vec![],
            ..commit("u1", "2026-11-01T11:00:00Z")
        };
        let second = CommitFacts {
            files: vec!["src/c.rs".into()],
            added_lines: vec!["pub fn c() -> u8 { 3 }".into()],
            ..commit("c2bbbbbbbb", "2026-11-01T12:30:00Z")
        };
        let roots = vec!["/r".to_string()];
        let tasks = link_tasks(&s, &roots, vec![second, unrelated, first]).expect("links");
        let shas: Vec<&str> = tasks.iter().map(|t| t.first().sha.as_str()).collect();
        assert_eq!(shas, ["c1aaaaaaaa", "c2bbbbbbbb"]);
        assert!(tasks.iter().all(|t| t.one_of_several));
        let requests: Vec<&str> = tasks
            .iter()
            .map(|t| t.slice.user_messages[0].text.as_str())
            .collect();
        assert_eq!(requests, ["make b return 2", "now add c"]);
        let ids: Vec<String> = tasks
            .iter()
            .map(|t| draft_task("o/r", t, SplitPatch::default()).instance_id)
            .collect();
        assert_eq!(ids, ["r__abcdef12-c1aaaaa", "r__abcdef12-c2bbbbb"]);
    }

    #[test]
    fn go_tests_and_golden_files_go_to_the_test_patch() {
        let mut diff = patch::diff_texts(
            "cache/lru.go",
            Some("package cache\n"),
            "package cache\n\nvar N = 2\n",
        );
        diff.push_str(&patch::diff_texts(
            "cache/lru_test.go",
            None,
            "package cache\n",
        ));
        diff.push_str(&patch::diff_texts(
            "cache/testdata/want.json",
            Some("1\n"),
            "2\n",
        ));
        let parts = split(&diff, Language::Go).expect("splits");
        let paths = |fs: &[FileDiff]| fs.iter().map(|f| f.path().to_string()).collect::<Vec<_>>();
        assert_eq!(paths(&parts.gold), ["cache/lru.go"]);
        assert_eq!(
            paths(&parts.test),
            ["cache/lru_test.go", "cache/testdata/want.json"]
        );
        assert!(inline_test_paths(&parts, Language::Go).is_empty());
        assert!(Language::Go.has_tests(&parts));
        // Rust's rules would have left the Go tests in the fix for the model to write.
        let as_rust = split(&diff, Language::Rust).expect("splits");
        assert!(!Language::Rust.has_tests(&as_rust));
        // A Go test file in a `tests/` folder is a test on its own.
        let in_tests =
            patch::diff_texts("tests/api_test.go", None, "func TestA(t *testing.T) {}\n");
        assert!(Language::Go.has_tests(&split(&in_tests, Language::Go).expect("splits")));
        // Only deleting a test leaves nothing that could fail before the fix.
        let deleted = "diff --git a/a_test.go b/a_test.go\ndeleted file mode 100644\n--- a/a_test.go\n+++ /dev/null\n@@ -1 +0,0 @@\n-package a\n";
        assert!(!Language::Go.has_tests(&split(deleted, Language::Go).expect("splits")));
    }

    #[test]
    fn inline_tests_move_to_the_test_patch() {
        let base = "pub fn b() -> u8 { 1 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n}\n";
        let gold = "pub fn b() -> u8 { 2 }\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n\n    #[test]\n    fn new() { assert_eq!(super::b(), 2) }\n}\n";
        let mut parts = split(
            &patch::diff_texts("src/lib.rs", Some(base), gold),
            Language::Rust,
        )
        .expect("splits");
        assert_eq!(
            inline_test_paths(&parts, Language::Rust),
            vec!["src/lib.rs"]
        );
        let versions = BTreeMap::from([(
            "src/lib.rs".to_string(),
            FileVersions {
                base: Some(base.into()),
                gold: gold.into(),
            },
        )]);
        split_inline_rust_tests(&mut parts, &versions).expect("splits inline");
        assert_eq!(parts.gold.len(), 1);
        assert_eq!(parts.test.len(), 1);
        assert!(parts.gold[0].text.contains("+pub fn b() -> u8 { 2 }"));
        assert!(parts.test[0].text.contains("fn new()"));
        assert!(parts.mixed.is_empty());
        assert!(has_tests(&parts));
    }

    #[test]
    fn a_commit_changing_only_test_helpers_or_no_tests_has_none() {
        let only = |path: &str, old: &str, new: &str| {
            split(&patch::diff_texts(path, Some(old), new), Language::Rust).expect("splits")
        };
        assert!(!has_tests(&only("justfile", "run:\n", "run: build\n")));
        assert!(!has_tests(&only(
            "oss/server/tests/common/mod.rs",
            "pub fn cfg() {}\n",
            "pub fn cfg() { let _ = 1; }\n"
        )));
        assert!(has_tests(&only(
            "oss/server/tests/common/mod.rs",
            "\n",
            "#[tokio::test(flavor = \"multi_thread\")]\nasync fn t() {}\n"
        )));
        assert!(has_tests(&only(
            "oss/server/tests/pricing.rs",
            "fn a() {}\n",
            "fn a() { assert!(true) }\n"
        )));
        assert!(has_tests(&only("tests/budgets/main.rs", "\n", "mod x;\n")));
        assert!(!has_tests(&only(
            "tests/budgets/helpers.rs",
            "\n",
            "fn h() {}\n"
        )));
    }

    #[test]
    fn a_models_edits_to_inline_tests_are_not_graded() {
        let base = "pub fn f() -> u8 {\n    1\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n}\n";
        let model = "pub fn f() -> u8 {\n    2\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn old() {}\n\n    #[test]\n    fn hidden() {}\n}\n";
        let files = diff::parse_unified(&patch::diff_texts("src/lib.rs", Some(base), model))
            .expect("parses");
        assert_eq!(graded_paths(&files), vec!["src/lib.rs"]);
        let texts = BTreeMap::from([("src/lib.rs".to_string(), base.to_string())]);
        let graded = graded_files(files, &texts).expect("grades");
        assert_eq!(graded.len(), 1);
        assert!(graded[0].text.contains("+    2"));
        assert!(!graded[0].text.contains("hidden"));

        let tests_only = base.replace("fn old() {}", "fn old() { assert!(true) }");
        let files = diff::parse_unified(&patch::diff_texts("src/lib.rs", Some(base), &tests_only))
            .expect("parses");
        assert!(graded_files(files, &texts).expect("grades").is_empty());
    }

    /// One commit's diff from `(path, old, new)` triples (`old` = `None` for a new file).
    fn commit_diff(files: &[(&str, Option<&str>, &str)]) -> String {
        files
            .iter()
            .map(|(path, old, new)| patch::diff_texts(path, *old, new))
            .collect()
    }

    fn python(files: &[(&str, Option<&str>, &str)]) -> SplitPatch {
        split(&commit_diff(files), Language::Python).expect("splits")
    }

    fn paths(files: &[FileDiff]) -> Vec<&str> {
        files.iter().map(FileDiff::path).collect()
    }

    #[test]
    fn a_mixed_python_commit_splits_into_fix_and_hidden_tests() {
        let parts = python(&[
            (
                "src/pkg/core.py",
                Some("def f():\n    return 1\n"),
                "def f():\n    return 2\n",
            ),
            (
                "tests/test_core.py",
                Some("import pkg\n"),
                "import pkg\n\ndef test_f():\n    assert pkg.f() == 2\n",
            ),
            ("tests/data/case.json", None, "{\"want\": 2}\n"),
            ("tests/conftest.py", Some("\n"), "import pytest\n"),
            (
                "CHANGELOG.md",
                Some("# Changes\n"),
                "# Changes\n\n- f returns 2\n",
            ),
        ]);
        assert_eq!(paths(&parts.gold), ["src/pkg/core.py", "CHANGELOG.md"]);
        assert_eq!(
            paths(&parts.test),
            [
                "tests/test_core.py",
                "tests/data/case.json",
                "tests/conftest.py"
            ]
        );
        assert!(parts.mixed.is_empty());
        assert_eq!(check(&parts, Language::Python), Ok(()));
    }

    #[test]
    fn a_commit_without_test_changes_is_no_tests() {
        let code_only = python(&[("src/pkg/core.py", Some("a = 1\n"), "a = 2\n")]);
        assert_eq!(check(&code_only, Language::Python), Err(Outcome::NoTests));
        for helper in [
            "tests/conftest.py",
            "tests/data/case.json",
            "tests/helpers.py",
        ] {
            let parts = python(&[
                ("src/pkg/core.py", Some("a = 1\n"), "a = 2\n"),
                (helper, Some("x\n"), "y\n"),
            ]);
            assert_eq!(
                check(&parts, Language::Python),
                Err(Outcome::NoTests),
                "{helper} alone proves nothing"
            );
        }
        let deleted_test = format!(
            "{}diff --git a/tests/test_old.py b/tests/test_old.py\ndeleted file mode 100644\n--- a/tests/test_old.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-def test_old(): pass\n",
            commit_diff(&[("src/pkg/core.py", Some("a = 1\n"), "a = 2\n")])
        );
        let parts = split(&deleted_test, Language::Python).expect("splits");
        assert_eq!(
            check(&parts, Language::Python),
            Err(Outcome::NoTests),
            "a deleted test cannot fail before the fix"
        );
    }

    #[test]
    fn a_commit_with_only_tests_or_tests_and_docs_has_nothing_to_fix() {
        let test = (
            "tests/test_core.py",
            Some("\n"),
            "def test_f():\n    assert True\n",
        );
        assert_eq!(
            check(&python(&[test]), Language::Python),
            Err(Outcome::NoFix)
        );
        let with_docs = python(&[
            test,
            ("README.md", Some("a\n"), "b\n"),
            ("CHANGELOG.rst", Some("a\n"), "b\n"),
            ("docs/conf.py", Some("a = 1\n"), "a = 2\n"),
            ("changelog.d/123.bugfix", None, "Fixed f.\n"),
            ("LICENSE", Some("a\n"), "b\n"),
        ]);
        assert_eq!(check(&with_docs, Language::Python), Err(Outcome::NoFix));
        assert_eq!(Outcome::NoFix.label(), "no_fix");
    }

    #[test]
    fn a_rust_commit_with_only_tests_has_nothing_to_fix_either() {
        let parts = split(
            &commit_diff(&[("tests/it.rs", Some("\n"), "#[test]\nfn t() {}\n")]),
            Language::Rust,
        )
        .expect("splits");
        assert_eq!(check(&parts, Language::Rust), Err(Outcome::NoFix));
    }

    #[test]
    fn binary_files_are_kept_when_their_bytes_travel_and_refused_when_not() {
        let code = commit_diff(&[
            ("src/pkg/core.py", Some("a = 1\n"), "a = 2\n"),
            (
                "tests/test_core.py",
                Some("\n"),
                "def test_a():\n    assert True\n",
            ),
        ]);
        let with_bytes = format!(
            "{code}diff --git a/tests/data/img.png b/tests/data/img.png\nnew file mode 100644\nindex 0000000..2222222\nGIT binary patch\nliteral 3\nKcmZ?wWMTjS00aO4\n\nliteral 0\nHcmV?d00001\n\n"
        );
        let parts = split(&with_bytes, Language::Python).expect("splits");
        assert!(paths(&parts.test).contains(&"tests/data/img.png"));
        assert_eq!(check(&parts, Language::Python), Ok(()));

        let no_bytes = |path: &str| {
            format!(
                "{code}diff --git a/{path} b/{path}\nindex 1111111..2222222 100644\nBinary files a/{path} and b/{path} differ\n"
            )
        };
        let hidden = split(&no_bytes("tests/data/img.png"), Language::Python).expect("splits");
        assert_eq!(
            check(&hidden, Language::Python),
            Err(Outcome::BinaryWithoutContent),
            "a hidden test file that cannot be rebuilt would fail every attempt"
        );
        let code_bin = split(&no_bytes("src/pkg/model.bin"), Language::Python).expect("splits");
        assert_eq!(
            check(&code_bin, Language::Python),
            Err(Outcome::BinaryWithoutContent)
        );
        let doc_image = split(&no_bytes("docs/logo.png"), Language::Python).expect("splits");
        assert!(
            !paths(&doc_image.gold).contains(&"docs/logo.png"),
            "a doc image the tests never read is dropped, not fatal"
        );
        assert_eq!(check(&doc_image, Language::Python), Ok(()));
    }

    #[test]
    fn docs_and_release_notes_are_not_code_but_similarly_named_modules_are() {
        for prose in [
            "README.md",
            "docs/conf.py",
            "CHANGES.txt",
            "NEWS",
            "changelog.d/1.feature",
            ".github/workflows/ci.yml",
            "LICENSE",
        ] {
            assert!(is_non_code(prose), "{prose}");
        }
        for code in [
            "src/pkg/news.py",
            "src/license.rs",
            "requirements.txt",
            "setup.py",
        ] {
            assert!(!is_non_code(code), "{code}");
        }
    }

    fn fix_commit(sha: &str) -> CommitFacts {
        CommitFacts {
            sha: sha.into(),
            parent: "base0000".into(),
            committed_at: at("2026-01-02T03:04:05Z"),
            subject: "Fix parsing of empty tables".into(),
            files: vec!["src/pkg/core.py".into(), "tests/test_core.py".into()],
            added_lines: vec![],
            trailers: vec!["Signed-off-by: A Dev <a@example.com>".into()],
            branches: vec![],
            is_merge: false,
        }
    }

    const FIX_MESSAGE: &str = "Fix parsing of empty tables\n\nAn empty table raised KeyError.\n\nSigned-off-by: A Dev <a@example.com>\n";

    fn fix_and_test() -> SplitPatch {
        python(&[
            ("src/pkg/core.py", Some("a = 1\n"), "a = 2\n"),
            (
                "tests/test_core.py",
                Some("\n"),
                "def test_a():\n    assert True\n",
            ),
        ])
    }

    #[test]
    fn a_commit_alone_becomes_a_task_whose_request_is_its_message() {
        let commit = fix_commit("c0ffee1234567890");
        let (task, source) = draft_commit_task("o/tomlkit", &commit, FIX_MESSAGE, fix_and_test());
        assert_eq!(
            task.problem_statement,
            "Fix parsing of empty tables\n\nAn empty table raised KeyError.",
            "the trailer is not part of the request"
        );
        assert_eq!(task.base_commit, "base0000");
        assert_eq!(task.x_nasiko.gold_commit, "c0ffee1234567890");
        assert_eq!(task.x_nasiko.source, SessionSource::GitHistory);
        assert_eq!(
            task.x_nasiko.orig.usage,
            TokenUsage::default(),
            "no original run"
        );
        assert!(task.x_nasiko.orig.model.is_empty());
        assert!(
            task.instance_id.starts_with("tomlkit__"),
            "{}",
            task.instance_id
        );
        assert!(task.test_patch.contains("tests/test_core.py"));
        assert!(
            !task.patch.contains("tests/"),
            "hidden tests stay out of the fix"
        );
        assert_eq!(source.source, SessionSource::GitHistory);
        assert_eq!(source.task_messages.len(), 1);
        assert!(source.usage_by_model.is_empty());
        assert_eq!(source.commit_subjects, ["Fix parsing of empty tables"]);
    }

    /// Real boltons subjects look like trailers (`fileutils: keep …`); only the message's last
    /// paragraph can hold trailers, so the request must keep them.
    #[test]
    fn a_subject_shaped_like_a_trailer_stays_in_the_request() {
        let mut commit = fix_commit("c0ffee1234567890");
        commit.trailers = vec![
            "fileutils: keep the requested number of rotate_file generations (#483)".into(),
            "Co-authored-by: B <b@example.com>".into(),
        ];
        let message = "fileutils: keep the requested number of rotate_file generations (#483)\n\nCo-authored-by: B <b@example.com>\n";
        let (task, source) = draft_commit_task("o/boltons", &commit, message, fix_and_test());
        assert_eq!(
            task.problem_statement,
            "fileutils: keep the requested number of rotate_file generations (#483)"
        );
        assert_eq!(source.task_messages[0].text, task.problem_statement);
        let subject_only = "fileutils: keep it (#1)\n";
        let (task, _) = draft_commit_task("o/boltons", &commit, subject_only, fix_and_test());
        assert_eq!(task.problem_statement, "fileutils: keep it (#1)");
    }

    #[test]
    fn every_commit_gets_its_own_task_id() {
        let id = |sha: &str| {
            draft_commit_task("o/tomlkit", &fix_commit(sha), FIX_MESSAGE, fix_and_test())
                .0
                .instance_id
        };
        assert_ne!(id("aaaaaaaa11111111"), id("bbbbbbbb22222222"));
        assert_eq!(
            serde_json::to_value(SessionSource::GitHistory).expect("serialises"),
            "git-history"
        );
    }

    #[test]
    fn python_has_no_inline_tests_to_move() {
        let parts = python(&[("src/pkg/core.py", Some("a = 1\n"), "a = 2\n")]);
        assert!(inline_test_paths(&parts, Language::Python).is_empty());
    }
}
