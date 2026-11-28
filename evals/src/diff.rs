//! Reading unified diffs (as `git diff` prints them) and splitting test files from code.

use regex::Regex;

use crate::spec::{Language, NODE_TEST_PATHS, PYTHON_TEST_PATHS, RUST_TEST_PATHS};

/// One file's part of a unified diff.
#[derive(Debug, Clone, PartialEq)]
pub struct FileDiff {
    /// Path before the change; `None` when the file was added.
    pub old_path: Option<String>,
    /// Path after the change; `None` when the file was deleted.
    pub new_path: Option<String>,
    /// The full text of this file's section, starting with `diff --git`.
    pub text: String,
    /// Added lines, without the leading `+`.
    pub added: Vec<String>,
}

impl FileDiff {
    /// The path that best names this file (new path, else old path).
    pub fn path(&self) -> &str {
        self.new_path
            .as_deref()
            .or(self.old_path.as_deref())
            .unwrap_or_default()
    }
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum DiffError {
    #[error("text before the first `diff --git` line is not a diff: {0:?}")]
    NotADiff(String),
}

const DIFF_HEADER: &str = "diff --git ";

/// Splits `git diff` output into one [`FileDiff`] per file.
pub fn parse_unified(diff: &str) -> Result<Vec<FileDiff>, DiffError> {
    let mut files = Vec::new();
    let mut current: Option<Vec<&str>> = None;
    for line in diff.lines() {
        if line.starts_with(DIFF_HEADER) {
            if let Some(lines) = current.take() {
                files.push(file_from_lines(&lines));
            }
            current = Some(vec![line]);
        } else if let Some(lines) = current.as_mut() {
            lines.push(line);
        } else if !line.trim().is_empty() {
            return Err(DiffError::NotADiff(line.to_string()));
        }
    }
    if let Some(lines) = current {
        files.push(file_from_lines(&lines));
    }
    Ok(files)
}

fn file_from_lines(lines: &[&str]) -> FileDiff {
    let (mut old_path, mut new_path) = header_paths(lines[0]);
    let mut added = Vec::new();
    let mut in_hunk = false;
    for line in &lines[1..] {
        if line.starts_with("@@") {
            in_hunk = true;
        } else if !in_hunk {
            if let Some(p) = line.strip_prefix("--- ") {
                old_path = strip_side(p, "a/");
            } else if let Some(p) = line.strip_prefix("+++ ") {
                new_path = strip_side(p, "b/");
            }
        } else if let Some(text) = line.strip_prefix('+') {
            added.push(text.to_string());
        }
    }
    let mut text = lines.join("\n");
    text.push('\n');
    FileDiff {
        old_path,
        new_path,
        text,
        added,
    }
}

/// Paths from `diff --git a/x b/y`; only reliable when neither path has spaces, so the
/// `---`/`+++` lines override them when present.
fn header_paths(header: &str) -> (Option<String>, Option<String>) {
    let rest = header.trim_start_matches(DIFF_HEADER);
    match rest.split_once(" b/") {
        Some((a, b)) => (
            Some(a.trim_start_matches("a/").to_string()),
            Some(b.to_string()),
        ),
        None => (None, None),
    }
}

fn strip_side(path: &str, side: &str) -> Option<String> {
    let path = path.trim();
    if path == "/dev/null" {
        return None;
    }
    Some(path.strip_prefix(side).unwrap_or(path).to_string())
}

/// Joins file diffs back into one patch that `git apply` accepts.
pub fn join(files: &[FileDiff]) -> String {
    files.iter().map(|f| f.text.as_str()).collect()
}

/// Which paths count as test files, written as globs (`**/tests/**`, `**/*_test.rs`).
#[derive(Debug, Clone)]
pub struct TestPathRules {
    patterns: Vec<Regex>,
    node_rules: bool,
}

impl TestPathRules {
    /// Builds the rules from globs. `**` matches any number of folders, `*` anything inside
    /// one path part.
    pub fn from_globs(globs: &[String]) -> Self {
        let patterns = globs.iter().map(|g| glob_to_regex(g)).collect();
        Self {
            patterns,
            node_rules: false,
        }
    }

