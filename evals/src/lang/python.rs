//! Python projects: finding one (also in a monorepo's subfolder), the Python it needs, how its
//! package and test dependencies are installed, and the pytest commands the gate and the grader
//! run.

use regex::Regex;
use toml_edit::DocumentMut;

use crate::diff::{self, DiffError, SplitPatch};
use crate::lang::RepoFiles;
use crate::spec::{DEFAULT_MEMORY_MIB, EnvSpec, Language};
use crate::testlog::LogParserKind;

/// Globs of a Python project's test files. `conftest.py` and everything under `tests/` count, so
/// fixtures and data a commit adds for its tests stay hidden with them. `testing/` does not:
/// it is library code in projects such as numpy.
pub const TEST_GLOBS: [&str; 5] = [
    "**/test_*.py",
    "**/*_test.py",
    "**/conftest.py",
    "**/tests/**",
    "**/test/**",
];

/// Files that make a folder a Python project, at the root or in a subfolder.
const PACKAGE_FILES: [&str; 3] = ["pyproject.toml", "setup.py", "setup.cfg"];
/// Files that make the repo root a Python project but are too weak a sign in a subfolder.
const ROOT_MARKERS: [&str; 2] = ["tox.ini", "pytest.ini"];
/// The project files whose text detection reads, from the project folder.
const METADATA_FILES: [&str; 5] = [
    "pyproject.toml",
    "setup.cfg",
    "setup.py",
    "tox.ini",
    ".python-version",
];
/// Requirement files installed when present, from the project folder, in this order.
const REQUIREMENT_FILES: [&str; 9] = [
    "requirements.txt",
    "requirements-dev.txt",
    "requirements-test.txt",
    "requirements-tests.txt",
    "dev-requirements.txt",
    "test-requirements.txt",
    "requirements/dev.txt",
    "requirements/test.txt",
    "requirements/tests.txt",
];
/// Extras that hold a package's test dependencies, the first one declared wins.
const TEST_EXTRAS: [&str; 4] = ["test", "tests", "testing", "dev"];
/// Folders whose Python files belong to someone else's project.
const VENDORED_DIRS: [&str; 6] = [
    "node_modules",
    "venv",
    "env",
    "vendor",
    "third_party",
    "site-packages",
];

/// Python used when nothing pins one, or nothing the project allows is in the list below.
const DEFAULT_VERSION: Minor = (3, 12);
/// Versions tried against `requires-python`, most preferred first: the default, then newer
/// ones (still supported), then older ones.
const PREFERRED_VERSIONS: [Minor; 6] = [(3, 12), (3, 13), (3, 11), (3, 10), (3, 9), (3, 14)];

const BOOTSTRAP: &str = "python -m pip install --no-cache-dir uv";
const INSTALL: &str = "uv pip install --system";
/// The runner and its per-test timeout plugin, whatever the project declares.
const RUNNER_PACKAGES: &str = "pytest pytest-timeout";
/// The task repository is one fresh commit with no tags, so a version read from git would fail.
const SCM_VERSION_ENV: &str = "SETUPTOOLS_SCM_PRETEND_VERSION=0.0.0 ";

/// Python has no compile step worth the name. An import error in a test module is a failure of
/// its tests, not of the build: new tests that cannot import the old code are exactly the ones
/// that fail before the fix. So "building" checks only that the test files exist (on the old
/// code, a test file the commit adds does not, and that run cannot tell what passed before) and
/// that pytest runs.
const BUILD_CMD: &str = "ls {scope} > /dev/null && python -m pytest --version";
/// The JUnit report (`xunit1`, whose test cases carry their file) is what the parser reads;
/// `-rA` prints one line per test as a fallback. Random order and silent reruns are switched
/// off so the gate sees flaky tests; one module that fails to import does not stop the rest;
/// `--maxfail` overrides a repo's `-x`; a hanging test fails alone instead of losing the report.
/// The report's path is `testlog::PYTEST_JUNIT_PATH`.
const TEST_CMD: &str = "python -m pytest -rA --tb=no -p no:cacheprovider -p no:randomly \
                        -p no:rerunfailures --continue-on-collection-errors --maxfail=1000000 \
                        --timeout=300 -o junit_family=xunit1 \
                        --junitxml=/tmp/nasiko-pytest.xml {scope}";
