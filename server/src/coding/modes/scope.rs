//! Where the paths a tool call names sit relative to the session's workspace.
//!
//! The check is lexical: `.` and `..` are resolved on the text, and nothing touches a filesystem
//! (the files live in the sandbox, not here). It therefore cannot see a symlink that leads out of
//! the workspace — the sandbox is the boundary, this only decides when a person is asked.
//!
//! Every doubt resolves to [`PathScope::Outside`], the answer that asks: an unknown workspace, an
//! empty list of roots, a path that climbs out of one, and a path that names no place at all
//! (`~/x`, `$HOME/x`, see [`names_no_place`]) all count as outside. So does a directory inside a
//! root that the session keeps from its agent: the harness's own `HOME`, whose settings decide
//! what the harness asks about, and the repository's `.git`, whose config and hooks name programs
//! git runs (see [`WorkspaceRoots::set_excluding`]).

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock};

use nasiko_types::session_mode::PathScope;

/// The directories a session's agent may change without asking, shared between the policy that
/// reads them and the turn that learns them.
///
/// The policy is built before the shim reports the workspace, so the roots arrive later, once. A
/// permission request that comes first sees no roots and asks. Cloning shares the cell.
#[derive(Debug, Clone, Default)]
pub struct WorkspaceRoots(Arc<OnceLock<Roots>>);

/// The roots, and the directories inside them that are not the agent's.
#[derive(Debug)]
struct Roots {
    roots: Vec<PathBuf>,
    excluded: Vec<PathBuf>,
}

impl WorkspaceRoots {
    /// Record the roots. Only the first call counts: a session has one workspace.
    pub fn set(&self, roots: Vec<PathBuf>) {
        self.set_excluding(roots, Vec::new());
    }

    /// Record the roots, and directories inside them that count as outside all the same. Only the
    /// first call counts.
    pub fn set_excluding(&self, roots: Vec<PathBuf>, excluded: Vec<PathBuf>) {
        let normalized = |paths: Vec<PathBuf>| -> Vec<PathBuf> {
            paths
                .into_iter()
                .map(|path| normalize(&path, &path))
                .collect()
        };
        let _ = self.0.set(Roots {
            roots: normalized(roots),
            excluded: normalized(excluded),
        });
    }

    /// The roots, without what is kept from the agent inside them; empty while unknown.
    pub fn directories(&self) -> &[PathBuf] {
        self.get().map_or(&[], |roots| &roots.roots)
    }

    fn get(&self) -> Option<&Roots> {
        self.0.get()
    }
}

impl Roots {
    /// Whether `path`, read against `base`, is under a root and under none of the exclusions.
    fn contain(&self, path: &Path, base: &Path) -> bool {
        let path = normalize(path, base);
        self.roots.iter().any(|root| path.starts_with(root))
            && !self.excluded.iter().any(|dir| path.starts_with(dir))
    }
}

/// `path` as a comparable absolute path: `.` and `..` resolved, and a relative path placed under
/// the first root (or `/` while the workspace is unknown), the way [`scope_of`] reads it.
pub fn resolve_path(path: &Path, roots: &WorkspaceRoots) -> PathBuf {
    let base = roots
        .get()
        .and_then(|roots| roots.roots.first())
        .map_or_else(|| PathBuf::from("/"), Clone::clone);
    normalize(path, &base)
}

/// Where `paths` sit against `roots`: all inside one of them, at least one outside, or none named.
pub fn scope_of(paths: &[PathBuf], roots: &WorkspaceRoots) -> PathScope {
    if paths.is_empty() {
        return PathScope::NoPaths;
    }
    let Some(roots) = roots.get() else {
        return PathScope::Outside;
    };
    // A relative path is the agent's own shorthand for "in the workspace", i.e. under the first root.
    let Some(base) = roots.roots.first() else {
        return PathScope::Outside;
    };
    let all_inside = paths
        .iter()
        .all(|path| !names_no_place(path) && roots.contain(path, base));
    if all_inside {
        PathScope::Within
    } else {
        PathScope::Outside
    }
}

/// Whether `path` is written as a home directory (`~`, `~/x`, `~user`) or a variable (`$HOME/x`).
/// A shell expands these, and a file API may or may not; either way where they land is unknown
/// here, and reading one as a name inside the workspace would let `~/.ssh/authorized_keys` through
/// unasked. A `~` or `$` that is not the first character, or comes after `./`, is just a name.
pub fn names_no_place(path: &Path) -> bool {
    path.to_str()
        .is_some_and(|path| path.starts_with('~') || path.starts_with('$'))
}

