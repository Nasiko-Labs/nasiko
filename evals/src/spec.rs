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

/// Default Go toolchain image when `go.mod` gives no usable version.
pub const DEFAULT_GO_IMAGE: &str = "golang:1";

/// Proposes a spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain(.toml)` (Rust) or `go.mod` (Go) when present. `Cargo.toml` wins over `go.mod`.
/// `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    let has = |name: &str| root_files.iter().any(|f| f == name);
    if !has("Cargo.toml") {
        if !has("go.mod") {
            return None;
        }
        let image = toolchain
            .and_then(go_version)
            .map(|v| format!("golang:{v}"))
            .unwrap_or_else(|| DEFAULT_GO_IMAGE.to_string());
        return Some(EnvSpec {
            repo: repo.to_string(),
            language: Language::Go,
            toolchain_image: image,
            system_packages: vec![],
            setup: vec!["go mod download".into()],
            build_cmd: "go test -count=1 -exec /bin/true {scope}".into(),
            test_cmd: "go test -v -count=1 -timeout {timeout} {scope}".into(),
            test_paths: vec![
                "**/*_test.go".into(),
                "**/testdata/**".into(),
                "**/tests/**".into(),
            ],
            log_parser: LogParserKind::GoTest,
            timeout_secs: 1800,
            memory_mib: DEFAULT_MEMORY_MIB,
            local_path: None,
        });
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

/// The `go` directive of a `go.mod` as `major.minor`, at least 1.21 (older images lack the
/// module toolchain behaviour the harness relies on).
pub fn go_version(go_mod: &str) -> Option<String> {
    // The directive's first token is exactly `go`; any whitespace may follow it.
    let v = go_mod.lines().find_map(|l| {
        let mut tokens = l.split_whitespace();
        (tokens.next() == Some("go")).then(|| tokens.next()).flatten()
    })?;
    let mut parts = v.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    // Pre-release suffixes (`22rc1`) are dropped; a bare major (`go 1`) means minor 0.
    let minor_digits: String = parts
        .next()
        .unwrap_or("0")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let minor: u32 = minor_digits.parse().ok()?;
    Some(format!("{major}.{}", minor.max(21)))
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
    manifests_named_above(path, "Cargo.toml")
}

/// [`manifests_above`] for any manifest file name (`go.mod`).
pub fn manifests_named_above(path: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut dir = std::path::Path::new(path).parent();
    while let Some(d) = dir {
        out.push(if d.as_os_str().is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", d.display())
        });
        dir = d.parent();
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
}

/// A file a task changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// Path of the nearest manifest that owns the file (`"go.mod"` for the Go root module);
    /// `""` for languages without one.
    pub owner: String,
    /// The file is in the test patch, not the fix.
    pub in_tests: bool,
    pub change: ChangeKind,
}

/// Every file of the fix patch then the test patch, with `owner` left empty.
pub fn changed_files(
    fix_patch: &str,
    test_patch: &str,
) -> Result<Vec<ChangedFile>, crate::diff::DiffError> {
    let mut out = Vec::new();
    for (text, in_tests) in [(fix_patch, false), (test_patch, true)] {
        for f in crate::diff::parse_unified(text)? {
            let change = if f.old_path.is_none() {
                ChangeKind::Added
            } else if f.new_path.is_none() {
                ChangeKind::Deleted
            } else {
                ChangeKind::Modified
            };
            out.push(ChangedFile {
                path: f.path().to_string(),
                owner: String::new(),
                in_tests,
                change,
            });
        }
    }
    Ok(out)
}

