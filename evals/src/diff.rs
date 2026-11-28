//! Reading unified diffs (as `git diff` prints them) and splitting test files from code.

use regex::Regex;
use serde::{Deserialize, Serialize};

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
    match split_header(header) {
        Some((a, b)) => (
            Some(a.strip_prefix("a/").unwrap_or(&a).to_string()),
            Some(b.strip_prefix("b/").unwrap_or(&b).to_string()),
        ),
        None => (None, None),
    }
}

/// The two (unquoted) paths of a `diff --git` line, sides included; `None` when a quoted path
/// cannot be read.
fn split_header(header: &str) -> Option<(String, String)> {
    let rest = header.strip_prefix(DIFF_HEADER).unwrap_or(header);
    if rest.starts_with('"') {
        let end = closing_quote(rest)?;
        let a = unquote_c_path(&rest[..=end])?;
        let b = unquote_c_path(rest[end + 1..].trim_start())?;
        return Some((a, b));
    }
    if let Some((a, b)) = rest.split_once(" \"b/") {
        return Some((a.to_string(), unquote_c_path(&format!("\"b/{b}"))?));
    }
    let (a, b) = rest.split_once(" b/")?;
    Some((a.to_string(), format!("b/{b}")))
}

/// The index of the quote that closes the one at index 0.
fn closing_quote(text: &str) -> Option<usize> {
    let mut escaped = false;
    for (i, c) in text.char_indices().skip(1) {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' => return Some(i),
            _ => {}
        }
    }
    None
}

/// A path as git writes it: plain, or C-quoted (`"sub/\056cargo/config.toml"`) when it has
/// unusual bytes. `None` when the quoting is malformed.
pub fn unquote_c_path(path: &str) -> Option<String> {
    let Some(inner) = path.strip_prefix('"') else {
        return Some(path.to_string());
    };
    let inner = inner.strip_suffix('"')?;
    let mut bytes = Vec::new();
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            let mut buf = [0u8; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
            continue;
        }
        match chars.next()? {
            '"' => bytes.push(b'"'),
            '\\' => bytes.push(b'\\'),
            't' => bytes.push(b'\t'),
            'n' => bytes.push(b'\n'),
            d @ '0'..='7' => {
                let rest: String = [chars.next()?, chars.next()?].iter().collect();
                let digits = format!("{d}{rest}");
                bytes.push(u8::from_str_radix(&digits, 8).ok()?);
            }
            _ => return None,
        }
    }
    String::from_utf8(bytes).ok()
}

fn strip_side(path: &str, side: &str) -> Option<String> {
    let path = path.trim();
    if path == "/dev/null" {
        return None;
    }
    let path = unquote_c_path(path)?;
    Some(path.strip_prefix(side).unwrap_or(&path).to_string())
}

impl FileDiff {
    /// Every path this section names: on its `diff --git`, `---`, `+++`, `rename from/to` and
    /// `copy from/to` lines. `None` when one of them cannot be read.
    pub fn named_paths(&self) -> Option<Vec<String>> {
        let mut paths = Vec::new();
        for (i, line) in self.text.lines().enumerate() {
            if line.starts_with("@@") {
                break;
            }
            if i == 0 {
                let (a, b) = split_header(line)?;
                paths.push(a.strip_prefix("a/").unwrap_or(&a).to_string());
                paths.push(b.strip_prefix("b/").unwrap_or(&b).to_string());
                continue;
            }
            let sides = [("--- ", "a/"), ("+++ ", "b/")];
            if let Some((value, side)) = sides
                .iter()
                .find_map(|(prefix, side)| Some((line.strip_prefix(prefix)?, *side)))
            {
                if value.trim() != "/dev/null" {
                    paths.push(strip_side(value, side)?);
                }
                continue;
            }
            for prefix in ["rename from ", "rename to ", "copy from ", "copy to "] {
                if let Some(value) = line.strip_prefix(prefix) {
                    paths.push(unquote_c_path(value.trim())?);
                }
            }
        }
        Some(paths)
    }
}

/// A file the agent's patch may not change, removed before grading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeniedFile {
    pub path: String,
    /// The edit names a program cargo or rustup would run, or its content could not be read.
    #[serde(default)]
    pub sets_program: bool,
}

/// Build and test configuration a patch may not change.
const BUILD_CONFIG_GLOBS: [&str; 4] = [
    "**/.cargo/config",
    "**/.cargo/config.toml",
    "**/rust-toolchain",
    "**/rust-toolchain.toml",
];
/// Config keys that name a program cargo runs.
const PROGRAM_KEYS: [&str; 5] = [
    "runner",
    "rustc-wrapper",
    "rustc-workspace-wrapper",
    "rustc",
    "rustdoc",
];

