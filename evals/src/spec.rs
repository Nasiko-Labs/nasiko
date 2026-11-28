//! How to build and test one repository inside the eval container.

use std::collections::BTreeMap;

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
    Go,
    Python,
    /// Node projects, TypeScript and plain JavaScript alike: jest and vitest run both.
    TypeScript,
}

/// Default Node image when no version file or `engines.node` gives a usable major.
pub const DEFAULT_NODE_IMAGE: &str = "node:22-bookworm";
/// Node 18 is end of life, and the agent installed into the image runs on the repo's Node.
pub const MIN_NODE_MAJOR: u32 = 20;
/// Node 25+ images ship without corepack, so pnpm and yarn installs would fail.
pub const MAX_NODE_MAJOR: u32 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsRunner {
    Jest,
    Vitest,
}

/// The runner a Node spec's test command uses.
pub fn js_runner_of(spec: &EnvSpec) -> JsRunner {
    if spec.test_cmd.contains("/vitest ") {
        JsRunner::Vitest
    } else {
        JsRunner::Jest
    }
}

/// `node:{major}-bookworm` from the `.nvmrc`/`.node-version` text, else `engines.node`: the first
/// run of digits, clamped to [`MIN_NODE_MAJOR`]..=[`MAX_NODE_MAJOR`].
pub fn node_image(nvmrc: Option<&str>, package_json: &serde_json::Value) -> String {
    let text = nvmrc.or_else(|| package_json["engines"]["node"].as_str()).unwrap_or("");
    let digits: String = text
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    match digits.parse::<u32>() {
        Ok(major) => format!("node:{}-bookworm", major.clamp(MIN_NODE_MAJOR, MAX_NODE_MAJOR)),
        Err(_) => DEFAULT_NODE_IMAGE.to_string(),
    }
}

/// `None` for repos v1 does not run: bun, zero-install PnP, no jest or vitest in the root.
fn node_spec(repo: &str, root_files: &[String], files: &BTreeMap<String, String>) -> Option<EnvSpec> {
    use crate::testlog::{JS_JSON_BEGIN, JS_JSON_END};
    let pkg: serde_json::Value = serde_json::from_str(files.get("package.json")?).ok()?;
    let has = |name: &str| root_files.iter().any(|f| f == name);
    let dep = |name: &str| ["dependencies", "devDependencies"].iter().any(|k| pkg[k].get(name).is_some());
    let test_script = pkg["scripts"]["test"].as_str().unwrap_or("");
    // Both present: vitest, unless the test script runs jest only.
    let vitest = dep("vitest") && !(dep("jest") && test_script.contains("jest") && !test_script.contains("vitest"));
    if !vitest && !dep("jest") || has(".pnp.cjs") {
        return None;
    }
    let berry = "corepack enable && YARN_NODE_LINKER=node-modules yarn install --immutable";
    let pm = pkg["packageManager"].as_str().unwrap_or("");
    let install = if pm.starts_with("bun@") {
        return None;
    } else if pm.starts_with("pnpm@") {
        "corepack enable && pnpm install --frozen-lockfile"
    } else if pm.starts_with("yarn@") {
        if pm.starts_with("yarn@1") { "corepack enable && yarn install --frozen-lockfile" } else { berry }
    } else if pm.starts_with("npm@") {
        if has("package-lock.json") || has("npm-shrinkwrap.json") { "npm ci" } else { "npm install" }
    } else if has("bun.lock") || has("bun.lockb") {
        return None;
    } else if has("pnpm-lock.yaml") {
        "corepack enable && pnpm install --frozen-lockfile"
    } else if has("yarn.lock") {
        if has(".yarnrc.yml") { berry } else { "corepack enable && yarn install --frozen-lockfile" }
    } else if has("package-lock.json") || has("npm-shrinkwrap.json") {
        "npm ci"
    } else {
        "npm install"
    };
    let (bin, args) = if vitest {
        ("vitest", "run --reporter=default --reporter=json --outputFile.json=/tmp/nasiko-results.json")
    } else {
        ("jest", "--ci --maxWorkers=2 --json --outputFile=/tmp/nasiko-results.json")
    };
    let test_cmd = format!(
        "timeout {{timeout}} ./node_modules/.bin/{bin} {args} {{scope}}; rc=$?; echo '{JS_JSON_BEGIN}'; cat /tmp/nasiko-results.json 2>/dev/null; echo; echo '{JS_JSON_END}'; exit $rc"
    );
    let version_file = files.get(".nvmrc").or_else(|| files.get(".node-version"));
    let mut test_paths: Vec<String> = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"]
        .iter()
        .flat_map(|e| [format!("**/*.test.{e}"), format!("**/*.spec.{e}")])
        .collect();
    test_paths.extend(
        ["**/__tests__/**", "**/__snapshots__/**", "**/__fixtures__/**", "**/tests/**"].map(String::from),
    );
    Some(EnvSpec {
        repo: repo.to_string(),
        language: Language::TypeScript,
        toolchain_image: node_image(version_file.map(String::as_str), &pkg),
        system_packages: vec![],
        setup: vec!["echo node_modules >> .git/info/exclude".into(), install.into()],
        build_cmd: format!("./node_modules/.bin/{bin} --version"),
        test_cmd,
        test_paths,
        log_parser: LogParserKind::JsJson,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    })
}

/// Default Rust toolchain image when the repo pins none. Debian 13 (trixie), not 12: prebuilt
/// native libraries that crates download at build time (ONNX Runtime via `ort-sys`, for one)
/// need glibc 2.38+ and GCC 14's C++ runtime.
pub const DEFAULT_RUST_IMAGE: &str = "rust:1-trixie";

