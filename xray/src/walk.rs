//! Finds an agent's own source files, for every language reader.
//!
//! Dependencies and build output are not the agent's code and produce false
//! findings: a committed `.venv` carries thousands of library files with
//! their own ports, paths and env reads. Those directories are skipped.
//!
//! An upload is chosen by its author, so reading is bounded ([`Limits`]): a file
//! too large to be hand-written source is skipped, and reading stops after too
//! many files or bytes. A stop is recorded, so the rules can say they are not
//! sure rather than pass on half the code.

use std::path::{Path, PathBuf};

/// How much of an upload is read.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Files read, at most.
    pub files: usize,
    /// A larger file is skipped: generated code or data, not the agent's source.
    pub file_bytes: u64,
    /// Bytes read across all files, at most.
    pub total_bytes: u64,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        files: 5_000,
        file_bytes: 1024 * 1024,
        total_bytes: 100 * 1024 * 1024,
    };
}

/// Directories never read: installed dependencies, build output, caches and
/// version control.
pub(crate) const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "__pycache__",
    "node_modules",
    "site-packages",
    ".venv",
    "venv",
    "vendor",
    "target",
    "dist",
    "build",
];

/// One source file, its path relative to the agent root (with `/`).
#[derive(Debug)]
pub struct SourceFile {
    pub path: String,
    pub text: String,
}

/// The source files read, and why reading stopped early, if it did.
#[derive(Debug, Default)]
pub struct SourceTree {
    pub files: Vec<SourceFile>,
    /// Set when a limit stopped reading: the rest of the source was not read.
    pub stopped: Option<String>,
}

/// Every readable UTF-8 file under `root` whose extension is one of
/// `extensions` (compared without case: `main.PY` is still Python), sorted by
/// path so a report does not depend on directory-listing order, within
/// [`Limits::DEFAULT`]. An unreadable file is skipped, never an error.
pub fn source_files(root: &Path, extensions: &[&str]) -> SourceTree {
    source_files_within(root, extensions, Limits::DEFAULT)
}

pub fn source_files_within(root: &Path, extensions: &[&str], limits: Limits) -> SourceTree {
    let mut walk = Walk {
        root,
        extensions,
        limits,
        tree: SourceTree::default(),
        bytes: 0,
    };
    // An explicit worklist rather than recursion: depth in an uploaded archive
    // is chosen by its author, and a blown stack aborts the process.
    let mut pending = vec![root.to_path_buf()];
    while walk.tree.stopped.is_none()
        && let Some(dir) = pending.pop()
    {
        walk.visit_dir(&dir, &mut pending);
    }
    let mut tree = walk.tree;
    tree.files.sort_by(|a, b| a.path.cmp(&b.path));
    tree
}

struct Walk<'a> {
    root: &'a Path,
    extensions: &'a [&'a str],
    limits: Limits,
    tree: SourceTree,
    bytes: u64,
}

impl Walk<'_> {
    fn visit_dir(&mut self, dir: &Path, pending: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            if self.tree.stopped.is_some() {
                return;
            }
            self.visit_entry(&entry, pending);
        }
    }

    fn visit_entry(&mut self, entry: &std::fs::DirEntry, pending: &mut Vec<PathBuf>) {
        // `file_type()` does not follow symlinks. A symlinked directory is
        // never descended into: an upload can hold a link back to an
        // ancestor, and following it loops until the path length limit.
        let Ok(file_type) = entry.file_type() else {
            return;
        };
        let path = entry.path();
        if file_type.is_dir() {
            if !is_skipped(&path) {
                pending.push(path);
            }
            return;
        }
        if !file_type.is_file() || !has_extension(&path, self.extensions) {
            return;
        }
        let Ok(size) = entry.metadata().map(|m| m.len()) else {
            return;
        };
        if size > self.limits.file_bytes {
            return;
        }
        if self.tree.files.len() >= self.limits.files {
            self.tree.stopped = Some(format!("reading stopped after {} files", self.limits.files));
            return;
        }
        if self.bytes + size > self.limits.total_bytes {
            self.tree.stopped = Some(format!(
                "reading stopped after {} MiB",
                self.limits.total_bytes / (1024 * 1024)
            ));
            return;
        }
        if let Ok(text) = std::fs::read_to_string(&path) {
            self.bytes += size;
            self.tree.files.push(SourceFile {
                path: relative_path(self.root, &path),
                text,
            });
        }
    }
}