/// `path` made absolute against `base` with `.` and `..` resolved, without touching a filesystem.
/// Climbing above the root stays at the root, so `/workspace/../..` is `/`, never an escape hatch.
fn normalize(path: &Path, base: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            Component::ParentDir => {
                normalized.pop();
            }
            Component::CurDir => {}
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roots(paths: &[&str]) -> WorkspaceRoots {
        let roots = WorkspaceRoots::default();
        roots.set(paths.iter().map(PathBuf::from).collect());
        roots
    }

    fn scope(paths: &[&str], roots: &WorkspaceRoots) -> PathScope {
        let paths: Vec<PathBuf> = paths.iter().map(PathBuf::from).collect();
        scope_of(&paths, roots)
    }

    #[test]
    fn no_paths_is_no_paths_whatever_the_roots() {
        assert_eq!(scope(&[], &roots(&["/workspace"])), PathScope::NoPaths);
        assert_eq!(scope(&[], &WorkspaceRoots::default()), PathScope::NoPaths);
    }

    #[test]
    fn a_path_under_a_root_is_within() {
        let roots = roots(&["/workspace"]);
        assert_eq!(scope(&["/workspace/a.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["/workspace/dir/b.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["/workspace"], &roots), PathScope::Within);
    }

    #[test]
    fn a_sibling_that_merely_shares_the_prefix_is_outside() {
        let roots = roots(&["/workspace"]);
        assert_eq!(scope(&["/workspace2/a.rs"], &roots), PathScope::Outside);
        assert_eq!(scope(&["/workspace-old/a.rs"], &roots), PathScope::Outside);
    }

    #[test]
    fn dot_dot_cannot_climb_out() {
        let roots = roots(&["/workspace"]);
        assert_eq!(
            scope(&["/workspace/../etc/passwd"], &roots),
            PathScope::Outside
        );
        assert_eq!(scope(&["/workspace/a/../../x"], &roots), PathScope::Outside);
        assert_eq!(
            scope(&["/workspace/../../../.."], &roots),
            PathScope::Outside
        );
        // ...but a `..` that stays inside is fine.
        assert_eq!(scope(&["/workspace/a/../b.rs"], &roots), PathScope::Within);
    }

    #[test]
    fn a_relative_path_is_resolved_against_the_first_root() {
        let roots = roots(&["/workspace/s-1"]);
        assert_eq!(scope(&["src/main.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["./src/main.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["../s-2/x"], &roots), PathScope::Outside);
    }

    #[test]
    fn any_path_outside_makes_the_whole_call_outside() {
        let roots = roots(&["/workspace"]);
        assert_eq!(
            scope(&["/workspace/a.rs", "/etc/hosts"], &roots),
            PathScope::Outside
        );
        assert_eq!(
            scope(&["/workspace/a.rs", "/workspace/b.rs"], &roots),
            PathScope::Within
        );
    }

    #[test]
    fn every_root_counts() {
        let roots = roots(&["/workspace", "/scratch/s-1"]);
        assert_eq!(scope(&["/scratch/s-1/cache/x"], &roots), PathScope::Within);
        assert_eq!(scope(&["/scratch/s-2/x"], &roots), PathScope::Outside);
    }

    #[test]
    fn unset_or_empty_roots_ask() {
        assert_eq!(
            scope(&["/workspace/a.rs"], &WorkspaceRoots::default()),
            PathScope::Outside
        );
        assert_eq!(scope(&["/workspace/a.rs"], &roots(&[])), PathScope::Outside);
    }

    #[test]
    fn roots_are_set_once_and_shared_between_clones() {
        let roots = roots(&["/workspace"]);
        let clone = roots.clone();
        clone.set(vec![PathBuf::from("/elsewhere")]);
        assert_eq!(scope(&["/workspace/a.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["/elsewhere/a.rs"], &roots), PathScope::Outside);
    }

    #[test]
    fn a_root_with_trailing_slash_or_dot_dot_is_normalised() {
        let roots = roots(&["/workspace/", "/tmp/x/../scratch"]);
        assert_eq!(scope(&["/workspace/a.rs"], &roots), PathScope::Within);
        assert_eq!(scope(&["/tmp/scratch/a"], &roots), PathScope::Within);
        assert_eq!(scope(&["/tmp/x/a"], &roots), PathScope::Outside);
    }

    #[test]
    fn a_home_or_variable_path_is_outside_whatever_the_roots() {
        let roots = roots(&["/workspace"]);
        for path in [
            "~",
            "~/.ssh/id_rsa",
            "~root/x",
            "$HOME/x",
            "${HOME}/x",
            "$PWD",
        ] {
            assert_eq!(scope(&[path], &roots), PathScope::Outside, "{path}");
        }
        // One such path makes the whole call outside.
        assert_eq!(
            scope(&["/workspace/a.rs", "~/.bashrc"], &roots),
            PathScope::Outside
        );
    }

    #[test]
    fn an_excluded_directory_inside_a_root_and_everything_in_it_is_outside() {
        let roots = WorkspaceRoots::default();
        roots.set_excluding(
            vec![PathBuf::from("/workspace"), PathBuf::from("/scratch/s-1")],
            vec![PathBuf::from("/workspace/home/")],
        );
        for path in [
            "/workspace/home",
            "/workspace/home/.codex/config.toml",
            "home/.claude/settings.json",
            "./home",
            "/workspace/src/../home/.bashrc",
        ] {
            assert_eq!(scope(&[path], &roots), PathScope::Outside, "{path}");
        }
        for path in [
            "/workspace/homework/a",
            "/workspace/src/home/a",
            "/scratch/s-1/home",
        ] {
            assert_eq!(scope(&[path], &roots), PathScope::Within, "{path}");
        }
        assert_eq!(
            scope(&["/workspace/a.rs", "/workspace/home/.profile"], &roots),
            PathScope::Outside
        );
    }

    #[test]
    fn a_tilde_that_is_only_a_name_inside_the_workspace_is_inside() {
        let roots = roots(&["/workspace"]);
        for path in ["/workspace/~/x", "./~/x", "src/~backup", "/workspace/$HOME"] {
            assert_eq!(scope(&[path], &roots), PathScope::Within, "{path}");
        }
    }
}
