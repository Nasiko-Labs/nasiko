//! How to build and test one repository inside the eval container.

use serde::{Deserialize, Serialize};

use crate::testlog::LogParserKind;

/// Build and test settings for one repository.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EnvSpec {
    pub repo: String,
    pub language: Language,
    /// Image the eval image starts from (the toolchain), e.g. `rust:1.92-trixie`.
    pub toolchain_image: String,
    /// Extra Debian packages the build needs.
    #[serde(default)]
    pub system_packages: Vec<String>,
    /// Commands run while the task image is built, with network on (e.g. `cargo fetch`).
    #[serde(default)]
    pub setup: Vec<String>,
    /// Test command; `{scope}` is replaced by the task's test scope (e.g. `-p crate_a -p crate_b`).
    pub test_cmd: String,
    /// Compile-only command run before the tests; same `{scope}` placeholder.
    pub build_cmd: String,
    /// Globs of test files.
    pub test_paths: Vec<String>,
    pub log_parser: LogParserKind,
    /// Wall-clock limit for one test run.
    pub timeout_secs: u64,
    /// Memory limit of each container that builds the repo (gate, agent, grader), in MiB. A big
    /// workspace needs more than the default: linking two of its test binaries at once can take
    /// 10 GiB or more, and a linker killed for memory reads as code that does not compile. On
    /// Kubernetes the pod also requests this much, so raise it only for the repos that need it.
    #[serde(default = "default_memory_mib")]
    pub memory_mib: u32,
    /// Where the repository is checked out on this machine (images are built from it).
    #[serde(default)]
    pub local_path: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Rust,
    Go,
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Default Go toolchain image when `go.mod` names no version.
pub const DEFAULT_GO_IMAGE: &str = "golang:1";

/// The root files whose content [`propose`] reads as `toolchain`, first present one wins:
/// `rust-toolchain(.toml)` for a Cargo repo, `go.mod` for a Go module.
pub fn toolchain_files(root_files: &[String]) -> &'static [&'static str] {
    let has = |name: &str| root_files.iter().any(|f| f == name);
    if has("Cargo.toml") {
        &["rust-toolchain.toml", "rust-toolchain"]
    } else if has("go.mod") {
        &["go.mod"]
    } else {
        &[]
    }
}

