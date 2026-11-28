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
| Report | Resolved rate, match rate, cost, saving against the original sessions (and against the original model re-run, when you picked it), results by difficulty, and why attempts failed, each rate with a 95% range. Rates are computed per task first, so retries do not count as extra tasks; the summary also carries the paired difference against the control and ranges for cost and saving. Saved with the run. `nasiko eval local report` also prints a SWITCH / KEEP / INCONCLUSIVE verdict (see below). |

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

### The local report and the switch gate

```sh
nasiko eval local report <run> [--format text|json|md] [--margin 0.10] [--gate [--candidate LABEL]]
```

The report is rebuilt from the run's stored `attempt.json` files every time; nothing is rerun and
no model is called. It leads with one verdict line per model compared with the control, for
example *"Verdict for haiku at a 10-point margin: INCONCLUSIVE. About 59 tasks needed (39
more)."*, then a "How sure are we?" section: tasks and attempts, and per model the resolved rate,
the paired difference against the control, tasks won and lost against it, cost per task and
saving, each with its n or 95% range; then how many tasks would pin each rate down to ±10 points,
and, when tasks were retried, whether more retries or more sessions would help. The tables
follow. `--margin` (between 0 and 1, default 0.10) is how much worse a candidate may be and still
be worth switching to. `--format json` adds `margin` and `decisions` to `run`, `summaries` and
`attempts`.

With `--gate` the report is printed first, then one line such as `gate: KEEP (exit 3)` on stderr,
and the exit code carries the verdict. `--candidate` picks the model when the run compared
several with the control.

| Exit code | Meaning |
|---|---|
| 0 | SWITCH, or no `--gate` |
| 3 | KEEP the control |
| 4 | INCONCLUSIVE: not enough evidence either way |
| 1 | An error: no control with graded attempts, nothing compared with it, several candidates and no `--candidate`, an unknown `--candidate` |

A CI step that fails unless the evidence supports the switch:

```sh
nasiko eval local run --dataset ds --model sonnet --model haiku --attempts 1
run=$(ls -t ~/.nasiko/eval/runs | head -1)
nasiko eval local report "$run" --gate --candidate haiku   # non-zero unless SWITCH
```

### How the report's numbers are computed

* **Resolved rate.** Each task's success is its resolved attempts ÷ its attempts; the rate is the
  mean over tasks, and `n` counts tasks. The 95% range is a Wilson score interval at an
  effective sample size: the number of tasks with one attempt per task, rising towards the
  number of attempts only when retries of the same task really disagree. Ten solved tasks give
  72–100%, not 100–100%, and repeating identical attempts does not narrow the range. Rates by
  difficulty work the same way. The match rate (first attempts, on the tasks the control's first
  attempt solved) gets a plain Wilson range.
* **Paired difference.** Over the tasks both the candidate and the control ran, the mean of
  (candidate success − control success) with a normal 95% range, mean ± 1.96 · sd ÷ √n. Tasks only
  one of the two ran are left out, and the report says how many. Tasks won and lost are counted
  on first attempts, with an exact McNemar p-value.
* **Cost ranges.** Cost per task, cost per resolved attempt and saving against the control are
  ratios of sums over tasks. Their 95% ranges come from 1000 bootstrap resamples of whole tasks
  with a fixed seed, so the same records always give the same range.
* **Verdict.** A non-inferiority test on the paired difference with one-sided 95% bounds
  L and U (mean ∓ 1.645 · sd ÷ √n): SWITCH when L is above −margin, KEEP when U is below
  −margin, otherwise INCONCLUSIVE. SWITCH also needs at least ⌈ln 0.05 ÷ ln(1 − margin)⌉ shared
  tasks (29 at a 10-point margin) and KEEP at least ⌈ln 0.05 ÷ ln((1 + margin) ÷ 2)⌉ (6): if the
  candidate really lost one task in ten, it would show no loss on fewer than 29 tasks more than
  5% of the time, so agreement on a handful of tasks proves little. "Tasks needed" is the larger
  of that floor and the count a test with 80% power would need at the spread seen so far.