/// Go test scope: the package directories (`.`, `./pkg/a`) the files belong to, or `./...` when
/// none is a Go package file. `None` when no file is in the root module (nested modules are
/// unsupported).
pub fn go_task_scope(files: &[ChangedFile]) -> Option<Vec<String>> {
    let root: Vec<&ChangedFile> = files.iter().filter(|f| f.owner == "go.mod").collect();
    if root.is_empty() {
        return None;
    }
    if root
        .iter()
        .any(|f| !f.in_tests && f.change != ChangeKind::Modified && f.path.ends_with(".go"))
    {
        return Some(vec!["./...".into()]);
    }
    let mut dirs: Vec<String> = root
        .iter()
        .filter_map(|f| {
            let p = f.path.as_str();
            if p.starts_with("vendor/") {
                return None;
            }
            // A `testdata` folder (leading or inner) wins over the extension: the package is the
            // folder above it, even for `.go` fixtures.
            let dir = if let Some(i) = format!("/{p}").find("/testdata/") {
                &p[..i.saturating_sub(1)]
            } else if p.ends_with(".go") {
                p.rsplit_once('/').map_or("", |(d, _)| d)
            } else {
                return None;
            };
            Some(if dir.is_empty() {
                ".".into()
            } else {
                format!("./{dir}")
            })
        })
        .collect();
    dirs.sort();
    dirs.dedup();
    Some(if dirs.is_empty() {
        vec!["./...".into()]
    } else {
        dirs
    })
}

