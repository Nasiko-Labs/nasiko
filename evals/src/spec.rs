//! How to build and test one repository inside the eval container.

use serde::{Deserialize, Serialize};

use crate::diff::TestPathRules;
use crate::testlog::{C_TEST_EXIT_MARKER, LogParserKind};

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
    C,
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Default C toolchain image: Debian 13 (trixie) with `build-essential` installed via
/// `system_packages`, matching `node:22-bookworm-slim` glibc compatibility and GCC 14.
pub const DEFAULT_C_IMAGE: &str = "debian:trixie";

/// Higher-precedence non-C manifests so a Python/JS/Go/Java repo that also ships a `Makefile`
/// or `CMakeLists.txt` is not misclassified as C.
const NON_C_MANIFESTS: &[&str] = &[
    "Cargo.toml",
    "package.json",
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "go.mod",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
    "mix.exs",
];

fn c_test_paths() -> Vec<String> {
    vec![
        "**/tests/**".into(),
        "**/test/**".into(),
        "**/*_test.c".into(),
        "**/*_tests.c".into(),
        "**/test_*.c".into(),
        "**/tests_*.c".into(),
        "**/test.c".into(),
        "**/tests.c".into(),
    ]
}

/// Proposes a spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain.toml` / `rust-toolchain` when present. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    if root_files.iter().any(|f| f == "Cargo.toml") {
        return Some(propose_rust(repo, toolchain));
    }
    if root_files
        .iter()
        .any(|f| NON_C_MANIFESTS.contains(&f.as_str()))
    {
        return None;
    }
    propose_c(repo, root_files)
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
    }
}

