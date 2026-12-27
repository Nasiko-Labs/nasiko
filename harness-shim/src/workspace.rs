//! Cloning a session's repository into the workspace on the sandbox's first start.
//!
//! The control plane never pulls source: the shim does it from inside the sandbox, before it
//! spawns the harness, so it behaves the same on Docker and on pods. A failure does not stop the
//! shim: it keeps serving and tells the user in their first turn (see `server::Relay`), and the
//! workspace stays empty so the next start retries.
//!
//! The clone lands in a staging folder and is then moved into the workspace entry by entry: a
//! folder both have is merged (but never the workspace's own `.git`), a file the workspace has is
//! never overwritten, and nothing goes into the workspace's own `home` and staging folder
//! ([`PRIVATE_DIRS`]). Two markers in that folder say how far it got, so one cut short (the session
//! suspended, the shim killed) is taken up on the next start, whatever the user put in the
//! workspace meanwhile:
//!
//! | Staging folder holds | What happened | The next start |
//! |---|---|---|
//! | nothing, or there is none | no clone is under way | clones if the workspace is empty ([`needs_clone`]) |
//! | `cloning` | `git clone` was cut short | clones again, keeping what the workspace has |
//! | `cloning` and `cloned` | the move was cut short | finishes the move, without cloning |
//! | `cloned` | the move finished, removing the folder was cut short | as with no marker |
//! | a tree and no marker | the same, further on | as with no marker |
//!
//! A folder without `cloning` is only removed: moving from it again could bring back files the
//! user has deleted since. A clone that git reports as failed leaves no folder: the harness starts
//! without the repository, and what is put in the workspace from then on is the user's.
//!
//! The clone is `git clone --depth 1`, pinned to `https` and `ssh`, with terminal prompts off.
//! A token, when given, reaches git only through `GIT_ASKPASS`: a script the shim writes to a
//! private temporary file and removes afterwards. It is never in the URL, in argv, or in git's
//! environment.
//!
//! The harness's `home` lies inside the repository's worktree, so the private folders are written
//! to its `.git/info/exclude` ([`exclude_private_dirs`]): git, and a harness that snapshots the
//! worktree through it, then leaves them alone.

use std::fs::DirEntry;
use std::io::{self, Write};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

/// Where the sandbox mounts its persistent workspace. Must equal `nasiko_runtime::WORKSPACE_MOUNT`;
/// the shim cannot depend on that crate, so the two are cross-referenced.
pub const WORKSPACE_MOUNT: &str = "/workspace";

const REPO_ENV: &str = "WORKSPACE_REPO";
/// The credential for a private repository. Removed from the harness's environment.
pub const REPO_TOKEN_ENV: &str = "WORKSPACE_REPO_TOKEN";
const TIMEOUT_ENV: &str = "WORKSPACE_CLONE_TIMEOUT_SECS";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);
/// The harness's `$HOME` in the mount, as the images set it. Under a supervisor the sessions share
/// the one in the workspace root instead, and none has its own.
pub(crate) const HOME_DIR: &str = "home";
/// Where a clone lands before its contents are moved into the (non-empty) mount.
const STAGING_DIR: &str = ".nasiko-clone";
/// A repository's own data, at the top of its tree.
const GIT_DIR: &str = ".git";
/// The folders at the top of the mount that a repository's own of that name is never moved into:
/// `home` is where the harness and git read their settings from, and the staging folder holds the
/// markers.
const PRIVATE_DIRS: [&str; 2] = [HOME_DIR, STAGING_DIR];
/// Under the staging folder: what `git clone` wrote.
const STAGED_TREE: &str = "tree";
/// Under the staging folder, beside the tree: a clone has begun and its tree is not all moved in.
const CLONING_MARKER: &str = "cloning";
/// Under the staging folder, beside the tree: `git clone` finished and only the move is left.
const CLONED_MARKER: &str = "cloned";
/// How many of git's last stderr lines go into the notice shown to the user.
const NOTICE_LINES: usize = 6;

/// What to clone and where.
#[derive(Clone)]
pub struct CloneSpec {
    pub repo: String,
    pub token: Option<String>,
    pub mount: PathBuf,
    pub timeout: Duration,
}

impl std::fmt::Debug for CloneSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CloneSpec")
            .field("repo", &self.repo)
            .field("token", &self.token.as_ref().map(|_| "***"))
            .field("mount", &self.mount)
            .field("timeout", &self.timeout)
            .finish()
    }
}

