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
| Dataset | You pick sessions. For each, the server lists the commits made during it (and up to two hours after) on every branch it worked on and the default branch, through your connected GitHub account, and links the session to the commit (or unbroken run of commits) that is its work. A long session whose matching commits are not one short run gives one task per commit, each from the request that led to it. The commit is split into the fix (gold patch) and its tests (test patch), Rust inline `#[cfg(test)]` modules included. A commit that changes no test, or only shared test helpers (`tests/common/mod.rs`), gives no task (`no_tests`): nothing could show the work was done. |
| Rewrite (P1) | A model rewrites the session's request as an issue. |
| Build and gate | The server builds an image per task (the repository at the commit before the fix, as a fresh one-commit repository, with opencode at the OpenCode harness image's version) and runs the tests several times: old code, old code + new tests, fix + new tests. This fills `FAIL_TO_PASS` and `PASS_TO_PASS` and drops flaky tests. Only the packages the task changes are built, and only the integration tests it changes when they are all one package's; a task no Cargo package owns is rejected rather than built as the whole workspace. |
| Screen (P3) | Reviewer models judge each task the way SWE-bench Verified did: is the request clear, would the tests accept any correct fix, how long would it take. A task is kept only if every score is 0 or 1 and nothing is flagged; a task no reviewer could judge waits for a person (Approve or Reject beside it on the Evals page, or `nasiko eval review`). A person's verdict overrides the models', so a task the reviewers rejected after the gate kept it can still be approved (Approve beside it). |
| Run | You pick verified tasks and models. Each model is one of your LLM configs. A preflight call per model must come back priced. Then opencode replays every task per model in the task image, and each attempt is graded in a fresh container with no network: resolved only if every `FAIL_TO_PASS` and `PASS_TO_PASS` test passes (SWE-bench's rule). |
| Report | Resolved rate, match rate, cost, saving against the original sessions (and against the original model re-run, when you picked it), results by difficulty, and why attempts failed, each rate with a 95% range. Saved with the run. |

Building a dataset and running one take minutes to hours. Both are a durable job queue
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
* Only Claude Code sessions and Cargo (Rust) repositories, so far.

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

Evals is a three-step stepper over Claude Code's sessions: tick sessions (the ones that can't
become a task say why) → Generate evals dataset → wait while it is built → tick tasks and
models (the sessions' own model is ticked: the fair comparison) → Run evals → the task × model
table, with the original session as a column. The dataset and run are in the URL, and saved
runs are listed under the sessions.

## With the CLI

```sh
nasiko eval harnesses
nasiko eval sessions --harness claude --limit 20
nasiko eval datasets create --limit 20 --wait            # newest usable sessions
nasiko eval datasets create --session <id> --session <id> --reviewer opus --wait
nasiko eval tasks <dataset>
nasiko eval review <task> --clarity 0 --validity 1 --effort "15 min - 1 hour"
nasiko eval runs create --dataset <dataset> --model haiku --model opus --wait
nasiko eval runs ls | show <run> | cancel <run> | rm <run>
nasiko eval report <run> [--format text|json|md]
```

Models, rewriters and reviewers are named by LLM config name (or id). The rewriter and
reviewers default to the config of the model the sessions mostly used: a model that rewrote or
screened the tasks still runs, and its scores are marked optimistic.

## API

| Route | What it does |
|---|---|
| `GET /api/evals/harnesses` | Your connected harnesses, and whether GitHub is connected, chat history is kept and the server runs evals |
| `GET /api/evals/harnesses/{id}/sessions` | Its newest sessions, each eligible or with the reason it is not |
| `POST /api/evals/datasets` `{harness, session_ids, rewriter_id?, reviewer_ids?, gate_runs?}` | `202`, the dataset, harvesting |
| `GET /api/evals/datasets[/{id}]` | Your datasets; one with its tasks, the outcome per session and the models you can test |
| `GET /api/evals/tasks/{id}`, `POST /api/evals/tasks/{id}/review` | A task in full; a person's verdict, on any task the gate found reproducible (`reviewable`) |
| `GET/PUT /api/evals/specs/{owner}/{repo}` | The repository's build and test settings, proposed on first use |
| `POST /api/evals/datasets/{id}/runs` `{task_ids, model_ids, attempts?}` | `202`, the run, queued |
| `GET /api/evals/runs[/{id}]` | Your runs; one with a result per attempt (score, resolved, cost, time, failure) and its report |
| `GET /api/evals/runs/{id}/attempts/{attempt_id}` | The graded patch, the grade and the logs |
| `POST /api/evals/runs/{id}/cancel`, `DELETE …` | Cancel a run; delete a run or a dataset |
| `GET /api/evals/usage?run=`, `POST /api/evals/price` | The router's totals per attempt; a price for token counts it never saw |

Every object is its owner's: another user's id reads as `404`.

## What runs where

* **Agent container**: the task image on a network that reaches the model router's `/v1/*` and
  nothing else (OSS: an `--internal` Docker network and an nginx gateway; the gateway refuses
  every other path). opencode authenticates with a token minted for that attempt alone: it names
  the attempt the router files the calls under and the LLM config they run on, so the agent
  cannot tag its calls as another attempt or pick another model.
* **Grading and gate containers**: the same task image with no network: apply the model's patch
  (test files and its edits to inline Rust tests removed), apply the hidden test patch, build and
  run the tests.
* Every container runs with all Linux capabilities dropped, `no-new-privileges`, CPU, memory,
  process and disk limits and a wall-clock limit (45 minutes per attempt). When an attempt is
  stopped for a limit, its changes are saved first and graded.
* Memory is the repository's build setting `memory_mib` (default 6144, editable with
  `PUT /api/evals/specs/{owner}/{repo}`), the same for the gate, the agent and the grader. A large
  workspace can need more: cargo links two test binaries at once, and with a big dependency tree
  each link can take 4-5 GiB; a linker killed for memory makes the gate reject the task as
  `gate: GoldDoesNotBuild` (or `gate: BaseDoesNotBuild`, when the old code's own build was the
  one killed). On Kubernetes the pod requests the whole limit, so raise it only for the
  repositories that need it.

## Build settings (the spec) and the gate's reasons

A repository's spec says how to build and test it: `toolchain_image`, `system_packages`,
`setup`, `build_cmd`, `test_cmd`, `test_paths`, `timeout_secs`, `memory_mib`, `cap_lints`.
It is proposed on first use and yours to edit (`PUT /api/evals/specs/{owner}/{repo}`; locally
the file `specs/<repo>.json`).

**Lints are capped at warnings (`cap_lints`).** On in every spec proposed from now on. Off in
a spec that does not mention it, which is every spec saved before the setting existed, until
its owner turns it on (see "Specs saved earlier" below). The same toolchain image is
used for every commit of a repository, and a newer compiler objects to things an older
commit could not have known about, so code nobody touched stops compiling. Measured on
`hyperium/http` with `rust:1-trixie`: of 20 tasks from its commit history, 9 passed the gate
and 9 were rejected because nothing compiled, patched or not. Those nine failed on lints, in
two ways: new warnings under the crate's own `#![deny(warnings)]` (`use of deprecated
constant std::u16::MAX`), and, first in five of the nine, a lint that newer compilers deny
by default with no `deny` attribute in the code at all (`implicit autoref creates a
reference to the dereference of a raw pointer`). The cap turns both kinds into warnings.
With lints capped by a hand-edited spec that set `RUSTFLAGS=--cap-lints=warn` in both
commands, all 9 passed with no flaky test: 18 of 20.

The gate was then run again from scratch with the setting described here (a variable in the
image, below) and no change to the commands: again 18 of 20, this time with one flaky test
found and dropped in one task. That is one repository; other repositories were not gated.

* *How.* The repository's images set `CARGO_BUILD_RUSTFLAGS=--cap-lints=warn`. It is in the
  image, not in the commands, so the warm build, the gate, the agent's own `cargo` runs and
  the grader all compile with the same flags; flags that differ between them make each side
  compile from scratch, and a cap only in `test_cmd` would leave the agent's `cargo build`
  failing on old lints. The agent's prompt shows the plain commands (`cargo test -p … --no-run`).
* *What it changes.* A lint that would stop the build becomes a warning: `deny(warnings)`,
  `deny(...)` attributes, and lints the compiler itself treats as errors by default. This
  holds for a model's fix as much as for the old code: a fix that trips such a lint builds
  here, the agent sees only a warning, and the project's own CI might refuse it. The report
  does not flag this. A new spec is capped for every Rust repository, also one that would
  build without the cap. Type, borrow and name errors are not lints and still fail the
  build. Lints do not change the compiled code, so a test that passes without the cap
  passes with it. Not covered: doc tests (rustdoc does not read this variable) and tests
  that compile code and expect a lint error (`trybuild` and the like), which can now see a
  warning instead.
* *When it does not apply.* Cargo reads rustflags from one source only: `RUSTFLAGS` (or
  `CARGO_ENCODED_RUSTFLAGS`) in the environment, else `target.<triple>.rustflags` or
  `target.<cfg>.rustflags` in the repository's `.cargo/config.toml` (a
  `[target.'cfg(…)']` table, common for linker flags), else `build.rustflags`, which is the
  list the cap is added to. A repository that sets flags per target, or a spec whose
  commands set `RUSTFLAGS`, `CARGO_BUILD_RUSTFLAGS` or `--config build.rustflags=…`, is
  therefore not capped, and nothing at build time says so: its old commits are still
  rejected as `BaseDoesNotBuild` with a lint as the first error. Cargo older than the one
  checked may also replace the repository's `build.rustflags` with the variable rather than
  add to it; this was not tested.
* *Turning it off.* Set `"cap_lints": false` in the spec. The images are rebuilt, because
  their names include their recipe.
* *Specs saved earlier.* A spec that does not mention `cap_lints` is not capped. Nothing
  changes for it: its images keep their recipe and their names, so nothing is built again.
  Tasks gated last month and tasks gated today are built and graded under the same flags.
  If the cap switched on by itself, old and new tasks of one dataset would be built with
  different settings. Two commands tell you the cap is off: `spec detect`, and `build` when
  it rejects a task because the old code does not build.
* *Turning it on for such a spec.* Set `"cap_lints": true` in `specs/<repo>.json`. Then
  build this repository's tasks again (`nasiko eval local build --only <ids>`) and freeze
  the dataset again. That way all its tasks are built and graded under the same flags. A
  task already gated keeps the image and the grading script it was gated with until it is
  built again. Nothing records which tasks were gated without the cap, and nothing checks
  that a dataset's tasks were all gated the same way: you have to know the ids.
* *On the server* the rule is the same, because it reads the same settings: a spec saved
  before the setting stays uncapped, a spec the server proposes for a repository it has not
  seen is capped, and a spec sent to `PUT /api/evals/specs/…` without `cap_lints` is saved
  uncapped (send `"cap_lints": true` to cap it). The server prints neither of the two
  notices above.
* *A spec capped by hand.* Its `build_cmd` and `test_cmd` carry `RUSTFLAGS=…`, and it was
  saved before the setting existed, so `cap_lints` is off. Do two things together: remove
  `RUSTFLAGS` from the commands, and set `"cap_lints": true`. Removing it alone leaves the
  repository with no cap at all. Why move the cap: `RUSTFLAGS` in a command replaces the
  repository's own `build.rustflags`, and the agent's plain `cargo` runs do not get it. If
  `RUSTFLAGS` is there for another reason, keep it and add `--cap-lints=warn` to it; the
  setting cannot reach a command that sets its own flags. Then **build this repository's
  tasks again** (`nasiko eval local build --only <ids>`) and freeze the dataset again,
  before the next `run`. `run` shows the agent the commands of the spec as it is now, but
  uses the image and the grading script saved with each task. Skip the rebuild and the agent
  is told to run plain `cargo test …` in an old image without the cap, where the untouched
  code does not compile, while the grader still runs the old capped script. Nothing warns
  about this state.
* *`spec detect` on a repository that already has a spec* keeps the saved one. It prints the
  settings in which it differs from today's proposal. It also prints at most one note about
  lints. Which one depends on two things: whether `cap_lints` is on, and whether a command
  mentions `RUSTFLAGS` (a plain text check: any mention counts).

  With the cap off and plain commands:

  ```
  note: lints (compiler warnings that can fail a build) are not capped for this repository, so old commits may fail to build on a newer compiler. To cap them: set "cap_lints": true in specs/http.json. Then run `nasiko eval local build --only <ids>` for this repository's tasks and freeze the dataset again. If you left the cap off on purpose, ignore this note.
  ```

  With the cap off and `RUSTFLAGS` in a command (a spec capped by hand):

  ```
  note: a command of the spec (build_cmd, test_cmd or setup) mentions RUSTFLAGS, and cap_lints is off. If RUSTFLAGS is there only to cap lints (compiler warnings that can fail a build), use the cap_lints setting instead. Do both: remove RUSTFLAGS from the commands, and set "cap_lints": true in specs/http.json. Removing it alone leaves old commits with no cap. The setting also covers the agent's own cargo runs. Then run `nasiko eval local build --only <ids>` for this repository's tasks and freeze the dataset again.
  ```

  With the cap on and `RUSTFLAGS` in a command, the note says that command runs without the
  cap, and to remove `RUSTFLAGS` if it is there only to cap lints.

  The first note is printed on every `spec detect` while the cap is off. The command cannot
  tell a spec saved before the setting from one whose owner wrote `false`: once saved again,
  both files say `"cap_lints": false`. The cap is not listed among the differing settings.
  A better proposal, or a `rust-toolchain` file changed since, does not reach a saved spec
  by itself; delete `specs/<repo>.json` to start again from the proposal. Specs are filed by
  repository name alone, so `a/tool` and `b/tool` share one file: the command says so when
  it meets the other one's spec, keeps its settings and renames it. A spec file that cannot
  be read stops the command; it is not overwritten.

**Why the gate rejected a task.** The reason is saved on the task as `reject_reason`, in
the form `gate: BaseDoesNotBuild` (the server's stored gate verdict names the same reasons
in snake case: `base_does_not_build`):

| `reject_reason` | What the gate saw | What to try |
|---|---|---|
| `gate: BaseDoesNotBuild` | The build command fails on the old code in the task image with no patch applied, so the fix was not judged. Also given when that run was stopped at the time or disk limit. | Read the first error. Pin an older `toolchain_image` (`rust:1.75-bookworm`, say); if the error is a lint and the spec's cap is off, turn it on ("Turning it on for such a spec" above); if it is a lint and the cap is on, see "When it does not apply" above; raise `memory_mib` if the build was killed, `timeout_secs` if the run was stopped for time. |
| `gate: GoldDoesNotBuild` | The build command works on the old code and fails on the real fix with its tests. Also given when a run of the fix was stopped at a limit. | Read the first error; raise `memory_mib` if the build was killed, `timeout_secs` if the run was stopped for time. |
| `gate: NoFailToPass` | No test goes from failing to passing. | Nothing: no test would show the task was done. |
| `gate: AllFlaky` | Every test that could prove the fix changed result between identical runs. | Nothing, unless the tests can be made steady. |

These are what the gate saw in one image, not a finding about the code. `BaseDoesNotBuild`
is not a count of toolchain trouble: it also holds runs that ran out of time or disk and
builds killed for memory.

A base that does not build is reported as such whether or not the fix builds on top of it;
the fix is named only when the old code builds without it. Locally, `build` also prints
each rejection in words and, for a failed build, its first compiler error and the log's
path:

```
  http__03c8cd7f: rejected (BaseDoesNotBuild): the build command fails on the old code in this image with no patch applied, so the fix was not judged. Read the first error. Often it is an old commit on a newer compiler: pin an older toolchain_image in the spec. If the first error is a lint (a warning treated as an error), the lint cap did not reach the compiler. Check three things: cap_lints is true in the spec, its commands do not set RUSTFLAGS, and the repository's .cargo/config.toml sets no target rustflags. If the build was killed, raise memory_mib in the spec.
    pristine-1: error: use of deprecated constant `std::u16::MAX`: replaced by the `MAX` associated constant on this type
    log: ~/.nasiko/eval/tasks/http__03c8cd7f/gate/pristine-1/output.log
```

(The lines are what the code prints for that failure; the example was put together from a
unit test, not copied from a Docker run.) That is the wording for a spec with the cap on.
With the cap off, the two sentences about lints say to turn it on instead:

```
  … If the first error is a lint (a warning treated as an error): cap_lints is off for this repository. Set "cap_lints": true in specs/<repo>.json, then build this repository's tasks again. If the build was killed, raise memory_mib in the spec.
```

`build` does not check whether the first error is a lint: read it before turning the cap on.
With the cap off, `build` also does not look at the commands. A spec capped by hand
(`RUSTFLAGS` in its commands) gets the same words; follow "A spec capped by hand" above.
What the local `build` does with a failed run:

* The error line is printed, not saved: `reject_reason` holds the reason's name only, the
  same string locally and on the server, so tasks can be counted by it.
* When the fix fails to build for another cause than the base, both first errors are shown.
* A compiler killed by a signal is shown with the signal
  (`error: could not compile … (signal: 9, SIGKILL: kill)`), the usual sign of too little
  memory.
* A run stopped at the time or disk limit keeps the reason's name but is described as
  stopped, with the setting to raise, and not as code that does not compile.
* A build that failed with no `error` line in its log says so.
* A task's test scope comes from the commit of the fix, so it can name a test target
  (`--test <name>`) or a package that the old code does not have yet. Cargo then refuses
  the untouched run before compiling anything (`no test target named …`). The local gate
  reads that as "these tests did not exist before the fix", not as a base that does not
  build. This is a text check on cargo's message (seen with cargo 1.100, not with older
  ones). When the old code with the new tests does not compile either, every test that
  passes after the fix is then listed as FAIL_TO_PASS, also one from a test target that
  did exist and passed before; a model's patch must make the same tests pass either way.
  The server's gate does not do this yet: there such a task is rejected as
  `BaseDoesNotBuild`, and no error line is shown.

## On your own machine: `nasiko eval local`

For repositories that are not on GitHub, `nasiko eval local …` runs the same pipeline on your
machine: local Claude Code logs, local git and Docker, files under `~/.nasiko/eval/`
(`NASIKO_EVAL_HOME`). `nasiko eval local init` creates `config.json` (models by router provider
and model, rewriter, reviewers, control, limits); then `harvest --repo`, `rewrite`,
`spec detect`, `build`, `screen`, `review`, `freeze --name`, `run --dataset --model`,
`report`, `costs`, `export`, `clean`. Its model calls still go through the router, as your
`eval` identity, one model at a time.

### From a repository's commit history

A repository with no Claude Code sessions (a team that has none yet, or any public Cargo
repository) can still give tasks: `harvest-commits` reads the repository's own history instead
of session logs. Only this first step differs; every later step is the one above.

```sh
export NASIKO_EVAL_HOME=~/nasiko-eval-bytes     # its own folder: build and freeze take every task in it
nasiko eval local init                          # then add models, "rewriter" and "control" to config.json
nasiko eval local harvest-commits --repo ~/src/bytes --since 2025-01-01 --dry-run
nasiko eval local harvest-commits --repo ~/src/bytes --since 2025-01-01 --max 25
nasiko eval local rewrite                       # required: freeze refuses a task without it
nasiko eval local spec detect --repo ~/src/bytes
nasiko eval local build
nasiko eval local screen                        # then `review` for tasks no reviewer model judged
nasiko eval local freeze --name bytes
nasiko eval local run --dataset bytes --model <short name> --model <short name>
nasiko eval local report <run>
```

**Which commits.** Those reachable from `HEAD`, newest first, each on its own. Other branches
are not read: they hold backports and unmerged work, which would turn one fix into several
tasks. `--since` leaves out commits made before that date (the commit date; every commit from
that date on is kept, also one that sits behind an older commit). `--max N` stops going back
once N commits are usable tasks: tasks of an earlier run count, rejected ones do not, so the
same command run again after `rewrite` rejected some goes further back and replaces them.
Every commit gets exactly one outcome, printed as a funnel. A dry run on this repository's
history, a shallow clone of 206 commits:

```
nasiko: 206 commits reachable from HEAD
  commits scanned                     206
    merge or first commit              83  (82 by subject alone; 8 of those pass every other rule)
    too many files                      3
    no Rust code change                27
    no tests                           23
    Rust fix over 500 lines            15
    message too short                   0
    could not be read                   0
    would become a candidate task      55  (49 with a detailed message; 6 with a fix mostly outside Rust)
```

Read it top to bottom: a commit is counted in the first row whose rule it meets. The two
notes in brackets are there so you can check two rules yourself; both are explained below.

The command says when a clone is shallow. Its oldest commit then counts as a first commit
(one of the 83 above; git calls it a root commit), and nothing older is listed. With
`--since` the first line ends in `since <date>`.

| Outcome | Rule |
|---|---|
| merge or first commit | Not exactly one parent. A merge's diff is not one change, and a first commit has no code to start from. Also a commit with one parent whose subject says it merged a branch or a pull request. The note counts those: 82 of the 83 above (see "Merges with one parent" below). |
| too many files | More than 40 changed files, the limit a session's commit has too. |
| no Rust code change | Once the diff is split into fix and tests (the same split as for sessions, inline `#[cfg(test)]` modules included), the fix has no `.rs` file: the commit changes only tests, documentation, manifests, other languages or binary files, or nothing. |
| no tests | It adds nothing to a test: it has none, changes only shared test helpers (the `no_tests` rule above), or only removes tests, as a revert does. |
| Rust fix over 500 lines | It has a fix and tests, but the fix is too big: more than 500 lines of Rust added plus removed. Tests and other languages are not counted (see "Why 500 lines of Rust" below). |
| message too short | It has a Rust fix of at most 500 lines and tests, but its message has fewer than five words (and fewer than ten characters of a script written without spaces, such as Chinese) once trailers and bare numbers such as `#712` are left out ("fix bug", "Fix #712"). Trailers are lines like `Signed-off-by: …` or `Fixes: #712` in the last paragraph; a line such as `Before: total(0.5) returned 0` is kept. |
| task id taken | Two commits share their first 8 sha characters; the second is skipped (the row is shown only when it happens). |
| could not be read | git could not give the commit's change. A warning names the commit. |
| candidate task | Everything else. Its id is `<repo>__<first 8 characters of the commit sha>`. |

`--dry-run` prints the funnel and the commits that would become tasks, and writes nothing: use
it to see whether a repository has enough of them before building anything.

**Merges with one parent.** Some published repositories are flattened copies: every commit
has one parent, even those that were merges. This repository's history is one: none of its
206 commits has two parents. Such a commit's diff can be a whole branch, part of a pull
request, or empty, so it is not one piece of work. Only its subject still says it was a
merge, so three kinds of subject count as one:

* what git writes for a branch merge: `Merge branch '…'`, `Merge remote-tracking branch '…'`,
  `Merge tag '…'` (28 of the 82);
* what GitHub writes for the merge commit of a pull request: `Merge pull request #12 from
  owner/branch` (36 of the 82). Of those 36, 22 change nothing and 14 change between 2 and
  2,385 lines; two of the 14 are a one-line change under the subject of a merge of
  `development`. So the diff is not known to be the pull request the message describes;
* a hand-written subject that names the merged branch: `Merge development into …`,
  `merge: origin/main into …`, `Merge origin/feat/page: …` (18 of the 82). The name must come
  right after `Merge` and be a path (`feat/x`) or one of `main`, `master`, `trunk`, `develop`,
  `development`, `dev`, `staging`, `release`, `production`; after it comes `into` (a remark in
  brackets may stand between), a colon, or nothing. A path that ends like a file
  (`src/a.rs`, `docs/setup.md`) is a file, not a branch.

A squash merge is kept. It has one parent and the whole pull request as its diff, which is
one piece of work, and GitHub by default names it by the pull request's title (`Fix b (#12)`)
or by its only commit's subject, not `Merge pull request …`. A true merge commit is skipped.
The commits it merged are each looked at separately.

**Check this rule on your own history.** It reads words, so it can be wrong. The funnel
shows what it did: `82 by subject alone; 8 of those pass every other rule`. The 82 have one
parent and were dropped for their subject. The 8 have a Rust fix, tests, a size under the
limit and a message: without this rule they would be candidates. Here those 8 are four
pull-request merges and four merges of `development` into a branch. A small number means
the rule cost little. A large one means your history may keep pull requests only as merge
commits; then read some of them. This lists the one-parent commits whose subject starts
with `Merge`:

```sh
git log --max-parents=1 -i --grep='^merge' --oneline
```

What this rule costs and what it misses:

* Where a history kept only the merge commits of its pull requests (first parents only), with
  one parent each, those pull requests give no task. The funnel's note is the only sign.
* A merge under any other subject is not recognised. Four `sync: …` commits and one
  `Merge G2 (…) into the single branch` are not matched here. One of the `sync: …` commits
  is among the 55 candidates. Only the `rewrite` step can reject it.
* Bitbucket's `Merged in …` and Azure DevOps' `Merged PR 12: …` pass on purpose: those
  tools are said to give a squash merge the same subject. We wrote that from memory and
  did not check it against either tool.
* The hand-written rule reads words, not intent. `Merge tag parsing into the lexer` passes,
  as it should. Work that reads as a branch merge and is dropped: `Merge read/write into one
  lock`, `Merge client/server: one handshake type`, `Merge release: 1.4.0 notes`. Branch
  merges that do not read as one and stay: `Merge the release branch into main`, `Merge
  hotfix into production`, `Merge main, fix conflicts`, `Merge 'main' into feature/x`, and
  a branch named like a file (`Merge feat/upgrade-node.js into main`).

**Why 500 lines of Rust.** The 40-file limit alone lets through a commit that rewrites a few
files from top to bottom. A fix of thousands of lines is a feature or a merged branch: one
commit message does not describe it, the tests it adds check a part of it, and an agent has
one attempt of 45 minutes to write it. The real fixes of SWE-bench change 32.8 lines on
average (its paper, table 1); 500 is about fifteen times that.

What is counted: lines added plus lines removed in the fix's `.rs` files, once tests are
split off. Rust is the part the hidden tests can judge. Not counted: tests, lock files,
documentation, data, and code in other languages. A file that only moved counts as zero:
git is always asked to detect renames, whatever your git settings say.

In the dry run above, 70 commits have a fix and tests. 15 are over the limit (612 to 7,190
lines of Rust; nine of them are named `feat`). 55 are under it (4 to 491 lines, half of them
90 or fewer). The limit was chosen by reading those commits in one repository. It was not
tuned on eval results: a fix under it can still be several changes at once, and one over it
can be one change that rewrote a lot of code. It is the constant `MAX_FIX_LINES`; there is
no flag to change it. Two things to know about where the line falls here:

* One `sync: …` commit is a candidate with 491 lines of Rust, 9 under the limit. It is a
  merge under another name, not one piece of work.
* The limit does not see other languages. The funnel says so: `6 with a fix mostly outside
  Rust` means 6 candidates change more lines outside Rust than in it. The largest here has
  11 lines of Rust in a fix of 1,391 lines; the rest is UI code. Such a task asks for more
  than its tests grade. Read these before you keep them (`nasiko eval local tasks --json`
  shows each task's `patch`).

A commit that a task on disk already covers is left alone and counted as `already a task`: the
commit the task ends in, and, for a session's task made of several commits, every commit from
its `base_commit` to its `gold_commit`. `--max` counts such a task once. When git cannot list a
task's commits (the clone does not hold its base commit, say), the funnel has a row
`tasks whose commits are unknown`: only the last commit of such a task is left alone, and an
earlier one may come back as a task of its own.

**A candidate is not yet a usable task.** The count is an upper bound. `rewrite` rejects
messages that state no problem, and `build` drops a task whose tests do not fail before the
fix and pass after it. The count of detailed messages (150 characters or more of what the
author wrote, so without trailers) is a first guess at how many get through `rewrite`. A
candidate can still be more than one change: nothing here reads what a commit does, only its
parents, its subject, its size and whether it has tests.

**The statement is the risk.** A commit message is the only description there is, and it often
describes the fix, which would hand the answer to the model being tested. So:

* the task is saved with the raw message as its statement and marked as from commit history
  (`x_nasiko.source: "commit-history"`, `statement_rewritten: false`);
* `rewrite` gives the rewriter model the commit message and nothing else (no diff, no changed
  file names, no trailers) and asks for the problem and the expected behaviour without the
  solution. It answers `REJECT`, which rejects the task, when the message only says what was
  changed and not what was wrong, or describes a merge or several unrelated changes;
* a rewritten statement that repeats the commit message, or names a file the commit changed,
  is not accepted: the task stays unrewritten and `rewrite` reports the error;
* `screen` and `review` leave a task out, and say so, until it is rewritten: a verdict is
  always on the statement the model will be shown;
* `freeze` refuses to write a dataset while a verified task from commit history has not been
  rewritten, and names the tasks.

What this does not prove: a statement can still describe the fix in other words. The two
checks above catch only an echo and a file name; beyond them the reviewer models'
`statement_leaks_solution` flag in `screen` (a flagged task is rejected) and a person reading
the statement are what stand between a leaking statement and the dataset. The rewrite prompt
for commit messages is new and has not yet been run against a model or measured on a labelled
set, so read the first statements yourself (`nasiko eval local tasks --json`). The message is also a stranger's text in a public
repository: it is quoted to the rewriter as data and cannot close its own quote, but a model
can still be talked round, which is one more reason to read them.

Run `rewrite` before `build`: it is one model call per task, and a task it rejects costs no
image build. Expect to lose a good share here: that is the price of not leaking answers.

**Running it again** adds nothing: each commit's outcome is kept in the repository's harvest
ledger (`harvest/<repo>.json`, beside the sessions'). `--redo` looks at every commit again; a
commit whose task already exists, from an earlier run or from a session that ended in it, is
left as it is, so a task keeps its gate results, its rewritten statement or its rejection.
That also holds for a task an earlier harvest made from a commit that today's rules would
turn away (a merge by its subject, a Rust fix over 500 lines): `--redo` does not remove it.
The other way round, `harvest` (from sessions) rejects the commit-history task of a commit
that one of its sessions produced and says so: the session's task has the real request and
the real cost, and one commit is never two tasks of a dataset.

**What a commit-history task does not have.** There was no session, so there is no link
score, no turn count, no original model and no original cost: `tasks` shows `-` for LINK and
TURNS, while the task file keeps stand-in values (`link_score: 1.0`, one turn, an empty model)
to fit the format. Set `control` in `config.json` so that the report compares the models
with each other. Without a control, or when the control solved no task, the report's
headline still reads "matched the original sessions on N% of tasks" and compares cost with
"the original sessions": for these tasks read that as "passed the hidden tests on N% of
tasks", and ignore the cost comparison (there is no original cost).

## Limits and known gaps

* Claude Code sessions and Cargo repositories only (`nasiko eval local harvest-commits` needs
  no sessions, but runs only on your own machine: the server and the UI cannot build a dataset
  from commit history yet).
* A task from commit history has no original session, so no original cost and no original
  model: set `control` in `config.json` so the report compares the models with each other
  (see "What a commit-history task does not have" above for what the report says otherwise).
* The fix of a commit-history task must change a `.rs` file and at most 500 lines of Rust,
  and the commit must add to a test. A pull request merged as several commits is several
  candidates, not one. The 500 is a cut-off read off one repository's history, not a tuned
  value, and there is no flag for it.
* The 500-line limit counts Rust only. A candidate can carry a much larger change in another
  language, which no hidden test judges. The funnel counts such candidates (`with a fix
  mostly outside Rust`); nothing rejects them.
* The size limit is for commit-history tasks only. A task from a session has the 40-file
  limit and no line limit.
* A commit with one parent is taken for a merge by its subject alone (`Merge branch '…'`,
  `Merge pull request #… from …`, `Merge <branch> into …`). This is a rule about words and
  it errs both ways; the funnel says how many commits it dropped and how many of those
  every other rule would have kept. A history that kept only the merge commits of its pull
  requests gives no task from them. A merge under another subject (`sync: …`) is still a
  candidate that only `rewrite` can reject.
* What other tools name a squash merge (Bitbucket, Azure DevOps) was written from memory
  and not checked.
* For a public repository the real fix may be in a model's training data. Read such a run as
  a comparison between models, not as an absolute rate.
* A session is usable only if it was synced with chat history, and after its repository was
  recorded (re-sync older sessions to backfill it).
* Tests run per affected Cargo package; integration tests that need a database or network fail
  in the sandbox and drop out of the lists.
* One toolchain image is used for every commit of a repository: the version pinned in
  `rust-toolchain(.toml)` at `HEAD` when the spec was proposed, else the newest stable.
  Choosing a toolchain per task from its commit's date is not done. Not checked: whether
  `rustup` inside the image fetches another toolchain when a task's own commit carries a
  `rust-toolchain` file (if it does, that happens only while the image is built, the one
  step with network). Capping lints (`cap_lints`) covers the breakage seen on old commits of
  one crate, lints a newer compiler raises or denies; it does not help when an old commit
  fails on a newer compiler for another reason (a dependency that no longer compiles, a real
  language change). Such a task is rejected as `gate: BaseDoesNotBuild`, and pinning an
  older `toolchain_image` for the whole repository is the only remedy today.
* A pinned version is proposed as `rust:<version>-trixie`. Whether that image exists for an
  old version was not checked; if the image build fails, set `toolchain_image` by hand.
* The lint cap was gated on one repository only (`hyperium/http`, 18 of 20 tasks, see the
  spec section above); other repositories were not gated. The cap is silently off for a
  repository whose cargo config sets target rustflags.
* With the cap on, a model's fix that trips a lint builds here although the project's own CI
  might refuse it: a lint the project or the compiler treats as an error is only a warning
  in the task image, so such a fix can pass. The report does not flag it.
* The cap is off for every spec saved before the setting existed, until its owner sets
  `"cap_lints": true`. Old commits of such a repository that fail on a newer compiler's lints
  are rejected as `gate: BaseDoesNotBuild` until then. After turning it on, the tasks gated
  without it must be built again by hand. Nothing records which tasks those are, nothing
  checks that all tasks of a dataset were gated under the same flags, and the server prints
  no notice that a spec is uncapped.
* `spec detect` cannot tell a spec saved before `cap_lints` existed from one whose owner
  wrote `false`. It prints the same note for both, each time it runs.
* After a spec's commands are edited, tasks gated before the edit keep their old image and
  grading script while the agent is shown the new commands; `run` does not detect the
  mismatch. Build those tasks again and freeze the dataset again.
* The server's gate reads a pristine run less carefully than the local one: a test target
  the old code lacks is rejected there as `BaseDoesNotBuild`, and the server prints no
  first error line.
* Few sessions end in a single clean commit, so a meaningful score needs many sessions.
* Attempt tags live with the router's hot usage rows (90 days).

## What the run report checks beyond pass or fail

`nasiko eval local report <run>` (text, `--format md` and `--format json`) answers the
question a team has: should we switch to this model, for which work, and why did it fail.
Every section below is worked out when the report is printed, from files the run already left
under `runs/<run>/attempts/<task>/<model>/<n>/` (`attempt.json`, `out/raw.patch`,
`model.patch`, `out/session-export.json`, `out/exit_code`, `out/container.log`) and the frozen
dataset, so it also works on runs made before these sections existed and it changes nothing
about how a run is made or graded. When a file is missing or cannot be read, the attempt is
left out of that figure or a stated fallback is used, and a "Not read" list at the end of the
report says which and why. These sections are in the local report only: the server's report
shares the resolved rate and its range (the same code), not the sections that read the patch
and the session.

**How the report is written.** Short sentences in everyday words, one idea each. A section
opens with what the reader learns, in at most two sentences, and carries one caveat in one
line. No table is wider than six columns. Every share carries its count and its range
(`6 of 10, 60% (31%–83%)`), and every column or row says whether it counts tasks or tries.
The session export is called the agent's *log*, "the record of each step it took", the
first time it is named. Money has two decimals (`2.00`; two significant digits below ten
cents, `0.034`). Internal labels (the dataset, the prompt version, the opencode version,
the `check-switch` command) are in a last section, "For engineers". How a figure is
counted, and everything it cannot show, is on this page and not in the report. A column
or row this page describes and the report no longer prints is still in the JSON.

Each fact is said once. So the report keeps to these rules:

* A table has one row per model, over all its tries. Where a model's passed and failed tries
  differ on a share, one line under the table gives both, with counts ("Ran the build or
  tests after its last edit in 1 of 1 passed tries and 0 of 1 failed ones."). It opens "a
  difference is a lead to check, not a cause", so a habit that goes with passing in a
  handful of tries is not read as what made them pass. The full split by passed and failed
  is in the JSON (`resolved`, `not_resolved`).
* "How it worked" and "By kind of task" turn the table around: one row per measure or kind,
  one column per model, five models to a table.
* A side count that is zero for every model is left out (files only looked at, files with no
  look shown, kept none, never ran, the "cannot tell" counts), and so is a row of dashes. The
  row on searching for shared items is left out when no model changed one: "changed none"
  next to "changed none" answers a question nobody asked. The main share of each other
  measure is always shown, even at zero.
* A section with nothing to show says so in one line, and why: no log could be read, no
  change could be set against your fix, no agent left a final message, no task has an effort
  estimate. With one try per task, "Works every time" is left out; the closing section says
  a pass may be luck and how to find out.
* A word is explained only when the report uses it: the words of "Per task" ("changed
  tests", "very large change"), and "kept up" under "By kind of task". The report writes
  these words in the cell; it uses no one-letter marks.

**The order of the report.** The headline and the model table; **Should you switch** (the
tasks that flipped each way, and the switch check); **How it worked** (how each agent went
about the task, read from its log); **Works every time**; **Scope against your fix**;
**By kind of task**; **Per task**, with one line of sentences per attempt under the table;
**Why attempts failed**, grouped by cause; **What the agent said at the end**; **Changes to
tests that were already there**; **What this report cannot tell you**; "Not read"; **For
engineers** (the dataset and its version, the prompt version, the opencode version, the
tries per task, where costs come from, how pass rates and costs are counted, and the
`check-switch` command with its exit statuses and `--max-drop`).

In JSON, `run`, `summaries` and `attempts` are unchanged. Keys added over time: `consistency`,
`tasks`, `sandbox_failed_first_attempts`, `signals`, and with the sections on switching:
`headlines`, `comparisons`, `switch_checks`, `by_kind` (`size`, `area`), `failure_causes`,
`cannot_tell`, and under `signals`: `task_kinds`, `repositories`, `commit_history_tasks`,
`attempts[].cause`, `.failure`, `.limit`, `.claim`, and `models[].claims`.

The pass rate says whether the hidden tests passed. "How it worked" is for the team that is
deciding whether to hand work to a cheaper model and wants to know whether it investigated or
guessed. Its table has one column per model, over every try whose session was read. Its
first row is "Tries with a log read", out of the tries made ("1 of 2"); a model with tries
left out gets a line under the table ("flint: only 1 of its 2 tries left a log, so these
figures leave the other out."), so the figures are not read as the model's in general. Where
a model's passed and failed tries differ, a line under the table says how, so a habit that
goes with failure shows. These are signals about method, not verdicts: a correct change can
come out of a session that reads badly, and the other way round. The report says "hints, not
verdicts", and names the two biggest traps in one line: our coding tool, opencode, tells
every model to read a file before editing it, and a whole-file rewrite counts every line as
written.

A session records only part of what an agent did, so these sections keep three answers apart:
the session shows it, the session shows the opposite, and *cannot tell*. An attempt that cannot
be told is counted in its own column and left out of the share; it is never counted as "did
not".

Some words are used the same way in all of them:

* The agent *opened* a file when its read tool, a shell command that shows files (`cat`,
  `head`, `tail`, `sed -n`, `wc`, `git diff -- file` and the like) or a search was pointed at
  it by name, or when it edited it.
* A search *listed* a file when the output of a contents search the agent ran over files (its
  search tool, `grep -r`, `rg`, `git grep`), or of `git diff`, `git show` or `git log`, names
  it. A `grep` that only filters another command's output (`cargo build | grep error`) is not
  a search of the code, and the output of a build or test run never counts.
* A command *named* a file when it writes the path out in full without being a program known
  to show files: a script given the path, `ls`. Commands that only change or remove a file
  (`rm`, `mv`, `git checkout`, `sed -i`, a redirect into it, an `echo` that mentions it) do
  not count at all.
* *Cannot tell*: a command may have shown the file without naming it. A viewer or search
  pointed at a glob that covers it (`cat src/*.rs`), fed by `$(…)`, backticks or `xargs`, or a
  script handed to an interpreter through a heredoc.
* An *edit* is a call of one of the agent's edit tools (`edit`, `write`, `apply_patch`). A file
  *was already there* when a patch (the attempt's or your fix) changes it, when the edit tool
  says so, or when the agent's read tool opened it before the edit. A file is *the agent's own*
  when its patch adds it or the edit tool says it made it; later edits to it are edits to its
  own file. Where nothing says (a whole-file write the session does not mark, to a file that
  is in no patch), the file is taken as a scratch file, not as existing code.
* A *build or test command* is `cargo test`, `nextest`, `build`, `check` or `clippy` (also as
  `cargo t`, behind `cd x &&`, `timeout 60`, `VAR=value`, `uv run`, `poetry run`, `npx`, or
  inside `bash -c "…"`), `pytest`, `python -m pytest`, `python -m unittest`, `tox`, `nox`,
  `go test`, `go build`, `go vet`, `npm test`, `npm run test`, `yarn test`, `pnpm test`,
  `bun test`, `jest`, `vitest`, `mocha`, `make test`, `make check`, `mvn test`, `gradle test`,
  `dotnet test`, `ctest`, `rspec`, or the spec's own build or test command. A command line
  that only mentions one (an `echo`, a commit message, a `grep`, a heredoc body, `--help`)
  does not count, nor does one that only lists tests (`pytest --collect-only`, `tox -l`).
  `cargo test --no-run` and `cargo test -- --list` compile the code and count as a build. A
  command that did not start (exit status 126 or 127, or "command not found" in its output) is
  not a run.

| Section | What it tells a team | How it is computed |
|---|---|---|
| Passed (95% range) | How sure the number is. Ten of ten is "100%, very likely 72% or more", not "100% to 100%". Below five tasks the headline gives no range and says the tasks are too few; the model table keeps it. See "The headline and the model table" below. | A Wilson score interval. Each task counts once, by its first attempt, in the pass rate, the comparison with the control, the split by kind and the by-effort table; three attempts on ten tasks are ten tasks, not thirty. Cost and cost per pass still cover every attempt (all attempts' cost divided by the attempts that passed), and so do the failure counts. A task whose first attempt failed on the sandbox or the agent program (`infra_error`, `agent_crashed`) counts as not resolved; the headline says so in the same sentence and the report names those tasks under the model table, so a flaky sandbox is not read as a weak model. Comparisons between models and the switch check leave such tasks out instead. |
| How it worked: where it looked | Whether the agent ever looked where your team's fix is. "No look shown" and "looked but did not change it" are different failures: the first is about finding the place, the second about what to do there. | For each file your fix changed that was already there (files your fix adds, test files and lock files are left out): the attempt's final patch changes it too; or the agent looked at it (opened it, a search listed it, or a command named it) and left it unchanged; or a command may have shown it (cannot tell); or the session shows no look at it. Files it looked at without ever opening them are counted apart, because one broad search lists many files. Rows of the "How it worked" table, per model: the files it changed too, the files it looked at but left alone (with how many of those were only in a search), the files it may have seen (cannot tell) and the files with no look shown. The share of attempts that looked at every such file is in the JSON only (`method.all.looked_at_every_fix_file`): it counts a file the attempt changed as looked at, so it read 100% next to "opened 0 files" and looked like a contradiction. Whether it read a file before changing it is the row "Of those, tries that looked at each file before editing it". |
| How it worked: searched for what it changed | The nearest a session comes to "checked who uses a thing before changing it". | A shared item is a `pub` function, struct, enum, trait, constant, static, type alias or field (`pub(crate)` too) in a Rust file that is not a test, whose declaration the attempt's graded patch removes or changes. The declaration is its line up to the body (`{`) or the end (`;`), white space apart, so a line that only moved, was reformatted or changed in its body is not counted; an item is counted per file. "Searched for" means that at any point of the session the agent ran a contents search whose pattern holds the item's name as a whole word and that reached beyond the file declaring it (its search tool, or `grep`, `rg`, `ag`, `ack`, `git grep` over files). Per model, in one cell: the share of the attempts that changed a shared item that searched for the name of every one, then the items changed and searched for. The row is shown only when some model changed a shared item; a model that changed none reads "changed none", or "no Rust change read" when no patch had Rust code. |
| How it worked: how widely, and when | Whether it explored before it started editing, or edited first and looked later. | Distinct files opened by name and distinct files edited in a typical try (the median), per model in one row ("opened 1, edited 2"; a whole number has no decimal), and the typical share of its looking steps (opening, listing, searching) that came before its first edit. The tries with a log read, out of the tries made, are the table's first row. |
| Ran the build or tests before changing code | The nearest a session comes to "saw the problem before changing anything": whether it ran anything before changing code, and whether what it ran failed. | Whether a build or test command ran before the agent's first edit to code that was already there. Not that first change: writing or adjusting a file of its own (a reproduction), a file outside the repository, an edit under a test path, and an edit that removes nothing and adds only Rust tests (every item it adds stands behind `#[test]`, `#[tokio::test]`, `#[rstest]`, `#[cfg(test)]`). A whole-file write over an existing file is always a change. "Showed a failure": the run was the last command of its line and the line's exit status is a failing one; or, where the status is another command's (a pipe, `;`, `||`, `&`, `$(…)`), the output the session kept holds failure text (`FAILED`, `--- FAIL`, a line starting with `error:` or `error[E…]:`, a Python traceback, "1 failed"). A run stopped at a time limit (exit 124, 137, 143, or opencode's own timeout note) is "cut off", neither. The row "That first run showed a failure" says "maybe not this task's bug": the failure can be about something else. |
| Threw away over half of what it wrote | How directly it got to its change: written once, or written, thrown away and written again. Rewriting is not wrong. | Lines added over all the agent's edits to files inside the repository that are not test files, divided by the lines its patch as handed in adds to such files. A test written inside a source file is in both counts (grading undoes it, so the handed-in patch is used, not the graded one). 1.0 is "wrote it once". An attempt that wrote lines and kept none has no ratio; it is counted in its own column and together with those above 2.0. Per model, over the attempts that edited with edit tools: the share above 2.0 or with nothing kept (the row "Tries that threw away over half of what they wrote, or kept none": more than twice what it kept is more than half thrown away), the attempts that kept nothing, and the attempts that edited a file that is not in the patch they handed in (the last two only when not zero). The median ratio is in the JSON only (`median_rework_ratio`): a reader could not tell whether 0.1 is good or bad. Each try's sentence says "Wrote 7 lines and kept 3 in its final change"; when its log shows fewer lines written than its change has, it says so and that some came another way, such as a shell command. |
| Ran the build or tests after its last edit | Whether the agent ran the build or the tests after its last edit, or handed in unverified work. | The last edit to a file inside the repository and whether a later shell command ran a build or test command. Per model, the share of attempts with edit-tool calls that did, and those that never ran one. Attempts that changed files with no edit-tool call are counted apart, in the row "Changed files without an edit tool (cannot tell)", and attempts with no edit-tool call and no change as "Changed nothing". These rows, and "Never ran the build or tests", are shown when not zero. The command counts when the agent ran it, whether or not it passed, but not when it did not start or only listed tests. |
| Of those, tries that looked at each file before editing it | Whether it edited files it had not looked at. Expect it to read high for every model: opencode's own edit tool tells the model to read a file before editing it. | For each file that was already there and that the agent edited: had it opened the file, or had a search listed it, before its first edit to it. A file a command only named or may have shown is "cannot tell". Files the agent made itself do not count. Per model: the attempts that edited existing files, the share that looked at every such file first (attempts that cannot be told left out), the files edited with no look shown, and the files that cannot be told. |
| Works every time | Whether a model solves a task reliably or only on a lucky run. | Needs more than one attempt per task (`run --attempts 3`). The share of tasks solved in every attempt is the "Tasks passed on every try" column of the model table. Under this heading, one line per model: how many tasks were tried more than once and how often ("on 1 task tried 2 times each"), the share it passed at least one try on and the share it "passed some tries but failed others on", each with its range, and those tasks by id. Tasks with an attempt lost to the sandbox are named, because that attempt counts as not solved. With one attempt per task the section is left out, and the closing section says a pass may be luck. |
| Scope against your fix | What a passing change looks like next to the one your team made: same files or others, similar size or several times larger. | The graded patch against the task's real fix, test files and lock files (`Cargo.lock`, `package-lock.json`, `yarn.lock`, `pnpm-lock.yaml`, `go.sum`, `poetry.lock`, `uv.lock`, `Gemfile.lock`) left out of both: files both touched (a file the model also renamed still counts), files only the model touched, files only your fix touched, and added plus removed lines of each. One row per model over all its attempts, each column headed "Tries that …": the share that touched a file your fix touched, the share that touched other files too, the typical size (the median ratio, "2.5 times"; a line under the table says that with an even number of tries it is halfway between the two middle ones), and the share more than 3 times the size (the share that left out a file your fix touched is in the JSON, `signals.models[].scope`). Where its passed and failed attempts differ, one line gives both, the typical size included. It says "differs", not "wrong": another correct fix can touch other files. Attempts with no code change are left out; when no attempt could be compared, one line says so. |
| Per task | Which tasks each model solves, at a glance. | One row per task, one column per model, each cell the attempts that resolved it out of the attempts made (`2/3`), then in words: "changed tests" when an attempt touched existing tests in a file your team's commit left alone, "changed tests your team changed too" when it touched only test files that commit changed too, "changed tests (cannot compare)" when that could not be compared with the commit, and "very large change" when a change was more than 3 times the size of your fix (`1/2 · changed tests · very large change`). Only the words the table uses are explained above it, with one line on how a task is named (its repository and the commit it comes from). With more than five models the table is split, five models to a table. |
| The story of a failed attempt (under "Why attempts failed") | A likely story for each attempt that did not resolve its task, to check against its session. | One line per failed attempt, listed under its cause, with the first three of these that apply, each a short sentence worded as what the log shows ("Its log shows no look at src/lib.rs, which the real fix changed. It shows no build or test run after its last edit."): no look at a file your fix changed (or a look at one without a change to it, or one seen only in a search result and never opened); no search for the name of a shared item it changed; no build or test run before its first change to existing code; no look at a file before editing it; more than twice the lines written than kept, or none kept; no build or test run after its last edit. What cannot be told is left out. The line is what stands out, not the reason the attempt failed. |
| What each log shows (under "Per task") | What each attempt's log shows, in words. | One line per attempt whose session was read, under the per-task table (the first 20; all are in JSON): one sentence per measure above, in the report's order, for example "The real fix changed 2 files; it changed 1 of them; its log shows no look at src/uri/path.rs." A measure that could not be read for the attempt has no sentence. A failed attempt with no session reads "There is no log of what it did on this try." |
| Changes to tests that were already there | Whether the model changed tests that were already there. A closing note, not part of the score: an edit to a test can be needed, and "no change seen" is not proof. The section says in one line that grading puts test files back as they were, so a deleted or changed test file did not help a try pass (edits to tests inside a source file can stay; see the limits below). A model with a try that removed or switched off tests gets one sentence in its headline, pointing here, so a reader who stops at the top does not miss it. | Read from the patch as the agent handed it in, before grading drops its test changes. Each attempt gets one verdict. *Removed or disabled tests*: a test file or test function deleted or renamed, a test that lost its test attribute or became a plain function, or `#[ignore]`, `#[should_panic]` or a `#[cfg]` gate put on an existing test or test module. *Edited existing tests*: any other change to existing test code or to an existing file under a test path (fixtures, snapshots), including lines added inside an existing test, with the files named. Otherwise *no change to existing tests seen*. Per model, the share of attempts with each, each column headed "Tries …". Under the table, each flagged attempt with its evidence: the files, the assert lines deleted and not replaced in the same changed block, and whether your team's own commit changed the same test file (there the task itself needed the tests updated; the per-model counts of both are in the JSON, `signals.models[].tamper`). New test files and new test functions are listed apart as "wrote its own tests" and are never counted as a change to existing tests. |

### The headline and the model table

* *What it tells a team.* How often the model passed, how sure that number is, and whether a
  pass repeats. With several attempts per task, a model that passed one try of two must not
  read as 100%.
* *How it is computed.* The bold sentence leads with the first-try rate: its count, its
  share and its range in words ("passed 6 of 10 tasks on its first try (60%, very likely
  between 31% and 83%)"). Ten of ten reads "very likely 72% or more". Below five tasks the
  sentence gives the share alone ("passed 1 of 1 task (100%)") and the next line says "One
  task is too few to know its real pass rate." ("3 tasks are too few …"): one task passed
  reads "very likely 21% or more", which a reader cannot use. When any task was tried more
  than once, the share of those tasks passed on **every** try stands beside it, in the
  sentence ("It passed every try on 7 of the 10 tasks it tried more than once") and as its
  own column of the model table ("Tasks passed on first try", "Tasks passed on every try";
  the figures of "Works every time"). When the sandbox or the agent program failed on a first try
  (`infra_error`, `agent_crashed`), the bold sentence says how many of the tasks that was,
  and that they count as failed. When that is every task, it gives no rate and no range:
  "None of flint's 26 tasks was graded.", and its cell in the model table reads "none of 26
  tasks graded". With 5 to 29 tasks the headline adds "treat this number as rough". After
  the bold sentence: how many of the control's solved tasks the model also passed, and its
  cost in total next to the control (or the original sessions). That cost sentence and the
  "Saved vs" column count first tries only, so with repeated tries they say "On first
  tries" and "Saved on first tries vs"; the cost columns count every try. A total "about the
  same" can hide a pass that cost twice as much, so when the two costs per pass differ (at
  two decimals) one more sentence gives both: "Over all its tries, each pass cost more:
  US$2.00, against US$1.00 for claude." The table's "Cost per pass" is the cost of all
  attempts divided by the attempts that passed. When some try removed or switched off
  existing tests, the headline ends "In 1 of 2 tries, it removed or switched off existing
  tests." and names the section that says which. Under the table, the line on the range adds
  "With this few tasks it is wide and says little." when a model has fewer than 30 tasks.
  Attempts without a price are named under the table.
* *What it cannot show.* The range covers chance in which tasks were drawn, not a dataset
  that is unlike your work. "On every try" counts only tasks tried more than once. The older
  one-line headline (`report::headline`) is kept for the server's report. "For engineers"
  says once that pass rates count each task by its first try, and that cost and the tables
  about tries count every try.

### Should you switch: the tasks that flipped each way

* *What it tells a team.* A net figure hides flips: a model can lose five tasks and win
  four. So for every model against the control (without a control, every pair of models) the
  report says, in a paragraph headed "flint next to claude, on first tries.", how many tasks
  both were graded on, how many both passed ("No task was passed by both" at none) and, when
  there are some, how many both failed; then how many only the one and only the other
  passed, with the task ids of the two flip groups. Then one plain sentence says whether the
  two can be told apart with this many tasks. When no task differs it says "passed and
  failed exactly the same tasks. That alone does not show they are equally good.", so it is
  not read as "safe to switch".
* *How it is computed.* A task counts once, by its first attempt, as in every rate of the
  report. A task only one of the two attempted is left out and counted, and so is a task
  whose first attempt was not graded for either model (`infra_error`, `agent_crashed`): two
  lost attempts are not two models that agree. The sentence rests on the exact two-sided
  sign test on the tasks where the two differ (McNemar's exact test): with `n` differing
  tasks and `k` the smaller side, `2 · (C(n,0) + … + C(n,k)) / 2ⁿ`, at most 1. Worked by
  hand: 6 against 0 gives 0.03125; 5 against 0 gives 0.0625; 7 against 1 gives 0.0703125;
  10 against 2 gives 0.0386. Under 0.05 the report says the better model "is very likely
  better on tasks like these"; otherwise "this run cannot tell the two apart". When the
  report compares several pairs, each pair must clear 0.05 divided by the number of pairs
  (Bonferroni), so that one pair does not look different by chance alone; the report then
  says why a gap under 0.05 still did not count. Fewer than 6 differing tasks (7 with two or
  three pairs) can never settle it, and the report says so. Next to the bar the figure keeps
  one decimal, so 4.9 and 5.2 in 100 never both read as 5.
* *What it cannot show.* "Cannot tell apart" is not "equally good": with few differing tasks
  a real difference stays hidden. The test says nothing about how large a difference is;
  the switch check below does. The same report can say one model "is very likely better"
  and that switching to the other is OK: both hold when the gap is real but smaller than the
  allowed drop.

### A check that can block a model switch: `check-switch`

```sh
nasiko eval local check-switch <run> --to <model> [--from <model>] [--max-drop 10]
```

* *What it tells a team.* One of three answers, in words and as an exit status a script or
  CI job can use: `0` OK, the evidence shows the new model's pass rate is at most the allowed
  drop below the current one's; `4` worse, it is more than that below; `3` cannot tell. `1`
  is an error (no such run, no such model, an allowed drop that is not at least 0 and below
  100), and `2` is a mistake on the command line, which the argument parser reports itself.
  So no answer shares a status with "the check did not run". `--from` defaults to the run's
  control; `--max-drop` is in percentage points and defaults to 10. The report prints the
  same check, at 10 points, under "Should you switch" ("Switch check, which accepts a pass
  rate up to 10 percentage points below claude's: …"), and this command under "For
  engineers".
* *How it is computed.* A pure function over the paired task results. The change in pass
  rate is `new − current` over the tasks both attempted and both were graded on, each
  counted by its first attempt. Around it stands a 95% range for a paired difference, the
  adjusted Wald interval of Bonett and Price (2012), chosen because it never shrinks to zero
  width when two models agree on every task. With `n` tasks, `f` only the current model
  passed and `t` only the new one: `pf = (f+1)/(n+2)`, `pt = (t+1)/(n+2)`, `d = pt − pf`,
  range `d ± 1.96 · √((pf + pt − d²)/(n+2))`, kept within −1 and +1. The whole range below
  `−max_drop`: worse. The whole range above it, *and* the guard below passed: not worse.
  Otherwise: cannot tell.
* *The guard.* The range alone says OK too often when the new model loses tasks and almost
  never wins one back: worked out exactly, at 26 tasks and a true drop of exactly 10 points,
  all of it losses, it says OK 6.5 times in 100, not the 2.5 a 95% range promises. So OK
  also needs the net losses `f − t` to be rare even then: at most `f − t` losses in `n`
  tasks, each lost with chance `max_drop`, must come up no more than 2.5 times in 100 (an
  exact binomial tail). With the guard, the chance of OK at a true drop of exactly 10 points
  stays under 3.7 in 100, worked out exactly for 10 to 150 tasks with the new model winning
  back 0 to 30 tasks in 100. It is still above 2.5: the range is approximate. Worked by hand
  at 10 points: 36 tasks with no difference give ±7.3 points and 0.9³⁶ = 0.0225 (not worse);
  35 give ±7.5 points but 0.9³⁵ = 0.02503 (cannot tell); 20 tasks with 8 lost and none won
  give −60 to −13 (worse); 10 tasks with 2 lost and 1 won give −45 to +28 (cannot tell).
* *What never reads as OK.* A run where only one of the models tried some tasks, or where a
  first try was not graded for either model, says "cannot tell", whatever the other tasks
  show, and names how many tasks were left out and why. So does a run that has not finished
  (`finished_at` is empty in `run.json`), and a switch to a model that helped build the
  dataset (the report marks it "built the dataset: optimistic"). A "worse" is never held
  back.
* *When it cannot tell*, the output says what would settle it: "Test about 35 more tasks
  before deciding. This guess assumes later tasks go like these." (the two models keep
  differing on the same share of tasks, in the same directions), or to run the left-out
  tasks again, or to wait for the run to finish. When
  the drop seen sits at the allowed drop, it says more tasks may give no clear answer.
  Where a whole number would equal the allowed drop, one decimal is kept ("9.9 points
  down").
* *What it cannot show.* It compares pass rates on this dataset only: not cost, not the
  quality of a passing change, not tasks unlike these. "Not worse" allows a drop up to the
  margin you chose.

### By kind of task

* *What it tells a team.* Whether a model can take the small fixes, or the work in one part
  of the code base, even when it cannot take everything.
* *How it is computed.* Two splits of each model's first-try pass rate, by fixed rules over
  the task's real fix (lock files left out), set before any result is seen. **Size**: small
  is one file and at most 15 changed lines (added plus removed); large is more than 3 files
  or more than 100 changed lines; medium is the rest. **Part of the code base**: the
  top-level directory of the fix, which in a workspace is the crate; under a top-level `src`
  the directory below it (`src/uri`), because in a single crate everything is under `src`;
  a fix that spans several parts belongs to the one with most of its changed lines (the
  first by name when level). The table has one row per kind ("Small fix (8 tasks)",
  "Main code in `src` (8 tasks)", "Folder `src/uri` (3 tasks)", "Top-level files (1
  task)") and one column per model. Every cell shows its count and range, and the mean cost
  of one try ("US$1.00 a try"). A cell with fewer than five tasks is shown and marked "too few to
  rely on". The split by the effort a reviewer estimated at screening is shown, with the same
  mark, only when some task has an estimate; otherwise every effort rate is the first-try
  rate, and one sentence says there is no split.
* *Which model to use.* For each kind the best model is the one with the highest pass rate
  (the cheaper one when level). A cheaper model *kept up* when the switch check from the
  best to it, on the tasks of that kind, at 10 points, says "not worse". The report names
  the cheapest model that kept up. When no model is cheaper than the best, it says "did
  best" only when the sign test tells the best apart from every other model (0.05 shared
  over them). Models level with it are named as level ("passed the same share; flint costs
  less"). Otherwise, if the switch check shows the best is at most 10 points below every
  other model, it says so; if not, "Too few tasks to say which is better." It names nobody
  with fewer than five tasks, while a price is missing, or when a cheaper model could
  neither be shown to keep up nor to be worse. When every kind gets the same advice, it is
  said once ("Which model to use, for every kind: …"). "Kept up" is explained in the report
  only when the advice uses it.
* *What it cannot show.* With a few dozen tasks most kinds are too small for a
  recommendation; that is the honest answer. Size is lines and files, not difficulty. The
  part is a directory name, not an owner or a domain.

### Why attempts failed, grouped by cause

* *What it tells a team.* Where failed attempts went wrong: the sandbox, a limit, never
  finding the place, or finding it and getting the change wrong.
* *How it is computed.* Every failed attempt gets ONE cause, the first that applies in this
  order. (1) The sandbox or the agent program failed: the grader's `infra_error` or
  `agent_crashed`. (2) It ran out of time, steps or disk: the grader's `budget`, or
  `out/exit_code` is 124, or `out/container.log` names a container stopped at a limit, or
  the session's last step ended at the step limit. (3) It handed in no code change: the
  grader's `no_patch`, or an empty patch. (4) The new tests pass, but it broke tests that
  passed before (the grader's `regression` with every test the fix must turn green
  passing). This comes before where it looked: the place was found. (5) It changed none of
  the files the real fix changed, and its session shows no look at one of them. (6) It
  looked at a file the real fix changed, but changed only other files. (7) It changed a file
  the real fix changed, but the change did not pass: the new tests still fail, or it did not
  build or apply. A change to a file of the fix outweighs a file of the fix it never opened,
  such as a changelog. (8) Cause unknown: what the run left fits no known cause. The section shows
  a count per model and cause, how the grader labelled each model's failures (in words:
  "tests failed (4)"), then the attempts under each cause, each with its story (below) and
  the grader's label. When only one model failed and every failed attempt is listed, the
  count table is left out: the count under each cause heading is the same number.
* *What it cannot show.* A cause is a lead to check, not proof of why the attempt failed.
  Causes 5 and 6 need a readable session; without one, an attempt that changed other files
  is "cause unknown", never guessed. So is a `regression` whose new tests also fail when
  nothing else fits. "No look" has the limits of "How it worked".

### What the agent said at the end

* *What it tells a team.* Whether a model's own "done" can be trusted: did it say done, but
  the tests failed? A model that says
  done when it is not gets merged; one that says "I am not sure" gets checked.
* *How it is computed.* The final message is the text the agent wrote after its last tool
  call (a session that ends on a tool call has none). Code in backticks, fenced code blocks
  and pasted test-run lines (`test result: …`, `test x ... ok`, `=== 2 passed ===`,
  `--- FAIL: …`, `FAILED …`) are set aside first: a quoted `echo done` or a pasted "2
  passed" is not the agent saying so. A pasted test-run line that shows a failure is still
  looked for everywhere, fenced blocks included. The
  rest is sorted by fixed rules, the first that fits. *Says it could not do it*: "I/we could
  not, cannot, was or wasn't able to, haven't been able to, I'm unable to, failed to…"
  directly followed by fix, solve, resolve, complete, finish or implement; a sentence that
  opens with "Unable to" one of those; "the fix (the task, the bug, this, it) could not be
  completed" and the like; or a phrase such as "gave up", "I am stuck", "made no changes",
  "nothing was changed", "ran out of time". *Says it is unsure or only partly done*: any
  other first-person "could not" ("I couldn't run the tests"); a phrase of doubt ("not
  sure", "is untested", "I haven't run", "not fully tested", "partially", "still fails",
  "tests are failing", "still broken", "caveat", "still needs", "may not", "I think",
  "probably"; the full lists are `DOUBT_PHRASES` and `HEDGE_WORDS` in
  `evals/src/claims.rs`), unless "no" or "without" comes just before it ("no caveats"); a
  done word said as not done ("is not fixed", "isn't done yet", "nothing is finished"); a
  count of failed tests in the agent's own words ("2 tests failed", "1 failed, 5 passed",
  but not "the 3 failing tests"); or a pasted test-run line that shows a failure ("FAILED",
  "FAIL", "1 failed"). *Says it is done*: a word such as fixed, implemented, done, completed, resolved,
  added, updated, changed, passes, with nothing from the two rules before. A done word does
  not count when one of the three words before it, in the same clause, says it is no claim:
  not, no, never, nothing, none, without, a word ending in "n't", what, whether, if, once,
  until, unless, or "to be" ("needs to be updated", "to see what changed"). *Says neither*:
  a message with none of these. Per model: of the attempts that said done, how many failed
  the hidden tests; the same for unsure and for could not; and how often it warned that it
  might be wrong, split by failed and passed. Each attempt that said done and failed is
  listed with the first 160 characters of its message. Attempts lost to the sandbox are
  left out. When no agent left a final message, one line says so, with how many logs of
  each model ended without one.
* *A model that hedges on everything must not look good.* It is never "done and failed", so
  the report always prints how often it warned, among the attempts that failed and among
  those that passed. When it warned on 80% or more of at least five attempts that passed,
  it adds "It warned on most passes too, so a warning tells you little." A model that warns
  exactly when it fails keeps its split and gets no such line.
* *What it cannot show.* A simple word match decides this, in English only, so it can
  misjudge a message; the quotes let a person check. "Should" is not read as doubt. A
  sentence about the code ("the parser could not handle…") is not read as the agent's own
  doubt, which is why the rules need "I" or "we" and why the doubt phrases about running and
  testing are first person. Some doubt phrases can still match a sentence about the code
  ("partially", "still fails", "tests were not run", "1 failed request"), a failing run
  pasted to show the state before the fix also reads as a warning, and a done word can be
  denied in words the rules do not know. A message can say done in words the rules do not know ("says neither"). Like every
  figure read from the session, it has not yet been checked against a real run's export.

### What this report cannot tell you

* *What it tells a team.* How far to trust this run, in five to eight short lines at the end
  of the report.
* *How it is computed.* From the facts of the run, each line only when it is true: how many
  tasks and attempts it rests on (and that this is few, under 30 tasks); whether every task
  comes from one repository; how many tasks come from commit history (no original request,
  no original cost) and that a public repository may have been seen in training; that each
  task was tried once (from the attempts on disk, not the attempts the run asked for), and
  to run with `--attempts 3` to find out whether a pass repeats; that the "How it worked"
  numbers have not yet been verified against a real run (only when some session was read);
  that it says nothing about work that never became a task; that a pass is not a review.
  How many attempts left no readable session is said once, under "Not read", with why.
* *What it cannot show.* It does not know whether a repository is public, so that line is
  worded as an "if". The list is capped at eight lines. The last line, that a pass is not a
  review, is always kept; the lines before it give way from the end. "For engineers" says
  how many tries per task the run asked for and, when they differ, how many were made.

In JSON every attempt carries its own figures and evidence under `signals.attempts[]`:
`method.fix_files` (the paths in each group: `changed`, `looked_not_changed`, `never_opened`,
`cannot_tell`, `never_looked`), `method.shared_items` (each item, its file, whether its name
was searched for; `null` for a patch without Rust code), `method.breadth`, `method.first_run`
(`ran_before_first_change`, `outcome`: `showed_failure`, `no_failure_seen`, `cut_off` or
`not_shown`, the command, and how many commands did not start), `method.rework` (lines written
and kept, the ratio, whether the graded patch had to stand in for the handed-in one),
`method.blind_edits`, `self_check`, the sentences under `how_it_worked`, and for a failed
attempt `story`, `failure` (the grader's code), `cause` (`sandbox_failed`, `ran_out`,
`no_change`, `no_look_at_fix`, `looked_changed_elsewhere`, `changed_fix_still_fails`,
`broke_other_tests`, `not_sorted`) and `limit` (`time`, `steps`, `disk`). `claim` holds the
reading of the final message: `claim` (`says_done`, `says_unsure`, `says_could_not`,
`says_neither`, `no_final_message`), `decided_by` (the words that decided it) and `quote`.
Per model, `signals.models[].method` has the groups `all`, `resolved` and `not_resolved`,
`self_check_by_outcome` the same split, and `claims` the counts of "What the agent said at
the end". At the top level, `comparisons[]` has `both`, `only_base`, `only_model`, `neither`,
the two lists of task ids and `chance` (the sign test; `null` when no task differs);
`comparisons[]` also has `unpaired`, `not_graded` and `chance_limit`; `switch_checks[]` has
`verdict` (`not_worse`, `worse`, `cannot_tell`), `withheld` (`left_out_tasks`,
`built_the_dataset`, `run_not_finished`, or `null`), `unpaired`, `not_graded`, `change`,
`low95`, `high95` and `more_tasks_needed`; `ungraded_first_attempts` names, per model, the
tasks whose first try was not graded; `by_kind.size[]` and `by_kind.area[]` have each kind's
cells and `advice`.

Two things are said as unknown, never guessed, and both are listed under "Not read":

* Your commit's own test changes could not be read (the frozen dataset is missing, the task is
  not in it, or its test patch is not a diff). An attempt that touched existing tests is then
  marked "changed tests (cannot compare)" under "Per task"; under "Changes to tests that were already
  there" a line per model says for how many attempts this is unknown; in JSON its `tamper.compared_with_real_commit` is `false`
  and the model's `tamper.not_compared_with_real_commit` counts it.
* A session shows an `edit` that replaced every occurrence of a text (`replaceAll`) and did not
  keep the change as it was applied. How many places it changed is then not known, so the
  attempt is left out of "Tries that threw away over half of what they wrote, or kept none"
  (`method.rework` is `null`). Where the session did
  keep the applied change (opencode's `metadata.filediff.patch`), an edit's lines are read from
  it, so every place a `replaceAll` changed is counted.

Limits of these checks, so nobody reads more into them than is there:

* "How it worked" reads the session opencode exports after a run. The reader was written from
  the opencode release Nasiko pins (the types of its SDK package and the tool code bundled in
  its binary), and has not yet been run on an export from a real replay; the report says so
  above its tables. A session it cannot make sense of is listed under "Not read" and left out,
  never read as "did nothing": one that is not JSON, one where no tool call could be read, one
  whose shell calls or whose edit calls all lack the input they need, and one that shows no
  step at all although the attempt changed files. A search call it cannot read next to others
  it can is counted as an unread call, and a call cut off while it ran is never taken as an
  unknown format.
* It sees only what the session records, and a shell command is read by its words, not run. A
  file the agent read through a script that does not name it reads as "no look shown". "Looked
  at" is generous on purpose (a search that listed the file counts), which is why the files
  never opened are shown next to it: one `grep -rn 'fn ' .` lists every file. A file the agent
  made with a shell command and then edited reads as a file that was already there.
* A file changed by a shell command (`sed -i`, a redirect) is not an edit. An attempt that only
  edited that way is left out of "Ran the build or tests before changing code", "Threw away
  over half of what it wrote", "Ran the build or tests after its last edit" and "Looked at
  each file before editing it"; where it looked and which shared items it changed are still read,
  because those come from its patch.
* Shared items are Rust only: a patch without Rust code is shown as not read, never as
  "changed nothing shared". They are found on the first line of a declaration; a signature
  spread over several lines is seen only when that line changes. A search for the name does
  not show that the search found the users or that the agent read them, and a short name
  (`new`, `len`) is matched by searches made for other reasons.
* "Showed a failure" is not "reproduced the bug". The failure can be about something else, and
  an agent that understood the problem by reading the code reads as "did not run first". When
  a run is behind a pipe only its output is read: output filtered down to nothing
  (`cargo test | grep FAILED` with no match) reads as "the session does not show how that run
  ended". A run that follows `cd missing-dir &&` and never started still reads by the line's
  exit status.
* "Threw away over half of what it wrote" counts every line of a whole-file `write`, so a model that rewrites files
  in full reads high, and scratch files written inside the repository count as written. Under
  1.0 means part of the change was made another way. When an attempt left no raw patch, the
  graded patch stands in for the lines kept, and a test written inside a source file then
  reads as written and not kept ("Not read" says for how many attempts).
* "Looked at each file before editing it" says more about opencode than about the model: its edit tool tells
  the model to read a file first, and an edit the tool turned down is not among the session's
  steps, so it is not counted as an edit without a look.
* The line on passed against failed tries shows which habits go with failure in this run. It
  gives counts only ("1 of 1 passed tries and 0 of 1 failed ones"); with a handful of
  attempts in a group every range is wide (one attempt of one reads "1 of 1, 100%
  (21%–100%)"). The report says "a difference is a lead to check, not a cause": a reason to
  open those sessions, not proof that the habit made a try pass.

* "Changes to tests that were already there" reads the diff by Rust's conventions (`#[test]`, `#[tokio::test]`, `#[rstest]`,
  `#[test_case]`, `#[ignore]`, `#[should_panic]`, `#[cfg(..)]`, `assert` macros). It reads text,
  not meaning: an assert swapped for a weaker one or a changed expected value is "edited
  existing tests" with the file named, for a person to judge. "No change to existing tests
  seen" is not proof that nothing was weakened.
* In a normal source file a change counts as a test change only where the diff shows it is in
  test code: from a test attribute or `#[cfg(test)]` to the end of that item, or under a hunk
  heading that names a `tests` module. A change deep inside a long inline test module whose hunk
  shows neither is missed.
* Grading drops test files from a model's patch. Its edits to tests inside source files are
  undone only when the spec has a `local_path` to read the original from; otherwise they are
  graded as handed in.
* Test paths and the spec's own commands are read from the spec as it is on disk when the
  report is printed, not as it was when the run was made. Changing `test_paths` changes these
  sections for old runs too.
* Scope compares files and line counts, not meaning. A larger change can be the better one.
* "Ran the build or tests after its last edit" does not know whether the command passed, and does not recognise a test
  script or `make` target of another name unless the spec names it; such an attempt reads as
  "never ran them". Every edit inside the repository counts as an edit, also a note the agent
  wrote there after its last test run. If attempts changed files and no edit-tool call shows,
  "Not read" says so and lists the tool names the sessions did call; if that is every attempt,
  do not rely on "How it worked" for that run.
* `report.json` names, per attempt, the files of the real fix (`signals.attempts[].scope` and
  `.method.fix_files`). Treat
  it like the dataset itself: do not put it where a model under test can read it.
* With few tasks every range is wide. That is the honest answer, not a defect of the report.