fn propose_c(repo: &str, root_files: &[String]) -> Option<EnvSpec> {
    let has = |name: &str| root_files.iter().any(|f| f == name);
    let (system_packages, setup, build_cmd, test_cmd) = if has("CMakeLists.txt") {
        (
            vec![
                "build-essential".into(),
                "cmake".into(),
                "ninja-build".into(),
                "pkg-config".into(),
            ],
            vec!["cmake -B build -DCMAKE_BUILD_TYPE=Debug || true".into()],
            "cmake -B build -DCMAKE_BUILD_TYPE=Debug && cmake --build build -j2 {scope}".into(),
            "ctest --test-dir build --output-on-failure {scope}".into(),
        )
    } else if has("meson.build") {
        (
            vec![
                "build-essential".into(),
                "meson".into(),
                "ninja-build".into(),
                "pkg-config".into(),
            ],
            vec!["meson setup build || true".into()],
            "([ -d build ] || meson setup build) && meson compile -C build".into(),
            "meson test -C build --no-rebuild -v {scope}".into(),
        )
    } else if has("configure") || has("configure.ac") || has("configure.in") {
        let mut pkgs = vec!["build-essential".into(), "pkg-config".into()];
        let (setup_cmd, cfg_cmd) = if has("configure") {
            ("./configure || true", "./configure")
        } else {
            pkgs.extend(["autoconf".into(), "automake".into(), "libtool".into()]);
            (
                "(autoreconf -fi && ./configure) || true",
                "(autoreconf -fi && ./configure)",
            )
        };
        (
            pkgs,
            vec![setup_cmd.into()],
            format!("([ -f Makefile ] || {cfg_cmd}) && make -j2"),
            "if make -n check >/dev/null 2>&1; then make check {scope}; else make test {scope}; fi"
                .into(),
        )
    } else if has("Makefile") || has("GNUmakefile") {
        (
            vec!["build-essential".into(), "pkg-config".into()],
            Vec::new(),
            "make -j2".into(),
            "if make -n test >/dev/null 2>&1; then make test {scope}; \
             elif make -n check >/dev/null 2>&1; then make check {scope}; \
             else make tests {scope}; fi"
                .into(),
        )
    } else if root_files.iter().any(|f| f.ends_with(".c")) {
        (
            vec!["build-essential".into(), "pkg-config".into()],
            Vec::new(),
            STANDALONE_C_BUILD.into(),
            STANDALONE_C_TEST.into(),
        )
    } else {
        return None;
    };

    Some(EnvSpec {
        repo: repo.to_string(),
        language: Language::C,
        toolchain_image: DEFAULT_C_IMAGE.into(),
        system_packages,
        setup,
        build_cmd,
        test_cmd,
        test_paths: c_test_paths(),
        log_parser: LogParserKind::C,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

/// Default test-path rules for a [`Language`].
pub fn test_path_rules(language: Language) -> TestPathRules {
    match language {
        Language::Rust => TestPathRules::rust_default(),
        Language::C => TestPathRules::c_default(),
    }
}

/// Builds a standalone C repository without a build file: compiles all `.c` sources, links
/// non-`main` object files with each test `.c` file into `/tmp/nasiko-c-tests/`, and fails on
/// any compilation or link error so the grader reports `BuildFailed`.
const STANDALONE_C_BUILD: &str = "\
bash -euo pipefail -c '
rm -rf /tmp/nasiko-c-objs /tmp/nasiko-c-tests
mkdir -p /tmp/nasiko-c-objs /tmp/nasiko-c-tests
is_test_c() {
  case \"$1\" in
    ./tests/*|./test/*|*/tests/*|*/test/*|*_test.c|*_tests.c|*/test_*.c|*/tests_*.c|./test_*.c|./tests_*.c|*/test.c|*/tests.c|./test.c|./tests.c) return 0 ;;
    *) return 1 ;;
  esac
}
lib_objs=()
test_srcs=()
i=0
while IFS= read -r -d \"\" f; do
  if is_test_c \"$f\"; then
    test_srcs+=(\"$f\")
  else
    obj=\"/tmp/nasiko-c-objs/$i.o\"
    i=$((i + 1))
    cc -Wall -Wextra -g -I. -c \"$f\" -o \"$obj\"
    if ! nm -g --defined-only \"$obj\" 2>/dev/null | grep -q \" T main$\"; then
      lib_objs+=(\"$obj\")
    fi
  fi
done < <(find . -maxdepth 4 -name \"*.c\" -not -path \"*/.*\" -print0 | sort -z)
if [ \"${#test_srcs[@]}\" -eq 0 ]; then
  echo \"no C test source files found\" >&2
  exit 1
fi
t=0
for src in \"${test_srcs[@]}\"; do
  name=$(printf \"%s\" \"$src\" | sed \"s|^\\./||; s|/|__|g\")
  cc -Wall -Wextra -g -I. \"$src\" ${lib_objs[@]+\"${lib_objs[@]}\"} -o \"/tmp/nasiko-c-tests/${t}__${name}\" -lm
  t=$((t + 1))
done
'";

/// Runs each compiled standalone C test binary and emits TAP lines so individual test files
/// populate `FAIL_TO_PASS` and `PASS_TO_PASS`.
const STANDALONE_C_TEST: &str = "\
bash -uo pipefail -c '
shopt -s nullglob
bins=(/tmp/nasiko-c-tests/*)
echo \"1..${#bins[@]}\"
i=0
rc=0
for b in \"${bins[@]}\"; do
  i=$((i + 1))
  name=$(basename \"$b\" | sed \"s|^[0-9]*__||; s|__|/|g\")
  if \"$b\"; then
    echo \"ok $i - $name\"
  else
    echo \"not ok $i - $name\"
    rc=1
  fi
done
exit $rc
'";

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
    if scope.is_empty() {
        cmd.replace(" {scope}", "")
            .replace("{scope}", "")
            .trim()
            .to_string()
    } else {
        cmd.replace("{scope}", &scope.join(" "))
    }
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
    let build = with_scope(&spec.build_cmd, scope);
    let test = with_scope(&spec.test_cmd, scope);
    match spec.language {
        Language::Rust => format!(
            "#!/bin/bash\nset -uo pipefail\ncd /testbed\n\
             if [ -s /eval/model.patch ]; then git apply --whitespace=nowarn /eval/model.patch || exit {EXIT_MODEL_PATCH}; fi\n\
             if [ -s /eval/test.patch ]; then git apply --whitespace=nowarn /eval/test.patch || exit {EXIT_TEST_PATCH}; fi\n\
             {build} || exit {EXIT_BUILD}\n\
             {test}\n"
        ),
        Language::C => format!(
            "#!/bin/bash\nset -uo pipefail\ncd /testbed\n\
             if [ -s /eval/model.patch ]; then git apply --whitespace=nowarn /eval/model.patch || exit {EXIT_MODEL_PATCH}; fi\n\
             if [ -s /eval/test.patch ]; then git apply --whitespace=nowarn /eval/test.patch || exit {EXIT_TEST_PATCH}; fi\n\
             {build} || exit {EXIT_BUILD}\n\
             {test}\n\
             _rc=$?\n\
             echo \"{C_TEST_EXIT_MARKER}$_rc\"\n\
             exit $_rc\n"
        ),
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
        assert!(
            propose("o/r", &["package.json".into(), "Makefile".into()], None).is_none(),
            "a non-C manifest must prevent falling back to Makefile"
        );
    }

    #[test]
    fn proposes_c_for_cmake_meson_autotools_make_and_standalone_c() {
        let cmake = propose("o/c", &["CMakeLists.txt".into()], None).expect("cmake");
        assert_eq!(cmake.language, Language::C);
        assert_eq!(cmake.log_parser, LogParserKind::C);
        assert_eq!(cmake.log_parser.swebench_name(), "parse_log_c");
        assert!(cmake.build_cmd.contains("cmake --build"));
        assert!(cmake.test_cmd.contains("ctest"));

        let meson = propose("o/c", &["meson.build".into()], None).expect("meson");
        assert_eq!(meson.language, Language::C);
        assert!(meson.test_cmd.contains("meson test"));

        let autotools = propose("o/c", &["configure.ac".into()], None).expect("autotools");
        assert_eq!(autotools.language, Language::C);
        assert!(autotools.system_packages.contains(&"autoconf".into()));
        assert!(autotools.build_cmd.contains("autoreconf"));

        let mk = propose("o/c", &["Makefile".into()], None).expect("make");
        assert_eq!(mk.language, Language::C);
        assert_eq!(mk.build_cmd, "make -j2");
        assert!(mk.test_cmd.contains("make test") && mk.test_cmd.contains("make check"));

        let standalone =
            propose("o/c", &["calc.c".into(), "test_calc.c".into()], None).expect("standalone c");
        assert_eq!(standalone.language, Language::C);
        assert!(standalone.build_cmd.contains("cc -Wall"));
        assert!(standalone.test_cmd.contains("/tmp/nasiko-c-tests"));
    }

    #[test]
    fn c_eval_script_records_test_exit_marker_after_running_tests() {
        let spec = propose("o/c", &["CMakeLists.txt".into()], None).expect("c");
        let script = eval_script(&spec, &[]);
        let build = script.find("cmake --build build -j2").expect("builds");
        let test = script
            .find("ctest --test-dir build --output-on-failure")
            .expect("tests");
        let marker = script.find(C_TEST_EXIT_MARKER).expect("marker");
        assert!(build < test && test < marker);
        assert!(!script.contains("{scope}"));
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