/// Default Go toolchain image when `go.mod` gives no usable version.
pub const DEFAULT_GO_IMAGE: &str = "golang:1";

/// Default Python image when the repo's version files give no usable version.
pub const DEFAULT_PYTHON_IMAGE: &str = "python:3.11";

/// Proposes a spec from the files at the repo root; `files` maps a root file name that
/// [`toolchain_files`] names to its text. Precedence: `Cargo.toml`, then `go.mod`, then Python
/// markers. `None` for unsupported repos.
pub fn propose(repo: &str, root_files: &[String], files: &BTreeMap<String, String>) -> Option<EnvSpec> {
    let texts: Vec<&str> = toolchain_files(root_files)
        .iter()
        .filter_map(|n| files.get(*n).map(String::as_str))
        .collect();
    let joined = (!texts.is_empty()).then(|| texts.join("\n"));
    let toolchain = joined.as_deref();
    let has = |name: &str| root_files.iter().any(|f| f == name);
    if !has("Cargo.toml") {
        if !has("go.mod") {
            if has_python_markers(root_files) {
                return Some(python_spec(repo, toolchain));
            }
            return has("package.json").then(|| node_spec(repo, root_files, files)).flatten();
        }
        let image = toolchain
            .and_then(go_version)
            .map(|v| format!("golang:{v}"))
            .unwrap_or_else(|| DEFAULT_GO_IMAGE.to_string());
        return Some(EnvSpec {
            repo: repo.to_string(),
            language: Language::Go,
            toolchain_image: image,
            system_packages: vec![],
            setup: vec!["go mod download".into()],
            build_cmd: "go test -count=1 -exec /bin/true {scope}".into(),
            test_cmd: "go test -v -count=1 -timeout {timeout} {scope}".into(),
            test_paths: vec![
                "**/*_test.go".into(),
                "**/testdata/**".into(),
                "**/tests/**".into(),
            ],
            log_parser: LogParserKind::GoTest,
            timeout_secs: 1800,
            memory_mib: DEFAULT_MEMORY_MIB,
            local_path: None,
        });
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

/// Root files that mark a Python project.
fn has_python_markers(root_files: &[String]) -> bool {
    root_files.iter().any(|f| {
        matches!(f.as_str(), "pyproject.toml" | "setup.py" | "setup.cfg")
            || (f.starts_with("requirements") && f.ends_with(".txt"))
    })
}

fn python_spec(repo: &str, toolchain: Option<&str>) -> EnvSpec {
    let collect = "python -m pytest";
    let common = "--rootdir=. -o addopts= -o log_cli=false -p no:cacheprovider --continue-on-collection-errors {scope}";
    let sh = |s: &str| s.to_string();
    EnvSpec {
        repo: repo.to_string(),
        language: Language::Python,
        toolchain_image: toolchain
            .and_then(python_version)
            .map(|v| format!("python:{v}"))
            .unwrap_or_else(|| DEFAULT_PYTHON_IMAGE.to_string()),
        system_packages: vec![],
        setup: vec![
            sh("printf '%s\\n' '*.egg-info/' '/build/' '/.eggs/' '__pycache__/' '.pytest_cache/' '.hypothesis/' '.coverage' >> .git/info/exclude"),
            sh("python -m pip install -U pip || true"),
            sh("python -m pip install pytest || true"),
            sh("for f in *requirements*.txt requirements/*.txt tests/requirements*.txt; do [ -f \"$f\" ] && python -m pip install -r \"$f\" || true; done"),
            sh("for g in test tests dev; do python -m pip install --group \"$g\" || true; done"),
            sh("python -m pip install -e \".[test,tests,testing,dev]\" || python -m pip install -e . || python -m pip install . || true"),
            sh("git add -A && git -c user.name=eval -c user.email=eval@nasiko.local commit -q --amend --no-edit"),
        ],
        build_cmd: format!("{collect} --collect-only -q {common} || [ $? -le 5 ]"),
        test_cmd: format!("timeout -s INT -k 30s {{timeout}} {collect} -v -rfE --color=no {common}"),
        test_paths: vec![
            "**/tests/**".into(),
            "**/test_*.py".into(),
            "**/*_test.py".into(),
            "**/conftest.py".into(),
        ],
        log_parser: LogParserKind::Pytest,
        timeout_secs: 1800,
        memory_mib: DEFAULT_MEMORY_MIB,
        local_path: None,
    }
}

/// The version-bearing files to read for the language [`propose`] would choose, in order.
pub fn toolchain_files(root_files: &[String]) -> &'static [&'static str] {
    let has = |name: &str| root_files.iter().any(|f| f == name);
    if has("Cargo.toml") {
        &["rust-toolchain.toml", "rust-toolchain"]
    } else if has("go.mod") {
        &["go.mod"]
    } else if has_python_markers(root_files) {
        &[".python-version", "pyproject.toml", "setup.cfg", "setup.py"]
    } else if has("package.json") {
        &[".nvmrc", ".node-version", "package.json"]
    } else {
        &[]
    }
}

/// `3.12.1` or `>=3` as numeric parts; `None` when it does not start with a digit.
fn version_parts(s: &str) -> Option<Vec<u32>> {
    let digits: String = s.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    let parts: Vec<u32> = digits.split('.').map_while(|p| p.parse().ok()).collect();
    (!parts.is_empty()).then_some(parts)
}

/// The Python image version (`major.minor`) from the joined version files: the declared lower
/// bound (`requires-python`, `python_requires`, else a `.python-version` line) raised to at
/// least 3.11, or the lower bound (at least 3.9) when an upper bound rules 3.11 out. `None`
/// when no lower bound is declared.
pub fn python_version(text: &str) -> Option<String> {
    let mm = |p: &[u32]| (p[0], p.get(1).copied().unwrap_or(0));
    let (mut lower, mut upper, mut pin) = (None, None, None);
    for line in text.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        if line.starts_with("requires-python") || line.starts_with("python_requires") {
            let spec = line.split_once('=').map_or("", |(_, r)| r);
            for clause in spec.split(',') {
                let clause = clause.trim_matches(|c: char| c.is_whitespace() || "\"'".contains(c));
                let (op, rest) = ["<=", ">=", "~=", "==", "<", ">"]
                    .iter()
                    .find_map(|op| clause.strip_prefix(op).map(|r| (*op, r.trim())))
                    .unwrap_or(("", clause));
                let Some(p) = version_parts(rest) else { continue };
                let (major, minor) = mm(&p);
                let next = Some((major, minor + 1));
                match op {
                    ">=" | ">" => lower = lower.or(Some((major, minor))),
                    "~=" => {
                        lower = lower.or(Some((major, minor)));
                        if p.len() > 2 {
                            upper = upper.or(next);
                        }
                    }
                    "==" => {
                        lower = lower.or(Some((major, minor)));
                        if rest.ends_with(".*") {
                            upper = upper.or(next);
                        }
                    }
                    "<" => upper = upper.or(Some((major, minor))),
                    "<=" => upper = upper.or(next),
                    _ => {}
                }
            }
        } else if pin.is_none() && line.chars().all(|c| c.is_ascii_digit() || c == '.') {
            pin = version_parts(line).map(|p| mm(&p));
        }
    }
    let lower = lower.or(pin)?;
    let v = lower.max((3, 11));
    let v = if upper.is_some_and(|u| v >= u) { lower.max((3, 9)) } else { v };
    Some(format!("{}.{}", v.0, v.1))
}

