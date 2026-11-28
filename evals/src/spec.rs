//! How to build and test one repository inside the eval container.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
    Node,
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Default Python toolchain image when the repo pins none. Debian 13 (trixie), matching
/// [`DEFAULT_RUST_IMAGE`], so C extensions and system tools are available.
pub const DEFAULT_PYTHON_IMAGE: &str = "python:3.12-trixie";

/// Default Node.js toolchain image when the repo pins none. Matches the platform's OpenCode
/// harness image (`node:22-bookworm-slim`).
pub const DEFAULT_NODE_IMAGE: &str = "node:22-bookworm-slim";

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

/// Test-file globs for Node.js JavaScript and TypeScript test files.
pub const NODE_TEST_PATHS: [&str; 16] = [
    "**/*.test.js",
    "**/*.spec.js",
    "**/*.test.jsx",
    "**/*.spec.jsx",
    "**/*.test.mjs",
    "**/*.spec.mjs",
    "**/*.test.cjs",
    "**/*.spec.cjs",
    "**/*.test.ts",
    "**/*.spec.ts",
    "**/*.test.tsx",
    "**/*.spec.tsx",
    "**/*.test.mts",
    "**/*.spec.mts",
    "**/*.test.cts",
    "**/*.spec.cts",
];

const PYTHON_METADATA_FILES: [&str; 4] = [
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "requirements.txt",
];

const NODE_METADATA_FILE: &str = "package.json";

/// Detects the primary evaluation language from repository root entries.
///
/// Precedence is Rust (`Cargo.toml`), then Python metadata (`pyproject.toml`, `setup.py`,
/// `setup.cfg`, `requirements.txt`), then Node (`package.json`), so mixed repositories stay on
/// their higher-precedence toolchain. Bare `.py`, `.js`, or `.ts` files without root project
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
    if root_files.iter().any(|f| f == NODE_METADATA_FILE) {
        return Some(Language::Node);
    }
    None
}

/// Proposes a spec from the files at the repo root; `toolchain` is the content of
/// `rust-toolchain.toml` / `rust-toolchain` (for Rust), `.python-version` (for Python), or
/// `.node-version` / `.nvmrc` (for Node) when present. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], toolchain: Option<&str>) -> Option<EnvSpec> {
    match detect_language(root_files)? {
        Language::Rust => Some(propose_rust(repo, toolchain)),
        Language::Python => Some(propose_python(repo, root_files, toolchain)),
        Language::Node => propose_node(
            repo,
            root_files,
            &NodeProjectMetadata {
                node_version: toolchain,
                ..Default::default()
            },
        ),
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

/// Repository-root metadata files inspected when proposing a Node.js [`EnvSpec`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NodeProjectMetadata<'a> {
    /// Raw contents of `package.json` when available.
    pub package_json: Option<&'a str>,
    /// Raw contents of `package-lock.json` when available.
    pub package_lock_json: Option<&'a str>,
    /// Raw contents of `tsconfig.json` when available.
    pub tsconfig_json: Option<&'a str>,
    /// Raw contents of `.node-version` or `.nvmrc` when available.
    pub node_version: Option<&'a str>,
}

/// Proposes an [`EnvSpec`] for a Node.js repository using `package.json`, `package-lock.json`,
/// `tsconfig.json`, and optional `.node-version`/`.nvmrc` metadata.
///
/// Supported initial configurations:
/// - Package manager: `npm` only (`npm ci` when a verified compatible v2/v3 `package-lock.json`
///   exists; `npm install` otherwise). `workspace:`/`catalog:` protocols and non-npm
///   `packageManager` declarations (`pnpm`, `yarn`, `bun`) return `None`.
/// - Test runner: Node's built-in test runner (`node --test --test-reporter=tap {scope}`) mapped
///   to [`LogParserKind::Node`]. Third-party runners (`jest`, `vitest`, `mocha`, `ava`, etc.)
///   return `None`.
/// - TypeScript (conservative):
///   1. Node 22 native type-stripping (`node --experimental-strip-types --test --test-reporter=tap {scope}`)
///      when Node is >= 22 and `tsconfig.json` has no JSX, decorators, `paths`/`baseUrl`, or
///      emitted `outDir`.
///   2. Explicit local loader (`tsx` or `ts-node`) declared in `dependencies`/`devDependencies` AND
///      explicitly configured in `scripts.test`.
///   3. Local `tsc` compilation (`typescript` in dependencies + non-watch `tsc` `scripts.build`)
///      paired with `node --test` targeting compiled outputs (e.g. `dist/`).
///
/// Uninspected `tsconfig.json`, missing TypeScript runtime/compiler support, watch-mode build
/// scripts, and empty/invalid metadata return `None`.
pub fn propose_node(
    repo: &str,
    root_files: &[String],
    metadata: &NodeProjectMetadata<'_>,
) -> Option<EnvSpec> {
    if !root_files.iter().any(|f| f == NODE_METADATA_FILE) {
        return None;
    }

    let pkg = match metadata.package_json {
        Some(raw) => Some(parse_package_json(raw)?),
        None => None,
    };

    let has_tsconfig_file =
        root_files.iter().any(|f| f == "tsconfig.json") || metadata.tsconfig_json.is_some();
    let tsconfig = match metadata.tsconfig_json {
        Some(raw) => Some(parse_tsconfig_json(raw)?),
        None => None,
    };

    let pinned_major = metadata.node_version.and_then(parse_node_major);
    if pinned_major.is_some_and(|m| m < 20) {
        return None;
    }
    if pkg
        .as_ref()
        .and_then(|p| p.engines_node.as_deref())
        .is_some_and(engines_excludes_node22)
    {
        return None;
    }

    let (build_cmd, test_cmd) = resolve_node_commands(
        pkg.as_ref(),
        tsconfig.as_ref(),
        has_tsconfig_file,
        pinned_major,
    )?;

    let install_cmd =
        if has_compatible_lockfile(root_files, pkg.as_ref(), metadata.package_lock_json) {
            "npm ci"
        } else {
            "npm install"
        };

    Some(EnvSpec {
        repo: repo.to_string(),
        language: Language::Node,
        toolchain_image: DEFAULT_NODE_IMAGE.to_string(),
        system_packages: Vec::new(),
        setup: vec![install_cmd.to_string()],
        test_cmd,
        build_cmd,
        test_paths: NODE_TEST_PATHS.iter().map(|&s| s.to_string()).collect(),
        log_parser: LogParserKind::Node,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

const NODE_DEP_SECTIONS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

const UNSUPPORTED_NODE_RUNNERS: [&str; 12] = [
    "jest",
    "vitest",
    "mocha",
    "ava",
    "jasmine",
    "karma",
    "playwright",
    "cypress",
    "tap",
    "uvu",
    "bun",
    "deno",
];

#[derive(Debug, Default)]
struct PackageMeta {
    name: Option<String>,
    package_type: Option<String>,
    build_script: Option<String>,
    test_script: Option<String>,
    deps: BTreeMap<String, BTreeMap<String, String>>,
    engines_node: Option<String>,
}

fn parse_package_json(raw: &str) -> Option<PackageMeta> {
    if raw.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(raw).ok()?;
    let obj = root.as_object()?;

    let name = match obj.get("name") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s.clone()),
        Some(_) => return None,
    };

    let package_type = match obj.get("type") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if matches!(s.as_str(), "commonjs" | "module") => Some(s.clone()),
        Some(_) => return None,
    };

    if let Some(pm) = obj.get("packageManager") {
        let pm_str = pm.as_str()?;
        let manager = pm_str.split('@').next().unwrap_or("");
        if manager != "npm" {
            return None;
        }
    }

    let engines_node = match obj.get("engines") {
        None | Some(Value::Null) => None,
        Some(Value::Object(engines)) => match engines.get("node") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(_) => return None,
        },
        Some(_) => return None,
    };

    let (build_script, test_script) = match obj.get("scripts") {
        None | Some(Value::Null) => (None, None),
        Some(Value::Object(scripts)) => (
            optional_trimmed_string(scripts.get("build"))?,
            optional_trimmed_string(scripts.get("test"))?,
        ),
        Some(_) => return None,
    };

    let mut deps = BTreeMap::new();
    for section in NODE_DEP_SECTIONS {
        let map = parse_dep_section(obj.get(section))?;
        for spec in map.values() {
            if spec.starts_with("workspace:") || spec.starts_with("catalog:") {
                return None;
            }
        }
        deps.insert(section.to_string(), map);
    }

    Some(PackageMeta {
        name,
        package_type,
        build_script,
        test_script,
        deps,
        engines_node,
    })
}

