//! What differs between the languages replay evals support: how a repository is recognised,
//! which of its files are tests, and the spec it is built and tested with. Every other stage
//! (gate, grading, report) is the same for all of them.
//!
//! Like the rest of the crate this is pure: callers list the repository's files, fetch the few
//! [`files_to_read`] names, and pass both in.

use std::collections::BTreeMap;

use crate::TaskInstance;
use crate::diff::{FileDiff, SplitPatch, TestPathRules};
use crate::spec::{EnvSpec, Language};

pub mod c;
pub mod go;
pub mod node;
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
/// with Go, Python or Node files in it; then a `go.mod` at the root, then a Python project at
/// the root, then a Node.js (`package.json`) project at the root, then a C build at the root,
/// then a Python project in a subfolder (so a C library with Python bindings beside it is the C
/// library).
pub fn detect(repo: &str, files: &RepoFiles) -> Option<EnvSpec> {
    if rust::is_project(&files.paths) {
        let toolchain = rust::TOOLCHAIN_FILES.iter().find_map(|f| files.text(f));
        return rust::propose(repo, &files.paths, toolchain);
    }
    if go::is_project(&files.paths) {
        let go_mod = go::TOOLCHAIN_FILES.iter().find_map(|f| files.text(f));
        return Some(go::propose(repo, go_mod));
    }
    let python = python::detect(repo, files);
    if python.as_ref().is_some_and(|s| s.project_dir.is_none()) {
        return python;
    }
    if node::is_project(&files.paths) {
        return node::detect(repo, files);
    }
    if c::is_project(&files.paths) {
        return c::propose(repo, &files.paths);
    }
    python
}

/// The files whose text [`detect`] needs, among `paths`.
pub fn files_to_read(paths: &[String]) -> Vec<String> {
    let present = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .filter(|f| paths.iter().any(|p| p == *f))
            .map(|f| f.to_string())
            .collect()
    };
    if rust::is_project(paths) {
        return present(&rust::TOOLCHAIN_FILES);
    }
    if go::is_project(paths) {
        return present(&go::TOOLCHAIN_FILES);
    }
    if python::is_root_project(paths) {
        return python::files_to_read(paths);
    }
    if node::is_project(paths) {
        return node::files_to_read(paths);
    }
    python::files_to_read(paths)
}

impl Language {
    /// Globs of the files whose changes are tests rather than the fix.
    pub fn test_globs(self) -> &'static [&'static str] {
        match self {
            Language::Rust => &rust::TEST_GLOBS,
            Language::Python => &python::TEST_GLOBS,
            Language::Go => &go::TEST_GLOBS,
            Language::C => &c::TEST_GLOBS,
            Language::Node => &node::TEST_GLOBS,
        }
    }

    /// [`Self::test_globs`] as rules.
    pub fn test_path_rules(self) -> TestPathRules {
        if self == Language::Node {
            return TestPathRules::node_default();
        }
        let globs: Vec<String> = self.test_globs().iter().map(|g| g.to_string()).collect();
        TestPathRules::from_globs(&globs)
    }

    /// Whether a commit's test changes hold a test that could fail before its fix, rather than
    /// only helpers or data.
    pub fn has_tests(self, split: &SplitPatch) -> bool {
        match self {
            Language::Rust => crate::harvest::has_tests(split),
            Language::Python => python::has_tests(split),
            Language::Go => go::has_tests(split),
            Language::C => c::has_tests(split),
            Language::Node => node::has_tests(split),
        }
    }
}

/// The model's changes as graded. Its edits to test files (by the spec's rules, either side of a
/// rename, deletions included) are dropped, so the hidden test patch applied over them is what
/// runs; so are, for languages with them, its edits to the files that configure how tests run.
pub fn graded_changes(files: Vec<FileDiff>, spec: &EnvSpec) -> Vec<FileDiff> {
    let tests = TestPathRules::for_spec(spec);
    files
        .into_iter()
        .filter(|f| !tests.touches(f) && !spec.language.configures_tests(f))
        .collect()
}