fn is_skipped(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| SKIPPED_DIRS.contains(&name))
}

fn has_extension(path: &Path, extensions: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| extensions.iter().any(|want| e.eq_ignore_ascii_case(want)))
}

fn relative_path(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write(root: &Path, rel: &str, body: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn paths(files: &[SourceFile]) -> Vec<&str> {
        files.iter().map(|f| f.path.as_str()).collect()
    }

    #[test]
    fn finds_source_files_sorted_with_relative_paths() {
        let dir = tempdir().unwrap();
        write(dir.path(), "src/b.py", "");
        write(dir.path(), "a.PY", "");
        write(dir.path(), "README.md", "");
        assert_eq!(
            paths(&source_files(dir.path(), &["py"]).files),
            ["a.PY", "src/b.py"]
        );
    }

    /// A committed virtualenv or build output is not the agent's code.
    #[test]
    fn dependency_and_build_directories_are_skipped() {
        let dir = tempdir().unwrap();
        write(dir.path(), "main.py", "");
        for skipped in SKIPPED_DIRS {
            write(dir.path(), &format!("{skipped}/lib/x.py"), "");
        }
        write(dir.path(), "app/build_tools/y.py", "");
        assert_eq!(
            paths(&source_files(dir.path(), &["py"]).files),
            ["app/build_tools/y.py", "main.py"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_directory_loop_is_not_followed() {
        let dir = tempdir().unwrap();
        write(dir.path(), "main.py", "");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("loop")).unwrap();
        assert_eq!(paths(&source_files(dir.path(), &["py"]).files), ["main.py"]);
    }

    #[test]
    fn a_file_that_is_not_utf8_is_skipped() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("bad.py"), b"\xff\xfe").unwrap();
        assert!(source_files(dir.path(), &["py"]).files.is_empty());
    }

    fn tight(files: usize, file_bytes: u64, total_bytes: u64) -> Limits {
        Limits {
            files,
            file_bytes,
            total_bytes,
        }
    }

    /// Too large to be hand-written source: skipped, and reading goes on.
    #[test]
    fn a_file_over_the_size_limit_is_skipped() {
        let dir = tempdir().unwrap();
        write(dir.path(), "main.py", "x = 1\n");
        write(dir.path(), "generated.py", &"x".repeat(100));
        let tree = source_files_within(dir.path(), &["py"], tight(10, 50, 1000));
        assert_eq!(paths(&tree.files), ["main.py"]);
        assert_eq!(tree.stopped, None);
    }

    #[test]
    fn reading_stops_at_the_file_limit_and_says_so() {
        let dir = tempdir().unwrap();
        for n in 0..5 {
            write(dir.path(), &format!("m{n}.py"), "");
        }
        let tree = source_files_within(dir.path(), &["py"], tight(3, 50, 1000));
        assert_eq!(tree.files.len(), 3);
        assert_eq!(
            tree.stopped.as_deref(),
            Some("reading stopped after 3 files")
        );
    }

    #[test]
    fn reading_stops_at_the_byte_limit_and_says_so() {
        let dir = tempdir().unwrap();
        for n in 0..5 {
            write(dir.path(), &format!("m{n}.py"), &"x".repeat(40));
        }
        let tree = source_files_within(dir.path(), &["py"], tight(10, 50, 100));
        assert_eq!(tree.files.len(), 2);
        assert!(tree.stopped.is_some());
    }

    /// Files of other languages never count against the limits.
    #[test]
    fn only_the_readers_own_files_count() {
        let dir = tempdir().unwrap();
        write(dir.path(), "main.py", "");
        for n in 0..5 {
            write(dir.path(), &format!("asset{n}.json"), &"x".repeat(40));
        }
        let tree = source_files_within(dir.path(), &["py"], tight(1, 50, 50));
        assert_eq!(paths(&tree.files), ["main.py"]);
        assert_eq!(tree.stopped, None);
    }
}
