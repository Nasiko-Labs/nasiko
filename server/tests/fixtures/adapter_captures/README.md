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
| Claude Code | `@agentclientprotocol/claude-agent-acp@0.115.1` | **on the recording machine**, not in an image (see `host_install`) | `write_new`, `write_over_existing`, `edit`, `edit_replace_all` (files offered, as Nasiko offers them); `builtin_write_new`, `builtin_edit`, `builtin_edit_replace_all` (no files offered). The adapter calls none of the offered methods, so both sets are the CLI's own `Write` and `Edit` |
| Codex | `@agentclientprotocol/codex-acp@2.13.0` with `@openai/codex@0.172.0` | the harness image `nasiko/harness-codex:0.1.0` (`image_id` in each file), amd64 | `apply_patch_{add,update,update_move,delete,multi_file}` |
| Claude Code, subagents | `@agentclientprotocol/claude-agent-acp@0.115.1` | the harness image `nasiko/harness-claude-code:0.1.0` (`image_id` in the file), amd64 | `subagents/foreground`, `subagents/background`, `subagents/background_disabled`, `subagents/background_cancel` |
| Codex, subagents | `@agentclientprotocol/codex-acp@2.13.0` with `@openai/codex@0.172.0` | the harness image `nasiko/harness-codex:0.1.0` (`image_id` in the file), amd64 | `subagents/spawn_agent` |
| Subagent transcripts | the Claude Code and Codex pins above | their harness images, amd64 | `claude-code/subagents/background_transcript`, `codex/subagents/spawn_agent_transcript` |
| Claude Code, steering | `@agentclientprotocol/claude-agent-acp@0.115.1` | the harness image `nasiko/harness-claude-code:0.1.0` (`image_id` in each file), amd64 | `steer/second_prompt_mid_turn`, `steer/steering_request_mid_turn`, `steer/cancel_then_prompt` |
| Codex, steering | `@agentclientprotocol/codex-acp@2.13.0` with `@openai/codex@0.172.0` | the harness image `nasiko/harness-codex:0.1.0` (`image_id` in each file), amd64 | `steer/second_prompt_mid_turn`, `steer/steering_request_mid_turn`, `steer/cancel_then_prompt` |
| OpenCode, steering | `opencode-ai@1.19.5` | the harness image `nasiko/harness-opencode:0.1.0` (`image_id` in the file), arm64 | `steer/second_prompt_mid_turn` |

Things a reader of these files should know:

- The OpenCode model id is `gpt-5-mock` for the `apply_patch` files and `m` for the others:
  OpenCode registers `apply_patch` instead of `edit` and `write` for a model id containing `gpt-`
  (`packages/opencode/src/tool/registry.ts`).
- Claude Code: the adapter starts the Claude Code CLI its dependency
  `@anthropic-ai/claude-agent-sdk@0.3.337` ships (CLI 2.1.337, the SDK's per-platform package, so
  it is installed with its optional dependencies). The harness image installs the same release as
  `@anthropic-ai/claude-code@2.1.337`. The run's user settings are the image's managed settings
  (`agents/harnesses/claude-code/managed-settings.json`): without them a session starts in Claude
  Code's own `auto` mode and sends no permission request for an edit.
- Codex: the adapter drives the image's `codex app-server` (Codex 0.172), in the mode a session
  starts in, Workspace access, which the image patches to run Codex with its own sandbox off and
  `untrusted` approvals (`agents/harnesses/codex/patch-modes.mjs`); its `config.toml` is the one the
  harness profile renders. Codex offers no native `apply_patch` tool to the scripted model slug `m`,
  so each patch was made the way any model's shell call makes one: `exec_command` running
  `apply_patch <<'EOF' ...`, which Codex recognizes as a patch. A patch's frames are a `tool_call`
  whose diffs name where each file ends up (a move's destination, Codex's own kind of each file in
  `_meta.kind`), a permission request with only the files it starts from as `locations` and no
  `rawInput`, and the completed update.