/// The runnable test command: scope filled in, and `{timeout}` set to 90% of the spec timeout
/// (at least 60s) so Go reports the hung test before the harness kills the run.
pub fn test_command(spec: &EnvSpec, scope: &[String]) -> String {
    let secs = std::cmp::max(60, spec.timeout_secs * 9 / 10);
    with_scope(&spec.test_cmd, scope).replace("{timeout}", &format!("{secs}s"))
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
        test = test_command(spec, scope),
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

    fn mf(path: &str, module: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            owner: module.into(),
            in_tests: false,
            change: ChangeKind::Modified,
        }
    }

    fn fix_diff() -> String {
        use crate::patch::diff_texts;
        diff_texts("a/a.py", Some("x\n"), "y\n") + &diff_texts("a/b.py", None, "z\n")
    }

    fn test_diff() -> String {
        "diff --git a/t/test_old.py b/t/test_old.py\ndeleted file mode 100644\n--- a/t/test_old.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n".into()
    }

    #[test]
    fn changed_files_marks_side_and_kind() {
        let files = changed_files(&fix_diff(), &test_diff()).unwrap();
        let cf = |path: &str, in_tests, change| ChangedFile {
            path: path.into(),
            owner: "".into(),
            in_tests,
            change,
        };
        assert_eq!(
            files,
            vec![
                cf("a/a.py", false, ChangeKind::Modified),
                cf("a/b.py", false, ChangeKind::Added),
                cf("t/test_old.py", true, ChangeKind::Deleted),
            ]
        );
    }

    #[test]
    fn a_go_fix_that_adds_or_removes_a_source_file_tests_the_whole_module() {
        let mut added = mf("pkg/new/n.go", "go.mod");
        added.change = ChangeKind::Added;
        assert_eq!(
            go_task_scope(&[added, mf("a/a.go", "go.mod")]),
            Some(vec!["./...".into()])
        );
    }

    #[test]
    fn adding_a_non_go_file_does_not_widen_the_go_scope() {
        let mut doc = mf("doc.md", "go.mod");
        doc.change = ChangeKind::Added;
        assert_eq!(
            go_task_scope(&[doc, mf("internal/parse/lexer.go", "go.mod")]),
            Some(vec!["./internal/parse".into()])
        );
    }

    #[test]
    fn vendored_go_files_are_not_scoped() {
        assert_eq!(
            go_task_scope(&[mf("vendor/x/y.go", "go.mod"), mf("a/a.go", "go.mod")]),
            Some(vec!["./a".into()])
        );
    }

    #[test]
    fn go_test_timeout_follows_the_spec_timeout() {
        let mut spec = propose("o/r", &["go.mod".into()], None).unwrap();
        let scope = ["./a".to_string()];
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 1620s ./a");
        spec.timeout_secs = 600;
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 540s ./a");
        spec.timeout_secs = 30;
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 60s ./a");
    }

    #[test]
    fn rust_test_command_is_unchanged() {
        let spec = propose("o/r", &["Cargo.toml".into()], None).unwrap();
        let scope = ["-p".to_string(), "x".to_string()];
        assert_eq!(test_command(&spec, &scope), with_scope(&spec.test_cmd, &scope));
    }

    #[test]
    fn proposes_go_for_go_mod_repos() {
        let spec = propose("o/r", &["go.mod".into()], Some("module x\n\ngo 1.22.3\n")).expect("go");
        assert_eq!(spec.language, Language::Go);
        assert_eq!(spec.toolchain_image, "golang:1.22");
        assert_eq!(spec.build_cmd, "go test -count=1 -exec /bin/true {scope}");
        assert_eq!(spec.test_cmd, "go test -v -count=1 -timeout {timeout} {scope}");
        assert_eq!(
            spec.test_paths,
            ["**/*_test.go", "**/testdata/**", "**/tests/**"]
        );
        assert_eq!(spec.log_parser, LogParserKind::GoTest);
        assert_eq!(
            propose("o/r", &["go.mod".into()], None)
                .unwrap()
                .toolchain_image,
            "golang:1"
        );
    }

    #[test]
    fn cargo_wins_when_a_repo_has_both_manifests() {
        let spec = propose("o/r", &["Cargo.toml".into(), "go.mod".into()], None).unwrap();
        assert_eq!(spec.language, Language::Rust);
    }

    #[test]
    fn old_go_directives_are_clamped_to_an_image_that_still_builds() {
        assert_eq!(go_version("module x\ngo 1.13\n").as_deref(), Some("1.21"));
        assert_eq!(
            go_version("module x\ngo 1.23\ntoolchain go1.23.4\n").as_deref(),
            Some("1.23")
        );
        assert_eq!(go_version("module x\n"), None);
    }

    #[test]
    fn go_version_handles_prereleases_major_only_tabs_and_comments() {
        let cases = [
            ("module x\ngo 1.22rc1\n", Some("1.22")),
            ("module x\ngo 1.23beta2\n", Some("1.23")),
            ("module x\ngo 1\n", Some("1.21")),
            ("module x\ngo\t1.24 // min\n", Some("1.24")),
            ("module x\ngo 1.22.3\n", Some("1.22")),
            ("module x\ngo 1.13\n", Some("1.21")),
            ("module x\ntoolchain go1.23.4\n", None),
            ("module x\n// go 1.30\n", None),
        ];
        for (go_mod, expected) in cases {
            assert_eq!(go_version(go_mod).as_deref(), expected, "{go_mod:?}");
        }
    }

    #[test]
    fn go_scope_is_package_directories_with_dot_slash() {
        let files = [
            mf("pkg/a/a.go", "go.mod"),
            mf("pkg/a/a_test.go", "go.mod"),
            mf("main.go", "go.mod"),
        ];
        assert_eq!(
            go_task_scope(&files),
            Some(vec![".".into(), "./pkg/a".into()])
        );
    }

    #[test]
    fn go_testdata_maps_to_its_package_and_non_go_files_are_ignored() {
        let files = [
            mf("pkg/b/testdata/in.json", "go.mod"),
            mf("README.md", "go.mod"),
        ];
        assert_eq!(go_task_scope(&files), Some(vec!["./pkg/b".into()]));
    }

    #[test]
    fn a_go_file_inside_testdata_maps_to_the_package_above_it() {
        assert_eq!(
            go_task_scope(&[mf("pkg/b/testdata/fixture.go", "go.mod")]),
            Some(vec!["./pkg/b".into()])
        );
    }

    #[test]
    fn a_go_task_touching_only_non_go_files_tests_everything() {
        assert_eq!(
            go_task_scope(&[mf("go.mod", "go.mod")]),
            Some(vec!["./...".into()])
        );
    }

    #[test]
    fn files_in_nested_go_modules_are_dropped() {
        assert_eq!(go_task_scope(&[mf("tools/x.go", "tools/go.mod")]), None);
        let mixed = [mf("tools/x.go", "tools/go.mod"), mf("a/a.go", "go.mod")];
        assert_eq!(go_task_scope(&mixed), Some(vec!["./a".into()]));
    }

    #[test]
    fn go_specs_round_trip_as_lowercase() {
        assert_eq!(serde_json::to_string(&Language::Go).unwrap(), "\"go\"");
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
