//! Reading unified diffs (as `git diff` prints them) and splitting test files from code.

use regex::Regex;

use crate::spec::{Language, PYTHON_TEST_PATHS, RUST_TEST_PATHS};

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
}

impl TestPathRules {
    /// Builds the rules from globs. `**` matches any number of folders, `*` anything inside
    /// one path part.
    pub fn from_globs(globs: &[String]) -> Self {
        let patterns = globs.iter().map(|g| glob_to_regex(g)).collect();
        Self { patterns }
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

    /// Default test-path rules for `language`.
    pub fn for_language(language: Language) -> Self {
        match language {
            Language::Rust => Self::rust_default(),
            Language::Python => Self::python_default(),
        }
    }

    pub fn is_test(&self, path: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(path))
    }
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

/// Drops test files, e.g. to clean a model's patch before grading.
pub fn without_tests(files: Vec<FileDiff>, rules: &TestPathRules) -> Vec<FileDiff> {
    files
        .into_iter()
        .filter(|f| !rules.is_test(f.path()))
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
}
