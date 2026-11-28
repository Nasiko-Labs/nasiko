# Python for Nasiko replay evals: one page

**Direction:** 1, more languages: Python (pytest).
**Code:** branch `feat/evals-python-support` on https://github.com/Sohan258oss/nasiko (separate
bug fix: `fix/cli-windows-atomic-write`). **Results:** `results/README.md`, `report.md`,
`report.json`.

## What changed

- **A language seam** (`evals/src/lang/`): what differs per language lives in one place; Rust
  moved onto it with no behaviour change (its spec is pinned field by field in a test).
- **Python detection:** the project at the repo root or in a monorepo subfolder; the Python
  version from `.python-version` / `requires-python`; install with uv (test extra, requirement
  files, tox deps) at image build time; pytest commands that keep flaky tests visible.
- **Splitting a commit into fix and hidden tests:** `test_*.py`, `*_test.py`, `conftest.py`,
  `tests/`, `test/` (fixtures and data included); rename-, delete- and binary-safe. New reasons:
  `no_fix` (only tests or docs changed), `binary_without_content`, `not_eligible`.
- **Reading pytest:** JUnit report first, `-rA` summary as fallback, stable node ids
  (`file::Class::test[param]`); a module that fails to import counts as failing for its tests,
  so new tests on old code are FAIL_TO_PASS. Fixtures are real pytest output.
- **Gate, grading and images for Python**, wired into the server and the local CLI.
- **Tasks from commit history** (`nasiko eval local harvest-commits`), so any public Python repo
  becomes a dataset without coding sessions. Tasks are marked `git-history`.

## Why the grading can be trusted

- **No leaked answers:** the agent's image is the commit before the fix as a fresh one-commit
  repo; the agent's prompt shows only the project folder as test scope, never hidden test paths;
  a test asserts hidden test paths, names and fixture names appear in none of the prompt, the
  agent script or the image recipes.
- **Can't be gamed:** grading drops the agent's edits to test files (both sides of a rename,
  deletions too) and to `pytest.ini`, `tox.ini`, `setup.cfg`, `pyproject.toml`,
  `sitecustomize.py` and `.pth` files, then applies the hidden tests on top. Checked on real
  pytest: an agent that deselected the failing test via `pytest.ini` was **not resolved**; an
  honest one with a differently written fix was **resolved**.
- **Flaky tests handled:** 3 runs of each gate set-up; any test whose result changes is dropped;
  random order and silent reruns are switched off; per-test timeouts; no network.
- **Honest numbers:** resolved rates come with bootstrap 95% ranges; costs are the router's;
  outcomes are documented (xfail/non-strict xpass pass, skips count as neither).

## Real numbers

954 commits (tomlkit, boltons) → 327 candidates → 20 gated → 18 reproducible (0 flaky) →
8 verified after rewrite and screening. Replayed through the Nasiko router:
Nemotron Ultra 550B **3/8 (38%, 12–75%)**, Nemotron 3.5 Lightning 30B **4/7 (57%, 14–86%)**;
the small model solved every task the large one solved; both $0 (NVIDIA free tier).
**Conclusion: on these tasks the smaller model was good enough; n = 8, so the ranges overlap.**

## What still fails

- **Small sample and free models:** 8 tasks, 1 attempt; costs are $0, so no cost comparison.
- **Rate limits are misfiled:** 3 strong-model attempts hit HTTP 429 and count as
  `agent_crashed`; they should be infrastructure errors.
- **Terse commit messages:** most boltons commits name the change but not the problem, so the
  rewriter rejects them (correctly) and fewer tasks survive.
- **Dependencies:** PEP 735 `[dependency-groups]` are not installed yet (attrs, marshmallow need
  them); a fix that changes dependencies cannot pass the gate (no network).
- **Windows:** one grading container name built from a long path failed; the server itself does
  not compile on Windows (upstream `harness-shim`), so we verify it on Linux.
- **Upstream warnings we did not touch:** `nasiko-server` clippy (deprecated sentry API,
  `observability/service.rs`), and the Rust agent prompt still names `--test` targets.
