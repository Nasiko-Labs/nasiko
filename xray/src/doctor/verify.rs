//! Proves a fix before it is offered: the agent's folder is copied once, each
//! fix is applied to the copy, X-ray runs again, and the copy is put back.
//! The developer's own files are never touched here.

use std::path::{Path, PathBuf};

use tempfile::TempDir;

use super::edit::{self, FileEdit};
use crate::collectors;
use crate::context::AnalysisContext;
use crate::facts::CodeFacts;
use crate::languages;
use crate::schema::Finding;
use crate::walk::{Limits, SKIPPED_DIRS};

/// What X-ray sees in a folder: its findings and the files that did not parse.
pub(crate) struct Seen {
    pub findings: Vec<Finding>,
    pub unparsed: Vec<String>,
}

/// Runs every rule on `dir`, as `analyze` does.
pub(crate) fn see(dir: &Path, context: &AnalysisContext) -> Seen {
    match languages::reader_for(dir) {
        Some(reader) => {
            let code = reader.read(dir);
            Seen {
                findings: collectors::collect_all(dir, &code, context),
                unparsed: code.unparsed_files,
            }
        }
        None => Seen {
            findings: collectors::collect_without_code(dir, &CodeFacts::default(), context),
            unparsed: Vec::new(),
        },
    }
}

/// A private copy of the agent's folder.
pub(crate) struct Sandbox {
    copy: TempDir,
    before: Seen,
}

impl Sandbox {
    /// `None` when the folder cannot be copied within X-ray's read limits:
    /// then nothing can be proved, and no fix is offered.
    pub(crate) fn of(dir: &Path, context: &AnalysisContext) -> Option<Self> {
        let copy = tempfile::tempdir().ok()?;
        copy_tree(dir, copy.path(), Limits::DEFAULT)?;
        let before = see(copy.path(), context);
        Some(Self { copy, before })
    }

    /// Applies `edits` to the copy and says whether `finding` is gone, with
    /// no new blocking finding and no file that stopped parsing. The copy is
    /// restored either way.
    pub(crate) fn removes(
        &self,
        finding: &Finding,
        edits: &[FileEdit],
        context: &AnalysisContext,
    ) -> bool {
        let Ok(planned) = edit::plan(self.copy.path(), edits) else {
            return false;
        };
        if write_all(
            self.copy.path(),
            planned.iter().map(|(f, _, after)| (f, Some(after))),
        )
        .is_err()
        {
            restore(self.copy.path(), &planned);
            return false;
        }
        let after = see(self.copy.path(), context);
        restore(self.copy.path(), &planned);
        let same = |a: &Finding, b: &Finding| a.rule_id == b.rule_id && a.detail == b.detail;
        let still_there = after
            .findings
            .iter()
            .any(|f| same(f, finding) && f.outcome == finding.outcome);
        let new_blocking = after
            .findings
            .iter()
            .filter(|f| f.blocks_running())
            .any(|f| !self.before.findings.iter().any(|b| same(b, f)));
        let stopped_parsing = after
            .unparsed
            .iter()
            .any(|f| !self.before.unparsed.contains(f));
        !still_there && !new_blocking && !stopped_parsing
    }
}

fn restore(dir: &Path, planned: &[(String, Option<String>, String)]) {
    // Best effort: a copy that cannot be restored only weakens later checks
    // in this sandbox, which is dropped after one `propose`.
    let _ = write_all(
        dir,
        planned.iter().map(|(f, before, _)| (f, before.as_ref())),
    );
}

fn write_all<'a>(
    dir: &Path,
    files: impl Iterator<Item = (&'a String, Option<&'a String>)>,
) -> std::io::Result<()> {
    for (file, text) in files {
        let path = dir.join(file);
        match text {
            Some(text) => {
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(path, text)?;
            }
            None => {
                let _ = std::fs::remove_file(path);
            }
        }
    }
    Ok(())
}

/// Copies `from` into `to`: regular files only (no links), no dependency or
/// build folders, within `limits`. `None` past a limit.
fn copy_tree(from: &Path, to: &Path, limits: Limits) -> Option<()> {
    let mut pending: Vec<PathBuf> = vec![PathBuf::new()];
    let (mut files, mut bytes) = (0usize, 0u64);
    while let Some(relative) = pending.pop() {
        for entry in std::fs::read_dir(from.join(&relative)).ok()?.flatten() {
            let kind = entry.file_type().ok()?;
            let name = entry.file_name();
            let path = relative.join(&name);
            if kind.is_dir() {
                if !SKIPPED_DIRS.iter().any(|skip| name == *skip) {
                    std::fs::create_dir_all(to.join(&path)).ok()?;
                    pending.push(path);
                }
            } else if kind.is_file() {
                let size = entry.metadata().ok()?.len();
                files += 1;
                bytes += size;
                if files > limits.files || bytes > limits.total_bytes {
                    return None;
                }
                std::fs::copy(entry.path(), to.join(&path)).ok()?;
            }
        }
    }
    Some(())
}