const RUN_TIMEOUT_SECS: u64 = 1800;

/// The Python spec for a repository, or `None` when it holds no Python project (or one that
/// needs a Rust toolchain too, built with maturin).
pub fn detect(repo: &str, files: &RepoFiles) -> Option<EnvSpec> {
    let dir = project_dir(&files.paths)?;
    let project = Project::read(files, &dir);
    if project.needs_rust() {
        return None;
    }
    let version = python_version(
        project.requires_python().as_deref(),
        project.text(".python-version"),
    );
    Some(EnvSpec {
        repo: repo.to_string(),
        language: Language::Python,
        toolchain_image: format!("python:{version}-trixie"),
        system_packages: Vec::new(),
        setup: install_steps(&project),
        test_cmd: TEST_CMD.to_string(),
        build_cmd: BUILD_CMD.to_string(),
        test_paths: TEST_GLOBS.iter().map(|g| g.to_string()).collect(),
        log_parser: LogParserKind::Pytest,
        timeout_secs: RUN_TIMEOUT_SECS,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
        project_dir: (!dir.is_empty()).then_some(dir),
    })
}

/// Whether a commit's test changes include a real test: a test module (`test_*.py`,
/// `*_test.py`) it adds or changes. `conftest.py`, helpers and data alone cannot hold a test that
/// fails before the fix, and a deleted test module cannot either.
pub fn has_tests(split: &SplitPatch) -> bool {
    split
        .test
        .iter()
        .filter_map(|f| f.new_path.as_deref())
        .any(is_test_module)
}

/// The tests the gate and the grader run: the test modules the hidden test patch adds or changes
/// (deleted ones are gone), sorted. `None` when it touches none, only `conftest.py` or data.
pub fn test_scope(test_patch: &str) -> Result<Option<Vec<String>>, DiffError> {
    let mut modules: Vec<String> = diff::parse_unified(test_patch)?
        .into_iter()
        .filter_map(|f| f.new_path)
        .filter(|p| is_test_module(p))
        .collect();
    modules.sort();
    modules.dedup();
    Ok((!modules.is_empty()).then_some(modules))
}

/// Files that change how pytest finds, runs or judges tests, or that Python runs at start-up:
/// configuration (`pytest.ini`, `tox.ini`, `setup.cfg`, `pyproject.toml`), `sitecustomize.py`,
/// `usercustomize.py` and `.pth` files, plus bytecode and pytest's cache. A model's edits to
/// them are not graded, so it cannot add a plugin that rewrites outcomes or deselect the hidden
/// tests. Dependency edits in them would be inert anyway: grading neither reinstalls nor has
/// network.
pub fn configures_tests(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let generated = path
        .split('/')
        .any(|part| part == "__pycache__" || part == ".pytest_cache");
    TEST_CONFIG_FILES.contains(&name)
        || name.ends_with(".pth")
        || name.ends_with(".pyc")
        || generated
}

const TEST_CONFIG_FILES: [&str; 6] = [
    "pytest.ini",
    "tox.ini",
    "setup.cfg",
    "pyproject.toml",
    "sitecustomize.py",
    "usercustomize.py",
];

/// A file pytest collects tests from by default: `test_*.py` or `*_test.py`.
pub fn is_test_module(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    let Some(stem) = name.strip_suffix(".py") else {
        return false;
    };
    stem.strip_prefix("test_")
        .is_some_and(|rest| !rest.is_empty())
        || stem
            .strip_suffix("_test")
            .is_some_and(|rest| !rest.is_empty())
}

/// The project files among `paths` whose text [`detect`] reads.
pub fn files_to_read(paths: &[String]) -> Vec<String> {
    let Some(dir) = project_dir(paths) else {
        return Vec::new();
    };
    METADATA_FILES
        .iter()
        .map(|f| in_dir(&dir, f))
        .filter(|p| paths.contains(p))
        .collect()
}

