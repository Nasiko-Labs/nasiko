//! C repositories: how they are recognised and the spec they get. A repository is built with the
//! build system at its root (CMake, Meson, Autotools, a Makefile), or, with none, by compiling
//! its `.c` files and running each test source as its own program.

use crate::diff::{FileDiff, SplitPatch};
use crate::spec::{DEFAULT_MEMORY_MIB, EnvSpec, Language};
use crate::testlog::LogParserKind;

/// Globs of a C repository's test files.
pub const TEST_GLOBS: [&str; 8] = [
    "**/tests/**",
    "**/test/**",
    "**/*_test.c",
    "**/*_tests.c",
    "**/test_*.c",
    "**/tests_*.c",
    "**/test.c",
    "**/tests.c",
];

/// Debian 13 (trixie), as the Rust image: `build-essential` brings GCC 14.
pub const DEFAULT_C_IMAGE: &str = "debian:trixie";

/// Manifests of other ecosystems. A repository with one of them at its root that also ships a
/// `Makefile` or a `CMakeLists.txt` is not a C project: the build file drives that ecosystem.
const OTHER_MANIFESTS: [&str; 8] = [
    "package.json",
    "pom.xml",
    "build.gradle",
    "build.gradle.kts",
    "Gemfile",
    "composer.json",
    "mix.exs",
    "deno.json",
];

/// Whether `paths` (from the repo root) hold a C build file or `.c` sources at the root, and no
/// other ecosystem's manifest.
pub fn is_project(paths: &[String]) -> bool {
    let root = |p: &&String| !p.contains('/');
    !paths
        .iter()
        .filter(root)
        .any(|p| OTHER_MANIFESTS.contains(&p.as_str()))
        && paths
            .iter()
            .filter(root)
            .any(|p| BUILD_FILES.contains(&p.as_str()) || p.ends_with(".c"))
}

const BUILD_FILES: [&str; 7] = [
    "CMakeLists.txt",
    "meson.build",
    "configure",
    "configure.ac",
    "configure.in",
    "Makefile",
    "GNUmakefile",
];

/// The C spec for the project at the repo root, by the first build system found: CMake, Meson,
/// Autotools, a Makefile, else the standalone build. `None` without any of them.
pub fn propose(repo: &str, paths: &[String]) -> Option<EnvSpec> {
    let has = |name: &str| paths.iter().any(|f| f == name);
    let packages = |extra: &[&str]| -> Vec<String> {
        ["build-essential", "pkg-config"]
            .iter()
            .chain(extra)
            .map(|p| p.to_string())
            .collect()
    };
    let (system_packages, setup, build_cmd, test_cmd) = if has("CMakeLists.txt") {
        (
            packages(&["cmake", "ninja-build"]),
            vec!["cmake -B build -DCMAKE_BUILD_TYPE=Debug || true".into()],
            "cmake -B build -DCMAKE_BUILD_TYPE=Debug && cmake --build build -j2".into(),
            "ctest --test-dir build --output-on-failure".into(),
        )
    } else if has("meson.build") {
        (
            packages(&["meson", "ninja-build"]),
            vec!["meson setup build || true".into()],
            "([ -d build ] || meson setup build) && meson compile -C build".into(),
            "meson test -C build --no-rebuild -v".into(),
        )
    } else if has("configure") || has("configure.ac") || has("configure.in") {
        let configure = if has("configure") {
            "./configure"
        } else {
            "(autoreconf -fi && ./configure)"
        };
        let extra: &[&str] = if has("configure") {
            &[]
        } else {
            &["autoconf", "automake", "libtool"]
        };
        (
            packages(extra),
            vec![format!("{configure} || true")],
            format!("([ -f Makefile ] || {configure}) && make -j2"),
            "if make -n check >/dev/null 2>&1; then make check; else make test; fi".into(),
        )
    } else if has("Makefile") || has("GNUmakefile") {
        (
            packages(&[]),
            Vec::new(),
            "make -j2".into(),
            "if make -n test >/dev/null 2>&1; then make test; \
             elif make -n check >/dev/null 2>&1; then make check; \
             else make tests; fi"
                .into(),
        )
    } else if paths.iter().any(|f| !f.contains('/') && f.ends_with(".c")) {
        (
            packages(&[]),
            Vec::new(),
            STANDALONE_BUILD.into(),
            STANDALONE_TEST.into(),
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
        test_paths: TEST_GLOBS.iter().map(|g| g.to_string()).collect(),
        log_parser: LogParserKind::C,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
        project_dir: None,
    })
}

