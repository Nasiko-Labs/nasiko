# Replay evals

Replay evals turn coding tasks your team already finished with Claude Code into a private,
SWE-bench-Verified-style benchmark, replay them on other models through the opencode agent,
and report which tasks those models solve just as well and what they cost.

The output reads like: *"haiku matched the original sessions on 64% of tasks at 71% lower
cost than the original sessions, on 25 tasks (25 attempts)."*

Every model call goes through the Nasiko LLM router, so every cost is the router's own figure
(its `trace_usage` rows, priced by its price book).

The server runs the whole pipeline. The Evals section of the UI and `nasiko eval` are two
clients of the same API, `/api/evals/*`. `nasiko eval local` runs the older pipeline on your
own machine, for repositories that are not on GitHub (see the end of this page).

## How it works

| Step | What happens |
|---|---|
| Sessions | Your Claude Code sessions, synced with chat history (`nasiko integration sync`). Each carries where it ran: its folder, branch and repository (read from local git when syncing; only the host and `owner/name` leave your machine). |
| Eval | You pick sessions and the server builds an eval from them: its tasks, then its runs. For each session, the server lists the commits made during it (and up to two hours after) on every branch it worked on and the default branch, through your connected GitHub account, and links the session to the commit (or unbroken run of commits) that is its work. A long session whose matching commits are not one short run gives one task per commit, each from the request that led to it. The commit is split into the fix (gold patch) and its tests (test patch), Rust inline `#[cfg(test)]` modules included. A commit that changes no test, or only shared test helpers (`tests/common/mod.rs`), gives no task (`no_tests`): nothing could show the work was done. One that changes only tests (or tests and docs) gives none either (`no_fix`): there is nothing to fix. Nor does one whose diff names a binary file without its bytes (`binary_without_content`), since that file could not be rebuilt. |
| Rewrite (P1) | A model rewrites the session's request as an issue. |
| Build and gate | The server builds an image per task (the repository at the commit before the fix, as a fresh one-commit repository, with opencode at the OpenCode harness image's version) and runs the tests several times: old code, old code + new tests, fix + new tests. This fills `FAIL_TO_PASS` and `PASS_TO_PASS` and drops flaky tests. When the task's tests are integration tests (`tests/<name>.rs`), only those test targets are built and run, whatever packages the fix changes (a shared helper such as `tests/common/mod.rs` widens nothing); otherwise the packages the task changes are; a task no Cargo package (or, for Go, no Go package) owns is rejected rather than built as the whole workspace. |
| Screen (P3) | Reviewer models judge each task the way SWE-bench Verified did: is the request clear, would the tests accept any correct fix, how long would it take. A task is kept only if every score is 0 or 1 and nothing is flagged; a task no reviewer could judge waits for a person (`nasiko eval review`). A person's verdict overrides the models', so a task the reviewers rejected after the gate kept it can still be approved. |
| Run | You pick verified tasks and models. Each model is one of your LLM configs. A preflight call per model must come back priced. Then opencode replays every task per model in the task image, and each attempt is graded in a fresh container with no network: resolved only if every `FAIL_TO_PASS` and `PASS_TO_PASS` test passes (SWE-bench's rule). |
| Report | Resolved rate, match rate, cost, saving against the original sessions (and against the original model re-run, when you picked it), results by difficulty, and why attempts failed, each rate with a 95% range. Saved with the run. |

Building an eval's tasks and running them take minutes to hours. Both are a durable job queue
(`eval_jobs`): any server with evals on claims the jobs, a long build or attempt keeps a
heartbeat, and a job whose server stopped is taken over.

## Before you start

* **The server runs evals:** `EVAL_ENABLED=true`, a container backend (the local Docker daemon in
  OSS), and `EVAL_ROUTER_URL`, the server's address as an eval container reaches it, without
  `/v1`: for example `http://nasiko-server:8080` with Compose, or
  `http://host.docker.internal:8082` for a server running on the Docker host.
* **The server keeps chat history:** `CODING_AGENT_CHAT_HISTORY` is on (the default in OSS).
  Tasks are built from your prompts and edits, which are not kept without it.
* **GitHub is connected:** your repositories are read through your GitHub account
  (`nasiko github login`, or Connect GitHub in the Evals section).
* **Every model you test is one of your LLM configs** (Settings → LLM router, or `/api/llm-configs`),
  with a price in the router's price book: a model the router cannot price stops at the
  preflight rather than producing a guessed cost. The attempt runs on the config's own model,
  pinned, so neither tier routing nor a fallback stands in for it.
* Only Claude Code sessions, and Cargo (Rust), Go module, Python (pytest) or C repositories, so
  far.

### Python repositories

A repository with no root `Cargo.toml` and a `pyproject.toml`, `setup.py`, `setup.cfg`,
`requirements*.txt`, `tox.ini` or `pytest.ini` is a Python one. The project may also sit in a
subfolder (a monorepo). Its spec, which you can edit like a Rust one, is proposed this way:

* **Image:** `python:<version>-trixie`, the version taken from `.python-version`, else the
  newest supported one `requires-python` allows (3.12 first). The project is installed while the
  image is built, with network: `uv pip install --system -e ".[test]"` (the first of the `test`,
  `tests`, `testing` and `dev` extras it declares), its requirement files and `tox.ini` deps,
  then `pytest` and `pytest-timeout`. The gate, the agent's tests and the grader need no network.
* **Tests:** the test modules the task's hidden tests add or change, run with
  `pytest -rA --junitxml=… -o junit_family=xunit1` with random order and reruns switched off and
  a per-test timeout. Results are read from the JUnit report (the `-rA` summary if there is
  none), by pytest node id: `tests/test_a.py::TestX::test_y[param]`.
* **How outcomes count:** passed, xfail and non-strict xpass count as passed (pytest's own run
  stays green); failed and setup/teardown errors as failed; skipped as neither, so a skipped test
  (one that needs the network, say) is in neither list. A test module that fails to import
  counts as failed for its tests: new tests that cannot import the old code are exactly the ones
  that fail before the fix.
* **Test files:** `test_*.py`, `*_test.py`, `conftest.py` and everything under `tests/` or
  `test/`, fixtures and data included. A model's edits to them, and to `pytest.ini`, `tox.ini`,
  `setup.cfg`, `pyproject.toml`, `sitecustomize.py` or `.pth` files, are not graded.

### Go repositories

A repository with `go.mod` at its root (and no `Cargo.toml`) gets a Go spec, even with Python
files in it:

* **Image**: `golang:<v>`, `<v>` from go.mod's `toolchain goX.Y.Z` line, else its `go X.Y` line,
  else `golang:1`. `GOTOOLCHAIN=local` is set in the image, so a grader with no network never
  tries to download another toolchain.
* **Test files**: `**/*_test.go` and `**/testdata/**`. The same globs split the commit at harvest
  and drop the model's edits at grading, so golden files under `testdata/` are part of the hidden
  tests: a model cannot pass by rewriting the expected output.
* **Scope**: the packages (`./dir`, `.` for the root) of the `.go` files the fix and its tests
  change; a `testdata/` file counts for the package above it, `vendor/` for none.
* **Tests**: `go test -count=1 -run '^$' <scope>` compiles them, `go test -json -count=1 <scope>`
  runs them; each result is `<import path>::<Test/subtest>`. SWE-bench has no `go test -json`
  parser, so tasks name `nasiko_parse_log_gotest_json` as their `log_parser`.

### C repositories

A repository with a C build at its root (and no Cargo, Go or root Python project, and no other
ecosystem's manifest such as `package.json`) gets a C spec, even with Python bindings in a
subfolder:

* **Image**: `debian:trixie` with `build-essential` and `pkg-config`, plus the build system's
  own tools.
* **Build and tests**, by the first build system found at the root: CMake
  (`cmake --build build`, then `ctest`), Meson (`meson compile`, then `meson test`), Autotools
  (`./configure`, `autoreconf` first when only `configure.ac` is there, then `make check`), a
  `Makefile` (`make`, then `make test`, `make check` or `make tests`). With none of them, `.c`
  files at the root are built directly: every source is compiled, and each test source is linked
  with the objects that define no `main` into a program of its own, one test per program.
* **Test files**: `test/` and `tests/` folders, and `test_*.c`, `tests_*.c`, `*_test.c`,
  `*_tests.c`, `test.c`, `tests.c`. A commit counts only if it adds or changes a `.c` test source
  (headers and helpers such as `tests/common/helpers.c` do not).
* **Scope**: none; the build file runs every test.
* **Results**: per-test lines from CTest, Meson, Automake, Unity, CMocka, Criterion, Check and
  TAP. A suite that prints none is one test, `test_suite`, passed when the tests exit 0. Tasks
  name `nasiko_parse_log_c` as their `log_parser`.
* **Tamper check**: a model patch that prints one of those verdict lines, or adds or re-points a
  test in a build file the reference fix does not touch, fails.

### A local model served by llama-server

1. Start it, for example `llama-server -m flint.gguf --port 8092 --jinja -c 32768`.
2. As a superuser, register it as a custom provider:
   `POST /api/custom-providers {"display_name":"llamacpp","base_url":"http://host.docker.internal:8092/v1","kind":"openai","api_key":"local"}`.
3. Give it a price of zero (there is no admin API for prices yet; this is a one-time SQL insert):

   ```sql
   INSERT INTO model_pricing (provider, model, input_price_per_1m, output_price_per_1m,
     cache_read_price_per_1m, cache_creation_price_per_1m, notes)
   VALUES ('llamacpp', 'flint', 0, 0, 0, 0, 'operator: local model, free');
   ```

4. Create an LLM config on that provider and model.

## In the UI

Evals (`/evals`) lists your evals, cost first, and what is building now. **New eval** has three
steps: pick sessions (each labelled: can it become a task, or why not; New eval says when GitHub
is not connected) → wait while the tasks are built (five stages per task, with the reason a task
can't be used and Retry for a temporary failure; you can pick models meanwhile) → pick tasks and
models (your LLM configs with their prices; the sessions' model is the baseline) and run. The
results page compares each model with the baseline and the original sessions, task by task, and
opens one task's drawer: the request, the real fix next to the model's, the tests, the agent's
steps and its cost. Observe › Sessions labels Claude Code sessions and starts an eval from them;
TokenOps › Monitor suggests one when the month's Claude Code spend is large.

## With the CLI

```sh
nasiko eval sessions --limit 20
nasiko eval new --limit 10 --wait                        # the newest sessions ready to become tasks
nasiko eval new --session <id> --session <id> --name "router fixes" --reviewer opus --wait
nasiko eval ls | show <eval> | task <eval> <task>
nasiko eval review <eval> <task> --clarity 0 --validity 1 --effort "15 min - 1 hour"
nasiko eval retry <eval> <task or session>
nasiko eval run <eval> --model claude-haiku-4-5 --model claude-opus-5-5 --wait
nasiko eval report <eval> [--run <run>] [--format text|json|md]
nasiko eval rename <eval> <name> | cancel <eval> <run> | rm <eval>
```

Models, rewriters and reviewers are named as the page names them: the model, or the LLM
config's name. The rewriter and reviewers default to the config of the model the sessions
mostly used: a model that rewrote or screened the tasks still runs, and its scores are marked
optimistic.

## API

| Route | What it does |
|---|---|
| `GET /api/evals/context` | Who is looking (`role: engineer` on this server), and whether GitHub is connected, chat history is kept and the server runs evals |
| `GET /api/evals/sessions?include=` | Your newest Claude Code sessions (and `include`'s first), each with a label (`ready`, `no_tests`, `no_code`, `no_commit`), a status (`not_tried`, `building`, `in_eval`, `cant_use`) and an estimated kind of work |
| `GET /api/evals/eligibility?ids=` | Labels for those sessions; another harness's are `codex`, an agent's chat `agent` |
| `POST /api/evals` `{session_ids, name?, email_me?, rewriter?, reviewers?, gate_runs?}` | `201 {id}`: building starts. `sample` is `400 sample_unsupported` |
| `GET /api/evals/team` | Admins only (who may manage users; `403 forbidden` otherwise): everyone else's evals, each summary (models, solved, cost, the original sessions' cost) with its `owner`. Each opens read-only through `GET /api/evals/{id}`. The context's `can_view_team` says whether to show it |
| `GET /api/evals`, `GET/PATCH/DELETE /api/evals/{id}` | Your evals; one with its build rows (one per task, and per session that gave none), tasks, runs and funnel; rename or `email_me`; delete one that is not building or running |
| `POST /api/evals/{id}/runs` `{task_ids, models, attempts?}` | `201`, the eval with the new run first, `running` (models by name; the baseline first) |
| `POST /api/evals/{id}/runs/{run}/cancel` | No new attempt starts |
| `GET /api/evals/{id}/tasks/{task}?run=` | The request, the real fix, and each model's first attempt: tests, diff, steps, tokens, cost |
| `POST /api/evals/{id}/tasks/{task}/retry`, `…/review` | Build again a task (or a session that gave none) that failed for a reason that may pass; a person's verdict, on any task the gate found reproducible |
| `GET /api/evals/models?eval=` | The baseline (the sessions' model) and your configs, with prices and a rough cost per task; the two cheapest are `suggested` |
| `GET /api/evals/routing?eval=` | Whether your Claude Code goes through a router, the models it routes to, requests since, the saving against the baseline's price and how often a call fell back |
| `GET /api/evals/monitor-hint` | Your Claude Code spend and sessions over the last 30 days (`show` when there is any) |
| `GET/PUT /api/evals/settings`, `GET /api/evals/scope`, `POST /api/evals/schedules/{id}/pause` | Organisation features: `403 forbidden` / `404 schedule_not_found` on this server |
| `GET/PUT /api/evals/specs/{owner}/{repo}` | The repository's build and test settings, proposed on first use |
| `GET /api/evals/usage?run=`, `POST /api/evals/price` | The router's totals per attempt; a price for token counts it never saw (`nasiko eval local` uses both) |

Every object is its owner's: another user's id reads as `404` with a code (`eval_not_found`,
`task_not_found`). An admin (who may manage users) is the exception for reading: they open
anyone's eval and its tasks (`GET /api/evals/{id}`, `GET /api/evals/{id}/tasks/{task}`) as its
owner sees them, with what each task asked, its fix and the agents' steps; the eval then carries
`owner` and `read_only: true`, and the server logs who read whose eval. Every write (rename,
run, retry, review, cancel, delete) stays the owner's and reads as `404` to anyone else. Asking
to be emailed when tasks are ready (`email_me`) is stored; this server sends no mail.

## What runs where

* **Agent container**: the task image on a network that reaches the model router's `/v1/*` and
  nothing else (OSS: an `--internal` Docker network and an nginx gateway; the gateway refuses
  every other path). opencode authenticates with a token minted for that attempt alone: it names
  the attempt the router files the calls under and the LLM config they run on, so the agent
  cannot tag its calls as another attempt or pick another model.
* **Grading and gate containers**: the same task image with no network: apply the model's patch
  (test files, its edits to inline Rust tests and, for Python, to test configuration removed;
  Node.js tamper edits to `node_modules`, `package.json` `scripts`/`imports`, and `tsconfig.json`
  emit/scope fields rejected), apply the hidden test patch over it, build and run the tests.
* Every container runs with all Linux capabilities dropped, `no-new-privileges`, CPU, memory,
  process and disk limits and a wall-clock limit (45 minutes per attempt). When an attempt is
  stopped for a limit, its changes are saved first and graded.
* Memory is the repository's build setting `memory_mib` (default 6144, editable with
  `PUT /api/evals/specs/{owner}/{repo}`), the same for the gate, the agent and the grader. A large
  workspace can need more: cargo links two test binaries at once, and with a big dependency tree
  each link can take 4-5 GiB; a linker killed for memory makes the gate reject the task as
  `gold_does_not_build`. On Kubernetes the pod requests the whole limit, so raise it only for the
  repositories that need it.

## On your own machine: `nasiko eval local`

For repositories that are not on GitHub, `nasiko eval local …` runs the same pipeline on your
machine: local Claude Code logs, local git and Docker, files under `~/.nasiko/eval/`
(`NASIKO_EVAL_HOME`). `nasiko eval local init` creates `config.json` (models by router provider
and model, rewriter, reviewers, control, limits); then `harvest --repo`, `rewrite`,
`spec detect`, `build`, `screen`, `review`, `freeze --name`, `run --dataset --model`,
`report`, `costs`, `export`, `clean`. Its model calls still go through the router, as your
`eval` identity, one model at a time.

### Tasks from commit history: `harvest-commits`

`nasiko eval local harvest-commits --repo <path> [--since YYYY-MM-DD] [--limit N]` builds tasks
from a repository's commit history alone, with no coding sessions, so any public repository can
become a dataset. Every commit that changes code together with a test module becomes a
candidate task; the rest are counted with their reason (`no_tests`, `no_fix`,
`binary_without_content`, `not_eligible` for merges, root commits and commits of more than 40
files). Rerunning skips commits already looked at.

Be clear about what these tasks are: **the request is the commit's message, not a person's
prompt**, rewritten into an issue by the rewriter, and a commit whose message only names the
change (no problem stated) is rejected there. There is no original session, so there is no
original cost and no "saving vs original": models are compared with each other (`control`).
Tasks are marked `source: "git-history"`.

## Limits and known gaps

* Claude Code sessions, and Cargo, Go module, Python (pytest), Node.js (`package.json`, `node --test`
  TAP) or C repositories only.
* Node.js: root `package.json` installed with `npm` (`npm ci` / `npm install`) on Node 22+;
  `pnpm`/`yarn`/`bun`, alternative runners (`jest`, `vitest`, `mocha`, etc.), and TypeScript
  path mappings or JSX without `tsx` are left unsupported.
* C: one build at the repository root; the whole suite runs for every task, and C++ projects
  built with CMake or a Makefile are treated as C.
* Go: one module, its `go.mod` at the repository root; nested modules (a `go.work` workspace,
  or a second `go.mod` below the root) are not scoped yet. Tests needing cgo libraries beyond
  the `golang` image's fail and drop out of the lists.
* A session is usable only if it was synced with chat history, and after its repository was
  recorded (re-sync older sessions to backfill it).
* Tests run per affected Cargo or Go package, or per changed Python test module; tests that need a
  database or network fail in the sandbox and drop out of the lists.
* A Python fix that adds or changes dependencies cannot pass the gate: the image is installed at
  the commit before the fix, and the gate has no network.
* Few sessions end in a single clean commit, so a meaningful score needs many sessions.
* Attempt tags live with the router's hot usage rows (90 days).
