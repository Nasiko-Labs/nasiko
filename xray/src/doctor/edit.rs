//! File edits: a replacement of one byte range of one file, checked against
//! the text it expects to replace, so an edit never lands on a file that
//! changed since the proposal was made.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path};

use serde::{Deserialize, Serialize};

/// Replace `start_byte..end_byte` of `file` with `replacement`. An insert has
/// an empty range; a new file is an insert at 0 into a file that does not
/// exist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileEdit {
    /// Relative to the agent's root, with `/`.
    pub file: String,
    pub start_byte: usize,
    pub end_byte: usize,
    /// The text the range holds before the edit.
    pub original: String,
    pub replacement: String,
}

impl FileEdit {
    pub(crate) fn replace(
        file: &str,
        source: &str,
        start: usize,
        end: usize,
        with: String,
    ) -> Self {
        Self {
            file: file.to_string(),
            start_byte: start,
            end_byte: end,
            original: source.get(start..end).unwrap_or_default().to_string(),
            replacement: with,
        }
    }

    pub(crate) fn insert(file: &str, at: usize, text: String) -> Self {
        Self {
            file: file.to_string(),
            start_byte: at,
            end_byte: at,
            original: String::new(),
            replacement: text,
        }
    }

    fn overlaps(&self, other: &FileEdit) -> bool {
        self.file == other.file
            && (self.start_byte < other.end_byte && other.start_byte < self.end_byte
                || self.start_byte == other.start_byte)
    }
}

/// Why edits could not be applied. Nothing is written when any edit fails.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EditError {
    /// The path is absolute, climbs out of the agent's folder, or is empty.
    BadPath(String),
    /// The file no longer holds the text the edit expects.
    Stale(String),
    /// Two edits change the same part of one file.
    Overlap(String),
    Io(String),
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadPath(file) => write!(f, "{file} is not a path inside the agent's folder"),
            Self::Stale(file) => write!(f, "{file} changed since the fix was made"),
            Self::Overlap(file) => write!(f, "two fixes change the same part of {file}"),
            Self::Io(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for EditError {}

/// A path relative to the agent's root that stays inside it.
pub(crate) fn checked_path(file: &str) -> Result<&Path, EditError> {
    let path = Path::new(file);
    let inside = !file.is_empty()
        && path
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
    inside
        .then_some(path)
        .ok_or_else(|| EditError::BadPath(file.to_string()))
}

/// `text` with `edits` (all of one file) applied. An edit already applied (its
/// range now starts with its replacement) is skipped, so applying twice
/// changes nothing.
pub(crate) fn apply_to_text(
    file: &str,
    text: &str,
    edits: &[&FileEdit],
) -> Result<String, EditError> {
    let mut pending: Vec<&FileEdit> = Vec::new();
    for edit in edits {
        let current = text.get(edit.start_byte..edit.end_byte);
        if current == Some(edit.original.as_str()) {
            if pending.iter().any(|other| other.overlaps(edit)) {
                return Err(EditError::Overlap(file.to_string()));
            }
            pending.push(edit);
        } else if !already_applied(text, edit) {
            return Err(EditError::Stale(file.to_string()));
        }
    }
    pending.sort_by_key(|edit| std::cmp::Reverse(edit.start_byte));
    let mut out = text.to_string();
    for edit in pending {
        out.replace_range(edit.start_byte..edit.end_byte, &edit.replacement);
    }
    Ok(out)
}

fn already_applied(text: &str, edit: &FileEdit) -> bool {
    !edit.replacement.is_empty()
        && text
            .get(edit.start_byte..edit.start_byte + edit.replacement.len())
            .is_some_and(|there| there == edit.replacement)
}

/// The edits grouped by file, each file's new text worked out before any is
/// written: `(file, text before or None when new, text after)`.
pub(crate) fn plan(
    dir: &Path,
    edits: &[FileEdit],
) -> Result<Vec<(String, Option<String>, String)>, EditError> {
    let mut by_file: BTreeMap<&str, Vec<&FileEdit>> = BTreeMap::new();
    for edit in edits {
        checked_path(&edit.file)?;
        by_file.entry(edit.file.as_str()).or_default().push(edit);
    }
    by_file
        .into_iter()
        .map(|(file, edits)| {
            let path = dir.join(checked_path(file)?);
            let before = match std::fs::read_to_string(&path) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
                Err(error) => return Err(EditError::Io(format!("{file}: {error}"))),
            };
            let after = apply_to_text(file, before.as_deref().unwrap_or_default(), &edits)?;
            Ok((file.to_string(), before, after))
        })
        .collect()
}

