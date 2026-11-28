# Replay evals

Replay evals turn coding tasks your team already finished with Claude Code into a private,
SWE-bench-Verified-style benchmark, replay them on other models through the opencode agent,
and report which tasks those models solve just as well and what they cost.

The report names the models, counts the tasks and attempts, and shows the resolved rate and cost for each model. The Decision step compares the same first attempts on both models.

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
| Build and gate | The server builds an image per task (the repository at the commit before the fix, as a fresh one-commit repository, with opencode at the OpenCode harness image's version) and runs the tests several times: old code, old code + new tests, fix + new tests. This fills `FAIL_TO_PASS` and `PASS_TO_PASS` and drops flaky tests. Rust builds cover the affected Cargo packages. Supported Python tasks use locked dependencies and pytest, with parametrized test cases graded by their full node IDs. |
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
* Start with a synced Claude Code session in a Cargo repository or a Python repository with a supported pytest layout. See [Limits and known gaps](#limits-and-known-gaps) for the accepted Python layouts.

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

1. In **Sessions**, select synced sessions. An ineligible session shows the reason it cannot produce a task.
2. In **Dataset**, generate the dataset and inspect the language, test eligibility and review outcome for each task.
3. In **Compare**, choose verified tasks and model configurations, then run the comparison. The task-by-model table includes the original session.
4. In **Decision**, select the reference and candidate from a completed comparison. Inspect the number of paired tasks, each model's resolved rate and cost, and the interval for the paired difference. Missing prices or too few pairs yield an explanation and an insufficient-evidence verdict.

The dataset and run are in the URL. You can reopen saved runs from Sessions.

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
nasiko eval gate <run> --candidate <config> --reference <config> \
  [--max-quality-loss 0.05] [--min-savings 0] [--min-tasks 10] [--json]
                        # exit 0: the switch keeps results; 1: blocked; 2: too little evidence
```

Models, rewriters and reviewers are named by LLM config name (or id). The rewriter and
reviewers default to the config of the model the sessions mostly used: a model that rewrote or
screened the tasks still runs, and its scores are marked optimistic.

The gate uses the first attempt on each task for both models. By default it requires at least ten pairs, a lower bound on the paired 95% interval within five percentage points of the reference, and candidate spending no higher than reference spending. Both models need settled Router costs. Use the exit code in automation and retain the JSON verdict and reasons with the run.

### Reading a small paired comparison

For each paired task, count a win when only the candidate solves it and a loss when only the reference solves it. The estimated change in resolved rate is `(wins − losses) / paired_tasks`. The gate builds conservative 95% bounds for this difference, including when every observed pair agrees. Ten pairs with eight successes for each model and identical outcomes give an observed change of zero and an interval of approximately −35.5 to +35.5 percentage points. Even if the candidate costs half as much, the default five-point margin remains inconclusive (exit 2). With 100 matching pairs the interval shrinks to about ±4.3 points.

The gate applies one-sided binomial Chernoff bounds to the two paired event probabilities. Each of the four tails gets an error budget of `0.05 / 4`. Subtract the upper loss bound from the lower win bound for the lower endpoint, and reverse the bounds for the upper endpoint. The union bound covers all four tails together. The method treats tasks as independent draws from the target workload and the two model outcomes on a task as paired. Many closely related tasks from one session can make the interval optimistic. A single model’s Decision rate uses the same binomial bound with two tails. [Hoeffding, Probability Inequalities for Sums of Bounded Random Variables](https://doi.org/10.1080/01621459.1963.10500830).

The decision JSON identifies these bounds with `interval_method: "paired_chernoff_bonferroni_v1"`. A priced comparison meeting the minimum task count passes when the entire difference interval meets the quality threshold and measured savings meet the cost threshold. It blocks when the entire interval is below the quality threshold or savings fall short. An interval spanning the threshold returns `quality_inconclusive` and preserves measured savings in the response.

For an opt-in promotion step, the [AgntID MCP example](../evals/examples/agntid-promotion/README.md) binds a passing verdict to a named run, model pair, thresholds and pointer revision. A protected tool applies the prepared action to a staging SQLite pointer and returns a receipt. The example documents the required runtime setup and how to inspect an approval pause or retry.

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
| `GET /api/evals/runs/{id}/decision?candidate={uuid}&reference={uuid}` | Verdict, reasons, paired task count, resolved rates, difference interval and savings. Optional query parameters are `max_quality_loss`, `min_savings` and `min_tasks`. |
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

## Limits and known gaps

* Claude Code sessions only. Repositories: Cargo (Rust), or Python with pytest in one shape: a
  root `pyproject.toml` or `setup.py`, a root `tests/` folder (and no other pytest `testpaths`),
  and dependencies including pytest 7 or 8 locked by `uv.lock`, `poetry.lock` or hash-locked pip requirements. Simple CPython minor ranges and an optional compatible .python-version choose the image. Complex constraints return an unsupported reason. pytest settings in
  `pytest.ini`, `setup.cfg` or `tox.ini`, tox/nox environments and several Python projects in one
  repository are not read.
* A session is usable only if it was synced with chat history, and after its repository was
  recorded (re-sync older sessions to backfill it).
* Rust tests run per affected Cargo package. Python uses pytest node IDs. Tests that require an external database or network cannot qualify through the offline grader.
* Few sessions end in a single clean commit, so a meaningful score needs many sessions.
* Attempt tags live with the router's hot usage rows (90 days).

Python detection reads the tracked tree. A root tests directory is required. A file or symlink with that name is ineligible. A nested pyproject.toml or setup.py marks a multi-project tree as unsupported. A truncated remote tree cannot establish eligibility.
