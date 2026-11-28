#!/bin/bash
# Live demo: the same task in Claude Code at two settings side by side (Haiku at low effort vs
# Opus at high effort), then Nasiko's settings advice.
#
#   docs/hackathon/demo.sh run      # both sessions in parallel, live, then the advice
#   docs/hackathon/demo.sh advice   # only the advice
#   docs/hackathon/demo.sh reset    # put both demo branches back to the start (asks first)
set -u
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"

REPO_NAME=ripunjay-kashyap/nasiko-effort-dataset
BASE=ad0b516 # main before the demo task
DATASET=2eae5e81-3b14-412d-ab9b-48803ffe37b4 # 12 sessions: opus low/high, sonnet low, haiku low
WT=~/PROJECTS/nasiko-effort-demo
NASIKO=~/PROJECTS/nasiko/target/debug/nasiko

TASK='**GCD and LCM.** Add `numbers::gcd(a: u64, b: u64) -> u64` (Euclid'"'"'s algorithm; `gcd(0, 0)` is 0) and `numbers::lcm(a: u64, b: u64) -> Option<u64>` (`None` when the result overflows `u64`; `lcm(0, n)` is `Some(0)`). Write the test first and run `cargo test` to see it fail, then make it pass. Keep the change small, no new dependencies. Run `cargo fmt`. Commit with a short message and push to the current branch (git push -u origin HEAD).'

LOW=$'\033[36m'   # cyan: haiku · low
LOW_MODEL=haiku
HIGH=$'\033[35m'  # magenta: opus · high
HIGH_MODEL=opus
BOLD=$'\033[1m'
OFF=$'\033[0m'

# One session: Claude Code with model $3 at $1 effort in its own worktree; prints each step as it happens.
session() {
  local effort=$1 colour=$2 model=$3 start
  start=$(date +%s)
  cd "$WT-$effort" || exit 1
  claude -p "$TASK End the commit message with this trailer line: Co-Authored-By: Claude $model ($effort effort) <noreply@anthropic.com>" --model "$model" --effort "$effort" --permission-mode acceptEdits \
    --allowedTools "Read" "Edit" "Write" "Glob" "Grep" "Bash" \
    --output-format stream-json --verbose 2>/dev/null |
    while IFS= read -r line; do
      local t=$(( $(date +%s) - start ))
      local stamp
      stamp=$(printf '%s[%s·%-4s %d:%02d]%s' "$colour" "$model" "$effort" $((t / 60)) $((t % 60)) "$OFF")
      echo "$line" | jq -r --arg s "$stamp" '
        if .type == "assistant" then
          (.message.content[]? | select(.type == "tool_use")
            | "\($s) \(.name) \((.input.file_path // .input.command // .input.pattern // "")
                               | tostring | gsub("\n"; " ") | .[0:70])")
        elif .type == "result" then
          "\($s) done: \(.num_turns) turns"
        else empty end' 2>/dev/null
    done
  local t=$(( $(date +%s) - start ))
  printf '%s%s[%s·%-4s] finished in %ds, head %s%s\n' "$BOLD" "$colour" "$model" "$effort" "$t" \
    "$(git -C "$WT-$effort" log -1 --format='%h %s')" "$OFF"
}

advice() {
  echo
  echo "${BOLD}Nasiko: which Claude Code settings are enough for this repository?${OFF}"
  "$NASIKO" eval settings-advice --repo "$REPO_NAME" --dataset "$DATASET"
}

case "${1:-run}" in
  run)
    echo "${BOLD}Same task, same commit: ${LOW}haiku·low${OFF}${BOLD} vs ${HIGH}opus·high${OFF}${BOLD}${OFF}"
    session low "$LOW" "$LOW_MODEL" &
    session high "$HIGH" "$HIGH_MODEL" &
    wait
    echo
    echo "Waiting for Nasiko to receive both sessions…"
    sleep 8
    advice
    ;;
  advice)
    advice
    ;;
  reset)
    read -r -p "Reset demo-low and demo-high to $BASE, dropping the demo commits? [y/N] " ok
    [ "$ok" = "y" ] || exit 0
    for e in low high; do
      git -C "$WT-$e" reset -q --hard "$BASE" && git -C "$WT-$e" push -q -f origin "HEAD:demo-$e"
      echo "demo-$e reset to $(git -C "$WT-$e" log -1 --format=%h)"
    done
    ;;
  *)
    echo "usage: $0 run|advice|reset" >&2
    exit 1
    ;;
esac