impl CloneSpec {
    /// From `WORKSPACE_REPO`, `WORKSPACE_REPO_TOKEN` and `WORKSPACE_CLONE_TIMEOUT_SECS`; `None`
    /// when no repository is configured.
    pub fn from_env(mount: PathBuf) -> Option<Self> {
        let repo = std::env::var(REPO_ENV)
            .ok()
            .filter(|r| !r.trim().is_empty())?;
        let timeout = std::env::var(TIMEOUT_ENV)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|secs| *secs > 0)
            .map_or(DEFAULT_TIMEOUT, Duration::from_secs);
        Some(Self {
            repo,
            token: std::env::var(REPO_TOKEN_ENV).ok().filter(|t| !t.is_empty()),
            mount,
            timeout,
        })
    }
}

/// Whether the workspace still wants its repository: it has no `.git` and holds nothing but the
/// image's `home/` directory. A workspace with anything else in it is the user's, and is left
/// alone.
pub fn needs_clone(mount: &Path) -> io::Result<bool> {
    let entries = match std::fs::read_dir(mount) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let name = entry?.file_name();
        if name != HOME_DIR && name != STAGING_DIR {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Clone the repository if the workspace needs it. `Some(notice)` is the user-facing message when
/// it failed; `None` when it succeeded or was not needed.
pub async fn ensure_cloned(spec: &CloneSpec) -> Option<String> {
    match next_step(&spec.mount) {
        Ok(Step::LeaveAlone) => {
            tracing::info!("workspace already has content; not cloning");
            return None;
        }
        Ok(Step::FinishMove) => {
            tracing::info!("finishing the move of an interrupted clone into the workspace");
            return move_staged(&spec.mount)
                .err()
                .map(|e| format!("clone failed: {e}"));
        }
        Ok(Step::Clone) => {}
        Err(e) => return Some(format!("clone failed: cannot read the workspace: {e}")),
    }
    tracing::info!(mount = %spec.mount.display(), "cloning the session's repository");
    match clone_into_workspace(spec).await {
        Ok(()) => {
            tracing::info!("repository cloned");
            None
        }
        Err(reason) => {
            let reason = redact(&reason, spec.token.as_deref());
            tracing::error!(%reason, "repository clone failed");
            Some(format!("clone failed: {reason}"))
        }
    }
}

/// What a start owes the workspace.
enum Step {
    Clone,
    FinishMove,
    LeaveAlone,
}

/// The step the staging folder's markers and the workspace call for (the table in the module's
/// docs). A folder no clone is under way in is removed.
fn next_step(mount: &Path) -> io::Result<Step> {
    let staging = mount.join(STAGING_DIR);
    // The markers before `needs_clone`: a partly moved clone looks like content of the user's.
    if staging.join(CLONING_MARKER).try_exists()? {
        return Ok(if staging.join(CLONED_MARKER).try_exists()? {
            Step::FinishMove
        } else {
            Step::Clone
        });
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(if needs_clone(mount)? {
        Step::Clone
    } else {
        Step::LeaveAlone
    })
}

/// Why `git clone` left no repository.
struct CloneError {
    reason: String,
    /// A signal ended git, as a suspend's does (it reaches the shim's whole process group): the
    /// clone was cut short rather than refused, and the next start makes it again.
    interrupted: bool,
}

impl From<String> for CloneError {
    fn from(reason: String) -> Self {
        Self {
            reason,
            interrupted: false,
        }
    }
}

async fn clone_into_workspace(spec: &CloneSpec) -> Result<(), String> {
    let staging = spec.mount.join(STAGING_DIR);
    if let Err(e) = clone_into_staging(spec, &staging).await {
        if !e.interrupted {
            discard_staging(&staging);
        }
        return Err(e.reason);
    }
    move_staged(&spec.mount).map_err(|e| e.to_string())
}

/// Clone into the staging folder: marked as under way before git starts, and as cloned once it is
/// done.
async fn clone_into_staging(spec: &CloneSpec, staging: &Path) -> Result<(), CloneError> {
    std::fs::create_dir_all(staging).map_err(|e| e.to_string())?;
    // The marker before the clearing, which can itself be cut short.
    std::fs::write(staging.join(CLONING_MARKER), "").map_err(|e| e.to_string())?;
    let tree = staging.join(STAGED_TREE);
    let _ = std::fs::remove_dir_all(&tree);
    let askpass = match &spec.token {
        Some(token) => Some(AskpassFile::create(token).map_err(|e| format!("askpass: {e}"))?),
        None => None,
    };
    run_git_clone(spec, &tree, askpass.as_ref()).await?;
    std::fs::write(staging.join(CLONED_MARKER), "").map_err(|e| e.to_string())?;
    Ok(())
}

/// Remove the staging folder of a clone that is over. Its marker goes first, so a removal cut
/// short is never taken for a clone cut short.
fn discard_staging(staging: &Path) {
    let _ = std::fs::remove_file(staging.join(CLONING_MARKER));
    let _ = std::fs::remove_dir_all(staging);
}

/// Move a finished clone out of staging into the mount, then remove staging. Safe to run again
/// after it was cut short: an entry already moved is no longer in staging. A failed move keeps
/// staging and its markers for the next start.
fn move_staged(mount: &Path) -> io::Result<()> {
    let staging = mount.join(STAGING_DIR);
    let tree = staging.join(STAGED_TREE);
    if tree.try_exists()? {
        move_tree(&tree, mount)?;
    }
    // This marker first, so a removal cut short never moves a skipped entry in later.
    std::fs::remove_file(staging.join(CLONING_MARKER))?;
    let _ = std::fs::remove_dir_all(&staging);
    exclude_private_dirs(mount);
    Ok(())
}

/// Make the workspace's repository, if it has one, ignore [`PRIVATE_DIRS`]. Best effort: a failure
/// is only logged.
pub(crate) fn exclude_private_dirs(mount: &Path) {
    if let Err(e) = try_exclude_private_dirs(mount) {
        tracing::warn!(error = %e, "could not exclude the private folders from the workspace's repository");
    }
}

/// Append to `.git/info/exclude` the line of each private folder it lacks. Only where `.git` is a
/// folder of the workspace's own: a link or a gitfile leads to a repository elsewhere.
fn try_exclude_private_dirs(mount: &Path) -> io::Result<()> {
    let git_dir = mount.join(GIT_DIR);
    match git_dir.symlink_metadata() {
        Ok(found) if found.is_dir() => {}
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    }
    let info = git_dir.join("info");
    let exclude = info.join("exclude");
    let existing = match std::fs::read(&exclude) {
        Ok(existing) => existing,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(e) => return Err(e),
    };
    let text = String::from_utf8_lossy(&existing);
    let mut missing: String = PRIVATE_DIRS
        .iter()
        .map(|dir| format!("/{dir}/"))
        .filter(|pattern| !text.lines().any(|line| line == pattern))
        .map(|pattern| pattern + "\n")
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    if !existing.is_empty() && !existing.ends_with(b"\n") {
        missing.insert(0, '\n');
    }
    std::fs::create_dir_all(&info)?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&exclude)?
        .write_all(missing.as_bytes())
}

fn allowed_protocols() -> &'static str {
    // `file` lets this module's own tests clone from a local bare repository.
    if cfg!(test) {
        "https:ssh:file"
    } else {
        "https:ssh"
    }
}

async fn run_git_clone(
    spec: &CloneSpec,
    target: &Path,
    askpass: Option<&AskpassFile>,
) -> Result<(), CloneError> {
    let mut command = Command::new("git");
    command
        .args(["clone", "--depth", "1", "--", &spec.repo])
        .arg(target)
        .env("GIT_ALLOW_PROTOCOL", allowed_protocols())
        .env("GIT_TERMINAL_PROMPT", "0")
        .env_remove(REPO_TOKEN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    if let Some(askpass) = askpass {
        command.env("GIT_ASKPASS", askpass.path());
    }
    let mut child = crate::reaper::OwnChild::spawn(&mut command)
        .map_err(|e| format!("could not run git: {e}"))?;
    let stderr = child
        .take_stderr()
        .ok_or_else(|| "git stderr not piped".to_owned())?;
    let token = spec.token.clone();
    // Git's stderr goes to the shim log line by line; the tail is kept for the user's notice.
    let logger = tokio::spawn(async move {
        let mut tail: Vec<String> = Vec::new();
        let mut lines = BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            // Git can echo a URL or a header carrying the credential: nothing it prints is logged
            // or shown to the user unredacted.
            let line = redact(&line, token.as_deref());
            tracing::info!(target: "git", "{line}");
            tail.push(line);
            if tail.len() > NOTICE_LINES {
                tail.remove(0);
            }
        }
        tail
    });
    let status = match tokio::time::timeout(spec.timeout, child.wait()).await {
        Ok(status) => status.map_err(|e| format!("git did not finish: {e}"))?,
        Err(_) => {
            let _ = child.kill().await;
            return Err(format!("timed out after {} s", spec.timeout.as_secs()).into());
        }
    };
    let tail = logger.await.unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        let detail = tail.join("; ");
        Err(CloneError {
            reason: if detail.is_empty() {
                format!("git exited with {status}")
            } else {
                detail
            },
            interrupted: status.signal().is_some(),
        })
    }
}