/// The folder holding the project: the root (`""`) when it has a project file, a requirements
/// file, `tox.ini` or `pytest.ini`; else the shallowest subfolder with a package file, ties
/// broken by name. Vendored and hidden folders are skipped.
fn project_dir(paths: &[String]) -> Option<String> {
    if paths.iter().any(|p| is_root_marker(p)) {
        return Some(String::new());
    }
    paths
        .iter()
        .filter_map(|p| p.rsplit_once('/'))
        .filter(|(dir, file)| PACKAGE_FILES.contains(file) && !dir.split('/').any(is_vendored))
        .map(|(dir, _)| dir)
        .min_by_key(|dir| (dir.split('/').count(), *dir))
        .map(str::to_string)
}

/// Whether `paths` hold a Python marker at the repository root.
pub(crate) fn is_root_project(paths: &[String]) -> bool {
    paths.iter().any(|p| is_root_marker(p))
}

fn is_root_marker(path: &str) -> bool {
    !path.contains('/')
        && (PACKAGE_FILES.contains(&path)
            || ROOT_MARKERS.contains(&path)
            || (path.starts_with("requirements") && path.ends_with(".txt")))
}

fn is_vendored(folder: &str) -> bool {
    folder.starts_with('.') || VENDORED_DIRS.contains(&folder)
}

fn in_dir(dir: &str, file: &str) -> String {
    if dir.is_empty() {
        file.to_string()
    } else {
        format!("{dir}/{file}")
    }
}

/// The commands that install the project and its test dependencies, run with network while the
/// task image is built.
fn install_steps(project: &Project) -> Vec<String> {
    let mut steps = vec![BOOTSTRAP.to_string()];
    if project.is_package() {
        let scm = if project.uses_scm() {
            SCM_VERSION_ENV
        } else {
            ""
        };
        steps.push(format!(
            "{scm}{INSTALL} -e \"{}\"",
            project.editable_target()
        ));
    }
    let requirements = project.requirement_args();
    if !requirements.is_empty() {
        steps.push(format!("{INSTALL} {}", requirements.join(" ")));
    }
    steps.push(format!("{INSTALL} {RUNNER_PACKAGES}"));
    steps
}

/// One Python project's files, read for detection.
struct Project<'a> {
    files: &'a RepoFiles,
    dir: &'a str,
    pyproject: Option<DocumentMut>,
}

impl<'a> Project<'a> {
    fn read(files: &'a RepoFiles, dir: &'a str) -> Self {
        let pyproject = files
            .text(&in_dir(dir, "pyproject.toml"))
            .and_then(|t| t.parse().ok());
        Self {
            files,
            dir,
            pyproject,
        }
    }

    fn has(&self, file: &str) -> bool {
        self.files.has(&in_dir(self.dir, file))
    }