/// Python test scope: the folders of the test-side files the task adds or changes (a fixture
/// widens to its folder), minus folders another entry covers; `["."]` when none is left.
pub fn python_task_scope(files: &[ChangedFile]) -> Vec<String> {
    let mut dirs: Vec<String> = files
        .iter()
        .filter(|f| f.in_tests && f.change != ChangeKind::Deleted)
        .map(|f| f.path.rsplit_once('/').map_or(".", |(d, _)| d).to_string())
        .collect();
    dirs.sort();
    dirs.dedup();
    let all = dirs.clone();
    dirs.retain(|d| !all.iter().any(|o| o != d && (o == "." || d.starts_with(&format!("{o}/")))));
    if dirs.is_empty() {
        dirs.push(".".into());
    }
    dirs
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

/// The `go` directive of a `go.mod` as `major.minor`, at least 1.21 (older images lack the
/// module toolchain behaviour the harness relies on).
pub fn go_version(go_mod: &str) -> Option<String> {
    // The directive's first token is exactly `go`; any whitespace may follow it.
    let v = go_mod.lines().find_map(|l| {
        let mut tokens = l.split_whitespace();
        (tokens.next() == Some("go")).then(|| tokens.next()).flatten()
    })?;
    let mut parts = v.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    // Pre-release suffixes (`22rc1`) are dropped; a bare major (`go 1`) means minor 0.
    let minor_digits: String = parts
        .next()
        .unwrap_or("0")
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    let minor: u32 = minor_digits.parse().ok()?;
    Some(format!("{major}.{}", minor.max(21)))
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
    manifests_named_above(path, "Cargo.toml")
}

/// [`manifests_above`] for any manifest file name (`go.mod`).
pub fn manifests_named_above(path: &str, name: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut dir = std::path::Path::new(path).parent();
    while let Some(d) = dir {
        out.push(if d.as_os_str().is_empty() {
            name.to_string()
        } else {
            format!("{}/{name}", d.display())
        });
        dir = d.parent();
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    Modified,
    Added,
    Deleted,
}

/// A file a task changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    /// Path of the nearest manifest that owns the file (`"go.mod"` for the Go root module);
    /// `""` for languages without one.
    pub owner: String,
    /// The file is in the test patch, not the fix.
    pub in_tests: bool,
    pub change: ChangeKind,
}

/// Every file of the fix patch then the test patch, with `owner` left empty.
pub fn changed_files(
    fix_patch: &str,
    test_patch: &str,
) -> Result<Vec<ChangedFile>, crate::diff::DiffError> {
    let mut out = Vec::new();
    for (text, in_tests) in [(fix_patch, false), (test_patch, true)] {
        for f in crate::diff::parse_unified(text)? {
            let change = if f.old_path.is_none() {
                ChangeKind::Added
            } else if f.new_path.is_none() {
                ChangeKind::Deleted
            } else {
                ChangeKind::Modified
            };
            out.push(ChangedFile {
                path: f.path().to_string(),
                owner: String::new(),
                in_tests,
                change,
            });
        }
    }
    Ok(out)
}

/// Go test scope: the package directories (`.`, `./pkg/a`) the files belong to, or `./...` when
/// none is a Go package file. `None` when no file is in the root module (nested modules are
/// unsupported).
pub fn go_task_scope(files: &[ChangedFile]) -> Option<Vec<String>> {
    let root: Vec<&ChangedFile> = files.iter().filter(|f| f.owner == "go.mod").collect();
    if root.is_empty() {
        return None;
    }
    if root
        .iter()
        .any(|f| !f.in_tests && f.change != ChangeKind::Modified && f.path.ends_with(".go"))
    {
        return Some(vec!["./...".into()]);
    }
    let mut dirs: Vec<String> = root
        .iter()
        .filter_map(|f| {
            let p = f.path.as_str();
            if p.starts_with("vendor/") {
                return None;
            }
            // A `testdata` folder (leading or inner) wins over the extension: the package is the
            // folder above it, even for `.go` fixtures.
            let dir = if let Some(i) = format!("/{p}").find("/testdata/") {
                &p[..i.saturating_sub(1)]
            } else if p.ends_with(".go") {
                p.rsplit_once('/').map_or("", |(d, _)| d)
            } else {
                return None;
            };
            Some(if dir.is_empty() {
                ".".into()
            } else {
                format!("./{dir}")
            })
        })
        .collect();
    dirs.sort();
    dirs.dedup();
    Some(if dirs.is_empty() {
        vec!["./...".into()]
    } else {
        dirs
    })
}

/// A changed file as [`js_task_scope`] sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopeFile {
    pub path: String,
    pub deleted: bool,
}

