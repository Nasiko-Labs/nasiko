# Plan: Python (pytest) support for replay evals

Status: proposal, not started. Scope: `evals/`, `server/src/evals/`, `cli/src/commands/eval/`.
Goal: a Python repository with pytest tests becomes a dataset with the same guarantees as a Cargo
one (ungameable grading, flaky tests dropped, no leaked answers), while every Rust behaviour and
test stays exactly as it is.

---

## 1. How Rust is handled today, stage by stage

| Stage | What happens | Where |
|---|---|---|
| **Spec detection** | A repo is supported only if `Cargo.toml` is at its root. The toolchain image comes from `rust-toolchain(.toml)` (`rust:<v>-trixie`, default `rust:1-trixie`). Fixed Debian packages (`pkg-config libssl-dev protobuf-compiler libprotobuf-dev`), `setup = ["cargo fetch"]`, `build_cmd = cargo test {scope} --no-run`, `test_cmd = cargo test {scope} --no-fail-fast`, Rust test globs, `LogParserKind::Cargo`. | `evals/src/spec.rs:propose`, `spec.rs:rust_channel`; called from `server/src/evals/harvest.rs:ensure_spec` and `cli/src/commands/eval/build.rs` (spec detect) |
| **Patch split (by file)** | `git diff base..gold` is parsed into one `FileDiff` per file. Paths matching the **hard-coded** Rust globs (`**/tests/**`, `**/*_test.rs`, `**/*_tests.rs`, `**/tests.rs`) go to the test patch, everything else to the gold patch. A non-test file whose added lines start with `#[cfg(test)]` or `#[test]` is flagged `mixed`. | `evals/src/diff.rs:parse_unified`, `diff.rs:split_tests`, `diff.rs:TestPathRules::rust_default`, `evals/src/harvest.rs:split` |
| **Patch split (inline `#[cfg(test)]`)** | For each changed `.rs` file that existed at base, a "middle" version is built: gold's code with base's test module. `base→middle` becomes gold, `middle→gold` becomes test. Files the fix *creates* keep their tests in gold (hidden tests only come from files that already existed). Files with several test modules stay `mixed`. | `harvest.rs:inline_test_paths`, `harvest.rs:split_inline_rust_tests`, `evals/src/rust_tests.rs:code_with_old_tests`, `rust_tests.rs:test_module_spans` |
| **"Has tests"** | A task needs a real test: an integration test target (`tests/<n>.rs`, `tests/<n>/main.rs`), a test file outside `tests/` (e.g. a moved inline module), or an added `#[...test]` attribute. Helper-only changes (`tests/common/mod.rs`) give `no_tests`. | `harvest.rs:has_tests`, `is_test_target`, `adds_test_attr` |
| **Test scope** | Each changed file is mapped to the Cargo package owning it (nearest `Cargo.toml` above it, read at the gold commit). Scope is `-p a -p b`, or `-p pkg --test x --test y` when all test files are one package's integration targets. No owning package means the task is rejected. | `spec.rs:task_test_scope`, `spec.rs:integration_test_target`, `spec.rs:manifests_above`, `spec.rs:cargo_scope`; I/O in `server/src/evals/build.rs:test_scope` + `forge.rs:cargo_package_of`, `cli/.../eval/build.rs` + `git.rs:cargo_package_of` |
| **Image build** | Env image: toolchain + apt packages + Node + pinned opencode + Cargo lean env (`CARGO_INCREMENTAL=0`, no debuginfo). Task image: the repo at the base commit as a **fresh one-commit git repo** in `/testbed` (no later history), then `setup` commands with network, then a warm `build_cmd` (with `CARGO_BUILD_JOBS=2`). | `evals/src/images.rs:env_dockerfile`, `task_dockerfile`, `combined_dockerfile`, `is_cargo`; `server/src/evals/build.rs:build_image` |
| **Test command** | One script, run with **no network**: apply `/eval/model.patch` (exit 10 on failure), apply `/eval/test.patch` (exit 11), `build_cmd` (exit 12), then `test_cmd`. | `spec.rs:eval_script`, `EXIT_MODEL_PATCH/EXIT_TEST_PATCH/EXIT_BUILD`; run by `server/src/evals/build.rs:test_run` with `BatchNetwork::None` |
| **Test-log parsing** | `cargo test` stdout: `Running … (deps/<bin>-<hash>)` / `Doc-tests <crate>` set the binary; `test <name> ... ok|FAILED|ignored` is one result, keyed `binary::name`. | `evals/src/testlog.rs:parse`, `parse_cargo`, `binary_name`; `LogParserKind::swebench_name` → `parse_log_cargo` |
| **FAIL_TO_PASS / PASS_TO_PASS** | Runs `pristine` (old code) once, `before` (old code + new tests) and `after` (fix + new tests) `gate_runs` times each. A test whose status differs between identical runs is flaky and dropped. A test passing in `after` is P2P if it passed in `before` (or in `pristine` when `before` did not build), otherwise F2P. Rejects: `GoldDoesNotBuild`, `BaseDoesNotBuild`, `NoFailToPass`, `AllFlaky`. A test patch that does not apply to old code counts as "before did not build". | `evals/src/gate.rs:judge`, `gate.rs:flaky_tests`; `server/src/evals/build.rs:run`, `read_gate_run`, `apply_verdict` |
| **Grading** | The agent's raw diff (taken against the image's root commit) has every test-path file dropped and its edits to inline Rust test modules undone. A fresh no-network container applies it, then the hidden test patch, builds, and runs the tests. Resolved only if every F2P and P2P test passes and the patch is not empty. Failure classes come from exit codes. | `server/src/evals/attempt.rs:graded_patch`, `diff.rs:without_tests`, `harvest.rs:graded_paths`, `harvest.rs:graded_files`, `rust_tests.rs:restore_old_tests`, `evals/src/grade.rs:grade`, `grade.rs:failure_class`; local twin `cli/src/commands/eval/run.rs` |