fn optional_trimmed_string(val: Option<&Value>) -> Option<Option<String>> {
    match val {
        None | Some(Value::Null) => Some(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                Some(Some(trimmed.to_string()))
            }
        }
        Some(_) => None,
    }
}

fn parse_dep_section(val: Option<&Value>) -> Option<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    match val {
        None | Some(Value::Null) => Some(out),
        Some(Value::Object(map)) => {
            for (k, v) in map {
                out.insert(k.clone(), v.as_str()?.to_string());
            }
            Some(out)
        }
        Some(_) => None,
    }
}

impl PackageMeta {
    fn has_dep(&self, name: &str) -> bool {
        self.deps
            .get("dependencies")
            .is_some_and(|m| m.contains_key(name))
            || self
                .deps
                .get("devDependencies")
                .is_some_and(|m| m.contains_key(name))
    }

    fn is_esm(&self) -> bool {
        self.package_type.as_deref() == Some("module")
    }
}

fn has_compatible_lockfile(
    root_files: &[String],
    pkg: Option<&PackageMeta>,
    lock_raw: Option<&str>,
) -> bool {
    if !root_files.iter().any(|f| f == "package-lock.json") {
        return false;
    }
    let (Some(pkg), Some(lock_raw)) = (pkg, lock_raw) else {
        return false;
    };
    if lock_raw.trim().is_empty() {
        return false;
    }
    let Ok(Value::Object(lock)) = serde_json::from_str::<Value>(lock_raw) else {
        return false;
    };
    let Some(version) = lock.get("lockfileVersion").and_then(Value::as_u64) else {
        return false;
    };
    if !matches!(version, 2 | 3) {
        return false;
    }
    let Some(packages) = lock.get("packages").and_then(Value::as_object) else {
        return false;
    };
    let Some(root_pkg) = packages.get("").and_then(Value::as_object) else {
        return false;
    };

    if let Some(pkg_name) = pkg.name.as_deref() {
        if lock
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n != pkg_name)
        {
            return false;
        }
        if root_pkg
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n != pkg_name)
        {
            return false;
        }
    }

    for section in NODE_DEP_SECTIONS {
        let Some(pkg_deps) = pkg.deps.get(section) else {
            continue;
        };
        let Some(lock_deps) = parse_dep_section(root_pkg.get(section)) else {
            return false;
        };
        if pkg_deps != &lock_deps {
            return false;
        }
    }

    true
}

#[derive(Debug, Default)]
struct TsConfigMeta {
    has_extends: bool,
    has_jsx: bool,
    has_decorators: bool,
    has_path_mapping: bool,
    out_dir: Option<String>,
    no_emit: bool,
}

fn parse_tsconfig_json(raw: &str) -> Option<TsConfigMeta> {
    let clean = strip_jsonc(raw)?;
    if clean.trim().is_empty() {
        return None;
    }
    let root: Value = serde_json::from_str(&clean).ok()?;
    let obj = root.as_object()?;
    let has_extends = obj.contains_key("extends");
    let opts = match obj.get("compilerOptions") {
        None | Some(Value::Null) => None,
        Some(Value::Object(map)) => Some(map),
        Some(_) => return None,
    };

    let mut meta = TsConfigMeta {
        has_extends,
        ..Default::default()
    };
    if let Some(opts) = opts {
        meta.has_jsx = opts
            .get("jsx")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        meta.has_decorators = opts
            .get("experimentalDecorators")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || opts
                .get("emitDecoratorMetadata")
                .and_then(Value::as_bool)
                .unwrap_or(false);
        let has_paths = opts
            .get("paths")
            .and_then(Value::as_object)
            .is_some_and(|p| !p.is_empty());
        let has_base_url = opts
            .get("baseUrl")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        meta.has_path_mapping = has_paths || has_base_url;
        meta.out_dir = opts
            .get("outDir")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        meta.no_emit = opts.get("noEmit").and_then(Value::as_bool).unwrap_or(false);
    }

    Some(meta)
}

/// Strips `//` comments, `/* ... */` comments, and trailing commas outside string literals so
/// standard JSONC `tsconfig.json` files parse safely. Returns `None` on unclosed `/*` comments.
fn strip_jsonc(input: &str) -> Option<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_str = false;
    let mut escaped = false;

    while i < chars.len() {
        let c = chars[i];
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
            i += 1;
            continue;
        }
        if c == '"' {
            in_str = true;
            out.push(c);
            i += 1;
            continue;
        }
        if let Some(next_i) = skip_comment(&chars, i)? {
            i = next_i;
            continue;
        }
        if c == ',' && matches!(next_non_comment_char(&chars, i + 1)?, Some('}' | ']')) {
            i += 1;
            continue;
        }
        out.push(c);
        i += 1;
    }

    Some(out)
}

/// Returns `Ok(Some(next_idx))` if a `//` or `/* ... */` comment begins at `idx`, `Ok(None)` if
/// not a comment, or `Err` (`None` outer) if a `/*` block comment is unclosed.
fn skip_comment(chars: &[char], idx: usize) -> Option<Option<usize>> {
    if idx + 1 >= chars.len() || chars[idx] != '/' {
        return Some(None);
    }
    match chars[idx + 1] {
        '/' => {
            let mut i = idx + 2;
            while i < chars.len() && chars[i] != '\n' {
                i += 1;
            }
            Some(Some(i))
        }
        '*' => {
            let mut i = idx + 2;
            while i + 1 < chars.len() {
                if chars[i] == '*' && chars[i + 1] == '/' {
                    return Some(Some(i + 2));
                }
                i += 1;
            }
            None
        }
        _ => Some(None),
    }
}