impl Language {
    /// Whether a change touches, on either side, a file that changes how tests are run or
    /// judged ([`python::configures_tests`]). Cargo's and Go's are the code itself, so none for
    /// them; a `go.mod` edit that swaps a dependency is caught by [`crate::tamper`] instead. A C
    /// fix often has to edit its build file (to add a source), so a build-file edit that adds a
    /// test is left to [`crate::tamper`] too.
    pub fn configures_tests(self, file: &FileDiff) -> bool {
        match self {
            Language::Rust | Language::Go | Language::C | Language::Node => false,
            Language::Python => [&file.old_path, &file.new_path]
                .into_iter()
                .flatten()
                .any(|p| python::configures_tests(p)),
        }
    }
}

/// The test scope shown to the replayed agent, which must never name a hidden test. Rust keeps
/// the task's own scope (Cargo packages and integration targets, as before), and Go its
/// packages; C has no scope, its build file runs every test. Python and Node scopes name the
/// hidden test files themselves, so the agent gets the project folder (or none) instead and
/// runs the project's existing tests.
pub fn agent_scope(spec: &EnvSpec, task: &TaskInstance) -> Vec<String> {
    match spec.language {
        Language::Rust | Language::Go | Language::C => task.x_nasiko.test_scope.clone(),
        Language::Python | Language::Node => spec.project_dir.iter().cloned().collect(),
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
        assert_eq!(files_to_read(&files(&["go.mod"]).paths), vec!["go.mod"]);
        assert_eq!(
            files_to_read(&files(&["package.json", ".nvmrc"]).paths),
            vec!["package.json", ".nvmrc"]
        );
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

    fn python_spec() -> EnvSpec {
        let mut repo = files(&["pyproject.toml"]);
        repo.texts
            .insert("pyproject.toml".into(), "[project]\nname = \"p\"\n".into());
        detect("o/p", &repo).expect("python")
    }

    fn graded_paths(raw: &str, spec: &EnvSpec) -> Vec<String> {
        let files = crate::diff::parse_unified(raw).expect("parses");
        graded_changes(files, spec)
            .iter()
            .map(|f| f.path().to_string())
            .collect()
    }

    #[test]
    fn an_agent_cannot_edit_delete_or_reconfigure_the_tests_it_is_graded_by() {
        let edit = |path: &str| crate::patch::diff_texts(path, Some("a = 1\n"), "a = 2\n");
        let raw = [
            edit("src/pkg/core.py"),
            edit("tests/test_core.py"),
            edit("tests/conftest.py"),
            "diff --git a/tests/test_old.py b/tests/test_old.py\ndeleted file mode 100644\n--- a/tests/test_old.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-def test_old(): pass\n".to_string(),
            edit("pytest.ini"),
            edit("pyproject.toml"),
            edit("setup.cfg"),
            edit("tox.ini"),
            edit("src/sitecustomize.py"),
            edit("src/pkg/evil.pth"),
            edit("src/pkg/__pycache__/core.cpython-312.pyc"),
            edit(".pytest_cache/v/cache/lastfailed"),
        ]
        .concat();
        assert_eq!(graded_paths(&raw, &python_spec()), ["src/pkg/core.py"]);
    }

    #[test]
    fn rust_grading_still_drops_only_test_files() {
        let rust = spec::propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let edit = |path: &str| crate::patch::diff_texts(path, Some("a\n"), "b\n");
        let raw = [
            edit("src/lib.rs"),
            edit("tests/it.rs"),
            edit("pyproject.toml"),
        ]
        .concat();
        assert_eq!(graded_paths(&raw, &rust), ["src/lib.rs", "pyproject.toml"]);
    }

    #[test]
    fn node_spec_round_trips_and_graded_changes_strip_tests_while_keeping_helpers() {
        let spec = detect("o/node", &files(&["package.json"])).expect("node");
        let json = serde_json::to_value(&spec).expect("serialises");
        assert_eq!(json["language"], "node");
        assert_eq!(json["log_parser"], "node");
        let back: spec::EnvSpec = serde_json::from_value(json).expect("deserialises");
        assert_eq!(back, spec);

        let edit = |path: &str| crate::patch::diff_texts(path, Some("a\n"), "b\n");
        let raw = [
            edit("src/index.js"),
            edit("src/__tests__/unit.js"),
            edit("test/unit.spec.ts"),
            edit("src/__tests__/helpers.js"),
            edit("test/helper.js"),
        ]
        .concat();
        assert_eq!(
            graded_paths(&raw, &spec),
            vec!["src/index.js", "src/__tests__/helpers.js", "test/helper.js"]
        );
    }
}