    fn text(&self, file: &str) -> Option<&'a str> {
        self.files.text(&in_dir(self.dir, file))
    }

    /// Whether the folder is an installable package, not just tool settings next to an app: a
    /// pyproject declaring `[project]` or `[build-system]`, a `setup.py`, or a `setup.cfg` with
    /// package metadata. A file whose text was not fetched counts as a package.
    fn is_package(&self) -> bool {
        let pyproject = match &self.pyproject {
            Some(doc) => doc.get("project").is_some() || doc.get("build-system").is_some(),
            None => self.has("pyproject.toml"),
        };
        let setup_cfg = self.text("setup.cfg").map_or(self.has("setup.cfg"), |t| {
            t.contains("[metadata]") || t.contains("[options]")
        });
        pyproject || setup_cfg || self.has("setup.py")
    }

    fn needs_rust(&self) -> bool {
        let backend = self
            .pyproject
            .as_ref()
            .and_then(|d| str_at(d, &["build-system", "build-backend"]))
            .unwrap_or_default();
        backend.contains("maturin") || self.build_requires().iter().any(|r| r.contains("maturin"))
    }

    fn uses_scm(&self) -> bool {
        let scm_backend = self.build_requires().iter().any(|r| {
            ["setuptools_scm", "setuptools-scm", "hatch-vcs"]
                .iter()
                .any(|name| r.contains(name))
        });
        let scm_table = self
            .pyproject
            .as_ref()
            .and_then(|d| d.get("tool"))
            .and_then(|t| t.get("setuptools_scm"))
            .is_some();
        let scm_setup_py = self
            .text("setup.py")
            .is_some_and(|t| t.contains("use_scm_version"));
        scm_backend || scm_table || scm_setup_py
    }

    fn build_requires(&self) -> Vec<String> {
        self.pyproject
            .as_ref()
            .and_then(|d| d.get("build-system")?.get("requires")?.as_array().cloned())
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The Python versions the project allows, as written: pyproject (PEP 621, then Poetry),
    /// then `setup.cfg`, then `setup.py`.
    fn requires_python(&self) -> Option<String> {
        let doc = self.pyproject.as_ref();
        doc.and_then(|d| str_at(d, &["project", "requires-python"]))
            .or_else(|| doc.and_then(|d| str_at(d, &["tool", "poetry", "dependencies", "python"])))
            .or_else(|| {
                self.text("setup.cfg")
                    .and_then(|t| ini_value(t, "options", "python_requires"))
            })
            .or_else(|| self.text("setup.py").and_then(setup_py_python_requires))
    }

    /// `.`, or `./<dir>`, with the test extra when the package declares one.
    fn editable_target(&self) -> String {
        let base = if self.dir.is_empty() {
            ".".to_string()
        } else {
            format!("./{}", self.dir)
        };
        match self.test_extra() {
            Some(extra) => format!("{base}[{extra}]"),
            None => base,
        }
    }

    fn test_extra(&self) -> Option<&'static str> {
        let declared = self.declared_extras();
        TEST_EXTRAS
            .into_iter()
            .find(|e| declared.iter().any(|d| d == e))
    }

    fn declared_extras(&self) -> Vec<String> {
        let mut extras: Vec<String> = self
            .pyproject
            .as_ref()
            .and_then(|d| {
                d.get("project")?
                    .get("optional-dependencies")?
                    .as_table_like()
            })
            .map(|t| t.iter().map(|(k, _)| k.to_string()).collect())
            .unwrap_or_default();
        if let Some(cfg) = self.text("setup.cfg") {
            extras.extend(
                ini_section(cfg, "options.extras_require")
                    .into_iter()
                    .map(|(k, _)| k),
            );
        }
        if let Some(py) = self
            .text("setup.py")
            .filter(|t| t.contains("extras_require"))
        {
            extras.extend(
                TEST_EXTRAS
                    .iter()
                    .filter(|e| has_dict_key(py, e))
                    .map(|e| e.to_string()),
            );
        }
        extras
    }

    /// `-r <file>` for each requirement file present, then `tox.ini`'s `[testenv] deps`, each
    /// package single-quoted for the shell (a `>=` would otherwise redirect).
    fn requirement_args(&self) -> Vec<String> {
        let mut args: Vec<String> = REQUIREMENT_FILES
            .iter()
            .filter(|f| self.has(f))
            .map(|f| format!("-r {}", in_dir(self.dir, f)))
            .collect();
        for dep in self.text("tox.ini").map(tox_deps).unwrap_or_default() {
            let arg = match dep {
                ToxDep::File(file) => format!("-r {}", in_dir(self.dir, &file)),
                ToxDep::Package(package) => format!("'{package}'"),
            };
            if !args.contains(&arg) {
                args.push(arg);
            }
        }
        args
    }
}

/// The string at `keys` in a TOML document.
fn str_at(doc: &DocumentMut, keys: &[&str]) -> Option<String> {
    let (first, rest) = keys.split_first()?;
    let mut item = doc.get(first)?;
    for key in rest {
        item = item.get(key)?;
    }
    item.as_str().map(str::to_string)
}