- `claude-code/subagents/foreground.json` has its own shape, so it lives apart from the one-call
  captures (`coding::args::capture_tests` reads only `<adapter>/*.json`): the client offered `subagents`, the turn's
  conversation launched a foreground `general-purpose` subagent with the Agent tool
  (`run_in_background: false`; Claude Code runs agents in the background by default), the subagent
  read `/etc/hostname`, asked to (approved once), and reported. `frames` holds every
  `session/update` and `session/request_permission` in the order written, each with the session it
  names (`root_session_id` is the turn's), the agent's command list left out, and `turn_end` where the
  prompt was answered. `coding::subagent_stream_tests` replays it.
- `claude-code/subagents/background*.json` and `codex/subagents/spawn_agent.json` record what an adapter
  sends after the prompt is answered, while a subagent still works. Same `frames` shape as
  `foreground.json` (an extra kind, `message`, holds any other request or notification that names a
  session or is the protocol's own `$/...`; none was sent in these runs). The client offered
  `subagents`, kept the connection open after the prompt's answer (`turn_end`), answered every
  permission request once through the `ask` gate, and read on until the subagent ended and the wire
  was quiet for 15 s. Beside `frames`:
  - `setup`: how the run was made, including `adapter_env`, what the adapter's container got in its
    environment.
  - `tool_schemas` (Claude Code): `Agent` and `Bash` as the turn's first request offered them, their
    parameters and `run_in_background` in full (`null`: not offered).
  - `model_requests`: every request the scripted model got, in order: whose conversation it was
    (`root`, `subagent`, or an `aside` that offers no tools, such as a title), the tools offered,
    the last tool result, the `<task-notification>` it carried (Claude Code), its answer, and
    `frames_before`, how many frames the adapter had written when it came (approximate: the request
    and the frames race).
  - `client_sent`: what the client wrote after the turn, placed the same way.
  
  The runs: `background`, the Agent tool with `run_in_background: true`; the subagent's model answers
  each request after 6 s, so the turn's reply ends first, then it reads `/etc/hostname`, runs
  `cat /etc/hostname` (the image's managed settings make Bash ask) and reports.
  `background_disabled`, the same with `CLAUDE_CODE_DISABLE_BACKGROUND_TASKS=1` in the adapter's
  environment. `background_cancel`, the same as `background`, the client sending `session/cancel` naming
  the subagent's session once the prompt was answered and the subagent's first model request was in
  flight (written to the adapter's stdin beside the client's own messages: `AcpConnection::cancel`
  sends only a running turn's own session). `spawn_agent`, Codex's `multi_agent_v1.spawn_agent`
  (offered by default in 0.172, `multi_agent` on), its agent running `touch /tmp/scout.txt` (which
  the image's rules make it ask about) and reporting. The scripted model's texts are fixed: the
  turn's conversation answers `FOLLOWUP: the scout has reported.` to a task notification whatever its
  status, and the subagent always reports `SCOUT-REPORT: ...`.
- `<adapter>/subagents/*_transcript.json` hold the file a harness keeps of a subagent's whole
  conversation, which `GET /api/sessions/{id}/subagents/{subagent_id}/transcript` reads from a
  session's sandbox (`server/src/sessions/transcript/`). Each run is the scenario of the same name
  without `_transcript`, with the harness's state folder mounted from the recording machine (Claude
  Code's `~/.claude`; Codex's `CODEX_HOME`, which is `~/.codex` in a session) so the file outlives the
  container. Fields: `root_session_id` (the turn's ACP session), `subagent_id` (the child session as
  the adapter's `subagent_update` named it), `path_in_home` (where the file was, under the harness's
  `HOME`), `store_files` (every file of the harness's transcript store, names only: the session's own
  transcript beside the subagent's), `transcript` (the file's lines, verbatim; `lines_left_out` says
  how many were over 4 KiB and left out: Claude Code's `attachment` and `api-request*` bookkeeping,
  Codex's `session_meta`).
- `<adapter>/steer/*.json` record what an adapter does with a message the client sends while a
  prompt's turn still runs. The client prompts `STEER-ONE: ...` as a turn; the scripted model
  answers each request of the turn's conversation after 4 s, reading three notes
  (`/tmp/steer/note{1,2,3}.txt`, mounted read-only from the recording machine, inside the session's
  directory so reading asks nothing) with one tool call per request, then a summary that says
  whether the request carried `STEER-TWO`. Once the turn's second model request (one tool result)
  had come and was not answered, the client wrote to the adapter's stdin beside its own messages
  (`AcpConnection::prompt` refuses a second prompt while one runs):
  - `second_prompt_mid_turn`: a second `session/prompt` (id `steer-2`) on the same session.
  - `steering_request_mid_turn`: the `_session/steering` request (id `steer-2`, no `_meta`) that the
    Claude Code and Codex adapters advertise in their `initialize` answer (`_meta.steering.supported`).
    OpenCode advertises none, so it has no such file.
  - `cancel_then_prompt`: `session/cancel` for the turn's session, then the second `session/prompt`,
    in one write.

  It read on until the first prompt and `steer-2` were answered and the wire was quiet for 10 s.
  Fields: `setup`; `initialize` (the adapter's `agentCapabilities` and top-level `_meta`);
  `root_session_id`; `frames` (as in the subagent files, but every answer the adapter wrote is kept
  whole as `response`: each prompt's, `steer-2`'s, any error); `model_requests` (each request the
  scripted model got: `conversation`, `tool_results`, `steer_texts` with where each `STEER-` text
  sits, `layout` (the conversation, one entry per message: role and the kinds of its parts, texts cut
  to 48 characters), `answer`, `answered` (`false`: the adapter dropped the request while the model
  thought), `asked_ms` and `answered_ms` from the run's first request, and `frames_before`);
  `client_sent`. What they show:
  - Claude Code, second prompt: the CLI folds it into the running turn at the next tool boundary, as
    a text after the tool result (`The user sent a new message while you were working: ...`). The
    adapter answers the first prompt `end_turn`, with zero usage, at that hand-off, before the work it
    asked for is done; the rest of the turn is `steer-2`'s, which is answered `end_turn` at the end.
  - Claude Code, `_session/steering`: answered `{"outcome": "injected"}` at once; the model request
    in flight is dropped and asked again with the text as a plain user text after the tool result;
    the first prompt is answered once, at the end, with all the usage.
  - Claude Code, cancel then prompt: the first prompt is answered `cancelled`; the second runs as a
    new turn whose conversation holds the first's history and `[Request interrupted by user]`.
  - Codex, second prompt: queued; the first prompt's turn runs to its end and is answered, then the
    second runs as its own turn. `_session/steering`: answered `{"outcome": "injected"}` at once
    (Codex's `turn/steer`); the request in flight is answered, but the tool call it answered never
    runs and is not kept: Codex asks the model again at once with the text as a new user message
    after the last tool output. Cancel then prompt: the request in flight is dropped, the first
    prompt is answered `cancelled`, and the second is a new turn that holds `<turn_aborted>`.
  - OpenCode, second prompt: its user message joins the session and the running loop takes it at its
    next step, as a plain user message; both prompts are answered `end_turn` together at the end.
  - None of the three sends a `user_message_chunk` for the second message; Claude Code marks the turn
    a message came from only in `usage_update` `_meta` (`_claude/origin`).
  - The scripted model names every message `msg_1`, so Claude Code merges the turn's assistant
    messages into one (`assistant: tool_use, tool_use` in a `layout`); a real model's would be apart.
- A skill load (`claude-code/skills/skill_call.json`, recorded 2026-12-11 in the harness image,
  `claude_image_skill_call`): with `asyncTasks` declared, as the server declares it, the scripted model
  loads the first bundled skill the CLI lists (`simplify`) with the `Skill` tool. The call is
  `tool_call` (`name: "Skill"`, title `Load skill`, kind `other`, `_meta.claudeCode.toolName`), then a
  `tool_call_update` naming the skill (`_meta.jetbrains.air.skill.name`, `rawInput.skill`, title
  `Load skill: simplify`), then `completed` with `rawOutput` `Launching skill: simplify`. No permission
  request.
- Background tasks (`*/async_tasks/`, recorded 2026-12-11 in the harness images,
  `claude_image_async_tasks` and `codex_async_tasks`): the client declares the AIR extension's
  `asyncTasks` capability at `initialize` (`_meta.jetbrains.air = {"version": 1, "capabilities":
  ["asyncTasks"]}`) beside `subagents`, and the adapters report the commands a turn leaves running
  as `async_task_spawned`, `async_task_progress` and `async_task_state_update` session updates (not
  in the ACP schema; our client logs them as undecodable and drops them). The turn leaves a command
  that ends on its own (`sleep 8|10; echo BUILD-OK`) and a quiet one (`sleep 600`) running and ends
  its reply; the recorder reads on, then stops the quiet one with `_session/async_task/stop`
  (`{sessionId, asyncTaskId}`, id `async-stop-1`, answered `{"stopped": true}`, kept as an `answer`
  frame). Same fields as the subagent files. What they show:
  - Claude Code (`background_shells`): Bash with `run_in_background: true`. Each shell is announced
    during the turn, right after its permission request (`taskType: "shell"`, `name` and
    `description` the call's description, `canStop`, `showInTranscript: false`, `toolCallId`; the
    `asyncTaskId` is the CLI's shell id), then a progress update carries its `outputFilePath` (under
    `/tmp/claude-<uid>/`, outside the workspace). The Bash call itself completes at once, its last
    `tool_call_update` marked `_meta.jetbrains.air.asyncTasks.backgrounded`. When the build ends
    (`state: "completed"`), the CLI starts a model turn of its own on the task notification; the
    adapter wraps it in a task of its own (`taskType: "turn"`, `name: "Claude is working"`,
    `description` the notification's summary, no `toolCallId`), whose text and `usage_update`
    (`_claude/origin` `task-notification`) come between its spawn and its `completed`. The stop is
    `state: "stopped"`, then the adapter's acknowledgement as transcript text (`> **Task stopped by
    user:** Quiet wait.`): the client declares no `notice` support. The CLI's `Monitor` tool was not
    offered, so no monitor was recorded. Declaring `asyncTasks` also adds
    `_meta.jetbrains.air.commandTitle` to the Bash call's first update.
  - Codex (`background_terminals`): `exec_command` with `yield_time_ms: 1000`. The calls stay
    `in_progress` through the turn; only after `turn_end` is each one marked `backgrounded` and
    announced (`taskType: "shell"`, `name` the command, `asyncTaskId` and `toolCallId` the call id; no
    description, no output file). The build's end comes with no turn running: its output in
    `_meta.terminal_output`, `state: "completed"`, then the call's own `completed` update with its
    `terminal_exit`. The stop is `state: "stopped"`, the answer, and the call's `failed` update
    (exit 137). Codex starts no turn on its own; its one later model request is a prompt-suggestion
    side request that writes nothing to the wire.
  - Codex with nothing declared (`background_terminals_undeclared`, recorded 2026-12-14,
    `codex_async_tasks_undeclared`; nothing to stop the quiet call with, so the recorder only read
    on for 60 s; each frame after the reply carries `ms_after_reply`, when the recorder first saw it,
    to the 250 ms it reads at): no `async_task_*` frames and no `backgrounded` updates. Both calls
    are still open at `turn_end`, each with only its `tool_call` (`in_progress`,
    `_meta.terminal_info`). The build's end comes with no turn running, as with `asyncTasks`: its
    output in `_meta.terminal_output`, then the call's own `completed` update with its
    `terminal_exit`. The quiet call gets nothing more; it is still `in_progress` when the run ends.
    The permission requests' `toolCall` also carries `kind` and `status: "pending"`, which it does
    not with `asyncTasks` declared.
- The model is a scripted server on the recording machine; no real model ran.
- Paths are `/tmp/...` inside the container (OpenCode, Codex) or `/tmp/capture-ws/...` on the
  machine (Claude Code). Ids (`toolCallId` is the script's, `sessionId`, `turn_id`) are random.

## Scrubbing

The recorder replaces what it knows names the machine and then refuses to write a file that
still holds a home path, a user name, a credential, a host name or a container name
(`FORBIDDEN` in `real_adapter_captures.rs`). Check a new set yourself before committing it:

    grep -rnE 'Users|home|nasiko\.com|(^|[^[:alnum:]])sk-|Bearer|host\.docker|apiKey|api_key|nasiko-capture-' \
        oss/server/tests/fixtures/adapter_captures

A key's prefix `sk-` counts only where a word starts: Claude Code's `<task-notification>` holds
`task-`, which is no key.

## Re-recording

From the repository root. Each command is also in the `provenance.rerecord` of its files. Recording
is on only when `NASIKO_RECORD_FIXTURES` is set; without it the tests run, check that each scenario
produced frames, and write nothing. The path is relative to `oss/server`, where cargo runs tests.

OpenCode (needs Docker and the harness image, `just build-harness-images`):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_OPENCODE_IMAGE=nasiko/harness-opencode:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 opencode_

Claude Code (needs node and a clean install of the pinned package, optional dependencies included):

    mkdir /path/to/claude && cd /path/to/claude && npm init -y \
      && npm install @agentclientprotocol/claude-agent-acp@0.115.1
    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_ACP_DIR=/path/to/claude \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 claude_code_

Claude Code's subagents (needs Docker and the harness image):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_IMAGE=nasiko/harness-claude-code:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 subagent_frames_from_claude_code_image

Claude Code's background subagents (needs Docker and the harness image; each test is one fixture,
`claude_image_background_subagent`, `claude_image_background_disabled`,
`claude_image_background_cancel`):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_IMAGE=nasiko/harness-claude-code:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 claude_image_background

Codex's subagent (`codex_spawn_agent_past_turn`), and the tools Codex offers its model
(`codex_offered_tools`, which prints them and writes nothing):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CODEX_IMAGE=nasiko/harness-codex:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 --exact codex_spawn_agent_past_turn

Subagent transcripts (needs Docker and both harness images):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 --exact claude_image_subagent_transcript \
      codex_spawn_agent_transcript

Codex (needs Docker and the harness image, `just build-harness-images`):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CODEX_IMAGE=nasiko/harness-codex:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 codex_patch_frames

Steering (needs Docker and the three harness images; each test is one fixture: `claude_image_steer_*`
and `codex_steer_*` for `second_prompt`, `steering_request` and `cancel_then_prompt`, and
`opencode_steer_second_prompt`):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_IMAGE=nasiko/harness-claude-code:0.1.0 \
    NASIKO_CODEX_IMAGE=nasiko/harness-codex:0.1.0 \
    NASIKO_OPENCODE_IMAGE=nasiko/harness-opencode:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 _steer_

Background tasks (needs Docker and both harness images):

    NASIKO_RECORD_FIXTURES=tests/fixtures/adapter_captures \
    NASIKO_CLAUDE_IMAGE=nasiko/harness-claude-code:0.1.0 \
    NASIKO_CODEX_IMAGE=nasiko/harness-codex:0.1.0 \
    cargo test -p nasiko-server --test real_adapter_captures \
      -- --ignored --test-threads=1 _async_tasks

A re-recording replaces the files, so review the diff: a changed shape is what these are for.
Record a new adapter version into the same files only after bumping the pin in
`oss/agents/harnesses/<harness>/Dockerfile`, and say so in the commit.

## Not recorded

- Claude Code's file scenarios in its harness image (none was built where those were recorded).
- MCP tool calls, a delete or move by Claude Code (it has no such tool: a shell `rm` or `mv` is
  an `execute` call), and a binary file.
- Claude Code's `NotebookEdit`: in CLI 2.1.337 it is a deferred tool, loaded through `ToolSearch`,
  so the scripted model cannot call it directly. (`builtin_notebook_edit` came from the earlier
  `@zed-industries/claude-code-acp@0.16.2` and was removed with it.)
- Any adapter version other than the three pins above. Newer adapter lines send different shapes.
- What `session/load` does to a live background subagent, and a child cancelled while its approval
  is open.
- Steering: a steer sent while a permission request is open (Claude Code's adapter then gives it
  priority `later`, not `now`), an ACP v2 connection (there Claude Code's adapter makes a prompt
  sent while another runs a steer, and both adapters send the steered message back as a user
  message; every recording here is ACP v1, as Nasiko speaks it), OpenCode's cancel then prompt, and
  a second message sent while the model's answer streams rather than while it thinks.
- OpenCode's subagents: its `task` tool runs the subagent inside the tool call unless
  `OPENCODE_EXPERIMENTAL_BACKGROUND_SUBAGENTS=true`, which the image does not set.
- Background tasks: Claude Code's `Monitor` (not offered by the CLI in the image), its workflow tasks,
  a shell a subagent leaves running, a stop of the `turn` task, the client declaring `notice`
  support, and what `session/load` does to a task still running. OpenCode has no such tasks: its
  model backgrounds a command with `&`, which nothing reports.