fn next_non_comment_char(chars: &[char], mut idx: usize) -> Option<Option<char>> {
    while idx < chars.len() {
        if chars[idx].is_whitespace() {
            idx += 1;
            continue;
        }
        if let Some(next_i) = skip_comment(chars, idx)? {
            idx = next_i;
            continue;
        }
        return Some(Some(chars[idx]));
    }
    Some(None)
}

fn resolve_node_commands(
    pkg: Option<&PackageMeta>,
    tsconfig: Option<&TsConfigMeta>,
    has_tsconfig_file: bool,
    pinned_major: Option<u32>,
) -> Option<(String, String)> {
    let build_script = pkg.and_then(|p| p.build_script.as_deref());
    if let Some(script) = build_script
        && is_watch_or_server_script(script)
    {
        return None;
    }
    let build_cmd = if build_script.is_some() {
        "npm run build".to_string()
    } else {
        "true".to_string()
    };

    let test_script = pkg.and_then(|p| p.test_script.as_deref());
    if let Some(script) = test_script
        && !is_placeholder_test_script(script)
        && script_uses_unsupported_runner(script)
    {
        return None;
    }
    if (test_script.is_none() || test_script.is_some_and(is_placeholder_test_script))
        && pkg.is_some_and(has_unsupported_runner_dep)
    {
        return None;
    }

    let uses_ts = has_tsconfig_file
        || pkg.is_some_and(|p| p.has_dep("typescript") || p.has_dep("tsx") || p.has_dep("ts-node"))
        || test_script.is_some_and(script_mentions_ts)
        || build_script.is_some_and(script_mentions_ts);

    if !uses_ts {
        return Some((
            build_cmd,
            "node --test --test-reporter=tap {scope}".to_string(),
        ));
    }

    // TypeScript path: be conservative and require explicit compatible runtime or build setup.
    let pkg = pkg?;
    if let Some(script) = test_script.filter(|s| !is_placeholder_test_script(s)) {
        if script_mentions_tsx(script) {
            if !script_uses_tsx(script) || !pkg.has_dep("tsx") {
                return None;
            }
            return Some((
                build_cmd,
                "node --import tsx --test --test-reporter=tap {scope}".to_string(),
            ));
        }

        if script_mentions_ts_node(script) {
            let ts_node_cmd = ts_node_test_command(script, pkg.is_esm())?;
            if !pkg.has_dep("ts-node") || tsconfig.is_some_and(|tc| tc.has_path_mapping) {
                return None;
            }
            return Some((build_cmd, ts_node_cmd.to_string()));
        }
    }

    // Compiled TypeScript workflow (`tsc` build + `node --test <compiled targets>`).
    if let (Some(b_script), Some(t_script)) = (build_script, test_script)
        && !is_placeholder_test_script(t_script)
        && is_tsc_compile_script(b_script)
        && pkg.has_dep("typescript")
        && let Some(targets) = compiled_node_test_targets(t_script)
    {
        return Some((
            build_cmd,
            format!("node --test --test-reporter=tap {targets}"),
        ));
    }

    // Native Node 22+ type-stripping (`--experimental-strip-types`).
    if pinned_major.is_some_and(|m| m < 22) {
        return None;
    }
    let explicit_strip_types =
        test_script.is_some_and(|s| s.contains("--experimental-strip-types"));
    if has_tsconfig_file && tsconfig.is_none() && !explicit_strip_types {
        return None;
    }
    if let Some(tc) = tsconfig {
        if tc.has_jsx || tc.has_decorators || tc.has_path_mapping {
            return None;
        }
        if tc.out_dir.is_some() && !tc.no_emit && !explicit_strip_types {
            return None;
        }
        if tc.has_extends && !explicit_strip_types {
            return None;
        }
    }
    if let Some(script) = test_script
        && !is_placeholder_test_script(script)
        && !script_invokes_node_test(script)
    {
        return None;
    }

    Some((
        build_cmd,
        "node --experimental-strip-types --test --test-reporter=tap {scope}".to_string(),
    ))
}

fn is_placeholder_test_script(script: &str) -> bool {
    script.contains("no test specified")
}

fn is_watch_or_server_script(script: &str) -> bool {
    tokenize_shell_words(script).iter().any(|tok| {
        matches!(
            tok.as_str(),
            "--watch" | "-w" | "nodemon" | "watch" | "serve"
        )
    })
}

fn script_uses_unsupported_runner(script: &str) -> bool {
    let tokens = tokenize_shell_words(script);
    for (idx, tok) in tokens.iter().enumerate() {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        if UNSUPPORTED_NODE_RUNNERS.contains(&base) {
            return true;
        }
        if matches!(base, "pnpm" | "yarn") {
            return true;
        }
        if base == "npx"
            && let Some(next) = tokens.get(idx + 1)
            && UNSUPPORTED_NODE_RUNNERS.contains(&next.rsplit('/').next().unwrap_or(next))
        {
            return true;
        }
    }
    false
}

fn has_unsupported_runner_dep(pkg: &PackageMeta) -> bool {
    ["jest", "vitest", "mocha", "ava", "jasmine", "ts-jest"]
        .iter()
        .any(|name| pkg.has_dep(name))
}

fn script_mentions_ts(script: &str) -> bool {
    tokenize_shell_words(script).iter().any(|tok| {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        matches!(base, "tsc" | "tsx" | "ts-node")
            || tok.contains("--experimental-strip-types")
            || tok.contains("ts-node/")
            || tok.ends_with(".ts")
            || tok.ends_with(".mts")
            || tok.ends_with(".cts")
    })
}

fn script_mentions_tsx(script: &str) -> bool {
    tokenize_shell_words(script).iter().any(|tok| {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        base == "tsx" || tok.starts_with("tsx/")
    })
}

fn script_mentions_ts_node(script: &str) -> bool {
    tokenize_shell_words(script)
        .iter()
        .any(|tok| tok == "ts-node" || tok.contains("ts-node/") || tok.ends_with("/ts-node"))
}

fn script_uses_tsx(script: &str) -> bool {
    let tokens = tokenize_shell_words(script);
    let has_tsx_runner = tokens
        .iter()
        .any(|t| t.rsplit('/').next().unwrap_or(t) == "tsx");
    let has_node_tsx = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "--import" | "--loader")
            && (w[1] == "tsx" || w[1].starts_with("tsx/"))
    });
    (has_tsx_runner || has_node_tsx) && tokens.iter().any(|t| t == "--test")
}

fn ts_node_test_command(script: &str, is_esm: bool) -> Option<&'static str> {
    let tokens = tokenize_shell_words(script);
    if !tokens.iter().any(|t| t == "--test") {
        return None;
    }
    let uses_esm_loader = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "--loader" | "--import") && w[1].starts_with("ts-node/esm")
    });
    if uses_esm_loader {
        return Some("node --loader ts-node/esm --test --test-reporter=tap {scope}");
    }
    let uses_cjs_register = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "-r" | "--require" | "--import")
            && w[1].starts_with("ts-node/register")
    });
    if uses_cjs_register && !is_esm {
        return Some("node --require ts-node/register --test --test-reporter=tap {scope}");
    }
    None
}

fn is_tsc_compile_script(script: &str) -> bool {
    let tokens = tokenize_shell_words(script);
    let has_tsc = tokens
        .iter()
        .any(|t| t.rsplit('/').next().unwrap_or(t) == "tsc");
    has_tsc && !tokens.iter().any(|t| t == "--noEmit")
}