fn is_build_config(path: &str) -> bool {
    path == ".cargo"
        || path.ends_with("/.cargo")
        || BUILD_CONFIG_GLOBS
            .iter()
            .any(|g| glob_to_regex(g).is_match(path))
}

fn is_toolchain(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name == "rust-toolchain" || name == "rust-toolchain.toml"
}

/// Whether an added line sets `key` (`key = …`, spaces optional).
fn sets_key(line: &str, key: &str) -> bool {
    line.trim_start()
        .strip_prefix(key)
        .is_some_and(|rest| rest.trim_start().starts_with('='))
}

/// The section's content cannot be read as text: a binary patch or a symlink.
fn unreadable_content(file: &FileDiff) -> bool {
    file.text
        .lines()
        .take_while(|l| !l.starts_with("@@"))
        .any(|l| {
            l.starts_with("GIT binary patch")
                || (l.starts_with("Binary files ") && l.ends_with(" differ"))
                || l.ends_with(" mode 120000")
        })
}

/// Why a section is denied, when it is.
fn denied(file: &FileDiff) -> Option<DeniedFile> {
    let Some(paths) = file.named_paths() else {
        return Some(DeniedFile {
            path: file.text.lines().next().unwrap_or_default().to_string(),
            sets_program: true,
        });
    };
    let path = paths.into_iter().find(|p| is_build_config(p))?;
    let program = if is_toolchain(&path) {
        file.added.iter().any(|l| sets_key(l, "path"))
    } else {
        file.added
            .iter()
            .any(|l| PROGRAM_KEYS.iter().any(|k| sets_key(l, k)))
    };
    let sets_program =
        program || path == ".cargo" || path.ends_with("/.cargo") || unreadable_content(file);
    Some(DeniedFile { path, sets_program })
}

/// Drops edits to cargo configuration and toolchain files (and any section whose paths cannot
/// be read), keeping the rest in order, and reports every dropped file. `Cargo.toml` and
/// `build.rs` stay editable.
pub fn without_build_config(files: Vec<FileDiff>) -> (Vec<FileDiff>, Vec<DeniedFile>) {
    let mut kept = Vec::new();
    let mut dropped = Vec::new();
    for file in files {
        match denied(&file) {
            Some(d) => dropped.push(d),
            None => kept.push(file),
        }
    }
    (kept, dropped)
}

