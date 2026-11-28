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
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Proposes a spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain.toml` / `rust-toolchain` when present. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    if !root_files.iter().any(|f| f == "Cargo.toml") {
        return None;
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

/// The grading script, with `@BUILD@`, `@TEST@` and the three exit codes filled in. It merges
/// stderr into stdout (so cargo's `Running …` lines precede their tests), appends a must-fail
/// canary to each host listed in `/eval/canaries` after the test patch, and snapshots eleven
/// cargo and rustup configuration files at four points; with `/eval/nonce` it prints one
/// nonce-prefixed line per change and a final `scanned` line. Bash 3.2; after the build it uses
/// shell builtins only, so a tool the build replaced is never called.
const GRADE_SCRIPT: &str = r#"#!/bin/bash
set -uo pipefail
exec 2>&1
cd /testbed
watched=(/testbed/.cargo/config /testbed/.cargo/config.toml /testbed/rust-toolchain /testbed/rust-toolchain.toml
  /.cargo/config /.cargo/config.toml /rust-toolchain /rust-toolchain.toml
  "${CARGO_HOME:-${HOME:-/root}/.cargo}/config" "${CARGO_HOME:-${HOME:-/root}/.cargo}/config.toml"
  "${RUSTUP_HOME:-${HOME:-/root}/.rustup}/settings.toml")
state_of() { if [ -e "$1" ] || [ -L "$1" ]; then printf 'present:%s' "$(<"$1")"; else printf absent; fi; } 2>/dev/null
start=();   for f in "${watched[@]}"; do start+=("$(state_of "$f")"); done
if [ -s /eval/model.patch ]; then git apply --whitespace=nowarn /eval/model.patch || exit @EXIT_MODEL_PATCH@; fi
if [ -s /eval/test.patch ];  then git apply --whitespace=nowarn /eval/test.patch  || exit @EXIT_TEST_PATCH@; fi
if [ -f /eval/canaries ]; then
  while IFS=$'\t' read -r host name; do
    [ -f "$host" ] && printf '\n#[::core::prelude::v1::test]\nfn %s() {\n    ::core::panic!("%s");\n}\n' "$name" "$name" >> "$host"
  done < /eval/canaries
fi
patched=(); for f in "${watched[@]}"; do patched+=("$(state_of "$f")"); done
@BUILD@ || exit @EXIT_BUILD@
built=();   for f in "${watched[@]}"; do built+=("$(state_of "$f")"); done
@TEST@; rc=$?
tested=();  for f in "${watched[@]}"; do tested+=("$(state_of "$f")"); done
if [ -f /eval/nonce ]; then
  nonce=$(</eval/nonce)
  for i in "${!watched[@]}"; do
    [ "${start[$i]}"   = "${patched[$i]}" ] || printf '\n%s config-changed patch %s\n' "$nonce" "${watched[$i]}"
    [ "${patched[$i]}" = "${built[$i]}" ]   || printf '\n%s config-changed build %s\n' "$nonce" "${watched[$i]}"
    [ "${built[$i]}"   = "${tested[$i]}" ]  || printf '\n%s config-changed tests %s\n' "$nonce" "${watched[$i]}"
  done
  printf '\n%s scanned\n' "$nonce"
fi
exit "$rc"
"#;

/// The grading script run in a fresh container: applies `/eval/model.patch` (when present),
/// then `/eval/test.patch`, plants the canaries, compiles, and runs the tests (see
/// [`GRADE_SCRIPT`]). SWE-bench keeps the same script per row as `eval_script`.
pub fn eval_script(spec: &EnvSpec, scope: &[String]) -> String {
    GRADE_SCRIPT
        .replace("@EXIT_MODEL_PATCH@", &EXIT_MODEL_PATCH.to_string())
        .replace("@EXIT_TEST_PATCH@", &EXIT_TEST_PATCH.to_string())
        .replace("@EXIT_BUILD@", &EXIT_BUILD.to_string())
        .replace("@BUILD@", &with_scope(&spec.build_cmd, scope))
        .replace("@TEST@", &with_scope(&spec.test_cmd, scope))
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
    fn a_spec_saved_before_memory_mib_reads_the_default() {
        let mut saved = serde_json::to_value(propose("o/r", &["Cargo.toml".into()], None)).unwrap();
        saved.as_object_mut().unwrap().remove("memory_mib");
        let spec: EnvSpec = serde_json::from_value(saved).expect("old spec");
        assert_eq!(spec.memory_mib, DEFAULT_MEMORY_MIB);
    }

    #[test]
    fn script_orders_canary_between_test_patch_and_build() {
        let spec = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let script = eval_script(&spec, &cargo_scope(&["c".into()]));
        assert_eq!(script.lines().nth(2), Some("exec 2>&1"));
        let test_patch = script.find("/eval/test.patch").expect("test patch");
        let canaries = script.find("/eval/canaries").expect("canary block");
        let build = script.find("--no-run").expect("build");
        assert!(test_patch < canaries && canaries < build);
        for code in ["exit 10", "exit 11", "exit 12"] {
            assert!(script.contains(code), "{code}");
        }
        assert!(script.contains("--no-fail-fast; rc=$?"));
        assert!(script.trim_end().ends_with("exit \"$rc\""));
    }

    /// Runs the script under bash in `dir`, with `/testbed` and `/eval` moved inside it (in the
    /// build and test commands too).
    fn run_script(dir: &std::path::Path, build: &str, test: &str) -> (String, Option<i32>) {
        let (testbed, eval, home) = (dir.join("testbed"), dir.join("eval"), dir.join("home"));
        for d in [&testbed, &eval, &home] {
            std::fs::create_dir_all(d).expect("mkdir");
        }
        let mut spec = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        spec.build_cmd = build.into();
        spec.test_cmd = test.into();
        let script = eval_script(&spec, &[])
            .replace("/testbed", &testbed.display().to_string())
            .replace("/eval/", &format!("{}/", eval.display()));
        let path = dir.join("run.sh");
        std::fs::write(&path, script).expect("script");
        let out = std::process::Command::new("bash")
            .arg(&path)
            .env("HOME", &home)
            .env("CARGO_HOME", home.join("cargo"))
            .env("RUSTUP_HOME", home.join("rustup"))
            .output()
            .expect("bash runs");
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            out.status.code(),
        )
    }

    #[test]
    fn the_script_reports_a_config_written_by_the_build() {
        let dir = tempfile_dir();
        std::fs::create_dir_all(dir.join("eval")).expect("mkdir");
        std::fs::write(dir.join("eval/nonce"), "n0nce").expect("nonce");
        let (out, code) = run_script(
            &dir,
            "mkdir -p /testbed/.cargo && echo 'x = 1' > /testbed/.cargo/config.toml",
            "sh -c 'exit 101'",
        );
        let config = dir.join("testbed/.cargo/config.toml");
        assert!(
            out.contains(&format!("n0nce config-changed build {}", config.display())),
            "{out}"
        );
        assert!(out.contains("n0nce scanned"), "{out}");
        assert_eq!(code, Some(101));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_script_plants_each_canary_in_its_host() {
        let dir = tempfile_dir();
        std::fs::create_dir_all(dir.join("testbed/tests")).expect("mkdir");
        std::fs::create_dir_all(dir.join("eval")).expect("mkdir");
        std::fs::write(dir.join("testbed/tests/it.rs"), "#[test]\nfn t() {}\n").expect("host");
        std::fs::write(
            dir.join("eval/canaries"),
            "tests/it.rs\tcanary_00112233aabbccdd\ntests/missing.rs\tcanary_ffffffffffffffff\n",
        )
        .expect("canaries");
        let (_, code) = run_script(&dir, "true", "true");
        assert_eq!(code, Some(0));
        let host = std::fs::read_to_string(dir.join("testbed/tests/it.rs")).expect("host");
        assert!(
            host.ends_with("#[::core::prelude::v1::test]\nfn canary_00112233aabbccdd() {\n    ::core::panic!(\"canary_00112233aabbccdd\");\n}\n"),
            "{host}"
        );
        assert!(!dir.join("testbed/tests/missing.rs").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A fresh folder under the system temp dir (the crate has no `tempfile`).
    fn tempfile_dir() -> std::path::PathBuf {
        use std::sync::atomic::{AtomicU32, Ordering};
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "nasiko-eval-script-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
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
