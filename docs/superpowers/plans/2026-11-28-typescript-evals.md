# TypeScript/JavaScript Evals Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the replay-eval pipeline turn sessions on Node repositories (root `package.json`, tests run by jest or vitest) into tasks, build them, run the agent and grade them, the same way it already does for Cargo and Go.

**Architecture:** Same shape as the Go branch (`feat/go-evals`): `Language::TypeScript` and `LogParserKind::JsJson`, a branch in `spec::propose`, a pure scope function, harvest globs, a language arm in the CLI and server `test_scope`, and a Node env block in the eval image. Three things differ from Go and drive the design:
1. **Grading reads only the container's stdout/stderr** (`outcome.logs`, `server/src/evals/build.rs:290`). Files written under `/testbed` are never collected. So `test_cmd` writes the runner's JSON report to `/tmp`, then prints it between two sentinel lines. One parser handles jest and vitest, because vitest's `json` reporter uses jest's shape.
2. **The test binary is `./node_modules/.bin/<runner>`**, called directly. No package manager runs at test time, so npm, pnpm, yarn and bun differ only in the `setup` line.
3. **Scope is a list of explicit test files**, not packages. Added or deleted source modules need no special case (the Go lesson disappears); an empty scope means the whole suite.

Go leftovers this plan makes generic or fixes on the way: the manifest list copied in the CLI and server (Task 1); the literal `_test.go` in `is_test_target` (Task 6); stale `EVALS.md:47` and the inaccurate "no network" comment at `images.rs:89-91` (Task 7); `is_cargo` and `CARGO_BUILD_JOBS` stay Rust-only on purpose. `manifests_named_above`, `ModuleFile` and `go_task_scope` stay Go-only: Node needs no module lookup.

**Tech Stack:** Rust (edition 2024), `serde_json` (already a dependency of `nasiko-evals`), Docker, `node:<major>-bookworm` as the toolchain image.

**Spec:** No separate design doc. Rulings from the Go ledger (`.superpowers/sdd/2026-11-28-go-evals/progress.md`) and the Go behaviour spec carry over. Decisions are recorded in this plan.

## Global Constraints

- Serde names stay lowercase: `Language::TypeScript` serialises as `"typescript"` and `LogParserKind::JsJson` as `"jsjson"`. Specs saved as `"rust"`/`"go"` and `"cargo"`/`"gotest"` must still load. The variant covers plain JavaScript too; nothing tells TS from JS, because jest and vitest run both.
- No new crate dependencies. `serde_json` and `regex` are already regular dependencies of `nasiko-evals` (`evals/Cargo.toml:9,11`).
- Rust and Go behaviour must not change, except that harvest now also treats the JS test globs of Task 6 as test files in any repo. All existing tests in `nasiko-evals`, `nasiko` and `nasiko-server` must still pass.
- Run tests from `E:\nasiko hackathon\nasiko` with `cargo test -p nasiko-evals`, `cargo test -p nasiko` and `cargo test -p nasiko-server`. **The `nasiko-server` crate only compiles on Linux.** Verify it in Docker as the Go ledger records: `cargo check -p nasiko-server --tests` in `rust:1-trixie`.
- Detection precedence in `propose`: `Cargo.toml`, then `go.mod`, then (future Python manifests), then `package.json` last. Many Rust, Go and Python repos carry a `package.json` for docs or a web frontend, so it must never win over a real language manifest.
- Supported in v1: jest and vitest, package managers npm, pnpm, yarn classic and yarn berry (installed with the node-modules linker forced). Everything else returns `None` from `propose`, which the callers report as "unsupported": mocha, node:test, ava, bun (as package manager or `bun test`), a repo that commits `.pnp.cjs` (zero-install PnP), no runner in the root `dependencies`/`devDependencies`.
- Workspaces (npm, pnpm, yarn): supported only when the **root** `package.json` declares jest or vitest and running it from the root covers the packages (jest `projects`, vitest workspace). Per-package runners with nothing at the root give `None`. File paths in keys and scope stay relative to the repo root; there is no nested-module drop as in Go.
- Runner choice: `vitest` in dependencies wins; else `jest`; if both are present, `scripts.test` containing `vitest` picks vitest, otherwise jest.
- Image: `node:{major}-bookworm` (the full image, not `-slim`, so postinstall scripts that compile native modules find `python3`, `make` and `g++`). Major comes from `.nvmrc`, else `.node-version`, else `package.json` `engines.node`; clamped to at least `20`; unparsable or absent gives `node:22-bookworm`. Floor 20 because 18 is end of life and the OpenCode agent installed into the same image runs on the repo's Node.
- Env block: `ENV CI=true HUSKY=0\n`. `CI=true` keeps runners out of watch mode; `HUSKY=0` stops `prepare` hooks from failing without a git hook setup.
- Commands (exact strings; `{timeout}` is filled by `test_command`, `{scope}` by `with_scope`):
  - jest build: `./node_modules/.bin/jest --version`
  - jest test: `timeout {timeout} ./node_modules/.bin/jest --ci --maxWorkers=2 --json --outputFile=/tmp/nasiko-results.json {scope}; rc=$?; echo '---NASIKO-JSON-BEGIN---'; cat /tmp/nasiko-results.json 2>/dev/null; echo; echo '---NASIKO-JSON-END---'; exit $rc`
  - vitest build: `./node_modules/.bin/vitest --version`
  - vitest test: `timeout {timeout} ./node_modules/.bin/vitest run --reporter=default --reporter=json --outputFile.json=/tmp/nasiko-results.json {scope}; rc=$?; echo '---NASIKO-JSON-BEGIN---'; cat /tmp/nasiko-results.json 2>/dev/null; echo; echo '---NASIKO-JSON-END---'; exit $rc`
  - The build step has to be non-empty (`server/src/evals/api.rs:754-762`). `--version` runs no test and no repo code, and still fails when the install is broken (the binary is missing). It does not type-check: `tsc --noEmit` would reject tasks whose base commit already has type errors, and transform errors show up at test time anyway.
