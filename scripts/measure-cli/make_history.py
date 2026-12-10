#!/usr/bin/env python3
"""Writes a synthetic Claude Code session history for measuring the CLI's import
(oss/scripts/measure-cli.sh).

Usage: make_history.py <home> <sessions> <turns-per-session>

Writes <home>/.claude/projects/<project>/<session>.jsonl in the transcript format Claude Code
writes and the CLI reads (oss/cli/src/commands/integration/agents/claude.rs): each turn is a user
prompt, an assistant tool call with its result, and an assistant answer, every assistant line
carrying a model and token usage. Sessions are spread over the last 60 days, ten to a project.
The content is deterministic, so two runs measure the same input.
"""

import json
import os
import random
import sys
import time
import uuid
from datetime import datetime, timedelta, timezone

PROMPT = "Please look at the failing test in the parser module and fix the edge case with empty input. " * 3
ANSWER = (
    "I found the problem: the parser returned early on an empty buffer without resetting its state, so the "
    "next call saw stale tokens. I changed it to reset first and added a test for the empty case. "
) * 4
TOOL_OUTPUT = "test result: ok. 42 passed; 0 failed; 0 ignored\n" * 20


def stamp(t):
    return t.strftime("%Y-%m-%dT%H:%M:%S.%f")[:-3] + "Z"


def session_lines(rng, session_id, start, turns):
    t = start
    parent = None
    for n in range(turns):
        user_id, call_id, result_id, answer_id = (str(uuid.UUID(int=rng.getrandbits(128))) for _ in range(4))
        tool_use_id = f"toolu_{rng.getrandbits(64):016x}"
        yield {"type": "user", "uuid": user_id, "parentUuid": parent, "sessionId": session_id,
               "timestamp": stamp(t), "message": {"role": "user", "content": f"{PROMPT} (turn {n})"}}
        t += timedelta(seconds=rng.randint(2, 6))
        usage = {"input_tokens": rng.randint(800, 4000), "output_tokens": rng.randint(50, 400),
                 "cache_read_input_tokens": rng.randint(0, 20000), "cache_creation_input_tokens": rng.randint(0, 2000)}
        yield {"type": "assistant", "uuid": call_id, "parentUuid": user_id, "sessionId": session_id,
               "timestamp": stamp(t), "requestId": f"req_{rng.getrandbits(64):016x}",
               "message": {"id": f"msg_{rng.getrandbits(64):016x}", "model": "claude-sonnet-4-5", "role": "assistant",
                           "content": [{"type": "tool_use", "id": tool_use_id, "name": "Bash",
                                        "input": {"command": "cargo test -p parser"}}],
                           "stop_reason": "tool_use", "usage": usage}}
        t += timedelta(seconds=rng.randint(5, 40))
        yield {"type": "user", "uuid": result_id, "parentUuid": call_id, "sessionId": session_id,
               "timestamp": stamp(t), "message": {"role": "user", "content": [
                   {"type": "tool_result", "tool_use_id": tool_use_id, "content": TOOL_OUTPUT}]}}
        t += timedelta(seconds=rng.randint(2, 6))
        usage = {"input_tokens": rng.randint(800, 4000), "output_tokens": rng.randint(100, 800),
                 "cache_read_input_tokens": rng.randint(0, 20000), "cache_creation_input_tokens": 0}
        yield {"type": "assistant", "uuid": answer_id, "parentUuid": result_id, "sessionId": session_id,
               "timestamp": stamp(t), "requestId": f"req_{rng.getrandbits(64):016x}",
               "message": {"id": f"msg_{rng.getrandbits(64):016x}", "model": "claude-sonnet-4-5", "role": "assistant",
                           "content": [{"type": "text", "text": ANSWER}], "stop_reason": "end_turn", "usage": usage}}
        parent = answer_id
        t += timedelta(minutes=rng.randint(1, 15))


def main():
    home, sessions, turns = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
    rng = random.Random(1835)
    now = datetime.now(timezone.utc)
    total_bytes = 0
    for s in range(sessions):
        project = os.path.join(home, ".claude", "projects", f"-Users-dev-work-project-{s // 10:03d}")
        os.makedirs(project, exist_ok=True)
        session_id = str(uuid.UUID(int=rng.getrandbits(128)))
        start = now - timedelta(days=60 * (sessions - s) / sessions, hours=rng.randint(0, 6))
        path = os.path.join(project, f"{session_id}.jsonl")
        with open(path, "w") as f:
            for line in session_lines(rng, session_id, start, turns):
                f.write(json.dumps(line) + "\n")
        last = start.timestamp() + turns * 600
        os.utime(path, (min(last, time.time()), min(last, time.time())))
        total_bytes += os.path.getsize(path)
    print(json.dumps({"sessions": sessions, "turns": sessions * turns, "bytes": total_bytes}))


if __name__ == "__main__":
    main()
