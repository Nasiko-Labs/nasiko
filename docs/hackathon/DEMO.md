# Live demo: practice guide

The demo shows one idea: **Nasiko measures which Claude Code settings (model and effort) are
enough for your own work.** Claude Code runs the same task twice, as Haiku at low effort and as
Opus at high effort. Nasiko records both sessions and updates its advice. The demo takes about 3
minutes.

## Words you will use

- **Effort**: the Claude Code setting `/effort low|medium|high`. It controls how much the model
  reasons before it answers. Higher effort uses more tokens, so it costs more.
- **Session**: one Claude Code conversation. Nasiko receives each session from a hook that runs
  when the session ends.
- **Worktree**: a second checkout of the same git repository in another folder. The demo uses
  two worktrees, so that the low and the high session can work at the same time without touching
  each other.
- **Dataset**: tasks that Nasiko builds from sessions. Nasiko runs each task's tests in an
  isolated container (the sandbox) to check that the work is correct.

## Before the demo (10 minutes before)

1. Make sure the Nasiko server runs: open http://localhost:8080 and sign in (admin / changeme).
2. Open http://localhost:8080/evals in one browser tab. Leave it open.
3. Open a terminal, make it large (font 16 or more), and go to the project:
   ```sh
   cd ~/PROJECTS/nasiko
   ```
4. Put both demo branches back to the start. The script asks you to confirm; type `y`:
   ```sh
   docs/hackathon/demo.sh reset
   ```
   Why: the practice run already solved the task on both branches. The reset removes those two
   commits, so the task is open again.
5. Open the GitHub repository in a second browser tab:
   https://github.com/ripunjay-kashyap/nasiko-effort-dataset/branches

## The demo, step by step

| # | You do | The audience sees | You say |
|---|---|---|---|
| 1 | Show the Evals tab | The "Which Claude Code settings should you use?" card and the Model and Effort columns | "Nasiko now records the model and effort of every Claude Code session. On our own tasks, Sonnet at low effort passed as often as Opus at high, for 51% less." |
| 2 | Switch to the terminal and run `docs/hackathon/demo.sh run` | Two coloured streams: cyan `[haiku·low]` and magenta `[opus·high]`. Each line is one step: read a file, edit it, run the tests, commit | "Same task, same commit. Cyan is Haiku at low effort, magenta is Opus at high. Both write a test first, see it fail, then fix it." |
| 3 | Wait about 30 seconds | Both lines say `finished`, then Nasiko's advice prints | "Both finished. Nasiko received both sessions and recalculated the advice." |
| 4 | Read the advice out loud | "claude-sonnet-5-5 · low is enough: about 51% cheaper … passed its tests as often", Haiku listed as "cheaper, but passed less often", and "Small sample". The cost figures shift a little because the two new sessions count | "It also says the sample is small. It does not overclaim." |
| 5 | Switch to the Evals tab and refresh (Cmd+R) | Two new rows at the top (Model `claude-haiku-5-5` / `claude-opus-5-5`, `low` / `high` badges); the card counts one more session for each | "The UI shows the same result." |
| 6 | Switch to the GitHub tab, open `demo-low` and `demo-high` | Two real commits, each co-authored by "Claude haiku (low effort)" or "Claude opus (high effort)" | "Real commits, real tests, written and pushed by Claude Code itself." |
| 7 | (Optional, recorded clip) The paste fix and "not run: provider limit" | — | "We also fixed two problems that made results wrong." |

## What can go wrong, and what to do

| Problem | Cause | What to do |
|---|---|---|
| A stream shows no lines for 20 seconds | Claude is slow or the network is slow | Keep talking about step 1. It usually continues. After 90 seconds, press Ctrl+C and play the recording |
| The advice does not count the new sessions | The hook sent them late | Run `docs/hackathon/demo.sh advice` again after 10 seconds |
| `finished` shows the old commit (`ad0b516`) | The session did not commit | Say "this one did not finish"; the advice still works from the earlier sessions |
| The page shows "Sign in" | The session expired | Sign in again (admin / changeme) |

## After each practice run

Run `docs/hackathon/demo.sh reset` and type `y`. Each run adds two real sessions to Nasiko, so the
counts in the advice go up by one per effort each time. That is expected.

## Record a fallback

Record one full run (steps 1 to 6) with the screen recorder. If the live run fails on stage, play
the recording.