/// Builds a repository without a build file: compiles every `.c` source, then links each test
/// source with the objects that define no `main` into its own program under `/tmp/nasiko-c-tests/`.
/// A compile or link error fails the build, so the grader reports it as one.
const STANDALONE_BUILD: &str = "\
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

/// Runs each standalone test program and prints a TAP line for it, so each test source is a
/// test of its own in `FAIL_TO_PASS` and `PASS_TO_PASS`.
const STANDALONE_TEST: &str = "\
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

/// Whether a commit's test changes hold a test that could fail before its fix: a `.c` test file
/// it adds or changes. A deleted one, headers, and helpers (`tests/common/helpers.c`) cannot.
pub fn has_tests(split: &SplitPatch) -> bool {
    split
        .test
        .iter()
        .any(|f| f.new_path.is_some() && is_test_source(f))
}

/// A `.c` test file: named as one (`test_*.c`, `*_test.c`, …), a source directly in `test/` or
/// `tests/` that is not a helper, or one that adds a test macro or assertion.
fn is_test_source(file: &FileDiff) -> bool {
    let path = file.path();
    let Some(stem) = path.rsplit('/').next().and_then(|f| f.strip_suffix(".c")) else {
        return false;
    };
    if matches!(stem, "test" | "tests")
        || stem.starts_with("test_")
        || stem.starts_with("tests_")
        || stem.ends_with("_test")
        || stem.ends_with("_tests")
    {
        return true;
    }
    let directly_in_test_dir = ["tests/", "test/"].iter().any(|dir| {
        path.rsplit_once(dir).is_some_and(|(before, rest)| {
            (before.is_empty() || before.ends_with('/')) && !rest.contains('/')
        })
    });
    const HELPERS: [&str; 10] = [
        "common", "helper", "helpers", "util", "utils", "mock", "mocks", "fixture", "fixtures",
        "main",
    ];
    if directly_in_test_dir && !HELPERS.contains(&stem) {
        return true;
    }
    const MARKERS: [&str; 10] = [
        "TEST(",
        "TEST_F(",
        "TEST_CASE(",
        "START_TEST(",
        "cmocka_unit_test",
        "RUN_TEST(",
        "CU_add_test",
        "mu_run_test",
        "assert(",
        "void test_",
    ];
    file.added
        .iter()
        .any(|line| MARKERS.iter().any(|m| line.contains(m)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::TestPathRules;
    use crate::lang::{self, RepoFiles};
    use crate::{harvest, patch, spec};

    fn repo(paths: &[&str]) -> RepoFiles {
        RepoFiles {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            texts: Default::default(),
        }
    }

    fn detect(paths: &[&str]) -> Option<EnvSpec> {
        lang::detect("o/c", &repo(paths))
    }

    #[test]
    fn proposes_c_for_cmake_meson_autotools_make_and_standalone_c() {
        let cmake = detect(&["CMakeLists.txt"]).expect("cmake");
        assert_eq!(cmake.language, Language::C);
        assert_eq!(cmake.log_parser, LogParserKind::C);
        assert!(cmake.build_cmd.contains("cmake --build"));
        assert!(cmake.test_cmd.contains("ctest"));

        let meson = detect(&["meson.build"]).expect("meson");
        assert!(meson.test_cmd.contains("meson test"));

        let autotools = detect(&["configure.ac"]).expect("autotools");
        assert!(autotools.system_packages.contains(&"autoconf".into()));
        assert!(autotools.build_cmd.contains("autoreconf"));

        let make = detect(&["Makefile"]).expect("make");
        assert_eq!(make.build_cmd, "make -j2");
        assert!(make.test_cmd.contains("make test") && make.test_cmd.contains("make check"));

        let standalone = detect(&["calc.c", "test_calc.c"]).expect("standalone");
        assert!(standalone.build_cmd.contains("cc -Wall"));
        assert!(standalone.test_cmd.contains("/tmp/nasiko-c-tests"));

        assert!(detect(&["src/calc.c", "README.md"]).is_none());
        assert!(lang::files_to_read(&repo(&["CMakeLists.txt"]).paths).is_empty());
    }

    #[test]
    fn other_ecosystems_keep_their_repositories() {
        let lang_of = |paths: &[&str]| detect(paths).map(|s| s.language);
        assert_eq!(lang_of(&["Cargo.toml", "Makefile"]), Some(Language::Rust));
        assert_eq!(lang_of(&["go.mod", "Makefile"]), Some(Language::Go));
        assert_eq!(
            lang_of(&["pyproject.toml", "Makefile"]),
            Some(Language::Python)
        );
        assert_eq!(lang_of(&["package.json", "Makefile"]), Some(Language::Node));
        assert_eq!(lang_of(&["pom.xml", "Makefile"]), None);
        // A C project with Python bindings in a subfolder is the C project.
        assert_eq!(
            lang_of(&["CMakeLists.txt", "bindings/python/pyproject.toml"]),
            Some(Language::C)
        );
    }

    #[test]
    fn the_script_records_the_tests_exit_code_after_running_them() {
        let spec = detect(&["CMakeLists.txt"]).expect("c");
        let script = spec::eval_script(&spec, &[]);
        let build = script.find("cmake --build build -j2").expect("builds");
        let test = script.find("ctest --test-dir build").expect("tests");
        let marker = script
            .find(crate::testlog::C_TEST_EXIT_MARKER)
            .expect("marker");
        assert!(build < test && test < marker);
        assert!(!script.contains("{scope}"));
    }

    #[test]
    fn test_files_follow_c_naming() {
        let rules = Language::C.test_path_rules();
        assert!(rules.is_test("tests/test_parse.c"));
        assert!(rules.is_test("test/unit.c"));
        assert!(rules.is_test("src/foo_test.c"));
        assert!(rules.is_test("src/test_foo.c"));
        assert!(!rules.is_test("src/testing.c"));
        assert!(!rules.is_test("src/parser.c"));
        let globs: Vec<String> = TEST_GLOBS.iter().map(|g| g.to_string()).collect();
        assert_eq!(
            TestPathRules::from_globs(&globs).is_test("x/tests.c"),
            rules.is_test("x/tests.c")
        );
    }

    #[test]
    fn commits_count_only_when_they_change_a_test_source() {
        let split = |raw: &str| harvest::split(raw, Language::C).expect("splits");
        let fix_and_test = [
            patch::diff_texts(
                "src/calc.c",
                Some("int add(int a, int b) { return a; }\n"),
                "int add(int a, int b) { return a + b; }\n",
            ),
            patch::diff_texts(
                "tests/test_calc.c",
                Some("int main(void) { return 0; }\n"),
                "#include <assert.h>\nint main(void) { assert(add(1, 2) == 3); return 0; }\n",
            ),
        ]
        .concat();
        let parts = split(&fix_and_test);
        assert_eq!((parts.gold.len(), parts.test.len()), (1, 1));
        assert!(has_tests(&parts));

        let helper = patch::diff_texts("tests/common/helpers.c", Some(""), "void h(void) {}\n");
        assert!(!has_tests(&split(&helper)));
        let header = patch::diff_texts("tests/helpers.h", Some(""), "#define H 1\n");
        assert!(!has_tests(&split(&header)));
        let in_test_dir = patch::diff_texts("test/parser_test.c", Some(""), "void t(void) {}\n");
        assert!(has_tests(&split(&in_test_dir)));
        let deleted = "diff --git a/tests/test_old.c b/tests/test_old.c\ndeleted file mode 100644\n--- a/tests/test_old.c\n+++ /dev/null\n@@ -1 +0,0 @@\n-int main(void) { return 0; }\n";
        assert!(!has_tests(&split(deleted)));
    }
}