* **Sample size and variance split.** "To know … within ±10 points" is ⌈1.96² · p(1 − p) ÷ 0.1²⌉
  tasks. With retries, the uncertainty is split into differences between tasks (fixed only by
  more tasks) and run-to-run noise on the same task (fixed by more retries).

Where this departs from a textbook recipe: the paired range is a normal interval rather than a
paired bootstrap, because with a few disagreeing tasks a bootstrap's percentiles move in
whole-task steps (on 20 tasks with two losses it gives −25 to 0 points instead of −23 to +3); the
headline range is Wilson at an effective sample size rather than a bootstrap over tasks, which
would report 100–100% for ten solved tasks; and a verdict needs the minimum task counts above.
The paired range uses z rather than t, so at 20 tasks it is about 5% narrower than a t interval.

### Which model for which task

```sh
nasiko eval local recommend --repo <repo> --text "<request>" [--work-type bug|feature|refactor] [--target P] [--human-cost USD]
```

Given a request you are about to hand to an agent, `recommend` reads every finished run under the
eval root and prints, as JSON, what to run: `policy` is one model (`single`) or a cheap model
first and a dearer one if it visibly fails (`cascade`). `predicted_success` is the chance it
solves the request, with a 95% range; `expected_cost_usd` is its cost per request, a failed
attempt counted at the human cost; `target_success` and `meets_target` say whether it reaches the
success you asked for (`--target`, by default the best single model's predicted success minus 10
points); `neighbours` and `effective_neighbours` say how much similar history the prediction
rests on; `nearest` lists the most similar past tasks; `models` has each model's own prediction.
`--repo` takes `owner/name` or just the name. It reads files only: no model is called.

The prediction takes the past tasks most like the request (local TF-IDF over the request text,
halved for another repository), weighs each model's success on them by similarity, and shrinks
the result toward the model's overall success so that two or three similar tasks cannot decide
alone. The cost is the similar tasks' cost per attempt, as the router recorded it. A failed
attempt is priced at `--human-cost`, or by default at the original sessions' cost per typed
message. With less than one task's worth of similar history the advice falls back to the model
with the best overall success, and says so in `fallback_used` and `fallback_reason`.

The recommender may read the request text, the repository and the work type. It never reads a
task's gold patch, hidden tests, test lists, hints or difficulty label: the only way from a task
to its input names every task field, so a new field stays unread until someone decides otherwise.

`nasiko eval local report` adds a section "Which model for which task". A backtest walks the
finished runs' tasks oldest first, recommends for each from the earlier tasks only (the first 5
only train) and scores the advice with the first attempts really recorded, next to four
baselines: always the control, always the cheapest model, always the best single model, and an
oracle that knows which cheap model would have solved each task. The cheapest and best single
models are picked with hindsight, which favours them. The section also simulates, on the run's
own records and without new attempts, each cheaper model cascading to the control. The cascade
escalates only on what an agent could see for itself: no patch, a step, time or disk limit, or a
crash. A cheap attempt that failed the hidden tests without such a sign counts as a failure
nobody noticed, and the line says how many there were. `--format json` adds
`recommendation` with the backtest and the cascades.

## Limits and known gaps

* Claude Code sessions and Cargo repositories only.
* A session is usable only if it was synced with chat history, and after its repository was
  recorded (re-sync older sessions to backfill it).
* Tests run per affected Cargo package; integration tests that need a database or network fail
  in the sandbox and drop out of the lists.
* Few sessions end in a single clean commit, so a meaningful score needs many sessions.
* Attempt tags live with the router's hot usage rows (90 days).
* The verdict, the "How sure are we?" section and `--gate` exist only in
  `nasiko eval local report`. A server run stores the new numbers in its report JSON, but
  `nasiko eval report` and the UI do not show them.
* The recommender is laptop-only and has no API. Its backtest flatters live requests: past
  statements were rewritten with the commit in view, while a request typed into `--text` is
  rougher. Runs recorded before attempts stored how the agent's run ended escalate only on empty
  patches, and a cascade cannot yet escalate when the agent saw its own tests fail. Below about
  50 tasks, expect the recommender to fall back often and show no gain.
* With several candidates, each is compared with the control on its own; nothing adjusts for
  making several comparisons. Attempts that failed for infrastructure reasons count as
  unresolved.
