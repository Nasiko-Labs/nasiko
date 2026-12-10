//! A file's version, for edits made from the Files panel: the SHA-256 of its bytes, in hex.
//!
//! `/control/file` reports it with a file's text and `/control/write-file` takes it as
//! `if_version`, so an edit made against what the user read is refused when the file changed since
//! (an agent's write, say) instead of overwriting that change. It follows the content alone: a
//! rewrite of the same bytes keeps it, where a modification time would not. [`ABSENT`] names no
//! file at all, for an edit that may only create one.
//!
//! A create is one step (`O_EXCL`). A replace checks, then writes: a writer that changes the file
//! in between, a window of one hash, is not caught.

use std::fs::OpenOptions;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The version of a path where there is no file: an edit made against it only creates one.
pub(crate) const ABSENT: &str = "";

/// The version of a file holding `content`.
pub(crate) fn of_bytes(content: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(content);
    hex(hasher)
}

/// A write made against a version of the file, refused when the file is no longer at it.
pub(crate) struct Edit {
    pub(crate) path: PathBuf,
    pub(crate) content: String,
    /// The version the edit was made against; [`ABSENT`]: there must be no file yet.
    pub(crate) if_version: String,
}

/// How an [`Edit`] ended.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EditOutcome {
    /// Written: the file's new version.
    Written { version: String },
    /// Refused, the file left as it was. `current_version` is what is at the path now, the
    /// version to name to write over it: [`ABSENT`] when there is no file, `None` when there is
    /// something no version names (a directory, say).
    Conflict { current_version: Option<String> },
}

impl Edit {
    /// Write the file if it is still at the version the edit names, off the async runtime.
    pub(crate) async fn apply(self) -> io::Result<EditOutcome> {
        tokio::task::spawn_blocking(move || self.apply_now())
            .await
            .map_err(io::Error::other)?
    }

    fn apply_now(&self) -> io::Result<EditOutcome> {
        if self.if_version == ABSENT {
            self.create()
        } else {
            self.replace()
        }
    }

    /// Create the file, and its directories, unless something is already there.
    fn create(&self) -> io::Result<EditOutcome> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&self.path);
        match opened {
            Ok(mut file) => {
                file.write_all(self.content.as_bytes())?;
                Ok(self.written())
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(EditOutcome::Conflict {
                current_version: current(&self.path)?,
            }),
            Err(e) => Err(e),
        }
    }

    /// Overwrite the file if its content is still the version the edit names.
    fn replace(&self) -> io::Result<EditOutcome> {
        let current_version = current(&self.path)?;
        if current_version.as_deref() != Some(self.if_version.as_str()) {
            return Ok(EditOutcome::Conflict { current_version });
        }
        std::fs::write(&self.path, &self.content)?;
        Ok(self.written())
    }

    fn written(&self) -> EditOutcome {
        EditOutcome::Written {
            version: of_bytes(self.content.as_bytes()),
        }
    }
}

/// The version of what is at `path` now: [`ABSENT`] when nothing is, `None` when something that
/// is not a regular file is. A file is hashed as it is read, whatever its size.
fn current(path: &Path) -> io::Result<Option<String>> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Some(ABSENT.to_owned())),
        Err(e) => return Err(e),
    };
    if !meta.is_file() {
        return Ok(None);
    }
    let mut hasher = Sha256::new();
    io::copy(&mut std::fs::File::open(path)?, &mut hasher)?;
    Ok(Some(hex(hasher)))
}

fn hex(hasher: Sha256) -> String {
    format!("{:x}", hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edit(path: &Path, content: &str, if_version: &str) -> Edit {
        Edit {
            path: path.to_path_buf(),
            content: content.to_owned(),
            if_version: if_version.to_owned(),
        }
    }

    #[test]
    fn the_version_is_the_same_for_the_same_content_and_differs_for_other_content() {
        assert_eq!(of_bytes(b"one\n"), of_bytes(b"one\n"));
        assert_ne!(of_bytes(b"one\n"), of_bytes(b"two\n"));
        assert_eq!(of_bytes(b"one\n").len(), 64);
        assert_ne!(of_bytes(b""), ABSENT, "an empty file is not the absent one");
    }

    #[test]
    fn a_file_on_disk_has_the_version_of_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        assert_eq!(current(&path).unwrap().as_deref(), Some(ABSENT));
        std::fs::write(&path, "hello").unwrap();
        assert_eq!(current(&path).unwrap(), Some(of_bytes(b"hello")));
        assert_eq!(current(dir.path()).unwrap(), None, "a directory has none");
    }

    #[test]
    fn an_edit_at_the_current_version_writes_and_answers_the_new_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "before").unwrap();
        let outcome = edit(&path, "after", &of_bytes(b"before"))
            .apply_now()
            .unwrap();
        assert_eq!(
            outcome,
            EditOutcome::Written {
                version: of_bytes(b"after")
            }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after");
    }

    #[test]
    fn an_edit_against_an_old_version_is_refused_with_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "changed by the agent").unwrap();
        let outcome = edit(&path, "mine", &of_bytes(b"what I read"))
            .apply_now()
            .unwrap();
        assert_eq!(
            outcome,
            EditOutcome::Conflict {
                current_version: Some(of_bytes(b"changed by the agent"))
            }
        );
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "changed by the agent",
            "the file is left as it was"
        );
    }

    #[test]
    fn an_edit_against_a_deleted_file_is_refused_with_the_absent_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gone.txt");
        let outcome = edit(&path, "mine", &of_bytes(b"what I read"))
            .apply_now()
            .unwrap();
        assert_eq!(
            outcome,
            EditOutcome::Conflict {
                current_version: Some(ABSENT.to_owned())
            }
        );
        assert!(!path.exists(), "a replace never creates the file");
    }

    #[test]
    fn a_create_writes_a_new_file_and_its_directories() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/dir/a.txt");
        let outcome = edit(&path, "fresh", ABSENT).apply_now().unwrap();
        assert_eq!(
            outcome,
            EditOutcome::Written {
                version: of_bytes(b"fresh")
            }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "fresh");
    }

    #[test]
    fn a_create_over_an_existing_file_is_refused_with_its_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        std::fs::write(&path, "already here").unwrap();
        let outcome = edit(&path, "mine", ABSENT).apply_now().unwrap();
        assert_eq!(
            outcome,
            EditOutcome::Conflict {
                current_version: Some(of_bytes(b"already here"))
            }
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "already here");
    }

    #[test]
    fn an_edit_over_a_directory_is_refused_with_no_version() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let path = dir.path().join("sub");
        for if_version in [ABSENT.to_owned(), of_bytes(b"x")] {
            let outcome = edit(&path, "mine", &if_version).apply_now().unwrap();
            assert_eq!(
                outcome,
                EditOutcome::Conflict {
                    current_version: None
                }
            );
        }
    }
}
