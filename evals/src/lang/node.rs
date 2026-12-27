//! Node.js (JavaScript and TypeScript) repositories: detection, npm setup, conservative
//! TypeScript support, test classification, and test scoping.

use std::collections::BTreeMap;

use serde_json::Value;

use crate::diff::{self, DiffError, FileDiff, SplitPatch};
use crate::lang::RepoFiles;
use crate::spec::{DEFAULT_MEMORY_MIB, EnvSpec, Language};
use crate::testlog::LogParserKind;

/// Default Node.js toolchain image when the repo pins none. Matches the platform's OpenCode
/// harness image (`node:22-bookworm-slim`).
pub const DEFAULT_NODE_IMAGE: &str = "node:22-bookworm-slim";

/// Test-file globs matching Node.js's `node --test` discovery plus `.spec.` conventions across
/// all supported JavaScript and TypeScript extensions.
pub const TEST_GLOBS: [&str; 48] = [
    "**/*.test.js",
    "**/*.spec.js",
    "**/*_test.js",
    "**/*-test.js",
    "**/test-*.js",
    "**/test.js",
    "**/*.test.jsx",
    "**/*.spec.jsx",
    "**/*_test.jsx",
    "**/*-test.jsx",
    "**/test-*.jsx",
    "**/test.jsx",
    "**/*.test.mjs",
    "**/*.spec.mjs",
    "**/*_test.mjs",
    "**/*-test.mjs",
    "**/test-*.mjs",
    "**/test.mjs",
    "**/*.test.cjs",
    "**/*.spec.cjs",
    "**/*_test.cjs",
    "**/*-test.cjs",
    "**/test-*.cjs",
    "**/test.cjs",
    "**/*.test.ts",
    "**/*.spec.ts",
    "**/*_test.ts",
    "**/*-test.ts",
    "**/test-*.ts",
    "**/test.ts",
    "**/*.test.tsx",
    "**/*.spec.tsx",
    "**/*_test.tsx",
    "**/*-test.tsx",
    "**/test-*.tsx",
    "**/test.tsx",
    "**/*.test.mts",
    "**/*.spec.mts",
    "**/*_test.mts",
    "**/*-test.mts",
    "**/test-*.mts",
    "**/test.mts",
    "**/*.test.cts",
    "**/*.spec.cts",
    "**/*_test.cts",
    "**/*-test.cts",
    "**/test-*.cts",
    "**/test.cts",
];

/// The manifest that makes a repository a Node.js project, at its root.
const MANIFEST: &str = "package.json";

/// Metadata files at the repo root whose contents [`detect`] inspects.
pub const METADATA_FILES: [&str; 5] = [
    "package.json",
    "package-lock.json",
    "tsconfig.json",
    ".node-version",
    ".nvmrc",
];

const NODE_DEP_SECTIONS: [&str; 4] = [
    "dependencies",
    "devDependencies",
    "optionalDependencies",
    "peerDependencies",
];

const UNSUPPORTED_RUNNERS: [&str; 12] = [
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

const NODE_SUPPORT_DIRS: [&str; 22] = [
    "__mocks__",
    "mocks",
    "mock",
    "__fixtures__",
    "fixtures",
    "fixture",
    "__snapshots__",
    "snapshots",
    "helpers",
    "helper",
    "support",
    "utils",
    "util",
    "shared",
    "common",
    "setup",
    "stubs",
    "stub",
    "fakes",
    "fake",
    "testdata",
    "data",
];

const NODE_SUPPORT_STEMS: [&str; 42] = [
    "helper",
    "helpers",
    "testhelper",
    "testhelpers",
    "test_helper",
    "test-helper",
    "test_helpers",
    "test-helpers",
    "testutil",
    "testutils",
    "test_util",
    "test-util",
    "test_utils",
    "test-utils",
    "utils",
    "util",
    "fixture",
    "fixtures",
    "mock",
    "mocks",
    "stub",
    "stubs",
    "fake",
    "fakes",
    "support",
    "setup",
    "teardown",
    "setuptests",
    "setup_tests",
    "setup-tests",
    "globalsetup",
    "global_setup",
    "global-setup",
    "globalteardown",
    "global_teardown",
    "global-teardown",
    "common",
    "shared",
    "index",
    "types",
    "constants",
    "config",
];

const NODE_SUPPORT_AFFIXES: [&str; 10] = [
    "helper", "helpers", "fixture", "fixtures", "mock", "mocks", "stub", "fake", "support", "setup",
];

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

/// Whether `paths` (from the repo root) hold a `package.json` at the root.
pub fn is_project(paths: &[String]) -> bool {
    paths.iter().any(|f| f == MANIFEST)
}

/// The files among `paths` whose text [`detect`] needs.
pub fn files_to_read(paths: &[String]) -> Vec<String> {
    METADATA_FILES
        .iter()
        .filter(|f| paths.iter().any(|p| p == *f))
        .map(|f| (*f).to_string())
        .collect()
}

/// Proposes a Node.js [`EnvSpec`] from `files`, or `None` when the project uses an unsupported
/// package manager, test runner, Node version, or TypeScript configuration.
pub fn detect(repo: &str, files: &RepoFiles) -> Option<EnvSpec> {
    let node_version = files
        .text(".node-version")
        .filter(|t| !t.trim().is_empty())
        .or_else(|| files.text(".nvmrc"));
    propose(
        repo,
        &files.paths,
        &NodeProjectMetadata {
            package_json: files.text("package.json"),
            package_lock_json: files.text("package-lock.json"),
            tsconfig_json: files.text("tsconfig.json"),
            node_version,
        },
    )
}

/// Proposes an [`EnvSpec`] for a Node.js repository using `package.json`, `package-lock.json`,
/// `tsconfig.json`, and optional `.node-version`/`.nvmrc` metadata.
pub fn propose(
    repo: &str,
    root_files: &[String],
    metadata: &NodeProjectMetadata<'_>,
) -> Option<EnvSpec> {
    if !is_project(root_files) || has_non_npm_lockfile_only(root_files) {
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
        test_paths: TEST_GLOBS.iter().map(|&s| s.to_string()).collect(),
        log_parser: LogParserKind::Node,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
        project_dir: None,
    })
}