/// Move a clone's tree into the mount by [`place`]'s rule, but for two names at its top:
/// [`PRIVATE_DIRS`] are never moved in, and `.git` is moved in whole or not at all, since merging
/// two repositories' data damages both.
fn move_tree(tree: &Path, mount: &Path) -> io::Result<()> {
    for entry in std::fs::read_dir(tree)? {
        let entry = entry?;
        let name = entry.file_name();
        if PRIVATE_DIRS.iter().any(|private| name == *private) {
            tracing::warn!(entry = ?name, "the repository's folder has a private folder's name; skipping it");
            continue;
        }
        let existing_dir = if name == GIT_DIR {
            ExistingDir::Keep
        } else {
            ExistingDir::Merge
        };
        place(&entry, &mount.join(&name), existing_dir)?;
    }
    Ok(())
}

/// What [`place`] does with a folder the workspace has too.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ExistingDir {
    Merge,
    Keep,
}

/// Move one staged entry to `dest`: renamed there when nothing is, merged when both are folders
/// (unless `existing_dir` keeps the workspace's), else left in staging with a warning, the
/// workspace's kept. A plain file created at `dest` in the instant between the look and the rename
/// is still replaced: an accepted window.
fn place(entry: &DirEntry, dest: &Path, existing_dir: ExistingDir) -> io::Result<()> {
    // Neither type follows a symlink: one is never merged through, and a dangling one, which
    // `exists` would miss, is not replaced.
    let existing = match dest.symlink_metadata() {
        Ok(existing) => existing,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let Err(failed) = std::fs::rename(entry.path(), dest) else {
                return Ok(());
            };
            // Something created there since the look is an existing entry like any other.
            dest.symlink_metadata().map_err(|_| failed)?
        }
        Err(e) => return Err(e),
    };
    let both_dirs = existing.is_dir() && entry.file_type()?.is_dir();
    if !both_dirs || existing_dir == ExistingDir::Keep {
        tracing::warn!(entry = %dest.display(), "workspace already has this entry; keeping it");
        return Ok(());
    }
    for child in std::fs::read_dir(entry.path())? {
        let child = child?;
        place(&child, &dest.join(child.file_name()), ExistingDir::Merge)?;
    }
    Ok(())
}

