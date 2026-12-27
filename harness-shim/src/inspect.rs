//! Read-only looks into the session's workspace for the control plane: one file's text
//! (`POST /control/file`) and git's diff of some paths (`POST /control/git-diff`).
//!
//! The server uses them to show a tool call's change exactly: it reads the file an edit names to
//! give the edit real line numbers and a base hash, and takes git's diff of what an edit touched
//! when the agent sent no diff of its own (TECH-2026-019 §7, §8). The Files panel reads a file
//! here too, with its [`version`] to edit it against. Neither writes anything: git runs without
//! optional locks, so it never takes the index lock from the harness.
//!
//! Every path is confined to the workspace, or to the session's scratch folder for an absolute
//! path under it ([`confine_any`]): an absolute path must lie under one of them, `..` is refused,
//! and a symlink that leads out of it is refused, including one a not-yet-existing path would be
//! created through. Git's diff stays within the workspace.

use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::reaper::OwnChild;
use crate::server::{Relay, authorized};
use crate::version;

/// Largest file `/control/file` returns, in bytes.
const FILE_CAP: u64 = 1024 * 1024;
/// Largest patch `/control/git-diff` returns, in bytes.
const PATCH_CAP: usize = 1024 * 1024;
/// Most paths one `/control/git-diff` takes.
const MAX_PATHS: usize = 20;
/// How long one git command may run.
const GIT_TIMEOUT: Duration = Duration::from_secs(10);
/// Most untracked files one diff shows as added (each is its own git run); the rest are left out
/// and the patch is marked truncated. An unignored `node_modules` or build folder holds thousands.
const MAX_UNTRACKED: usize = 200;
/// How long one `/control/git-diff` may take in all, every git run included: under the server's
/// 25 s read (`DIFF_TIMEOUT` in its `sessions/files.rs`), so the server gets an answer, marked
/// truncated when time ran out, instead of timing out and starting the same sweep again.
const DIFF_BUDGET: Duration = Duration::from_secs(20);

pub(crate) fn routes() -> Router<Arc<Relay>> {
    Router::new()
        .route("/control/file", post(read_file))
        .route("/control/git-diff", post(git_diff))
}

#[derive(Deserialize)]
struct FileRequest {
    path: String,
}

/// What `/control/file` found.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum FileState {
    /// `version`: the text's [`crate::version`], for an edit made against it.
    Text {
        text: String,
        version: String,
    },
    Missing,
    Binary {
        size: u64,
    },
    TooLarge {
        size: u64,
    },
}

