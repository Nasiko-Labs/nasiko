//! Cargo (Rust) repositories: how they are recognised and the spec they get.

use crate::spec::{DEFAULT_MEMORY_MIB, EnvSpec, Language};
use crate::testlog::LogParserKind;

/// Globs of a Rust workspace's test files: integration tests and `*_test(s).rs` / `tests.rs`
/// modules. Inline `#[cfg(test)]` modules are split out separately (`crate::rust_tests`).
pub const TEST_GLOBS: [&str; 4] = [
    "**/tests/**",
    "**/*_test.rs",
    "**/*_tests.rs",
    "**/tests.rs",
];

/// The files pinning a Rust toolchain, the first one found wins.
pub const TOOLCHAIN_FILES: [&str; 2] = ["rust-toolchain.toml", "rust-toolchain"];

/// The file that makes a repository a Cargo one, at its root.
const MANIFEST: &str = "Cargo.toml";

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Whether `paths` (from the repo root) hold a Cargo manifest at the root.
pub fn is_project(paths: &[String]) -> bool {
    paths.iter().any(|f| f == MANIFEST)
}

/// The Rust spec for a repo whose root holds `root_files`; `toolchain` is the content of the
/// first of [`TOOLCHAIN_FILES`] present. `None` when it is not a Cargo repository.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    if !is_project(root_files) {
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
        test_paths: TEST_GLOBS.iter().map(|g| g.to_string()).collect(),
        log_parser: LogParserKind::Cargo,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
        project_dir: None,
    })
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

#[cfg(test)]
mod tests {
    use super::*;

    /// Every field of the Rust spec as it was before the language seam: moving the code must
    /// not change what a Rust repository gets.
    #[test]
    fn the_rust_spec_is_unchanged_field_by_field() {
        let spec = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        assert_eq!(spec.repo, "o/r");
        assert_eq!(spec.language, Language::Rust);
        assert_eq!(spec.toolchain_image, "rust:1-trixie");
        assert_eq!(
            spec.system_packages,
            [
                "pkg-config",
                "libssl-dev",
                "protobuf-compiler",
                "libprotobuf-dev"
            ]
        );
        assert_eq!(spec.setup, ["cargo fetch"]);
        assert_eq!(spec.build_cmd, "cargo test {scope} --no-run");
        assert_eq!(spec.test_cmd, "cargo test {scope} --no-fail-fast");
        assert_eq!(
            spec.test_paths,
            [
                "**/tests/**",
                "**/*_test.rs",
                "**/*_tests.rs",
                "**/tests.rs"
            ]
        );
        assert_eq!(spec.log_parser, LogParserKind::Cargo);
        assert_eq!(spec.timeout_secs, 1800);
        assert_eq!(spec.memory_mib, DEFAULT_MEMORY_MIB);
        assert_eq!(spec.local_path, None);
        assert_eq!(spec.project_dir, None);
    }

    #[test]
    fn a_saved_rust_spec_serialises_without_new_fields() {
        let spec = propose("o/r", &["Cargo.toml".into()], None).expect("rust");
        let json = serde_json::to_value(&spec).expect("serialises");
        assert!(json.get("project_dir").is_none(), "{json}");
    }
}
