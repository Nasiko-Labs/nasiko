# Pitch

## One line

**Nasiko now tells a team which Claude Code settings (model and effort) are enough for their own
work, what a switch would save, and blocks the switch in CI if quality drops.**

## What to say (about 1 minute)

**The problem.** Every Claude Code session runs on two settings: the model (`/model`: Haiku,
Sonnet, Opus) and the effort (`/effort low`, `medium`, `high`, how much the model reasons before
it answers). Bigger models and higher effort cost more. Teams choose by feel, because no tool
measures whether a cheaper setting is good enough on their own code.

**What we built.** We added effort to the Nasiko pipeline, from the session to the decision:

1. **Capture.** The Nasiko session reporter now records the effort of each Claude Code call.
   Nasiko shows the model and the effort next to the cost of every session.
2. **Measure.** `nasiko eval settings-advice` groups your real sessions by model and effort. It
   shows the cost per session for each setting and, with a dataset, whether the work passed its
   tests in the Nasiko sandbox (an isolated container with no network).
3. **Decide.** The command picks the cheapest setting that passed as often as the costliest one. It
   then multiplies the measured saving by your last 30 days of sessions to give a dollar figure.
   It says when the sample is too small to act on.
4. **Protect.** `nasiko eval gate` exits with code 1 when a cheaper setting resolves fewer tasks
   than the current one, beyond the allowed drop and beyond statistical noise (the 95% range).
   A team runs it in CI before it changes its default.

**The result on our own work.** We ran the same 3 Rust tasks in Claude Code from the same commit
at four settings: Opus at high effort, Opus at low, Sonnet at low and Haiku at low. Nasiko built
one dataset from those sessions and ran each one's tests in the sandbox:

| Setting | Cost per session | Work passed its tests |
|---|---|---|
| Haiku · low | $0.0099 | 2 of 3 |
| Sonnet · low | $0.1567 | 2 of 2 |
| Opus · low | $0.2816 | 3 of 3 |
| Opus · high | $0.3182 | 3 of 3 |

The advice: **Sonnet at low effort is enough, 51% cheaper per session than Opus at high**, and its
work passed its tests as often. Haiku is 97% cheaper but passed less often (2 of 3), so Nasiko does
not recommend it. It also says the sample is small and asks for `nasiko eval gate` before a switch.

**Trust fixes we found on real data.**

- **Pasted prompts were lost.** Claude Code stores a pasted prompt inside a `<pasted_content>`
  tag. The Nasiko harvester removed all tagged text, so it saw no request in those sessions.
  8 of our 9 real sessions could not become tasks. We fixed both session readers.
- **Rate limits looked like model failures.** When a provider refuses calls with HTTP 429 (a rate
  limit), the agent stops and the attempt counted as a failed task. Now Nasiko marks it "not run:
  provider limit" and keeps it out of the success rate. We saw this live on the Groq free tier.

**Also in the change.** Every LLM config can set a reasoning effort. The Nasiko LLM router sends
it in each provider's format: `reasoning_effort` for OpenAI-compatible providers such as Groq,
and `output_config.effort` for Anthropic.

## Numbers you can quote

| Fact | Value | Status |
|---|---|---|
| Settings compared, same 3 tasks | Opus·high, Opus·low, Sonnet·low, Haiku·low | Confirmed |
| Settings dataset | 12 sessions → 11 tasks; 10 verified, 1 rejected (flaky tests) | Confirmed |
| Sonnet·low vs Opus·high | $0.1567 vs $0.3182 per session, 51% less; 2 of 2 vs 3 of 3 passed | Confirmed |
| Haiku·low | $0.0099 per session, 97% less; 2 of 3 passed | Confirmed |
| Opus·low vs Opus·high (effort only) | $0.2816 vs $0.3182, 12% less; 3 of 3 vs 3 of 3 | Confirmed |
| 30-day saving on our sessions | about $1.15 of $2.40 | Confirmed (small sample) |
| Sessions lost to the paste bug before the fix | 8 of 9 | Confirmed |
| Tests | evals 87, llm-router 996, CLI 828, all pass; fmt and clippy clean | Re-check before submitting |

## If a judge asks

- **"The sample is small."** Yes: 3 tiny tasks, 2 to 4 sessions per setting. The tool says so
  itself and asks for `nasiko eval gate` before a team changes its default. The point is the
  method, run on the team's own sessions.
- **"Why did Sonnet get 2 of 2, not 3 of 3?"** One Sonnet session could not be read, so it gave
  no task. Also, Sonnet's first runs wrote files with shell scripts, which Nasiko cannot see as
  edits; we re-ran those 3 with "use the Edit tool" added to the prompt.
- **"Did a person approve tasks?"** Yes. The reviewer model could not judge 5 tasks whose tests
  had already passed; we approved them with `nasiko eval review`, the built-in human step.
- **"Why not replay other models at each effort?"** We built that path too (effort on LLM
  configs, live on Groq). The Groq free tier allows 8,000 tokens per minute, and one agent step
  uses about 7,000, so a full run was not possible without a paid tier.
- **"Is the cost real?"** Nasiko prices each session's token counts with its own price book,
  the same method it uses for every original session.
