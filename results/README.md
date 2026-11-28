# Python replay evals on real data: run of 2026-11-28

Two NVIDIA models replayed on real Python tasks built from two public repositories' commit
history, end to end through Nasiko's pipeline (harvest → gate → rewrite → screen → replay →
grade), every model call through the Nasiko LLM router.

**Tasks come from commit history, not coding sessions** (`nasiko eval local harvest-commits`):
each task's request is the commit's message, rewritten into an issue by a model. There is no
original session, so no original cost and no "saving vs original".

Files: `report.md` and `report.json` are `nasiko eval local report <run> --format md|json`.

## Result

| Model | Resolved (95% range) | Notes |
|---|---|---|
| nvidia-strong: `nvidia/nemotron-3-ultra-550b-a55b` | **3 / 8 = 38%** (12%–75%) | 3 of 8 attempts stopped by the provider's rate limit (HTTP 429), counted as failures (`agent_crashed`) |
| nvidia-weak: `nvidia/nemotron-3.5-lightning-30b-a3b` | **4 / 7 = 57%** (14%–86%) | 1 of 8 attempts lost to a local Docker grading error, not graded |

- nvidia-weak resolved **every task nvidia-strong resolved** (match 100%).
- **Cost: $0.00 for both** (NVIDIA free tier, priced at $0 in the router). Cost per task is
  therefore not a meaningful comparison in this run.
- **Conclusion:** on these 8 real tasks the small model was good enough; with n = 8 the ranges
  overlap widely, so this is a demonstration of the pipeline, not a verdict on the models.

## How the dataset was built (drops at each stage)

| Stage | In | Out | Dropped, and why |
|---|---|---|---|
| Harvest (`--since 2019-01-01`) | 954 commits (tomlkit 495, boltons 459) | 327 candidates (185 + 142) | 497 `no_tests`, 37 `no_fix` (only tests/docs), 93 `not_eligible` (merges, root, > 40 files) |
| Gate (3 runs per set-up, no network) | 20 newest (10 per repo) | 18 reproducible | 2 `NoFailToPass`; 0 flaky tests; 0 `gold_does_not_build` |
| Rewrite (nvidia-strong) | 17 | 9 | 8 rejected: the commit message names the change but not the problem (mostly boltons); 1 more task was set aside after an empty request from a bug found and fixed during the run |
| Screen (nvidia-strong) | 9 | **8 verified** | 1 rejected: test validity score 3 (tests might reject a correct fix) |
| Replay + grade | 8 tasks × 2 models | 16 attempts, 15 graded | see Result |

## Caveats, stated plainly

- **Small sample** (8 tasks, 1 attempt each): the 95% ranges are wide and overlap.
- **The rewriter and the reviewer were nvidia-strong**, one of the tested models; the report marks
  its score as optimistic.
- **Rate limits:** the free tier returned 429 to nvidia-strong on 3 attempts (4 attempts ran in
  parallel on one key). The pipeline files these as `agent_crashed`; they are not model failures.
- **Selection:** the 20 gated tasks are the newest 10 per repository; the 12 + 6 taken forward are
  the newest reproducible ones.
- The 8 tasks are 2 from boltons and 6 from tomlkit (boltons commit messages were mostly too
  terse for the rewriter).

## Pipeline bugs found by this run (each fixed with a regression test)

1. Windows: gate/grade mounts used `\\?\C:\…` paths that `docker run -v` rejects.
2. Windows: `git archive` applied `core.autocrlf`, so task images had CRLF files and no patch
   applied.
3. Commit subjects shaped like trailers (`fileutils: keep …`) were stripped, leaving empty
   requests.

Follow-ups found but not fixed yet: classify a provider 429 as an infrastructure error rather
than `agent_crashed`; a grading container name built from a long Windows path made one attempt
fail with a Docker error.