fn script_invokes_node_test(script: &str) -> bool {
    let tokens = tokenize_shell_words(script);
    tokens
        .iter()
        .any(|t| t.rsplit('/').next().unwrap_or(t) == "node")
        && tokens.iter().any(|t| t == "--test")
}

/// Extracts validated compiled test targets (e.g. `dist/` or `dist/**/*.test.js`) from a
/// `node --test ...` script. Rejects shell metacharacters, `..`, and raw `.ts` source targets.
fn compiled_node_test_targets(script: &str) -> Option<String> {
    let tokens = tokenize_shell_words(script);
    let node_idx = tokens
        .iter()
        .position(|t| t.rsplit('/').next().unwrap_or(t) == "node")?;
    let tail = &tokens[node_idx + 1..];
    if !tail.iter().any(|t| t == "--test") {
        return None;
    }
    let mut targets = Vec::new();
    let mut skip_next = false;
    for tok in tail {
        if skip_next {
            skip_next = false;
            continue;
        }
        if matches!(tok.as_str(), "&&" | "||" | ";" | "|") {
            break;
        }
        if matches!(
            tok.as_str(),
            "--test-reporter"
                | "--test-name-pattern"
                | "--import"
                | "--require"
                | "-r"
                | "--loader"
        ) {
            skip_next = true;
            continue;
        }
        if tok.starts_with('-') {
            continue;
        }
        if !is_safe_compiled_target(tok) {
            return None;
        }
        targets.push(tok.clone());
    }
    (!targets.is_empty()).then(|| targets.join(" "))
}

fn is_safe_compiled_target(tok: &str) -> bool {
    !tok.is_empty()
        && !tok.starts_with('-')
        && !tok.starts_with('/')
        && !tok.ends_with(".ts")
        && !tok.ends_with(".tsx")
        && !tok.ends_with(".mts")
        && !tok.ends_with(".cts")
        && !tok.split('/').any(|seg| seg == "..")
        && tok
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-*".contains(c))
}

fn tokenize_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '\'' || c == '"' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None if c == '&' && chars.peek() == Some(&'&') => {
                chars.next();
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push("&&".into());
            }
            None if c == ';' || c == '|' => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
                out.push(c.to_string());
            }
            None => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn parse_node_major(raw: &str) -> Option<u32> {
    let line = raw
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let trimmed = line.strip_prefix('v').unwrap_or(line);
    let major_str = trimmed.split('.').next()?;
    if major_str.is_empty() || !major_str.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    major_str.parse().ok()
}