/// `POST /control/file {path}`: the file's text, or why there is none.
async fn read_file(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<FileRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(path) = confine_any(&relay.handshake().readable_roots(), &req.path) else {
        return (StatusCode::BAD_REQUEST, "path is outside the workspace").into_response();
    };
    match read_text(&path).await {
        Ok(state) => Json(state).into_response(),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

async fn read_text(path: &Path) -> std::io::Result<FileState> {
    let meta = match tokio::fs::metadata(path).await {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(FileState::Missing),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Ok(FileState::Missing);
    }
    if meta.len() > FILE_CAP {
        return Ok(FileState::TooLarge { size: meta.len() });
    }
    let bytes = tokio::fs::read(path).await?;
    let size = bytes.len() as u64;
    Ok(match String::from_utf8(bytes) {
        Ok(text) => FileState::Text {
            version: version::of_bytes(text.as_bytes()),
            text,
        },
        Err(_) => FileState::Binary { size },
    })
}

#[derive(Deserialize)]
struct DiffRequest {
    /// Absent or empty: the whole workspace.
    #[serde(default)]
    paths: Vec<String>,
}

/// What `/control/git-diff` found.
#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum DiffState {
    /// The workspace isn't a git repository, or git isn't installed.
    NoRepo,
    /// The paths' changes against `HEAD` (the index, before the first commit), untracked files
    /// as additions. Empty when nothing changed.
    Patch { patch: String, truncated: bool },
}

/// `POST /control/git-diff {paths}`: git's diff of the paths, at most [`MAX_PATHS`]; with no
/// paths, of every changed file in the workspace.
async fn git_diff(
    State(relay): State<Arc<Relay>>,
    headers: HeaderMap,
    Json(req): Json<DiffRequest>,
) -> Response {
    if !authorized(&relay, &headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mount = relay.handshake().mount().to_path_buf();
    if req.paths.is_empty() {
        return Json(diff(&mount, &[]).await).into_response();
    }
    let paths: Vec<String> = req
        .paths
        .iter()
        .take(MAX_PATHS)
        .filter_map(|p| relative(&mount, p))
        .collect();
    if paths.is_empty() {
        return (StatusCode::BAD_REQUEST, "no path inside the workspace").into_response();
    }
    Json(diff(&mount, &paths).await).into_response()
}

async fn diff(mount: &Path, paths: &[String]) -> DiffState {
    let mut git = Bounded {
        dir: mount,
        deadline: tokio::time::Instant::now() + DIFF_BUDGET,
        cut_short: false,
    };
    let in_repo = git.run(&["rev-parse", "--is-inside-work-tree"]).await;
    if in_repo.is_none_or(|out| out.code != Some(0)) {
        return DiffState::NoRepo;
    }
    let has_head = git
        .run(&["rev-parse", "--verify", "--quiet", "HEAD"])
        .await
        .is_some_and(|out| out.code == Some(0));

    // `-M`: a moved file is one rename, not a delete and an add.
    let mut args = vec!["diff", "-M", "--no-color", "--no-ext-diff", "--no-textconv"];
    if has_head {
        args.push("HEAD");
    }
    args.push("--");
    args.extend(paths.iter().map(String::as_str));
    let mut patch = git.run(&args).await.map(|o| o.stdout).unwrap_or_default();

    // Files git doesn't track yet show as added.
    let mut list = vec!["ls-files", "--others", "--exclude-standard", "-z", "--"];
    list.extend(paths.iter().map(String::as_str));
    let untracked = git.run(&list).await.map(|o| o.stdout).unwrap_or_default();
    for (i, file) in untracked
        .split(|b| *b == 0)
        .filter(|f| !f.is_empty())
        .enumerate()
    {
        if patch.len() > PATCH_CAP {
            break;
        }
        if i >= MAX_UNTRACKED || git.out_of_time() {
            git.cut_short = true;
            break;
        }
        let file = String::from_utf8_lossy(file);
        let args = ["diff", "--no-color", "--no-index", "--", "/dev/null", &file];
        if let Some(out) = git.run(&args).await {
            patch.extend_from_slice(&out.stdout);
        }
    }

    let truncated = git.cut_short || patch.len() > PATCH_CAP;
    patch.truncate(PATCH_CAP);
    if truncated {
        // End on a whole line, so the last hunk line isn't cut mid-way.
        let end = patch.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        patch.truncate(end);
    }
    DiffState::Patch {
        patch: String::from_utf8_lossy(&patch).into_owned(),
        truncated,
    }
}

/// Git runs in one directory that share one deadline, [`DIFF_BUDGET`] for a diff.
struct Bounded<'a> {
    dir: &'a Path,
    deadline: tokio::time::Instant,
    /// Set when a run was cut short or a file was left out, so the patch is incomplete.
    cut_short: bool,
}

impl Bounded<'_> {
    /// [`git`], stopped at the deadline. `None` when it fails, or when the deadline stopped it
    /// (which marks the result cut short).
    async fn run(&mut self, args: &[&str]) -> Option<GitOutput> {
        match tokio::time::timeout_at(self.deadline, git(self.dir, args)).await {
            Ok(out) => out,
            Err(_) => {
                self.cut_short = true;
                None
            }
        }
    }

    fn out_of_time(&self) -> bool {
        tokio::time::Instant::now() >= self.deadline
    }
}

struct GitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
}

/// Run git in `dir`, keeping at most a little over [`PATCH_CAP`] of its output. `None` when it
/// can't be run or runs past [`GIT_TIMEOUT`] (it is then killed).
async fn git(dir: &Path, args: &[&str]) -> Option<GitOutput> {
    let mut command = Command::new("git");
    command
        .arg("-c")
        .arg(format!("safe.directory={}", dir.display()))
        .arg("-c")
        .arg("core.quotepath=false")
        .args(args)
        .current_dir(dir)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = OwnChild::spawn(&mut command).ok()?;
    let stdout = child.take_stdout()?;
    let run = async move {
        let mut buf = Vec::new();
        stdout
            .take(PATCH_CAP as u64 + 1)
            .read_to_end(&mut buf)
            .await
            .ok()?;
        let status = child.wait().await.ok()?;
        Some(GitOutput {
            code: status.code(),
            stdout: buf,
        })
    };
    // A child dropped unwaited (on timeout) is killed.
    tokio::time::timeout(GIT_TIMEOUT, run).await.ok().flatten()
}