fn redact(text: &str, token: Option<&str>) -> String {
    match token {
        Some(token) if !token.is_empty() => text.replace(token, "***"),
        _ => text.to_owned(),
    }
}

/// The `GIT_ASKPASS` script: answers git's username prompt with a fixed name and its password
/// prompt with the token. Created private and removed on drop.
pub struct AskpassFile(PathBuf);

impl AskpassFile {
    pub fn create(token: &str) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let path =
            std::env::temp_dir().join(format!("nasiko-askpass-{}-{nanos}", std::process::id()));
        // Owner-only. It must be executable for git to run it, so 0700 rather than 0600.
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&path)?;
        let quoted = token.replace('\'', "'\\''");
        write!(
            file,
            "#!/bin/sh\ncase \"$1\" in\n  Username*) printf '%s\\n' 'x-access-token' ;;\n  *) printf '%s\\n' '{quoted}' ;;\nesac\n"
        )?;
        Ok(Self(path))
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for AskpassFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn touch(dir: &Path, name: &str) {
        std::fs::create_dir_all(dir.join(name)).unwrap();
    }

    #[test]
    fn an_empty_or_home_only_workspace_wants_the_clone() {
        let dir = tempfile::tempdir().unwrap();
        assert!(needs_clone(dir.path()).unwrap());
        touch(dir.path(), "home");
        assert!(needs_clone(dir.path()).unwrap());
        assert!(needs_clone(&dir.path().join("missing")).unwrap());
    }

    #[test]
    fn a_workspace_with_content_or_a_repository_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), "home");
        touch(dir.path(), ".git");
        assert!(!needs_clone(dir.path()).unwrap());
        let other = tempfile::tempdir().unwrap();
        touch(other.path(), "src");
        assert!(!needs_clone(other.path()).unwrap());
    }

    #[test]
    fn the_askpass_file_is_private_answers_both_prompts_and_is_removed() {
        let path;
        {
            let askpass = AskpassFile::create("tok'en").unwrap();
            path = askpass.path().to_owned();
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700, "owner only");
            // Another test thread that forks between this file's `open` and `close` holds its write
            // fd until its own exec, and running the file then fails with ETXTBSY. It clears at once.
            let answer = |prompt: &str| {
                for _ in 0..20 {
                    match std::process::Command::new(&path).arg(prompt).output() {
                        Ok(out) => return String::from_utf8(out.stdout).unwrap(),
                        Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                            std::thread::sleep(std::time::Duration::from_millis(10));
                        }
                        Err(e) => panic!("running the askpass file: {e}"),
                    }
                }
                panic!("the askpass file stayed busy");
            };
            assert_eq!(
                answer("Username for 'https://github.com': "),
                "x-access-token\n"
            );
            assert_eq!(answer("Password for 'https://x@github.com': "), "tok'en\n");
        }
        assert!(!path.exists(), "removed after the clone");
    }

    #[test]
    fn a_token_is_redacted_from_a_failure_message() {
        assert_eq!(redact("bad tok123 here", Some("tok123")), "bad *** here");
        assert_eq!(redact("plain", None), "plain");
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }

    /// A bare repository with one commit, as a `file://` URL.
    fn bare_repo() -> (tempfile::TempDir, String) {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("work");
        std::fs::create_dir(&work).unwrap();
        git(&work, &["init", "-q", "-b", "main"]);
        std::fs::write(work.join("README.md"), "hello").unwrap();
        git(&work, &["add", "."]);
        git(&work, &["commit", "-q", "-m", "init"]);
        let bare = root.path().join("bare.git");
        git(
            root.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        let url = format!("file://{}", bare.display());
        (root, url)
    }

    fn spec(repo: String, mount: &Path) -> CloneSpec {
        CloneSpec {
            repo,
            token: None,
            mount: mount.to_owned(),
            timeout: Duration::from_secs(60),
        }
    }

    #[tokio::test]
    async fn the_repo_is_cloned_into_the_mount_itself_beside_the_images_home() {
        let (_keep, url) = bare_repo();
        let mount = tempfile::tempdir().unwrap();
        touch(mount.path(), "home");

        assert_eq!(ensure_cloned(&spec(url, mount.path())).await, None);
        assert_eq!(
            std::fs::read_to_string(mount.path().join("README.md")).unwrap(),
            "hello"
        );
        let exclude = std::fs::read_to_string(mount.path().join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|line| line == "/home/"), "{exclude}");
        assert!(
            mount.path().join("home").exists(),
            "the image's home is kept"
        );
        assert!(
            !mount.path().join(STAGING_DIR).exists(),
            "no staging left behind"
        );
        // The workspace now has a repository, so it is not cloned again.
        assert!(!needs_clone(mount.path()).unwrap());
    }

    #[test]
    fn the_private_folders_are_excluded_once_and_only_from_the_workspaces_own_repository() {
        let mount = tempfile::tempdir().unwrap();
        exclude_private_dirs(mount.path());
        assert!(!mount.path().join(".git").exists(), "no repository is made");

        let gitfile = tempfile::tempdir().unwrap();
        std::fs::write(gitfile.path().join(".git"), "gitdir: /elsewhere").unwrap();
        try_exclude_private_dirs(gitfile.path()).unwrap();

        touch(mount.path(), ".git");
        let exclude = mount.path().join(".git/info/exclude");
        exclude_private_dirs(mount.path());
        assert_eq!(
            std::fs::read_to_string(&exclude).unwrap(),
            "/home/\n/.nasiko-clone/\n"
        );

        std::fs::write(&exclude, "# mine\n/home/\n*.log").unwrap();
        for _ in 0..2 {
            exclude_private_dirs(mount.path());
            assert_eq!(
                std::fs::read_to_string(&exclude).unwrap(),
                "# mine\n/home/\n*.log\n/.nasiko-clone/\n"
            );
        }
    }

    #[tokio::test]
    async fn a_move_cut_short_is_finished_on_the_next_start() {
        let mount = tempfile::tempdir().unwrap();
        touch(mount.path(), "home");
        // `.git` had been moved when the shim died; the rest had not.
        touch(mount.path(), ".git");
        let staging = mount.path().join(STAGING_DIR);
        touch(&staging, "tree/src");
        std::fs::write(staging.join("tree/README.md"), "hello").unwrap();
        std::fs::write(staging.join(CLONING_MARKER), "").unwrap();
        std::fs::write(staging.join(CLONED_MARKER), "").unwrap();

        // The repository is not reachable: finishing the move must not clone again.
        let spec = spec("file:///definitely/not/a/repo".into(), mount.path());
        assert_eq!(ensure_cloned(&spec).await, None);
        assert!(mount.path().join("src").exists());
        assert_eq!(
            std::fs::read_to_string(mount.path().join("README.md")).unwrap(),
            "hello"
        );
        assert!(!staging.exists(), "no staging left behind");
    }

    #[test]
    fn a_move_merges_folders_but_keeps_the_users_files_and_git_and_stays_out_of_home() {
        let mount = tempfile::tempdir().unwrap();
        touch(mount.path(), "home");
        touch(mount.path(), "src");
        touch(mount.path(), ".git");
        for file in ["src/notes.md", ".git/HEAD"] {
            std::fs::write(mount.path().join(file), "mine").unwrap();
        }
        let staging = mount.path().join(STAGING_DIR);
        touch(&staging, "tree/src");
        touch(&staging, "tree/home");
        touch(&staging, "tree/.git");
        for file in [
            "src/main.rs",
            "src/notes.md",
            "README.md",
            "home/planted",
            ".git/HEAD",
            ".git/packed-refs",
        ] {
            std::fs::write(staging.join("tree").join(file), "theirs").unwrap();
        }
        std::fs::write(staging.join(CLONING_MARKER), "").unwrap();

        move_staged(mount.path()).unwrap();
        let read = |name: &str| std::fs::read_to_string(mount.path().join(name)).unwrap();
        assert_eq!(read("src/main.rs"), "theirs");
        assert_eq!(read("README.md"), "theirs");
        assert_eq!(read("src/notes.md"), "mine", "never overwritten");
        assert!(!mount.path().join("home/planted").exists());
        assert_eq!(read(".git/HEAD"), "mine");
        assert!(
            !mount.path().join(".git/packed-refs").exists(),
            "a repository of the workspace's own is not merged into"
        );
        assert!(!staging.exists(), "no staging left behind");
    }

    #[tokio::test]
    async fn a_clone_cut_short_is_made_again_beside_a_file_the_user_saved_meanwhile() {
        let (_keep, url) = bare_repo();
        let mount = tempfile::tempdir().unwrap();
        std::fs::write(mount.path().join("notes.txt"), "mine").unwrap();
        let staging = mount.path().join(STAGING_DIR);
        touch(&staging, "tree/half");
        std::fs::write(staging.join(CLONING_MARKER), "").unwrap();

        assert_eq!(ensure_cloned(&spec(url, mount.path())).await, None);
        let read = |name: &str| std::fs::read_to_string(mount.path().join(name)).unwrap();
        assert_eq!(read("README.md"), "hello");
        assert_eq!(read("notes.txt"), "mine", "the user's file is kept");
        assert!(!mount.path().join("half").exists());
        assert!(!staging.exists(), "no staging left behind");
    }

    #[tokio::test]
    async fn a_failed_clone_reports_why_and_leaves_the_workspace_retryable() {
        let mount = tempfile::tempdir().unwrap();
        let notice = ensure_cloned(&spec("file:///definitely/not/a/repo".into(), mount.path()))
            .await
            .expect("a failure notice");
        assert!(notice.starts_with("clone failed: "), "{notice}");
        assert!(
            needs_clone(mount.path()).unwrap(),
            "still empty, so the next start retries"
        );
    }

    #[tokio::test]
    async fn a_workspace_with_content_is_not_cloned_into() {
        let (_keep, url) = bare_repo();
        let mount = tempfile::tempdir().unwrap();
        touch(mount.path(), "mine");
        assert_eq!(ensure_cloned(&spec(url, mount.path())).await, None);
        assert!(!mount.path().join("README.md").exists());
    }

    #[tokio::test]
    async fn a_clone_that_outlasts_its_timeout_fails_with_a_timeout_notice() {
        let (_keep, url) = bare_repo();
        let mount = tempfile::tempdir().unwrap();
        let mut slow = spec(url, mount.path());
        slow.timeout = Duration::from_millis(1);
        let notice = ensure_cloned(&slow).await.expect("a failure notice");
        assert!(notice.contains("timed out"), "{notice}");
        assert!(needs_clone(mount.path()).unwrap());
    }
}