fn engines_excludes_node22(constraint: &str) -> bool {
    let trimmed = constraint.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Reject explicit pinned versions or upper-bounded ranges strictly below Node 20/22.
    if let Some(major) = parse_node_major(trimmed.trim_end_matches(".x").trim_end_matches(".*")) {
        return major < 20;
    }
    if let Some(rest) = trimmed.strip_prefix('<') {
        let exclusive = !rest.starts_with('=');
        let ver = rest.trim_start_matches(['=', ' ']);
        if let Some(major) = parse_node_major(ver) {
            return if exclusive { major <= 22 } else { major < 22 };
        }
    }
    false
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

/// Grading script for one gate run: for Python and Node `Pristine` checks (where `test.patch`
/// is empty), scopes `spec` to pre-existing tests (or runs `pytest --version` for Python when
/// every test file in `scope` is newly created) so missing new files or unrelated repo directories
/// do not fail discovery/collection.
pub fn gate_eval_script(
    spec: &EnvSpec,
    is_pristine: bool,
    test_patch: &str,
    scope: &[String],
    default_script: &str,
) -> Result<String, diff::DiffError> {
    if !is_pristine {
        return Ok(default_script.to_string());
    }
    match spec.language {
        Language::Python => {
            let pristine_scope = python_pristine_scope(test_patch, scope)?;
            if pristine_scope.is_empty() {
                Ok("#!/bin/bash\nset -uo pipefail\ncd /testbed\npytest --version\n".to_string())
            } else {
                Ok(eval_script(spec, &pristine_scope))
            }
        }
        Language::Node => {
            let pristine_scope = node_pristine_scope(test_patch, scope)?;
            Ok(eval_script(spec, &pristine_scope))
        }
        Language::Rust => Ok(default_script.to_string()),
    }
}

/// Resolves a Node.js test scope from the task's `test_patch`, falling back safely to empty
/// (which runs `node --test --test-reporter=tap` without positional path args).
///
/// Deleted files, helper/fixture/mock/support files, non-JS/TS files, `.d.ts` declarations, and
/// malformed or shell-unsafe paths are excluded. Explicit test filenames (`*.test.*`, `*.spec.*`)
/// take precedence over runnable JS/TS test files inside `__tests__/`.
pub fn node_test_scope(test_patch: &str) -> Result<Vec<String>, diff::DiffError> {
    resolve_node_test_scope(test_patch, None)
}

/// Resolves a Node.js test scope restricted to extensions supported by `spec`'s Stage 2 runtime
/// configuration.
///
/// - Compiled `tsc` specs (whose `test_cmd` targets compiled output rather than `{scope}`) return
///   an empty scope so raw `.ts` paths are not injected.
/// - Plain JS specs allow only `.js`, `.mjs`, `.cjs`.
/// - Native Node 22 TypeScript (`--experimental-strip-types`) and `ts-node` specs allow `.js`,
///   `.mjs`, `.cjs`, `.ts`, `.mts`, `.cts` (excluding `.jsx` and `.tsx`).
/// - `tsx` loader specs allow all 8 JS/TS extensions including `.jsx` and `.tsx`.
pub fn node_test_scope_for(
    spec: &EnvSpec,
    test_patch: &str,
) -> Result<Vec<String>, diff::DiffError> {
    if !spec.test_cmd.contains("{scope}") {
        let _ = diff::parse_unified(test_patch)?;
        return Ok(Vec::new());
    }
    resolve_node_test_scope(test_patch, Some(spec))
}

fn resolve_node_test_scope(
    test_patch: &str,
    spec: Option<&EnvSpec>,
) -> Result<Vec<String>, diff::DiffError> {
    let files = diff::parse_unified(test_patch)?;
    let candidates: Vec<&str> = files
        .iter()
        .filter(|f| f.new_path.is_some())
        .map(diff::FileDiff::path)
        .filter(|p| {
            is_safe_node_scope_path(p)
                && diff::is_node_test_path(p)
                && spec.is_none_or(|s| node_spec_supports_path(s, p))
        })
        .collect();

    let mut scope: Vec<String> = candidates
        .iter()
        .copied()
        .filter(|p| diff::is_node_test_filename(p))
        .map(str::to_string)
        .collect();
    if scope.is_empty() {
        scope = candidates.into_iter().map(str::to_string).collect();
    }
    scope.sort();
    scope.dedup();
    Ok(scope)
}

fn node_spec_supports_path(spec: &EnvSpec, path: &str) -> bool {
    let Some(ext) = diff::node_extension(path) else {
        return false;
    };
    if spec.test_cmd.contains("--import tsx") {
        return matches!(
            ext,
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts"
        );
    }
    if spec.test_cmd.contains("--experimental-strip-types") || spec.test_cmd.contains("ts-node") {
        return matches!(ext, "js" | "mjs" | "cjs" | "ts" | "mts" | "cts");
    }
    matches!(ext, "js" | "mjs" | "cjs")
}

/// Scope for the Node.js `Setup::Pristine` gate run (where `test.patch` is not applied).
///
/// Filters `scope` down to paths that already existed at that path at the base commit (excluding
/// newly created files and rename destinations) so `node --test` does not fail on missing files.
/// Falls back to an empty scope when none of `scope` existed at the base commit.
pub fn node_pristine_scope(
    test_patch: &str,
    scope: &[String],
) -> Result<Vec<String>, diff::DiffError> {
    let files = diff::parse_unified(test_patch)?;
    let non_base_paths: Vec<&str> = files
        .iter()
        .filter_map(|f| {
            let new_path = f.new_path.as_deref()?;
            (f.old_path.as_deref() != Some(new_path)).then_some(new_path)
        })
        .collect();
    let existing: Vec<String> = scope
        .iter()
        .filter(|p| !non_base_paths.contains(&p.as_str()))
        .cloned()
        .collect();
    Ok(existing)
}

fn is_safe_node_scope_path(path: &str) -> bool {
    diff::is_safe_repo_path(path)
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-@".contains(c))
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
        assert!(propose("o/r", &["go.mod".into()], None).is_none());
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

    #[test]
    fn detects_node_with_package_json_and_preserves_precedence() {
        let files = |entries: &[&str]| -> Vec<String> {
            entries.iter().map(|s| (*s).to_string()).collect()
        };

        assert_eq!(DEFAULT_NODE_IMAGE, "node:22-bookworm-slim");
        assert_eq!(
            serde_json::to_string(&Language::Node).expect("serialize node"),
            "\"node\""
        );
        assert_eq!(
            serde_json::from_str::<Language>("\"node\"").expect("deserialize node"),
            Language::Node
        );

        // Node project with package.json only.
        assert_eq!(
            detect_language(&files(&["package.json"])),
            Some(Language::Node)
        );
        // Valid Node project with lockfile, sources, tests, and config.
        assert_eq!(
            detect_language(&files(&[
                "README.md",
                "package.json",
                "package-lock.json",
                "tsconfig.json",
                "src",
                "test",
            ])),
            Some(Language::Node)
        );

        // Rust and Python detection remain unchanged.
        assert_eq!(
            detect_language(&files(&["Cargo.toml", "src"])),
            Some(Language::Rust)
        );
        for py_meta in [
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
        ] {
            assert_eq!(detect_language(&files(&[py_meta])), Some(Language::Python));
        }

        // Mixed-language precedence: Rust > Python > Node.
        assert_eq!(
            detect_language(&files(&["package.json", "Cargo.toml"])),
            Some(Language::Rust)
        );
        assert_eq!(
            detect_language(&files(&["package.json", "pyproject.toml", "Cargo.toml"])),
            Some(Language::Rust)
        );
        for py_meta in [
            "pyproject.toml",
            "setup.py",
            "setup.cfg",
            "requirements.txt",
        ] {
            assert_eq!(
                detect_language(&files(&["package.json", py_meta])),
                Some(Language::Python)
            );
        }

        // Empty repository.
        assert_eq!(detect_language(&[]), None);

        // Bare .js and .ts files without package.json must not classify as Node.
        assert_eq!(
            detect_language(&files(&[
                "index.js",
                "app.mjs",
                "util.cjs",
                "component.jsx"
            ])),
            None
        );
        assert_eq!(
            detect_language(&files(&[
                "index.ts",
                "app.mts",
                "util.cts",
                "component.tsx"
            ])),
            None
        );

        // Missing package.json despite Node-adjacent files.
        assert_eq!(
            detect_language(&files(&[
                "package-lock.json",
                "tsconfig.json",
                "node_modules",
                ".nvmrc",
                ".node-version",
                "README.md",
            ])),
            None
        );

        // Invalid or incomplete root file listings.
        assert_eq!(
            detect_language(&files(&[
                "",
                "   ",
                "./package.json",
                "/package.json",
                "subdir/package.json",
                "packages/web/package.json",
                "package.json.bak",
                "package.json/",
                "PACKAGE.JSON",
                "package",
            ])),
            None
        );

        // Stage 2 proposes a safe default Node spec from root `package.json`.
        let node_spec = propose("o/node", &files(&["package.json"]), None).expect("node spec");
        assert_eq!(node_spec.language, Language::Node);
        assert_eq!(node_spec.toolchain_image, DEFAULT_NODE_IMAGE);
        assert_eq!(node_spec.log_parser, LogParserKind::Node);
        assert_eq!(node_spec.log_parser.swebench_name(), "parse_log_node");
        assert_eq!(node_spec.setup, vec!["npm install"]);
        assert_eq!(node_spec.build_cmd, "true");
        assert_eq!(
            node_spec.test_cmd,
            "node --test --test-reporter=tap {scope}"
        );
    }

    #[test]
    fn proposes_node_npm_install_and_ci_from_lockfile_compatibility() {
        let root_with_lock = vec!["package.json".into(), "package-lock.json".into()];
        let pkg_json = r#"{
            "name": "sample-node-app",
            "version": "1.2.0",
            "dependencies": { "zod": "^3.23.8" },
            "devDependencies": { "c8": "^10.1.2" },
            "scripts": { "test": "node --test" }
        }"#;
        let compatible_lock = r#"{
            "name": "sample-node-app",
            "version": "1.2.0",
            "lockfileVersion": 3,
            "requires": true,
            "packages": {
                "": {
                    "name": "sample-node-app",
                    "version": "1.2.0",
                    "dependencies": { "zod": "^3.23.8" },
                    "devDependencies": { "c8": "^10.1.2" }
                }
            }
        }"#;

        let ci_spec = propose_node(
            "o/app",
            &root_with_lock,
            &NodeProjectMetadata {
                package_json: Some(pkg_json),
                package_lock_json: Some(compatible_lock),
                ..Default::default()
            },
        )
        .expect("compatible lockfile");
        assert_eq!(ci_spec.toolchain_image, DEFAULT_NODE_IMAGE);
        assert_eq!(ci_spec.setup, vec!["npm ci"]);
        assert_eq!(ci_spec.build_cmd, "true");
        assert_eq!(ci_spec.test_cmd, "node --test --test-reporter=tap {scope}");
        assert_eq!(ci_spec.log_parser, LogParserKind::Node);

        // Lockfile v2 is also supported when packages[""] matches.
        let lock_v2 = compatible_lock.replace("\"lockfileVersion\": 3", "\"lockfileVersion\": 2");
        let v2_spec = propose_node(
            "o/app",
            &root_with_lock,
            &NodeProjectMetadata {
                package_json: Some(pkg_json),
                package_lock_json: Some(&lock_v2),
                ..Default::default()
            },
        )
        .expect("v2 lockfile");
        assert_eq!(v2_spec.setup, vec!["npm ci"]);

        // Missing lockfile -> `npm install`.
        let missing_lock = propose_node(
            "o/app",
            &["package.json".into()],
            &NodeProjectMetadata {
                package_json: Some(pkg_json),
                ..Default::default()
            },
        )
        .expect("missing lockfile");
        assert_eq!(missing_lock.setup, vec!["npm install"]);

        // Uninspected lockfile (listed in root_files, contents None) -> must NOT assume `npm ci`.
        let uninspected_lock = propose_node(
            "o/app",
            &root_with_lock,
            &NodeProjectMetadata {
                package_json: Some(pkg_json),
                package_lock_json: None,
                ..Default::default()
            },
        )
        .expect("uninspected lockfile falls back");
        assert_eq!(uninspected_lock.setup, vec!["npm install"]);

        // Incompatible lockfiles: legacy v1, missing root package, name mismatch, dep drift, bad JSON.
        let bad_locks = [
            "",
            "{not valid json",
            "[]",
            r#"{"name":"sample-node-app","lockfileVersion":1,"dependencies":{}}"#,
            r#"{"name":"sample-node-app","lockfileVersion":99,"packages":{"":{}}}"#,
            r#"{"name":"sample-node-app","lockfileVersion":3,"packages":{}}"#,
            r#"{"name":"other-pkg","lockfileVersion":3,"packages":{"":{"name":"other-pkg","dependencies":{"zod":"^3.23.8"},"devDependencies":{"c8":"^10.1.2"}}}}"#,
            r#"{"name":"sample-node-app","lockfileVersion":3,"packages":{"":{"name":"sample-node-app","dependencies":{"zod":"^3.0.0"},"devDependencies":{"c8":"^10.1.2"}}}}"#,
            r#"{"name":"sample-node-app","lockfileVersion":3,"packages":{"":{"name":"sample-node-app","dependencies":{"zod":"^3.23.8"}}}}"#,
        ];
        for bad in bad_locks {
            let spec = propose_node(
                "o/app",
                &root_with_lock,
                &NodeProjectMetadata {
                    package_json: Some(pkg_json),
                    package_lock_json: Some(bad),
                    ..Default::default()
                },
            )
            .expect("falls back to npm install on incompatible lockfile");
            assert_eq!(spec.setup, vec!["npm install"], "lock: {bad}");
        }
    }

    #[test]
    fn proposes_node_scripts_cjs_esm_and_rejects_empty_or_invalid_metadata() {
        let root = vec!["package.json".into()];

        // Missing test script and missing build script.
        let minimal = propose_node(
            "o/min",
            &root,
            &NodeProjectMetadata {
                package_json: Some(r#"{"name": "minimal"}"#),
                ..Default::default()
            },
        )
        .expect("minimal package.json");
        assert_eq!(minimal.build_cmd, "true");
        assert_eq!(minimal.test_cmd, "node --test --test-reporter=tap {scope}");

        // Empty JSON object `{}` (valid, no scripts).
        let empty_obj = propose_node(
            "o/empty-obj",
            &root,
            &NodeProjectMetadata {
                package_json: Some("{}"),
                ..Default::default()
            },
        )
        .expect("empty object");
        assert_eq!(empty_obj.build_cmd, "true");
        assert_eq!(
            empty_obj.test_cmd,
            "node --test --test-reporter=tap {scope}"
        );

        // npm init placeholder test script + present build script.
        let with_build_only = propose_node(
            "o/build-only",
            &root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "build-only",
                        "scripts": {
                            "build": "node scripts/bundle.mjs",
                            "test": "echo \"Error: no test specified\" && exit 1"
                        }
                    }"#,
                ),
                ..Default::default()
            },
        )
        .expect("build script + placeholder test");
        assert_eq!(with_build_only.build_cmd, "npm run build");
        assert_eq!(
            with_build_only.test_cmd,
            "node --test --test-reporter=tap {scope}"
        );

        // CommonJS configuration.
        let cjs = propose_node(
            "o/cjs",
            &root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{"name":"cjs","type":"commonjs","scripts":{"test":"node --test"}}"#,
                ),
                ..Default::default()
            },
        )
        .expect("commonjs");
        assert_eq!(cjs.test_cmd, "node --test --test-reporter=tap {scope}");

        // ESM configuration.
        let esm = propose_node(
            "o/esm",
            &root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{"name":"esm","type":"module","scripts":{"test":"node --test test/"}}"#,
                ),
                ..Default::default()
            },
        )
        .expect("esm");
        assert_eq!(esm.test_cmd, "node --test --test-reporter=tap {scope}");

        // Empty or invalid package.json metadata must return None without panicking.
        for bad_pkg in [
            "",
            "   \n\t",
            "{broken",
            "[]",
            "null",
            "\"string\"",
            r#"{"scripts": []}"#,
            r#"{"type": "amd"}"#,
            r#"{"dependencies": "bad"}"#,
            r#"{"dependencies": {"shared": "workspace:*"}}"#,
            r#"{"packageManager": "pnpm@9.1.0"}"#,
            r#"{"scripts": {"build": "vite --watch"}}"#,
            r#"{"scripts": {"test": "jest"}}"#,
            r#"{"scripts": {"test": "vitest run"}}"#,
            r#"{"scripts": {"test": "mocha"}}"#,
            r#"{"name": "has-jest-dep", "devDependencies": {"jest": "^29.7.0"}}"#,
        ] {
            assert!(
                propose_node(
                    "o/bad",
                    &root,
                    &NodeProjectMetadata {
                        package_json: Some(bad_pkg),
                        ..Default::default()
                    },
                )
                .is_none(),
                "expected None for {bad_pkg}"
            );
        }

        // Missing package.json in root_files -> None even if metadata was provided.
        assert!(
            propose_node(
                "o/none",
                &["README.md".into()],
                &NodeProjectMetadata {
                    package_json: Some("{}"),
                    ..Default::default()
                },
            )
            .is_none()
        );
    }

    #[test]
    fn proposes_conservative_typescript_specs_and_rejects_missing_runtime_support() {
        let ts_root = vec!["package.json".into(), "tsconfig.json".into()];

        // 1. Node 22 native TypeScript (erasable syntax / noEmit, JSONC comments & trailing commas).
        let native_ts = propose_node(
            "o/ts-native",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-native",
                        "type": "module",
                        "scripts": {
                            "build": "tsc --noEmit",
                            "test": "node --experimental-strip-types --test"
                        },
                        "devDependencies": { "typescript": "^5.8.0" }
                    }"#,
                ),
                tsconfig_json: Some(
                    r#"{
                        // JSONC comment allowed in tsconfig.json
                        "compilerOptions": {
                            "target": "ES2022",
                            "module": "NodeNext",
                            "noEmit": true,
                        },
                    }"#,
                ),
                ..Default::default()
            },
        )
        .expect("native TS");
        assert_eq!(native_ts.build_cmd, "npm run build");
        assert_eq!(
            native_ts.test_cmd,
            "node --experimental-strip-types --test --test-reporter=tap {scope}"
        );

        // 2. Project-configured local `tsx` loader.
        let tsx_spec = propose_node(
            "o/ts-tsx",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-tsx",
                        "type": "module",
                        "scripts": { "test": "tsx --test" },
                        "devDependencies": { "tsx": "^4.19.0", "typescript": "^5.7.0" }
                    }"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"target":"ES2022"}}"#),
                ..Default::default()
            },
        )
        .expect("tsx loader");
        assert_eq!(tsx_spec.build_cmd, "true");
        assert_eq!(
            tsx_spec.test_cmd,
            "node --import tsx --test --test-reporter=tap {scope}"
        );

        // 3. Project-configured local `ts-node` (CJS and ESM).
        let ts_node_cjs = propose_node(
            "o/ts-node-cjs",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-node-cjs",
                        "scripts": { "test": "node --require ts-node/register --test" },
                        "devDependencies": { "ts-node": "^10.9.2", "typescript": "^5.7.0" }
                    }"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"module":"commonjs"}}"#),
                ..Default::default()
            },
        )
        .expect("ts-node cjs");
        assert_eq!(
            ts_node_cjs.test_cmd,
            "node --require ts-node/register --test --test-reporter=tap {scope}"
        );

        let ts_node_esm = propose_node(
            "o/ts-node-esm",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-node-esm",
                        "type": "module",
                        "scripts": { "test": "node --loader ts-node/esm --test" },
                        "devDependencies": { "ts-node": "^10.9.2", "typescript": "^5.7.0" }
                    }"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"module":"NodeNext"}}"#),
                ..Default::default()
            },
        )
        .expect("ts-node esm");
        assert_eq!(
            ts_node_esm.test_cmd,
            "node --loader ts-node/esm --test --test-reporter=tap {scope}"
        );

        // 4. Compiled TypeScript (`tsc` build + `node --test` against compiled `dist/`).
        let compiled_ts = propose_node(
            "o/ts-compiled",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-compiled",
                        "scripts": {
                            "build": "tsc",
                            "test": "node --test dist/test/*.test.js"
                        },
                        "devDependencies": { "typescript": "^5.7.0" }
                    }"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"outDir":"dist"}}"#),
                ..Default::default()
            },
        )
        .expect("compiled tsc");
        assert_eq!(compiled_ts.build_cmd, "npm run build");
        assert_eq!(
            compiled_ts.test_cmd,
            "node --test --test-reporter=tap dist/test/*.test.js"
        );

        // 5. Unsupported / missing TypeScript runtime support must return None.
        // Uninspected tsconfig.json without metadata.
        assert!(propose("o/ts-unknown", &ts_root, None).is_none());

        // Unsupported tsconfig features without explicit loader/compiler.
        for bad_tsconfig in [
            "{broken",
            r#"{"compilerOptions":{"jsx":"react-jsx"}}"#,
            r#"{"compilerOptions":{"experimentalDecorators":true}}"#,
            r#"{"compilerOptions":{"emitDecoratorMetadata":true}}"#,
            r#"{"compilerOptions":{"baseUrl":"src","paths":{"@/*":["*"]}}}"#,
            r#"{"compilerOptions":{"outDir":"dist"}}"#,
            r#"{"extends":"./tsconfig.base.json"}"#,
        ] {
            assert!(
                propose_node(
                    "o/ts-unsupported",
                    &ts_root,
                    &NodeProjectMetadata {
                        package_json: Some(r#"{"name":"ts-app"}"#),
                        tsconfig_json: Some(bad_tsconfig),
                        ..Default::default()
                    },
                )
                .is_none(),
                "expected None for tsconfig: {bad_tsconfig}"
            );
        }

        // Script uses `tsx` without `tsx` in package.json deps -> must not invent/globally install loader.
        assert!(
            propose_node(
                "o/missing-tsx-dep",
                &ts_root,
                &NodeProjectMetadata {
                    package_json: Some(r#"{"name":"missing-tsx","scripts":{"test":"tsx --test"}}"#),
                    tsconfig_json: Some("{}"),
                    ..Default::default()
                },
            )
            .is_none()
        );

        // Script uses `ts-node/register` under `"type": "module"` -> incompatible CJS loader.
        assert!(
            propose_node(
                "o/ts-node-esm-mismatch",
                &ts_root,
                &NodeProjectMetadata {
                    package_json: Some(
                        r#"{
                            "name": "mismatch",
                            "type": "module",
                            "scripts": { "test": "node --require ts-node/register --test" },
                            "devDependencies": { "ts-node": "^10.9.2" }
                        }"#
                    ),
                    tsconfig_json: Some("{}"),
                    ..Default::default()
                },
            )
            .is_none()
        );

        // Script uses `ts-node` without `ts-node` in package.json deps -> must not invent loader.
        assert!(
            propose_node(
                "o/missing-ts-node-dep",
                &ts_root,
                &NodeProjectMetadata {
                    package_json: Some(
                        r#"{
                            "name": "missing-ts-node",
                            "scripts": { "test": "node --require ts-node/register --test" }
                        }"#
                    ),
                    tsconfig_json: Some("{}"),
                    ..Default::default()
                },
            )
            .is_none()
        );

        // Node < 22 pinned in .node-version lacks native TS type-stripping.
        assert!(
            propose_node(
                "o/node20-ts",
                &ts_root,
                &NodeProjectMetadata {
                    package_json: Some(r#"{"name":"node20-ts"}"#),
                    tsconfig_json: Some(r#"{"compilerOptions":{"noEmit":true}}"#),
                    node_version: Some("v20.11.0\n"),
                    ..Default::default()
                },
            )
            .is_none()
        );

        // Compiled TS test script trying to inject shell metacharacters or raw `.ts` paths.
        assert!(
            propose_node(
                "o/ts-unsafe-target",
                &ts_root,
                &NodeProjectMetadata {
                    package_json: Some(
                        r#"{
                            "name": "unsafe",
                            "scripts": { "build": "tsc", "test": "node --test dist/$(whoami).js" },
                            "devDependencies": { "typescript": "^5.7.0" }
                        }"#
                    ),
                    tsconfig_json: Some(r#"{"compilerOptions":{"outDir":"dist"}}"#),
                    ..Default::default()
                },
            )
            .is_none()
        );
    }

    #[test]
    fn resolves_node_test_scope_pristine_scope_and_gate_scripts() {
        // Added + modified + renamed + deleted + helper + unsafe paths.
        let mixed = "\
diff --git a/test/existing.test.js b/test/existing.test.js
--- a/test/existing.test.js
+++ b/test/existing.test.js
@@ -1 +1 @@
-test('a', () => {});
+test('a', () => { assert.ok(true); });
diff --git a/src/__tests__/added.spec.mjs b/src/__tests__/added.spec.mjs
new file mode 100644
--- /dev/null
+++ b/src/__tests__/added.spec.mjs
@@ -0,0 +1 @@
+test('b', () => {});
diff --git a/test/old_name.test.cjs b/test/renamed.test.cjs
similarity index 100%
rename from test/old_name.test.cjs
rename to test/renamed.test.cjs
diff --git a/test/deleted.test.js b/test/deleted.test.js
deleted file mode 100644
--- a/test/deleted.test.js
+++ /dev/null
@@ -1 +0,0 @@
-test('gone', () => {});
diff --git a/src/__tests__/helpers.js b/src/__tests__/helpers.js
--- a/src/__tests__/helpers.js
+++ b/src/__tests__/helpers.js
@@ -1 +1 @@
+export const x = 1;
diff --git a/src/__tests__/plain.js b/src/__tests__/plain.js
--- a/src/__tests__/plain.js
+++ b/src/__tests__/plain.js
@@ -1 +1 @@
+test('dunder', () => {});
";
        let scope = node_test_scope(mixed).expect("scope");
        // Explicit *.test.* / *.spec.* take precedence over non-explicit __tests__/plain.js,
        // and deleted/helper files are excluded.
        assert_eq!(
            scope,
            vec![
                "src/__tests__/added.spec.mjs",
                "test/existing.test.js",
                "test/renamed.test.cjs"
            ]
        );
        // Pristine excludes newly added AND renamed-into destinations.
        assert_eq!(
            node_pristine_scope(mixed, &scope).expect("pristine"),
            vec!["test/existing.test.js"]
        );

        // Fallback to non-explicit __tests__/ JS/TS test files when no *.test.*/*.spec.* exists.
        let dunder_only = "\
diff --git a/__tests__/helpers/setup.js b/__tests__/helpers/setup.js
--- a/__tests__/helpers/setup.js
+++ b/__tests__/helpers/setup.js
@@ -1 +1 @@
+export const s = 1;
diff --git a/__tests__/router.js b/__tests__/router.js
--- a/__tests__/router.js
+++ b/__tests__/router.js
@@ -1 +1 @@
+test('router', () => {});
";
        assert_eq!(
            node_test_scope(dunder_only).expect("dunder scope"),
            vec!["__tests__/router.js"]
        );

        // Only new/deleted/helper/unsafe paths -> empty fallback (`node --test --test-reporter=tap`).
        let only_new = "\
diff --git a/math.test.js b/math.test.js
new file mode 100644
--- /dev/null
+++ b/math.test.js
@@ -0,0 +1 @@
+test('root', () => {});
";
        let new_scope = node_test_scope(only_new).expect("root new");
        assert_eq!(new_scope, vec!["math.test.js"]);
        assert!(
            node_pristine_scope(only_new, &new_scope)
                .expect("pristine empty")
                .is_empty()
        );

        let unsafe_and_non_test = "\
diff --git a/../escape.test.js b/../escape.test.js
--- a/../escape.test.js
+++ b/../escape.test.js
@@ -0,0 +1 @@
+test('x', () => {});
diff --git a/has space/a.test.js b/has space/a.test.js
--- a/has space/a.test.js
+++ b/has space/a.test.js
@@ -0,0 +1 @@
+test('x', () => {});
diff --git a/bad;rm.test.js b/bad;rm.test.js
--- a/bad;rm.test.js
+++ b/bad;rm.test.js
@@ -0,0 +1 @@
+test('x', () => {});
diff --git a/src/app.js b/src/app.js
--- a/src/app.js
+++ b/src/app.js
@@ -1 +1 @@
+export const y = 1;
diff --git a/__tests__/fixtures/user.json b/__tests__/fixtures/user.json
--- a/__tests__/fixtures/user.json
+++ b/__tests__/fixtures/user.json
@@ -1 +1 @@
+{}
";
        assert!(
            node_test_scope(unsafe_and_non_test)
                .expect("unsafe falls back")
                .is_empty()
        );
        assert!(node_test_scope("").expect("empty").is_empty());

        // `gate_eval_script` scopes Node pristine runs and collapses empty `{scope}` cleanly.
        let js_spec = propose("o/js", &["package.json".into()], None).expect("js");
        let default_script = eval_script(&js_spec, &new_scope);
        assert!(default_script.contains("node --test --test-reporter=tap math.test.js\n"));
        let pristine_script =
            gate_eval_script(&js_spec, true, only_new, &new_scope, &default_script)
                .expect("pristine script");
        assert!(pristine_script.contains("node --test --test-reporter=tap\n"));
        assert!(!pristine_script.contains("math.test.js"));
        assert_eq!(
            gate_eval_script(&js_spec, false, only_new, &new_scope, &default_script).unwrap(),
            default_script
        );
    }

    #[test]
    fn node_test_scope_for_respects_stage2_js_and_ts_capabilities() {
        let ts_patch = "\
diff --git a/test/unit.test.js b/test/unit.test.js
--- a/test/unit.test.js
+++ b/test/unit.test.js
@@ -1 +1 @@
+test('js', () => {});
diff --git a/test/unit.test.ts b/test/unit.test.ts
--- a/test/unit.test.ts
+++ b/test/unit.test.ts
@@ -1 +1 @@
+test('ts', () => {});
diff --git a/test/widget.test.tsx b/test/widget.test.tsx
--- a/test/widget.test.tsx
+++ b/test/widget.test.tsx
@@ -1 +1 @@
+test('tsx', () => {});
diff --git a/test/view.test.jsx b/test/view.test.jsx
--- a/test/view.test.jsx
+++ b/test/view.test.jsx
@@ -1 +1 @@
+test('jsx', () => {});
";

        // Plain JS spec excludes .ts, .tsx, .jsx.
        let js_spec = propose("o/js", &["package.json".into()], None).expect("js");
        assert_eq!(
            node_test_scope_for(&js_spec, ts_patch).expect("js scope"),
            vec!["test/unit.test.js"]
        );

        // Native Node 22 TS allows .js and .ts/.mts/.cts, excludes .tsx and .jsx.
        let native_ts = propose_node(
            "o/ts",
            &["package.json".into(), "tsconfig.json".into()],
            &NodeProjectMetadata {
                package_json: Some(r#"{"name":"ts","type":"module"}"#),
                tsconfig_json: Some(r#"{"compilerOptions":{"noEmit":true}}"#),
                ..Default::default()
            },
        )
        .expect("native ts");
        assert_eq!(
            node_test_scope_for(&native_ts, ts_patch).expect("native ts scope"),
            vec!["test/unit.test.js", "test/unit.test.ts"]
        );

        // `tsx` loader spec supports .jsx and .tsx too.
        let tsx_spec = propose_node(
            "o/tsx",
            &["package.json".into(), "tsconfig.json".into()],
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{"name":"tsx","scripts":{"test":"tsx --test"},"devDependencies":{"tsx":"^4.19.0"}}"#,
                ),
                tsconfig_json: Some("{}"),
                ..Default::default()
            },
        )
        .expect("tsx");
        assert_eq!(
            node_test_scope_for(&tsx_spec, ts_patch).expect("tsx scope"),
            vec![
                "test/unit.test.js",
                "test/unit.test.ts",
                "test/view.test.jsx",
                "test/widget.test.tsx",
            ]
        );

        // Compiled `tsc` spec (fixed `dist/` target, no `{scope}`) returns empty scope.
        let compiled_ts = propose_node(
            "o/tsc",
            &["package.json".into(), "tsconfig.json".into()],
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{"name":"tsc","scripts":{"build":"tsc","test":"node --test dist/"},"devDependencies":{"typescript":"^5.7.0"}}"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"outDir":"dist"}}"#),
                ..Default::default()
            },
        )
        .expect("compiled ts");
        assert!(
            node_test_scope_for(&compiled_ts, ts_patch)
                .expect("compiled scope")
                .is_empty()
        );
    }
}