/// Writes `edits` into the agent's files and returns the files that changed.
/// Every edit is checked first; on any error nothing is written.
pub fn apply(dir: &Path, edits: &[FileEdit]) -> Result<Vec<String>, EditError> {
    let planned = plan(dir, edits)?;
    let mut changed = Vec::new();
    for (file, before, after) in planned {
        if before.as_deref() == Some(after.as_str()) {
            continue;
        }
        let path = dir.join(checked_path(&file)?);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| EditError::Io(format!("{file}: {e}")))?;
        }
        std::fs::write(&path, after).map_err(|e| EditError::Io(format!("{file}: {e}")))?;
        changed.push(file);
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(start: usize, end: usize, original: &str, replacement: &str) -> FileEdit {
        FileEdit {
            file: "main.py".into(),
            start_byte: start,
            end_byte: end,
            original: original.into(),
            replacement: replacement.into(),
        }
    }

    #[test]
    fn edits_apply_from_the_end_so_earlier_ranges_stay_right() {
        let text = "run(host=\"127.0.0.1\", port=5000)";
        let host = edit(10, 19, "127.0.0.1", "0.0.0.0");
        let port = edit(27, 31, "5000", "8000");
        let out = apply_to_text("main.py", text, &[&host, &port]).unwrap();
        assert_eq!(out, "run(host=\"0.0.0.0\", port=8000)");
    }

    #[test]
    fn applying_twice_changes_nothing() {
        let text = "port=5000";
        let port = edit(5, 9, "5000", "8000");
        let once = apply_to_text("main.py", text, &[&port]).unwrap();
        assert_eq!(apply_to_text("main.py", &once, &[&port]).unwrap(), once);
    }

    #[test]
    fn a_changed_file_is_refused() {
        let port = edit(5, 9, "5000", "8000");
        assert_eq!(
            apply_to_text("main.py", "port=7777", &[&port]),
            Err(EditError::Stale("main.py".into()))
        );
    }

    #[test]
    fn overlapping_edits_are_refused() {
        let a = edit(0, 4, "port", "x");
        let b = edit(2, 6, "rt=5", "y");
        assert!(matches!(
            apply_to_text("main.py", "port=5000", &[&a, &b]),
            Err(EditError::Overlap(_))
        ));
    }

    #[test]
    fn a_path_outside_the_agent_is_refused() {
        for bad in ["", "/etc/passwd", "../x", "a/../../x"] {
            assert!(checked_path(bad).is_err(), "{bad}");
        }
        assert!(checked_path("src/main.py").is_ok());
    }

    #[test]
    fn apply_writes_only_when_every_edit_fits() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "port=5000").unwrap();
        let good = edit(5, 9, "5000", "8000");
        let stale = FileEdit {
            file: "other.py".into(),
            ..edit(0, 1, "z", "y")
        };
        std::fs::write(dir.path().join("other.py"), "a").unwrap();
        assert!(apply(dir.path(), &[good.clone(), stale]).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("main.py")).unwrap(),
            "port=5000"
        );
        assert_eq!(apply(dir.path(), &[good]).unwrap(), ["main.py"]);
    }

    #[test]
    fn an_insert_into_a_missing_file_creates_it() {
        let dir = tempfile::tempdir().unwrap();
        let new = FileEdit::insert("Dockerfile", 0, "FROM x\n".into());
        apply(dir.path(), &[new]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("Dockerfile")).unwrap(),
            "FROM x\n"
        );
    }
}
