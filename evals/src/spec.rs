//! How to build and test one repository inside the eval container.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::diff::{FileDiff, TestPathRules};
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
    /// Globs of files that decide how the tests run (runner config, dependency locks, modules
    /// that shadow the runner). A change to one invalidates the task or the entire candidate.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_paths: Vec<String>,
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

/// Root files whose text [`propose`] reads, when the repository has them.
pub const DETECT_FILES: [&str; 4] = [
    "rust-toolchain.toml",
    "rust-toolchain",
    ".python-version",
    "pyproject.toml",
];

/// Python version of the task image when the repository pins none.
pub const DEFAULT_PYTHON: &str = "3.12";

/// Why [`propose`] found no spec for a repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum Unsupported {
    #[error("no Cargo.toml, pyproject.toml or setup.py at the repository root")]
    NoProjectFile,
    #[error("a Python repository needs a tests/ folder at its root")]
    NoTestsDirectory,
    #[error("Python dependencies are not locked: add uv.lock, poetry.lock or requirements*.txt")]
    UnlockedDependencies,
    #[error("pytest testpaths other than tests/ are not supported")]
    UnsupportedTestRoots,
    #[error("pyproject.toml is not valid TOML")]
    UnreadableProjectFile,
    #[error("unsupported requirements filename")]
    UnsupportedRequirementsFile,
    #[error("multiple project roots are unsupported")]
    UnsupportedWorkspace,
    #[error("incompatible or unsupported Python version constraint")]
    UnsupportedPythonVersion,
}