/// `path` inside one of `roots`, or `None` when it would leave them all. A relative path is the
/// first root's (the workspace); an absolute one may lie under any of them (the session's scratch
/// folder, say). Each root is checked as [`confine`] checks the workspace.
pub(crate) fn confine_any(roots: &[PathBuf], path: &str) -> Option<PathBuf> {
    let (workspace, others) = roots.split_first()?;
    if let Some(inside) = confine(workspace, path) {
        return Some(inside);
    }
    if !Path::new(path).is_absolute() {
        return None;
    }
    others.iter().find_map(|root| confine(root, path))
}

/// `path` inside the workspace `mount`, or `None` when it would leave it.
pub(crate) fn confine(mount: &Path, path: &str) -> Option<PathBuf> {
    let given = Path::new(path);
    let rel = if given.is_absolute() {
        given.strip_prefix(mount).ok()?
    } else {
        given
    };
    if rel
        .components()
        .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
    {
        return None;
    }
    let root = mount.canonicalize().ok()?;
    let real = resolve(&mount.join(rel))?;
    real.starts_with(&root).then_some(real)
}

/// Where `path` really leads: its deepest existing ancestor with every symlink followed, and the
/// rest of the path (which does not exist yet) appended. Following only the full path would miss
/// a write to `docs/new` where `docs` links out of the workspace. `None` when an entry exists but
/// cannot be followed, such as a symlink to nothing: writing there would create its target.
fn resolve(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        match existing.canonicalize() {
            Ok(real) => return Some(missing.iter().rev().fold(real, |p, part| p.join(part))),
            Err(_) if existing.symlink_metadata().is_ok() => return None,
            Err(_) => {
                missing.push(existing.file_name()?);
                existing = existing.parent()?;
            }
        }
    }
}

