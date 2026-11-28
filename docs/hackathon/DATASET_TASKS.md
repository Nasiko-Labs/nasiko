# Dataset sessions: `nasiko-effort-dataset`

Repo: https://github.com/ripunjay-kashyap/nasiko-effort-dataset (local: `~/PROJECTS/nasiko-effort-dataset`)

## How to run each session

1. `cd ~/PROJECTS/nasiko-effort-dataset && git pull`
2. Start a **new** Claude Code session there (`claude`), one per task.
3. Paste the task prompt below, as is.
4. When it is done: check `git log -1` shows one commit and `git push` went through. Exit.

Every prompt ends with the same rule, so each commit has a test that fails before the change and
passes after it (Nasiko needs that to make a verified task).

> Rule (already in each prompt): write the test first and run `cargo test` to see it fail, then
> make it pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a short
> message and push.

## Tasks

1. **Fix word_count.** `text::word_count` gives wrong counts for `"a  b"` (two spaces), tabs and
   newlines, and returns 1 for an empty string. Make it count words split on any whitespace, so
   `""` is 0 and `"a \t b\n"` is 2. Write the test first and run `cargo test` to see it fail, then
   make it pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a short
   message and push.

2. **truncate.** Add `text::truncate(s: &str, max_chars: usize) -> String`: returns `s` unchanged
   when it has at most `max_chars` characters, else the first `max_chars - 1` characters followed
   by `…`. Count characters, not bytes (`"héllo"` has 5). Write the test first and run
   `cargo test` to see it fail, then make it pass. Keep the change small, no new dependencies. Run
   `cargo fmt`. Commit with a short message and push.

3. **Roman numerals.** Add `numbers::to_roman(n: u32) -> Option<String>` for 1..=3999 (`None`
   otherwise), e.g. 1994 → `"MCMXCIV"`. Write the test first and run `cargo test` to see it fail,
   then make it pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a
   short message and push.

4. **Parse durations.** Add `numbers::parse_duration_secs(s: &str) -> Option<u64>` that reads
   strings like `"1h30m"`, `"45s"`, `"2h"`, `"1h2m3s"` into seconds. Units in order h, m, s, each
   at most once; anything else (empty, `"10"`, `"1x"`, `"5m1h"`) is `None`. Write the test first
   and run `cargo test` to see it fail, then make it pass. Keep the change small, no new
   dependencies. Run `cargo fmt`. Commit with a short message and push.

5. **Slugify accents.** `text::slugify("Café Déjà Vu")` should give `"cafe-deja-vu"`: fold the
   common Latin accented letters (à á â ä ã å, ç, è é ê ë, ì í î ï, ñ, ò ó ô ö õ, ù ú û ü, ý ÿ and
   upper-case forms) to plain ASCII before slugging. Write the test first and run `cargo test` to
   see it fail, then make it pass. Keep the change small, no new dependencies. Run `cargo fmt`.
   Commit with a short message and push.

6. **Median.** Add `numbers::median(xs: &[f64]) -> Option<f64>`: `None` when empty, the middle
   value for odd lengths, the mean of the two middle values for even lengths. Must not reorder the
   caller's slice. Write the test first and run `cargo test` to see it fail, then make it pass.
   Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a short message and
   push.

7. **Word wrap.** Add `text::wrap(s: &str, width: usize) -> Vec<String>`: greedy word wrap so no
   line is longer than `width` characters, except a single word longer than `width`, which gets a
   line of its own. Words are split on whitespace and joined with one space. Write the test first
   and run `cargo test` to see it fail, then make it pass. Keep the change small, no new
   dependencies. Run `cargo fmt`. Commit with a short message and push.

8. **Clamp with lo > hi.** `numbers::clamp(5, 10, 0)` currently returns 10. Make it treat the
   bounds as a range whichever order they come in, so `clamp(5, 10, 0)` is 5 and
   `clamp(-1, 10, 0)` is 0. Write the test first and run `cargo test` to see it fail, then make it
   pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a short message
   and push.

9. **Title case.** Add `text::title_case(s: &str) -> String`: upper-cases the first letter of each
   word and lower-cases the rest, but keeps `a`, `an`, `the`, `of`, `and`, `in`, `on` lower-case
   unless they are the first word. `"the lord OF the rings"` → `"The Lord of the Rings"`. Write the
   test first and run `cargo test` to see it fail, then make it pass. Keep the change small, no new
   dependencies. Run `cargo fmt`. Commit with a short message and push.

10. **Human-readable bytes.** Add `numbers::human_bytes(n: u64) -> String` using 1024 steps and one
    decimal place above bytes: `0` → `"0 B"`, `1023` → `"1023 B"`, `1536` → `"1.5 KiB"`,
    `1048576` → `"1.0 MiB"`, up to `TiB`. Write the test first and run `cargo test` to see it fail,
    then make it pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a
    short message and push.

## Effort sessions (step 3): same task, low vs high

Six sessions: tasks 3 (Roman numerals), 4 (Parse durations), 9 (Title case), each at `low` and at
`high` effort, each on its own branch that starts just before the original fix.

For each row:

```sh
cd ~/PROJECTS/nasiko-effort-dataset
git checkout <branch>
claude
```

Then in Claude Code: type `/effort <effort>` first, paste the task prompt from above, let it commit,
then make sure it pushes to the same branch (`git push -u origin <branch>`), and `/exit`.

| # | Branch | `/effort` | Task |
|---|---|---|---|
| 1 | `effort-low-roman` | low | 3. Roman numerals |
| 2 | `effort-high-roman` | high | 3. Roman numerals |
| 3 | `effort-low-duration` | low | 4. Parse durations |
| 4 | `effort-high-duration` | high | 4. Parse durations |
| 5 | `effort-low-titlecase` | low | 9. Title case |
| 6 | `effort-high-titlecase` | high | 9. Title case |