fn setup_py_python_requires(setup_py: &str) -> Option<String> {
    let re = Regex::new(r#"python_requires\s*=\s*['"]([^'"]+)['"]"#).expect("valid regex");
    re.captures(setup_py).map(|c| c[1].to_string())
}

/// Whether a `setup.py` has `'key':` or `"key":`, as in `extras_require={'test': [...]}`.
fn has_dict_key(setup_py: &str, key: &str) -> bool {
    let re = Regex::new(&format!(r#"['"]{}['"]\s*:"#, regex::escape(key))).expect("valid regex");
    re.is_match(setup_py)
}

/// One line of `tox.ini`'s `[testenv] deps`.
enum ToxDep {
    File(String),
    Package(String),
}

/// `[testenv] deps`: `-r<file>` lines and plain requirements. Lines with tox substitutions
/// (`{…}`), other options, or quotes are left out, since they cannot be passed on as they are.
fn tox_deps(tox: &str) -> Vec<ToxDep> {
    let Some(deps) = ini_value(tox, "testenv", "deps") else {
        return Vec::new();
    };
    deps.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.contains(['{', '\'']))
        .filter_map(|line| match line.strip_prefix("-r") {
            Some(file) => Some(ToxDep::File(file.trim().to_string())),
            None => (!line.starts_with('-')).then(|| ToxDep::Package(line.to_string())),
        })
        .collect()
}

/// `(key, value)` pairs of `[section]` in an INI file; indented lines continue the value.
fn ini_section(text: &str, section: &str) -> Vec<(String, String)> {
    let header = format!("[{section}]");
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut inside = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            inside = trimmed == header;
        } else if !inside || trimmed.is_empty() || trimmed.starts_with(['#', ';']) {
            continue;
        } else if line.starts_with([' ', '\t']) {
            if let Some((_, value)) = pairs.last_mut() {
                value.push('\n');
                value.push_str(trimmed);
            }
        } else if let Some((key, value)) = trimmed.split_once('=') {
            pairs.push((key.trim().to_string(), value.trim().to_string()));
        }
    }
    pairs
}

fn ini_value(text: &str, section: &str, key: &str) -> Option<String> {
    ini_section(text, section)
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
}

/// A Python release line, `(major, minor)`.
type Minor = (u32, u32);

/// The image's Python: the `.python-version` pin, else the first of [`PREFERRED_VERSIONS`] that
/// `requires` allows, else [`DEFAULT_VERSION`]. A person can still override it in the spec.
fn python_version(requires: Option<&str>, pin: Option<&str>) -> String {
    let chosen = pin
        .and_then(pinned_minor)
        .or_else(|| {
            PREFERRED_VERSIONS
                .into_iter()
                .find(|v| allows(requires.unwrap_or_default(), *v))
        })
        .unwrap_or(DEFAULT_VERSION);
    format!("{}.{}", chosen.0, chosen.1)
}

fn pinned_minor(pin: &str) -> Option<Minor> {
    let version = Version::parse(pin.lines().next()?)?;
    Some((version.major, version.minor?))
}

/// Whether every comma-separated clause of a version specifier allows `version`. Clauses with
/// an unknown operator are ignored rather than guessed at.
fn allows(specifier: &str, version: Minor) -> bool {
    specifier
        .split(',')
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .all(|c| clause_allows(c, version))
}

/// PEP 440 operators plus Poetry's caret; longer ones first so `>=` is not read as `>`.
const OPERATORS: [&str; 8] = ["~=", "==", "!=", ">=", "<=", ">", "<", "^"];

/// One clause, judged at release-line granularity: `>3.10.1` allows 3.10, `<3.11.2` allows 3.11.
fn clause_allows(clause: &str, version: Minor) -> bool {
    let Some(op) = OPERATORS.iter().find(|op| clause.starts_with(**op)) else {
        return true;
    };
    let Some(bound) = Version::parse(&clause[op.len()..]) else {
        return true;
    };
    let line = (bound.major, bound.minor.unwrap_or(0));
    match *op {
        ">=" => version >= line,
        ">" if bound.patch.is_some() => version >= line,
        ">" => version > line,
        "<=" => version <= line,
        "<" if bound.patch.is_some_and(|p| p > 0) => version <= line,
        "<" => version < line,
        "==" if bound.minor.is_none() => version.0 == bound.major,
        "==" => version == line,
        "!=" => bound.patch.is_some() || version != line,
        "~=" if bound.patch.is_some() => version == line,
        // `~=3.10` and `^3.10`: this release line or a later one of the same major.
        _ => version >= line && version.0 == bound.major,
    }
}

