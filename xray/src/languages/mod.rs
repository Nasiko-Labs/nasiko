//! The language readers. Each one detects its language and turns that
//! language's idioms into the shared `CodeFacts`, so the rules never change
//! when a language is added — only this registry and a new reader do.

pub(crate) mod go;
pub(crate) mod javascript;
pub(crate) mod python;
pub(crate) mod rust;

use std::path::Path;

use crate::facts::CodeFacts;
use crate::schema::Language;

/// The env var through which the platform gives an agent its durable state
/// API (`STATE_URL_VAR` in `oss/server/src/agents/deploy_env.rs`). Code that
/// names it keeps its state there.
pub(crate) const STATE_URL_VAR: &str = "NASIKO_STATE_URL";

/// One language X-ray can read code in.
pub(crate) trait LanguageReader {
    fn language(&self) -> Language;
    /// Best-effort, hint-only — never errors. A tree no reader detects gets
    /// only the rules that read no code.
    fn detect(&self, dir: &Path) -> bool;
    /// Every code fact the rules need, gathered from the agent's own files.
    fn read(&self, dir: &Path) -> CodeFacts;
}

/// Readers in the order they are tried. JavaScript last: an agent in any
/// other language may ship a `package.json` for a front end or for tooling,
/// and is still an agent in that language.
const READERS: &[&dyn LanguageReader] = &[
    &python::PythonReader,
    &go::GoReader,
    &rust::RustReader,
    &javascript::JavaScriptReader,
];

/// The reader for the agent in `dir`, or `None` when X-ray cannot read its
/// language. Zip upload already requires a Python entrypoint
/// (`validate_agent_zip`), but a GitHub import has no such requirement.
pub(crate) fn reader_for(dir: &Path) -> Option<&'static dyn LanguageReader> {
    READERS.iter().copied().find(|reader| reader.detect(dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn no_reader_when_nothing_matches() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Dockerfile"), "FROM scratch\n").unwrap();
        assert!(reader_for(dir.path()).is_none());
    }

    #[test]
    fn a_node_tree_gets_the_javascript_reader() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            reader_for(dir.path()).map(|r| r.language()),
            Some(Language::JavaScript)
        );
    }

    #[test]
    fn a_go_module_gets_the_go_reader_even_with_a_package_json() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("go.mod"), "module x\n").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            reader_for(dir.path()).map(|r| r.language()),
            Some(Language::Go)
        );
    }

    #[test]
    fn a_cargo_project_gets_the_rust_reader() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("Cargo.toml"), "[package]\n").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            reader_for(dir.path()).map(|r| r.language()),
            Some(Language::Rust)
        );
    }

    #[test]
    fn python_wins_when_both_are_present() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.py"), "x = 1\n").unwrap();
        fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(
            reader_for(dir.path()).map(|r| r.language()),
            Some(Language::Python)
        );
    }

    #[test]
    fn a_python_tree_gets_the_python_reader() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.py"), "x = 1\n").unwrap();
        assert_eq!(
            reader_for(dir.path()).map(|r| r.language()),
            Some(Language::Python)
        );
    }
}
