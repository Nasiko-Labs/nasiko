//! Go module repositories: how they are recognised and the spec they get.

use crate::diff::{self, DiffError, FileDiff, SplitPatch};
use crate::spec::{DEFAULT_MEMORY_MIB, EnvSpec, Language};
use crate::testlog::LogParserKind;

/// Globs of a Go module's test files. Golden files under `testdata/` are test inputs: the model
/// may not edit them, so it cannot pass by rewriting the expected output.
pub const TEST_GLOBS: [&str; 2] = ["**/*_test.go", "**/testdata/**"];

/// The file that makes a repository a Go module, at its root. It also pins the toolchain.
const MANIFEST: &str = "go.mod";

/// The files pinning a Go toolchain: `go.mod`'s `toolchain` and `go` lines.
pub const TOOLCHAIN_FILES: [&str; 1] = [MANIFEST];

/// Default Go toolchain image when `go.mod` names no version.
pub const DEFAULT_GO_IMAGE: &str = "golang:1";

/// Whether `paths` (from the repo root) hold a `go.mod` at the root.
pub fn is_project(paths: &[String]) -> bool {
    paths.iter().any(|f| f == MANIFEST)
}

/// The Go spec for a module at the repo root; `go_mod` is the content of its `go.mod`.
/// `GOTOOLCHAIN=local` (set in the env image) keeps the offline grader from trying to download
/// another toolchain; `-json` makes every result name its package.
pub fn propose(repo: &str, go_mod: Option<&str>) -> EnvSpec {
    let image = go_mod
        .and_then(version)
        .map(|v| format!("golang:{v}"))
        .unwrap_or_else(|| DEFAULT_GO_IMAGE.to_string());
    EnvSpec {
        repo: repo.to_string(),
        language: Language::Go,
        toolchain_image: image,
        system_packages: Vec::new(),
        setup: vec!["go mod download".into()],
        build_cmd: "go test -count=1 -run '^$' {scope}".into(),
        test_cmd: "go test -json -count=1 {scope}".into(),
        test_paths: TEST_GLOBS.iter().map(|g| g.to_string()).collect(),
        log_parser: LogParserKind::GoTest,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
        project_dir: None,
    }
}

/// The Go version `go.mod` pins: its `toolchain goX.Y.Z` line, else its `go X.Y[.Z]` line.
pub fn version(go_mod: &str) -> Option<String> {
    let directive = |name: &str| {
        go_mod.lines().find_map(|l| {
            let rest = l.trim().strip_prefix(name)?.strip_prefix([' ', '\t'])?;
            let v = rest.split_whitespace().next()?;
            let v = v.strip_prefix("go").unwrap_or(v);
            (v.starts_with(|c: char| c.is_ascii_digit())
                && v.chars().all(|c| c.is_ascii_digit() || c == '.'))
            .then(|| v.to_string())
        })
    };
    directive("toolchain").or_else(|| directive("go"))
}

/// Whether a commit's test changes hold a test that could fail before its fix: a test file or a
/// golden file it adds or changes. A deleted one cannot.
pub fn has_tests(split: &SplitPatch) -> bool {
    split.test.iter().any(|f| f.new_path.is_some())
}

/// The packages (`./dir`, or `.` at the root) of every `.go` file in `paths`. A file under
/// `testdata/` belongs to the package above that folder; `vendor/` is not the repo's code.
/// `None` when no Go package is touched.
pub fn package_scope<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<Vec<String>> {
    let mut packages: Vec<String> = paths
        .into_iter()
        .filter_map(|path| {
            let parts: Vec<&str> = path.split('/').collect();
            if parts.first() == Some(&"vendor") {
                return None;
            }
            let dir = match parts.iter().position(|p| *p == "testdata") {
                Some(i) => &parts[..i],
                None if path.ends_with(".go") => &parts[..parts.len() - 1],
                None => return None,
            };
            Some(if dir.is_empty() {
                ".".to_string()
            } else {
                format!("./{}", dir.join("/"))
            })
        })
        .collect();
    packages.sort();
    packages.dedup();
    (!packages.is_empty()).then_some(packages)
}

