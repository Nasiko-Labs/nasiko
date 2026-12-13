//! Reading unified diffs (as `git diff` prints them) and splitting test files from code.

use regex::Regex;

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

    /// A binary change written as `Binary files … differ`: the diff names the file but does not
    /// carry its bytes, so applying it cannot rebuild the file. (`GIT binary patch` carries them.)
    pub fn lacks_content(&self) -> bool {
        self.text
            .lines()
            .any(|l| l.starts_with("Binary files ") && l.ends_with(" differ"))
    }

    /// The lines of its hunks, without the headers: `(' ' | '+' | '-', text)`.
    pub fn hunk_lines(&self) -> Vec<(char, &str)> {
        let mut in_hunk = false;
        let mut lines = Vec::new();
        for line in self.text.lines().skip(1) {
            if line.starts_with("@@") {
                in_hunk = true;
                continue;
            }
            if !in_hunk {
                continue;
            }
            let mut chars = line.chars();
            match chars.next() {
                Some(op @ (' ' | '+' | '-')) => lines.push((op, chars.as_str())),
                // An empty context line, as some tools write it.
                None => lines.push((' ', "")),
                // `\ No newline at end of file`
                Some(_) => {}
            }
        }
        lines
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
            // A pure rename, a binary change and a mode change have no `---`/`+++` lines; git's
            // extended headers say what the `diff --git` line cannot (paths with spaces).
            if let Some(p) = line.strip_prefix("--- ") {
                old_path = strip_side(p, "a/");
            } else if let Some(p) = line.strip_prefix("+++ ") {
                new_path = strip_side(p, "b/");
            } else if let Some(p) = line.strip_prefix("rename from ") {
                old_path = Some(p.to_string());
            } else if let Some(p) = line.strip_prefix("rename to ") {
                new_path = Some(p.to_string());
            } else if line.starts_with("new file mode ") {
                old_path = None;
            } else if line.starts_with("deleted file mode ") {
                new_path = None;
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
        crate::spec::Language::Rust.test_path_rules()
    }

    /// Default test-path rules for a Node.js (JS/TS) repository.
    pub fn node_default() -> Self {
        let globs: Vec<String> = crate::lang::node::TEST_GLOBS
            .iter()
            .map(|g| (*g).to_string())
            .collect();
        let mut rules = Self::from_globs(&globs);
        rules.node_rules = true;
        rules
    }

    /// Test-path rules for `spec`. Uses [`Self::node_default`] for unmodified default Node specs
    /// so `__tests__/` test files and helper/fixture exclusions match harvest, while preserving
    /// custom `test_paths` overrides for all languages.
    pub fn for_spec(spec: &crate::spec::EnvSpec) -> Self {
        if spec.language == crate::spec::Language::Node
            && spec.test_paths.len() == crate::lang::node::TEST_GLOBS.len()
            && spec
                .test_paths
                .iter()
                .zip(crate::lang::node::TEST_GLOBS)
                .all(|(a, b)| a == b)
        {
            return Self::node_default();
        }
        Self::from_globs(&spec.test_paths)
    }

    pub fn is_test(&self, path: &str) -> bool {
        if self.node_rules {
            return crate::lang::node::is_test_path(path);
        }
        self.patterns.iter().any(|p| p.is_match(path))
    }

    /// Whether a change touches a test file on either side: a rename out of (or into) a test
    /// folder is a test change, so it can neither carry hidden tests into the fix nor let a
    /// model move a test file away before grading.
    pub fn touches(&self, file: &FileDiff) -> bool {
        [&file.old_path, &file.new_path]
            .into_iter()
            .flatten()
            .any(|p| self.is_test(p))
    }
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

/// Lines that mark inline test code inside a normal source file.
const INLINE_TEST_MARKERS: [&str; 2] = ["#[cfg(test)]", "#[test]"];

/// Splits files into test files and the rest, and flags inline test code.
pub fn split_tests(files: Vec<FileDiff>, rules: &TestPathRules) -> SplitPatch {
    let mut split = SplitPatch::default();
    for file in files {
        if rules.touches(&file) {
            split.test.push(file);
            continue;
        }
        if file.added.iter().any(|l| {
            INLINE_TEST_MARKERS
                .iter()
                .any(|m| l.trim_start().starts_with(m))
        }) {
            split.mixed.push(file.path().to_string());
        }
        split.gold.push(file);
    }
    split
}

/// Drops test files, e.g. to clean a model's patch before grading.
pub fn without_tests(files: Vec<FileDiff>, rules: &TestPathRules) -> Vec<FileDiff> {
    files.into_iter().filter(|f| !rules.touches(f)).collect()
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
    fn hunk_lines_drop_the_headers() {
        let files = parse_unified(DIFF).expect("valid diff");
        assert_eq!(
            files[0].hunk_lines(),
            vec![
                (' ', "fn a() {}"),
                ('+', "fn b() {}"),
                ('+', "#[cfg(test)]")
            ]
        );
        assert_eq!(files[1].hunk_lines(), vec![('+', "#[test] fn t() {}")]);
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

    const EDGE_CASES: &str = "\
diff --git a/tests/test_old.py b/src/pkg/moved.py
similarity index 100%
rename from tests/test_old.py
rename to src/pkg/moved.py
diff --git a/tests/data/logo.png b/tests/data/logo.png
deleted file mode 100644
index 1111111..0000000
Binary files a/tests/data/logo.png and /dev/null differ
diff --git a/tests/data/new.bin b/tests/data/new.bin
new file mode 100644
index 0000000..2222222
GIT binary patch
literal 3
KcmZ?wWMTjS00aO4

literal 0
HcmV?d00001

diff --git a/docs/my file.md b/docs/my file.md
new file mode 100644
--- /dev/null
+++ b/docs/my file.md
@@ -0,0 +1 @@
+hello
";

    #[test]
    fn renames_deletions_and_new_files_read_both_sides() {
        let files = parse_unified(EDGE_CASES).expect("valid diff");
        assert_eq!(files.len(), 4);
        assert_eq!(files[0].old_path.as_deref(), Some("tests/test_old.py"));
        assert_eq!(files[0].new_path.as_deref(), Some("src/pkg/moved.py"));
        assert_eq!(files[1].old_path.as_deref(), Some("tests/data/logo.png"));
        assert_eq!(files[1].new_path, None, "a deletion has no new side");
        assert_eq!(files[2].old_path, None, "a new file has no old side");
        assert_eq!(files[3].path(), "docs/my file.md");
        assert_eq!(join(&files), EDGE_CASES, "nothing is lost on the way back");
    }

    #[test]
    fn a_binary_change_without_its_bytes_cannot_be_reproduced() {
        let files = parse_unified(EDGE_CASES).expect("valid diff");
        assert!(!files[0].lacks_content(), "a pure rename needs no bytes");
        assert!(
            files[1].lacks_content(),
            "`Binary files … differ` has no bytes"
        );
        assert!(!files[2].lacks_content(), "`GIT binary patch` carries them");
        assert!(!files[3].lacks_content());
    }

    #[test]
    fn a_file_is_a_test_when_either_side_of_a_rename_is() {
        let rules = TestPathRules::from_globs(&["**/tests/**".to_string()]);
        let files = parse_unified(EDGE_CASES).expect("valid diff");
        let split = split_tests(files.clone(), &rules);
        assert!(split.test.iter().any(|f| f.path() == "src/pkg/moved.py"));
        let kept: Vec<String> = without_tests(files, &rules)
            .iter()
            .map(|f| f.path().to_string())
            .collect();
        assert_eq!(kept, ["docs/my file.md"], "a model cannot move a test away");
    }

    #[test]
    fn rejects_non_diff_text() {
        assert!(parse_unified("hello\n").is_err());
        assert_eq!(parse_unified("").expect("empty is fine"), vec![]);
    }
}