## 2. Every place that hard-codes Cargo or Rust

1. `evals/src/spec.rs:Language`: only `Rust`.
2. `spec.rs:propose`: only `Cargo.toml`; Rust image, packages, setup, commands, globs and parser are all fixed.
3. `spec.rs:cargo_scope`, `task_test_scope`, `integration_test_target`, `manifests_above`, `OwnedFile.package/manifest`: Cargo package model.
4. `evals/src/diff.rs:TestPathRules::rust_default` and `diff.rs:INLINE_TEST_MARKERS` (`#[cfg(test)]`, `#[test]`).
5. `evals/src/harvest.rs:split` **ignores the spec**: it always uses `rust_default()`.
6. `harvest.rs:inline_test_paths`, `split_inline_rust_tests`, `has_tests` (`.rs`, `tests/<n>.rs`, `#[...test]`), `graded_paths`, `graded_files` (`.rs` only, inline modules).
7. `evals/src/rust_tests.rs`: the whole module.
8. `evals/src/testlog.rs:LogParserKind`: only `Cargo`.
9. `evals/src/images.rs:is_cargo`, `CARGO_LEAN_ENV`, `WARM_BUILD_JOBS` (gated by language, which is fine).
10. `evals/src/agent.rs:CARGO_JOBS`, injected as `CARGO_BUILD_JOBS` in `server/src/evals/attempt.rs` (agent job), `server/src/evals/build.rs:test_run`, `cli/src/commands/eval/run.rs` (agent and grade jobs). This is harmless for Python but should come from the language.
11. `server/src/evals/harvest.rs:ensure_spec` (reads only `rust-toolchain*`), `draft_and_insert` (reject text "only Cargo (Rust) repositories").
12. `server/src/evals/build.rs:run` (reject text "no Cargo package owns…"), `build.rs:test_scope`, `forge.rs:cargo_package_of`.
13. `cli/src/commands/eval/build.rs` (spec detect reads `rust-toolchain*`, scope via `git.rs:cargo_package_of`), `cli/src/commands/eval/harvest.rs:save_task` (`split_inline_rust_tests`).
14. `evals/src/instance.rs` test fixture (`parse_log_cargo`), `docs/EVALS.md` ("Cargo repositories only").
15. **Leak, already present for Rust:** `evals/src/prompt.rs:agent_task_prompt` puts `test_cmd` with the task's scope into the agent's prompt. For Rust that reveals `--test <hidden target>`. For Python it would reveal hidden test file paths, including files the hidden patch creates. See §5.

