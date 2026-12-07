//! How to build and test one repository inside the eval container.

use serde::{Deserialize, Serialize};

use crate::testlog::{
    C_TEST_EXIT_MARKER, LogParserKind, PYTEST_JUNIT_PATH, PYTEST_REPORT_BEGIN, PYTEST_REPORT_END,
};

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
    /// The folder holding the project, from the repo root, when it is not the root (a Python
    /// package inside a monorepo). Absent for Rust, so saved Rust specs read and write as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
}

/// The ecosystem a repository is built and tested with. What differs per language lives in
/// [`crate::lang`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    Rust,
    Python,
    Go,
    C,
    Node,
}

pub use crate::lang::rust::{DEFAULT_RUST_IMAGE, rust_channel};

/// Proposes a Rust spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain.toml` / `rust-toolchain` when present. `None` for repos that are not Cargo
/// ones. [`crate::lang::detect`] also recognises Go and Python.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    crate::lang::rust::propose(repo, root_files, toolchain)
}

/// A build container's memory limit unless the spec says otherwise.
pub const DEFAULT_MEMORY_MIB: u32 = 6144;

fn default_memory_mib() -> u32 {
    DEFAULT_MEMORY_MIB
}

/// Fills `{scope}` in a command. Collapses ` {scope}` cleanly when `scope` is empty.
pub fn with_scope(cmd: &str, scope: &[String]) -> String {
    if scope.is_empty() {
        return cmd.replace(" {scope}", "").replace("{scope}", "");
    }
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

/// The Cargo test scope of a task: when its tests are integration tests (`tests/<name>.rs` or
/// `tests/<name>/main.rs`), just those test targets in the packages that own them, whatever
/// packages the fix changes (they build as those tests' dependencies); else the packages its fix
/// and tests change ([`cargo_scope`]). A package's integration tests are each a binary linking
/// the whole package, so building all of them, or every touched package's, for a task that
/// changes one can outgrow the image builder; SWE-bench runs only the tests a task names, too.
/// A shared helper under `tests/` (`tests/common/mod.rs`) widens nothing; a test changed in a
/// package's sources (an inline test module) keeps the package scope, so its unit tests run.
/// `None` when no package owns any of the files: the task's tests would then be the whole
/// workspace's, which proves nothing about the task and can outgrow any builder.
pub fn task_test_scope(files: &[OwnedFile]) -> Option<Vec<String>> {
    let mut packages: Vec<String> = files.iter().map(|f| f.package.clone()).collect();
    packages.sort();
    packages.dedup();
    if packages.is_empty() {
        return None;
    }
    let tests: Vec<&OwnedFile> = files.iter().filter(|f| f.in_tests).collect();
    let all_under_tests = tests
        .iter()
        .all(|f| package_relative(f).is_some_and(|r| r.starts_with("tests/")));
    let mut targets: Vec<(String, String)> = tests
        .iter()
        .filter_map(|f| integration_test_target(f).map(|t| (f.package.clone(), t)))
        .collect();
    if all_under_tests && !targets.is_empty() {
        targets.sort();
        targets.dedup();
        let mut owners: Vec<String> = targets.iter().map(|(p, _)| p.clone()).collect();
        owners.dedup();
        let mut scope = cargo_scope(&owners);
        let mut names: Vec<String> = targets.into_iter().map(|(_, t)| t).collect();
        names.sort();
        names.dedup();
        scope.extend(names.iter().map(|t| format!("--test {t}")));
        return Some(scope);
    }
    Some(cargo_scope(&packages))
}

/// `file`'s path from its package's folder, when it is under it.
fn package_relative(file: &OwnedFile) -> Option<&str> {
    let dir = file
        .manifest
        .strip_suffix("Cargo.toml")?
        .trim_end_matches('/');
    if dir.is_empty() {
        Some(file.path.as_str())
    } else {
        file.path.strip_prefix(dir)?.strip_prefix('/')
    }
}

/// The integration test target `file` is, when it is one: `tests/<name>.rs` or
/// `tests/<name>/main.rs` under its package's folder. A shared helper (`tests/common/mod.rs`)
/// or an inline test module is none.
fn integration_test_target(file: &OwnedFile) -> Option<String> {
    let rest = package_relative(file)?.strip_prefix("tests/")?;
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
/// The build named a test target the code does not have: the old code, run without the task's
/// tests, when those tests are new files. Nothing was tested, which is not a build failure.
pub const EXIT_NO_TESTS: i32 = 13;

/// The grading script run in a fresh container. It applies `/eval/model.patch` (when present),
/// then `/eval/test.patch` over it, so the hidden tests are the ones that run whatever the model
/// did, compiles, and runs the tests. SWE-bench keeps the same script per row as `eval_script`.
/// The tests write to one stream: cargo names each test binary on stderr and the tests report
/// on stdout, and the log reader names a result after the binary last named, which two streams
/// merged out of order get wrong.
pub fn eval_script(spec: &EnvSpec, scope: &[String]) -> String {
    format!(
        "#!/bin/bash\nset -uo pipefail\ncd /testbed\n\
         if [ -s /eval/model.patch ]; then git apply --whitespace=nowarn /eval/model.patch || exit {EXIT_MODEL_PATCH}; fi\n\
         if [ -s /eval/test.patch ]; then git apply --whitespace=nowarn /eval/test.patch || exit {EXIT_TEST_PATCH}; fi\n\
         {build} 2>&1 | tee /tmp/build.log\n\
         if [ \"${{PIPESTATUS[0]}}\" -ne 0 ]; then\n  \
         grep -q 'no test target named' /tmp/build.log && exit {EXIT_NO_TESTS}\n  \
         exit {EXIT_BUILD}\nfi\n\
         {test} 2>&1\n{report}",
        build = with_scope(&spec.build_cmd, scope),
        test = with_scope(&spec.test_cmd, scope),
        report = report_dump(spec.log_parser),
    )
}

/// After a pytest run, its JUnit report printed between markers (see `testlog`), keeping
/// pytest's exit code. After a C run, the tests' exit code, for a suite that prints no result
/// Nothing for Cargo, `go test -json` or Node TAP, whose output is the report.
fn report_dump(parser: LogParserKind) -> String {
    match parser {
        LogParserKind::Cargo | LogParserKind::GoTest | LogParserKind::Node => String::new(),
        LogParserKind::Pytest => format!(
            "status=$?\necho '{PYTEST_REPORT_BEGIN}'\ncat {PYTEST_JUNIT_PATH} 2>/dev/null\n\
             echo\necho '{PYTEST_REPORT_END}'\nexit $status\n"
        ),
        LogParserKind::C => {
            format!("status=$?\necho \"{C_TEST_EXIT_MARKER}$status\"\nexit $status\n")
        }
    }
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
    fn a_fix_across_packages_builds_only_the_named_tests_not_every_touched_package() {
        let server = "oss/server/Cargo.toml";
        let worker = "oss/worker/Cargo.toml";
        let files = [
            owned(
                "oss/config/src/lib.rs",
                "nasiko-config",
                "oss/config/Cargo.toml",
                false,
            ),
            owned("oss/server/src/state.rs", "nasiko-server", server, false),
            owned(
                "oss/server/tests/common/mod.rs",
                "nasiko-server",
                server,
                true,
            ),
            owned(
                "oss/worker/tests/common/mod.rs",
                "nasiko-worker",
                worker,
                true,
            ),
            owned("oss/server/tests/window.rs", "nasiko-server", server, true),
        ];
        assert_eq!(
            task_test_scope(&files).unwrap(),
            ["-p nasiko-server", "--test window"]
        );
        let two = [
            owned("oss/server/tests/a.rs", "nasiko-server", server, true),
            owned("oss/worker/tests/b.rs", "nasiko-worker", worker, true),
        ];
        assert_eq!(
            task_test_scope(&two).unwrap(),
            [
                "-p nasiko-server",
                "-p nasiko-worker",
                "--test a",
                "--test b"
            ]
        );
    }

    #[test]
    fn inline_tests_and_shared_helpers_alone_keep_the_package_scope() {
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
        let mixed = [
            owned("oss/server/tests/a.rs", "nasiko-server", server, true),
            owned("oss/cli/src/b.rs", "nasiko", "oss/cli/Cargo.toml", true),
        ];
        assert_eq!(
            task_test_scope(&mixed).unwrap(),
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
        // One stream, so each result follows the line naming its test binary.
        assert!(script.contains("cargo test -p nasiko-compress --no-fail-fast 2>&1\n"));
        // The old code without the task's tests has no target a new test file names.
        assert!(script.contains(&format!(
            "'no test target named' /tmp/build.log && exit {EXIT_NO_TESTS}"
        )));
        assert!(script.contains(&format!("exit {EXIT_BUILD}")));
        assert_eq!(cargo_scope(&[]), vec!["--workspace"]);
        assert!(
            !script.contains(PYTEST_REPORT_BEGIN),
            "Rust's script is unchanged"
        );
    }

    #[test]
    fn a_pytest_script_prints_its_junit_report_and_keeps_the_test_exit_code() {
        let files = crate::lang::RepoFiles {
            paths: vec!["pyproject.toml".into()],
            texts: [("pyproject.toml".into(), "[project]\nname = \"p\"\n".into())].into(),
        };
        let spec = crate::lang::detect("o/p", &files).expect("python");
        let script = eval_script(&spec, &["tests/test_a.py".into()]);
        let test = script.find("python -m pytest -rA").expect("tests");
        let report = script.find(PYTEST_REPORT_BEGIN).expect("prints the report");
        assert!(test < report);
        assert!(script.contains(&format!("cat {PYTEST_JUNIT_PATH}")));
        assert!(script.trim_end().ends_with("exit $status"), "{script}");
    }
}