    /// Default test-path rules for a Rust workspace.
    pub fn rust_default() -> Self {
        let globs: Vec<String> = RUST_TEST_PATHS.iter().map(|&s| s.to_string()).collect();
        Self::from_globs(&globs)
    }

    /// Default test-path rules for a Python (pytest) repository.
    pub fn python_default() -> Self {
        let globs: Vec<String> = PYTHON_TEST_PATHS.iter().map(|&s| s.to_string()).collect();
        Self::from_globs(&globs)
    }

    /// Default test-path rules for a Node.js (JS/TS) repository.
    ///
    /// Matches explicit `*.test.*` / `*.spec.*` test files as well as JS/TS test files inside
    /// `__tests__/` while excluding helpers, fixtures, mocks, snapshots, `.d.ts`, and
    /// vendored/build output directories.
    pub fn node_default() -> Self {
        let globs: Vec<String> = NODE_TEST_PATHS.iter().map(|&s| s.to_string()).collect();
        let mut rules = Self::from_globs(&globs);
        rules.node_rules = true;
        rules
    }

    /// Default test-path rules for `language`.
    pub fn for_language(language: Language) -> Self {
        match language {
            Language::Rust => Self::rust_default(),
            Language::Python => Self::python_default(),
            Language::Node => Self::node_default(),
        }
    }

    /// Test-path rules for `spec`. Uses [`Self::node_default`] for unmodified default Node specs
    /// so `__tests__/` files and support exclusions are honored consistently with harvest, while
    /// preserving custom `test_paths` overrides for all languages.
    pub fn for_spec(spec: &crate::spec::EnvSpec) -> Self {
        if spec.language == Language::Node
            && spec.test_paths.len() == NODE_TEST_PATHS.len()
            && spec
                .test_paths
                .iter()
                .zip(NODE_TEST_PATHS)
                .all(|(a, b)| a == b)
        {
            return Self::node_default();
        }
        Self::from_globs(&spec.test_paths)
    }