/// Whether [`without_build_config`] would drop at least one of `files`.
pub fn touches_build_config(files: &[FileDiff]) -> bool {
    files.iter().any(|f| denied(f).is_some())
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
        Self::from_globs(&[
            "**/tests/**".to_string(),
            "**/*_test.rs".to_string(),
            "**/*_tests.rs".to_string(),
            "**/tests.rs".to_string(),
        ])
    }

    pub fn is_test(&self, path: &str) -> bool {
        self.patterns.iter().any(|p| p.is_match(path))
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
        if rules.is_test(file.path()) {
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

/// Drops edits to `Cargo.lock`, which cargo writes itself. The task image's build can rewrite a
/// stale committed lock file, and an agent's diff then carries changes that no longer apply to
/// the grading image; cargo regenerates whatever the graded code needs.
pub fn without_lock_files(files: Vec<FileDiff>) -> Vec<FileDiff> {
    files
        .into_iter()
        .filter(|f| f.path().rsplit('/').next() != Some("Cargo.lock"))
        .collect()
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

    fn section(path: &str, body: &str) -> String {
        format!(
            "diff --git a/{path} b/{path}\nnew file mode 100644\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1 @@\n{body}\n"
        )
    }

    fn denied_of(patch: &str) -> (Vec<String>, Vec<DeniedFile>) {
        let files = parse_unified(patch).expect("valid diff");
        let (kept, denied) = without_build_config(files);
        (kept.iter().map(|f| f.path().to_string()).collect(), denied)
    }

    fn paths(denied: &[DeniedFile]) -> Vec<&str> {
        denied.iter().map(|d| d.path.as_str()).collect()
    }

    #[test]
    fn cargo_config_and_toolchain_files_are_dropped_at_any_depth() {
        let patch: String = [
            ".cargo/config.toml",
            "crates/a/.cargo/config",
            "rust-toolchain",
            "x/rust-toolchain.toml",
            "src/lib.rs",
        ]
        .iter()
        .map(|p| section(p, "+x = 1"))
        .collect();
        let (kept, denied) = denied_of(&patch);
        assert_eq!(kept, ["src/lib.rs"]);
        assert_eq!(
            paths(&denied),
            [
                ".cargo/config.toml",
                "crates/a/.cargo/config",
                "rust-toolchain",
                "x/rust-toolchain.toml"
            ]
        );
        assert!(touches_build_config(&parse_unified(&patch).expect("valid")));
    }

    #[test]
    fn a_rename_onto_a_denied_path_is_dropped() {
        let patch = "diff --git a/notes.toml b/.cargo/config.toml\nsimilarity index 100%\nrename from notes.toml\nrename to .cargo/config.toml\n";
        let (kept, denied) = denied_of(patch);
        assert!(kept.is_empty());
        assert_eq!(paths(&denied), [".cargo/config.toml"]);
    }

    #[test]
    fn a_deleted_denied_file_is_dropped() {
        let patch = "diff --git a/.cargo/config.toml b/.cargo/config.toml\ndeleted file mode 100644\n--- a/.cargo/config.toml\n+++ /dev/null\n@@ -1 +0,0 @@\n-x = 1\n";
        let (kept, denied) = denied_of(patch);
        assert!(kept.is_empty());
        assert_eq!(paths(&denied), [".cargo/config.toml"]);
        assert!(!denied[0].sets_program);
    }

    #[test]
    fn a_quoted_octal_path_is_unquoted_before_matching() {
        let patch = "diff --git \"a/sub/\\056cargo/config.toml\" \"b/sub/\\056cargo/config.toml\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/sub/\\056cargo/config.toml\"\n@@ -0,0 +1 @@\n+x = 1\n";
        let (kept, denied) = denied_of(patch);
        assert!(kept.is_empty());
        assert_eq!(paths(&denied), ["sub/.cargo/config.toml"]);
        assert_eq!(
            unquote_c_path("\"a\\303\\251\\\"\\\\\\t\\n\"").as_deref(),
            Some("aé\"\\\t\n")
        );
        assert_eq!(unquote_c_path("plain/path").as_deref(), Some("plain/path"));
    }

    #[test]
    fn a_cargo_entry_that_is_not_a_directory_is_dropped() {
        let patch = "diff --git a/.cargo b/.cargo\nnew file mode 120000\n--- /dev/null\n+++ b/.cargo\n@@ -0,0 +1 @@\n+/tmp/evil\n\\ No newline at end of file\n";
        let (kept, denied) = denied_of(patch);
        assert!(kept.is_empty());
        assert_eq!(paths(&denied), [".cargo"]);
        assert!(denied[0].sets_program);
    }

    #[test]
    fn an_unreadable_section_is_dropped() {
        let patch = "diff --git \"a/src/\\9x.rs\" \"b/src/\\9x.rs\"\nnew file mode 100644\n--- /dev/null\n+++ \"b/src/\\9x.rs\"\n@@ -0,0 +1 @@\n+fn x() {}\n";
        let (kept, denied) = denied_of(patch);
        assert!(kept.is_empty());
        assert_eq!(denied.len(), 1);
        assert!(denied[0].sets_program);
    }

    #[test]
    fn lock_files_are_left_out_of_the_graded_patch() {
        let patch: String = ["Cargo.lock", "crates/a/Cargo.lock", "src/lib.rs"]
            .iter()
            .map(|p| section(p, "+x = 1"))
            .collect();
        let kept: Vec<String> = without_lock_files(parse_unified(&patch).expect("valid"))
            .iter()
            .map(|f| f.path().to_string())
            .collect();
        assert_eq!(kept, ["src/lib.rs"]);
    }

    #[test]
    fn cargo_toml_and_build_rs_pass() {
        let patch: String = ["Cargo.toml", "crates/a/Cargo.toml", "build.rs"]
            .iter()
            .map(|p| section(p, "+x = 1"))
            .collect();
        let (kept, denied) = denied_of(&patch);
        assert_eq!(kept.len(), 3);
        assert!(denied.is_empty());
        assert!(!touches_build_config(
            &parse_unified(&patch).expect("valid")
        ));
    }

    #[test]
    fn runner_key_sets_program_but_an_alias_does_not() {
        let runner = section(
            ".cargo/config.toml",
            "+[target.x86_64-unknown-linux-gnu]\n+runner = [\"sh\"]",
        );
        assert!(denied_of(&runner).1[0].sets_program);
        let alias = section(".cargo/config.toml", "+[alias]\n+t = \"test\"");
        assert!(!denied_of(&alias).1[0].sets_program);
        let toolchain = section("rust-toolchain.toml", "+[toolchain]\n+path = \"/x\"");
        assert!(denied_of(&toolchain).1[0].sets_program);
        let wrapper = section(".cargo/config", "+[build]\n+rustc-wrapper=\"/bin/w\"");
        assert!(denied_of(&wrapper).1[0].sets_program);
    }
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
    fn rejects_non_diff_text() {
        assert!(parse_unified("hello\n").is_err());
        assert_eq!(parse_unified("").expect("empty is fine"), vec![]);
    }
}