/// Proposes a spec from the files at the repo root. `files` holds the text of the
/// [`DETECT_FILES`] the repo has. Cargo wins when a repo has both a `Cargo.toml` and Python.
pub fn propose(
    repo: &str,
    root_files: &[String],
    files: &BTreeMap<String, String>,
) -> Result<EnvSpec, Unsupported> {
    if !root_files.iter().any(|f| f == "Cargo.toml") {
        return propose_python(repo, root_files, files);
    }
    let toolchain = ["rust-toolchain.toml", "rust-toolchain"]
        .iter()
        .find_map(|name| files.get(*name).map(String::as_str));
    let image = toolchain
        .and_then(rust_channel)
        .map(|v| format!("rust:{v}-trixie"))
        .unwrap_or_else(|| DEFAULT_RUST_IMAGE.to_string());
    Ok(EnvSpec {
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
        protected_paths: Vec::new(),
        log_parser: LogParserKind::Cargo,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

/// Keep root files, the real tests directory and any nested Python manifests.
pub fn python_layout_entry(path: &str, mode: &str) -> bool {
    if path == "tests" {
        return mode == "040000";
    }
    let regular = matches!(mode, "100644" | "100755");
    regular
        && (!path.contains('/') || path.ends_with("/pyproject.toml") || path.ends_with("/setup.py"))
}

pub fn needs_python_tree(root: &[String]) -> bool {
    !root.iter().any(|s| s == "Cargo.toml")
        && root
            .iter()
            .any(|s| s == "pyproject.toml" || s == "setup.py")
}

/// One supported Python shape: a project file and `tests/` at the root, dependencies locked by
/// uv, Poetry or requirements files, and pytest. Everything is installed into the image's own
/// interpreter, so the eval commands need no virtualenv.
fn propose_python(
    repo: &str,
    root_files: &[String],
    files: &BTreeMap<String, String>,
) -> Result<EnvSpec, Unsupported> {
    let has = |name: &str| root_files.iter().any(|f| f == name);
    if !has("pyproject.toml") && !has("setup.py") {
        return Err(Unsupported::NoProjectFile);
    }
    if root_files
        .iter()
        .any(|s| s.ends_with("/pyproject.toml") || s.ends_with("/setup.py"))
    {
        return Err(Unsupported::UnsupportedWorkspace);
    }
    if !has("tests") {
        return Err(Unsupported::NoTestsDirectory);
    }
    let pyproject = files
        .get("pyproject.toml")
        .map(|text| text.parse::<toml_edit::DocumentMut>())
        .transpose()
        .map_err(|_| Unsupported::UnreadableProjectFile)?;
    // shortcut: only pyproject.toml's testpaths is read, not pytest.ini/setup.cfg/tox.ini; read
    // those too if a repo configures pytest there.
    if pyproject.as_ref().is_some_and(|doc| !tests_only(doc)) {
        return Err(Unsupported::UnsupportedTestRoots);
    }
    if pyproject
        .as_ref()
        .and_then(|doc| doc.get("tool")?.get("uv")?.get("workspace"))
        .is_some()
    {
        return Err(Unsupported::UnsupportedWorkspace);
    }
    let mut requirements: Vec<&String> = root_files
        .iter()
        .filter(|f| f.starts_with("requirements") && f.ends_with(".txt"))
        .collect();
    requirements.sort();
    if requirements.iter().any(|name| {
        !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    }) {
        return Err(Unsupported::UnsupportedRequirementsFile);
    }
    let mut setup: Vec<String> = if has("uv.lock") {
        vec![
            "pip install --no-cache-dir uv==0.12.1".into(),
            "UV_PROJECT_ENVIRONMENT=/usr/local uv sync --frozen --all-extras --all-groups".into(),
        ]
    } else if has("poetry.lock") {
        vec![
            "pip install --no-cache-dir poetry==2.2.1".into(),
            "poetry config virtualenvs.create false".into(),
            "poetry install --no-interaction --all-extras".into(),
        ]
    } else if !requirements.is_empty() {
        let mut steps: Vec<String> = requirements
            .iter()
            .map(|f| format!("pip install --no-cache-dir --require-hashes -r {f}"))
            .collect();
        steps.push("pip install --no-cache-dir --no-deps --no-build-isolation -e .".into());
        steps
    } else {
        return Err(Unsupported::UnlockedDependencies);
    };
    // Require the project lock to supply a parser-compatible pytest version.
    setup.push("python -c 'import pytest; assert pytest.version_tuple[0] in (7, 8)'".into());
    Ok(EnvSpec {
        repo: repo.to_string(),
        language: Language::Python,
        toolchain_image: format!(
            "python:{}-slim-trixie",
            python_version(files, pyproject.as_ref())?
        ),
        // Packages without a wheel for the image's platform compile from source.
        system_packages: vec!["build-essential".into()],
        setup,
        // Collecting is Python's compile step: a test module that fails to import is a build
        // failure, as a test that fails to compile is in Rust.
        build_cmd: "python -m pytest --collect-only -q -p no:cacheprovider {scope}".into(),
        test_cmd: "python -m pytest -rA --tb=no -p no:cacheprovider --continue-on-collection-errors {scope}".into(),
        test_paths: vec![
            "tests/**".into(),
            "**/test_*.py".into(),
            "**/*_test.py".into(),
        ],
        protected_paths: python_protected_paths(),
        log_parser: LogParserKind::Pytest,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

fn python_protected_paths() -> Vec<String> {
    [
        "**/conftest.py",
        "pytest.ini",
        "tox.ini",
        "setup.cfg",
        "setup.py",
        "pyproject.toml",
        "uv.lock",
        "poetry.lock",
        "requirements*.txt",
        "**/*.pth",
        "sitecustomize.py",
        "usercustomize.py",
        "pytest.py",
        "_pytest.py",
        "pluggy.py",
        "sitecustomize/**",
        "usercustomize/**",
        ".python-version",
        "pytest/**",
        "_pytest/**",
        "pluggy/**",
    ]
    .map(String::from)
    .to_vec()
}

impl EnvSpec {
    pub fn test_rules(&self) -> TestPathRules {
        TestPathRules::from_globs(&self.test_paths)
    }

    /// Check both sides of a rename, including older Python specs saved before protected_paths.
    pub fn protected_change<'a>(&self, files: &'a [FileDiff]) -> Option<&'a str> {
        let mut patterns = self.protected_paths.clone();
        if self.language == Language::Python {
            patterns.extend(python_protected_paths());
        }
        let rules = TestPathRules::from_globs(&patterns);
        for file in files {
            let paths = [file.old_path.as_deref(), file.new_path.as_deref()];
            if self.language == Language::Python
                && (paths == [None, None]
                    || file
                        .text
                        .lines()
                        .take_while(|l| !l.starts_with("@@"))
                        .any(|l| {
                            l.contains("120000")
                                && (l.starts_with("new file mode ")
                                    || l.starts_with("old mode ")
                                    || l.starts_with("new mode ")
                                    || l.starts_with("deleted file mode ")
                                    || l.starts_with("index "))
                        }))
            {
                return Some(file.path());
            }
            for path in paths.into_iter().flatten() {
                if rules.is_test(path)
                    || (self.language == Language::Python && !portable_repo_path(path))
                {
                    return Some(path);
                }
            }
        }
        None
    }
}

fn portable_repo_path(path: &str) -> bool {
    !path.starts_with('-')
        && path.split('/').all(|part| {
            !matches!(part, "" | "." | ".." | ".git")
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
}

/// The pytest test scope of a task: the test modules its tests add or change (pytest collects
/// `test_*.py` and `*_test.py`), or the whole `tests` folder when they change only helpers
/// such as a `conftest.py`.
pub fn python_test_scope(test_patch: &[FileDiff]) -> Option<Vec<String>> {
    if test_patch.iter().any(|f| {
        [f.old_path.as_deref(), f.new_path.as_deref()]
            .into_iter()
            .flatten()
            .any(|p| !portable_repo_path(p))
    }) {
        return None;
    }
    let mut modules: Vec<String> = test_patch
        .iter()
        .filter_map(|f| f.new_path.as_deref())
        .filter(|p| is_pytest_module(p))
        .map(String::from)
        .collect();
    modules.sort();
    modules.dedup();
    if modules.is_empty() {
        modules.push("tests".into());
    }
    Some(modules)
}

pub(crate) fn is_pytest_module(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    name.ends_with(".py") && (name.starts_with("test_") || name.ends_with("_test.py"))
}

/// Whether pytest's configured `testpaths` (if any) are exactly `tests`.
fn tests_only(pyproject: &toml_edit::DocumentMut) -> bool {
    let Some(paths) = pyproject
        .get("tool")
        .and_then(|t| t.get("pytest"))
        .and_then(|t| t.get("ini_options"))
        .and_then(|t| t.get("testpaths"))
    else {
        return true;
    };
    let roots: Vec<&str> = match (paths.as_str(), paths.as_array()) {
        (Some(one), _) => vec![one],
        (None, Some(many)) => match many.iter().map(|v| v.as_str()).collect::<Option<Vec<_>>>() {
            Some(names) => names,
            None => return false,
        },
        (None, None) => return false,
    };
    roots.iter().map(|r| r.trim_end_matches('/')).eq(["tests"])
}

/// The image's Python: `.python-version`, else `requires-python`'s lower bound when it is newer
/// than [`DEFAULT_PYTHON`], else the default.
fn python_version(
    files: &BTreeMap<String, String>,
    pyproject: Option<&toml_edit::DocumentMut>,
) -> Result<String, Unsupported> {
    let pinned = files
        .get(".python-version")
        .map(|v| python_minor(v.trim()).ok_or(Unsupported::UnsupportedPythonVersion))
        .transpose()?;
    let requirement =
        pyproject.and_then(|doc| doc.get("project")?.get("requires-python")?.as_str());
    let mut candidates: Vec<u32> = (9..=14).collect();
    if let Some(req) = requirement {
        for part in req.split(',').map(str::trim) {
            let (operator, version) = [">=", "<=", "==", "!=", "<", ">"]
                .iter()
                .find_map(|op| part.strip_prefix(op).map(|v| (*op, v.trim())))
                .ok_or(Unsupported::UnsupportedPythonVersion)?;
            if version == "4" && operator == "<" {
                continue;
            }
            let mut pieces = version.split('.');
            if pieces.next() != Some("3") {
                return Err(Unsupported::UnsupportedPythonVersion);
            }
            let value: u32 = pieces
                .next()
                .and_then(|n| n.parse().ok())
                .ok_or(Unsupported::UnsupportedPythonVersion)?;
            if pieces.next().is_some() {
                return Err(Unsupported::UnsupportedPythonVersion);
            }
            candidates.retain(|&m| match operator {
                ">=" => m >= value,
                "<=" => m <= value,
                "<" => m < value,
                ">" => m > value,
                "==" => m == value,
                _ => m != value,
            });
        }
    }
    let chosen = if let Some(minor) = pinned {
        candidates.into_iter().find(|m| *m == minor)
    } else {
        let default = python_minor(DEFAULT_PYTHON).unwrap();
        candidates
            .into_iter()
            .min_by_key(|m| (m.abs_diff(default), *m))
    };
    chosen
        .map(|minor| format!("3.{minor}"))
        .ok_or(Unsupported::UnsupportedPythonVersion)
}

fn python_minor(value: &str) -> Option<u32> {
    let mut parts = value.split('.');
    if parts.next()? != "3" {
        return None;
    }
    let minor: u32 = parts.next()?.parse().ok()?;
    if let Some(patch) = parts.next() {
        patch.parse::<u32>().ok()?;
    }
    ((9..=14).contains(&minor) && parts.next().is_none()).then_some(minor)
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

    fn root(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    fn texts(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn proposes_rust_for_cargo_repos() {
        let toolchain = texts(&[("rust-toolchain.toml", "channel = \"1.92\"")]);
        let spec = propose("o/r", &root(&["Cargo.toml"]), &toolchain).expect("rust");
        assert_eq!(spec.toolchain_image, "rust:1.92-trixie");
        assert_eq!(
            propose("o/r", &root(&["package.json"]), &texts(&[])),
            Err(Unsupported::NoProjectFile)
        );
    }

    #[test]
    fn cargo_wins_over_python_in_a_mixed_repo() {
        let spec = propose(
            "o/r",
            &root(&["Cargo.toml", "pyproject.toml", "tests", "uv.lock"]),
            &texts(&[]),
        )
        .expect("rust");
        assert_eq!(spec.language, Language::Rust);
    }

    #[test]
    fn proposes_pytest_for_each_supported_lock() {
        let uv = propose(
            "o/r",
            &root(&["pyproject.toml", "tests", "uv.lock"]),
            &texts(&[("pyproject.toml", "[project]\nname = \"r\"\n")]),
        )
        .expect("uv");
        assert_eq!(uv.language, Language::Python);
        assert_eq!(uv.log_parser, LogParserKind::Pytest);
        assert_eq!(uv.toolchain_image, "python:3.12-slim-trixie");
        assert!(uv.setup.iter().any(|s| s.contains("uv sync --frozen")));
        assert!(uv.setup.last().unwrap().contains("pytest.version_tuple"));

        let poetry = propose(
            "o/r",
            &root(&["pyproject.toml", "tests", "poetry.lock"]),
            &texts(&[]),
        )
        .expect("poetry");
        assert!(poetry.setup.iter().any(|s| s.starts_with("poetry install")));

        let pip = propose(
            "o/r",
            &root(&["setup.py", "tests", "requirements-dev.txt"]),
            &texts(&[]),
        )
        .expect("requirements");
        assert_eq!(
            &pip.setup[..2],
            [
                "pip install --no-cache-dir --require-hashes -r requirements-dev.txt",
                "pip install --no-cache-dir --no-deps --no-build-isolation -e ."
            ]
        );
    }

    #[test]
    fn python_repos_outside_the_supported_shape_say_why() {
        let reject = |names: &[&str], pyproject: &str| {
            propose(
                "o/r",
                &root(names),
                &texts(&[("pyproject.toml", pyproject)]),
            )
            .unwrap_err()
        };
        assert_eq!(
            reject(&["pyproject.toml", "uv.lock"], ""),
            Unsupported::NoTestsDirectory
        );
        assert_eq!(
            reject(&["pyproject.toml", "tests"], ""),
            Unsupported::UnlockedDependencies
        );
        assert_eq!(
            reject(&["pyproject.toml", "tests", "uv.lock"], "[tool"),
            Unsupported::UnreadableProjectFile
        );
        let two_roots = "[tool.pytest.ini_options]\ntestpaths = [\"tests\", \"docs\"]\n";
        assert_eq!(
            reject(&["pyproject.toml", "tests", "uv.lock"], two_roots),
            Unsupported::UnsupportedTestRoots
        );
        let one_root = "[tool.pytest.ini_options]\ntestpaths = \"tests/\"\n";
        assert!(
            propose(
                "o/r",
                &root(&["pyproject.toml", "tests", "uv.lock"]),
                &texts(&[("pyproject.toml", one_root)])
            )
            .is_ok()
        );
    }

    #[test]
    fn python_tree_checks_directory_modes_and_nested_projects() {
        assert!(python_layout_entry("tests", "040000"));
        assert!(!python_layout_entry("tests", "100644"));
        assert!(!python_layout_entry("tests", "120000"));
        assert!(python_layout_entry("packages/app/setup.py", "100644"));
        assert!(!python_layout_entry("src/math.py", "100644"));
        assert_eq!(
            propose(
                "o/r",
                &root(&["setup.py", "tests", "uv.lock", "libs/sub/pyproject.toml"]),
                &texts(&[])
            ),
            Err(Unsupported::UnsupportedWorkspace)
        );
        let rust = propose("o/r", &root(&["Cargo.toml"]), &texts(&[])).unwrap();
        assert!(
            !serde_json::to_value(rust)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("protected_paths")
        );
    }

    #[test]
    fn python_version_comes_from_the_pin_then_a_newer_floor() {
        let names = root(&["pyproject.toml", "tests", "uv.lock"]);
        let image = |files: &[(&str, &str)]| {
            propose("o/r", &names, &texts(files))
                .expect("python")
                .toolchain_image
        };
        assert_eq!(
            image(&[(".python-version", "3.11.9\n")]),
            "python:3.11-slim-trixie"
        );
        let newer = "[project]\nrequires-python = \">=3.13\"\n";
        assert_eq!(
            image(&[("pyproject.toml", newer)]),
            "python:3.13-slim-trixie"
        );
        let older = "[project]\nrequires-python = \">=3.9, <4\"\n";
        assert_eq!(
            image(&[("pyproject.toml", older)]),
            "python:3.12-slim-trixie"
        );
        let narrow = "[project]\nrequires-python = '>=3.9,<3.12'\n";
        assert_eq!(
            image(&[("pyproject.toml", narrow)]),
            "python:3.11-slim-trixie"
        );
        assert_eq!(
            propose("o/r", &names, &texts(&[(".python-version", "pypy3.10")])),
            Err(Unsupported::UnsupportedPythonVersion)
        );
        assert_eq!(
            propose(
                "o/r",
                &names,
                &texts(&[(".python-version", "3.12"), ("pyproject.toml", narrow)])
            ),
            Err(Unsupported::UnsupportedPythonVersion)
        );
        assert_eq!(
            propose(
                "o/r",
                &root(&["setup.py", "tests", "requirements extras.txt"]),
                &texts(&[])
            ),
            Err(Unsupported::UnsupportedRequirementsFile)
        );
    }

    fn file(new_path: Option<&str>) -> FileDiff {
        FileDiff {
            old_path: Some("x".into()),
            new_path: new_path.map(String::from),
            text: String::new(),
            added: Vec::new(),
        }
    }

    #[test]
    fn python_scope_names_the_changed_test_modules_only() {
        let patch = [
            file(Some("tests/test_b.py")),
            file(Some("tests/unit/dates_test.py")),
            file(Some("tests/conftest.py")),
            file(Some("tests/test_b.py")),
            file(None),
        ];
        assert_eq!(
            python_test_scope(&patch).unwrap(),
            ["tests/test_b.py", "tests/unit/dates_test.py"]
        );
        assert_eq!(
            python_test_scope(&[file(Some("tests/conftest.py"))]).unwrap(),
            ["tests"]
        );
    }

    #[test]
    fn python_runner_files_are_protected_and_ungraded() {
        let spec = propose(
            "o/r",
            &root(&["pyproject.toml", "tests", "uv.lock"]),
            &texts(&[]),
        )
        .unwrap();
        for path in [
            "conftest.py",
            "src/pkg/conftest.py",
            "pyproject.toml",
            "requirements-dev.txt",
            "sitecustomize.py",
            "pytest/__init__.py",
            "src/x.pth",
        ] {
            assert_eq!(
                spec.protected_change(&[file(Some(path))]),
                Some(path),
                "{path}"
            );
            let mut moved = file(Some("src/moved.py"));
            moved.old_path = Some(path.to_string());
            assert_eq!(spec.protected_change(&[moved]), Some(path));
        }
        assert_eq!(
            spec.protected_change(&[file(Some("src/pkg/dates.py"))]),
            None
        );
        assert_eq!(python_test_scope(&[file(Some("tests/test name.py"))]), None);
        let rust = propose("o/r", &root(&["Cargo.toml"]), &texts(&[])).unwrap();
        assert_eq!(rust.protected_change(&[file(Some("Cargo.toml"))]), None);
    }

    #[test]
    fn a_spec_saved_before_memory_mib_reads_the_default() {
        let spec = propose("o/r", &root(&["Cargo.toml"]), &texts(&[])).unwrap();
        let mut saved = serde_json::to_value(spec).unwrap();
        saved.as_object_mut().unwrap().remove("memory_mib");
        let spec: EnvSpec = serde_json::from_value(saved).expect("old spec");
        assert_eq!(spec.memory_mib, DEFAULT_MEMORY_MIB);
    }

    #[test]
    fn script_applies_patches_then_builds_then_tests() {
        let spec = propose("o/r", &root(&["Cargo.toml"]), &texts(&[])).expect("rust");
        let script = eval_script(&spec, &cargo_scope(&["nasiko-compress".into()]));
        let apply = script.find("model.patch").expect("applies model patch");
        let build = script.find("--no-run").expect("builds");
        let test = script.find("--no-fail-fast").expect("tests");
        assert!(apply < build && build < test);
        assert!(script.contains("cargo test -p nasiko-compress --no-fail-fast"));
        assert_eq!(cargo_scope(&[]), vec!["--workspace"]);
    }
}
