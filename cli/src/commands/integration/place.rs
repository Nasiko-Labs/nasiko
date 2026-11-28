//! Where a coding session ran: its working folder and branch from the transcript, and the git
//! repository holding that folder, read from local git while syncing. The platform's replay
//! evals find a session's repository from this, so the person never has to name it.
//!
//! Only the remote's host and `owner/name` leave the machine: credentials in the remote URL are
//! dropped by `RepoRef::parse`.

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::{Mutex, OnceLock};

use nasiko_evals::remote::RepoRef;
use nasiko_types::{CodingAgentRepo, CodingAgentSessionPlace};
use serde::Deserialize;

/// The session's place from a Claude Code transcript: the first `cwd` recorded, every `gitBranch`
/// (first seen first), plus the repository holding that folder. `None` when the transcript names
/// no folder.
pub fn from_claude_transcript(content: &str) -> Option<CodingAgentSessionPlace> {
    let (cwd, git_branches) = claude_folder_and_branches(content);
    Some(place_of(cwd?, git_branches))
}

/// The session's place from the folder it ran in: the repository holding it and its current
/// branch. For harnesses whose own log records the folder but not the branch (OpenCode).
pub fn from_cwd(cwd: &str) -> CodingAgentSessionPlace {
    let branch = current_branch(cwd);
    place_of(cwd.to_string(), branch.into_iter().collect())
}

fn place_of(cwd: String, mut git_branches: Vec<String>) -> CodingAgentSessionPlace {
    git_branches.truncate(nasiko_types::CODING_AGENT_PLACE_MAX_BRANCHES);
    CodingAgentSessionPlace {
        repo: repo_of(&cwd),
        git_branch: git_branches.first().cloned(),
        git_branches,
        cwd: Some(cwd),
    }
}

/// The branch `cwd` is on now, when it is a git worktree. `None` when the folder is gone, is not
/// a repository, or is on a detached HEAD.
fn current_branch(cwd: &str) -> Option<String> {
    let branch = git_in(Path::new(cwd), &["rev-parse", "--abbrev-ref", "HEAD"])?;
    (branch != "HEAD").then_some(branch)
}

#[derive(Deserialize)]
struct Line {
    cwd: Option<String>,
    #[serde(rename = "gitBranch")]
    git_branch: Option<String>,
}

fn claude_folder_and_branches(content: &str) -> (Option<String>, Vec<String>) {
    let mut cwd = None;
    let mut seen = Vec::new();
    for line in content.lines() {
        let Ok(line) = serde_json::from_str::<Line>(line) else {
            continue;
        };
        if cwd.is_none() {
            cwd = line.cwd.filter(|c| !c.trim().is_empty());
        }
        seen.extend(line.git_branch);
    }
    (cwd, nasiko_evals::session::branches_in_order(seen))
}

/// The repository holding `cwd`, asked of git once per folder per process. `None` when the
/// folder is gone, is not a git repository, or has no `origin` remote that names one.
fn repo_of(cwd: &str) -> Option<CodingAgentRepo> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<CodingAgentRepo>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(known) = cache.lock().ok().and_then(|c| c.get(cwd).cloned()) {
        return known;
    }
    let found = read_repo(Path::new(cwd));
    if let Ok(mut c) = cache.lock() {
        c.insert(cwd.to_string(), found.clone());
    }
    found
}

fn read_repo(cwd: &Path) -> Option<CodingAgentRepo> {
    if !cwd.is_dir() {
        return None;
    }
    let remote = RepoRef::parse(&git_in(cwd, &["remote", "get-url", "origin"])?)?;
    Some(CodingAgentRepo {
        host: remote.host,
        owner: remote.owner,
        name: remote.name,
        root: git_in(cwd, &["rev-parse", "--show-toplevel"]),
    })
}

/// Runs `git -C cwd` and returns its trimmed stdout; `None` when it fails or prints nothing.
fn git_in(cwd: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(args)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_is_the_first_and_every_branch_is_kept_in_order() {
        let transcript = concat!(
            "{\"type\":\"summary\"}\n",
            "not json\n",
            "{\"type\":\"user\",\"cwd\":\"/src/app\",\"gitBranch\":\"\"}\n",
            "{\"type\":\"assistant\",\"cwd\":\"/src/other\",\"gitBranch\":\"feat/x\"}\n",
            "{\"type\":\"user\",\"cwd\":\"/src/app\",\"gitBranch\":\"feat/y\"}\n",
            "{\"type\":\"user\",\"cwd\":\"/src/app\",\"gitBranch\":\"feat/x\"}\n",
        );
        assert_eq!(
            claude_folder_and_branches(transcript),
            (
                Some("/src/app".into()),
                vec!["feat/x".to_string(), "feat/y".to_string()]
            )
        );
        assert_eq!(claude_folder_and_branches("{}\n"), (None, vec![]));
    }

    #[test]
    fn the_repo_comes_from_origin_without_credentials() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&[
            "remote",
            "add",
            "origin",
            "https://x-access-token:secret@github.com/Acme/widgets.git",
        ]);
        std::fs::create_dir(dir.path().join("sub")).expect("sub");
        let repo = read_repo(&dir.path().join("sub")).expect("a repo");
        assert_eq!(
            (repo.host.as_str(), repo.owner.as_str(), repo.name.as_str()),
            ("github.com", "Acme", "widgets")
        );
        let root = std::fs::canonicalize(repo.root.expect("root")).expect("exists");
        assert_eq!(root, std::fs::canonicalize(dir.path()).expect("exists"));
        assert!(read_repo(Path::new("/definitely/not/here")).is_none());
    }

    #[test]
    fn the_place_from_a_folder_names_its_repository_and_branch() {
        let dir = tempfile::tempdir().expect("temp dir");
        let run = |args: &[&str]| {
            let ok = Command::new("git")
                .current_dir(dir.path())
                .args(args)
                .status()
                .expect("git runs")
                .success();
            assert!(ok, "git {args:?}");
        };
        run(&["init", "-q"]);
        run(&["remote", "add", "origin", "git@github.com:Acme/widgets.git"]);
        run(&[
            "-c",
            "user.name=eval",
            "-c",
            "user.email=eval@local",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ]);
        run(&["checkout", "-q", "-b", "feat/x"]);

        let place = from_cwd(&dir.path().to_string_lossy());

        assert_eq!(place.git_branch.as_deref(), Some("feat/x"));
        assert_eq!(place.git_branches, vec!["feat/x".to_string()]);
        let repo = place.repo.expect("a repo");
        assert_eq!(
            (repo.host.as_str(), repo.owner.as_str(), repo.name.as_str()),
            ("github.com", "Acme", "widgets")
        );
    }
}