/// `*.test.*` / `*.spec.*` with a JS/TS extension, or anything under a `__tests__` folder.
pub fn is_js_test_file(path: &str) -> bool {
    let (dir, name) = path.rsplit_once('/').unwrap_or(("", path));
    if dir.split('/').any(|c| c == "__tests__") {
        return true;
    }
    let Some((stem, ext)) = name.rsplit_once('.') else {
        return false;
    };
    ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"].contains(&ext)
        && [".test", ".spec"]
            .iter()
            .any(|m| stem.strip_suffix(m).is_some_and(|s| !s.is_empty()))
}

/// Node test scope: the changed test files (a `__snapshots__/X.snap` counts as test file `X`),
/// shell-quoted; Jest gets `--runTestsByPath` first. Empty means the whole suite.
pub fn js_task_scope(runner: JsRunner, files: &[ScopeFile]) -> Vec<String> {
    let mut paths: Vec<String> = files
        .iter()
        .filter(|f| !f.deleted)
        .filter_map(|f| {
            let p = f.path.as_str();
            if let Some((above, snap)) = p.rsplit_once("/__snapshots__/") {
                let x = snap.strip_suffix(".snap").filter(|x| is_js_test_file(x))?;
                return Some(format!("{above}/{x}"));
            }
            if let Some(x) = p
                .strip_prefix("__snapshots__/")
                .and_then(|s| s.strip_suffix(".snap"))
                .filter(|x| is_js_test_file(x))
            {
                return Some(x.to_string());
            }
            is_js_test_file(p).then(|| p.to_string())
        })
        .collect();
    paths.sort();
    paths.dedup();
    // shortcut: a path with `'` cannot be single-quoted, so widen to the whole suite.
    if paths.is_empty() || paths.iter().any(|p| p.contains('\'')) {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    if runner == JsRunner::Jest {
        out.push("--runTestsByPath".into());
    }
    out.extend(paths.iter().map(|p| format!("'{p}'")));
    out
}

/// The runnable test command: scope filled in, and `{timeout}` set to 90% of the spec timeout
/// (at least 60s) so Go reports the hung test before the harness kills the run.
pub fn test_command(spec: &EnvSpec, scope: &[String]) -> String {
    let secs = std::cmp::max(60, spec.timeout_secs * 9 / 10);
    with_scope(&spec.test_cmd, scope).replace("{timeout}", &format!("{secs}s"))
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
        test = test_command(spec, scope),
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

    fn files(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn propose_reads_toolchains_from_the_manifest_map() {
        let go = propose("o/r", &["go.mod".into()], &files(&[("go.mod", "module x\ngo 1.22.3\n")])).unwrap();
        assert_eq!(go.toolchain_image, "golang:1.22");
        let rs = propose("o/r", &["Cargo.toml".into()], &files(&[("rust-toolchain", "1.80.0\n")]));
        assert_eq!(rs.unwrap().language, Language::Rust);
    }

    #[test]
    fn proposes_rust_for_cargo_repos() {
        let spec = propose(
            "o/r",
            &["Cargo.toml".into()],
            &files(&[("rust-toolchain.toml", "channel = \"1.92\"")]),
        )
        .expect("rust");
        assert_eq!(spec.toolchain_image, "rust:1.92-trixie");
        assert!(propose("o/r", &["package.json".into()], &files(&[])).is_none());
    }

    fn pkg(dev: &str, extra: &str) -> String {
        format!(r#"{{"name":"x","devDependencies":{{{dev}}}{extra}}}"#)
    }
    fn node(pairs: &[(&str, &str)], roots: &[&str]) -> Option<EnvSpec> {
        let r: Vec<String> = roots.iter().map(|s| s.to_string()).collect();
        propose("o/r", &r, &files(pairs))
    }

    #[test]
    fn proposes_a_jest_spec_for_npm_repos() {
        let p = pkg(r#""jest":"^29""#, "");
        let s = node(&[("package.json", &p)], &["package.json", "package-lock.json"]).unwrap();
        assert_eq!(s.language, Language::TypeScript);
        assert_eq!(s.toolchain_image, "node:22-bookworm");
        assert_eq!(s.setup, ["echo node_modules >> .git/info/exclude", "npm ci"]);
        assert_eq!(s.build_cmd, "./node_modules/.bin/jest --version");
        assert!(s.test_cmd.starts_with("timeout {timeout} ./node_modules/.bin/jest --ci --maxWorkers=2 --json --outputFile=/tmp/nasiko-results.json {scope}; rc=$?;"));
        assert!(s.test_cmd.ends_with("echo '---NASIKO-JSON-END---'; exit $rc"));
        assert_eq!(s.log_parser, LogParserKind::JsJson);
        assert_eq!(js_runner_of(&s), JsRunner::Jest);
        assert!(s.test_paths.contains(&"**/*.test.tsx".to_string()));
    }
    #[test]
    fn vitest_wins_over_jest_unless_the_test_script_says_otherwise() {
        let both = pkg(r#""jest":"1","vitest":"2""#, "");
        let v = node(&[("package.json", &both)], &["package.json"]).unwrap();
        assert!(v.test_cmd.contains("vitest run"));
        assert_eq!(js_runner_of(&v), JsRunner::Vitest);
        let jest_script = pkg(r#""jest":"1","vitest":"2""#, r#","scripts":{"test":"jest"}"#);
        assert!(node(&[("package.json", &jest_script)], &["package.json"]).unwrap().test_cmd.contains("bin/jest"));
    }
    #[test]
    fn package_manager_decides_the_install_line() {
        let p = pkg(r#""jest":"1""#, "");
        let setup = |roots: &[&str], extra: &str| {
            let p2 = pkg(r#""jest":"1""#, extra);
            node(&[("package.json", if extra.is_empty() { &p } else { &p2 })], roots).unwrap().setup[1].clone()
        };
        assert_eq!(setup(&["package.json"], ""), "npm install");
        assert_eq!(setup(&["package.json", "pnpm-lock.yaml"], ""), "corepack enable && pnpm install --frozen-lockfile");
        assert_eq!(setup(&["package.json", "yarn.lock"], ""), "corepack enable && yarn install --frozen-lockfile");
        let berry = "corepack enable && YARN_NODE_LINKER=node-modules yarn install --immutable";
        assert_eq!(setup(&["package.json", "yarn.lock", ".yarnrc.yml"], ""), berry);
        assert_eq!(setup(&["package.json", "package-lock.json"], r#","packageManager":"yarn@4.1.0""#), berry);
    }
    #[test]
    fn unsupported_node_repos_get_no_spec() {
        let jest = pkg(r#""jest":"1""#, "");
        assert!(node(&[("package.json", &jest)], &["package.json", "bun.lockb"]).is_none());
        assert!(node(&[("package.json", &jest)], &["package.json", ".pnp.cjs"]).is_none());
        assert!(node(&[("package.json", &pkg(r#""mocha":"10""#, ""))], &["package.json"]).is_none());
        assert!(node(&[("package.json", &pkg("", ""))], &["package.json"]).is_none());
        let ws = pkg("", r#","workspaces":["packages/*"]"#);
        assert!(node(&[("package.json", &ws)], &["package.json", "package-lock.json"]).is_none());
    }
    #[test]
    fn a_package_json_never_beats_a_cargo_or_go_manifest() {
        let p = pkg(r#""jest":"1""#, "");
        assert_eq!(node(&[("package.json", &p)], &["Cargo.toml", "package.json"]).unwrap().language, Language::Rust);
        assert_eq!(node(&[("package.json", &p), ("go.mod", "module x\n")], &["go.mod", "package.json"]).unwrap().language, Language::Go);
    }
    #[test]
    fn node_image_follows_nvmrc_then_engines_and_stays_within_20_to_24() {
        let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
        assert_eq!(node_image(Some("v18.19.0\n"), &v("{}")), "node:20-bookworm");
        assert_eq!(node_image(Some("22"), &v(r#"{"engines":{"node":">=18"}}"#)), "node:22-bookworm");
        assert_eq!(node_image(None, &v(r#"{"engines":{"node":"^20.11 || ^22"}}"#)), "node:20-bookworm");
        assert_eq!(node_image(None, &v(r#"{"engines":{"node":">=24"}}"#)), "node:24-bookworm");
        assert_eq!(node_image(Some("25"), &v("{}")), "node:24-bookworm");
        assert_eq!(node_image(Some("lts/*"), &v("{}")), "node:22-bookworm");
        assert_eq!(node_image(None, &v("{}")), "node:22-bookworm");
    }
    #[test]
    fn nvmrc_beats_node_version_file() {
        let p = pkg(r#""jest":"1""#, "");
        let s = node(&[("package.json", &p), (".nvmrc", "21"), (".node-version", "23")], &["package.json"]).unwrap();
        assert_eq!(s.toolchain_image, "node:21-bookworm");
    }
    #[test]
    fn typescript_specs_round_trip_as_lowercase() {
        assert_eq!(serde_json::to_string(&Language::TypeScript).unwrap(), "\"typescript\"");
    }

    fn mf(path: &str, module: &str) -> ChangedFile {
        ChangedFile {
            path: path.into(),
            owner: module.into(),
            in_tests: false,
            change: ChangeKind::Modified,
        }
    }

    fn fix_diff() -> String {
        use crate::patch::diff_texts;
        diff_texts("a/a.py", Some("x\n"), "y\n") + &diff_texts("a/b.py", None, "z\n")
    }

    fn test_diff() -> String {
        "diff --git a/t/test_old.py b/t/test_old.py\ndeleted file mode 100644\n--- a/t/test_old.py\n+++ /dev/null\n@@ -1 +0,0 @@\n-x\n".into()
    }

    #[test]
    fn changed_files_marks_side_and_kind() {
        let files = changed_files(&fix_diff(), &test_diff()).unwrap();
        let cf = |path: &str, in_tests, change| ChangedFile {
            path: path.into(),
            owner: "".into(),
            in_tests,
            change,
        };
        assert_eq!(
            files,
            vec![
                cf("a/a.py", false, ChangeKind::Modified),
                cf("a/b.py", false, ChangeKind::Added),
                cf("t/test_old.py", true, ChangeKind::Deleted),
            ]
        );
    }

    #[test]
    fn a_go_fix_that_adds_or_removes_a_source_file_tests_the_whole_module() {
        let mut added = mf("pkg/new/n.go", "go.mod");
        added.change = ChangeKind::Added;
        assert_eq!(
            go_task_scope(&[added, mf("a/a.go", "go.mod")]),
            Some(vec!["./...".into()])
        );
    }

    #[test]
    fn adding_a_non_go_file_does_not_widen_the_go_scope() {
        let mut doc = mf("doc.md", "go.mod");
        doc.change = ChangeKind::Added;
        assert_eq!(
            go_task_scope(&[doc, mf("internal/parse/lexer.go", "go.mod")]),
            Some(vec!["./internal/parse".into()])
        );
    }

    #[test]
    fn vendored_go_files_are_not_scoped() {
        assert_eq!(
            go_task_scope(&[mf("vendor/x/y.go", "go.mod"), mf("a/a.go", "go.mod")]),
            Some(vec!["./a".into()])
        );
    }

    #[test]
    fn go_test_timeout_follows_the_spec_timeout() {
        let mut spec = propose("o/r", &["go.mod".into()], &files(&[])).unwrap();
        let scope = ["./a".to_string()];
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 1620s ./a");
        spec.timeout_secs = 600;
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 540s ./a");
        spec.timeout_secs = 30;
        assert_eq!(test_command(&spec, &scope), "go test -v -count=1 -timeout 60s ./a");
    }

    #[test]
    fn python_test_timeout_follows_the_spec_timeout() {
        let mut spec = propose("o/r", &["pyproject.toml".into()], &files(&[])).unwrap();
        let scope = ["tests".to_string()];
        assert!(test_command(&spec, &scope).starts_with("timeout -s INT -k 30s 1620s python -m pytest"));
        spec.timeout_secs = 600;
        assert!(test_command(&spec, &scope).starts_with("timeout -s INT -k 30s 540s python -m pytest"));
    }

    #[test]
    fn rust_test_command_is_unchanged() {
        let spec = propose("o/r", &["Cargo.toml".into()], &files(&[])).unwrap();
        let scope = ["-p".to_string(), "x".to_string()];
        assert_eq!(test_command(&spec, &scope), with_scope(&spec.test_cmd, &scope));
    }

    #[test]
    fn proposes_go_for_go_mod_repos() {
        let spec = propose("o/r", &["go.mod".into()], &files(&[("go.mod", "module x\n\ngo 1.22.3\n")])).expect("go");
        assert_eq!(spec.language, Language::Go);
        assert_eq!(spec.toolchain_image, "golang:1.22");
        assert_eq!(spec.build_cmd, "go test -count=1 -exec /bin/true {scope}");
        assert_eq!(spec.test_cmd, "go test -v -count=1 -timeout {timeout} {scope}");
        assert_eq!(
            spec.test_paths,
            ["**/*_test.go", "**/testdata/**", "**/tests/**"]
        );
        assert_eq!(spec.log_parser, LogParserKind::GoTest);
        assert_eq!(
            propose("o/r", &["go.mod".into()], &files(&[]))
                .unwrap()
                .toolchain_image,
            "golang:1"
        );
    }

    #[test]
    fn cargo_wins_when_a_repo_has_both_manifests() {
        let spec = propose("o/r", &["Cargo.toml".into(), "go.mod".into()], &files(&[])).unwrap();
        assert_eq!(spec.language, Language::Rust);
    }

    #[test]
    fn old_go_directives_are_clamped_to_an_image_that_still_builds() {
        assert_eq!(go_version("module x\ngo 1.13\n").as_deref(), Some("1.21"));
        assert_eq!(
            go_version("module x\ngo 1.23\ntoolchain go1.23.4\n").as_deref(),
            Some("1.23")
        );
        assert_eq!(go_version("module x\n"), None);
    }

    #[test]
    fn go_version_handles_prereleases_major_only_tabs_and_comments() {
        let cases = [
            ("module x\ngo 1.22rc1\n", Some("1.22")),
            ("module x\ngo 1.23beta2\n", Some("1.23")),
            ("module x\ngo 1\n", Some("1.21")),
            ("module x\ngo\t1.24 // min\n", Some("1.24")),
            ("module x\ngo 1.22.3\n", Some("1.22")),
            ("module x\ngo 1.13\n", Some("1.21")),
            ("module x\ntoolchain go1.23.4\n", None),
            ("module x\n// go 1.30\n", None),
        ];
        for (go_mod, expected) in cases {
            assert_eq!(go_version(go_mod).as_deref(), expected, "{go_mod:?}");
        }
    }

    #[test]
    fn go_scope_is_package_directories_with_dot_slash() {
        let files = [
            mf("pkg/a/a.go", "go.mod"),
            mf("pkg/a/a_test.go", "go.mod"),
            mf("main.go", "go.mod"),
        ];
        assert_eq!(
            go_task_scope(&files),
            Some(vec![".".into(), "./pkg/a".into()])
        );
    }

    #[test]
    fn go_testdata_maps_to_its_package_and_non_go_files_are_ignored() {
        let files = [
            mf("pkg/b/testdata/in.json", "go.mod"),
            mf("README.md", "go.mod"),
        ];
        assert_eq!(go_task_scope(&files), Some(vec!["./pkg/b".into()]));
    }

    #[test]
    fn a_go_file_inside_testdata_maps_to_the_package_above_it() {
        assert_eq!(
            go_task_scope(&[mf("pkg/b/testdata/fixture.go", "go.mod")]),
            Some(vec!["./pkg/b".into()])
        );
    }

    #[test]
    fn a_go_task_touching_only_non_go_files_tests_everything() {
        assert_eq!(
            go_task_scope(&[mf("go.mod", "go.mod")]),
            Some(vec!["./...".into()])
        );
    }

    #[test]
    fn files_in_nested_go_modules_are_dropped() {
        assert_eq!(go_task_scope(&[mf("tools/x.go", "tools/go.mod")]), None);
        let mixed = [mf("tools/x.go", "tools/go.mod"), mf("a/a.go", "go.mod")];
        assert_eq!(go_task_scope(&mixed), Some(vec!["./a".into()]));
    }

    #[test]
    fn go_specs_round_trip_as_lowercase() {
        assert_eq!(serde_json::to_string(&Language::Go).unwrap(), "\"go\"");
    }

    #[test]
    fn a_spec_saved_before_memory_mib_reads_the_default() {
        let mut saved = serde_json::to_value(propose("o/r", &["Cargo.toml".into()], &files(&[]))).unwrap();
        saved.as_object_mut().unwrap().remove("memory_mib");
        let spec: EnvSpec = serde_json::from_value(saved).expect("old spec");
        assert_eq!(spec.memory_mib, DEFAULT_MEMORY_MIB);
    }

    #[test]
    fn script_applies_patches_then_builds_then_tests() {
        let spec = propose("o/r", &["Cargo.toml".into()], &files(&[])).expect("rust");
        let script = eval_script(&spec, &cargo_scope(&["nasiko-compress".into()]));
        let apply = script.find("model.patch").expect("applies model patch");
        let build = script.find("--no-run").expect("builds");
        let test = script.find("--no-fail-fast").expect("tests");
        assert!(apply < build && build < test);
        assert!(script.contains("cargo test -p nasiko-compress --no-fail-fast"));
        assert_eq!(cargo_scope(&[]), vec!["--workspace"]);
    }

    fn tf(path: &str, in_tests: bool, change: ChangeKind) -> ChangedFile {
        ChangedFile { path: path.into(), owner: "".into(), in_tests, change }
    }
    fn t(path: &str) -> ChangedFile { tf(path, true, ChangeKind::Modified) }

    #[test]
    fn proposes_python_for_python_markers_and_cargo_then_go_win() {
        for root in [vec!["pyproject.toml"], vec!["setup.py"], vec!["setup.cfg"],
                     vec!["requirements.txt"], vec!["requirements-dev.txt"]] {
            let root: Vec<String> = root.into_iter().map(String::from).collect();
            assert_eq!(propose("o/r", &root, &files(&[])).unwrap().language, Language::Python);
        }
        assert!(propose("o/r", &["requirements.md".into(), "README.md".into()], &files(&[])).is_none());
        assert_eq!(propose("o/r", &["pyproject.toml".into(), "go.mod".into()], &files(&[])).unwrap().language, Language::Go);
        assert_eq!(propose("o/r", &["pyproject.toml".into(), "Cargo.toml".into()], &files(&[])).unwrap().language, Language::Rust);
    }

    #[test]
    fn python_spec_values_are_pinned() {
        let s = propose("o/r", &["pyproject.toml".into()], &files(&[])).unwrap();
        assert_eq!(s.toolchain_image, "python:3.11");
        assert_eq!(s.log_parser, LogParserKind::Pytest);
        assert_eq!(s.test_paths, ["**/tests/**", "**/test_*.py", "**/*_test.py", "**/conftest.py"]);
        assert_eq!(s.setup.len(), 7);
        assert!(s.setup.last().unwrap().contains("commit -q --amend --no-edit"));
        for cmd in [&s.build_cmd, &s.test_cmd] {
            assert!(cmd.contains("--rootdir=.") && cmd.contains("-o addopts= -o log_cli=false") && cmd.contains("{scope}"));
            assert!(cmd.contains("-p no:cacheprovider") && cmd.contains("--continue-on-collection-errors"));
        }
        assert!(s.test_cmd.starts_with("timeout -s INT -k 30s {timeout} python -m pytest -v -rfE --color=no"));
        assert!(s.setup[0].contains("'/build/' '/.eggs/'"));
        assert!(s.build_cmd.contains("--collect-only") && s.build_cmd.ends_with("|| [ $? -le 5 ]"));
        assert_eq!(serde_json::to_string(&Language::Python).unwrap(), "\"python\"");
    }

    #[test]
    fn python_version_floors_at_the_default_and_respects_upper_bounds() {
        let v = |s: &str| python_version(s).unwrap();
        assert_eq!(v("requires-python = \">=3.8\""), "3.11");
        assert_eq!(v("requires-python = \">=3.12\""), "3.12");
        assert_eq!(v("requires-python = \">=3.9,<3.12\""), "3.11");
        assert_eq!(v("requires-python = \">=3.8,<3.10\""), "3.9");
        assert_eq!(v("requires-python = \">=3.7,<3.11\""), "3.9");
        assert_eq!(v("requires-python = \"~=3.10.2\""), "3.10");
        assert_eq!(v("requires-python = \"==3.12.*\""), "3.12");
        assert_eq!(v("python_requires=\">=3.13\""), "3.13");
        assert_eq!(v("python_requires = >=3.8"), "3.11");
        assert_eq!(v("requires-python = \">=3\""), "3.11");
    }

    #[test]
    fn python_version_reads_python_version_files_and_ignores_noise() {
        assert_eq!(python_version("3.12.1\n").as_deref(), Some("3.12"));
        assert_eq!(python_version("3.10\n").as_deref(), Some("3.11"));
        assert_eq!(python_version("3.12\n\n[project]\nrequires-python = \">=3.10\"\n").as_deref(), Some("3.11"));
        assert_eq!(python_version("# requires-python = \">=3.13\"\n"), None);
        assert_eq!(python_version("pypy3.10\n"), None);
        assert_eq!(python_version("requires-python = \"<4\"\n"), None);
        assert_eq!(python_version("[project]\nname = \"x\"\n"), None);
    }

    #[test]
    fn toolchain_files_follow_the_detection_precedence() {
        let r = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(toolchain_files(&r(&["Cargo.toml", "go.mod", "pyproject.toml"])), ["rust-toolchain.toml", "rust-toolchain"]);
        assert_eq!(toolchain_files(&r(&["go.mod", "pyproject.toml"])), ["go.mod"]);
        assert_eq!(toolchain_files(&r(&["setup.py"])), [".python-version", "pyproject.toml", "setup.cfg", "setup.py"]);
        assert!(toolchain_files(&r(&["README.md"])).is_empty());
    }

    #[test]
    fn a_joined_rust_toolchain_pair_gives_the_same_channel_as_the_toml_alone() {
        let toml = "[toolchain]\nchannel = \"1.92\"\n";
        assert_eq!(rust_channel(&format!("{toml}\n1.80\n")), rust_channel(toml));
    }

    #[test]
    fn python_scope_is_the_directories_of_the_touched_test_side_files() {
        assert_eq!(python_task_scope(&[t("tests/test_a.py"), tf("src/pkg/a.py", false, ChangeKind::Modified)]), ["tests"]);
        assert_eq!(python_task_scope(&[t("tests/unit/test_a.py"), t("tests/integ/test_b.py")]), ["tests/integ", "tests/unit"]);
        assert_eq!(python_task_scope(&[t("src/pkg/test_x.py")]), ["src/pkg"]);
        assert_eq!(python_task_scope(&[t("test_root.py")]), ["."]);
    }

    #[test]
    fn python_scope_widens_for_conftest_and_data_and_drops_covered_entries() {
        assert_eq!(python_task_scope(&[t("tests/conftest.py"), t("tests/unit/test_a.py")]), ["tests"]);
        assert_eq!(python_task_scope(&[t("tests/data/in.json"), t("tests/test_a.py")]), ["tests"]);
        assert_eq!(python_task_scope(&[t("conftest.py"), t("tests/test_a.py")]), ["."]);
        assert_eq!(python_task_scope(&[t("tests/test_a.py"), t("tests_extra/test_b.py")]), ["tests", "tests_extra"]);
    }

    #[test]
    fn python_scope_skips_deleted_tests_keeps_added_ones_and_never_returns_empty() {
        assert_eq!(python_task_scope(&[tf("tests/new/test_n.py", true, ChangeKind::Added)]), ["tests/new"]);
        assert_eq!(python_task_scope(&[tf("tests/test_old.py", true, ChangeKind::Deleted)]), ["."]);
        assert_eq!(python_task_scope(&[tf("src/a.py", false, ChangeKind::Modified)]), ["."]);
        let s = python_task_scope(&[t("tests/test_a.py"), t("tests/test_b.py")]);
        assert!(s.iter().all(|e| !e.starts_with("./") && !e.ends_with('/')));
        assert_eq!(s, ["tests"]);
    }

    #[test]
    fn python_setup_commands_are_single_line_and_printf_keeps_a_literal_backslash_n() {
        let s = propose("o/r", &["pyproject.toml".into()], &files(&[])).unwrap();
        assert!(s.setup.iter().all(|c| !c.contains('\n')));
        assert!(s.setup[0].contains("'%s\\n'"));
    }

    fn sf(path: &str) -> ScopeFile {
        ScopeFile { path: path.into(), deleted: false }
    }

    #[test]
    fn jest_scope_lists_changed_test_files_literally() {
        let files = [sf("src/a.ts"), sf("src/a.test.ts"), sf("src/b.spec.tsx")];
        assert_eq!(
            js_task_scope(JsRunner::Jest, &files),
            ["--runTestsByPath", "'src/a.test.ts'", "'src/b.spec.tsx'"]
        );
    }
    #[test]
    fn vitest_scope_is_the_quoted_paths_alone() {
        assert_eq!(js_task_scope(JsRunner::Vitest, &[sf("src/a.test.ts")]), ["'src/a.test.ts'"]);
    }
    #[test]
    fn a_task_with_no_test_file_tests_everything() {
        assert!(js_task_scope(JsRunner::Jest, &[sf("src/a.ts"), sf("package.json")]).is_empty());
    }
    #[test]
    fn added_and_deleted_modules_do_not_change_the_scope() {
        let deleted_src = ScopeFile { path: "src/old.ts".into(), deleted: true };
        assert_eq!(
            js_task_scope(JsRunner::Vitest, &[deleted_src, sf("src/new.ts"), sf("src/new.test.ts")]),
            ["'src/new.test.ts'"]
        );
    }
    #[test]
    fn a_deleted_test_file_is_not_run() {
        let gone = ScopeFile { path: "src/a.test.ts".into(), deleted: true };
        assert!(js_task_scope(JsRunner::Vitest, &[gone]).is_empty());
    }
    #[test]
    fn snapshots_map_to_their_test_file() {
        assert_eq!(
            js_task_scope(JsRunner::Vitest, &[sf("src/__snapshots__/a.test.ts.snap"), sf("src/a.test.ts")]),
            ["'src/a.test.ts'"]
        );
    }
    #[test]
    fn route_style_paths_are_quoted_and_a_quote_widens_to_the_whole_suite() {
        assert_eq!(
            js_task_scope(JsRunner::Vitest, &[sf("app/(g)/[id]/page.test.tsx")]),
            ["'app/(g)/[id]/page.test.tsx'"]
        );
        assert!(js_task_scope(JsRunner::Vitest, &[sf("a/it's.test.ts"), sf("b.test.ts")]).is_empty());
    }
    #[test]
    fn which_paths_are_js_test_files() {
        for p in ["a.test.ts", "x/b.spec.mjs", "src/__tests__/helper.ts", "c.test.jsx"] {
            assert!(is_js_test_file(p), "{p}");
        }
        for p in ["a.ts", "contest.ts", "a.test.ts.orig", "latest.js", "a.test.json", "src/test.ts"] {
            assert!(!is_js_test_file(p), "{p}");
        }
    }
}