/// Proposes a spec from the files at the repo root; `toolchain` is the content of the first of
/// [`toolchain_files`] present. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    if !root_files.iter().any(|f| f == "Cargo.toml") {
        return root_files
            .iter()
            .any(|f| f == "go.mod")
            .then(|| propose_go(repo, toolchain));
    }
    let image = toolchain
        .and_then(rust_channel)
        .map(|v| format!("rust:{v}-trixie"))
        .unwrap_or_else(|| DEFAULT_RUST_IMAGE.to_string());
    Some(EnvSpec {
        repo: repo.to_string(),
        language: Language::Rust,
        toolchain_image: image,
        // `libprotobuf-dev` ships protobuf's well-known types (`google/protobuf/*.proto`), which
        // build scripts compiling `.proto` files import (`lance-encoding`, for one).
        system_packages: vec![
            "pkg-config".into(),
            "libssl-dev".into(),
            "protobuf-compiler".into(),
            "libprotobuf-dev".into(),
        ],
        setup: vec!["cargo fetch".into()],
        build_cmd: "cargo test {scope} --no-run".into(),
        test_cmd: "cargo test {scope} --no-fail-fast".into(),
        test_paths: vec![
            "**/tests/**".into(),
            "**/*_test.rs".into(),
            "**/*_tests.rs".into(),
            "**/tests.rs".into(),
        ],
        log_parser: LogParserKind::Cargo,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

/// A Go module at the repo root. `GOTOOLCHAIN=local` (set in the env image) keeps the offline
/// grader from trying to download another toolchain; `-json` makes every result name its package.
fn propose_go(repo: &str, go_mod: Option<&str>) -> EnvSpec {
    let image = go_mod
        .and_then(go_version)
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
        // Golden files under `testdata/` are test inputs: the model may not edit them.
        test_paths: vec!["**/*_test.go".into(), "**/testdata/**".into()],
        log_parser: LogParserKind::GoTest,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    }
}

/// The Go version `go.mod` pins: its `toolchain goX.Y.Z` line, else its `go X.Y[.Z]` line.
pub fn go_version(go_mod: &str) -> Option<String> {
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

/// The Go test scope of a task: the package (`./dir`, or `.` at the root) of every `.go` file its
/// fix and tests change. A file under `testdata/` belongs to the package above that folder;
/// `vendor/` is not the repo's code. `None` when no Go package is touched.
pub fn go_test_scope<'a>(paths: impl IntoIterator<Item = &'a str>) -> Option<Vec<String>> {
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

/// [`go_test_scope`] of a task's fix and test patches.
pub fn go_task_scope(
    patch: &str,
    test_patch: &str,
) -> Result<Option<Vec<String>>, crate::diff::DiffError> {
    let mut files = crate::diff::parse_unified(patch)?;
    files.extend(crate::diff::parse_unified(test_patch)?);
    Ok(go_test_scope(files.iter().map(crate::diff::FileDiff::path)))
}

/// A build container's memory limit unless the spec says otherwise.
pub const DEFAULT_MEMORY_MIB: u32 = 6144;

fn default_memory_mib() -> u32 {
    DEFAULT_MEMORY_MIB
}

/// The pinned version from `rust-toolchain(.toml)`: `channel = "1.92"` or a bare `1.92.0`.
/// Named channels (`stable`, `nightly-…`) give `None`.
pub fn rust_channel(text: &str) -> Option<String> {
    let value = text
        .lines()
        .map(str::trim)
        .find_map(|l| {
            l.strip_prefix("channel")
                .map(|r| r.trim_start_matches([' ', '=']))
        })
        .unwrap_or_else(|| text.trim())
        .trim_matches(['"', '\'', ' ']);
    value
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_digit())
        .then(|| value.to_string())
}

/// Fills `{scope}` in a command.
pub fn with_scope(cmd: &str, scope: &[String]) -> String {
    cmd.replace("{scope}", &scope.join(" "))
}

/// Cargo test scope for a set of package names: `-p a -p b`, or `--workspace` when empty.
pub fn cargo_scope(packages: &[String]) -> Vec<String> {
    if packages.is_empty() {
        return vec!["--workspace".into()];
    }
    packages.iter().map(|p| format!("-p {p}")).collect()
}

/// A file a task's fix or tests change, with the Cargo package that owns it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnedFile {
    /// The file, from the repo root.
    pub path: String,
    /// The owning package's name.
    pub package: String,
    /// The owning package's `Cargo.toml`, from the repo root.
    pub manifest: String,
    /// Whether the change is in the task's tests (the test patch) rather than its fix.
    pub in_tests: bool,
}

/// The Cargo test scope of a task: the packages its fix and tests change ([`cargo_scope`]), or,
/// when they are one package and every test file is one of its integration tests
/// (`tests/<name>.rs` or `tests/<name>/main.rs`), just those test targets. A package's
/// integration tests are each a binary linking the whole package, so building all of them for a
/// task that changes one can outgrow the image builder; SWE-bench runs only the tests a task
/// names, too. `None` when no package owns any of the files: the task's tests would then be the
/// whole workspace's, which proves nothing about the task and can outgrow any builder.
pub fn task_test_scope(files: &[OwnedFile]) -> Option<Vec<String>> {
    let mut packages: Vec<String> = files.iter().map(|f| f.package.clone()).collect();
    packages.sort();
    packages.dedup();
    if packages.is_empty() {
        return None;
    }
    if let [package] = packages.as_slice() {
        let targets: Option<Vec<String>> = files
            .iter()
            .filter(|f| f.in_tests)
            .map(integration_test_target)
            .collect();
        if let Some(mut targets) = targets.filter(|t| !t.is_empty()) {
            targets.sort();
            targets.dedup();
            let mut scope = vec![format!("-p {package}")];
            scope.extend(targets.iter().map(|t| format!("--test {t}")));
            return Some(scope);
        }
    }
    Some(cargo_scope(&packages))
}

/// The integration test target `file` is, when it is one: `tests/<name>.rs` or
/// `tests/<name>/main.rs` under its package's folder. A shared helper (`tests/common/mod.rs`)
/// or an inline test module is none.
fn integration_test_target(file: &OwnedFile) -> Option<String> {
    let dir = file
        .manifest
        .strip_suffix("Cargo.toml")?
        .trim_end_matches('/');
    let rel = if dir.is_empty() {
        file.path.as_str()
    } else {
        file.path.strip_prefix(dir)?.strip_prefix('/')?
    };
    let rest = rel.strip_prefix("tests/")?;
    let name = match rest.split('/').collect::<Vec<_>>().as_slice() {
        [file] => file.strip_suffix(".rs")?,
        [name, "main.rs"] => name,
        _ => return None,
    };
    (!name.is_empty()).then(|| name.to_string())
}