/// The tests the gate and the grader run: [`package_scope`] of the task's fix and test patches.
pub fn test_scope(patch: &str, test_patch: &str) -> Result<Option<Vec<String>>, DiffError> {
    let mut files = diff::parse_unified(patch)?;
    files.extend(diff::parse_unified(test_patch)?);
    Ok(package_scope(files.iter().map(FileDiff::path)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::{self, RepoFiles};
    use crate::spec::eval_script;

    fn repo(paths: &[&str], go_mod: Option<&str>) -> RepoFiles {
        RepoFiles {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            texts: go_mod
                .map(|t| [("go.mod".to_string(), t.to_string())].into())
                .unwrap_or_default(),
        }
    }

    #[test]
    fn proposes_go_for_go_modules() {
        let root = ["go.mod", "main.go"];
        let spec = lang::detect("o/r", &repo(&root, Some("module x\n\ngo 1.22.3\n"))).expect("go");
        assert_eq!(spec.language, Language::Go);
        assert_eq!(spec.toolchain_image, "golang:1.22.3");
        assert_eq!(spec.log_parser, LogParserKind::GoTest);
        assert!(spec.test_paths.contains(&"**/testdata/**".to_string()));
        assert_eq!(
            lang::detect("o/r", &repo(&root, None))
                .unwrap()
                .toolchain_image,
            "golang:1"
        );
        assert_eq!(lang::files_to_read(&repo(&root, None).paths), ["go.mod"]);
        // A repo with both is built as the Cargo workspace it is.
        let both = repo(&["Cargo.toml", "go.mod"], None);
        assert_eq!(lang::detect("o/r", &both).unwrap().language, Language::Rust);
        // A Go module with Python tooling in it is still the Go module.
        let tooling = repo(&["go.mod", "scripts/requirements.txt"], None);
        assert_eq!(
            lang::detect("o/r", &tooling).unwrap().language,
            Language::Go
        );
    }

    #[test]
    fn version_prefers_the_toolchain_line_and_rejects_junk() {
        let m = "module x\n\ngo 1.21\n\ntoolchain go1.22.5\n";
        assert_eq!(version(m).as_deref(), Some("1.22.5"));
        assert_eq!(
            version("module x\ngo 1.21 // pinned\n").as_deref(),
            Some("1.21")
        );
        assert_eq!(version("module x\ngo 1.21rc1\n"), None);
        assert_eq!(version("module x\ngopher 1.2\n"), None);
        assert_eq!(version("module x\n"), None);
    }

    #[test]
    fn scope_is_the_packages_of_changed_files() {
        let scope = package_scope([
            "internal/cache/lru.go",
            "internal/cache/lru_test.go",
            "internal/cache/testdata/golden.json",
            "main.go",
            "vendor/github.com/x/y/y.go",
            "README.md",
        ]);
        assert_eq!(scope.unwrap(), [".", "./internal/cache"]);
        assert_eq!(package_scope(["testdata/a.txt"]).unwrap(), ["."]);
        assert_eq!(package_scope(["docs/a.md", "vendor/a/a.go"]), None);
        let spec = propose("o/r", None);
        let script = eval_script(&spec, &["./internal/cache".into()]);
        assert!(script.contains("go test -json -count=1 ./internal/cache 2>&1\n"));
    }

    #[test]
    fn test_scope_reads_both_patches() {
        let fix = "diff --git a/pkg/a.go b/pkg/a.go\n--- a/pkg/a.go\n+++ b/pkg/a.go\n@@ -1 +1 @@\n-x\n+y\n";
        let tests = "diff --git a/cmd/b_test.go b/cmd/b_test.go\n--- a/cmd/b_test.go\n+++ b/cmd/b_test.go\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(test_scope(fix, tests).unwrap().unwrap(), ["./cmd", "./pkg"]);
    }
}