/// Whether a commit's test changes hold a runnable JS/TS test file (not deleted, and not only
/// helpers, fixtures, mocks, or metadata).
pub fn has_tests(split: &SplitPatch) -> bool {
    split
        .test
        .iter()
        .any(|f| f.new_path.is_some() && is_test_path(f.path()))
}

/// Resolves the Node.js test scope from `test_patch` for `spec`.
///
/// - Compiled `tsc` specs (whose `test_cmd` targets compiled output rather than `{scope}`) return
///   `Some(Vec::new())` when `test_patch` contains at least one runnable JS/TS test file.
/// - Other specs return the supported test files (`*.test.*`/`*.spec.*`/`*_test.*`/`*-test.*`/
///   `test-*.*`/`test.*` preferred over `test/`/`tests/`/`__tests__/` files) filtered to extensions
///   `spec` can execute, or `None` when none qualify.
pub fn test_scope(spec: &EnvSpec, test_patch: &str) -> Result<Option<Vec<String>>, DiffError> {
    if !spec.test_cmd.contains("{scope}") {
        let files = diff::parse_unified(test_patch)?;
        let has_test = files
            .iter()
            .filter(|f| f.new_path.is_some())
            .map(FileDiff::path)
            .any(|p| is_safe_scope_path(p) && is_test_path(p));
        return Ok(has_test.then(Vec::new));
    }
    let scope = resolve_test_scope(test_patch, Some(spec))?;
    Ok((!scope.is_empty()).then_some(scope))
}

/// Resolves a Node.js test scope without filtering by a specific `EnvSpec`'s TS mode.
pub fn node_test_scope(test_patch: &str) -> Result<Vec<String>, DiffError> {
    resolve_test_scope(test_patch, None)
}

fn resolve_test_scope(test_patch: &str, spec: Option<&EnvSpec>) -> Result<Vec<String>, DiffError> {
    let files = diff::parse_unified(test_patch)?;
    let candidates: Vec<&str> = files
        .iter()
        .filter(|f| f.new_path.is_some())
        .map(FileDiff::path)
        .filter(|p| {
            is_safe_scope_path(p)
                && is_test_path(p)
                && spec.is_none_or(|s| spec_supports_path(s, p))
        })
        .collect();

    let mut scope: Vec<String> = candidates
        .iter()
        .copied()
        .filter(|p| is_test_filename(p))
        .map(str::to_string)
        .collect();
    if scope.is_empty() {
        scope = candidates.into_iter().map(str::to_string).collect();
    }
    scope.sort();
    scope.dedup();
    Ok(scope)
}

fn spec_supports_path(spec: &EnvSpec, path: &str) -> bool {
    let Some(ext) = extension(path) else {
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

/// Whether `path` is a safe repo-relative path for classification (not empty, not absolute,
/// no leading `-`, no backslashes/control chars, no `.` or `..` segments).
pub fn is_safe_repo_path(path: &str) -> bool {
    !path.is_empty()
        && !path.starts_with('-')
        && !path.starts_with('/')
        && !path.contains('\\')
        && !path.chars().any(char::is_control)
        && path
            .split('/')
            .all(|seg| !seg.is_empty() && seg != "." && seg != "..")
}

fn is_safe_scope_path(path: &str) -> bool {
    is_safe_repo_path(path)
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-@".contains(c))
}

/// Returns the supported JS/TS extension (`js`, `jsx`, `mjs`, `cjs`, `ts`, `tsx`, `mts`, `cts`),
/// excluding TypeScript declaration files (`.d.ts`, `.d.mts`, `.d.cts`).
pub fn extension(path: &str) -> Option<&'static str> {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name.ends_with(".d.ts") || name.ends_with(".d.mts") || name.ends_with(".d.cts") {
        return None;
    }
    ["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"]
        .into_iter()
        .find(|&ext| {
            name.strip_suffix(ext)
                .is_some_and(|rest| rest.ends_with('.'))
        })
}

/// Rejects repos that commit only a non-npm lockfile (`pnpm`, `yarn`, or `bun`) with no
/// `package-lock.json`, since container setup runs `npm install`/`npm ci` and would ignore them.
fn has_non_npm_lockfile_only(root_files: &[String]) -> bool {
    !root_files.iter().any(|f| f == "package-lock.json")
        && root_files.iter().any(|f| {
            matches!(
                f.as_str(),
                "pnpm-lock.yaml" | "yarn.lock" | "bun.lock" | "bun.lockb"
            )
        })
}

/// Ignores vendor/VCS trees anywhere and build/cache trees unless nested *inside* a test directory
/// (`tests/build/...` stays testable, while compiled `dist/test/...` outputs stay ignored).
fn in_ignored_dir(path: &str) -> bool {
    let Some((dir_part, _)) = path.rsplit_once('/') else {
        return false;
    };
    let mut saw_test_dir = false;
    for dir in dir_part.split('/') {
        if matches!(dir, "node_modules" | ".git") {
            return true;
        }
        if matches!(dir, "__tests__" | "tests" | "test") {
            saw_test_dir = true;
            continue;
        }
        if !saw_test_dir
            && matches!(
                dir,
                "dist" | "build" | "out" | "coverage" | ".next" | ".nuxt" | ".turbo" | ".cache"
            )
        {
            return true;
        }
    }
    false
}

