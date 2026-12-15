# Harness requests

One request body per harness, wire format and way of choosing the model, as the harness CLI
sent it. `harness_requests_today_are_admitted` (`src/granted/fields.rs`) replays each through the
granted-key field lists, so a harness that starts sending a field the lists do not know is found
here and not by a user's 400.

| File | Harness | Route | Run |
| --- | --- | --- | --- |
| `claude_code_messages_default_model.json` | Claude Code 2.1.347 | `POST /v1/messages?beta=true` | `claude -p "say hi"` |
| `claude_code_messages_pinned_model.json` | Claude Code 2.1.347 | `POST /v1/messages?beta=true` | the same with `ANTHROPIC_MODEL=claude-sonnet-4-5` and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`, as `server/src/sessions/profile.rs` sets for a session |
| `codex_responses_default_model.json` | Codex 0.164.0 | `POST /v1/responses` | `codex exec "say hi"`, no model named |
| `codex_responses_pinned_model.json` | Codex 0.164.0 | `POST /v1/responses` | `codex exec -m gpt-5 "say hi"` |

Codex runs with the provider block `server/src/sessions/profile.rs` writes (`wire_api = "responses"`).

Not captured:

- **OpenCode.** Its fixture is owed: it was not installed where these were captured.
- **`count_tokens`.** Claude Code's `-p` run sent none, and Codex has no such route.
- **The harness versions the images pin** (`agents/harnesses/*/Dockerfile`: Claude Code 2.1.312,
  Codex 0.165.0). The installed versions above were captured; re-capture when an image is bumped.
- **Later turns.** Each file is a first turn. A turn that has tool calls, tool results or
  earlier thinking in its history carries more item and block kinds.

## How they were captured

Each CLI ran with an empty throwaway home (`HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`), a dummy key
(`sk-ant-dummy-capture`, `sk-dummy-capture`) and its base URL on a listener on `127.0.0.1` that wrote
the request path and JSON body of each POST and answered `400`, so nothing reached a provider and no
header was kept.

## What was changed

Field names, nesting, types and every short value are as sent. Ids (session, turn, installation, device),
the working directory and the time zone are replaced with neutral values. The harnesses' own prose is
not ours to publish, so every `description` and `definition` string (tool and parameter descriptions)
is replaced with `<description>` or `<definition>`, and every `text` string but the prompt we sent
(`say hi`), such as system prompts and instructions, with `<text>`. The lists look at field names and
kinds, never at those texts.
