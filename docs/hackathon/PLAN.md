# Hackathon plan: "Is a cheaper setting good enough?"

Event: TALK-N-OPS AI-Buildathon (Nasiko), Nov 28 · Branch: `hack/claude-code-effort-evals` ·
Base: `main` @ `f9ad869d`

## Goal

Nasiko evals answer "is a cheaper **model** good enough for our work?". We add the next question:
**"is a cheaper reasoning-effort setting good enough?"** A run can compare one model at
`low` / `medium` / `high` effort (and other models), with resolved rates and the router's real cost.

Direction from the problem statement: **3. Better pipeline and reports** (decisions people make
from evals), plus two trust fixes and the "block a model switch" bonus.

Headline we want to show:
*"gpt-oss-120b at low effort resolved X of N tasks at Y% of the cost of high effort."*

## Event rules that shape the design

- **"All model calls go through the Nasiko LLM Router, so every reported cost is the router's
  figure."** So Claude Code on a subscription can **not** be a replay agent (its calls skip the
  router and its cost is an estimate). Claude Code is used only to **create** the sessions.
- Real numbers from real work: our own sessions, or a public repo's commit history.
- No API keys or private session data in commits. Publish only public repos.
- PR against `Nasiko-Labs/nasiko` preferred; a fork that runs against a Nasiko server is fine.
- Rust code: `cargo fmt`, `cargo check`, `cargo clippy` with **zero warnings**; tests;
  `docs/CLEAN_CODE_GUIDE.md`.

## Judging → what proves it

| Criterion (weight) | Proof |
|---|---|
| Impact (25%) | New decision axis (effort) for every provider that has one; free-tier runs no longer distorted |
| Trustworthy results (25%) | Provider rate limits are not counted as model failures; error bars kept; hidden tests untouched |
| Real numbers (20%) | One finished run on our dataset: one model × 3 efforts + a second model |
| Engineering quality (20%) | Small changes in the router and evals, unit tests, fmt/check/clippy clean |
| Demo and clarity (10%) | 3-minute video: sessions → dataset → run → report → one conclusion |
| Bonus | `nasiko eval gate` blocks a model/effort switch that makes results worse |

## Models and keys (all through the router)

| Provider | How | Use |
|---|---|---|
| Groq (free key) | Custom provider, `kind: openai`, `https://api.groq.com/openai/v1` | Effort comparison on a model that accepts `reasoning_effort` (expected: `openai/gpt-oss-120b` or `-20b`; verify) |
| Gemini (free key) | Built-in provider | Second model, e.g. 3.5 Flash-Lite (500 requests/day) |
| Anthropic | Mapping is unit-tested only | No key; effort maps to `output_config.effort` for teams that have one |