/// Whether `path`'s filename matches an explicit JS/TS test pattern (`*.test.<ext>`,
/// `*.spec.<ext>`, `*_test.<ext>`, `*-test.<ext>`, `test-*.<ext>`, or `test.<ext>`).
pub fn is_test_filename(path: &str) -> bool {
    if !is_safe_repo_path(path) || in_ignored_dir(path) {
        return false;
    }
    let Some(ext) = extension(path) else {
        return false;
    };
    let name = path.rsplit('/').next().unwrap_or(path);
    let stem = &name[..name.len() - ext.len() - 1];
    stem == "test"
        || stem
            .strip_prefix("test-")
            .is_some_and(|suffix| !suffix.is_empty())
        || stem
            .strip_suffix(".test")
            .or_else(|| stem.strip_suffix(".spec"))
            .or_else(|| stem.strip_suffix("_test"))
            .or_else(|| stem.strip_suffix("-test"))
            .is_some_and(|prefix| !prefix.is_empty())
}

/// Matches files placed under standard JS/TS test directories (`test/`, `tests/`, `__tests__/`).
fn in_tests_dir(path: &str) -> bool {
    path.rsplit_once('/').is_some_and(|(dir_part, _)| {
        dir_part
            .split('/')
            .any(|seg| matches!(seg, "__tests__" | "tests" | "test"))
    })
}

/// Checks `kw_` / `_kw` / `kw-` / `-kw` / `kw.` / `.kw` affixes without allocating strings.
fn has_support_affix(lower: &str, kw: &str) -> bool {
    lower
        .strip_prefix(kw)
        .is_some_and(|rest| rest.starts_with(['_', '-', '.']))
        || lower
            .strip_suffix(kw)
            .is_some_and(|rest| rest.ends_with(['_', '-', '.']))
}

/// Excludes shared helpers, mocks, fixtures, configs, and index barrels inside test folders so
/// modifying test utilities alone does not trigger `has_tests` or run them as standalone suites.
fn is_support_file_in_tests_dir(path: &str) -> bool {
    let Some((dir_part, name)) = path.rsplit_once('/') else {
        return true;
    };
    if dir_part
        .split('/')
        .any(|d| NODE_SUPPORT_DIRS.iter().any(|&s| d.eq_ignore_ascii_case(s)))
    {
        return true;
    }
    let Some(ext) = extension(path) else {
        return true;
    };
    let stem = &name[..name.len() - ext.len() - 1];
    let lower = stem.to_ascii_lowercase();
    if NODE_SUPPORT_STEMS.contains(&lower.as_str()) {
        return true;
    }
    if NODE_SUPPORT_AFFIXES
        .iter()
        .any(|&kw| has_support_affix(&lower, kw))
    {
        return true;
    }
    for prefix in [
        "mock",
        "helper",
        "fixture",
        "testHelper",
        "testUtil",
        "setup",
    ] {
        if let Some(rest) = stem.strip_prefix(prefix)
            && rest.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        {
            return true;
        }
    }
    false
}

/// Whether `path` classifies as an actual Node.js (JS/TS) test file.
///
/// Explicit test filenames (`*.test.*`, `*.spec.*`, `*_test.*`, `*-test.*`, `test-*.*`,
/// `test.*`) always qualify outside ignored vendor/build folders. Files inside `test/`, `tests/`,
/// or `__tests__/` qualify only when they have a supported JS/TS extension and are not helper,
/// fixture, mock, snapshot, or support modules.
pub fn is_test_path(path: &str) -> bool {
    if !is_safe_repo_path(path) || in_ignored_dir(path) || extension(path).is_none() {
        return false;
    }
    if is_test_filename(path) {
        return true;
    }
    in_tests_dir(path) && !is_support_file_in_tests_dir(path)
}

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
        meta.has_path_mapping = opts.get("paths").is_some_and(|v| !v.is_null())
            || opts.get("baseUrl").is_some_and(|v| !v.is_null());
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

