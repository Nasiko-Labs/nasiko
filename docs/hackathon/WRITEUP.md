# Which Claude Code settings should our team use?

TALK-N-OPS AI-Buildathon (Nasiko), Nov 28 · Direction 3: better pipeline and reports, plus trust
fixes and the "block a switch" bonus.

## The question

Nasiko evals answer "is a cheaper model good enough for our work?". Reasoning models add a second
dial with the same money attached: **effort**. The same model at `low` effort can cost a fraction
of `high`. Until now Nasiko could not set it, so teams could not measure it. In Claude Code a team
picks both dials for every session: the model (`/model`) and the effort (`/effort`).

## What we built

| Part | What it does | Where |
|---|---|---|
| Effort on LLM configs | `reasoning_effort` (`low`…`max`) on a config: DB column, API, `nasiko llm-config create --reasoning-effort low` | `migrations/0120`, `server/src/llm_configs.rs`, `cli/` |
| Router mapping | OpenAI-compatible (OpenAI, Groq, OpenRouter): `reasoning_effort`; Anthropic: `output_config.effort` | `llm-router/src/effort.rs`, `providers/openai.rs`, `providers/anthropic.rs` |
| Repair fix | When a model rejects the configured effort, the router's repair now changes the effort it sends; before, the provider re-added the rejected value on every retry | `providers/fallback.rs` |
| Rate limits are not failures | An unresolved attempt whose last router call was an HTTP 429 is `provider_limit`, left out of every rate and cost, shown as "not run" | `evals/src/grade.rs`, `server/src/evals/{usage,attempt}.rs`, `evals/src/report.rs` |
| Effort headline | One line per model run at several efforts: lowest vs highest, tasks resolved, cost per task | `evals/src/report.rs` `effort_headlines` |
| `nasiko eval gate` | Exit 1 when the candidate is worse than the baseline by more than the allowed drop, beyond its 95% range | `evals/src/report.rs` `gate`, `cli/` |
| Model and effort per Claude Code session | The session reporter records each call's `/effort`; `nasiko eval sessions` and the Evals page show model and effort | `types/src/coding_agent.rs`, `cli/…/agents/claude.rs`, `server/src/evals/sessions.rs` |
| `nasiko eval settings-advice` (alias `effort-advice`) | Cost per session and test pass rate per model × effort, the cheapest setting that passed as often as the costliest, the 30-day saving, a small-sample warning; also a card on the Evals page | `cli/src/commands/eval/remote.rs` |
| Gate in CI | Example GitHub Actions workflow | `docs/examples/effort-gate.yml` |
| Pasted prompts count | Claude Code logs a pasted prompt inside `<pasted_content>`; the harvester dropped it as harness text, so those sessions could not become tasks (8 of our 9) | `evals/src/session/{claude_code,coding_events}.rs` |

Replayed models call through the Nasiko LLM Router, so their costs are the router's figures.
Claude Code sessions are priced with Nasiko's price book from their token counts, as Nasiko
prices every original session.

## The result: four Claude Code settings, on our own work

We ran the same 3 tasks in Claude Code from the same commit at four settings: Opus at `high` and
`low` effort, Sonnet at `low` and Haiku at `low`. Nasiko recorded each session's model, effort and
cost, then built one dataset from the 12 sessions (dataset `2eae5e81…`) to check that each one's
work passes its tests in the sandbox: 11 tasks, 10 verified, 1 rejected for flaky tests.

```
$ nasiko eval settings-advice --repo ripunjay-kashyap/nasiko-effort-dataset --dataset 2eae5e81…
Measured on your sessions (model · effort), cheapest first:
  claude-haiku-5-5 · low   3 sessions, $0.0099 each, 2 of 3 passed their tests
  claude-sonnet-5-5 · low  6 sessions, $0.1567 each, 2 of 2 passed their tests
  claude-opus-5-5 · low    4 sessions, $0.2816 each, 3 of 3 passed their tests
  claude-opus-5-5 · high   4 sessions, $0.3182 each, 3 of 3 passed their tests
Advice: claude-sonnet-5-5 · low is enough: 51% cheaper per session than claude-opus-5-5 · high, and its work passed its tests as often.
  Cheaper, but passed less often: claude-haiku-5-5 · low (67% against 100%).
Last 30 days: 8 sessions on costlier settings cost $2.40; on claude-sonnet-5-5 · low about $1.25: about $1.15 saved.
Small sample (3 sessions at the least-used setting): a lead, not proof. Confirm with `nasiko eval gate` before changing your team's default.
```

Notes on the run, so the numbers can be checked:

- **Sonnet re-run.** Sonnet's first 3 sessions wrote their code with Python scripts run from Bash,
  not with Claude Code's Edit tool. Nasiko finds a session's work through its edits, so it could
  not use them (`no_edits`). We re-ran those 3 tasks with one added sentence: "Use the Edit tool
  (not shell scripts) for file changes." Cost per session counts all 6 Sonnet sessions; one
  re-run session could not be read, so Sonnet has 2 tasks, not 3. Seeing edits made through Bash
  is a known gap.
- **Human review.** The reviewer model could not judge 5 tasks whose tests had already passed. We
  approved them with `nasiko eval review`, the built-in step for a person.
- **Effort alone.** Opus at low against Opus at high: 12% cheaper, 3 of 3 against 3 of 3.

Costs are Nasiko's price book applied to each session's token counts, the same method Nasiko
uses for every original session.

## The dataset

- 10 real Claude Code sessions on a public Rust crate
  (https://github.com/ripunjay-kashyap/nasiko-effort-dataset), each a commit with a failing-then-
  passing test. **7 verified** (the hidden test fails before the change and passes after it);
  2 rejected as flaky by the gate, 1 as a duplicate.
- Before the paste fix, 8 of these 9 sessions were dropped as "no typed message".

## Replaying other models at each effort

Effort on LLM configs works end to end through the router: `gptoss-low`, `-medium` and `-high`
on Groq each reached Groq with their own `reasoning_effort`, with no rejection or repair. A full
run was not possible on Groq's free tier: it allows 8,000 tokens per minute for
`gpt-oss-120b`, and one agent step sends about 7,000. Every attempt hit HTTP 429, which is the
case the new `provider_limit` class exists for: those attempts are "not run", not failures.

## Honest limits

- 3 paired tasks is a small sample; the advice says so. Harder tasks may separate the efforts
  more; we did not measure that.
- Small, single-file Rust tasks.
- Gemini's thinking setting is not mapped yet; Anthropic's mapping is unit-tested only (no key).

## Engineering

`cargo fmt` clean; `cargo clippy -D warnings` clean on every touched crate; tests: evals 87,
llm-router 996 (+ integration), CLI 823 + new ones, all passing. Migration is additive and
nullable.