The original sessions' model (Claude) cannot be re-run without an Anthropic key, so the report
compares against the **original sessions** (their cost is priced by the router's price book, as today).

## How the pipeline works today (from the code)

| Part | Where | Fact |
|---|---|---|
| LLM config params | `llm-router/src/resolver/mod.rs:57`, `:101` `ResolvedConfig` | Has `temperature`, `max_tokens`; **no effort** |
| OpenAI-compatible outbound | `llm-router/src/providers/openai.rs:100` | Builds `extra` (adds `max_completion_tokens`, cache key) — the place to add `reasoning_effort` |
| Gemini outbound | `llm-router/src/providers/gemini.rs` | No thinking settings today |
| Anthropic outbound | `llm-router/src/providers/anthropic.rs` | No `output_config` / effort today |
| Run models | `server/src/evals/store.rs:263` `RunModel` | One LLM config each; JSONB in `eval_runs.models` |
| Attempt | `server/src/evals/attempt.rs:102` `run` | opencode, `RouterOnly` network, `max_steps: 150` (`:31`) |
| Cost | `attempt.rs:298` `finalize` | Router usage rows per attempt tag (`usage.rs`) |
| Failures | `evals/src/grade.rs:32` `FailureClass` | Report counts every class as unresolved |
| Failed calls | `server/src/evals/usage.rs:180` | `failed_calls` = calls with a router error |
| Report | `evals/src/report.rs` | Groups by model display name; 95% ranges; `headline()` |

## Design

### D1. Reasoning effort on LLM configs (core)

1. Add `reasoning_effort: Option<Effort>` (`low | medium | high`, plus `xhigh | max` where a
   provider has them) to the LLM config: DB column (migration), API, CLI flag
   `nasiko llm-config create … --reasoning-effort low`, and `ResolvedConfig`.
2. Router outbound mapping, one small function per provider, each unit-tested:
   - OpenAI-compatible (OpenAI, Groq, OpenRouter): `reasoning_effort` in the request body.
   - Anthropic: `output_config: {effort}`.
   - Gemini: thinking setting (stretch; verify what Flash-Lite accepts).
   - A provider/model that rejects it: the router's existing repair path already retries without
     an unsupported `reasoning_effort` (`providers/openai.rs:416`) — keep that behaviour visible
     in the usage row, so the report can say "effort ignored".
3. Evals need no new code to compare efforts: three configs (`gptoss-low`, `gptoss-medium`,
   `gptoss-high`) are three run models. The report shows the effort next to each.

### D2. Provider limits are not model failures (trust)

- Today a 429 stops the agent and the attempt counts as **unresolved**.
- Add `FailureClass::ProviderLimit`. In `finalize`, an unresolved attempt whose usage shows
  rate-limit errors gets this class. First check whether the router's usage row stores the
  upstream status; if not, record it.
- `report::summarise`: leave `ProviderLimit` attempts out of the rate denominators and show the
  count ("2 attempts not run: provider limit").

### D3. Report: effort and a clear decision

- Columns: effort, resolved rate with 95% range, cost per task, attempts not run.
- One headline for the effort comparison (`report::headline`): "X at low effort resolves A% of
  what X at high resolves, at B% lower cost".

### D4. Bonus: `nasiko eval gate`

- `nasiko eval gate <run> --baseline gptoss-high --candidate gptoss-low --max-drop 10`
  exits non-zero when the candidate's resolved rate is lower than the baseline's by more than the
  allowed drop (use the 95% ranges, so noise alone doesn't fail it). Usable in CI before a switch.

### ElevenLabs (outside the product)

- Use it for the demo video voice-over only. No product code.

## Build order (each step has a check)

| # | Step | Done when |
|---|---|---|
| 0a | Start OrbStack, memory limit **6 GB** (the Mac has 8 GB; see "Memory on an 8 GB Mac") | `docker info` works |
| 0b | Install the CLI: `curl -fsSL https://registry.nasiko.com/r/nasiko/install \| bash` — **done, 0.3.0** | `nasiko --version` ≥ 0.3.0 |
| 0c | GitHub OAuth app: homepage `http://localhost:8080`, callback `http://localhost:8080/api/auth/github/callback` | Client ID + secret in hand |
| 0d | `cp .env.example .env`; add `EVAL_ENABLED=true`, `EVAL_ROUTER_URL=http://server:8080`, the 3 `GITHUB_*` lines; `docker compose up -d` | `localhost:8080` login (admin / changeme) |
| 0e | `nasiko connect http://localhost:8080`, `nasiko github connect`, `nasiko agents setup` (keep chat history) | `nasiko eval harnesses` shows all green |
| 1 | LLM configs for Gemini + Groq (custom provider); confirm both are **priced** | `nasiko llm-config` list; a test chat works |
| 2 | **Dataset:** public small Rust repo; 8–12 short Claude Code sessions, each committed **with a failing-then-passing test** and pushed; `nasiko agents sync` | `nasiko eval tasks <dataset>` shows Verified tasks |
| 3 | **Baseline run** on 2 tasks with Gemini (no code changes) | A report comes out |
| 4 | D1 config field + migration + CLI + resolver, with tests | `cargo test` for touched crates passes |
| 5 | D1 OpenAI-compatible mapping (Groq), then Anthropic mapping (tests only) | A Groq call at `low` vs `high` shows different reasoning tokens / cost |
| 6 | **Real run:** gpt-oss × low/medium/high + Gemini on the dataset (lower `max_steps` if limits bite) | Report with numbers — save it |
| 7 | D2 provider-limit class | A forced 429 shows as "not run" |
| 8 | D3 report columns + headline | Headline reads correctly |
| 9 | D4 `eval gate` | Exit code 1 on a worse candidate |
| 10 | fmt / check / clippy clean; README section; one-page write-up; ≤3-min video | Submission ready |

Start step 2 early: datasets take minutes to 30–40 minutes to build. Code while it builds.

## Memory on an 8 GB Mac

- An eval sandbox gets 6 GiB by default (`evals/src/spec.rs:90` `DEFAULT_MEMORY_MIB`); the API
  allows 1024–65536 (`server/src/evals/api.rs:765`).
- OrbStack limit ~6 GB, leaving macOS ~2 GB.
- Dataset spec `memory_mib: 2048`; one attempt at a time.
- **Very small repo only** (few dependencies, builds in seconds). No bigger-repo showcase.
- Local `cargo` builds use `-j 2` while a dataset builds or a run is going.

## Risks and fallbacks

| Risk | Fallback |
|---|---|
| Groq free limits (tokens/minute) too small for agent context | Lower `max_steps` and context; small tasks; D2 keeps results honest; try the 20b model |
| No free Groq model accepts `reasoning_effort` | Gemini thinking setting as the effort axis instead |
| Few tasks → wide error bars | Say so in the report; that is the honest result |
| GitHub OAuth blocks setup | `nasiko eval local` for the dataset |
| Sandbox runs out of memory at 2 GB | Raise `memory_mib` to 3072; stop `tempo` / `loki` / `otel-collector` |

## To verify

- Groq model ids that accept `reasoning_effort`, and their free limits.
- Gemini 3.5 Flash-Lite model id, price row present, and its thinking options.
- ~~Whether the router's usage row keeps the upstream HTTP status of a failed call.~~ Yes:
  `trace_usage.metadata.failure.http_status` (`llm-router/src/usage.rs` `build_metadata`).

## Progress (Nov 28)

- Setup: OrbStack 6 GB; CLI 0.3.0; `.env` with fresh secrets + GitHub OAuth; Rust 1.100.1.
- Venue network: a Fortinet TLS proxy breaks Docker Hub blob downloads
  (`production.cloudfront.docker.com`). Workaround: pull from `mirror.gcr.io` and re-tag; build
  with `--build-arg BUILDKIT_SYNTAX=mirror.gcr.io/docker/dockerfile:1`.
- Dataset repo: https://github.com/ripunjay-kashyap/nasiko-effort-dataset; session prompts in
  `DATASET_TASKS.md`.
- Code written, not yet compiled:
  - D1: `llm-router/src/effort.rs`; migration `0120`; resolver; OpenAI-compatible
    `reasoning_effort`; Anthropic `output_config.effort`; repair/drop path updates the config's
    effort (else a rejected effort was re-sent on every retry); API + `--reasoning-effort`.
  - D2: `FailureClass::ProviderLimit` when an unresolved attempt's last router call was a 429;
    report leaves those out of rates and shows `not_run`.
  - D3: run models carry the effort; `report::effort_headlines`; CLI shows effort headlines and
    a "not run" column.
  - D4: `report::gate` + `nasiko eval gate <run> --baseline … --candidate … --max-drop 10`.
- Trust fix found on the real dataset: Claude Code logs a pasted prompt wrapped in
  `<pasted_content …>`, and the harvester dropped every `<`-prefixed part as harness context, so
  8 of 9 sessions were "no_typed_message". `typed_text` now unwraps pasted content
  (`evals/src/session/claude_code.rs`).
- Not done: Gemini thinking mapping; the effort a repair actually sent is only logged, not on
  the usage row.

## Out of scope

- Claude Code as a replay agent (breaks the router-only rule without an Anthropic key).
- New languages, Codex/OpenCode sessions (directions 1 and 2).