/// Strips JSONC `//` line comments, `/* ... */` block comments, and trailing commas outside string
/// literals. Returns `None` on unclosed block comments.
fn strip_jsonc(raw: &str) -> Option<String> {
    let chars: Vec<char> = raw.chars().collect();
    let mut out = String::with_capacity(raw.len());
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

fn scoped_build_cmd(has_build_script: bool, uses_scope: bool) -> String {
    match (uses_scope, has_build_script) {
        (true, true) => "ls {scope} > /dev/null && npm run build".into(),
        (true, false) => "ls {scope} > /dev/null".into(),
        (false, true) => "npm run build".into(),
        (false, false) => "true".into(),
    }
}

fn resolve_node_commands(
    pkg: Option<&PackageMeta>,
    tsconfig: Option<&TsConfigMeta>,
    has_tsconfig_file: bool,
    pinned_major: Option<u32>,
) -> Option<(String, String)> {
    let build_script = pkg.and_then(|p| p.build_script.as_deref());
    let build_tokens = build_script.map(tokenize_shell_words);
    if build_tokens
        .as_deref()
        .is_some_and(is_watch_or_server_script)
    {
        return None;
    }
    let has_build = build_script.is_some();

    let test_script = pkg.and_then(|p| p.test_script.as_deref());
    let active_test_script = test_script.filter(|s| !is_placeholder_test_script(s));
    let test_tokens = active_test_script.map(tokenize_shell_words);
    if let Some(tokens) = test_tokens.as_deref()
        && (is_watch_or_server_script(tokens) || script_uses_unsupported_runner(tokens))
    {
        return None;
    }
    if test_tokens.is_none() && pkg.is_some_and(has_unsupported_runner_dep) {
        return None;
    }

    let uses_ts = has_tsconfig_file
        || pkg.is_some_and(|p| p.has_dep("typescript") || p.has_dep("tsx") || p.has_dep("ts-node"))
        || test_tokens.as_deref().is_some_and(script_mentions_ts)
        || build_tokens.as_deref().is_some_and(script_mentions_ts);

    if !uses_ts {
        if let Some(tokens) = test_tokens.as_deref() {
            let cmd = preserve_node_test_command(tokens, &[], "{scope}")?;
            return Some((scoped_build_cmd(has_build, true), cmd));
        }
        return Some((
            scoped_build_cmd(has_build, true),
            "node --test --test-reporter=tap {scope}".to_string(),
        ));
    }

    let pkg = pkg?;
    if let Some(tokens) = test_tokens.as_deref() {
        if script_mentions_tsx(tokens) {
            if !script_uses_tsx(tokens) || !pkg.has_dep("tsx") {
                return None;
            }
            let cmd = preserve_node_test_command(tokens, &["--import", "tsx"], "{scope}")?;
            return Some((scoped_build_cmd(has_build, true), cmd));
        }

        if script_mentions_ts_node(tokens) {
            let ts_node_flags = ts_node_test_flags(tokens, pkg.is_esm())?;
            if !pkg.has_dep("ts-node") || tsconfig.is_some_and(|tc| tc.has_path_mapping) {
                return None;
            }
            let cmd = preserve_node_test_command(tokens, ts_node_flags, "{scope}")?;
            return Some((scoped_build_cmd(has_build, true), cmd));
        }
    }

    if let (Some(b_tokens), Some(t_tokens)) = (build_tokens.as_deref(), test_tokens.as_deref())
        && is_tsc_compile_script(b_tokens)
        && pkg.has_dep("typescript")
        && let Some(cmd) = compiled_node_test_command(t_tokens, tsconfig)
    {
        return Some((scoped_build_cmd(has_build, false), cmd));
    }

    if pinned_major.is_some_and(|m| m < 22) {
        return None;
    }
    let explicit_strip_types = test_tokens
        .as_deref()
        .is_some_and(|tokens| tokens.iter().any(|t| t == "--experimental-strip-types"));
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
    if let Some(tokens) = test_tokens.as_deref() {
        let cmd = preserve_node_test_command(tokens, &["--experimental-strip-types"], "{scope}")?;
        return Some((scoped_build_cmd(has_build, true), cmd));
    }

    Some((
        scoped_build_cmd(has_build, true),
        "node --experimental-strip-types --test --test-reporter=tap {scope}".to_string(),
    ))
}

fn is_placeholder_test_script(script: &str) -> bool {
    script.contains("no test specified")
}

fn is_watch_or_server_script(tokens: &[String]) -> bool {
    tokens.iter().any(|tok| {
        matches!(
            tok.as_str(),
            "--watch" | "--test-watch" | "-w" | "nodemon" | "watch" | "serve"
        )
    })
}

fn script_uses_unsupported_runner(tokens: &[String]) -> bool {
    for (idx, tok) in tokens.iter().enumerate() {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        if UNSUPPORTED_RUNNERS.contains(&base) {
            return true;
        }
        if matches!(base, "pnpm" | "yarn") {
            return true;
        }
        if base == "npx"
            && let Some(next) = tokens.get(idx + 1)
            && UNSUPPORTED_RUNNERS.contains(&next.rsplit('/').next().unwrap_or(next))
        {
            return true;
        }
    }
    false
}

fn has_unsupported_runner_dep(pkg: &PackageMeta) -> bool {
    [
        "jest",
        "vitest",
        "mocha",
        "ava",
        "jasmine",
        "ts-jest",
        "tap",
        "uvu",
        "tape",
        "borp",
        "brittle",
        "playwright",
        "cypress",
        "karma",
    ]
    .iter()
    .any(|name| pkg.has_dep(name))
}

fn script_mentions_ts(tokens: &[String]) -> bool {
    tokens.iter().any(|tok| {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        matches!(base, "tsc" | "tsx" | "ts-node")
            || tok.contains("--experimental-strip-types")
            || tok.contains("ts-node/")
            || tok.ends_with(".ts")
            || tok.ends_with(".mts")
            || tok.ends_with(".cts")
    })
}

fn script_mentions_tsx(tokens: &[String]) -> bool {
    tokens.iter().any(|tok| {
        let base = tok.rsplit('/').next().unwrap_or(tok);
        base == "tsx" || tok.starts_with("tsx/")
    })
}

fn script_mentions_ts_node(tokens: &[String]) -> bool {
    tokens
        .iter()
        .any(|tok| tok == "ts-node" || tok.contains("ts-node/") || tok.ends_with("/ts-node"))
}

fn script_uses_tsx(tokens: &[String]) -> bool {
    let has_tsx_runner = tokens
        .iter()
        .any(|t| t.rsplit('/').next().unwrap_or(t) == "tsx");
    let has_node_tsx = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "--import" | "--loader")
            && (w[1] == "tsx" || w[1].starts_with("tsx/"))
    });
    (has_tsx_runner || has_node_tsx) && tokens.iter().any(|t| t == "--test")
}

fn ts_node_test_flags(tokens: &[String], is_esm: bool) -> Option<&'static [&'static str]> {
    if !tokens.iter().any(|t| t == "--test") {
        return None;
    }
    let uses_esm_loader = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "--loader" | "--import") && w[1].starts_with("ts-node/esm")
    });
    if uses_esm_loader {
        return Some(&["--loader", "ts-node/esm"]);
    }
    let uses_cjs_register = tokens.windows(2).any(|w| {
        matches!(w[0].as_str(), "-r" | "--require" | "--import")
            && w[1].starts_with("ts-node/register")
    });
    if uses_cjs_register && !is_esm {
        return Some(&["--require", "ts-node/register"]);
    }
    None
}

fn is_tsc_compile_script(tokens: &[String]) -> bool {
    let has_tsc = tokens
        .iter()
        .any(|t| t.rsplit('/').next().unwrap_or(t) == "tsc");
    has_tsc && !tokens.iter().any(|t| t == "--noEmit")
}