    pub fn is_test(&self, path: &str) -> bool {
        if self.node_rules {
            return is_node_test_path(path);
        }
        self.patterns.iter().any(|p| p.is_match(path))
    }
}

/// Whether `path` is a safe repo-relative path for classification (not empty, not absolute,
/// no leading `-`, no backslashes/control chars, no `.` or `..` segments).
pub fn is_safe_repo_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('-')
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

/// Returns the supported JS/TS extension (`js`, `jsx`, `mjs`, `cjs`, `ts`, `tsx`, `mts`, `cts`),
/// excluding TypeScript declaration files (`.d.ts`, `.d.mts`, `.d.cts`).
pub fn node_extension(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts") {
        return None;
    }
    ["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"]
        .into_iter()
        .find(|&ext| {
            name.strip_suffix(ext)
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Whether `path` sits inside vendored dependencies or compiled/generated output folders rather
/// than repository source/test files.
fn in_ignored_node_dir(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    let dirs = &segments[..segments.len().saturating_sub(1)];
    if dirs.iter().any(|&d| matches!(d, "node_modules" | ".git")) {
        return true;
    }
    let under_tests = dirs
        .iter()
        .any(|&d| matches!(d, "__tests__" | "tests" | "test"));
    if under_tests {
        return false;
    }
    dirs.iter().any(|&d| {
        matches!(
            d,
            "dist" | "build" | "out" | "coverage" | ".next" | ".nuxt" | ".turbo" | ".cache"
        )
    })
}

/// Whether `path`'s filename matches an explicit JS/TS test suffix (`*.test.<ext>` or
/// `*.spec.<ext>`).
pub fn is_node_test_filename(path: &str) -> bool {
    if !is_safe_repo_path(path) || in_ignored_node_dir(path) {
        return false;
    }
    let Some(ext) = node_extension(path) else {
        return false;
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = &name[..name.len() - ext.len() - 1];
    stem.strip_suffix(".test")
        .or_else(|| stem.strip_suffix(".spec"))
        .is_some_and(|prefix| !prefix.is_empty())
}

/// Whether `path` lives inside a `__tests__/` directory (not as the folder name itself).
pub fn in_node_dunder_tests_dir(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    segments.len() >= 2 && segments[..segments.len() - 1].contains(&"__tests__")
}

const NODE_SUPPORT_DIRS: [&str; 22] = [
    "__mocks__",
    "mocks",
    "mock",
    "__fixtures__",
    "fixtures",
    "fixture",
    "__snapshots__",
    "snapshots",
    "helpers",
    "helper",
    "support",
    "utils",
    "util",
    "shared",
    "common",
    "setup",
    "stubs",
    "stub",
    "fakes",
    "fake",
    "testdata",
    "data",
];

const NODE_SUPPORT_STEMS: [&str; 42] = [
    "helper",
    "helpers",
    "testhelper",
    "testhelpers",
    "test_helper",
    "test-helper",
    "test_helpers",
    "test-helpers",
    "testutil",
    "testutils",
    "test_util",
    "test-util",
    "test_utils",
    "test-utils",
    "utils",
    "util",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stub",
    "stubs",
    "fake",
    "fakes",
    "support",
    "setup",
    "teardown",
    "setuptests",
    "setup_tests",
    "setup-tests",
    "globalsetup",
    "global_setup",
    "global-setup",
    "globalteardown",
    "global_teardown",
    "global-teardown",
    "common",
    "shared",
    "index",
    "types",
    "constants",
    "config",
];

const NODE_SUPPORT_AFFIXES: [&str; 10] = [
    "helper", "helpers", "fixture", "fixtures", "mock", "mocks", "stub", "fake", "support", "setup",
];

fn is_node_support_file_in_tests_dir(path: &str) -> bool {
    let segments: Vec<&str> = path.split('/').collect();
    let dirs = &segments[..segments.len().saturating_sub(1)];
    if dirs
        .iter()
        .any(|d| NODE_SUPPORT_DIRS.contains(&d.to_ascii_lowercase().as_str()))
    {
        return true;
    }
    let Some(ext) = node_extension(path) else {
        return true;
    };
    let name = segments.last().copied().unwrap_or(path);
    let stem = &name[..name.len() - ext.len() - 1];
    let lower = stem.to_ascii_lowercase();
    if NODE_SUPPORT_STEMS.contains(&lower.as_str()) {
        return true;
    }
    for kw in NODE_SUPPORT_AFFIXES {
        if lower.starts_with(&format!("{kw}_"))
            || lower.starts_with(&format!("{kw}-"))
            || lower.starts_with(&format!("{kw}."))
            || lower.ends_with(&format!("_{kw}"))
            || lower.ends_with(&format!("-{kw}"))
            || lower.ends_with(&format!(".{kw}"))
        {
            return true;
        }
    }
    for prefix in [
        "mock",
        "helper",
        "fixture",
        "testHelper",
        "testUtil",
        "setup",
    ] {
        if let Some(rest) = stem.strip_prefix(prefix)
            && rest.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        {
            return true;
        }
    }
    false
}

/// Whether `path` classifies as an actual Node.js (JS/TS) test file.
///
/// Explicit `*.test.<ext>` / `*.spec.<ext>` files always qualify (unless inside vendored/build
/// directories or malformed). Files inside `__tests__/` qualify only when they have a valid
/// JS/TS extension and are not helper, fixture, mock, snapshot, or support files.
pub fn is_node_test_path(path: &str) -> bool {
    if !is_safe_repo_path(path) || in_ignored_node_dir(path) || node_extension(path).is_none() {
        return false;
    }
    if is_node_test_filename(path) {
        return true;
    }
    in_node_dunder_tests_dir(path) && !is_node_support_file_in_tests_dir(path)
}

/// Whether `path`'s filename follows Python test file naming (`test_*.py`, `*_test.py`,
/// `*_tests.py`, or `tests.py`).
pub fn is_python_test_filename(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    (name.starts_with("test_") && name.ends_with(".py"))
        || name.ends_with("_test.py")
        || name.ends_with("_tests.py")
        || name == "tests.py"
}

/// Whether `path` lives inside a Python test folder (`tests/` or `test/`).
pub fn in_python_test_dir(path: &str) -> bool {
    path.starts_with("tests/")
        || path.contains("/tests/")
        || path.starts_with("test/")
        || path.contains("/test/")
}

fn glob_to_regex(glob: &str) -> Regex {
    let mut re = String::from("^");
    let mut chars = glob.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '*' if chars.peek() == Some(&'*') => {
                chars.next();
                if chars.peek() == Some(&'/') {
                    chars.next();
                    re.push_str("(?:.*/)?");
                } else {
                    re.push_str(".*");
                }
            }
            '*' => re.push_str("[^/]*"),
            '?' => re.push_str("[^/]"),
            c => re.push_str(&regex::escape(&c.to_string())),
        }
    }
    re.push('$');
    Regex::new(&re).expect("escaped glob is a valid regex")
}

/// A commit's diff split into the real fix and its tests.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SplitPatch {
    pub gold: Vec<FileDiff>,
    pub test: Vec<FileDiff>,
    /// Non-test files whose added lines contain test code, so they cannot be split by file.
    pub mixed: Vec<String>,
}

/// Lines that mark inline test code inside a normal Rust source file.
const INLINE_TEST_MARKERS: [&str; 2] = ["#[cfg(test)]", "#[test]"];

/// Splits files into test files and the rest, and flags Rust inline test code.
pub fn split_tests(files: Vec<FileDiff>, rules: &TestPathRules) -> SplitPatch {
    let mut split = SplitPatch::default();
    for file in files {
        if rules.is_test(file.path()) {
            split.test.push(file);
            continue;
        }
        if file.path().ends_with(".rs") && has_inline_rust_test(&file) {
            split.mixed.push(file.path().to_string());
        }
        split.gold.push(file);
    }
    split
}

fn has_inline_rust_test(file: &FileDiff) -> bool {
    file.added.iter().any(|l| {
        INLINE_TEST_MARKERS
            .iter()
            .any(|m| l.trim_start().starts_with(m))
    })
}

/// Python test-runner configuration files stripped from model patches during grading so a patch
/// cannot disable or alter pytest discovery, filters, or options (`addopts`, `testpaths`, etc.).
/// Kept separate from [`PYTHON_TEST_PATHS`] so harvesting preserves legitimate packaging changes.
pub const PYTHON_GRADING_EXCLUDED_PATHS: [&str; 4] =
    ["pyproject.toml", "pytest.ini", "setup.cfg", "tox.ini"];

fn is_python_grading_excluded_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    PYTHON_GRADING_EXCLUDED_PATHS.contains(&name)
}