/// `3`, `3.11`, `3.11.4` or `3.11.*`.
struct Version {
    major: u32,
    minor: Option<u32>,
    patch: Option<u32>,
}

impl Version {
    fn parse(text: &str) -> Option<Self> {
        let mut parts = text.trim().trim_end_matches(".*").split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next().map(str::parse).transpose().ok()?;
        let patch = parts.next().and_then(|p| p.parse().ok());
        Some(Self {
            major,
            minor,
            patch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo(paths: &[&str], texts: &[(&str, &str)]) -> RepoFiles {
        RepoFiles {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            texts: texts
                .iter()
                .map(|(p, t)| (p.to_string(), t.to_string()))
                .collect(),
        }
    }

    const PYPROJECT_PYTEST: &str = r#"[build-system]
requires = ["setuptools>=61"]
build-backend = "setuptools.build_meta"

[project]
name = "pkg"
requires-python = ">=3.9"

[project.optional-dependencies]
test = ["pytest>=7", "hypothesis"]

[tool.pytest.ini_options]
addopts = "-ra"
"#;

    #[test]
    fn a_pyproject_package_with_pytest_installs_its_test_extra() {
        let files = repo(
            &["pyproject.toml", "src/pkg/__init__.py", "tests/test_a.py"],
            &[("pyproject.toml", PYPROJECT_PYTEST)],
        );
        let spec = detect("o/pkg", &files).expect("python");
        assert_eq!(spec.language, Language::Python);
        assert_eq!(spec.toolchain_image, "python:3.12-trixie");
        assert_eq!(spec.project_dir, None);
        assert_eq!(
            spec.setup,
            [
                "python -m pip install --no-cache-dir uv",
                "uv pip install --system -e \".[test]\"",
                "uv pip install --system pytest pytest-timeout",
            ]
        );
        assert!(spec.build_cmd.contains("ls {scope}"));
        assert!(spec.build_cmd.contains("python -m pytest --version"));
        let junit = format!("--junitxml={}", crate::testlog::PYTEST_JUNIT_PATH);
        for flag in [
            "-rA",
            "--continue-on-collection-errors",
            "-p no:randomly",
            "-p no:rerunfailures",
            "--timeout=",
            "-o junit_family=xunit1",
            junit.as_str(),
        ] {
            assert!(spec.test_cmd.contains(flag), "{flag}: {}", spec.test_cmd);
        }
        assert!(spec.test_cmd.ends_with("{scope}"));
        assert_eq!(spec.log_parser, LogParserKind::Pytest);
        assert!(spec.test_paths.contains(&"**/test_*.py".to_string()));
    }

    #[test]
    fn setup_py_with_requirements_dev_installs_both_and_honours_python_requires() {
        let files = repo(
            &[
                "setup.py",
                "requirements-dev.txt",
                "pkg/__init__.py",
                "tests/test_x.py",
            ],
            &[(
                "setup.py",
                "from setuptools import setup\nsetup(name='pkg', python_requires='>=3.8, <3.11')\n",
            )],
        );
        let spec = detect("o/pkg", &files).expect("python");
        assert_eq!(spec.toolchain_image, "python:3.10-trixie");
        assert_eq!(
            spec.setup,
            [
                "python -m pip install --no-cache-dir uv",
                "uv pip install --system -e \".\"",
                "uv pip install --system -r requirements-dev.txt",
                "uv pip install --system pytest pytest-timeout",
            ]
        );
    }

    #[test]
    fn a_tox_only_project_installs_the_testenv_deps_quoted() {
        let tox = "[tox]\nenvlist = py311\n\n[testenv]\ndeps =\n    pytest\n    requests>=2\n    -rrequirements.txt\n    {[base]deps}\ncommands = pytest\n";
        let files = repo(
            &["tox.ini", "requirements.txt", "mod.py", "test_mod.py"],
            &[("tox.ini", tox)],
        );
        let spec = detect("o/mod", &files).expect("python");
        assert_eq!(spec.toolchain_image, "python:3.12-trixie");
        assert_eq!(
            spec.setup,
            [
                "python -m pip install --no-cache-dir uv",
                "uv pip install --system -r requirements.txt 'pytest' 'requests>=2'",
                "uv pip install --system pytest pytest-timeout",
            ]
        );
    }

    #[test]
    fn a_monorepo_with_a_python_subfolder_installs_from_that_folder() {
        let pyproject = "[project]\nname = \"api\"\nrequires-python = \">=3.11\"\n\n[project.optional-dependencies]\ndev = [\"pytest\"]\n";
        let files = repo(
            &[
                "README.md",
                "package.json",
                "web/src/app.ts",
                "docs/requirements.txt",
                "services/api/pyproject.toml",
                "services/api/requirements-test.txt",
                "services/api/tests/test_api.py",
            ],
            &[("services/api/pyproject.toml", pyproject)],
        );
        let spec = detect("o/mono", &files).expect("python");
        assert_eq!(spec.project_dir.as_deref(), Some("services/api"));
        assert_eq!(spec.toolchain_image, "python:3.12-trixie");
        assert_eq!(
            spec.setup,
            [
                "python -m pip install --no-cache-dir uv",
                "uv pip install --system -e \"./services/api[dev]\"",
                "uv pip install --system -r services/api/requirements-test.txt",
                "uv pip install --system pytest pytest-timeout",
            ]
        );
    }

    #[test]
    fn non_python_repos_are_not_python() {
        let js = repo(
            &["package.json", "src/index.ts", "docs/requirements.txt"],
            &[],
        );
        assert_eq!(detect("o/js", &js), None);
        assert_eq!(detect("o/go", &repo(&["go.mod", "main.go"], &[])), None);
        let vendored = repo(
            &["main.go", "node_modules/x/setup.py", ".venv/y/setup.py"],
            &[],
        );
        assert_eq!(detect("o/v", &vendored), None);
    }

    #[test]
    fn a_maturin_project_needs_rust_too_and_is_not_proposed() {
        let pyproject = "[build-system]\nrequires = [\"maturin>=1\"]\nbuild-backend = \"maturin\"\n\n[project]\nname = \"fast\"\n";
        let files = repo(&["pyproject.toml"], &[("pyproject.toml", pyproject)]);
        assert_eq!(detect("o/fast", &files), None);
    }

    #[test]
    fn a_tool_only_pyproject_with_requirements_is_an_app_not_a_package() {
        let files = repo(
            &[
                "pyproject.toml",
                "requirements.txt",
                "app.py",
                "test_app.py",
            ],
            &[("pyproject.toml", "[tool.black]\nline-length = 100\n")],
        );
        let spec = detect("o/app", &files).expect("python");
        assert_eq!(
            spec.setup,
            [
                "python -m pip install --no-cache-dir uv",
                "uv pip install --system -r requirements.txt",
                "uv pip install --system pytest pytest-timeout",
            ]
        );
    }

    #[test]
    fn setuptools_scm_gets_a_version_since_the_task_repo_has_no_tags() {
        let pyproject = "[build-system]\nrequires = [\"setuptools>=64\", \"setuptools-scm>=8\"]\n\n[project]\nname = \"p\"\ndynamic = [\"version\"]\n";
        let files = repo(&["pyproject.toml"], &[("pyproject.toml", pyproject)]);
        let spec = detect("o/p", &files).expect("python");
        assert_eq!(
            spec.setup[1],
            "SETUPTOOLS_SCM_PRETEND_VERSION=0.0.0 uv pip install --system -e \".\""
        );
    }

    #[test]
    fn the_python_version_prefers_a_pin_then_a_supported_default() {
        assert_eq!(python_version(None, Some("3.11.4\n")), "3.11");
        assert_eq!(python_version(Some(">=3.8"), None), "3.12");
        assert_eq!(python_version(Some(">=3.8,<3.11"), None), "3.10");
        assert_eq!(python_version(Some("^3.10"), None), "3.12");
        assert_eq!(python_version(Some("~=3.10.2"), None), "3.10");
        assert_eq!(python_version(Some("==3.11.*"), None), "3.11");
        assert_eq!(python_version(Some(">=3.13"), None), "3.13");
        assert_eq!(python_version(Some("<3.0"), None), "3.12");
        assert_eq!(python_version(Some("not a specifier"), None), "3.12");
        assert_eq!(python_version(None, None), "3.12");
    }

    #[test]
    fn the_test_extra_is_found_in_setup_cfg_and_setup_py() {
        let cfg = "[options]\npython_requires = >=3.9\n\n[options.extras_require]\ntesting =\n    pytest\n";
        let files = repo(&["setup.cfg"], &[("setup.cfg", cfg)]);
        let spec = detect("o/p", &files).expect("python");
        assert_eq!(spec.setup[1], "uv pip install --system -e \".[testing]\"");
        let py = "setup(extras_require={'tests': ['pytest'], 'docs': ['sphinx']})\n";
        let files = repo(&["setup.py"], &[("setup.py", py)]);
        let spec = detect("o/p", &files).expect("python");
        assert_eq!(spec.setup[1], "uv pip install --system -e \".[tests]\"");
    }

    #[test]
    fn test_files_fixtures_and_data_are_tests_everything_else_is_the_fix() {
        let rules = Language::Python.test_path_rules();
        for test in [
            "test_mod.py",
            "pkg/test_core.py",
            "pkg/core_test.py",
            "conftest.py",
            "src/pkg/conftest.py",
            "tests/helpers.py",
            "tests/data/case.json",
            "tests/fixtures/big.bin",
            "pkg/tests/__init__.py",
            "test/unit/x.py",
        ] {
            assert!(rules.is_test(test), "{test} is a test");
        }
        for fix in [
            "src/pkg/core.py",
            "src/pkg/testing/util.py",
            "pkg/contest.py",
            "pkg/latest.py",
            "CHANGELOG.md",
            "docs/usage.rst",
            "setup.py",
        ] {
            assert!(!rules.is_test(fix), "{fix} is part of the fix");
        }
    }

    #[test]
    fn the_test_scope_is_the_test_modules_the_hidden_patch_leaves_in_place() {
        let patch = [
            crate::patch::diff_texts("tests/test_b.py", Some("\n"), "def test_b(): pass\n"),
            crate::patch::diff_texts("tests/test_a.py", None, "def test_a(): pass\n"),
            crate::patch::diff_texts("tests/conftest.py", Some("\n"), "import pytest\n"),
            crate::patch::diff_texts("tests/data/x.json", None, "{}\n"),
            "diff --git a/tests/test_gone.py b/tests/test_gone.py\ndeleted file mode 100644\n--- a/tests/test_gone.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-def test_gone(): pass\n".to_string(),
        ]
        .concat();
        assert_eq!(
            test_scope(&patch).expect("parses"),
            Some(vec![
                "tests/test_a.py".to_string(),
                "tests/test_b.py".to_string()
            ])
        );
        let helpers_only = crate::patch::diff_texts("tests/conftest.py", Some("\n"), "x = 1\n");
        assert_eq!(test_scope(&helpers_only).expect("parses"), None);
        assert!(test_scope("not a diff").is_err());
    }

    #[test]
    fn only_test_modules_count_as_tests_not_conftest_or_data() {
        for module in ["test_a.py", "tests/test_a.py", "pkg/a_test.py"] {
            assert!(is_test_module(module), "{module}");
        }
        for other in [
            "conftest.py",
            "tests/data/test_case.json",
            "tests/helpers.py",
            "pkg/test.py",
            "pkg/a_test.pyc",
        ] {
            assert!(!is_test_module(other), "{other}");
        }
    }
}
