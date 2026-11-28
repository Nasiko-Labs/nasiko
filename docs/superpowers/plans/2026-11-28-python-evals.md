# Python Evals Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Let the replay-eval pipeline turn sessions on Python repositories (root `pyproject.toml`, `setup.py`, `setup.cfg` or `requirements*.txt`) into tasks, build them, run the agent and grade them, the same way it already does for Cargo and Go.

**Architecture:** Branch `feat/go-evals` already made `EnvSpec` the recipe and put one `match spec.language` in the CLI and server `test_scope`. This plan adds a Python branch at each of those places:
- `Language::Python` and `LogParserKind::Pytest`;
- a Python case in `spec::propose`, plus `spec::python_version`;
- a pure `spec::python_task_scope` that maps changed test-side files to test directories;
- a `PY_ENV` block in the eval image;
- Python test globs in harvest.

First a behaviour-preserving task generalises the Go-only names (`ModuleFile`) and the duplicated diff-walking loop, so Python does not add a third copy. Everything downstream of the spec (eval script, Docker build, gate, grading via `testlog::parse(spec.log_parser, ...)`) stays as it is.

**Tech Stack:** Rust (edition 2024), serde, Docker, `python:<major.minor>` images (Debian, full not slim, so gcc is present), pytest.

**Spec:** No separate design doc. Authorities: this plan, the Go plan `docs/superpowers/plans/2026-11-28-go-evals.md`, and the Go ledger `.superpowers/sdd/2026-11-28-go-evals/progress.md` (lessons F1-F3, u21, u23). Decisions are recorded here.

## Global Constraints

- Serde names stay lowercase: `Language::Python` serialises as `"python"`, `LogParserKind::Pytest` as `"pytest"`. Specs saved as `"rust"`/`"cargo"`/`"go"`/`"gotest"` must still load.
- No new crate dependencies. Parse with string operations.
- Rust and Go behaviour must not change, with these exceptions, each pinned by a test: `harvest_default` gains three `.py` globs (Task 5), and the toolchain text a Cargo or Go repo passes to `propose` is built by the new `toolchain_files` helper (Task 3; same value as today, minus the old accident of feeding `go.mod` to `rust_channel`). All existing tests in `nasiko-evals`, `nasiko` and `nasiko-server` must still pass.
- Detection precedence: **Cargo.toml > go.mod > Python markers.** Reason: Cargo and Go repos routinely carry `pyproject.toml` or `requirements.txt` (bindings, docs tooling, maturin); pure Python repos almost never carry `Cargo.toml` or `go.mod`. Known loss: Python projects with a Rust extension (maturin, setuptools-rust) are detected as Rust. Parked.
- Python markers (root files): `pyproject.toml`, `setup.py`, `setup.cfg`, or a name that starts with `requirements` and ends with `.txt`.
- Image: `python:{major.minor}`. Default `DEFAULT_PYTHON_IMAGE = "python:3.11"`. Version rule in Task 3 (`python_version`). Floor of 3.9 applies only when an upper bound forces a lower image. Reason for 3.11 as the floor: modern dependency pins need 3.10 or later, and 3.12 removed `distutils` and `imp`, which old repos still import.
- Supported test runner: **pytest only.** `unittest`-style test classes run under pytest. Django's runner, nose, tox and `manage.py test` are not supported (the gate drops such tasks).
- Environment setup (network on, as `RUN` lines): pip only. Supported: `pip install -e ".[test,tests,testing,dev]"` with fallbacks, `requirements*.txt` files, and PEP 735 dependency groups through `pip install --group`. Not supported, documented as gaps: uv or pdm lock files, legacy Poetry dependency groups, tox deps, conda.
- Test command (exact): `timeout -s INT -k 30s 25m python -m pytest -v -rfE --color=no --rootdir=. -o addopts= -p no:cacheprovider --continue-on-collection-errors {scope}`. Why each part:
  - `-v`: one `nodeid STATUS` line per test, which the agent under test (prompt rule 5, `prompt.rs:222-224`) can also read;
  - `-rfE`: collection errors only appear in the short summary;
  - `--rootdir=.` (cwd is `/testbed`): node ids are always repo-relative, whatever the scope arguments are;
  - `-o addopts=`: a repo's `addopts` (`-q` cancels `-v`, `-x`, `--cov`, `-n auto`) would break the parser or the result set;
  - `-p no:cacheprovider`: no `.pytest_cache` in the work tree;
  - `--continue-on-collection-errors`: otherwise one unimportable module stops the whole run;
  - `timeout -s INT ... 25m`: ends the run before `timeout_secs` (1800) with parseable output, as Go's `-timeout 25m` does (the ledger's parked u21 applies here too).
