//! How to build and test one repository inside the eval container.

use serde::{Deserialize, Serialize};

use crate::diff;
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
    Python,
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Default Python toolchain image when the repo pins none. Debian 13 (trixie), matching
/// [`DEFAULT_RUST_IMAGE`], so C extensions and system tools are available.
pub const DEFAULT_PYTHON_IMAGE: &str = "python:3.12-trixie";

/// Test-file globs for a Rust workspace.
pub const RUST_TEST_PATHS: [&str; 4] = [
    "**/tests/**",
    "**/*_test.rs",
    "**/*_tests.rs",
    "**/tests.rs",
];

/// Test-file globs matching pytest discovery and common Python repository layouts.
pub const PYTHON_TEST_PATHS: [&str; 7] = [
    "**/tests/**",
    "**/test/**",
    "**/test_*.py",
    "**/*_test.py",
    "**/*_tests.py",
    "**/tests.py",
    "**/conftest.py",
];

const PYTHON_METADATA_FILES: [&str; 4] = [
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
];

/// Detects the primary evaluation language from repository root entries.
///
/// Rust (`Cargo.toml`) takes precedence so mixed Rust/Python repositories or Rust workspaces
/// with helper Python scripts stay on Cargo. Bare `.py` files without clear Python project
/// metadata return `None`.
pub fn detect_language(root_files: &[String]) -> Option<Language> {
    if root_files.iter().any(|f| f == "Cargo.toml") {
        return Some(Language::Rust);
    }
    if root_files
        .iter()
        .any(|f| PYTHON_METADATA_FILES.contains(&f.as_str()))
    {
        return Some(Language::Python);
    }
    None
}

/// Proposes a spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain.toml` / `rust-toolchain` (for Rust) or `.python-version` (for Python) when
/// present. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    match detect_language(root_files)? {
        Language::Rust => Some(propose_rust(repo, toolchain)),
        Language::Python => Some(propose_python(repo, root_files, toolchain)),
    }
}

fn propose_rust(repo: &str, toolchain: Option<&str>) -> EnvSpec {
    let image = toolchain
        .and_then(rust_channel)
        .map(|v| format!("rust:{v}-trixie"))
        .unwrap_or_else(|| DEFAULT_RUST_IMAGE.to_string());
    EnvSpec {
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
        test_paths: RUST_TEST_PATHS.iter().map(|&s| s.to_string()).collect(),
        log_parser: LogParserKind::Cargo,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    }
}

fn propose_python(repo: &str, root_files: &[String], toolchain: Option<&str>) -> EnvSpec {
    let image = toolchain
        .and_then(python_version)
        .map(|v| format!("python:{v}-trixie"))
        .unwrap_or_else(|| DEFAULT_PYTHON_IMAGE.to_string());
    EnvSpec {
        repo: repo.to_string(),
        language: Language::Python,
        toolchain_image: image,
        system_packages: Vec::new(),
        setup: python_setup(root_files),
        build_cmd: "pytest --collect-only -q {scope}".into(),
        test_cmd: "pytest -rA {scope}".into(),
        test_paths: PYTHON_TEST_PATHS.iter().map(|&s| s.to_string()).collect(),
        log_parser: LogParserKind::Pytest,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    }
}

fn python_setup(root_files: &[String]) -> Vec<String> {
    let mut cmds = vec!["pip install --no-cache-dir pytest".to_string()];
    if root_files.iter().any(|f| f == "requirements.txt") {
        cmds.push("pip install --no-cache-dir -r requirements.txt".to_string());
    }
    let has_setup_py_or_cfg = root_files
        .iter()
        .any(|f| matches!(f.as_str(), "setup.py" | "setup.cfg"));
    if has_setup_py_or_cfg {
        cmds.push("pip install --no-cache-dir -e .".to_string());
    } else if root_files.iter().any(|f| f == "pyproject.toml") {
        // Some repos keep a pyproject.toml only for tool config ([tool.pytest.*], [tool.ruff]);
        // only run editable install when it actually defines package/build metadata.
        cmds.push(
            "if grep -qE '^[[:space:]]*\\[(project|build-system)\\]' pyproject.toml; then pip install --no-cache-dir -e .; fi"
                .to_string(),
        );
    }
    cmds
}