/// `path` as a path relative to `mount`, for git; `None` when it would leave the workspace.
fn relative(mount: &Path, path: &str) -> Option<String> {
    let full = confine(mount, path)?;
    let root = mount.canonicalize().unwrap_or_else(|_| mount.to_path_buf());
    let rel = full
        .strip_prefix(&root)
        .or_else(|_| full.strip_prefix(mount))
        .ok()?;
    let rel = rel.to_str()?;
    Some(if rel.is_empty() {
        ".".to_owned()
    } else {
        rel.to_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git_in(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.email=t@t", "-c", "user.name=t"])
            .args(args)
            .current_dir(dir)
            .status()
            .expect("git runs")
            .success();
        assert!(ok, "git {args:?}");
    }

    #[test]
    fn paths_stay_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        std::fs::write(mount.join("a.rs"), "x").unwrap();
        assert_eq!(confine(&mount, "a.rs"), Some(mount.join("a.rs")));
        let abs = mount.join("a.rs");
        assert_eq!(confine(&mount, abs.to_str().unwrap()), Some(abs));
        assert_eq!(
            confine(&mount, "new/file.rs"),
            Some(mount.join("new/file.rs"))
        );
        assert_eq!(confine(&mount, "../etc/passwd"), None);
        assert_eq!(confine(&mount, "/etc/passwd"), None);
        assert_eq!(
            relative(&mount, mount.join("a.rs").to_str().unwrap()).as_deref(),
            Some("a.rs")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_out_of_the_workspace_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret"), "s").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path().join("secret"), mount.join("link")).unwrap();
        assert_eq!(confine(&mount, "link"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_new_file_through_a_symlinked_directory_out_of_the_workspace_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), mount.join("docs")).unwrap();
        assert_eq!(confine(&mount, "docs/new.txt"), None);
        assert_eq!(confine(&mount, "docs/deeper/new.txt"), None);
        let abs = mount.join("docs/new.txt");
        assert_eq!(confine(&mount, abs.to_str().unwrap()), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_dangling_symlink_out_of_the_workspace_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path().join("not-yet"), mount.join("link")).unwrap();
        assert_eq!(confine(&mount, "link"), None);
    }

    #[cfg(unix)]
    #[test]
    fn an_absolute_path_in_the_scratch_folder_is_allowed_and_a_relative_one_is_the_workspaces() {
        let base = std::env::temp_dir().join(format!("confine-any-{}", std::process::id()));
        let mount = base.join("workspace");
        let scratch = base.join("scratch");
        std::fs::create_dir_all(&mount).unwrap();
        std::fs::create_dir_all(&scratch).unwrap();
        let mount = mount.canonicalize().unwrap();
        let scratch = scratch.canonicalize().unwrap();
        let roots = [mount.clone(), scratch.clone()];

        let in_scratch = scratch.join("cargo-target/debug/build.log");
        assert_eq!(
            confine_any(&roots, in_scratch.to_str().unwrap()),
            Some(in_scratch.clone())
        );
        // A relative path is the workspace's, never the scratch folder's.
        assert_eq!(
            confine_any(&roots, "cargo-target/x"),
            Some(mount.join("cargo-target/x"))
        );
        // Outside both, or climbing out of the scratch folder: refused.
        assert_eq!(confine_any(&roots, "/etc/passwd"), None);
        let climb = format!("{}/../etc", scratch.display());
        assert_eq!(confine_any(&roots, &climb), None);
        // With no scratch folder, only the workspace counts.
        assert_eq!(
            confine_any(std::slice::from_ref(&mount), in_scratch.to_str().unwrap()),
            None
        );
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_new_file_through_a_symlink_inside_the_workspace_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        std::fs::create_dir(mount.join("src")).unwrap();
        std::os::unix::fs::symlink(mount.join("src"), mount.join("alias")).unwrap();
        assert_eq!(
            confine(&mount, "alias/new/file.rs"),
            Some(mount.join("src/new/file.rs"))
        );
    }

    #[tokio::test]
    async fn a_file_reads_as_text_missing_or_binary() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path();
        std::fs::write(mount.join("a.rs"), "fn main() {}\n").unwrap();
        std::fs::write(mount.join("b.bin"), [0xff, 0xfe, 0x00]).unwrap();
        assert_eq!(
            read_text(&mount.join("a.rs")).await.unwrap(),
            FileState::Text {
                text: "fn main() {}\n".into(),
                version: version::of_bytes(b"fn main() {}\n"),
            }
        );
        assert_eq!(
            read_text(&mount.join("none")).await.unwrap(),
            FileState::Missing
        );
        assert_eq!(
            read_text(&mount.join("b.bin")).await.unwrap(),
            FileState::Binary { size: 3 }
        );
    }

    /// The version follows the content: rewriting the same bytes keeps it, an edit changes it.
    #[tokio::test]
    async fn a_texts_version_holds_for_the_same_content_and_changes_with_an_edit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.rs");
        let version_now = || async {
            match read_text(&path).await.unwrap() {
                FileState::Text { version, .. } => version,
                other => panic!("text, not {other:?}"),
            }
        };
        std::fs::write(&path, "one\n").unwrap();
        let first = version_now().await;
        std::fs::write(&path, "one\n").unwrap();
        assert_eq!(version_now().await, first, "same bytes, same version");
        std::fs::write(&path, "two\n").unwrap();
        assert_ne!(version_now().await, first, "an edit changes it");
    }

    #[tokio::test]
    async fn git_diff_shows_tracked_changes_and_new_files() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        assert_eq!(diff(&mount, &["a.rs".into()]).await, DiffState::NoRepo);

        git_in(&mount, &["init", "-q"]);
        std::fs::write(mount.join("a.rs"), "one\n").unwrap();
        git_in(&mount, &["add", "a.rs"]);
        git_in(&mount, &["commit", "-q", "-m", "init"]);
        std::fs::write(mount.join("a.rs"), "two\n").unwrap();
        std::fs::write(mount.join("new.rs"), "fresh\n").unwrap();

        let DiffState::Patch { patch, truncated } =
            diff(&mount, &["a.rs".into(), "new.rs".into()]).await
        else {
            panic!("a repository");
        };
        assert!(!truncated);
        assert!(patch.contains("-one\n+two"), "{patch}");
        assert!(
            patch.contains("+++ b/new.rs") && patch.contains("+fresh"),
            "{patch}"
        );

        let DiffState::Patch { patch, .. } = diff(&mount, &["other.rs".into()]).await else {
            panic!("a repository");
        };
        assert!(patch.is_empty(), "an untouched path has no diff");

        let DiffState::Patch { patch, .. } = diff(&mount, &[]).await else {
            panic!("a repository");
        };
        assert!(
            patch.contains("-one\n+two") && patch.contains("+++ b/new.rs"),
            "no paths is every changed file: {patch}"
        );
    }

    /// A workspace with more untracked files than one diff shows leaves the rest out and says so,
    /// rather than running git once for every one of them.
    #[tokio::test]
    async fn untracked_files_past_the_cap_are_left_out_and_the_patch_is_truncated() {
        let dir = tempfile::tempdir().unwrap();
        let mount = dir.path().canonicalize().unwrap();
        git_in(&mount, &["init", "-q"]);
        for i in 0..=MAX_UNTRACKED {
            std::fs::write(mount.join(format!("f{i:04}.txt")), "x\n").unwrap();
        }
        let DiffState::Patch { patch, truncated } = diff(&mount, &[]).await else {
            panic!("a repository");
        };
        assert!(truncated);
        assert_eq!(patch.matches("+++ b/").count(), MAX_UNTRACKED);
    }
}
