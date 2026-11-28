//! What differs between the languages replay evals support: how a repository is recognised,
//! which of its files are tests, and the spec it is built and tested with. Every other stage
//! (gate, grading, report) is the same for all of them.
//!
//! Like the rest of the crate this is pure: callers list the repository's files, fetch the few
//! [`files_to_read`] names, and pass both in.

use std::collections::BTreeMap;

use crate::TaskInstance;
use crate::diff::{SplitPatch, TestPathRules};
use crate::spec::{EnvSpec, Language};

pub mod python;
pub mod rust;

/// What detection sees of a repository at one commit.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RepoFiles {
    /// File paths from the repo root. The root's files are enough for Rust; Python also looks
    /// for a project in a subfolder (a monorepo), so pass deeper paths when you have them.
    pub paths: Vec<String>,
    /// The text of the files [`files_to_read`] named, by path.
    pub texts: BTreeMap<String, String>,
}

impl RepoFiles {
    /// The text of `path`, when the caller fetched it.
    pub fn text(&self, path: &str) -> Option<&str> {
        self.texts.get(path).map(String::as_str)
    }

    /// Whether `path` is one of the repository's files.
    pub fn has(&self, path: &str) -> bool {
        self.paths.iter().any(|p| p == path)
    }
}

/// The spec proposed for a repository, or `None` when no supported language owns it. A Cargo
/// manifest at the root wins, so a Rust repository gets exactly the spec it always has, even
/// with Python files in it.
pub fn detect(repo: &str, files: &RepoFiles) -> Option<EnvSpec> {
    if rust::is_project(&files.paths) {
        let toolchain = rust::TOOLCHAIN_FILES.iter().find_map(|f| files.text(f));
        return rust::propose(repo, &files.paths, toolchain);
    }
    python::detect(repo, files)
}

/// The files whose text [`detect`] needs, among `paths`.
pub fn files_to_read(paths: &[String]) -> Vec<String> {
    if rust::is_project(paths) {
        return rust::TOOLCHAIN_FILES
            .iter()
            .filter(|f| paths.iter().any(|p| p == *f))
            .map(|f| f.to_string())
            .collect();
    }
    python::files_to_read(paths)
}

impl Language {
    /// Globs of the files whose changes are tests rather than the fix.
    pub fn test_globs(self) -> &'static [&'static str] {
        match self {
            Language::Rust => &rust::TEST_GLOBS,
            Language::Python => &python::TEST_GLOBS,
        }
    }

    /// [`Self::test_globs`] as rules.
    pub fn test_path_rules(self) -> TestPathRules {
        let globs: Vec<String> = self.test_globs().iter().map(|g| g.to_string()).collect();
        TestPathRules::from_globs(&globs)
    }

    /// Whether a commit's test changes hold a test that could fail before its fix, rather than
    /// only helpers or data.
    pub fn has_tests(self, split: &SplitPatch) -> bool {
        match self {
            Language::Rust => crate::harvest::has_tests(split),
            Language::Python => python::has_tests(split),
        }
    }
}

/// The test scope shown to the replayed agent, which must never name a hidden test. Rust keeps
/// the task's own scope (Cargo packages and integration targets, as before). Python's scope is
/// the hidden test files themselves, so the agent gets the project folder instead and runs the
/// project's existing tests.
pub fn agent_scope(spec: &EnvSpec, task: &TaskInstance) -> Vec<String> {
    match spec.language {
        Language::Rust => task.x_nasiko.test_scope.clone(),
        Language::Python => spec.project_dir.iter().cloned().collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::TestPathRules;
    use crate::spec::{self, Language};

    fn files(paths: &[&str]) -> RepoFiles {
        RepoFiles {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            texts: Default::default(),
        }
    }

    #[test]
    fn rust_rules_through_the_seam_are_todays_rules() {
        let today = TestPathRules::rust_default();
        let seam = Language::Rust.test_path_rules();
        for path in [
            "tests/a.rs",
            "oss/x/src/foo_test.rs",
            "x/y_tests.rs",
            "src/tests.rs",
            "src/lib.rs",
            "src/testing.rs",
        ] {
            assert_eq!(seam.is_test(path), today.is_test(path), "{path}");
        }
    }

    #[test]
    fn a_cargo_repo_is_detected_exactly_as_propose_does() {
        let toolchain = "[toolchain]\nchannel = \"1.92\"\n";
        let mut repo = files(&["Cargo.toml", "rust-toolchain.toml", "src/lib.rs"]);
        repo.texts
            .insert("rust-toolchain.toml".into(), toolchain.into());
        let root = ["Cargo.toml".to_string(), "rust-toolchain.toml".to_string()];
        assert_eq!(
            detect("o/r", &repo),
            spec::propose("o/r", &root, Some(toolchain))
        );
    }

    #[test]
    fn cargo_wins_over_python_files_so_rust_repos_keep_their_spec() {
        let spec = detect("o/r", &files(&["Cargo.toml", "pyproject.toml"])).expect("rust");
        assert_eq!(spec.language, Language::Rust);
    }

    #[test]
    fn files_to_read_names_what_detection_needs() {
        let rust = files(&["Cargo.toml", "rust-toolchain", "src/lib.rs"]);
        assert_eq!(files_to_read(&rust.paths), vec!["rust-toolchain"]);
        let python = files(&[
            "services/api/pyproject.toml",
            "services/api/setup.cfg",
            "README.md",
        ]);
        assert_eq!(
            files_to_read(&python.paths),
            vec!["services/api/pyproject.toml", "services/api/setup.cfg"]
        );
        assert!(files_to_read(&files(&["go.mod"]).paths).is_empty());
    }

    #[test]
    fn a_python_spec_survives_the_json_round_trip_a_put_makes() {
        let mut repo = files(&["pyproject.toml"]);
        repo.texts
            .insert("pyproject.toml".into(), "[project]\nname = \"p\"\n".into());
        let spec = detect("o/r", &repo).expect("python");
        let json = serde_json::to_value(&spec).expect("serialises");
        assert_eq!(json["language"], "python");
        assert_eq!(json["log_parser"], "pytest");
        let back: spec::EnvSpec = serde_json::from_value(json).expect("deserialises");
        assert_eq!(back, spec);
    }
}