- Build command (exact): `python -m pytest --collect-only -q --rootdir=. -o addopts= -p no:cacheprovider --continue-on-collection-errors {scope} || [ $? -le 5 ]`. It must be non-empty (`server/src/evals/api.rs:754-762`). **Pytest exit codes 0-5 all count as success**; only "pytest could not start" (127, a crash) fails the build. Reason, from `gate::judge`: if both the Before run and the pristine run report `built=false`, the task is rejected as `BaseDoesNotBuild`. The commonest Python fail-to-pass shape is a new test that imports a symbol the base lacks (collection error at Before) in a file the pristine tree lacks (exit 4). A strict build would reject it.
- Collecting still imports `conftest.py` and every test module, so import-time side effects run during the build step (the Go `TestMain` lesson, F1). Test bodies and fixtures do not run. Side effects that need the network fail offline; they fail identically in the test run, so the gate drops those tests.
- Env block for Python images: `ENV PYTHONDONTWRITEBYTECODE=1 PYTHONUNBUFFERED=1 PYTHONHASHSEED=0 PIP_NO_CACHE_DIR=1 PIP_DISABLE_PIP_VERSION_CHECK=1\n`. `PYTHONUNBUFFERED` matters: when `timeout` interrupts, buffered `-v` lines would be lost.
- Test globs, `spec.test_paths` (used by `without_tests` on the model's patch): `["**/tests/**", "**/test_*.py", "**/*_test.py", "**/conftest.py"]`. These must be a subset of `TestPathRules::harvest_default()` (which builds the gold split), and both must classify the same sample paths the same way (Task 5 table test). `test/` (singular) is deliberately not a glob, because the Go rules require `test/x.go` to stay a source file; files in it are still caught by name.
- `timeout_secs`: `1800`. `memory_mib`: `DEFAULT_MEMORY_MIB`. `system_packages`: `vec![]` (the full `python` image has a compiler; people can add `libpq-dev` and similar through `PUT /api/evals/specs/...`).
- Scratch and smoke files go under `.eval-smoke/` (already in `.gitignore`). `evals/tests/go_acceptance.rs` is gitignored; do not commit it.
- Run tests from `E:\nasiko hackathon\nasiko` with `cargo test -p nasiko-evals`, `cargo test -p nasiko`. The `nasiko-server` crate only compiles on Linux, so verify it as the ledger records, after committing (git archive takes `HEAD`): `git archive HEAD | docker run --rm -i rust:1-trixie bash -c 'mkdir /src && tar -x -C /src && cd /src && cargo check -p nasiko-server --tests'`. Install whatever system packages cargo asks for (the ledger records only the image and the cargo command, not a package list).
- No `Co-Authored-By` or other attribution lines in any commit message.

## Review Focus

1. **Parametrised ids and skip reasons.** `tests/t.py::test_p[1-a b]` (a space inside the brackets) must be one key, and `... SKIPPED (FAILED earlier)` must stay Ignored. Pinned in Task 2.
2. **Teardown errors and collection errors.** A test that prints `PASSED` and later `ERROR` (teardown) must end Failed. A module that fails to import (`ERROR tests/test_c.py - ImportError`, no node id) must appear as a Failed key, not vanish. Pinned in Task 2.
3. **Result keys are stable.** Keys are rootdir-relative node ids whatever the scope is. `--rootdir=.` is asserted on both commands. Pinned in Task 3; checked end to end in Task 7.
4. **A new test importing a missing symbol must still reach Reproducible.** Build exit 1-5 passes. Pinned in Task 3 (string assertion) and Task 7 (`[E]`).
5. **Test files nested under `tests/` and `test_*.py` outside `tests/` must not be dropped by `has_tests`** (the Go F3 analogue), and a Rust or Go repo's `scripts/test_x.py` now lands in the test patch (stated behaviour change). Pinned in Task 5.
6. **Setup output in `/testbed` must not leak into every model patch.** `task_dockerfile` commits the base before `setup`, and `SAVE_DIFF` does `git add -A` and diffs against that root commit. A generated `_version.py` or in-place extension would appear in every attempt's patch and then fail to apply in the grader (exit 10). The last Python setup command amends the root commit. Pinned in Task 3; checked in Task 7.
7. **Scope entries.** Never `./`-prefixed, never with a trailing slash, no duplicates, no entry covered by another (`tests` covers `tests/unit`, but `tests` does not cover `tests_extra`). Pinned in Task 3.

---

### Task 1: Generalise the Go-only task-file type and the diff walk

Behaviour-preserving refactor. This is where "Go-specific names that should become generic" are fixed.

**Files:**
- Modify: `evals/src/spec.rs:266-320` (`ModuleFile`, `go_task_scope`, and the `mf` test helper at ~447-468).
- Modify: `cli/src/commands/eval/build.rs:190-206` and `server/src/evals/build.rs:151-166` (the Go arms; their diff-walking loop moves into `changed_files`).
- Modify (local only, gitignored): `evals/tests/go_acceptance.rs` lines 27, 30, 33. Do not commit it.
- Test: `mod tests` in `evals/src/spec.rs`.

**Interfaces:**
- Produces:
  - `pub enum ChangeKind { Modified, Added, Deleted }` deriving `Debug, Clone, Copy, PartialEq, Eq`.
  - `pub struct ChangedFile { pub path: String, pub owner: String, pub in_tests: bool, pub change: ChangeKind }` deriving `Debug, Clone, PartialEq, Eq`. `owner` is the path of the nearest manifest that owns the file (`"go.mod"` for the Go root module); it is `""` for languages that do not use one. It replaces `ModuleFile { path, module, adds_or_removes_source }`.
  - `pub fn changed_files(fix_patch: &str, test_patch: &str) -> Result<Vec<ChangedFile>, DiffError>`: parses both patches with `diff::parse_unified`, `in_tests` is false for fix-patch files and true for test-patch files, `owner` is `""`. `change` is `Added` when `old_path.is_none()`, `Deleted` when `new_path.is_none()`, else `Modified`.
  - `go_task_scope(files: &[ChangedFile]) -> Option<Vec<String>>`: same rules as today, with `f.owner == "go.mod"` for the root-module filter and `!f.in_tests && f.change != ChangeKind::Modified && f.path.ends_with(".go")` for the `./...` widening.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn changed_files_marks_side_and_kind() {
    // fix patch: modifies a/a.py, adds a/b.py; test patch: deletes t/test_old.py
    let files = changed_files(&fix_diff(), &test_diff()).unwrap();
    assert_eq!(files, vec![
        ChangedFile { path: "a/a.py".into(), owner: "".into(), in_tests: false, change: ChangeKind::Modified },
        ChangedFile { path: "a/b.py".into(), owner: "".into(), in_tests: false, change: ChangeKind::Added },
        ChangedFile { path: "t/test_old.py".into(), owner: "".into(), in_tests: true, change: ChangeKind::Deleted },
    ]);
}
```

`fix_diff()` and `test_diff()` are small helpers in the test module that build unified-diff strings with the helper the harvest tests already use.

- [ ] **Step 2: Run it and check it fails**

Run: `cargo test -p nasiko-evals spec::`
Expected: compile error (`ChangedFile`, `changed_files` do not exist).

- [ ] **Step 3: Implement the items above.** Rename mechanically; update the existing Go tests in `spec.rs` (`mf` helper) and the three constructions in the local `go_acceptance.rs`. In both Go arms, call `changed_files` once, then for each file ask `go_module_of(sha, path)`; keep the file with `owner = module` when it returns `Some`, drop it otherwise.

- [ ] **Step 4: Run the tests and check they pass**

Run: `cargo test -p nasiko-evals && cargo test -p nasiko`
Expected: PASS, including every existing Go `go_task_scope` test and the local `go_acceptance` tests (97 + 70 at the ledger's last count).

- [ ] **Step 5: Commit**

```bash
git add evals/src/spec.rs cli/src/commands/eval/build.rs server/src/evals/build.rs
git commit -m "refactor(evals): language-neutral ChangedFile and one diff walk"
```

---

### Task 2: pytest output parser

**Files:**
- Modify: `evals/src/testlog.rs:7-43` (enum, `swebench_name`, `parse` dispatch) and add `fn parse_pytest`.
- Test: `mod tests` in `evals/src/testlog.rs`.

**Interfaces:**
- Produces:
  - `LogParserKind::Pytest`, serialised as `"pytest"`; `swebench_name()` is `"parse_log_pytest"` (a label in the exported task JSON; SWE-bench's own parser keys differ, parked like the Go one).
  - `parse(LogParserKind::Pytest, &str) -> TestResults` with keys exactly as pytest prints node ids, `path::Class::test[param]`. A collection error has no node id, so its key is the file path. Keys never get a prefix.

Parse rules (this block decides what the signature and tests cannot):
1. Result line: starts at column 0 with a node id (contains `::`), then a status word. Read the node id by scanning characters and tracking `[`/`]` depth; it ends at the first whitespace at depth 0 (so `test_p[1-a b]` is one id). The next token is the status. Trailing `(reason)` and `[ NN%]` are ignored. `PASSED` -> Passed; `FAILED` and `ERROR` -> Failed; `SKIPPED`, `XFAIL`, `XPASS` -> Ignored; any other word (`RERUN`, `SUBPASS`) adds nothing.
2. Summary line: starts at column 0 with `FAILED ` or `ERROR ` followed by a node id or a bare path (read the same way). Record Failed under that key. This is the only source for collection errors.
3. Failure is sticky: once a key is Failed it stays Failed (a teardown `ERROR` after `PASSED`). Otherwise the last line wins.
4. A node id with no status (killed by `timeout`) adds nothing. Indented lines add nothing.

- [ ] **Step 1: Write the failing tests**

```rust
const PY_OUT: &str = "\
============================= test session starts ==============================
rootdir: /testbed
collecting ... collected 9 items

tests/test_a.py::test_ok PASSED                                          [ 11%]
tests/test_a.py::TestK::test_m PASSED                                    [ 22%]
tests/test_a.py::test_p[1-a b] PASSED                                    [ 33%]
tests/test_a.py::test_p[2-c] FAILED                                      [ 44%]
tests/test_a.py::test_skip SKIPPED (FAILED earlier)                      [ 55%]
tests/test_a.py::test_xf XFAIL (known bug)                               [ 66%]
tests/test_a.py::test_xp XPASS                                           [ 77%]
tests/test_b.py::test_fix ERROR                                          [ 88%]
tests/test_b.py::test_td PASSED                                          [100%]
tests/test_b.py::test_td ERROR                                           [100%]
    tests/test_x.py::test_fake PASSED
tests/test_a.py::test_hung

_______________ ERROR collecting tests/test_c.py _______________
=========================== short test summary info ============================
FAILED tests/test_a.py::test_p[2-c] - assert 2 == 3
ERROR tests/test_b.py::test_fix - fixture 'x' not found
ERROR tests/test_c.py - ImportError: cannot import name 'y'
";

#[test]
fn pytest_keys_are_node_ids_and_params_with_spaces_stay_whole() {
    let r = parse(LogParserKind::Pytest, PY_OUT);
    assert_eq!(r.get("tests/test_a.py::test_ok"), Some(&TestStatus::Passed));
    assert_eq!(r.get("tests/test_a.py::TestK::test_m"), Some(&TestStatus::Passed));
    assert_eq!(r.get("tests/test_a.py::test_p[1-a b]"), Some(&TestStatus::Passed));
    assert_eq!(r.get("tests/test_a.py::test_p[2-c]"), Some(&TestStatus::Failed));
}

#[test]
fn pytest_skip_xfail_xpass_are_ignored_even_when_the_reason_names_a_status() {
    let r = parse(LogParserKind::Pytest, PY_OUT);
    for k in ["test_skip", "test_xf", "test_xp"] {
        assert_eq!(r.get(&format!("tests/test_a.py::{k}")), Some(&TestStatus::Ignored));
    }
}

#[test]
fn pytest_setup_and_teardown_errors_and_collection_errors_are_failures() {
    let r = parse(LogParserKind::Pytest, PY_OUT);
    assert_eq!(r.get("tests/test_b.py::test_fix"), Some(&TestStatus::Failed));
    assert_eq!(r.get("tests/test_b.py::test_td"), Some(&TestStatus::Failed)); // PASSED then ERROR
    assert_eq!(r.get("tests/test_c.py"), Some(&TestStatus::Failed));
}

#[test]
fn pytest_ignores_indented_lines_unfinished_tests_and_headers() {
    let r = parse(LogParserKind::Pytest, PY_OUT);
    assert!(!r.contains_key("tests/test_x.py::test_fake"));
    assert!(!r.contains_key("tests/test_a.py::test_hung"));
    assert_eq!(r.len(), 10);
}

#[test]
fn pytest_parser_serialises_as_pytest() {
    assert_eq!(serde_json::to_string(&LogParserKind::Pytest).unwrap(), "\"pytest\"");
    assert_eq!(LogParserKind::Pytest.swebench_name(), "parse_log_pytest");
}
```

- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p nasiko-evals testlog::`
Expected: compile error, no variant `Pytest`.

- [ ] **Step 3: Implement `fn parse_pytest(output: &str) -> TestResults`** following rules 1-4, and add the `Pytest` arms to `swebench_name` and `parse`. If `serde_json` is not a dev-dependency, assert via the serializer the crate already uses.

- [ ] **Step 4: Run the tests and check they pass**

Run: `cargo test -p nasiko-evals testlog::`
Expected: PASS, including `reads_every_binary_and_status` and the Go parser tests.

- [ ] **Step 5: Commit**

```bash
git add evals/src/testlog.rs
git commit -m "feat(evals): parse pytest -v output"
```

---

### Task 3: Python spec, version rule and test scope

**Files:**
- Modify: `evals/src/spec.rs`: `Language` (add `Python`), `propose`, new consts and functions below.
- Test: `mod tests` in `evals/src/spec.rs`.

**Interfaces:**
- Consumes: `LogParserKind::Pytest` (Task 2), `ChangedFile` and `ChangeKind` (Task 1).
- Produces:
  - `Language::Python`, serialised as `"python"`.
  - `pub const DEFAULT_PYTHON_IMAGE: &str = "python:3.11";`
  - `pub fn python_version(text: &str) -> Option<String>`: the image version as `"major.minor"`, `None` when the text names no version. `text` is the joined contents of the Python version files.
  - `pub fn toolchain_files(root_files: &[String]) -> &'static [&'static str]`: the version-bearing files to read for the language `propose` would choose, in order: Cargo -> `["rust-toolchain.toml", "rust-toolchain"]`; else Go -> `["go.mod"]`; else Python -> `[".python-version", "pyproject.toml", "setup.cfg", "setup.py"]`; else `[]`. Callers read each listed file that exists and pass `.join("\n")` to `propose` as `toolchain`.
  - `propose` signature unchanged; precedence Cargo, Go, Python.
  - `pub fn python_task_scope(files: &[ChangedFile]) -> Vec<String>`.

`python_version` rule:
- Lines starting (after trim) with `#` are ignored.
- Find a line whose trimmed text starts with `requires-python` or `python_requires` (pyproject, setup.cfg, setup.py). Take the first lower bound (`>=`, `~=`, `==`, `>`, followed by `major.minor`, a bare major meaning minor 0). Take the upper bound: `<X.Y` or `<=X.Y` (the latter as the next minor), `~=X.Y.Z` as `X.(Y+1)`, `==X.Y.*` as `X.(Y+1)`.
- `.python-version` (a line that is only digits and dots, `3.12` or `3.12.1`) counts as a lower bound only. The declared `requires-python` wins when both exist.
- Result: start from `3.11`; if the lower bound is higher, use it; if an upper bound exists and the result is at or above it, use the lower bound raised to at least `3.9`.
- No lower bound and no upper bound found: `None`.

Spec values `propose` returns for Python:

| Field | Value |
|---|---|
| `language` | `Language::Python` |
| `toolchain_image` | `format!("python:{v}")` from `python_version`, else `DEFAULT_PYTHON_IMAGE` |
| `system_packages` | `vec![]` |
| `setup` | the 7 commands below, in order |
| `build_cmd` | as in Global Constraints |
| `test_cmd` | as in Global Constraints |
| `test_paths` | as in Global Constraints |
| `log_parser` | `LogParserKind::Pytest` |
| `timeout_secs` | `1800` |
| `memory_mib` | `DEFAULT_MEMORY_MIB` |

Setup commands (each becomes one `RUN` line, `/bin/sh`; all but the last end in `|| true` so a bad dependency does not stop the image, the gate reports it later):
1. `printf '%s\n' '*.egg-info/' 'build/' '.eggs/' '__pycache__/' '.pytest_cache/' '.hypothesis/' '.coverage' >> .git/info/exclude`
2. `python -m pip install -U pip || true`
3. `python -m pip install pytest || true`
4. `for f in *requirements*.txt requirements/*.txt tests/requirements*.txt; do [ -f "$f" ] && python -m pip install -r "$f" || true; done`
5. `for g in test tests dev; do python -m pip install --group "$g" || true; done` (needs pip 25.1 or later; older pip fails the command, which `|| true` absorbs; step 2 upgrades pip first)
6. `python -m pip install -e ".[test,tests,testing,dev]" || python -m pip install -e . || python -m pip install . || true` (an unknown extra is a pip warning, not an error)
7. `git add -A && git -c user.name=eval -c user.email=eval@nasiko.local commit -q --amend --no-edit` (folds whatever setup wrote into the root commit, so `SAVE_DIFF` never reports setup output and the grader's `git apply` sees the same tree; kept in the spec so Rust and Go image bytes and tags do not change)

`python_task_scope` rules (the scope is directories, so the entry exists at base for the agent's prompt command and tests in the same folder run too):
1. Consider only `in_tests` files whose `change != Deleted` (a deleted test file is absent in the Before and After runs, and pytest exits 4 on a missing path).
2. Each file maps to its parent directory, `"."` for the root. Non-`.py` files (data, fixtures) and `conftest.py` follow the same rule, so a fixture change widens to its folder.
3. Drop any directory covered by another entry (`a` covers `a/b`; `.` covers everything; the boundary is `/`, so `tests` does not cover `tests_extra`). Sort, dedupe.
4. If nothing is left, return `vec![".".into()]` (whole suite).
Never `None`; entries never start with `./` and never end with `/`.

- [ ] **Step 1: Write the failing tests**

```rust
fn tf(path: &str, in_tests: bool, change: ChangeKind) -> ChangedFile {
    ChangedFile { path: path.into(), owner: "".into(), in_tests, change }
}
fn t(path: &str) -> ChangedFile { tf(path, true, ChangeKind::Modified) }

#[test]
fn proposes_python_for_python_markers_and_cargo_then_go_win() {
    for root in [vec!["pyproject.toml"], vec!["setup.py"], vec!["setup.cfg"],
                 vec!["requirements.txt"], vec!["requirements-dev.txt"]] {
        let root: Vec<String> = root.into_iter().map(String::from).collect();
        assert_eq!(propose("o/r", &root, None).unwrap().language, Language::Python);
    }
    assert!(propose("o/r", &["requirements.md".into(), "README.md".into()], None).is_none());
    assert_eq!(propose("o/r", &["pyproject.toml".into(), "go.mod".into()], None).unwrap().language, Language::Go);
    assert_eq!(propose("o/r", &["pyproject.toml".into(), "Cargo.toml".into()], None).unwrap().language, Language::Rust);
}

#[test]
fn python_spec_values_are_pinned() {
    let s = propose("o/r", &["pyproject.toml".into()], None).unwrap();
    assert_eq!(s.toolchain_image, "python:3.11");
    assert_eq!(s.log_parser, LogParserKind::Pytest);
    assert_eq!(s.test_paths, ["**/tests/**", "**/test_*.py", "**/*_test.py", "**/conftest.py"]);
    assert_eq!(s.setup.len(), 7);
    assert!(s.setup.last().unwrap().contains("commit -q --amend --no-edit"));
    for cmd in [&s.build_cmd, &s.test_cmd] {
        assert!(cmd.contains("--rootdir=.") && cmd.contains("-o addopts=") && cmd.contains("{scope}"));
        assert!(cmd.contains("-p no:cacheprovider") && cmd.contains("--continue-on-collection-errors"));
    }
    assert!(s.test_cmd.starts_with("timeout -s INT -k 30s 25m python -m pytest -v -rfE --color=no"));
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
```

- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p nasiko-evals spec::`
Expected: compile errors (`Language::Python`, `python_version`, `toolchain_files`, `python_task_scope` do not exist).

- [ ] **Step 3: Implement the items in the Interfaces block in `evals/src/spec.rs`**, following the `python_version` rule, the table, the setup list and the `python_task_scope` rules above. `propose` gets a third branch after Go: markers present, no `Cargo.toml`, no `go.mod`.

- [ ] **Step 4: Run the tests and check they pass**

Run: `cargo test -p nasiko-evals spec::`
Expected: PASS, including the existing Rust and Go proposal tests.

- [ ] **Step 5: Commit**

```bash
git add evals/src/spec.rs
git commit -m "feat(evals): propose Python specs, version rule and test-directory scope"
```

---

### Task 4: Python settings in the eval image

**Files:**
- Modify: `evals/src/images.rs:34-38` (add `PY_ENV`) and `:127-133` (`language_env`).
- Test: the image tests in `evals/src/images.rs` (next to `go_images_start_from_golang_and_never_fetch_toolchains`).

**Interfaces:**
- Consumes: `Language::Python`, `propose` (Task 3).
- Produces: `const PY_ENV: &str` with the exact text in Global Constraints; `language_env` gets `Language::Python => PY_ENV`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn python_images_start_from_python_and_flush_output() {
    let spec = spec::propose("o/r", &["pyproject.toml".into()], Some("requires-python = \">=3.12\"")).unwrap();
    let df = env_dockerfile(&spec);
    assert!(df.starts_with("FROM python:3.12\n"));
    assert!(df.contains("PYTHONUNBUFFERED=1") && df.contains("PYTHONDONTWRITEBYTECODE=1"));
    assert!(!df.contains("CARGO_") && !df.contains("GOTOOLCHAIN"));
    let task = task_dockerfile("env:x", &spec, &["tests".into()]);
    assert!(task.contains("RUN git add -A && git -c user.name=eval"));
    assert!(task.contains("--collect-only"));
}

#[test]
fn rust_and_go_image_bytes_are_unchanged() {
    // compare against the strings the existing Rust and Go image tests already assert
    let go = spec::propose("o/r", &["go.mod".into()], Some("module x\ngo 1.22\n")).unwrap();
    assert!(env_dockerfile(&go).ends_with("ENV GOTOOLCHAIN=local GOFLAGS=-p=2\n"));
}
```

- [ ] **Step 2: Run it and check it fails**

Run: `cargo test -p nasiko-evals images::`
Expected: compile error (the `match` in `language_env` is not exhaustive once `Language::Python` exists) or FAIL on `PYTHONUNBUFFERED`.

- [ ] **Step 3: Implement `PY_ENV` and the `Language::Python` arm.** `task_dockerfile` and `is_cargo` need no change.

- [ ] **Step 4: Run the tests and check they pass**

Run: `cargo test -p nasiko-evals images::`
Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add evals/src/images.rs
git commit -m "feat(evals): Python eval images flush output and skip bytecode"
```

---

### Task 5: Harvest recognises Python tests

**Files:**
- Modify: `evals/src/diff.rs:135-145` (`harvest_default`); `evals/src/harvest.rs:267-272` (`has_tests`).
- Test: `mod tests` in `evals/src/harvest.rs`; the diff tests for the table test.

**Interfaces:**
- Produces:
  - `harvest_default()` gains `"**/test_*.py"`, `"**/*_test.py"`, `"**/conftest.py"`.
  - `fn is_py_test_file(path: &str) -> bool` in `harvest.rs`: the basename starts with `test_` or ends with `_test.py`, and ends with `.py`.
  - `has_tests` also accepts `is_py_test_file(f.path())`. Without it, `tests/unit/test_x.py` is "in a tests folder, not a target" and the whole commit is dropped (Go F3).
- A Python spec's `test_paths` must be classified identically to `harvest_default()` for the same paths.

- [ ] **Step 1: Write the failing tests**

```rust
#[test]
fn python_test_files_are_split_into_the_test_patch() {
    // helpers like go_diff(): py_diff() modifies pkg/a.py and adds pkg/test_a.py and tests/conftest.py
    let split = split(&py_diff()).unwrap();
    let mut test: Vec<_> = split.test.iter().map(|f| f.path()).collect();
    test.sort();
    assert_eq!(test, ["pkg/test_a.py", "tests/conftest.py"]);
    assert!(has_tests(&split));
}

#[test]
fn python_tests_nested_under_tests_still_count() {
    assert!(has_tests(&split(&py_nested_tests_diff()).unwrap())); // only tests/unit/test_api.py
}

#[test]
fn a_python_commit_with_only_a_conftest_change_is_dropped() {
    assert!(!has_tests(&split(&py_conftest_only_diff()).unwrap())); // only tests/conftest.py
}

#[test]
fn spec_test_paths_and_harvest_rules_agree_on_python_paths() {
    let spec = spec::propose("o/r", &["pyproject.toml".into()], None).unwrap();
    let from_spec = TestPathRules::from_globs(&spec.test_paths);
    let from_harvest = TestPathRules::harvest_default();
    for p in ["tests/x.py", "pkg/test_a.py", "pkg/a_test.py", "conftest.py",
              "test/x.py", "contest.py", "pkg/latest.py", "pkg/testing.py", "tests/data/in.json"] {
        assert_eq!(from_spec.is_test(p), from_harvest.is_test(p), "{p}");
    }
    assert!(from_harvest.is_test("pkg/test_a.py") && !from_harvest.is_test("test/x.py"));
    assert!(!from_harvest.is_test("contest.py") && !from_harvest.is_test("pkg/latest.py"));
}

#[test]
fn a_rust_repos_python_helper_script_is_now_a_test_file() {
    assert!(TestPathRules::harvest_default().is_test("scripts/test_gen.py"));
}
```

Use whatever the rules type calls its matching method (`is_test` is a placeholder for it).

- [ ] **Step 2: Run the tests and check they fail**

Run: `cargo test -p nasiko-evals harvest:: diff::`
Expected: FAIL (the `.py` files are classified as fix files; the nested-tests commit has no tests).

- [ ] **Step 3: Implement the globs and `is_py_test_file`, and use it in `has_tests`.** Leave `inline_test_paths`, `split_inline_rust_tests` and `graded_files` alone: they only strip Rust inline tests and pass `.py` files through.

- [ ] **Step 4: Run the tests and check they pass**

Run: `cargo test -p nasiko-evals`
Expected: PASS for the whole crate, including the Go and Rust harvest tests.

- [ ] **Step 5: Commit**

```bash
git add evals/src/diff.rs evals/src/harvest.rs
git commit -m "feat(evals): harvest Python test files and conftest as tests"
```

---

### Task 6: Wire Python through the CLI, server and docs

**Files:**
- Modify:
  - `cli/src/commands/eval/build.rs:18-31` (`spec_detect`) and `:168-208` (`test_scope`, add the Python arm).
  - `server/src/evals/harvest.rs:161-165` (rejection reason) and `:211-230` (`ensure_spec`).
  - `server/src/evals/build.rs:124-168` (`test_scope`, add the Python arm).
  - `docs/EVALS.md:140`, `:143-144` and the "How it works" build row (~L24).
- Test: `cli/src/commands/eval/build.rs` tests (next to `go_repos_get_a_go_spec_from_their_go_mod`).

**Interfaces:**
- Consumes: `spec::toolchain_files`, `spec::changed_files`, `spec::python_task_scope`, `Language::Python` (Tasks 1 and 3).
- Produces: both `test_scope` functions gain `spec::Language::Python => <python_task_scope(&changed_files(&task.patch, &task.test_patch)?)>`. No git or forge lookups are needed (CLI wraps in `Ok`, server in `Ok(Some(..))`).
- In `spec_detect` and `ensure_spec`, replace the hard-coded `["rust-toolchain.toml", "rust-toolchain", "go.mod"]` list: read each file in `spec::toolchain_files(&root)` that exists and pass the `"\n"`-joined text (or `None` when none exist). This also stops `go.mod` being fed to `rust_channel` for Cargo repos.

Exact strings:
- `spec_detect` context: `"only Cargo (Rust), Go and Python repositories are supported so far"`.
- Server rejection reason: `"unsupported: only Cargo (Rust), Go and Python repositories can be built so far"`.
- `EVALS.md` L140: `* Claude Code sessions, and Cargo, Go (root go.mod) or Python (pytest) repositories only.`
- `EVALS.md` L143: `* Tests run per affected Cargo package, Go package directory or Python test directory; ...` (keep the rest of the line).
- New `EVALS.md` bullets under "Limits and known gaps": Python projects with a Rust extension are detected as Rust; only pip setup (`requirements*.txt`, extras, `pip --group`) is understood, so uv or pdm locks, legacy Poetry dependency groups, tox deps and conda environments are not; unittest, nose and Django's runner are not run natively; a repo's pytest `addopts` is ignored; `conftest.py` and test-module imports run during the build step, and import-time network use fails offline; a brand-new test directory is missing from the agent's prompt command until the test patch is applied (grading is unaffected).

- [ ] **Step 1: Write the failing test** (a contract test, GREEN on arrival like Go's; real proof is Task 7)

```rust
#[test]
fn python_repos_get_a_python_spec_from_their_pyproject() {
    let root = vec!["pyproject.toml".to_string(), "README.md".to_string()];
    assert_eq!(spec::toolchain_files(&root), [".python-version", "pyproject.toml", "setup.cfg", "setup.py"]);
    let spec = spec::propose("o/r", &root, Some("requires-python = \">=3.12\"")).unwrap();
    assert_eq!(spec.language, spec::Language::Python);
    assert!(spec::with_scope(&spec.test_cmd, &["tests".into()]).ends_with("--continue-on-collection-errors tests"));
}
```

- [ ] **Step 2: Run it and check it compiles and passes**

Run: `cargo test -p nasiko`

- [ ] **Step 3: Implement the CLI and server changes, and update `EVALS.md`.** The `match spec.language` blocks must stay exhaustive (no wildcard arm), so a future language fails to compile there.

- [ ] **Step 4: Run all three crates**

Run: `cargo test -p nasiko-evals && cargo test -p nasiko` locally. Then commit (Step 5) and check the server crate on Linux: `git archive HEAD | docker run --rm -i rust:1-trixie bash -c 'mkdir /src && tar -x -C /src && cd /src && cargo check -p nasiko-server --tests'` (add the system packages cargo asks for).
Expected: PASS locally; `cargo check` clean on Linux with no new warnings in the changed files.

- [ ] **Step 5: Commit**

```bash
git add cli/src/commands/eval/build.rs server/src/evals/harvest.rs server/src/evals/build.rs docs/EVALS.md
git commit -m "feat: build and scope Python eval tasks in the CLI and server"
```

---

### Task 7: End-to-end smoke test on a real Python repo

**Files:** nothing committed. Scratch goes under `.eval-smoke/`.

- [ ] **Step 1: Clone a small pure-Python repo with a root `pyproject.toml` and a `tests/` folder into `.eval-smoke/<repo>`** (one that keeps test requirements in `requirements/*.txt` or an extra exercises the setup loop best). In a Claude Code session in that clone, make one fix with a matching `tests/test_*.py` change that imports a symbol the base lacks, and commit it.

- [ ] **Step 2: Run the local pipeline.** Check each subcommand's arguments with `nasiko eval local <cmd> --help` first: `init`, `harvest --repo .eval-smoke/<repo>`, `spec detect`, `build`, `run --dataset ... --model ...`, `report`.
Expected:
- `spec detect` prints `"language": "python"`, a `python:` image and the exact `test_cmd` from Global Constraints.
- `build` gives a task whose scope is `tests` (or the test folder), and the gate reaches **Reproducible even though Before has a collection error** (Review Focus 4).
- `fail_to_pass` keys look like `tests/test_x.py::test_name` (repo-relative, whatever the scope is).
- `report` lists a graded attempt.

- [ ] **Step 3: Docker `[E]` checks** on the built task image:
  1. **Clean tree:** `docker run --rm <task-image> git -C /testbed status --porcelain` prints nothing (Review Focus 6). If the warm build at image time wrote files after setup step 7, add the exclusion to setup step 1 or move the amend later.
  2. **Build does not run tests:** with a fixture whose test body writes `/tmp/ran` and whose `conftest.py` writes `/tmp/imported`, the build command exits 0, `/tmp/ran` does not exist and `/tmp/imported` does (documented limit).
  3. **Build tolerates pytest codes 1-5:** a scope with a missing path (exit 4) and a module that raises at import (exit 1/2) both leave the build step exit 0.
  4. **Offline:** run the eval script with `--network none`; no `pip` or network call happens.
  5. **Timeout:** edit the saved spec's `test_cmd` to `timeout -s INT -k 5s 10s ...` with a `time.sleep(999)` test; the run ends early, earlier tests are reported and the sleeping test is absent.
  6. **Addopts:** a repo whose `pytest.ini` has `addopts = -q -x --cov` still gives `-v` result lines and a full result set.

- [ ] **Step 4: Record the outcome** (passed, or what failed and where) in the PR description. Don't commit anything from `.eval-smoke/`.