/// Expands a compiled output directory into single-quoted Node test globs.
///
/// Node 22 `--test` throws `ERR_MODULE_NOT_FOUND` when passed a bare directory (such as `dist/`),
/// while bare `node --test` without arguments would also run uncompiled `.ts` sources. Single quotes
/// pass extglobs directly to Node's glob engine, which ignores patterns that match zero files.
fn compiled_test_globs_for_dir(dir: &str) -> String {
    let dir = dir.trim_end_matches('/');
    [
        "*.test.?(c|m)js",
        "*.spec.?(c|m)js",
        "*_test.?(c|m)js",
        "*-test.?(c|m)js",
        "test-*.?(c|m)js",
        "test.?(c|m)js",
    ]
    .iter()
    .map(|pat| format!("'{dir}/**/{pat}'"))
    .collect::<Vec<_>>()
    .join(" ")
}

/// Resolves the `node --test` command for a `tsc`-compiled repository, expanding plain directory
/// targets or falling back to `tsconfig.out_dir` when `scripts.test` passes no positional paths.
fn compiled_node_test_command(
    tokens: &[String],
    tsconfig: Option<&TsConfigMeta>,
) -> Option<String> {
    let parsed = parse_node_test_invocation(tokens)?;
    if !parsed.targets.is_empty() {
        let mut expanded = Vec::with_capacity(parsed.targets.len());
        for &target in &parsed.targets {
            if !is_safe_compiled_target(target) {
                return None;
            }
            if !target.contains('*') && extension(target).is_none() {
                let dir = target.trim_end_matches('/');
                if dir.is_empty() || dir == "." {
                    return None;
                }
                expanded.push(compiled_test_globs_for_dir(dir));
            } else {
                expanded.push(target.to_string());
            }
        }
        let joined = expanded.join(" ");
        return Some(parsed.format_command(&[], Some(&joined)));
    }
    let out_dir = tsconfig
        .and_then(|tc| tc.out_dir.as_deref())
        .map(|d| d.trim_end_matches('/'))
        .filter(|d| !d.is_empty() && *d != ".")?;
    if !is_safe_compiled_target(out_dir) {
        return None;
    }
    let globs = compiled_test_globs_for_dir(out_dir);
    Some(parsed.format_command(&[], Some(&globs)))
}

/// Parsed `scripts.test` invocation preserving safe env vars and Node runtime flags while letting
/// the grader inject `--test-reporter=tap` and the task's `{scope}` cleanly.
struct NodeTestInvocation<'a> {
    envs: Vec<&'a str>,
    runtime_flags: Vec<&'a str>,
    targets: Vec<&'a str>,
}

impl NodeTestInvocation<'_> {
    fn format_command(&self, extra_node_flags: &[&str], target: Option<&str>) -> String {
        let mut parts: Vec<&str> = Vec::with_capacity(
            self.envs.len() + extra_node_flags.len() + self.runtime_flags.len() + 4,
        );
        parts.extend(self.envs.iter().copied());
        parts.push("node");
        parts.extend(extra_node_flags.iter().copied());
        // Deduplicate loader/runtime flags already injected via `extra_node_flags`.
        let mut idx = 0;
        while idx < self.runtime_flags.len() {
            let flag = self.runtime_flags[idx];
            let next = self.runtime_flags.get(idx + 1).copied();
            if matches!(flag, "--import" | "--loader" | "--require" | "-r")
                && let Some(val) = next
            {
                let covered = extra_node_flags.windows(2).any(|w| {
                    matches!(w[0], "--import" | "--loader" | "--require" | "-r")
                        && val.starts_with(w[1])
                });
                if covered {
                    idx += 2;
                    continue;
                }
            }
            if extra_node_flags.contains(&flag) {
                idx += 1;
                continue;
            }
            parts.push(flag);
            idx += 1;
        }
        parts.push("--test");
        parts.push("--test-reporter=tap");
        if let Some(t) = target.filter(|s| !s.is_empty()) {
            parts.push(t);
        }
        parts.join(" ")
    }
}

fn preserve_node_test_command(
    tokens: &[String],
    extra_node_flags: &[&str],
    scope_target: &str,
) -> Option<String> {
    let parsed = parse_node_test_invocation(tokens)?;
    Some(parsed.format_command(extra_node_flags, Some(scope_target)))
}

/// Validates a `scripts.test` token list for safe `node --test` (or `tsx --test`) execution.
///
/// Rejects chained shell operators (`&&`, `||`, `;`, `|`) and unknown flags so grading runs
/// remain deterministic, and strips `--test-reporter*` and `--test-name-pattern` so the grader
/// controls TAP formatting and executes every test in `{scope}`.
fn parse_node_test_invocation(tokens: &[String]) -> Option<NodeTestInvocation<'_>> {
    if tokens.is_empty()
        || tokens
            .iter()
            .any(|t| matches!(t.as_str(), "&&" | "||" | ";" | "|"))
    {
        return None;
    }

    let mut idx = 0;
    let mut envs = Vec::new();
    while idx < tokens.len() && is_safe_env_assignment(&tokens[idx]) {
        envs.push(tokens[idx].as_str());
        idx += 1;
    }
    let runner = tokens.get(idx)?;
    let runner_base = runner.rsplit('/').next().unwrap_or(runner);
    let is_node = runner_base == "node";
    let is_tsx = runner_base == "tsx";
    if !is_node && !is_tsx {
        return None;
    }
    idx += 1;

    let mut saw_test_flag = false;
    let mut runtime_flags = Vec::new();
    let mut targets = Vec::new();
    while idx < tokens.len() {
        let tok = tokens[idx].as_str();
        if tok == "--test" {
            saw_test_flag = true;
            idx += 1;
            continue;
        }
        if tok == "--test-reporter" || tok == "--test-reporter-destination" {
            let _ = tokens.get(idx + 1)?;
            idx += 2;
            continue;
        }
        if tok.starts_with("--test-reporter=") || tok.starts_with("--test-reporter-destination=") {
            idx += 1;
            continue;
        }
        if matches!(
            tok,
            "--import"
                | "--loader"
                | "--require"
                | "-r"
                | "--env-file"
                | "--conditions"
                | "-C"
                | "--test-name-pattern"
                | "--test-concurrency"
                | "--test-timeout"
        ) {
            let val = tokens.get(idx + 1)?.as_str();
            if !is_safe_flag_value(val) {
                return None;
            }
            if !matches!(
                (tok, val),
                ("--import" | "--loader", v) if v == "tsx" || v.starts_with("tsx/")
            ) && tok != "--test-name-pattern"
            {
                runtime_flags.push(tok);
                runtime_flags.push(val);
            }
            idx += 2;
            continue;
        }
        if is_safe_standalone_node_flag(tok) {
            runtime_flags.push(tok);
            idx += 1;
            continue;
        }
        if tok.starts_with('-') {
            return None;
        }
        if !is_safe_compiled_target(tok) {
            return None;
        }
        targets.push(tok);
        idx += 1;
    }

    saw_test_flag.then_some(NodeTestInvocation {
        envs,
        runtime_flags,
        targets,
    })
}