/// Upper bound on supported official `python:3.<minor>-trixie` Docker image tags (`3.9`..`3.15`).
const MAX_PYTHON_MINOR: u32 = 15;

/// A pinned CPython `major.minor` version from `.python-version`, e.g. `3.11` or `3.12.4` → `3.12`.
///
/// Official Debian Trixie Python images tag `major.minor-trixie` (`3.9` through `3.15`) rather than
/// historical patch versions, so patch digits are normalized to `major.minor` and unsupported or
/// nonexistent minor versions fall back cleanly to [`DEFAULT_PYTHON_IMAGE`].
pub fn python_version(text: &str) -> Option<String> {
    let value = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let mut parts = value.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    let patch_ok = parts
        .next()
        .is_none_or(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        && parts.next().is_none();
    if !patch_ok {
        return None;
    }
    let major_num: u32 = major.parse().ok()?;
    let minor_num: u32 = minor.parse().ok()?;
    (major_num == 3 && (9..=MAX_PYTHON_MINOR).contains(&minor_num))
        .then(|| format!("{major_num}.{minor_num}"))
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

/// Resolves a pytest scope from the task's `test_patch`, returning empty when no runnable test file
/// matches so callers can reject untestable commits instead of running pytest across the whole repo.
///
/// Deleted files, `conftest.py` / `__init__.py` helpers, non-`.py` files, and malformed or
/// shell-unsafe paths are excluded. Explicit Python test filenames (`test_*.py`, `*_test.py`,
/// `*_tests.py`, `tests.py`) take precedence over custom `.py` files inside `tests/` / `test/`.
pub fn python_test_scope(test_patch: &str) -> Result<Vec<String>, diff::DiffError> {
    let files = diff::parse_unified(test_patch)?;
    let candidates: Vec<&str> = files
        .iter()
        .filter(|f| f.new_path.is_some())
        .map(diff::FileDiff::path)
        .filter(|p| is_safe_pytest_path(p) && p.ends_with(".py"))
        .collect();
    let mut scope: Vec<String> = candidates
        .iter()
        .copied()
        .filter(|p| diff::is_python_test_filename(p))
        .map(str::to_string)
        .collect();
    if scope.is_empty() {
        scope = candidates
            .into_iter()
            .filter(|p| diff::in_python_test_dir(p) && !is_python_test_helper(p))
            .map(str::to_string)
            .collect();
    }
    scope.sort();
    scope.dedup();
    Ok(scope)
}

/// Scope for the Python `Setup::Pristine` gate run (where `test.patch` is not applied).
///
/// Filters `scope` down to test files that already existed at the base commit (`old_path.is_some()`)
/// so a commit that adds a brand-new test file does not make pytest exit 4 (`file not found`) in
/// `Pristine`. Returns empty when none of `scope` existed before `test_patch`, avoiding a `.` sweep.
pub fn python_pristine_scope(
    test_patch: &str,
    scope: &[String],
) -> Result<Vec<String>, diff::DiffError> {
    let files = diff::parse_unified(test_patch)?;
    let newly_created: Vec<&str> = files
        .iter()
        .filter(|f| f.old_path.is_none())
        .map(diff::FileDiff::path)
        .collect();
    let existing: Vec<String> = scope
        .iter()
        .filter(|p| !newly_created.contains(&p.as_str()))
        .cloned()
        .collect();
    Ok(existing)
}

/// Grading script for one gate run: for Python's `Pristine` check (where `test.patch` is empty),
/// scopes `spec` to pre-existing tests (or runs `pytest --version` if every test file in `scope`
/// is newly created) so missing new files or unrelated repo directories do not fail collection.
pub fn gate_eval_script(
    spec: &EnvSpec,
    is_pristine: bool,
    test_patch: &str,
    scope: &[String],
    default_script: &str,
) -> Result<String, diff::DiffError> {
    if is_pristine && spec.language == Language::Python {
        let pristine_scope = python_pristine_scope(test_patch, scope)?;
        if pristine_scope.is_empty() {
            Ok("#!/bin/bash\nset -uo pipefail\ncd /testbed\npytest --version\n".to_string())
        } else {
            Ok(eval_script(spec, &pristine_scope))
        }
    } else {
        Ok(default_script.to_string())
    }
}

fn is_python_test_helper(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    matches!(name, "conftest.py" | "__init__.py")
}

fn is_safe_pytest_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('-')
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-".contains(c))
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
/// Exit code returned when the test container is killed by SIGKILL / cgroup OOM.
pub const EXIT_OOM: i32 = 137;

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
        assert_eq!(spec.language, Language::Rust);
        assert_eq!(spec.toolchain_image, "rust:1.92-trixie");
        assert!(propose("o/r", &["package.json".into()], None).is_none());
    }

    #[test]
    fn detects_python_and_preserves_rust_precedence() {
        let py_project = propose(
            "o/r",
            &["pyproject.toml".into()],
            Some("# comment\n3.11.9\n"),
        )
        .expect("py");
        assert_eq!(py_project.language, Language::Python);
        assert_eq!(py_project.log_parser, LogParserKind::Pytest);
        assert_eq!(py_project.toolchain_image, "python:3.11-trixie");
        assert_eq!(py_project.build_cmd, "pytest --collect-only -q {scope}");
        assert_eq!(py_project.test_cmd, "pytest -rA {scope}");
        assert_eq!(py_project.setup[0], "pip install --no-cache-dir pytest");
        assert!(py_project.setup[1].contains("pip install --no-cache-dir -e ."));

        let py_setup = propose("o/r", &["setup.py".into()], Some("2.7.18\n")).expect("setup.py");
        assert_eq!(py_setup.toolchain_image, DEFAULT_PYTHON_IMAGE);
        assert_eq!(
            py_setup.setup,
            vec![
                "pip install --no-cache-dir pytest",
                "pip install --no-cache-dir -e ."
            ]
        );

        let py_cfg = propose("o/r", &["setup.cfg".into()], Some("3.12\n")).expect("setup.cfg");
        assert_eq!(py_cfg.language, Language::Python);
        assert_eq!(py_cfg.toolchain_image, "python:3.12-trixie");
        assert_eq!(
            py_cfg.setup,
            vec![
                "pip install --no-cache-dir pytest",
                "pip install --no-cache-dir -e ."
            ]
        );

        let py_reqs = propose("o/r", &["requirements.txt".into()], None).expect("py reqs");
        assert_eq!(py_reqs.language, Language::Python);
        assert_eq!(py_reqs.toolchain_image, DEFAULT_PYTHON_IMAGE);
        assert_eq!(
            py_reqs.setup,
            vec![
                "pip install --no-cache-dir pytest",
                "pip install --no-cache-dir -r requirements.txt"
            ]
        );

        let rust_only = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        assert_eq!(rust_only.language, Language::Rust);

        let mixed = propose(
            "o/r",
            &[
                "Cargo.toml".into(),
                "pyproject.toml".into(),
                "requirements.txt".into(),
                "helper.py".into(),
            ],
            None,
        )
        .expect("mixed stays rust");
        assert_eq!(mixed.language, Language::Rust);

        assert!(
            propose(
                "o/r",
                &["README.md".into(), "main.py".into(), "test_main.py".into()],
                None
            )
            .is_none()
        );
    }

    #[test]
    fn resolves_python_test_scope_and_falls_back_safely() {
        let single = "diff --git a/tests/test_math.py b/tests/test_math.py\n--- a/tests/test_math.py\n+++ b/tests/test_math.py\n@@ -1 +1 @@\n-assert False\n+assert True\n";
        assert_eq!(
            python_test_scope(single).unwrap(),
            vec!["tests/test_math.py"]
        );
        assert_eq!(
            python_pristine_scope(single, &["tests/test_math.py".into()]).unwrap(),
            vec!["tests/test_math.py"]
        );

        let multi_with_conftest = "\
diff --git a/tests/conftest.py b/tests/conftest.py\n--- a/tests/conftest.py\n+++ b/tests/conftest.py\n@@ -1 +1 @@\n+# cfg\n\
diff --git a/pkg/b_test.py b/pkg/b_test.py\n--- /dev/null\n+++ b/pkg/b_test.py\n@@ -0,0 +1 @@\n+def test_b(): pass\n\
diff --git a/tests/test_a.py b/tests/test_a.py\n--- a/tests/test_a.py\n+++ b/tests/test_a.py\n@@ -1 +1 @@\n+def test_a(): pass\n\
diff --git a/tests/test_a.py b/tests/test_a.py\n--- a/tests/test_a.py\n+++ b/tests/test_a.py\n@@ -2 +2 @@\n+def test_a2(): pass\n";
        let scope = python_test_scope(multi_with_conftest).unwrap();
        assert_eq!(scope, vec!["pkg/b_test.py", "tests/test_a.py"]);
        assert_eq!(
            python_pristine_scope(multi_with_conftest, &scope).unwrap(),
            vec!["tests/test_a.py"]
        );

        let only_new = "diff --git a/tests/test_new.py b/tests/test_new.py\nnew file mode 100644\n--- /dev/null\n+++ b/tests/test_new.py\n@@ -0,0 +1 @@\n+def test_n(): pass\n";
        assert!(
            python_pristine_scope(only_new, &["tests/test_new.py".into()])
                .unwrap()
                .is_empty()
        );

        let deleted_only = "diff --git a/tests/test_old.py b/tests/test_old.py\ndeleted file mode 100644\n--- a/tests/test_old.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-def test_old(): pass\n";
        assert!(python_test_scope(deleted_only).unwrap().is_empty());

        let malformed = "\
diff --git a/-bad.py b/-bad.py\n--- a/-bad.py\n+++ b/-bad.py\n@@ -0,0 +1 @@\n+#\n\
diff --git a/../escape_test.py b/../escape_test.py\n--- a/../escape_test.py\n+++ b/../escape_test.py\n@@ -0,0 +1 @@\n+#\n\
diff --git a/has space/test_a.py b/has space/test_a.py\n--- a/has space/test_a.py\n+++ b/has space/test_a.py\n@@ -0,0 +1 @@\n+#\n\
diff --git a/tests/bad;rm.py b/tests/bad;rm.py\n--- a/tests/bad;rm.py\n+++ b/tests/bad;rm.py\n@@ -0,0 +1 @@\n+#\n";
        assert!(python_test_scope(malformed).unwrap().is_empty());
        assert!(python_test_scope("").unwrap().is_empty());

        let nested_helper = "\
diff --git a/tests/conftest.py b/tests/conftest.py\n--- a/tests/conftest.py\n+++ b/tests/conftest.py\n@@ -1 +1 @@\n+# c\n\
diff --git a/tests/unit/__init__.py b/tests/unit/__init__.py\n--- a/tests/unit/__init__.py\n+++ b/tests/unit/__init__.py\n@@ -1 +1 @@\n+# i\n\
diff --git a/tests/unit/sub/helper.py b/tests/unit/sub/helper.py\n--- a/tests/unit/sub/helper.py\n+++ b/tests/unit/sub/helper.py\n@@ -1 +1 @@\n+def check(): assert True\n";
        assert_eq!(
            python_test_scope(nested_helper).unwrap(),
            vec!["tests/unit/sub/helper.py"]
        );

        let only_helpers = "\
diff --git a/tests/conftest.py b/tests/conftest.py\n--- a/tests/conftest.py\n+++ b/tests/conftest.py\n@@ -1 +1 @@\n+# c\n\
diff --git a/tests/unit/__init__.py b/tests/unit/__init__.py\n--- a/tests/unit/__init__.py\n+++ b/tests/unit/__init__.py\n@@ -1 +1 @@\n+# i\n";
        assert!(python_test_scope(only_helpers).unwrap().is_empty());
    }

    #[test]
    fn parses_and_normalizes_python_versions() {
        assert_eq!(python_version("3.11\n"), Some("3.11".into()));
        assert_eq!(python_version("3.11.9\n"), Some("3.11".into()));
        assert_eq!(python_version("# pin\n  3.12.0  \n"), Some("3.12".into()));
        assert_eq!(python_version("3.9.18\n"), Some("3.9".into()));
        assert_eq!(python_version("3.15\n"), Some("3.15".into()));
        assert_eq!(python_version("3.16\n"), None);
        assert_eq!(python_version("3.99\n"), None);
        assert_eq!(python_version("3.8.18\n"), None);
        assert_eq!(python_version("2.7.18\n"), None);
        assert_eq!(python_version("pypy3.10-7.3.12\n"), None);
        assert_eq!(python_version("3.11.9-rc1\n"), None);
        assert_eq!(python_version("\n# empty\n"), None);

        let fallback = propose("o/r", &["pyproject.toml".into()], Some("3.99\n")).expect("py");
        assert_eq!(fallback.toolchain_image, DEFAULT_PYTHON_IMAGE);
    }

    #[test]
    fn gate_eval_script_scopes_python_pristine_runs() {
        let spec = propose("o/py", &["pyproject.toml".into()], None).expect("python");
        let patch = "diff --git a/tests/test_new.py b/tests/test_new.py\nnew file mode 100644\n--- /dev/null\n+++ b/tests/test_new.py\n@@ -0,0 +1 @@\n+def test_n(): pass\n\
diff --git a/tests/test_old.py b/tests/test_old.py\n--- a/tests/test_old.py\n+++ b/tests/test_old.py\n@@ -1 +1 @@\n+def test_o(): pass\n";
        let scope = python_test_scope(patch).unwrap();
        assert_eq!(scope, vec!["tests/test_new.py", "tests/test_old.py"]);
        let default = eval_script(&spec, &scope);

        let pristine = gate_eval_script(&spec, true, patch, &scope, &default).unwrap();
        assert!(pristine.contains("pytest --collect-only -q tests/test_old.py || exit 12"));
        assert!(!pristine.contains("tests/test_new.py"));

        // When all scoped tests are new, Pristine runs pytest --version instead of sweeping `.`.
        let only_new = "diff --git a/tests/test_new.py b/tests/test_new.py\nnew file mode 100644\n--- /dev/null\n+++ b/tests/test_new.py\n@@ -0,0 +1 @@\n+def test_n(): pass\n";
        let new_scope = python_test_scope(only_new).unwrap();
        let new_default = eval_script(&spec, &new_scope);
        let new_pristine =
            gate_eval_script(&spec, true, only_new, &new_scope, &new_default).unwrap();
        assert!(new_pristine.contains("pytest --version"));
        assert!(!new_pristine.contains("pytest -rA ."));
        assert!(!new_pristine.contains("pytest --collect-only -q ."));

        let before = gate_eval_script(&spec, false, patch, &scope, &default).unwrap();
        assert_eq!(before, default);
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

        let py = propose("o/r", &["pyproject.toml".into()], None).expect("python");
        let py_script = eval_script(&py, &["tests/test_a.py".into()]);
        assert!(py_script.contains("pytest --collect-only -q tests/test_a.py || exit 12"));
        assert!(py_script.contains("pytest -rA tests/test_a.py"));
    }
}