/// Drops test files, e.g. to clean a model's patch before grading.
pub fn without_tests(files: Vec<FileDiff>, rules: &TestPathRules) -> Vec<FileDiff> {
    files
        .into_iter()
        .filter(|f| !rules.is_test(f.path()))
        .collect()
}

/// Drops test files (and, for Python, runner configuration files) from a model's patch before grading.
pub fn for_grading(
    files: Vec<FileDiff>,
    rules: &TestPathRules,
    language: Language,
) -> Vec<FileDiff> {
    files
        .into_iter()
        .filter(|f| {
            let is_test =
                rules.is_test(f.path()) || f.old_path.as_deref().is_some_and(|p| rules.is_test(p));
            let is_excluded_cfg = language == Language::Python
                && (is_python_grading_excluded_path(f.path())
                    || f.old_path
                        .as_deref()
                        .is_some_and(is_python_grading_excluded_path));
            !is_test && !is_excluded_cfg
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "\
diff --git a/src/lib.rs b/src/lib.rs
index 111..222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -1,2 +1,3 @@
 fn a() {}
+fn b() {}
+#[cfg(test)]
diff --git a/tests/it.rs b/tests/it.rs
new file mode 100644
--- /dev/null
+++ b/tests/it.rs
@@ -0,0 +1 @@
+#[test] fn t() {}
";

    #[test]
    fn parses_files_paths_and_added_lines() {
        let files = parse_unified(DIFF).expect("valid diff");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path(), "src/lib.rs");
        assert_eq!(files[0].added, vec!["fn b() {}", "#[cfg(test)]"]);
        assert_eq!(files[1].old_path, None);
        assert_eq!(files[1].path(), "tests/it.rs");
        assert_eq!(join(&files), DIFF);
    }

    #[test]
    fn splits_tests_and_flags_inline_test_code() {
        let files = parse_unified(DIFF).expect("valid diff");
        let split = split_tests(files, &TestPathRules::rust_default());
        assert_eq!(split.gold.len(), 1);
        assert_eq!(split.test.len(), 1);
        assert_eq!(split.mixed, vec!["src/lib.rs"]);
    }

    #[test]
    fn globs_match_folders() {
        let rules = TestPathRules::rust_default();
        assert!(rules.is_test("oss/cli/tests/a.rs"));
        assert!(rules.is_test("tests/a.rs"));
        assert!(rules.is_test("oss/x/src/foo_test.rs"));
        assert!(!rules.is_test("oss/x/src/testing.rs"));
    }

    #[test]
    fn python_rules_classify_test_paths_and_leave_sources() {
        let rules = TestPathRules::python_default();
        assert!(rules.is_test("tests/test_math.py"));
        assert!(rules.is_test("tests/unit/api/test_routes.py"));
        assert!(rules.is_test("pkg/tests/sub/helper.py"));
        assert!(rules.is_test("test/unit/test_core.py"));
        assert!(rules.is_test("test_root.py"));
        assert!(rules.is_test("pkg/sub/mod_test.py"));
        assert!(rules.is_test("pkg/sub/mod_tests.py"));
        assert!(rules.is_test("app/tests.py"));
        assert!(rules.is_test("tests/conftest.py"));

        assert!(!rules.is_test("src/app.py"));
        assert!(!rules.is_test("pkg/testing.py"));
        assert!(!rules.is_test("pkg/contest.py"));
        assert!(!rules.is_test("src/test_runner/core.py"));
    }

    #[test]
    fn python_mixed_patch_splits_cleanly_without_rust_inline_flagging() {
        let py_diff = "\
diff --git a/src/app.py b/src/app.py
--- a/src/app.py
+++ b/src/app.py
@@ -1 +1,2 @@
 def run():
+    marker = \"#[test]\"
+    return 2
diff --git a/tests/unit/test_app.py b/tests/unit/test_app.py
new file mode 100644
--- /dev/null
+++ b/tests/unit/test_app.py
@@ -0,0 +1,2 @@
+def test_run():
+    assert True
";
        let files = parse_unified(py_diff).expect("valid diff");
        let split = split_tests(files, &TestPathRules::python_default());
        assert_eq!(split.gold.len(), 1);
        assert_eq!(split.gold[0].path(), "src/app.py");
        assert_eq!(split.test.len(), 1);
        assert_eq!(split.test[0].path(), "tests/unit/test_app.py");
        assert!(split.mixed.is_empty());

        let empty = split_tests(
            parse_unified("").expect("empty"),
            &TestPathRules::python_default(),
        );
        assert!(empty.gold.is_empty() && empty.test.is_empty() && empty.mixed.is_empty());
    }

    #[test]
    fn rejects_non_diff_text() {
        assert!(parse_unified("hello\n").is_err());
        assert_eq!(parse_unified("").expect("empty is fine"), vec![]);
    }

    #[test]
    fn python_grading_strips_test_and_config_files_only() {
        let model_diff = "\
diff --git a/src/app.py b/src/app.py
--- a/src/app.py
+++ b/src/app.py
@@ -1 +1 @@
-return 1
+return 2
diff --git a/tests/conftest.py b/tests/conftest.py
--- a/tests/conftest.py
+++ b/tests/conftest.py
@@ -1 +1 @@
+# tamper
diff --git a/pyproject.toml b/pyproject.toml
--- a/pyproject.toml
+++ b/pyproject.toml
@@ -1 +1 @@
+[tool.pytest.ini_options]
diff --git a/pytest.ini b/pytest.ini
new file mode 100644
--- /dev/null
+++ b/pytest.ini
@@ -0,0 +1 @@
+[pytest]
diff --git a/setup.cfg b/setup.cfg
--- a/setup.cfg
+++ b/setup.cfg
@@ -1 +1 @@
+[tool:pytest]
diff --git a/tox.ini b/tox.ini
--- a/tox.ini
+++ b/tox.ini
@@ -1 +1 @@
+[pytest]
diff --git a/sub/pyproject.toml b/sub/pyproject.toml
--- a/sub/pyproject.toml
+++ b/sub/pyproject.toml
@@ -1 +1 @@
+# nested
";
        let files = parse_unified(model_diff).expect("parses");
        // Harvesting keeps packaging configs in gold, while grading strips all 4 tamper configs.
        let harvested = split_tests(files.clone(), &TestPathRules::python_default());
        assert!(harvested.gold.iter().any(|f| f.path() == "pyproject.toml"));
        let graded = for_grading(files, &TestPathRules::python_default(), Language::Python);
        let paths: Vec<&str> = graded.iter().map(FileDiff::path).collect();
        assert_eq!(paths, vec!["src/app.py"]);

        // Non-Python grading preserves pyproject.toml / setup.cfg and still drops test paths.
        let rust_diff = "diff --git a/pyproject.toml b/pyproject.toml\n--- a/pyproject.toml\n+++ b/pyproject.toml\n@@ -1 +1 @@\n+x\n";
        let rust_kept = for_grading(
            parse_unified(rust_diff).expect("parses"),
            &TestPathRules::rust_default(),
            Language::Rust,
        );
        assert_eq!(rust_kept.len(), 1);
    }

    #[test]
    fn node_rules_classify_js_and_ts_tests_and_exclude_support_files() {
        let rules = TestPathRules::for_language(Language::Node);

        for ext in ["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"] {
            assert!(
                rules.is_test(&format!("math.test.{ext}")),
                "root test.{ext}"
            );
            assert!(
                rules.is_test(&format!("src/utils/math.spec.{ext}")),
                "nested spec.{ext}"
            );
            assert!(
                rules.is_test(&format!("packages/core/__tests__/api.test.{ext}")),
                "__tests__/api.test.{ext}"
            );
            assert!(
                rules.is_test(&format!("src/__tests__/router.{ext}")),
                "__tests__/router.{ext}"
            );
        }

        // Source files and non-test files must not classify as tests.
        for non_test in [
            "src/index.js",
            "src/testing.ts",
            "src/contest.mts",
            "package.json",
            "package-lock.json",
            "tsconfig.json",
            "test/helpers.js",
            "tests/fixtures/user.json",
            "src/__mocks__/fs.js",
            "src/types.test.d.ts",
            "src/__tests__/types.d.ts",
            "src/__tests__/snap.snap",
            "src/__tests__/helpers.js",
            "src/__tests__/helpers/setup.ts",
            "src/__tests__/testUtils.ts",
            "src/__tests__/setupTests.js",
            "src/__tests__/fixtures/payload.js",
            "src/__tests__/fixtureUser.ts",
            "src/__tests__/__mocks__/db.js",
            "src/__tests__/mocks/api.ts",
            "src/__tests__/api.mock.js",
            "src/__tests__/support/render.tsx",
            "src/__tests__/index.ts",
            "node_modules/pkg/math.test.js",
            "dist/math.test.js",
            "coverage/report.test.js",
            "../escape.test.js",
            "a/../b.test.js",
            "/abs/math.test.js",
            "-flag.test.js",
            "src//math.test.js",
            ".test.js",
            "src\\.test.js",
            "",
        ] {
            assert!(!rules.is_test(non_test), "should not be test: {non_test}");
        }

        // Mock-named or mock-dir file explicitly ending in .test.* / .spec.* IS a test.
        assert!(rules.is_test("src/__mocks__/client.test.js"));
        assert!(rules.is_test("src/api.mock.spec.ts"));

        // `for_spec` honors Node `__tests__/` on default Node specs while preserving custom overrides.
        let default_node = crate::spec::propose("o/n", &["package.json".into()], None).unwrap();
        let default_rules = TestPathRules::for_spec(&default_node);
        assert!(default_rules.is_test("src/__tests__/router.js"));
        assert!(!default_rules.is_test("src/__tests__/helpers.js"));

        let mut custom_node = default_node;
        custom_node.test_paths = vec!["custom_tests/*.js".into()];
        let custom_rules = TestPathRules::for_spec(&custom_node);
        assert!(custom_rules.is_test("custom_tests/a.js"));
        assert!(!custom_rules.is_test("src/__tests__/router.js"));
    }

    #[test]
    fn node_patch_splitting_handles_add_modify_rename_delete_and_without_tests() {
        let diff = "\
diff --git a/src/math.ts b/src/math.ts
--- a/src/math.ts
+++ b/src/math.ts
@@ -1 +1 @@
-export const a = 1;
+export const a = 2;
diff --git a/__tests__/helpers.ts b/__tests__/helpers.ts
--- a/__tests__/helpers.ts
+++ b/__tests__/helpers.ts
@@ -1 +1 @@
-export const h = 1;
+export const h = 2;
diff --git a/src/__tests__/math.test.ts b/src/__tests__/math.test.ts
new file mode 100644
--- /dev/null
+++ b/src/__tests__/math.test.ts
@@ -0,0 +1 @@
+// #[test] marker does not trigger Rust inline flagging
diff --git a/test/old.test.js b/test/old.test.js
deleted file mode 100644
--- a/test/old.test.js
+++ /dev/null
@@ -1 +0,0 @@
-test('old', () => {});
diff --git a/test/before.spec.mjs b/test/after.spec.mjs
similarity index 100%
rename from test/before.spec.mjs
rename to test/after.spec.mjs
";
        let files = parse_unified(diff).expect("parses");
        let rules = TestPathRules::node_default();
        let split = split_tests(files.clone(), &rules);
        assert_eq!(
            split.gold.iter().map(FileDiff::path).collect::<Vec<_>>(),
            vec!["src/math.ts", "__tests__/helpers.ts"]
        );
        assert_eq!(
            split.test.iter().map(FileDiff::path).collect::<Vec<_>>(),
            vec![
                "src/__tests__/math.test.ts",
                "test/old.test.js",
                "test/after.spec.mjs"
            ]
        );
        assert!(split.mixed.is_empty());

        let stripped = without_tests(files, &rules);
        assert_eq!(
            stripped.iter().map(FileDiff::path).collect::<Vec<_>>(),
            vec!["src/math.ts", "__tests__/helpers.ts"]
        );
    }
}