## 3. Design: one language seam, Rust unchanged

The crate is pure logic, and its existing pattern is an **enum with per-variant behaviour**
(`Language`, `LogParserKind::swebench_name`). Two ecosystems are real now, so a seam is justified
(CLEAN_CODE_GUIDE §5). A `match` on `Language` fits the crate better than `dyn Trait`: no
I/O, serde-tagged, and exhaustive matching forces each new language to answer every question.

```
evals/src/lang/mod.rs      impl Language { … }   // dispatch only, ~1 screen
evals/src/lang/rust.rs     moved, unchanged: rust_tests.rs, the Cargo bits of spec.rs/harvest.rs
evals/src/lang/python.rs   new: detection, test rules, has_tests, scope, pytest parsing
```

`Language` (serde `"rust"` | `"python"`) answers:

| Method | Rust (exactly today's code) | Python |
|---|---|---|
| `test_path_rules()` | `TestPathRules::rust_default()` | `python::test_rules()` |
| `split_inline_tests(&mut SplitPatch, versions)` | `split_inline_rust_tests` | no-op (no inline test modules) |
| `inline_test_paths(&SplitPatch)` | today's `.rs` filter | empty |
| `has_tests(&SplitPatch)` | today's `has_tests` | `python::has_tests` |
| `graded_paths` / `graded_files` | today's | identity, plus `python::protected_paths` dropped (§5) |
| `job_env()` | `[("CARGO_BUILD_JOBS","2")]` | `[("PYTHONDONTWRITEBYTECODE","1"), ("PYTHONHASHSEED","0")]` |
| `agent_scope(&task)` | today's scope (behaviour unchanged; the leak is flagged as a separate upstream fix) | coarse, non-revealing scope (§5) |

The I/O-bound part stays with the callers, as today. **Rust:** `forge.cargo_package_of` →
`spec::task_test_scope`, unchanged. **Python:** the scope comes from paths alone
(`python::test_scope(&test_patch)`), so no I/O is needed.

Detection keeps the crate's "the caller fetches what a step asks for" style
(`inline_test_paths`, `graded_paths`):

```rust
pub fn files_to_read(root_files: &[String]) -> Vec<&'static str>; // e.g. pyproject.toml, .python-version
pub fn detect(repo: &str, root: &RepoRoot) -> Option<EnvSpec>;    // RepoRoot { files, texts }
```

`Cargo.toml` still wins, so **every Rust repo gets the same spec as today**. `propose` stays as a
thin wrapper, so its tests do not change.

**Compatibility:** `EnvSpec` gains no required field. Saved specs (`{"language":"rust",…}`) still
deserialise. New enum variants are additive (`Language::Python`, `LogParserKind::Pytest`).
`harvest::split(diff)` becomes `split(diff, &rules)`. Its two callers pass
`spec.language.test_path_rules()`, and Rust callers get `rust_default()` as before.

## 4. Python specifics

**Detection** (`python::detect`): Python when there is no `Cargo.toml` and any of `pyproject.toml`,
`setup.py`, `setup.cfg`, `requirements*.txt`, `tox.ini`, `pytest.ini` is at the root.
- **Python version:** `.python-version`, else the lower bound of `requires-python` (pyproject),
  else `python_requires` (setup.cfg/setup.py), else 3.12. Image: `python:<v>-trixie` (the
  non-slim image ships gcc for C extensions).
- **Extras:** the first of `test`, `tests`, `testing`, `dev` found in
  `[project.optional-dependencies]` / `[options.extras_require]`. PEP 735 groups via
  `uv pip install --group`.
- **Requirements files:** `requirements-{test,tests,dev}.txt`, `requirements/{test,tests,dev}.txt`,
  `{test,dev}-requirements.txt`.
- **Unsupported, stays `None` with a clear reason:** a maturin/pyo3 build backend (needs Rust too).

**Install (`setup`, runs at image build with network):**
```
python -m pip install --no-cache-dir uv
uv pip install --system -e ".[<extra>]"          # or -e . when no extra
uv pip install --system -r <each requirements file found>
uv pip install --system pytest pytest-timeout   # guarantees the runner and per-test timeouts
```
Env image adds `ENV PYTHONDONTWRITEBYTECODE=1 PYTHONHASHSEED=0 PIP_DISABLE_PIP_VERSION_CHECK=1`.
When the backend is `setuptools-scm`/`hatch-vcs`, add `SETUPTOOLS_SCM_PRETEND_VERSION=0.0.0`: the
one-commit repo has no tags. The spec stays editable (`PUT /api/evals/specs/...`) for repos that
need more.

**Commands:**
```
build_cmd: python -m pytest --collect-only -q -p no:cacheprovider {scope}
test_cmd:  python -m pytest -rA --tb=no -p no:cacheprovider -p no:randomly -p no:rerunfailures
           --continue-on-collection-errors --maxfail=1000000 --timeout=300 {scope}
```
- `--collect-only` is Python's "compile": an import error in the new tests on old code reads as
  "before did not build", which is the same path `gate.rs:judge` already takes for Rust (pristine
  decides). In grading, a model patch that breaks imports is `BuildFailed`.
- `--continue-on-collection-errors`: without it, one bad module aborts the whole run.
- `--maxfail` overrides a repo's `-x` in `addopts`. Our options come after `addopts`, and the last
  one wins.
- `-p no:randomly` / `-p no:rerunfailures`: random order and silent reruns hide flakiness from the
  gate. `-p no:X` is harmless when X is not installed.
- `--timeout`: one hanging test (network, deadlock) fails alone instead of killing the run and
  losing the summary.

**Per-test results (`LogParserKind::Pytest`, SWE-bench name `parse_log_pytest`):** parse `-rA`'s
short summary. The test IDs are pytest node IDs (`tests/test_a.py::TestX::test_y[param]`), which
are stable across runs.

| Line | Status |
|---|---|
| `PASSED <id>`, `XFAIL <id>`, `XPASS <id>` (non-strict) | Passed |
| `FAILED <id> - msg`, `ERROR <id> - msg` (setup/teardown) | Failed |
| `ERROR <file>` (collection error, no `::`) | file-level; its tests are absent, so they are not passed |
| `SKIPPED [n] file:line: reason` | ignored (no node ID; absent means not passed) |

The ID ends at the first ` - ` after the closing `]` of its parameters, when it has any, so IDs
with spaces or ` - ` inside the brackets survive. A parameter ID that changes between runs
(`<object at 0x…>`) shows up as missing in a repeat run, and `flaky_tests` drops it.

**Test-file classification (`python::test_rules`):** `**/test_*.py`, `**/*_test.py`,
`**/conftest.py`, `**/tests/**`, `**/test/**`. So fixtures and data under `tests/` go into the
(hidden) test patch. Not `**/testing/**`: that is library code in projects like numpy.
**`has_tests`:** the test patch changes at least one *test module* (`test_*.py` / `*_test.py`).
A patch that only touches `conftest.py`, fixtures or data gives `no_tests`.

**Only the affected tests (`python::test_scope`):** the sorted test modules the test patch leaves
in place (deleted files excluded). These are the files SWE-bench runs. P2P are the other tests in
those files. `None` when there are none (it cannot happen after `has_tests`, but it keeps the
Rust contract).

## 5. Trust risks and mitigations

| Risk | Mitigation | Status |
|---|---|---|
| **Flaky tests** | Existing: `gate_runs` repeats of `before`/`after`, `flaky_tests` drops any test that changes. New: `-p no:randomly`, `-p no:rerunfailures`, `PYTHONHASHSEED=0`, per-test `--timeout`. | existing + new |
| **Tests that need network or a DB** | Gate and grade run with `BatchNetwork::None`. Such tests fail in every run, so they are never "passed after" and drop out of both lists (as for Rust). `--timeout` keeps a hanging socket from failing the whole run. Report how many tests were excluded this way. | existing + new |
| **Agent edits test files** | Grading drops every test-path file from the model patch (`diff::without_tests` with the **Python** rules), then applies the hidden test patch over it. For Python the test patch is a subset of the test paths, and the model patch has no test-path files after the drop, so the hidden patch always applies, and a model test with a hidden test's name cannot shadow it. | existing, needs the right rules |
| **Agent changes how pytest runs** | New `python::protected_paths`, also dropped from the model patch: `pytest.ini`, `tox.ini`, `setup.cfg`, `pyproject.toml`, `sitecustomize.py`, `usercustomize.py`, `*.pth`, plus noise (`__pycache__/`, `*.pyc`, `.pytest_cache/`). This closes `addopts = -p evil_plugin`, `--deselect`, and `pytest_runtest_makereport` hooks. Dependency edits in these files are inert anyway: grading neither reinstalls nor has network. Dropped paths are recorded in the attempt's artifacts. | new |
| **conftest / fixture leakage** | The task image is the base tree only (fresh one-commit repo, `images.rs:task_dockerfile`). New or changed `conftest.py` and fixture data live in the hidden test patch, applied only in gate and grade containers, never in the agent's. | existing, verified by a test |
| **Agent's site-packages edits** | Grading starts a fresh container from the image, and only `/testbed` changes travel, via the patch. | existing |
| **Leak through the prompt** | `agent_task_prompt` must not put hidden test paths in `test_cmd`. Python's agent scope is the top-level test folders of test files **that exist at base** (e.g. `tests`), never a file the hidden patch adds. A unit test asserts that no hidden test file or test function name appears in the prompt. Rust's `--test <name>` leak is noted for a separate upstream PR. | new |
| **Leak through the issue text** | New `leaks_hidden_tests(statement, test_patch)`: flag a task whose rewritten statement names a new test function or new test file, then send it to screening/review instead of auto-verifying. | new |
| **Gold changes dependencies** | The image is installed at base, so `after` fails and the task is rejected as `GoldDoesNotBuild`. Same behaviour as Rust. Documented as a known gap. | existing |
| **Honest error bars** | Unchanged: `report.rs:rate` bootstrap 95% ranges, and the attempt count is printed with every rate. | existing |

## 6. Getting real data

**Today:** both pipelines need a coding-agent session. The server links synced Claude Code
sessions to GitHub commits (`server/src/evals/harvest.rs`). Local mode reads
`~/.claude/projects/*.jsonl` (`cli/src/commands/eval/harvest.rs:harvest`, `find_logs`,
`parse_claude_code_log`). `harvest --repo` only selects the repo; it does not harvest
commits without sessions. So a public Python repo cannot become a dataset today.

**Minimal addition (local mode only; the server path is unchanged):**
`nasiko eval local harvest-commits --repo <path> [--since <date>] [--limit N]`
1. `git log --no-merges` in the window, keeping commits with `link::is_eligible` (≤ 40 files).
2. Split with the repo's language rules. Keep the commit if `has_tests` and the gold patch is
   non-empty.
3. New `harvest::draft_commit_task(repo, &CommitFacts, message, split)`. The statement is the
   commit subject and body, and the existing rewriter (P1) turns it into an issue. Hints are empty.
4. New `SessionSource::GitHistory` (serde `git_history`) and `TaskSource::from_commit`. There is
   no original session cost, so the report compares models against the chosen control model,
   not against "the original session". `report.rs` already treats `original_cost_usd` as
   optional.

Everything after harvest (`rewrite`, `spec detect`, `build`, `screen`, `freeze`, `run`, `report`)
is reused as is. The router still prices every call.

**Demo candidates** (pure Python, fast offline tests; to be checked before committing to one):
`python-attrs/attrs`, `pallets/click`, `marshmallow-code/marshmallow`, `more-itertools/more-itertools`.

## 7. Ordered tasks and their tests

Each step is one small, reviewable change. It keeps `cargo fmt`, `check` and `clippy` at zero
warnings, and all existing evals tests (76) pass unchanged.

1. **Language seam, Rust only:** add `evals/src/lang/{mod,rust}.rs`, route today's Rust calls
   through `Language` and move `rust_tests.rs` under `lang/rust.rs` with no logic change.
   *Tests:* all existing tests pass untouched, plus `rust_language_reports_todays_rules` (rules,
   env and inline handling equal the old functions).
2. **`harvest::split` takes rules from the spec**, so callers pass `spec.language.test_path_rules()`.
   *Tests:* `split_uses_the_languages_rules` (the same diff splits differently under Rust and
   Python rules). Existing Rust split tests are unchanged.
3. **`LogParserKind::Pytest` parser.** *Tests:* each status line; collection `ERROR <file>`;
   setup `ERROR`; `FAILED id - msg` with ` - ` and spaces inside `[params]`; xdist output;
   `SKIPPED` ignored; empty or garbage output gives no results; `swebench_name() == "parse_log_pytest"`.
4. **Python detection** (`files_to_read`, `detect`). *Tests:* pyproject-only, setup.py-only and
   requirements-only all give Python; `Cargo.toml` plus pyproject gives Rust (unchanged);
   maturin gives `None`; nothing gives `None`; version from `.python-version` > `requires-python`
   > default; extras order `test > tests > testing > dev`; requirements files found;
   setuptools-scm adds the pretend version; an old saved Rust spec still deserialises.
5. **Python test rules, `has_tests`, `test_scope`, `agent_scope`.** *Tests:* a classification
   table (`tests/data/x.json`, `pkg/conftest.py`, `src/testing/util.py` is not a test,
   `foo_test.py`); conftest-only, fixture-only or data-only gives `no_tests`; a changed `test_x.py`
   or new `tests/test_new.py` gives a task; scope is sorted and excludes deleted files;
   `agent_scope_never_names_a_hidden_file`.
6. **Images and job env per language.** *Tests:* the Python env Dockerfile has the Python
   env and no Cargo env; the Rust one is byte-identical to today (pinned with a snapshot);
   `job_env` per language; the eval script order is still model → tests → build → test.
7. **Grading hardening:** `protected_paths` are dropped from the model patch.
   *Tests:* `conftest.py`, `pytest.ini`, `pyproject.toml`, `sitecustomize.py`, `x.pth` and
   `__pycache__/a.pyc` are dropped; `src/pkg/mod.py` is kept; Rust grading is unchanged; the
   hidden patch applies after a model edited a test file.
8. **Wire the server and local CLI** (`ensure_spec`/spec detect read `files_to_read`; build
   dispatches scope by language; `CARGO_BUILD_JOBS` comes from `job_env`; reject messages name
   the language). *Tests:* existing server/CLI unit tests; a new `build.rs` test that a Python
   task's scope needs no forge call.
9. **`harvest-commits` (local).** *Tests* (temp git repo, as the CLI's git tests do): a commit
   with fix and test gives one task with the right split; a commit without tests is skipped; a merge
   is skipped; the statement comes from the message; a second run skips seen commits (ledger).
10. **Leak check on statements.** *Tests:* a statement naming `test_new_thing` or
    `tests/test_new.py` is flagged; generic text passes.
11. **End to end on a real repo, plus docs.** Harvest about 30 commits of one demo repo, gate
    with `gate_runs=3`, screen, and run 2 priced models through the router. Then update
    `docs/EVALS.md` (Python section, limits) and the README quick start.
    *Check:* the report shows resolved rate ± 95% range and cost per model; record the flaky and
    excluded test counts.
12. **Stretch: JS/TS (vitest/jest)** through the same seam: detection from `package.json`, a
    JUnit or `--reporter=json` parser, and `*.test.ts` / `__tests__/` rules.