- `setup` (network on, runs after `git init` in the task image): first `echo node_modules >> .git/info/exclude` (otherwise the agent's `git add -A` diff would contain `node_modules`), then the install command:
  - npm with `package-lock.json` or `npm-shrinkwrap.json`: `npm ci`; npm with no lockfile: `npm install`
  - pnpm: `corepack enable && pnpm install --frozen-lockfile`
  - yarn classic: `corepack enable && yarn install --frozen-lockfile`
  - yarn berry: `corepack enable && YARN_NODE_LINKER=node-modules yarn install --immutable` (berry defaults to Plug'n'Play, and `.pnp.cjs` is usually gitignored so it cannot be used to detect PnP; forcing the linker makes `node_modules/.bin` exist either way)
  - Package manager detection: the `packageManager` field first (`pnpm@`, `yarn@1` is classic, `yarn@2` and up is berry, `npm@`, `bun@` is unsupported), else the lockfile (`pnpm-lock.yaml`; `yarn.lock` with `.yarnrc.yml` at the root meaning berry, else classic; `package-lock.json`; `bun.lock`/`bun.lockb` unsupported), else npm.
  - Postinstall scripts run (native modules such as esbuild need them); only the setup step has network.
- `test_paths` (harvest and spec): `**/*.test.{ext}` and `**/*.spec.{ext}` for ext in `ts tsx js jsx mjs cjs mts cts` (written out one glob each, no brace expansion), `**/__tests__/**`, `**/__snapshots__/**`, `**/__fixtures__/**`, `**/tests/**`. No `**/test/**`: `harvest_default` applies to every repo and the Go behaviour spec (U22) says `test/x.go` is not a test; jest and vitest files there are already caught by `*.test.*`. `__mocks__` is deliberately not a test path: mocks sit next to production code and the agent may need to edit them.
- Result keys: `"{path relative to /testbed}::{ancestor titles and test title joined with ' > '}"`. A repeated key inside one file gets ` #2`, ` #3`. A file that fails to load adds no entries.
- Test timeout: `timeout {timeout}` (90% of `timeout_secs`, via the existing `test_command`) so the shell, not the harness, ends a hang. If the runner is killed no JSON is printed and the result is empty.
- Scratch and smoke-test files go under `.eval-smoke/` (already in `.gitignore`).

## Review Focus

1. **Same test name in two files, or twice in one file** (`it('works')`): must give distinct keys. Pinned in Task 2.
2. **A test file that fails to load** (syntax or import error: suite `failed`, empty `assertionResults`) adds nothing and does not stop the other files. Pinned in Task 2.
3. **Unsupported repos fail cleanly:** Yarn PnP, bun, mocha, no runner, and a Cargo or Go repo that also has a `package.json` (stays Rust or Go). Pinned in Task 3.
4. **`node_modules` must not enter the agent's diff.** Pinned in Task 3 (setup exclude line) and checked in Task 8.
5. **Paths with `[id]`, `(group)`, spaces or a quote** (Next.js layouts) must be shell-safe in the scope; a path that cannot be quoted widens to the whole suite instead of being dropped. Pinned in Task 4.
6. **A run with no JSON** (killed on timeout, runner crash) gives an empty result, not a panic. Pinned in Task 2.

---

### Task 1: One manifest list, and `propose` takes the repo's manifest files

The Go work left `["rust-toolchain.toml", "rust-toolchain", "go.mod"]` copied in `cli/src/commands/eval/build.rs:23` and `server/src/evals/harvest.rs:220`, and `propose` takes a single `toolchain: Option<&str>`. Node needs `package.json`, `.nvmrc` and `.node-version` as well. This task makes that generic and changes no behaviour.

**Files:**
- Modify: `evals/src/spec.rs` (`propose`, L58-117; its tests, L487-530 and the Go tests that call `propose`). Run `grep -rn "propose(" evals cli server` first: other callers include the tests in `evals/src/images.rs` and `evals/tests/go_acceptance.rs`; update all of them.
- Modify: `cli/src/commands/eval/build.rs:19-31` (`spec_detect`), `server/src/evals/harvest.rs:211-230` (`ensure_spec`), `cli/src/commands/eval/build.rs` test (~L351-361).
- Test: `mod tests` in `evals/src/spec.rs`.

**Interfaces:**
- Produces:
  - `pub const MANIFEST_FILES: [&str; 6] = ["rust-toolchain.toml", "rust-toolchain", "go.mod", "package.json", ".nvmrc", ".node-version"];`
  - `pub fn propose(repo: &str, root_files: &[String], files: &BTreeMap<String, String>) -> Option<EnvSpec>`: `files` maps a root file name from `MANIFEST_FILES` to its text, for those that exist. Rust takes its toolchain from `rust-toolchain.toml` then `rust-toolchain`; Go from `go.mod`. Previous results are unchanged.
- Both callers read every name in `MANIFEST_FILES` that appears in `root_files` and pass the map (the CLI with `repo.file_at("HEAD", name)`, the server with `forge.file_at(head, name).await?`).

- [ ] **Step 1: Write the failing test** (and rewrite the existing calls in `spec.rs` tests: `Some("module x\ngo 1.22\n")` becomes `files(&[("go.mod", "module x\ngo 1.22\n")])`).

```rust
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
```

- [ ] **Step 2: Run it and check it fails** — `cargo test -p nasiko-evals spec::` — compile error: `files` argument type.
- [ ] **Step 3: Implement** the signature change; keep the Rust and Go bodies, reading their text from the map. Replace both callers' inline lists with `MANIFEST_FILES`.
- [ ] **Step 4: Run all three crates** — `cargo test -p nasiko-evals && cargo test -p nasiko` (server later, in Docker). Expected: PASS, no behaviour change.
- [ ] **Step 5: Commit** `git add evals/src/spec.rs cli/src/commands/eval/build.rs server/src/evals/harvest.rs && git commit -m "refactor(evals): propose reads a map of manifest files"`

---

### Task 2: jest-shaped JSON parser

**Files:**
- Modify: `evals/src/testlog.rs:7-43` (enum, `swebench_name`, `parse`) and add `fn parse_js_json`.
- Test: `mod tests` in `evals/src/testlog.rs`.

**Interfaces:**
- Produces:
  - `LogParserKind::JsJson`, serialised `"jsjson"`, `swebench_name() == "parse_log_jsjson"`.
  - `parse(LogParserKind::JsJson, &str) -> TestResults`.
  - `pub const JS_JSON_BEGIN: &str = "---NASIKO-JSON-BEGIN---";` and `pub const JS_JSON_END: &str = "---NASIKO-JSON-END---";` (Task 3 builds the commands from the same literals).

Behaviour: collect every block between a `JS_JSON_BEGIN` line and the next `JS_JSON_END` line. Both markers must start at column 0 (a test that logs an indented marker does not count). Parse each block with `serde_json`; a block that fails to parse is skipped. For each `testResults[]` entry: strip a leading `/testbed/` from `name`; for each `assertionResults[]` entry the key is `"{name}::{ancestorTitles..., title}"` joined with `" > "`. Status: `passed` gives Passed, `failed` gives Failed, `pending`, `skipped`, `todo`, `disabled` give Ignored, anything else adds nothing. A key already seen in the same file gets ` #2`, ` #3`. An entry with an empty `assertionResults` adds nothing.

- [ ] **Step 1: Write the failing tests**

```rust
fn js_log(json: &str) -> String {
    format!("noise\n---NASIKO-JSON-BEGIN---\n{json}\n---NASIKO-JSON-END---\n")
}
const JS_OK: &str = r#"{"testResults":[
 {"name":"/testbed/src/a.test.ts","status":"failed","assertionResults":[
   {"ancestorTitles":["Parser"],"title":"reads","status":"passed"},
   {"ancestorTitles":["Parser","nested"],"title":"fails","status":"failed"},
   {"ancestorTitles":[],"title":"later","status":"pending"},
   {"ancestorTitles":[],"title":"someday","status":"todo"},
   {"ancestorTitles":[],"title":"dup","status":"passed"},
   {"ancestorTitles":[],"title":"dup","status":"failed"}]},
 {"name":"/testbed/src/b.test.ts","status":"passed","assertionResults":[
   {"ancestorTitles":["Parser"],"title":"reads","status":"passed"}]},
 {"name":"/testbed/src/broken.test.ts","status":"failed","assertionResults":[]}]}"#;

#[test]
fn js_results_are_keyed_by_file_so_same_names_do_not_collide() {
    let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
    assert_eq!(r.get("src/a.test.ts::Parser > reads"), Some(&TestStatus::Passed));
    assert_eq!(r.get("src/b.test.ts::Parser > reads"), Some(&TestStatus::Passed));
}
#[test]
fn js_nested_skipped_todo_and_failed_statuses() {
    let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
    assert_eq!(r.get("src/a.test.ts::Parser > nested > fails"), Some(&TestStatus::Failed));
    assert_eq!(r.get("src/a.test.ts::later"), Some(&TestStatus::Ignored));
    assert_eq!(r.get("src/a.test.ts::someday"), Some(&TestStatus::Ignored));
}
#[test]
fn js_duplicate_names_in_one_file_get_a_counter() {
    let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
    assert_eq!(r.get("src/a.test.ts::dup"), Some(&TestStatus::Passed));
    assert_eq!(r.get("src/a.test.ts::dup #2"), Some(&TestStatus::Failed));
}
#[test]
fn a_js_suite_that_fails_to_load_adds_nothing_and_parsing_continues() {
    let r = parse(LogParserKind::JsJson, &js_log(JS_OK));
    assert!(!r.keys().any(|k| k.starts_with("src/broken.test.ts")));
    assert_eq!(r.len(), 7);
}
#[test]
fn js_without_a_json_block_or_with_a_bad_one_is_empty() {
    assert!(parse(LogParserKind::JsJson, "PASS src/a.test.ts\n").is_empty());
    assert!(parse(LogParserKind::JsJson, &js_log("{not json")).is_empty());
    assert!(parse(LogParserKind::JsJson, "---NASIKO-JSON-BEGIN---\n").is_empty()); // killed mid-run
}
#[test]
fn an_indented_marker_inside_test_output_is_not_a_block() {
    let log = "  ---NASIKO-JSON-BEGIN---\n{\"testResults\":[]}\n  ---NASIKO-JSON-END---\n";
    assert!(parse(LogParserKind::JsJson, log).is_empty());
}
#[test]
fn js_parser_serialises_as_jsjson() {
    assert_eq!(serde_json::to_string(&LogParserKind::JsJson).unwrap(), "\"jsjson\"");
    assert_eq!(LogParserKind::JsJson.swebench_name(), "parse_log_jsjson");
}
```

- [ ] **Step 2: Run and check it fails** — `cargo test -p nasiko-evals testlog::` — compile error, no `JsJson`.
- [ ] **Step 3: Implement `fn parse_js_json(output: &str) -> TestResults`** plus the two consts and the enum/dispatch arms, using `serde_json::Value` (no new structs).
- [ ] **Step 4: Run and check it passes** — same command; the existing cargo and Go tests stay green.
- [ ] **Step 5: Commit** `git add evals/src/testlog.rs && git commit -m "feat(evals): parse jest and vitest JSON reports"`

---

### Task 3: Node spec proposal

**Files:**
- Modify: `evals/src/spec.rs`: `Language` (add `TypeScript`), `propose` (new branch after Go), new items below.
- Modify (stub arms so the workspace compiles): `evals/src/images.rs` (`language_env`), `cli/src/commands/eval/build.rs` and `server/src/evals/build.rs` (`test_scope`).
- Test: `mod tests` in `evals/src/spec.rs`.

**Interfaces:**
- Consumes: `propose(repo, root_files, &BTreeMap)` (Task 1), `LogParserKind::JsJson`, `JS_JSON_BEGIN/END` (Task 2).
- Produces:
  - `Language::TypeScript` (`"typescript"`), with a doc comment saying it covers JavaScript.
  - `pub const DEFAULT_NODE_IMAGE: &str = "node:22-bookworm";` and `pub const MIN_NODE_MAJOR: u32 = 20;`
  - `pub fn node_image(nvmrc: Option<&str>, package_json: &serde_json::Value) -> String`: the `.nvmrc`/`.node-version` text (first one that exists), else `engines.node`. Take the first run of digits as the major; ignore a leading `v`, `^`, `>=`, `~`, `lts/*`.
  - `pub enum JsRunner { Jest, Vitest }` and `pub fn js_runner_of(spec: &EnvSpec) -> JsRunner` (Vitest when `spec.test_cmd` contains `"/vitest "`, else Jest; Task 4 and 7 use it).
- The TypeScript spec `propose` returns:

| Field | Value |
|---|---|
| `language` | `Language::TypeScript` |
| `toolchain_image` | `node_image(...)` |
| `system_packages` | `vec![]` |
| `setup` | `["echo node_modules >> .git/info/exclude", <install command>]` per Global Constraints |
| `build_cmd`, `test_cmd` | the runner's strings from Global Constraints |
| `test_paths` | the globs from Global Constraints |
| `log_parser` | `LogParserKind::JsJson` |
| `timeout_secs` | `1800` |
| `memory_mib` | `DEFAULT_MEMORY_MIB` |

  `propose` returns `None` for the unsupported cases listed in Global Constraints (no runner, bun, PnP, mocha-only).

- [ ] **Step 1: Write the failing tests**

```rust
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
    assert_eq!(s.log_parser, LogParserKind::JsJson);
}
#[test]
fn vitest_wins_over_jest_unless_the_test_script_says_otherwise() {
    let both = pkg(r#""jest":"1","vitest":"2""#, "");
    assert!(node(&[("package.json", &both)], &["package.json"]).unwrap().test_cmd.contains("vitest run"));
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
    // workspace root with no runner of its own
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
fn node_image_follows_nvmrc_then_engines_and_never_goes_below_20() {
    let v = |s: &str| serde_json::from_str::<serde_json::Value>(s).unwrap();
    assert_eq!(node_image(Some("v18.19.0\n"), &v("{}")), "node:20-bookworm");
    assert_eq!(node_image(Some("22"), &v(r#"{"engines":{"node":">=18"}}"#)), "node:22-bookworm");
    assert_eq!(node_image(None, &v(r#"{"engines":{"node":"^20.11 || ^22"}}"#)), "node:20-bookworm");
    assert_eq!(node_image(None, &v(r#"{"engines":{"node":">=24"}}"#)), "node:24-bookworm");
    assert_eq!(node_image(Some("lts/*"), &v("{}")), "node:22-bookworm");
    assert_eq!(node_image(None, &v("{}")), "node:22-bookworm");
}
#[test]
fn typescript_specs_round_trip_as_lowercase() {
    assert_eq!(serde_json::to_string(&Language::TypeScript).unwrap(), "\"typescript\"");
}
```

- [ ] **Step 2: Run and check it fails** — `cargo test -p nasiko-evals spec::` — compile errors (`TypeScript`, `node_image`).
- [ ] **Step 3: Implement** the items above. Add `TypeScript` arms to every exhaustive `match spec.language` the compiler flags (`images.rs::language_env`, both `test_scope` functions) with a `todo!()`-free minimal body: `images.rs` returns `""` until Task 5, the two `test_scope` functions return their error or `None` until Task 7.
- [ ] **Step 4: Run and check it passes** — `cargo test -p nasiko-evals`. Existing Rust and Go proposal tests stay green.
- [ ] **Step 5: Commit** `git add evals/src cli/src/commands/eval/build.rs server/src/evals/build.rs && git commit -m "feat(evals): propose jest and vitest specs for Node repos"`

---

### Task 4: Test-file scope

**Files:**
- Modify: `evals/src/spec.rs` (next to `go_task_scope`).
- Test: `mod tests` in `evals/src/spec.rs`.

**Interfaces:**
- Consumes: `JsRunner` (Task 3).
- Produces:
  - `pub struct ScopeFile { pub path: String, pub deleted: bool }` (derive `Debug, Clone, PartialEq, Eq`).
  - `pub fn js_task_scope(runner: JsRunner, files: &[ScopeFile]) -> Vec<String>`. `Vec::new()` means the whole suite (the commands run with an empty `{scope}`).
  - `pub fn is_js_test_file(path: &str) -> bool`: file name is `*.test.*` or `*.spec.*` with extension `ts tsx js jsx mjs cjs mts cts`, or any file under a `__tests__` component. Task 6 reuses it.

Rules for `js_task_scope`:
1. Test files that are not deleted give their own path. A `__snapshots__/X.snap` gives `<dir above __snapshots__>/X` when `X` is a test file. Everything else (source, fixtures, config, `package.json`) adds nothing: source being added, renamed or deleted needs no special case because tests are named explicitly.
2. Sort and dedupe.
3. Each path is wrapped in single quotes. A path containing `'` cannot be quoted, so the whole result becomes `Vec::new()`.
4. Jest prefixes the list with the entry `--runTestsByPath` (literal paths, no regex escaping). Vitest takes the quoted paths as plain filters. If no paths remain, return `Vec::new()` for both.

- [ ] **Step 1: Write the failing tests**

```rust
fn sf(path: &str) -> ScopeFile { ScopeFile { path: path.into(), deleted: false } }

#[test]
fn jest_scope_lists_changed_test_files_literally() {
    let files = [sf("src/a.ts"), sf("src/a.test.ts"), sf("src/b.spec.tsx")];
    assert_eq!(js_task_scope(JsRunner::Jest, &files),
        ["--runTestsByPath", "'src/a.test.ts'", "'src/b.spec.tsx'"]);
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
    assert_eq!(js_task_scope(JsRunner::Vitest, &[deleted_src, sf("src/new.ts"), sf("src/new.test.ts")]), ["'src/new.test.ts'"]);
}
#[test]
fn a_deleted_test_file_is_not_run() {
    let gone = ScopeFile { path: "src/a.test.ts".into(), deleted: true };
    assert!(js_task_scope(JsRunner::Vitest, &[gone]).is_empty());
}
#[test]
fn snapshots_map_to_their_test_file() {
    assert_eq!(js_task_scope(JsRunner::Vitest, &[sf("src/__snapshots__/a.test.ts.snap"), sf("src/a.test.ts")]), ["'src/a.test.ts'"]);
}
#[test]
fn route_style_paths_are_quoted_and_a_quote_widens_to_the_whole_suite() {
    assert_eq!(js_task_scope(JsRunner::Vitest, &[sf("app/(g)/[id]/page.test.tsx")]), ["'app/(g)/[id]/page.test.tsx'"]);
    assert!(js_task_scope(JsRunner::Vitest, &[sf("a/it's.test.ts"), sf("b.test.ts")]).is_empty());
}
#[test]
fn which_paths_are_js_test_files() {
    for p in ["a.test.ts", "x/b.spec.mjs", "src/__tests__/helper.ts", "c.test.jsx"] { assert!(is_js_test_file(p), "{p}"); }
    for p in ["a.ts", "contest.ts", "a.test.ts.orig", "latest.js", "a.test.json", "src/test.ts"] { assert!(!is_js_test_file(p), "{p}"); }
}
```

- [ ] **Step 2: Run and check it fails** — `cargo test -p nasiko-evals spec::` — compile error.
- [ ] **Step 3: Implement** `ScopeFile`, `js_task_scope`, `is_js_test_file`.
- [ ] **Step 4: Run and check it passes** — `cargo test -p nasiko-evals spec::`.
- [ ] **Step 5: Commit** `git add evals/src/spec.rs && git commit -m "feat(evals): scope Node tasks by changed test file"`

---

### Task 5: Node settings in the eval image

**Files:**
- Modify: `evals/src/images.rs:34-61` (consts, `env_dockerfile`) and `:128-133` (`language_env`).
- Test: the image tests in `evals/src/images.rs`.

**Interfaces:**
- Consumes: `Language::TypeScript`, `propose` (Task 3).
- Produces: `const TS_ENV: &str = "ENV CI=true HUSKY=0\n";` returned by `language_env` for `TypeScript`. When `spec.language == Language::TypeScript`, `env_dockerfile` omits the two `COPY --from={NODE_IMAGE}` lines and the `ln -sf` npm symlink (the toolchain image is already Node, and copying Node 22 over the repo's Node 20 would silently change its version) and keeps the `npm install -g opencode-ai@{version}` line. Rust and Go Dockerfile bytes are unchanged, so existing image tags stay stable.

- [ ] **Step 1: Write the failing tests**

```rust
fn node_spec() -> EnvSpec {
    let files: BTreeMap<String, String> =
        [("package.json".to_string(), r#"{"devDependencies":{"vitest":"2"},"engines":{"node":">=20"}}"#.to_string())].into();
    spec::propose("o/r", &["package.json".into(), "pnpm-lock.yaml".into()], &files).unwrap()
}
#[test]
fn node_images_keep_the_repos_node_and_install_the_agent_with_its_npm() {
    let df = env_dockerfile(&node_spec());
    assert!(df.starts_with("FROM node:20-bookworm\n"));
    assert!(!df.contains("COPY --from=node:22"));
    assert!(df.contains("npm install -g opencode-ai@"));
    assert!(df.contains("ENV CI=true HUSKY=0"));
}
#[test]
fn go_images_still_copy_node_for_the_agent() {
    let go = spec::propose("o/r", &["go.mod".into()], &BTreeMap::new()).unwrap();
    assert!(env_dockerfile(&go).contains("COPY --from=node:22-bookworm-slim"));
}
#[test]
fn the_node_task_image_excludes_node_modules_before_installing() {
    let df = task_dockerfile(&node_spec(), "env:tag", &[]);
    let exclude = df.find("RUN echo node_modules >> .git/info/exclude").unwrap();
    assert!(exclude < df.find("RUN corepack enable && pnpm install").unwrap());
}
```

(Match the real `task_dockerfile` argument list when writing the third test.)

- [ ] **Step 2: Run and check it fails** — `cargo test -p nasiko-evals images::`.
- [ ] **Step 3: Implement** the language switch for the Node COPY block and `language_env`.
- [ ] **Step 4: Run and check it passes** — `cargo test -p nasiko-evals images::` (existing Rust and Go image tests included).
- [ ] **Step 5: Commit** `git add evals/src/images.rs && git commit -m "feat(evals): Node eval images keep the repo's Node and ignore node_modules"`

---

### Task 6: Harvest recognises JS tests

**Files:**
- Modify: `evals/src/diff.rs:126-145` (`harvest_default`), `evals/src/harvest.rs:267-289` (`has_tests`, `is_test_target`).
- Test: `mod tests` in `evals/src/harvest.rs`.

**Interfaces:**
- Consumes: `is_js_test_file` (Task 4).
- Produces: `harvest_default` gains the `test_paths` globs from Global Constraints (so it stays the union of Rust, Go and JS). `is_test_target`'s `[file]` arm gains `|| spec::is_js_test_file(file)`, so `tests/foo.test.ts` is not dropped by `has_tests` as "helper only" (the Go lesson). Anything under `__tests__/` counts (jest's default `testMatch` runs every file there); a helper under `tests/` without a `.test`/`.spec` name still does not count.

- [ ] **Step 1: Write the failing tests** (use the same diff-builder helper the Go tests use, `go_diff()` style)

```rust
#[test]
fn js_test_files_snapshots_and_fixtures_are_split_into_the_test_patch() {
    // diff touching src/a.ts, src/a.test.ts, src/__snapshots__/a.test.ts.snap, test/fixtures/in.json
    let split = split(&js_diff()).unwrap();
    assert_eq!(split.test.iter().map(|f| f.path()).collect::<Vec<_>>(),
        ["src/__snapshots__/a.test.ts.snap", "src/a.test.ts", "test/fixtures/in.json"]);
    assert!(has_tests(&split));
}
#[test]
fn js_tests_under_a_tests_folder_still_count() {
    assert!(has_tests(&split(&js_tests_folder_diff()).unwrap())); // only tests/api.test.ts
}
#[test]
fn a_js_commit_with_only_source_and_a_mock_is_dropped() {
    assert!(!has_tests(&split(&js_mock_diff()).unwrap())); // src/a.ts and src/__mocks__/b.ts
}
```

Helpers `js_diff()`, `js_tests_folder_diff()`, `js_mock_diff()` return unified-diff `String`s in the format the existing harvest tests feed to `split`.

- [ ] **Step 2: Run and check they fail** — `cargo test -p nasiko-evals harvest::`.
- [ ] **Step 3: Implement** the globs and the `is_test_target` change.
- [ ] **Step 4: Run the crate** — `cargo test -p nasiko-evals`. Rust and Go harvest tests stay green.
- [ ] **Step 5: Commit** `git add evals/src/diff.rs evals/src/harvest.rs && git commit -m "feat(evals): harvest JS test files, snapshots and fixtures as tests"`

---

### Task 7: Wire Node through the CLI and server, docs

**Files:**
- Modify:
  - `cli/src/commands/eval/build.rs`: `spec_detect` context text, `test_scope` (L170-208, add the arm).
  - `server/src/evals/build.rs:126-168` (`test_scope`), `server/src/evals/harvest.rs:161-165` (rejection text).
  - `docs/EVALS.md:24, 47, 140, 143-144`.
- Test: `cli/src/commands/eval/build.rs` tests (next to the Go ones, ~L351-361).

**Interfaces:**
- Consumes: `ScopeFile`, `js_task_scope`, `js_runner_of`, `Language::TypeScript` (Tasks 3-4).
- Produces: in both scope functions a `TypeScript` arm with no IO (no manifest lookup, unlike Cargo and Go): build `ScopeFile { path, deleted: file.new_path.is_none() }` from the fix and test patch files and return `js_task_scope(js_runner_of(spec), &files)`. CLI returns `Ok(Vec<String>)`; server returns `Ok(Some(..))` (an empty scope is a valid answer: whole suite).
- Exact strings:
  - `spec_detect` context: `"only Cargo (Rust), Go, and Node (jest or vitest, no Plug'n'Play) repositories are supported so far"`.
  - Server rejection: `"unsupported: only Cargo (Rust), Go and Node (jest or vitest) repositories can be built so far"`.
  - `EVALS.md:47` (stale since Go): `* Claude Code sessions, and Cargo, Go or Node (jest, vitest) repositories only.` Line 140 the same; line 143: `* Tests run per affected Cargo package, Go package directory or changed Node test file; …`.
  - `EVALS.md:24` gets one sentence: for Node, the scope is each changed test file (`--runTestsByPath` for jest), or the whole suite when no test file changed.
- The agent prompt (`prompt.rs:222-224`, rule 5) already prints `build_cmd` and `test_cmd` filled with the scope. No prompt change; Task 8 checks that the agent can read the output.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn node_repos_get_a_jest_spec_and_a_test_file_scope() {
    let files: BTreeMap<String, String> =
        [("package.json".to_string(), r#"{"devDependencies":{"jest":"29"}}"#.to_string())].into();
    let spec = spec::propose("o/r", &["package.json".into()], &files).unwrap();
    let scope = spec::js_task_scope(spec::js_runner_of(&spec), &[spec::ScopeFile { path: "src/a.test.ts".into(), deleted: false }]);
    assert!(spec::test_command(&spec, &scope).contains("--json --outputFile=/tmp/nasiko-results.json --runTestsByPath 'src/a.test.ts'; rc=$?;"));
}
```

- [ ] **Step 2: Run it, check it compiles and passes** (contract test, green on arrival, like Go's T5) — `cargo test -p nasiko`. TDD red evidence for the wiring is the compile error when the new `Language` arm is missing.
- [ ] **Step 3: Implement** the arms, strings and docs.
- [ ] **Step 4: Run everything** — `cargo test -p nasiko-evals && cargo test -p nasiko`. Then, on Linux in Docker (`rust:1-trixie`, as the ledger records): `cargo check -p nasiko-server --tests` and `cargo test -p nasiko-server`. The server crate does not compile on Windows, so this is the only proof for the server hunks.
- [ ] **Step 5: Commit** `git add cli/src/commands/eval/build.rs server/src/evals/build.rs server/src/evals/harvest.rs docs/EVALS.md && git commit -m "feat: build and scope Node eval tasks in the CLI and server"`

---

### Task 8: End-to-end smoke test on real Node repos

**Files:**
- Nothing committed. Work under `.eval-smoke/` (already ignored).

- [ ] **Step 1: Pick two small repos with a root `package.json`: one on jest (npm) and one on vitest (pnpm or yarn). Clone into `.eval-smoke/<repo>`.** In a Claude Code session in each clone, make one fix with a matching `*.test.ts` change and commit it.
- [ ] **Step 2: Run the local pipeline** (check `nasiko eval local <cmd> --help` first): `init`, `harvest --repo .eval-smoke/<repo>`, `spec detect`, `build`, `run --dataset … --model …`, `report`.
- [ ] **Step 3: Check these, and record each as passed or failed with where it failed:**
  - `spec detect` prints `"language": "typescript"`, a `node:` image, the right runner and the right install line.
  - `build` gives a scope of the changed test files; the gate shows the new test as fail-to-pass with keys `src/x.test.ts::Describe > name`.
  - Network off: the build and test commands run in a `--network none` container using only the image (proves `node_modules` is baked in and the runner does not fetch).
  - Agent-visible output: run `test_cmd` by hand. The human report is still readable above the JSON block. If jest `--json` hides it, change the jest command to also pass `--reporters=default` and update Task 3's pinned string.
  - `git status --porcelain` inside the task image shows no `node_modules`; the agent's `raw.patch` is small.
  - JSON size: the runtime keeps only the last `BATCH_LOG_MAX_BYTES` (4 MiB, `runtime/src/batch.rs:95`) of the logs. If the block is cut at the front the `BEGIN` marker is lost and the result is silently empty. Measure the block on a repo with many failures. If it nears 1 MiB, filter it in the command with `node -e` (drop `failureMessages` and `message`) rather than truncating it with `head -c`, which would break the JSON, and update the pinned strings.
  - Newest Node: try `.nvmrc` 24 and 25 (does `-bookworm` exist, does `corepack` ship). If not, cap the major at the newest working one and record the cap in `node_image`.
  - A repo with a husky `prepare` script and one with a native postinstall (esbuild) install cleanly.
- [ ] **Step 4: Record the outcome in the PR description.** Don't commit anything from `.eval-smoke/`.
