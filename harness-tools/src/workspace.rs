//! Workspace root and path confinement.

use std::path::{Component, Path, PathBuf};

use crate::ToolError;

/// A directory every built-in tool is confined to.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    /// Opens a workspace at `root`, which must be an existing directory. The root is
    /// canonicalized so symlink checks compare real paths.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, ToolError> {
        let root = std::fs::canonicalize(root.as_ref()).map_err(|e| {
            ToolError::Io(format!("workspace root {}: {e}", root.as_ref().display()))
        })?;
        if !root.is_dir() {
            return Err(ToolError::Io(format!(
                "workspace root {} is not a directory",
                root.display()
            )));
        }
        Ok(Self { root })
    }

    /// The canonical workspace root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Resolves a user-supplied path to an absolute path inside the workspace.
    /// Rejects lexical escapes (`..`, absolute paths outside the root) and paths whose
    /// nearest existing ancestor is a symlink resolving outside the root.
    pub fn resolve(&self, path: &str) -> Result<PathBuf, ToolError> {
        let lexical = resolve_lexical(&self.root, path)?;
        // Symlink check: canonicalize the deepest existing ancestor.
        let mut existing = lexical.as_path();
        let mut rest = Vec::new();
        loop {
            if existing.symlink_metadata().is_ok() {
                break;
            }
            match (existing.parent(), existing.file_name()) {
                (Some(p), Some(name)) => {
                    rest.push(name.to_owned());
                    existing = p;
                }
                _ => break,
            }
        }
        let real = std::fs::canonicalize(existing)
            .map_err(|e| ToolError::Io(format!("{}: {e}", existing.display())))?;
        if !real.starts_with(&self.root) {
            return Err(ToolError::OutsideWorkspace(path.to_string()));
        }
        let mut out = real;
        for name in rest.into_iter().rev() {
            out.push(name);
        }
        Ok(out)
    }

    /// Displays `abs` relative to the root (for tool output).
    pub fn relative(&self, abs: &Path) -> String {
        abs.strip_prefix(&self.root)
            .unwrap_or(abs)
            .display()
            .to_string()
    }
}

/// Pure lexical resolution: joins `path` onto `root`, normalizes `.`/`..`, and errors if
/// the result leaves `root`. Does not touch the filesystem.
pub fn resolve_lexical(root: &Path, path: &str) -> Result<PathBuf, ToolError> {
    let p = Path::new(path);
    let joined = if p.is_absolute() {
        p.to_path_buf()
    } else {
        root.join(p)
    };
    let mut out = PathBuf::new();
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                if !out.pop() {
                    return Err(ToolError::OutsideWorkspace(path.to_string()));
                }
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    if !out.starts_with(root) {
        return Err(ToolError::OutsideWorkspace(path.to_string()));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_accepts_inside() {
        let r = Path::new("/ws");
        assert_eq!(
            resolve_lexical(r, "a/b.txt").unwrap(),
            Path::new("/ws/a/b.txt")
        );
        assert_eq!(resolve_lexical(r, "a/../c").unwrap(), Path::new("/ws/c"));
        assert_eq!(resolve_lexical(r, "/ws/x").unwrap(), Path::new("/ws/x"));
        assert_eq!(resolve_lexical(r, ".").unwrap(), Path::new("/ws"));
    }

    #[test]
    fn lexical_rejects_escape() {
        let r = Path::new("/ws");
        assert!(resolve_lexical(r, "../x").is_err());
        assert!(resolve_lexical(r, "a/../../x").is_err());
        assert!(resolve_lexical(r, "/etc/passwd").is_err());
        assert!(resolve_lexical(r, "/wsx/a").is_err());
    }

    #[test]
    fn resolve_new_file_and_nested() {
        let d = tempfile::tempdir().unwrap();
        let ws = Workspace::new(d.path()).unwrap();
        let p = ws.resolve("new/dir/f.txt").unwrap();
        assert!(p.starts_with(ws.root()));
        assert_eq!(ws.relative(&p), "new/dir/f.txt");
    }

    #[cfg(unix)]
    #[test]
    fn resolve_rejects_symlink_escape() {
        let outside = tempfile::tempdir().unwrap();
        let d = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), d.path().join("link")).unwrap();
        let ws = Workspace::new(d.path()).unwrap();
        assert!(matches!(
            ws.resolve("link/f"),
            Err(ToolError::OutsideWorkspace(_))
        ));
        assert!(matches!(
            ws.resolve("link"),
            Err(ToolError::OutsideWorkspace(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_allows_internal_symlink() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir(d.path().join("real")).unwrap();
        std::os::unix::fs::symlink(d.path().join("real"), d.path().join("link")).unwrap();
        let ws = Workspace::new(d.path()).unwrap();
        assert!(ws.resolve("link/f").unwrap().ends_with("real/f"));
    }

    #[test]
    fn new_rejects_missing_root() {
        assert!(Workspace::new("/definitely/not/here/xyz").is_err());
    }
}