fn is_safe_env_assignment(tok: &str) -> bool {
    let Some((key, val)) = tok.split_once('=') else {
        return false;
    };
    !key.is_empty()
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && !key.as_bytes()[0].is_ascii_digit()
        && is_safe_flag_value(val)
}

fn is_safe_flag_value(val: &str) -> bool {
    !val.is_empty()
        && val
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "/_.-:=,*".contains(c))
}

fn is_safe_standalone_node_flag(tok: &str) -> bool {
    matches!(
        tok,
        "--experimental-strip-types"
            | "--no-experimental-strip-types"
            | "--experimental-transform-types"
            | "--experimental-vm-modules"
            | "--experimental-detect-module"
            | "--no-warnings"
            | "--enable-source-maps"
            | "--test-only"
    ) || tok.split_once('=').is_some_and(|(flag, val)| {
        matches!(
            flag,
            "--env-file"
                | "--conditions"
                | "--test-concurrency"
                | "--test-timeout"
                | "--import"
                | "--loader"
                | "--require"
        ) && is_safe_flag_value(val)
    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diff::TestPathRules;
    use crate::harvest::{self, split};
    use crate::lang::{self, RepoFiles};
    use crate::patch;
    use crate::spec::{self, eval_script};

    fn repo(paths: &[&str], texts: &[(&str, &str)]) -> RepoFiles {
        RepoFiles {
            paths: paths.iter().map(|p| p.to_string()).collect(),
            texts: texts
                .iter()
                .map(|(p, t)| (p.to_string(), t.to_string()))
                .collect(),
        }
    }

    #[test]
    fn detects_node_with_package_json_and_preserves_precedence() {
        assert_eq!(DEFAULT_NODE_IMAGE, "node:22-bookworm-slim");
        assert_eq!(
            serde_json::to_string(&Language::Node).expect("serialize node"),
            "\"node\""
        );
        assert_eq!(
            serde_json::from_str::<Language>("\"node\"").expect("deserialize node"),
            Language::Node
        );

        let node_only = lang::detect("o/node", &repo(&["package.json"], &[])).expect("node");
        assert_eq!(node_only.language, Language::Node);
        assert_eq!(node_only.toolchain_image, DEFAULT_NODE_IMAGE);
        assert_eq!(node_only.log_parser, LogParserKind::Node);
        assert_eq!(node_only.log_parser.swebench_name(), "parse_log_node");
        assert_eq!(node_only.setup, vec!["npm install"]);
        assert_eq!(node_only.build_cmd, "ls {scope} > /dev/null");
        assert_eq!(
            node_only.test_cmd,
            "node --test --test-reporter=tap {scope}"
        );

        // Mixed-language precedence: Rust > Go > Python (root) > Node > Python (subfolder).
        assert_eq!(
            lang::detect("o/r", &repo(&["package.json", "Cargo.toml"], &[]))
                .expect("rust")
                .language,
            Language::Rust
        );
        assert_eq!(
            lang::detect("o/g", &repo(&["package.json", "go.mod"], &[]))
                .expect("go")
                .language,
            Language::Go
        );
        assert_eq!(
            lang::detect("o/p", &repo(&["package.json", "pyproject.toml"], &[]))
                .expect("python")
                .language,
            Language::Python
        );
        assert_eq!(
            lang::detect(
                "o/np",
                &repo(&["package.json", "services/py/pyproject.toml"], &[])
            )
            .expect("node wins over subfolder python")
            .language,
            Language::Node
        );

        // Bare JS/TS files or missing root package.json do not detect as Node.
        assert!(lang::detect("o/bare", &repo(&["index.js", "app.ts"], &[])).is_none());
        assert!(
            lang::detect(
                "o/no-manifest",
                &repo(&["package-lock.json", "tsconfig.json", ".nvmrc"], &[])
            )
            .is_none()
        );
        assert!(lang::detect("o/sub", &repo(&["packages/web/package.json"], &[])).is_none());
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

        let ci_spec = propose(
            "o/app",
            &root_with_lock,
            &NodeProjectMetadata {
                package_json: Some(pkg_json),
                package_lock_json: Some(compatible_lock),
                ..Default::default()
            },
        )
        .expect("compatible lockfile");
        assert_eq!(ci_spec.setup, vec!["npm ci"]);

        let lock_v2 = compatible_lock.replace("\"lockfileVersion\": 3", "\"lockfileVersion\": 2");
        let v2_spec = propose(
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
            let spec = propose(
                "o/app",
                &root_with_lock,
                &NodeProjectMetadata {
                    package_json: Some(pkg_json),
                    package_lock_json: Some(bad),
                    ..Default::default()
                },
            )
            .expect("falls back to npm install");
            assert_eq!(spec.setup, vec!["npm install"], "lock: {bad}");
        }
    }

    #[test]
    fn proposes_node_scripts_and_rejects_unsupported_runners_or_bad_metadata() {
        let root = vec!["package.json".into()];
        let with_build = propose(
            "o/build",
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
        .expect("build + placeholder test");
        assert_eq!(
            with_build.build_cmd,
            "ls {scope} > /dev/null && npm run build"
        );
        assert_eq!(
            with_build.test_cmd,
            "node --test --test-reporter=tap {scope}"
        );

        for bad_pkg in [
            "",
            "   \n\t",
            "{broken",
            "[]",
            "null",
            r#"{"scripts": []}"#,
            r#"{"type": "amd"}"#,
            r#"{"dependencies": {"shared": "workspace:*"}}"#,
            r#"{"packageManager": "pnpm@9.1.0"}"#,
            r#"{"scripts": {"build": "vite --watch"}}"#,
            r#"{"scripts": {"test": "jest"}}"#,
            r#"{"scripts": {"test": "vitest run"}}"#,
            r#"{"scripts": {"test": "mocha"}}"#,
            r#"{"scripts": {"test": "node test/custom.js"}}"#,
            r#"{"scripts": {"test": "borp"}}"#,
            r#"{"scripts": {"test": "node --test --watch"}}"#,
            r#"{"scripts": {"test": "npm run lint && node --test"}}"#,
            r#"{"name": "has-jest-dep", "devDependencies": {"jest": "^29.7.0"}}"#,
            r#"{"name": "has-borp-dep", "devDependencies": {"borp": "^0.17.0"}}"#,
        ] {
            assert!(
                propose(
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

        // Non-npm lockfiles without package-lock.json or explicit packageManager are rejected.
        for lock in ["pnpm-lock.yaml", "yarn.lock", "bun.lock", "bun.lockb"] {
            assert!(
                propose(
                    "o/non-npm",
                    &["package.json".into(), lock.into()],
                    &NodeProjectMetadata {
                        package_json: Some(r#"{"name":"app","scripts":{"test":"node --test"}}"#),
                        ..Default::default()
                    },
                )
                .is_none(),
                "expected None for lockfile {lock}"
            );
        }

        // Safe env assignments and runtime flags are preserved when invoking `node --test`.
        let env_and_flags = propose(
            "o/env-flags",
            &root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "env-flags",
                        "scripts": {
                            "test": "NODE_ENV=test node --experimental-vm-modules --test"
                        }
                    }"#,
                ),
                ..Default::default()
            },
        )
        .expect("preserves env and safe flags");
        assert_eq!(
            env_and_flags.test_cmd,
            "NODE_ENV=test node --experimental-vm-modules --test --test-reporter=tap {scope}"
        );
    }

    #[test]
    fn proposes_conservative_typescript_specs_and_rejects_missing_runtime_support() {
        let ts_root = vec!["package.json".into(), "tsconfig.json".into()];

        let native_ts = propose(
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
                        // JSONC comment
                        "compilerOptions": {
                            "target": "ES2022",
                            "noEmit": true,
                        },
                    }"#,
                ),
                ..Default::default()
            },
        )
        .expect("native TS");
        assert_eq!(
            native_ts.build_cmd,
            "ls {scope} > /dev/null && npm run build"
        );
        assert_eq!(
            native_ts.test_cmd,
            "node --experimental-strip-types --test --test-reporter=tap {scope}"
        );

        let tsx_spec = propose(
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
        assert_eq!(tsx_spec.build_cmd, "ls {scope} > /dev/null");
        assert_eq!(
            tsx_spec.test_cmd,
            "node --import tsx --test --test-reporter=tap {scope}"
        );

        let ts_node_cjs = propose(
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

        let compiled_ts = propose(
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

        let compiled_bare_ts = propose(
            "o/ts-compiled-bare",
            &ts_root,
            &NodeProjectMetadata {
                package_json: Some(
                    r#"{
                        "name": "ts-compiled-bare",
                        "scripts": {
                            "build": "tsc",
                            "test": "node --test"
                        },
                        "devDependencies": { "typescript": "^5.7.0" }
                    }"#,
                ),
                tsconfig_json: Some(r#"{"compilerOptions":{"outDir":"dist"}}"#),
                ..Default::default()
            },
        )
        .expect("compiled tsc with bare node --test targets outDir");
        assert_eq!(compiled_bare_ts.build_cmd, "npm run build");
        assert_eq!(
            compiled_bare_ts.test_cmd,
            "node --test --test-reporter=tap 'dist/**/*.test.?(c|m)js' 'dist/**/*.spec.?(c|m)js' 'dist/**/*_test.?(c|m)js' 'dist/**/*-test.?(c|m)js' 'dist/**/test-*.?(c|m)js' 'dist/**/test.?(c|m)js'"
        );

        // Uninspected tsconfig.json returns None.
        assert!(
            lang::detect(
                "o/ts-unknown",
                &repo(&["package.json", "tsconfig.json"], &[])
            )
            .is_none()
        );

        for bad_tsconfig in [
            "{broken",
            r#"{"compilerOptions":{"jsx":"react-jsx"}}"#,
            r#"{"compilerOptions":{"experimentalDecorators":true}}"#,
            r#"{"compilerOptions":{"baseUrl":"src","paths":{"@/*":["*"]}}}"#,
            r#"{"compilerOptions":{"outDir":"dist"}}"#,
            r#"{"extends":"./tsconfig.base.json"}"#,
        ] {
            assert!(
                propose(
                    "o/ts-bad",
                    &ts_root,
                    &NodeProjectMetadata {
                        package_json: Some(r#"{"name":"ts-app"}"#),
                        tsconfig_json: Some(bad_tsconfig),
                        ..Default::default()
                    },
                )
                .is_none(),
                "expected None for {bad_tsconfig}"
            );
        }

        // Node < 22 lacks native TS type-stripping.
        assert!(
            propose(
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
    }

    #[test]
    fn node_rules_classify_js_and_ts_tests_and_exclude_support_files() {
        let rules = Language::Node.test_path_rules();
        for ext in ["js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts"] {
            assert!(rules.is_test(&format!("math.test.{ext}")));
            assert!(rules.is_test(&format!("src/utils/math.spec.{ext}")));
            assert!(rules.is_test(&format!("src/utils/math_test.{ext}")));
            assert!(rules.is_test(&format!("src/utils/math-test.{ext}")));
            assert!(rules.is_test(&format!("test/test-math.{ext}")));
            assert!(rules.is_test(&format!("test.{ext}")));
            assert!(rules.is_test(&format!("test/math.{ext}")));
            assert!(rules.is_test(&format!("packages/core/__tests__/api.test.{ext}")));
            assert!(rules.is_test(&format!("src/__tests__/router.{ext}")));
        }

        for non_test in [
            "src/index.js",
            "src/testing.ts",
            "package.json",
            "package-lock.json",
            "tsconfig.json",
            "test/helpers.js",
            "tests/fixtures/user.json",
            "src/__mocks__/fs.js",
            "src/types.test.d.ts",
            "src/__tests__/types.d.ts",
            "src/__tests__/snap.snap",
            "src/__tests__/helpers.js",
            "src/__tests__/helpers/setup.ts",
            "src/__tests__/testUtils.ts",
            "src/__tests__/setupTests.js",
            "src/__tests__/fixtures/payload.js",
            "src/__tests__/fixtureUser.ts",
            "src/__tests__/__mocks__/db.js",
            "src/__tests__/mocks/api.ts",
            "src/__tests__/api.mock.js",
            "src/__tests__/support/render.tsx",
            "src/__tests__/index.ts",
            "node_modules/pkg/math.test.js",
            "dist/math.test.js",
            "dist/test/math.test.js",
            "coverage/report.test.js",
            "../escape.test.js",
            "/abs/math.test.js",
            "-flag.test.js",
        ] {
            assert!(!rules.is_test(non_test), "expected non-test: {non_test}");
        }
        assert!(!TestPathRules::rust_default().is_test("math.test.js"));
    }

    #[test]
    fn node_harvest_splits_tests_and_rejects_helper_only_commits() {
        let js_src = "export function add(a, b) { return a + b; }\n";
        let js_src_new = "export function add(a, b) { return Number(a) + Number(b); }\n";
        let diff = format!(
            "{}{}{}",
            patch::diff_texts("src/add.js", Some(js_src), js_src_new),
            patch::diff_texts(
                "package.json",
                Some("{\"name\":\"a\"}\n"),
                "{\"name\":\"a\",\"version\":\"1.0.1\"}\n"
            ),
            patch::diff_texts(
                "test/add.test.js",
                None,
                "import test from 'node:test';\ntest('add', () => {});\n"
            ),
        );
        let parts = split(&diff, Language::Node).expect("splits");
        assert_eq!(parts.gold.len(), 2);
        assert_eq!(parts.test.len(), 1);
        assert!(harvest::inline_test_paths(&parts, Language::Node).is_empty());
        assert!(Language::Node.has_tests(&parts));
        assert_eq!(harvest::check(&parts, Language::Node), Ok(()));

        let helper_only = split(
            &patch::diff_texts("src/__tests__/helpers.js", None, "exports.h = 1;\n"),
            Language::Node,
        )
        .expect("splits");
        assert!(!Language::Node.has_tests(&helper_only));
        assert_eq!(
            harvest::check(&helper_only, Language::Node),
            Err(harvest::Outcome::NoTests)
        );
    }

    #[test]
    fn node_test_scope_respects_capabilities_and_eval_script() {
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
";

        let js_spec = lang::detect("o/js", &repo(&["package.json"], &[])).expect("js");
        assert_eq!(
            test_scope(&js_spec, ts_patch).expect("js scope"),
            Some(vec!["test/unit.test.js".into()])
        );

        let script = eval_script(&js_spec, &["test/unit.test.js".into()]);
        assert!(script.contains("ls test/unit.test.js > /dev/null 2>&1"));
        assert!(script.contains("node --test --test-reporter=tap test/unit.test.js 2>&1\n"));

        // Empty scope collapses `{scope}` cleanly (e.g., agent_task_prompt).
        assert_eq!(
            spec::with_scope(&js_spec.test_cmd, &[]),
            "node --test --test-reporter=tap"
        );

        let native_ts = propose(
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
            test_scope(&native_ts, ts_patch).expect("native ts scope"),
            Some(vec!["test/unit.test.js".into(), "test/unit.test.ts".into()])
        );

        let compiled_ts = propose(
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
        assert_eq!(
            test_scope(&compiled_ts, ts_patch).expect("compiled ts"),
            Some(Vec::new())
        );

        // Pure helper/deleted diff -> None (rejected cleanly).
        let helper_only = "diff --git a/__tests__/helpers.js b/__tests__/helpers.js\n--- a/__tests__/helpers.js\n+++ b/__tests__/helpers.js\n@@ -1 +1 @@\n+exports.h = 1;\n";
        assert_eq!(test_scope(&js_spec, helper_only).expect("parses"), None);

        // Node native `*_test.js` and `test/*.js` patterns also split and scope properly.
        let suffix_patch = "\
diff --git a/src/parser_test.js b/src/parser_test.js
--- a/src/parser_test.js
+++ b/src/parser_test.js
@@ -1 +1 @@
+test('parser', () => {});
";
        assert_eq!(
            test_scope(&js_spec, suffix_patch).expect("suffix scope"),
            Some(vec!["src/parser_test.js".into()])
        );
    }
}