/// The `Cargo.toml` paths that may own `path`, nearest first: each folder above it up to the
/// repo root. The first one that exists names the file's package.
pub fn manifests_above(path: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut dir = std::path::Path::new(path).parent();
    while let Some(d) = dir {
        out.push(if d.as_os_str().is_empty() {
            "Cargo.toml".to_string()
        } else {
            format!("{}/Cargo.toml", d.display())
        });
        dir = d.parent();
    }
    out
}

/// Exit codes of [`eval_script`] that are not the test command's own.
pub const EXIT_MODEL_PATCH: i32 = 10;
pub const EXIT_TEST_PATCH: i32 = 11;
pub const EXIT_BUILD: i32 = 12;

/// The grading script run in a fresh container. It applies `/eval/model.patch` (when present),
/// then `/eval/test.patch`, compiles, and runs the tests. SWE-bench keeps the same script per
/// row as `eval_script`.
pub fn eval_script(spec: &EnvSpec, scope: &[String]) -> String {
    format!(
        "#!/bin/bash\nset -uo pipefail\ncd /testbed\n\
         if [ -s /eval/model.patch ]; then git apply --whitespace=nowarn /eval/model.patch || exit {EXIT_MODEL_PATCH}; fi\n\
         if [ -s /eval/test.patch ]; then git apply --whitespace=nowarn /eval/test.patch || exit {EXIT_TEST_PATCH}; fi\n\
         {build} || exit {EXIT_BUILD}\n\
         {test}\n",
        build = with_scope(&spec.build_cmd, scope),
        test = with_scope(&spec.test_cmd, scope),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(path: &str, package: &str, manifest: &str, in_tests: bool) -> OwnedFile {
        OwnedFile {
            path: path.into(),
            package: package.into(),
            manifest: manifest.into(),
            in_tests,
        }
    }

    #[test]
    fn a_task_tested_by_integration_tests_builds_only_those() {
        let server = "oss/server/Cargo.toml";
        let files = [
            owned("oss/server/src/pricing.rs", "nasiko-server", server, false),
            owned(
                "oss/server/tests/pricing_sync.rs",
                "nasiko-server",
                server,
                true,
            ),
            owned(
                "oss/server/tests/budgets/main.rs",
                "nasiko-server",
                server,
                true,
            ),
        ];
        assert_eq!(
            task_test_scope(&files).unwrap(),
            ["-p nasiko-server", "--test budgets", "--test pricing_sync"]
        );
    }

    #[test]
    fn inline_tests_shared_helpers_and_several_packages_keep_the_package_scope() {
        let server = "oss/server/Cargo.toml";
        let inline = [owned("oss/server/src/a.rs", "nasiko-server", server, true)];
        assert_eq!(task_test_scope(&inline).unwrap(), ["-p nasiko-server"]);
        let helper = [owned(
            "oss/server/tests/common/mod.rs",
            "nasiko-server",
            server,
            true,
        )];
        assert_eq!(task_test_scope(&helper).unwrap(), ["-p nasiko-server"]);
        let two = [
            owned("oss/server/tests/a.rs", "nasiko-server", server, true),
            owned("oss/cli/src/b.rs", "nasiko", "oss/cli/Cargo.toml", false),
        ];
        assert_eq!(
            task_test_scope(&two).unwrap(),
            ["-p nasiko", "-p nasiko-server"]
        );
        let root = [owned("tests/smoke.rs", "app", "Cargo.toml", true)];
        assert_eq!(task_test_scope(&root).unwrap(), ["-p app", "--test smoke"]);
    }

    #[test]
    fn a_task_no_package_owns_has_no_scope_not_the_whole_workspace() {
        assert_eq!(task_test_scope(&[]), None);
    }

    #[test]
    fn manifests_are_listed_nearest_first() {
        assert_eq!(
            manifests_above("oss/x/src/lib.rs"),
            vec![
                "oss/x/src/Cargo.toml",
                "oss/x/Cargo.toml",
                "oss/Cargo.toml",
                "Cargo.toml"
            ]
        );
        assert_eq!(manifests_above("lib.rs"), vec!["Cargo.toml"]);
    }

    #[test]
    fn reads_pinned_channels_only() {
        assert_eq!(
            rust_channel("[toolchain]\nchannel = \"1.92\"\n").as_deref(),
            Some("1.92")
        );
        assert_eq!(rust_channel("1.90.0\n").as_deref(), Some("1.90.0"));
        assert_eq!(rust_channel("[toolchain]\nchannel = \"stable\"\n"), None);
    }

    #[test]
    fn proposes_rust_for_cargo_repos() {
        let spec =
            propose("o/r", &["Cargo.toml".into()], Some("channel = \"1.92\"")).expect("rust");
        assert_eq!(spec.toolchain_image, "rust:1.92-trixie");
        assert!(propose("o/r", &["package.json".into()], None).is_none());
    }

    #[test]
    fn proposes_go_for_go_modules() {
        let root = ["go.mod".to_string(), "main.go".to_string()];
        assert_eq!(toolchain_files(&root), ["go.mod"]);
        let spec = propose("o/r", &root, Some("module x\n\ngo 1.22.3\n")).expect("go");
        assert_eq!(spec.language, Language::Go);
        assert_eq!(spec.toolchain_image, "golang:1.22.3");
        assert_eq!(spec.log_parser, LogParserKind::GoTest);
        assert!(spec.test_paths.contains(&"**/testdata/**".to_string()));
        assert_eq!(
            propose("o/r", &root, None).unwrap().toolchain_image,
            "golang:1"
        );
        // A repo with both is built as the Cargo workspace it is.
        let both = ["Cargo.toml".to_string(), "go.mod".to_string()];
        assert_eq!(
            propose("o/r", &both, None).unwrap().language,
            Language::Rust
        );
        assert_eq!(
            toolchain_files(&both),
            ["rust-toolchain.toml", "rust-toolchain"]
        );
    }

    #[test]
    fn go_version_prefers_the_toolchain_line_and_rejects_junk() {
        let m = "module x\n\ngo 1.21\n\ntoolchain go1.22.5\n";
        assert_eq!(go_version(m).as_deref(), Some("1.22.5"));
        assert_eq!(
            go_version("module x\ngo 1.21 // pinned\n").as_deref(),
            Some("1.21")
        );
        assert_eq!(go_version("module x\ngo 1.21rc1\n"), None);
        assert_eq!(go_version("module x\ngopher 1.2\n"), None);
        assert_eq!(go_version("module x\n"), None);
    }

    #[test]
    fn go_scope_is_the_packages_of_changed_files() {
        let scope = go_test_scope([
            "internal/cache/lru.go",
            "internal/cache/lru_test.go",
            "internal/cache/testdata/golden.json",
            "main.go",
            "vendor/github.com/x/y/y.go",
            "README.md",
        ]);
        assert_eq!(scope.unwrap(), [".", "./internal/cache"]);
        assert_eq!(go_test_scope(["testdata/a.txt"]).unwrap(), ["."]);
        assert_eq!(go_test_scope(["docs/a.md", "vendor/a/a.go"]), None);
        let spec = propose("o/r", &["go.mod".into()], None).unwrap();
        let script = eval_script(&spec, &["./internal/cache".into()]);
        assert!(script.contains("go test -json -count=1 ./internal/cache\n"));
    }

    #[test]
    fn go_task_scope_reads_both_patches() {
        let fix = "diff --git a/pkg/a.go b/pkg/a.go\n--- a/pkg/a.go\n+++ b/pkg/a.go\n@@ -1 +1 @@\n-x\n+y\n";
        let tests = "diff --git a/cmd/b_test.go b/cmd/b_test.go\n--- a/cmd/b_test.go\n+++ b/cmd/b_test.go\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(
            go_task_scope(fix, tests).unwrap().unwrap(),
            ["./cmd", "./pkg"]
        );
    }

    #[test]
    fn a_spec_saved_before_memory_mib_reads_the_default() {
        let mut saved = serde_json::to_value(propose("o/r", &["Cargo.toml".into()], None)).unwrap();
        saved.as_object_mut().unwrap().remove("memory_mib");
        let spec: EnvSpec = serde_json::from_value(saved).expect("old spec");
        assert_eq!(spec.memory_mib, DEFAULT_MEMORY_MIB);
    }

    #[test]
    fn script_applies_patches_then_builds_then_tests() {
        let spec = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let script = eval_script(&spec, &cargo_scope(&["nasiko-compress".into()]));
        let apply = script.find("model.patch").expect("applies model patch");
        let build = script.find("--no-run").expect("builds");
        let test = script.find("--no-fail-fast").expect("tests");
        assert!(apply < build && build < test);
        assert!(script.contains("cargo test -p nasiko-compress --no-fail-fast"));
        assert_eq!(cargo_scope(&[]), vec!["--workspace"]);
    }
}
