# Adapter captures

The frames a real coding-agent adapter sends when it changes a file, recorded from the adapter,
kept as plain data. A hermetic test can feed them to the card renderer
(`coding::args::render_args`) without Docker, a network or a model, and fail when an adapter's
shape stops parsing. Nothing here is typed by hand.

Each file is one scenario, `<adapter>/<scenario>.json`:

| Field | What it holds |
|---|---|
| `provenance` | adapter, pinned package, what it reported at `initialize` (`agent_info`), where it ran (`image` and `image_id`, or `host_install`), date, recorder and the command that re-records it |
| `scenario`, `tool_call_id` | the scenario, and the id of the one tool call the rest is about (the model's setup calls are not recorded) |
| `wire_order` | the order the adapter wrote this call's frames in: `update` or `permission_request` |
| `session_updates` | each `session/update` payload (`params.update`) about the call, verbatim, in order |
| `permission_requests` | each `session/request_permission` (`params`) about the call, verbatim |

The frames are the adapter's own stdout, read through a `tee` before anything parses it, not
Nasiko's re-serialization of its parsed types. Every permission request was approved once, through
Nasiko's `ask` gate, so each call ran to the end and its completed update is in the file.

## What was recorded, and where it ran

| Adapter | Package | Ran | Scenarios |
|---|---|---|---|
| OpenCode | `opencode-ai@1.19.5` | the harness image `nasiko/harness-opencode:0.1.0` (`image_id` in each file), amd64 | `write_new`, `write_over_existing`, `edit`, `edit_replace_all`, `apply_patch_{add,update,update_move,delete,multi_file}` |
| Claude Code | `@zed-industries/claude-code-acp@0.16.2` | **on the recording machine**, not in an image (see `host_install`) | `write_new`, `write_over_existing`, `edit`, `edit_replace_all` (files offered, as Nasiko offers them: the adapter's `mcp__acp__Write` and `mcp__acp__Edit`); `builtin_write_new`, `builtin_edit`, `builtin_edit_replace_all`, `builtin_notebook_edit` (no files offered: the CLI's own tools) |
| Codex | `@zed-industries/codex-acp@0.16.0` | **on the recording machine**, not in an image (see `host_install`) | `apply_patch_{add,update,update_move,delete,multi_file}` |

Things a reader of these files should know:

- The OpenCode model id is `gpt-5-mock` for the `apply_patch` files and `m` for the others:
  OpenCode registers `apply_patch` instead of `edit` and `write` for a model id containing `gpt-`
  (`packages/opencode/src/tool/registry.ts`).
- Claude Code: the adapter starts the Claude Code CLI bundled with its dependency
  `@anthropic-ai/claude-agent-sdk@0.2.44` (CLI 2.1.44). The harness image also installs
  `@anthropic-ai/claude-code@2.1.312`, which the adapter does not use unless
  `CLAUDE_CODE_EXECUTABLE` names it, and nothing in this repository sets that.
- Codex: the adapter binary embeds Codex's core, so no `@openai/codex` is involved. Codex offers no
  native `apply_patch` tool to the scripted model slug `m`, so each patch was made the way any
  model's shell call makes one: `exec_command` running `apply_patch <<'EOF' ...`, which Codex
  recognizes as a patch. Recorded with `approval_policy = untrusted` (Nasiko's ask posture) and
  `sandbox_mode = danger-full-access` (Nasiko's is `workspace-write`).
- The model is a scripted server on the recording machine; no real model ran.
- Paths are `/tmp/...` inside the container (OpenCode) or `/tmp/capture-ws/...` on the machine
  (Claude Code, Codex). Ids (`toolCallId` is the script's, `sessionId`, `turn_id`) are random.

## Scrubbing

The recorder replaces what it knows names the machine and then refuses to write a file that
still holds a home path, a user name, a credential, a host name or a container name
(`FORBIDDEN` in `real_adapter_captures.rs`). Check a new set yourself before committing it:

    grep -rnE 'Users|home|nasiko\.com|sk-|Bearer|host\.docker|apiKey|api_key|nasiko-capture-' \
        oss/server/tests/fixtures/adapter_captures

## Re-recording

From the repository root. Each command is also in the `provenance.rerecord` of its files. Recording
is on only when `NASIKO_RECORD_FIXTURES` is set; without it the tests run, check that each scenario
produced frames, and write nothing. The path is relative to `oss/server`, where cargo runs tests.

OpenCode (needs Docker and the harness image, `just build-harness-images`):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_OPENCODE_IMAGE=nasiko/harness-opencode:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 opencode_

Claude Code (needs node and a clean install of the pinned package):

    mkdir /path/to/claude && cd /path/to/claude && npm init -y \
      && npm install --omit=optional @zed-industries/claude-code-acp@0.16.2
    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_ACP_DIR=/path/to/claude \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 claude_code_

Codex (needs node and a clean install of the pinned package):

    mkdir /path/to/codex && cd /path/to/codex && npm init -y \
      && npm install @zed-industries/codex-acp@0.16.0
    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CODEX_ACP_DIR=/path/to/codex \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 codex_patch_frames

A re-recording replaces the files, so review the diff: a changed shape is what these are for.
Record a new adapter version into the same files only after bumping the pin in
`oss/agents/harnesses/<harness>/Dockerfile`, and say so in the commit.

## Not recorded

- Claude Code and Codex in their harness images (none was built where this was recorded).
- MCP tool calls, a delete or move by Claude Code (it has no such tool: a shell `rm` or `mv` is
  an `execute` call), and a binary file.
- Any adapter version other than the three pins above. Newer adapter lines send different shapes.
