# Harness Sessions

How to run coding harnesses (Claude Code, Codex, OpenCode) as per-user sessions on Nasiko, and
what the platform does with them. This guide covers harness agents only; framework agents that
are parked when idle are described in [Parked agents](AGENT_LIFECYCLE.md#parked-agents).

## 1. What a harness session is

A coding harness is a platform-built image that runs a coding agent and speaks ACP (the Agent
Client Protocol) through a small shim, `harness-shim`, which exposes the harness's stdio as a
WebSocket. Users pick a harness from the catalog (`harness_catalog`, listed by
`GET /api/harnesses`); three ship in it: `opencode`, `claude-code` and `codex`.
A session is one conversation between one user and one harness: it is unique by A2A `contextId`,
which is the session id, and belongs to the user who opened it. Opening a session starts its
sandbox, and the sandbox is suspended when the session goes idle; the next turn resumes it. The
workspace under `/workspace` persists across suspends, so files the harness wrote are still there
on the next turn.

Each user's sessions of one harness run as that user's own **harness agent**: an agent of kind
`harness` named `harness-<harness id>`, owned by the user, never public and never shared, which the
platform creates when the user opens their first session of that harness (`POST /api/sessions`),
whatever the sandbox provider. Only opening a session creates it; a turn never does. Because that
agent is the user's, a session's model calls use the user's own LLM settings and keys (a config
attached to their harness agent, else their default config), its tool calls use the connectors the
user connected and the tool rules set on their harness agent, its approvals follow the agent's
`hitl_enabled` (section 3), and its sandbox time is counted as theirs. An edition that limits how
many agents a user may have counts the harness agent as one of them, and may refuse opening the
first session of a harness for that reason.

A harness agent belongs to one user and is never shared. Making one public, granting it to a user
or a group, or giving it to another owner is refused with `409` and the code
`agent_not_shareable`, and a grant that exists anyway gives nobody access: someone else's harness
agent is not shown in agent listings, routing or the A2A registry. A harness agent is private, and
making it private (again) is always allowed.

Only its owner talks to a harness agent, superusers included. A superuser sees other users' spend,
never their conversations: they can list another user's sessions with their state
(`GET /api/sessions?user_id=`, without the repository) and see their token usage and sandbox minutes,
but cannot read a session's transcript, trace or approval prompts, open a session on someone else's
harness agent, resume, suspend or delete one of theirs, or answer its approval prompts. A message or a
session route is answered `404`, as for a session that does not exist, and an approval prompt `403`.
`POST /api/agents/{id}/grants/agents` is not a share and is not refused: it lists the agents the
harness agent may itself call.

### Turning sessions on

Coding sessions are off by default. `HARNESS_SESSIONS_ENABLED=true` turns them on; any other value,
or none, leaves them off. The server reads it once at startup, so changing it takes a restart.

- **Off.** `GET /api/harnesses` returns an empty list, and `POST /api/sessions` is refused with
  `403` and code `harness_sessions_disabled`. A turn sent to a harness agent is refused the same
  way, as a JSON-RPC error (`-32610`) carrying that body. Sessions opened earlier stay readable, and
  can be suspended or deleted, but run no turns.
- **On.** Sessions also need `AGENT_JWT_SECRET` (section 7) and a sandbox provider that can run
  session sandboxes (`server/src/sessions/readiness.rs`). Until both hold, `GET /api/harnesses`
  returns an empty list, `POST /api/sessions` answers `503` `harness_not_ready`, and the server logs
  why at startup: an error for a missing secret, a warning for an unavailable provider.

### Servers that had platform harness agents

Earlier servers had one platform-owned agent per harness, named after it (`opencode`,
`claude-code`, `codex`), that sessions were bound to. Migration
`migrations/0114_retire_platform_harness_agents.sql` gives each user with a live session on one
their own harness agent, moves those sessions to it with their conversation, and deletes the
platform agents. The moved sessions' sandbox tokens are revoked; the next turn mints one naming the
user's agent. Where the provider kept a session's files under the platform agent's folder (the pod
provider), they are not carried over. A session whose user already has an unrelated agent named
`harness-<harness id>` stays on the deleted platform agent, and its turns find no agent.

## 2. Lifecycle

A session's `runtime_state` moves through these states:

| State | Meaning |
|-------|---------|
| `parked` | No turn is running and the platform believes no sandbox is live. A new session's row is created here, and opening it moves it to `starting` at once. |
| `starting` | A turn, or the start of a newly opened session, holds the session and is acquiring or resuming its sandbox. |
| `running` | A turn is driving the sandbox, or the last turn ended and the sandbox is still up awaiting the idle rule. |
| `stopping` | A suspend has claimed the session and is stopping the sandbox. |

The normal cycle is `parked → starting → running → stopping → parked`.

What survives a suspend depends on the provider. On the Docker provider, suspend is `docker stop`,
not `pause`, so a suspended sandbox holds no RAM: chatting again starts the same container, and
what survives is the files in `/workspace` and the ACP session id, which the next turn uses to
restore the harness's conversation. Running processes and anything held in memory are lost. Every
provider keeps files only: a backgrounded job or subagent does not survive a suspend. Background
processes count toward the session's CPU and stop with the session, even one that detached from its
shell or daemonized itself: the shim adopts them, and stops every process left in its tree when it
exits. So a background process doing work keeps the session up, while an idle one (a dev server
nobody calls) does not, and the suspend stops it. A provider
that runs several sessions in one pod delivers each session's settings after the sandbox is
attached (see section 8).

### Opening a session starts its sandbox

`POST /api/sessions` creates the user's harness agent if they have none, creates the session's row,
and then starts the session's sandbox (`server/src/sessions/start.rs`). The start takes the
session's turn lease (its `active_turn_id` reads `start:<id>`), marks the row `starting`, and in the
background takes the steps a turn takes before it attaches: the sandbox token, the env, and
`acquire`. It then marks the row `running` and gives up the lease without recording a turn. Under
the Docker provider that is the session's container; a provider that runs sandboxes in pods starts
the session's pod, or the user's harness agent and the session's process in it (section 8). The
`201` answers the row as the start left it, `starting` or `running`.

A first message that arrives while the start runs waits for it, up to `AGENT_CALL_TIMEOUT_SECS`,
instead of being refused as busy; its stream says so at once ([a turn that waits for its
sandbox](#a-turn-that-waits-for-its-sandbox)). A start that fails before the sandbox is up is logged and leaves
the session `parked`; the first message then starts the sandbox, as any turn on a parked session
does. A started sandbox nobody uses is suspended by the idle reaper like any other, its idle time
counted from when the session was opened (section 6).

A sandbox's shim answers before the harness behind it does, and a harness's first answer after its
container starts can be slow (a cold runtime, or an `amd64` image emulated on an `arm64` host). So a
turn waits for the harness's ACP `initialize`, and then `session/new` or `session/load`, for the
agent startup budget (`AGENT_STARTUP_BUDGET_SECS`, default 120, held under `AGENT_CALL_TIMEOUT_SECS`),
never less than the ACP client's own 30 s and 60 s (`server/src/sessions/turn.rs` `startup_timeouts`).

### Where a session's files live

A session's files live in two places: the durable workspace, and a scratch area on the local disk
of the machine that runs the sandbox.

| What | Where | Kept |
|------|-------|------|
| The repository, `HOME` (the harness's own configuration and conversation state), and everything else in the working tree, a project's own `node_modules`, `.venv` or `vendor` included | The workspace, `/workspace` | Across suspends |
| Package caches and build output | The scratch area, `/scratch/<sandbox key>/` (`s-<uuid>`, one directory per session, so sessions sharing a pod never mix) | While the sandbox's container or pod exists; then gone, and rebuilt by the next install or build |

The workspace can be a network filesystem, where every file operation is a round trip and the I/O
capacity is shared by every sandbox in the cluster. Installs and builds create and read thousands of
small files, so the server points those tools at the scratch area through the sandbox env, the same in
both shim modes:

| Variable | Folder under `/scratch/<sandbox key>/` |
|----------|----------------------------------------|
| `XDG_CACHE_HOME` | `cache`: the harness's own downloads (OpenCode's provider packages), and every tool that follows the XDG spec |
| `npm_config_cache` | `npm` |
| `YARN_CACHE_FOLDER` | `yarn` |
| `PIP_CACHE_DIR` | `pip` |
| `UV_CACHE_DIR` | `uv` |
| `CARGO_TARGET_DIR` | `cargo-target`: a Rust build's output lands here, not in the repository's `target/`, so a built binary is `$CARGO_TARGET_DIR/debug/<bin>`, not `./target/debug/<bin>` |
| `GOCACHE` | `go-build` |
| `GOMODCACHE` | `go-mod` |

`UV_LINK_MODE=copy` is set as well: uv hard-links packages from its cache into a project's `.venv`,
which cannot cross from the scratch area to the workspace. `HARNESS_SESSION_SCRATCH` names the
session's directory itself, `/scratch/<sandbox key>`, always the session's own whatever the profile
sets: the shim lets the agent's file reads, writes and command folders reach it by absolute path, as
well as the workspace (a relative path is always the workspace's), so a write the permission gate
counts as the session's own is never refused by the shim.

A variable the session's profile sets keeps the profile's value. An `env`-mode sandbox created before
the scratch area existed keeps the env it was created with, and so its caches in `HOME`, until it is
created again.

How long the scratch area lasts depends on the provider (Docker is the only one this edition ships;
the pod and harness-agent providers below come with other distributions). On Docker it is a volume
of the sandbox's own: a suspend keeps it, a release removes it, and Docker does not cap its size. A
provider that deletes the sandbox's pod on suspend loses it on every suspend. On a user's own harness
agent it lasts while the agent's pod runs, which is until the agent is parked: a suspend keeps it,
and a release removes the session's directory. Providers that run sandboxes in pods give each
session a configured size of scratch (a pod that holds several sessions gets it once per session
they may hold, and they share the total), cap the pod's whole local disk use at that size, and evict
a pod that goes over it.

A turn that arrives while a suspend is in progress waits for it to settle, up to 15 seconds
(`SUSPEND_WAIT`), and then resumes the sandbox. If the suspend is still running after that, the
turn is refused and the client should retry after a moment: its stream, open since it began to
wait, ends with an `error` event `session_busy` ([a turn that waits for its
sandbox](#a-turn-that-waits-for-its-sandbox)).

## 3. Talking to a harness

There are two entry points, both A2A JSON-RPC (see [A2A_PROTOCOL.md](A2A_PROTOCOL.md)):

| Entry point | Notes |
|-------------|-------|
| `POST /api/agents/{id}` | The agent proxy. `{id}` is the UUID of the caller's own harness agent (a session's `agent_id`). |
| `POST /api/orchestrator/a2a` | Dispatch. Set the `agent_id` metadata to the same UUID, or to the name `harness-<harness id>`: every user's harness agent of one harness has that name, and by name the caller reaches only their own. |

Messages go to the caller's own harness agent; someone else's is not reachable, by a superuser either. The harness agent
exists once the user has opened a session of that harness (section 1).

The `contextId` of a `message/send` or `message/stream` is the session id:

- A message with a `contextId` that does not exist yet opens a session for the caller on that
  harness agent. A message with no `contextId` also opens a new session. The message's turn starts
  the sandbox.
- A `contextId` that belongs to another user is answered `404`, the same as one that does not
  exist, so session ids cannot be probed.
- A message while the session already has a turn running is `409`. Wait for the turn to end. A
  message that arrives while the sandbox of a just-opened session is starting waits for the start
  instead.

The response is an SSE stream. While the harness works, it carries `working` status updates
tagged with `metadata.kind` set to `message`, `thought`, `plan`, `tool`, `approval`, `mode`, `changes`,
`warning` or `error` (and, for one more release, the older `tool_call`, which carries a call's identity and
status only). A `tool` event describes a call: its name, title, kind and status, the files it touches, what
it will do, its risk, the MCP tool it goes to and who decided it could run, with secrets masked and long
values cut. A client that does not know a kind ignores it, and one that does need not wait for an approval
to show a call: the events exist for every call. A thought carries its text, and a `mode` update carries one
of the [mode events](#session-modes). Reply text arrives in further `working` updates, and the stream ends
with a terminal `completed` update that carries the full reply. A turn that has to wait for its sandbox
opens with one more kind, `sandbox` (below).

When the turn ends, its reply is saved to the session's history (an `assistant` message, read with
`GET /api/chat/sessions/{id}/messages`), so a reload still shows it; a turn with no reply text saves none.
The saved reply also carries the turn's tool calls under `metadata.coding_agent`, the shape recorded
coding-agent chats use: `capture_policy` `metadata_only` and a `tool_calls` list, each call with its id,
name (masked as a `tool` event's title is), kind, status and timings, and no arguments, output or error
(`server/src/coding/turn.rs`).

### A turn that waits for its sandbox

A turn whose session's sandbox is not running (suspended, never started, still being started by the
open, or being suspended), or whose harness must restart on a new [posture](#session-modes), can wait
from seconds to minutes before the harness sees the message. The response does not wait with it: once
the turn knows it must wait, the stream opens with a `working` update tagged `metadata.kind =
"sandbox"`, data `{"event": "starting"}`, and the turn's own frames follow once the sandbox is up. A
client shows it ("Starting Codex…") and clears it on the next frame. A turn on a running sandbox sends
none.

From then on a turn that cannot run ends that stream rather than answering with an HTTP status: an
`error` event, then the terminal `failed` update with the same text. Its `code`:

| `code` | Why | `retryable` |
|--------|-----|-------------|
| `session_limit` | The user's harness agent runs as many sessions as it may and none could be suspended to make room (section 4) | `true` |
| `session_busy` | A suspend took the session, or the session was not free in time (a suspend or the open's start still running) | `true` |
| `not_configured` | The harness cannot run as configured; the text says why | `false` |
| `start_failed` | Anything else; the text names no detail, which stays in the server's log | `true` |

What is decided before the turn waits keeps its HTTP answer, as on a running sandbox: another turn
holding the session is `409` (JSON-RPC `-32608` on dispatch), and so is a suspend that takes the
session between the turn's lease and its first write. The turn runs in the background from the start,
so a client that leaves while the sandbox starts does not stop it (`server/src/sessions/turn.rs`,
`TurnOutlet`).

Approvals are the user's choice, set on their harness agent: its `hitl_enabled`, read on every
turn. It is off when the agent is created, and then every tool call the harness asks permission for
is approved, unless the session's [mode](#session-modes) holds it to less. The owner turns it on with
`PUT /api/agents/{id}` and `{"hitl_enabled": true}`; it then applies to every session of that harness.
Codex always runs with its session mode's own approval policy and sandbox (`on-request` below
`auto`, `ask` at most while HITL is on; see [session modes](#session-modes)). With HITL on, or with
a session mode below `auto`, OpenCode runs with its `edit`, `bash`, `webfetch` and `websearch` permissions set to `ask`, and Claude
Code asks by default; each permission prompt surfaces as a human-in-the-loop approval in the same
way it does for other coding agents on the platform. (On an `env`-mode sandbox the harness's own
ask-before-acting settings change only when the sandbox is created again; section 9.) An approval lives only as long as the turn that asked it. While the turn waits on it the turn is
live, which keeps the session from being suspended, for at most `AGENT_CALL_TIMEOUT_SECS`. When the
turn ends (it completes, reaches `AGENT_CALL_TIMEOUT_SECS`, is cancelled, or loses the session), the
approvals it asked that nobody answered are closed. An answer given after that does not resume the
work; send a new message.

A person answers an approval with `POST /api/hitl/{id}/resolve` (`decision`, and optionally `scope`
and `note`). Every answer is for that one call: the pending `approval` event's `scopes` is `["once"]`,
and the agent is answered with its one-time option whatever the person chose (the agent's own
standing options are never offered; see [session modes](#session-modes)). A coding approval takes `scope: "session"` as an
alias of `once`, which older clients send: it is recorded as `once`, so the settled `approval`
event reports `once`, and no standing grant is stored. Any other scope, `turn` included, is `400`.

A rejection may carry a `note`, the person's reason (at most 8 KB is accepted). ACP's answer to a permission request has no
text, so the agent is answered with its one-time reject option and the reason cannot go with it; the agent hears it in the
session's **next message** instead. The note is kept trimmed and masked, and dropped when blank (a rejection with no note is
reported to the agent as nothing but the reject). The next turn that starts leads its prompt with the notes of the session's
rejected calls that no turn has passed on yet, at most the newest five from the last 24 hours, each cut at 1 KB, each passed on
once (`hitl_requests.consumed_at`; the rows are in the database, so any replica serves that turn):

```text
The user rejected these tool calls earlier in this session and said why:
- <tool name>: <note>

Their new message:
<the message as the person sent it>
```

The turn's telemetry keeps the message as the person sent it. The agent keeps working after a
rejection, so a note for a call it is still deciding about arrives a turn late; a note answered after its turn ended is `409` and
is lost. Only a coding agent's rejection is treated this way: another origin's `note` stays audit-only.

A yes is held to the files its diff was shown for, so "I approved this diff" stays true however long the
card waited: see [Holding an approval to the files it was shown for](#holding-an-approval-to-the-files-it-was-shown-for).

Only users drive harness sessions. An agent calling through the proxy cannot start a turn on one
(the request is refused with a JSON-RPC invalid-request error).

### Masking secrets

What a session sends to clients and stores is a masked copy. These carry no secret that the masking
recognizes: a tool call's output (text blocks, embedded text resources, raw output), a terminal's command,
working directory and output, a tool call's title (for Codex the title of a command is the command line),
the text of a diff (its hunk lines and its whole old and new text, in a call's `args`, in the applied-change
block, in the "Changes" panel and in `GET /api/sessions/{id}/tools/{tool_id}/diff`), the reasons of a tool
call's `risk` (see [Risk of a tool call](#risk-of-a-tool-call)), an MCP tool's form, its `mcp` facts and the server
name in its reasons (see [An MCP gateway tool's call](#an-mcp-gateway-tools-call)), and the approval question
(its tool call, its `action`, the names of its options, and the `tool_name` stored with it). A diff cut to its [caps](#diffs-in-the-stream) is masked after the cut; a line the cut falls inside is masked first and then
cut, so no half of a key is left readable. Masking changes
only the copy that leaves the server. It never touches what is written to the workspace, what the agent
receives or is answered with, or the hashes a diff is checked against. A masked diff keeps its structure: the
same lines, counts, line numbers and `exact`, with only the text of a line replaced.

A secret is found by name and by value, and replaced by `••••`:

- **By name:** a JSON field, a flag (`--token x`) or a variable (`API_KEY=x`) whose name has `token`, `secret`,
  `password`, `credential`, `authorization`, `api_key`, … as a whole word. `issue_key` and `monkey` are not
  secret. In free text a plural alone (`max_tokens=4096`) is a count, not a secret.
- **By value:** `sk-…` keys (OpenAI, Anthropic), GitHub, Slack, AWS and Google API keys, a Nasiko gateway
  credential, a JWT, the credential of an `Authorization: Basic` or `Bearer` header and a bare
  `Basic <base64>`, the password of `scheme://user:password@host` and of `-u user:password` /
  `--user user:password` on curl, wget and httpie (the user stays), and PEM private keys (every line of the key
  is masked, so a diff keeps its line count).

Masking is best-effort, not a guarantee. It finds the forms above and nothing else: a password written
`password: x`, a key of a provider not listed, or a secret in a sentence is sent as written. A key still
arriving in a terminal's streamed output is shown as far as it has come until enough of it is there to be
recognized; the block is then sent again, masked. The agent's reply and thought text are not masked, and neither
is the reply stored in the session's history.

### Diffs in the stream

A diff leaves the server in four places, each a list of files with their hunks: a tool call's `args` (the change it
proposes), the applied-change `diff` block of a `tool` event, the git-built `diff` block of a call that sent none, and the
`changes` event. Each is cut to the same caps, so a diff stays small however large the change (text, resource and raw-output
blocks of a tool call are not capped yet; see section 9):

| Cap | Value | What it bounds |
|-----|-------|----------------|
| Hunk text per file | 64 KB | the text of a file's hunk lines, each line counting its newline (so an empty line costs one byte) |
| Per event | 512 KB | the hunk text and the whole `old_text` / `new_text` of all the event's files together |
| Files per event | 200 | files named in one event |

**What an agent's diff is.** The ACP schema says a diff holds the whole file before and after; the adapters send what they have,
so no diff from an agent is taken for a whole file. Claude Code sends an `Edit`'s `old_string` and `new_string`, and a `Write` as a
new file (`oldText: null`) whether or not it exists; Codex sends one diff per hunk of an update (the hunk's own lines), and for a
delete made through `apply_patch` the text `[file deleted]`; OpenCode sends an `edit`'s `oldString` and `newString`. So a diff with
old text goes out as a snippet (`exact: false`, `exact_reason: "snippet_only"`, no line numbers, no `base_hash`), one without a
write whose base is unread (`exact_reason: "base_unread"`), and a delete as a delete to read; diffs of one path become one file with
a hunk each. The stream then reads the file, and a second `tool` event carries the diff made exact: real line numbers, the file's
real `base_hash`, `exact_upgraded_from` (`snippet`, `write` or `delete`); a `Write` over a file that exists becomes a `modify`, over
one that does not an exact `add`. A diff that was in fact the whole file reads back as the same change. If the file cannot be read
the diff stays as it came, and says so. The applied-change `diff` block, which is not read, stays as sent.

An edit that replaces every occurrence of its old text (Claude Code's `replace_all`, OpenCode's `replaceAll`, as a JSON `true`)
carries `replace_all: true` on its file; the field is absent otherwise. Before the file is read the hunks show the old and new text
once and the file is `exact: false`, so a client should label it "every occurrence". Once read, the hunks show every place the
text lands, each at its real line, `added` and `removed` count them all, and `exact: true` means the hunks are the whole change the
file will undergo. The old text is matched as the agent sent it, not line by line, so `a\n` does not match inside `ab`. If it is not
in the file as sent the diff stays `exact: false` with `exact_reason: "fuzzy_match"`, and keeps `replace_all`.

A call is not drawn as a diff when its input names a file the diff would leave out, or says two things at once. A tool call's
`args` is then a `raw` view (`note`: "The call names more than one file, so no single diff is shown.", or "The call carries both a
replacement (old and new text) and whole content, so no single diff is shown.") with the input as sent, and the call's `risk` is
judged on every file it names. The keys that name a file are `file_path`, `filepath`, `filePath`, `path`, `notebook_path` and
`movePath`: the keys the session's mode reads, so the card and the mode decide on the same files. A call tagged `other` (an MCP
tool is) is read as a write or edit only under the agent's own key (`file_path`, `filePath`), since `{path, content}` is also what a
remote `write_file` takes.

A diff within the caps goes out unchanged. A file that is cut keeps the start of its change (a prefix of its hunks and
lines, with their line numbers) and says so: `truncated: true`, plus a `full_url` where the change can be fetched whole (below).
A file past the event's budget keeps its entry, with its facts and no hunks. What does not change when a diff is cut:
`added` and `removed` are the whole change's counts, and `exact`, `exact_reason` and `base_hash` are what they are for the
whole change, because the cut is made on the copy that leaves the server, after those were worked out from the real file. A call's
`risk` is judged on all of it. A file whose whole `old_text` / `new_text` would not fit has neither, as before. Past 200 files
the last file shown is marked `truncated`, and the files after it are not named. A file that git itself cut (the sandbox
returns at most 1 MB of patch) is marked `truncated` too.

The approval question (`question.tool_call`, and the `action` built from it, stored with the approval and sent in the `hitl`
frame) carries a diff's text too, and cuts any string past 64 KB, after masking, with an ellipsis; the agent is answered from
its own request, never from the question.

**`full_url`** is `GET /api/sessions/{id}/tools/{tool_id}/diff?path=…` (and `&old_path=…` for a move). It is set on a cut file only
where the session's workspace holds the change: a file of the `changes` event or of a diff block built from git, an applied
diff, and the `args` of a call that has finished. A proposal that has not run yet (waiting on an approval, say) is not in the
workspace and is stored nowhere else, so its cut `args` have no `full_url`: the approver has the counts and the start of it,
and once the call is applied its files come in a `changes` event with a link.

**The route** answers with the workspace's change now, not with a record of the call: the server keeps nothing of a past call, so
`tool_id` is not looked up (an id the server never saw is answered like any other) and only names the event the link came from.
`{"data": {"tool_id", "basis": "workspace", "as_of", "turn_running", "files"}}`: `basis` says the files are git's diff against
`HEAD` as they are now, so they include what later calls and earlier turns did to the file, and `turn_running` that more may
still land. It is owner-only (someone else's session, a superuser's too, is `404`) and masked like every other diff.
It is not cut to the caps above (it exists to give more); the sandbox's own 1 MB cap bounds it, and a file cut there is `truncated`
with no link, since that is all there is. What it can honestly say in each state:

| State | Answer |
|-------|--------|
| A turn is running, or has just ended, and the sandbox is up | the workspace's change now (`turn_running` tells which) |
| The call's edit was applied and edited again since | the net change, the later edits included; nothing marks which lines are the call's |
| The call has not run yet (a pending approval) | the file as it is: the proposal is not in it |
| The session is suspended (idle) | `409` `sandbox_not_running`: a suspended session is not woken to read a diff (a `GET` that started a sandbox would cost compute and keep an idle session up); send the session a message, then ask again |
| No git repository in the workspace | `409` `no_git_repo` |
| The sandbox does not answer | `502` `sandbox_error` |

So a `full_url` can be unavailable exactly when the session is idle. Making a cut diff fetchable after that, and as the call
made it, takes the turn's events being stored, which they are not.

**The stream does not wait on the workspace.** What the stream reads of the sandbox (the files of a diff, to make it exact; the files
an approval card names; git's diff of an edit that finished) runs beside the stream, never in it: a slow or hung sandbox delays
the exact diff or the `changes` entry it decorates, not the reply text, the other tool events or the approval card. At most four
file reads and one git diff are in flight per turn. Git diffs run one at a time in the order they were asked, because each replaces
the panel's entries for its files with git's view at that moment. An answer is sent as an event when it arrives, so a call's
exact diff or its `changes` always come after the call's own event, and `seq` counts in sending order. When the turn ends, however
it ends (completed, failed, cancelled, or its connection lost), reads still waiting are dropped, since they only refine a call's own
view, and the git diffs still waiting are given up to 10 seconds, so the `changes` panel ends on the files' last state. If the
sandbox does not answer in that time, the stream sends a `warning` event with code `changes_incomplete` before the terminal
update, and the panel can be refreshed from the route above. The same warning follows a `changes` event whose list may be missing
files: the call touched more than 200 files (git is asked about at most 200 paths per call, 20 to a request to the shim, so that a
file past the limit is neither shown nor said to be unchanged), or the diff was cut at the sandbox's 1 MB limit. A path git was not
asked about, or whose output was cut off, is never reported as no longer differing from `HEAD`. A client that disconnects does not stop the turn, and the reads
belong to the turn's stream, not to a client.

### Holding an approval to the files it was shown for

An approval's diff names files. The card is shown when the agent asks, and the person may answer minutes later, up to the turn's
deadline; in that time the agent's other calls, an earlier approved edit of the same file, or anything else in the sandbox can change the
file. So the stream remembers what each file held when the diff was made and when the card was shown, and:

- **On the card.** Right after the card goes out (the card does not wait for this) the files are read. If one differs from what the
  diff was made from, a second `approval` event for the same `hitl_id`, carrying only `warnings`, follows, a client merging it into
  the card by `hitl_id`: `file_changed_since_preview`, with the `path`. A person who then approves has judged the file as it is
  now, which is what later changes are measured from.
- **At the answer.** When the person's yes arrives, and before the agent hears it, the files are read again. If one now differs
  from what the person was shown (it was edited, deleted, or created where there was none), the approval is **not applied**: the
  agent is answered with its reject option, and the settled `approval` event is `rejected` (`chosen: "reject"`) with `warnings`
  of code `approval_not_applied`, one per file, so the card can say the answer was not used and why. The agent sees an ordinary
  rejection (ACP has no text on a permission response) and can ask again, which shows the new diff. `POST /api/hitl/{id}/resolve`
  still answers as it did, and the `hitl_requests` row still records the person's yes, which is what they did.

What a file is compared with is what a read of it found. The diff's own `base_hash` comes from a read too (an agent's old text is a
snippet, never hashed; see [Diffs in the stream](#diffs-in-the-stream)), and the check keeps its own reads, taken when the card is shown.

**Unreadable fails open; a difference fails closed.** The yes is withheld only when the check sees the file differ. A file that
cannot be read (the sandbox did not answer within 10 seconds, binary, over 1 MB, or a shim from before these reads) says nothing,
and the person's answer stands: making an answer depend on the sandbox's health would be worse, and the person's decision is the
authority. The check only keeps that decision from being applied to a different change than the one they judged. It covers files
the stream read for the card; if the person answers before that read finished, or the card named no readable file, there is nothing
to compare and the answer stands. It is not atomic with the agent's write: a file changed in the moments between the check and the
write is not seen.

### Risk of a tool call

A tool event carries a `risk`: a `severity` (`none`, `low`, `medium`, `high`) and the `reasons` for it, each a
`code`, a `message` and an `origin`. It is advisory: it allows and denies nothing, and the approval card shows it
to the person deciding. The `args` of a call are cut to keep an event small (a command to 4 KB, a list of paths
to its first 20, with `count` the total), but `risk` is judged on what the call asked for **whole**, so a danger
past a cut is still reported; it is sent again whenever it changes, even when the cut `args` did not.

- **Paths.** `outside_workspace` is a path outside `/workspace`, `/scratch` and `/tmp`, or one that names no
  place (`~`, `~user`, `$HOME/x`, as for the [session modes](#session-modes)); `sensitive_path` a path that
  holds credentials, SSH keys, a private key, git's own data or a CI definition. A path is read where it leads: `.` and `..` are resolved on the text, by the same code the
  [session modes](#session-modes) use to place a path against the workspace, so `/workspace/../etc/passwd`
  and a relative `../../x` are outside, and `/workspace/a/../b` is not. A relative path is read from the
  command's working directory when it gives one, else from the workspace, moved by the `cd`s the command line
  makes (below). Nothing touches a filesystem, so a symbolic link out of the workspace is not seen.
- **Commands.** The command line is read for what it runs, not just its first word:
  - It is split into commands on `;`, newlines, `&&`, `||`, `&`, `|` and parentheses, outside quotes (`echo "a; b"`
    is one command; `2>&1` and `&>file` are redirects, not separators). `sudo`, `doas`, `env`, `exec`, `time`,
    `nohup` and `command` (with their options), and the keywords a command follows (`then`, `do`, `else`, `{`, `!`),
    are looked through to the command they run, so `if x; then rm -rf ~; fi` is read as `rm -rf ~`.
  - A script handed to a shell (`bash -c '…'`, `sh -lc …`), `eval`, `$(…)`, backticks, `<(…)`, `xargs` and
    `find -exec` is read as a command line of its own, up to four levels deep; deeper is reported as
    `unreadable_command` (medium) rather than skipped.
  - `recursive_delete` (`rm -r`), `sudo`, `force_push`, and `destructive_command` (high) for what throws work
    away: `git clean` with `-f` (not a dry run), `git reset --hard`, `find -delete`, `shred`.
    `recursive_permissions` (medium) is `chmod`, `chown` or `chgrp` with `-R`.
  - `pipe_to_shell` (high) is running what the network gave: `curl … | sh`, `bash -c "$(curl …)"`,
    `source <(curl …)`, and a file an earlier step of the same line downloaded and then runs, with an
    interpreter, with `source` or `.`, or as a program (`curl -o i.sh … && sh i.sh`, `… && . ./i.sh`).
  - `cd` is followed through the line, so `cd sub && make && cd ..` does not report the last `..`, while
    `cd sub && cd ../.. && ls` does. A `cd` moves the directory only when it stands alone in the shell the
    line runs in and follows the line's order (`;`, a newline, `&&`, the `{ }` and `if` bodies). One in a
    pipeline (`cd sub | cat`), in the background (`cd sub &`), inside `( … )` or `$(…)`, or in a `bash -c`
    script ends with that subshell and moves nothing outside it; a script starts where its caller is.
  - The paths a command names (a word starting `/` or `~`, a sensitive name, one with a `..` segment, the file of
    `curl -d @file` / `-F f=@file`, the target of `dd of=`).
- **Network.** `external_network` (medium): a fetch call, and a command that runs `curl`, `wget`, `nc`, `ncat`,
  `netcat`, `socat`, `telnet`, `ssh`, `scp`, `sftp`, `ftp`, or `rsync` to another machine. A request to this machine
  (`localhost`, a loopback address) is not one; a target that cannot be read (`curl $URL`) is. `git push`,
  `git pull` and package managers are not reported.
- **MCP gateway tools** have reasons of their own (`untrusted_mcp`, `destructive_mcp`, `external_network`,
  `unknown_mcp_tool`), judged from what Nasiko holds of the tool's server and not from the tool's arguments:
  see [An MCP gateway tool's call](#an-mcp-gateway-tools-call).

What the command parser does not read: variables (`$HOME`, `$URL`), functions and aliases, the script of a heredoc
(its lines are read as commands), what a command not named above does, `docker exec` / `kubectl exec` (they run
elsewhere), and an option written `--flag=value`.

How far `cd` is followed, and where it stops:
- Each `cd` is taken to succeed, so a `cd` to a directory that is not there is followed as if it were.
- Where the text does not say where the shell ends up, the directory is **unknown**, and a relative path that
  climbs with `..` or names a sensitive file is then read as outside the workspace: a bare `cd`, `cd -`,
  `cd ~`, a variable or a glob (`cd $DIR`, `cd src/*`), and a `cd` that may not have run (`cd x || exit 1`,
  `false || cd x`). So `for d in a b; do cd $d && make; cd ..; done` reports the `..`. An absolute `cd`
  (`cd /workspace/x`) says where the shell is again.
- `pushd` and `popd` are not followed, nor are `env -C dir` and `sudo -D dir`, nor `eval 'cd x'`: the directory is
  left where it was.
- A relative word that is not a path by the rules above (`cat shadow` after `cd /etc`) is not judged; the `cd`
  into the outside directory is what is reported.

A call that is a command (an `execute` call, or an `other` one with a `command`) is shown as that command, never
as a diff of a patch its text happens to contain.

A reason names the path or word it is about, masked as above and cut to 256 bytes. A word of a command that
masking hid (the value after `--password`) is shown as `••••` in a reason too, though the command is still
judged on it.

### An MCP gateway tool's call

A call to one of the [MCP gateway's](MCP_GATEWAY_DESIGN.md) tools is shown as that tool's own call. The harness names the
gateway's tools its own way (Claude Code `mcp__nasiko-gateway__<tool>`, in `_meta.claudeCode.toolName` and the title;
OpenCode `nasiko-gateway_<tool>`), and a tool reached through the gateway's `nasiko_call_tool` is the tool its `name`
argument names. The stream reads a call through the same function the permission gate does
(`GatewayCall::of`, `server/src/coding/modes/mcp_call.rs`), so the two always agree on which calls are the gateway's. A
connector's tool is named `{first 16 hex digits of the connector's id}__{tool}`; the gateway's own tools
(`nasiko_search_tools`, `recover_compressed`) and a Composio or system tool belong to no connector.

**What it renders as.** The tool's arguments, and nothing a harness operation could be read out of: an MCP tool runs on its
server, not in the sandbox, so an argument called `command`, `url`, `path` or `patch` is that tool's field and is never read
as a shell command, a web request, a file or a diff. The call keeps the kind the harness gave it (`other`), its `risk` is
judged on the facts below and not on its arguments, and for `nasiko_call_tool` the view is of the tool's own `arguments`,
not of the `name` and `arguments` that wrap them. The agent's own MCP servers, outside the gateway, are not Nasiko's to
class and render as any other tool does (an argument called `command` is still read as one). An ACP diff the agent attaches
to the call is still shown as a diff.

**Looking the tool up.** What a card needs is in the database (the tool's `input_schema`, `annotations` and
`class_override`, and its connector's `hints_trusted`, which are the rows the gate classes the tool from), and the stream
holds no database. It asks a catalog (`McpCatalog`, `server/src/coding/mcp_facts.rs`; `GatewayCatalog`,
`server/src/sessions/mcp_catalog.rs`) the first time a call names a connector tool, and the answer comes back beside the
stream, as a file read does:

- The call's first `tool` event goes out at once, with the arguments as sent (a `raw` view, no `mcp`, `risk` `none`). When
  the answer arrives, a second `tool` event for the same `tool_id` carries only what changed: `args` as a `form`, the `mcp`
  facts, the new `risk`. Input that arrives later is drawn from the form. The upgrade does not end the run of text, so an
  answer that comes after the agent began its closing reply does not take that reply from the `final` message.
- At most four lookups run at a time in a turn, and each has 2 seconds from the moment it is asked for, waiting for a
  place included. An answer that has not come by then is given up on and dropped when it does. The lookups of a turn that
  ends are dropped too.
- An approval card for the call is held until the answer is in, for at most those 2 seconds, so the card does not appear
  without facts that could be had; then it goes out (its `approval` events, then the `hitl` frame) after the upgrade. A
  card whose answer is already in, a card for a call that is not looked up, and the answer to a held card are never held:
  the answer is sent after the card it answers. Only that card waits: the stream's other events go on, and `seq` counts in
  sending order.
- Nothing here is part of the decision. The gate classed the call itself, in the permission request, and approving a call
  never depends on what is shown.

| The lookup finds | The call shows |
|------------------|----------------|
| The tool's catalog row, on a connector enabled for the agent | the form (when the schema is known), `mcp`, and the reasons below |
| The connector but not the tool (its server never listed it) | the facts of the connector with no hints: counted destructive, as the gate counts it |
| No enabled connector with that prefix, or two that could both be meant, or the connector disabled for this agent | the arguments, no `mcp`, and the reason `unknown_mcp_tool` (medium) |
| The database failing, or the budget running out | the same: the reason `unknown_mcp_tool` |
| A schema over 64 KB | the arguments as `raw`, the rest as found |

The unknown cases fail **closed**: the gate asks a person for a call it cannot class, and a card that said nothing would
read as safe. They are not told apart on the wire (the person is shown the same thing whichever it was); the failure is
logged. A tool that is not a connector's (the gateway's own tools, a Composio tool) has nothing to look up and is shown as
its arguments with no facts and no reason.

**The `mcp` field.** A tool event for a call whose connector was found carries `mcp`:

| Field | Meaning |
|-------|---------|
| `server` | the connector's display name, else its name; masked and cut to 256 bytes |
| `tool` | the tool's own name on its server, masked and cut |
| `class` | `read`, `write` or `destructive`: an administrator's override, else the server's hints when it is trusted, else destructive (`nasiko_types::mcp_class::classify`, the function the gate and the gateway use) |
| `external` | the tool may reach external entities: true unless a trusted server said `openWorldHint: false`. This is the **network badge** |
| `trusted` | whether an administrator believes the server's hints |

The badge is a field and not only a reason because reasons are a warning list: `external_network` is also what a
`curl` or a fetch gets, and says nothing of a call that raises none. `mcp` is sent when first known and again only if it
changes; a client that does not know it ignores it.

**Reasons.** The class is the one the call is held to; a reason says whose word it rests on (`origin`: `annotation` for the
server's own hint, `mcp_class` for Nasiko's: an administrator's override, or the default for a tool nobody vouches for).
Severity follows who answers for the class. An administrator's override, like a trusted server, takes the tool out of Nasiko's
default, so the "untrusted" reason is only for a tool nobody vouches for.

| The tool | Reasons | Severity |
|----------|---------|----------|
| Untrusted server, no override | `untrusted_mcp` ("isn't trusted, so Nasiko treats its tools as destructive"), and `external_network` (an untrusted server is assumed open) | high |
| Class set to `destructive` by an administrator | `destructive_mcp` (origin `mcp_class`) | high |
| Trusted server, class `destructive` | `destructive_mcp`: origin `annotation` when the server said `destructiveHint: true`, `mcp_class` when it said nothing | high |
| Class `read` or `write`, set by an administrator or said by a trusted server | none for the class (it is `mcp.class`) | none |
| Any of the above that `external` | `external_network` ("Reaches {server}"): origin `annotation` when a trusted server said `openWorldHint: true`, else `mcp_class` | low, or medium when nobody vouches for the tool |
| The tool could not be looked up | `unknown_mcp_tool` | medium |

**A form from the schema** (`render_args`, `parsers::form`). The schema is text a server wrote, possibly an untrusted one,
so what a form copies out of it is masked and bounded like the agent's own values. A form lists at most 20 fields (those the
schema requires, then those the call gives); a title, type, `enum` value or default is cut to 256 bytes and an `enum` to its
first 20 values; a value to 4 KB (a structure longer than that becomes its JSON text, cut); and `raw_fallback`, the exact
input kept when the form cannot hold it all, is masked and cut to 8 KB like a raw view. A form that was cut says so
(`truncated: true`). A field whose name is secret (`token`, `api_key`, …) shows no default and no choices, only `••••`, and
a field name is masked by value too.

### Tasks

A turn is an A2A task: its id is the `taskId` on the stream's events, and its `contextId` is the
session. Three task methods work on both entry points (either spelling: `tasks/get` or `GetTask`,
`tasks/cancel` or `CancelTask`, `tasks/resubscribe` or `SubscribeToTask`; on dispatch, set the
`agent_id` metadata as for a message):

- `tasks/get {id}` returns the Task. Its state is `working` while the turn runs (its lease is
  live), `input-required` while it waits on a permission approval (the status message names the
  approval), and afterwards `completed` (the status message carries the reply), `failed` or
  `canceled`. A turn whose server replica died, so that nothing renews its lease, reads `failed`.
- `tasks/cancel {id}` stops the running turn: the harness is sent `session/cancel`, and the reply
  is the Task in `canceled` (it waits up to 12 seconds for the turn to wind down, and the turn is
  ended as canceled after 10 seconds even if the harness ignores the cancel, and in that case the
  sandbox's harness process is restarted so the next turn starts clean). A permission approval the
  turn was waiting on is closed as canceled. A task that is not
  running is `-32002` (TaskNotCancelable). A cancel reaches a turn running on another server
  replica through the session row, within one lease heartbeat.
- `tasks/resubscribe {id}` opens an SSE stream of the running turn's frames, in the same format as
  `message/stream`. It delivers frames **from the moment it subscribes onward**: what was sent
  before is not replayed. Each subscriber may fall up to 256 frames behind; one that falls further
  skips the frames it missed. It works on any server replica: the replica running the turn also
  publishes every frame to the Redis channel `nasiko:turn:<turn_id>:frames`, and a replica that
  does not run the turn subscribes to it, sends a Task snapshot, then relays the frames as SSE until
  the terminal one. A frame published before the subscriber joined is not replayed (the same rule as on
  the owning replica); the snapshot covers the small window between it and subscribing. The
  session row is still checked, every 5 seconds, so a turn whose replica died ends the stream with
  its recorded state. Redis is optional here: if it cannot be reached the replica answers with the
  snapshot and then each change of state polled from the row once a second (state changes and the
  final reply, not every chunk). A Redis failure never fails a turn or a resubscribe.

A page that reloads mid-turn learns the running turn's id from the session's `running_turn_id`
(`GET /api/sessions/{id}`, section 4) and resubscribes to it. Only the running turn and the session's
most recent finished turn are known. Any other task id,
and any task of another user's session, is `-32001` (TaskNotFound). JSON-RPC errors are returned
with HTTP 200, as for every other agent.

Poll through the proxy (`POST /api/agents/{id}`) or use `tasks/resubscribe`: the dispatch route
shares the 30-requests-a-minute A2A bucket with messages, so polling there competes with chat. The
proxy answers task methods without opening a flow or spending flow-guard budget.

The turn no longer depends on the `message/stream` connection, while its sandbox starts or after: if
that client disconnects, the turn keeps running (it can be re-attached with `tasks/resubscribe` or stopped with `tasks/cancel`)
until it finishes or reaches `AGENT_CALL_TIMEOUT_SECS`.

## 4. Session API

Routes are under `/api` and require a signed-in user. Bodies follow
[API_CONVENTIONS.md](API_CONVENTIONS.md): `{"data": ...}` for success, `{"error", "code"}` for
failure.

| Route | Purpose | Success | Errors |
|-------|---------|---------|--------|
| `GET /api/harnesses` | Enabled harnesses | `200` | |
| `POST /api/sessions` | Open a session `{harness, repo?, mode?}`: creates your harness agent for the harness if you have none, and starts the session's sandbox, set up for `mode` when one is given (`plan`, `ask`, `auto_edit` or `auto`, checked as `PUT …/mode` checks it, before anything is written) | `201`, the session `starting` or `running` | `401` `unauthorized`, `400` `invalid_repo`, `400` `unknown_harness`, the `PUT …/mode` refusals for `mode`, `403` `harness_sessions_disabled`, an edition's refusal (for instance `402`), `503` `harness_not_ready`, `409` `harness_agent_name_taken` (you have another agent named `harness-<harness id>`), `500` |
| `GET /api/sessions` | List your sessions, newest activity first. Query: `harness`, `state`, `limit` (1-200, default 50), `cursor`; a superuser may add `user_id`, and gets another user's rows without `workspace_repo` | `200`, a cursor-paged list of the object below | `400` `invalid_parameter`, `403` `forbidden` (`user_id` of someone else), `500` |
| `GET /api/sessions/{id}` | Read your session | `200` | `404` `session_not_found` |
| `DELETE /api/sessions/{id}` | Release the sandbox, revoke its token, remove the session with its attachments and archived messages (owner only) | `204` | `404` `session_not_found`, `409` `session_busy`, `500` |
| `POST /api/sessions/{id}/suspend` | Suspend its sandbox | `204`, or `202` while another suspend is finishing | `404`, `409` `session_busy`, `502` `sandbox_error`, `500` |
| `GET /api/sessions/{id}/tools/{tool_id}/diff` | The whole of a cut diff (a `full_url`): git's diff against `HEAD` in the running sandbox, as it is now, of `?path=` (and `&old_path=` for a move), or of every changed file without it. `tool_id` is not looked up. `{tool_id, basis: "workspace", as_of, turn_running, files}`; [what it can say in each state](#diffs-in-the-stream) | `200` | `404` `session_not_found`, `409` `sandbox_not_running` (a suspended session is not woken), `409` `no_git_repo`, `502` `sandbox_error` |
| `GET /api/sessions/{id}/modes` | The session's [mode](#session-modes), the cap on it, which modes can be picked, and the agent's own modes | `200` | `404` `session_not_found`, `500` |
| `PUT /api/sessions/{id}/mode` | Pick the session's mode `{mode}`: `plan`, `ask`, `auto_edit`, `auto` or `agent:<id>`; takes effect at the next turn | `200` | `400` `unknown_mode` `unknown_agent_mode` `agent_mode_not_selectable` `mode_unsupported_harness`, `403` `mode_above_ceiling`, `404` `session_not_found`, `409` `agent_modes_unknown`, `500` |
| `GET /api/harness-agents/{id}/modes` | The modes a **new** session on the caller's own harness agent would offer, before any session exists: the same view as `GET /api/sessions/{id}/modes` for a session that picked nothing and ran no turn (the web's New chat picker). The pick then rides on the web's chat create, `POST /api/chat/sessions` with `mode`, checked like `PUT …/mode` (no `agent:<id>`: no turn has run) and stored on the row, so the first turn runs in it | `200` | `404` `agent_not_found` (someone else's, gone, or not a harness agent), `500` |

Opening a session first asks the server's session admission (`SessionAdmission`,
`server/src/sessions/admission.rs`), before anything is written for it. `POST /api/sessions` checks
the `repo` first, then the harness, then refuses with `403` `harness_sessions_disabled` while
`HARNESS_SESSIONS_ENABLED` is off, whatever the admission says, then asks the admission, and then
answers `503` `harness_not_ready` while sessions cannot run (section 1). The open-source build admits
every session; a distribution whose agent limits count the user's harness agent installs its own,
which may refuse the session that would create it. Its refusal (for instance a `402` at an agent
limit) answers `POST /api/sessions` as it stands.

A turn does not ask the admission: it adds no agent, so an open session is never refused by an
agent limit. A turn is refused only while `HARNESS_SESSIONS_ENABLED` is off, as a JSON-RPC error
under the request's `id`: code `-32610`, the refusal's `error` as the message and its body as
`data`, on a `200` over `/api/agents/{id}` and with the refusal's status over
`/api/orchestrator/a2a`.

The `repo` is cloned (`--depth 1`) into `/workspace` by the shim inside the sandbox on its first
start, so source never passes through the control plane. A user who has connected GitHub clones
private `github.com` repositories with their own token; every other repository is cloned
anonymously, and a failed clone is reported in the first turn and retried the next time the
sandbox starts.

Suspend answers `204` when there is nothing to do (no sandbox, or already parked). It answers
`409` while a turn is using the session; a turn that starts during the suspend wins.

During a turn, every edit, delete or move that finishes is followed by `git diff HEAD` of its files
in the sandbox, and the turn's stream sends a `changes` event: the files that now differ from `HEAD`
(`op`, `added` / `removed`, hunks, cut to the [caps](#diffs-in-the-stream)) and the paths that no longer do (only when git's answer
covered every path asked and was not cut; otherwise a `changes_incomplete` warning says the list may be missing files). A client merges them by `path` into
its "Changes" panel, one entry per file however often it was edited. Nothing is stored; after a
reload the route above gives the workspace's change as it is then, while the sandbox runs.

**Files and commands the agent asks Nasiko to handle** (TECH-2026-019 §4, §7;
`server/src/coding/client_methods.rs`). ACP lets the client offer to write files and run commands for
the agent (`fs/*`, `terminal/*`). Nasiko offers them to Claude Code only: its adapter then routes its
`Read`, `Write`, `Edit` and `Bash` tools through them, while Codex and OpenCode do their own work (Codex
is offered `_meta.terminal_output` instead, and streams each command's output in its tool updates;
offering OpenCode file writes would make it write an approved edit twice). Nasiko does the work in the
sandbox through the shim (`/control/write-file`, `/control/terminal/*`), first holding it to the
session's mode: a write or a command `decide()` refuses (both, in `plan`) is never made, and the agent
gets error `-32000` "<mode> mode does not allow <action>". Where the mode says `ask` (every write and
command in `ask`; commands and writes outside the workspace in `auto_edit`), the write or the command
runs only if a person approved exactly that operation through `session/request_permission` earlier in
the same turn. The approval is bound to the request's `rawInput` (the adapters send no tool kind or
locations on a permission request): an approved `{file_path, content}` write covers one write of that
content to that file, an approved `{file_path, old_string, new_string, replace_all?}` edit covers one
write whose content is the file as it is now with that replacement applied, and an approved
`{command, cwd?, env?}` covers one command with exactly that command line, run in the folder the
person was shown (the request's `cwd`, else the session's working directory) and with the
environment they were shown (the request's `env`, else nothing beyond the `CLAUDECODE` marker Claude
Code's adapter sets on every command): the same line in another folder, or with a variable such as
`LD_PRELOAD` the person never saw, is refused. A rejection, a cancellation (how a
timed-out or abandoned approval ends), an option the agent never offered, or no one to ask records
nothing; each approval is spent by the call it lets through, and nothing carries over to the next
turn (`server/src/coding/modes/approvals.rs`). Without one the agent gets error `-32000` "<mode> mode needs
a person's approval for <action>; ask for permission first", so an agent that skips the question, or
sits in a native mode that never asks, cannot write or run anything a person did not approve. A
session that picked no mode runs in `ask`. The tool call that embeds the terminal gets its `terminal` block filled (`command`,
`cwd`, `output` as one stream with `stderr_lines`, `exit_code` or `signal`, `truncated`; a later `tool`
event replaces the block with the same `terminal_id`), and the call a decision applied to gets
`authorization {decision, mode, decided_by, enforced: true}`, where `decided_by` is `"person"` when an
approval let it through and `"mode_gate"` otherwise. Claude Code's `Glob`,
`Grep`, `NotebookEdit`, web tools and the user's own MCP servers still run inside the agent.

Delete answers `409` while a turn (or a suspend) holds the session; a running turn is never
killed, so suspend first. `DELETE /api/chat/sessions/{id}` on a harness session is the same delete
(`server/src/sessions/delete.rs`), `409 session_busy` included. The row, its attachments' rows and a
request to erase its archived messages commit together; the sandbox is then released, the token
revoked and the attachments' files deleted, each on a best-effort basis (a failure is logged, and
the idle reaper's orphan pass is the backstop for the sandbox). Deleting a harness agent
(`DELETE /api/agents/{id}`, its owner only, superusers included) is `409 session_busy` while a turn
is using one of its sessions. Otherwise it marks the agent deleted, which stops new sessions opening
on it, then deletes all its sessions this way; a turn that started in between leaves its session, and
the agent's delete is undone and answered `409 session_busy` too. The user's next session of that
harness creates a new agent.

Under a provider that runs a user's sessions of a harness in one workload (`harness-agent`, at most
`HARNESS_AGENT_MAX_SESSIONS` at once), a session that cannot start because that workload is full
makes room: the user's least recently used session there that is idle by the reaper's signals (no
turn using it, CPU at or below `SESSION_CPU_QUIESCENT_MILLICORES` in a fresh sample, no model call
since its last turn) and whose sandbox is running is suspended, its files kept, and the start is
tried once more (`server/src/sessions/room.rs`). When no other session qualifies the turn is
refused. The workload is found full only when a session's sandbox is started, by which time its turn
has opened its stream, so the refusal ends that stream: an `error` event with code `session_limit`,
then `failed` ([a turn that waits for its sandbox](#a-turn-that-waits-for-its-sandbox)). A turn that had
not begun to wait is answered `409` with JSON-RPC code `-32611` instead, on both entry points.

List the harnesses:

```http
GET /api/harnesses
```

```json
{
  "data": [
    {
      "id": "opencode",
      "name": "OpenCode",
      "image": "opencode:0.1.0",
      "protocol_version": 1,
      "enabled": true
    }
  ],
  "has_more": false,
  "next_cursor": null,
  "prev_cursor": null
}
```

Open a session:

```http
POST /api/sessions
Content-Type: application/json

{ "harness": "opencode", "repo": "https://github.com/acme/app.git" }
```

```json
{
  "data": {
    "session_id": "4f0c6c1e-…",
    "harness": "opencode",
    "agent_id": "b2d1…",
    "runtime_state": "starting",
    "sandbox_ref": null,
    "last_turn_at": null,
    "suspended_at": null,
    "workspace_repo": "https://github.com/acme/app.git",
    "desired_mode": null,
    "running_turn_id": null,
    "title": "Coding session",
    "created_at": "2026-12-02T09:00:00Z"
  }
}
```

`desired_mode` is the [mode](#session-modes) the user picked (`plan`, `ask`, `auto_edit`, `auto` or
`agent:<id>`), `null` until they pick one. `running_turn_id` is the A2A task id of the turn running
now, which `tasks/resubscribe` and `tasks/cancel` take (section 3); `null` when no turn runs, while
the open starts the sandbox included. `title` is the session's chat title: `Coding session` until its first
message names it. A superuser's listing of another user's sessions leaves `running_turn_id` and `title`
`null`, as it leaves out the repository. `GET /api/sessions/{id}` returns the same object. Someone else's session is
`404 {"error": "session not found", "code": "session_not_found"}`.

Suspend a session, then the answer while another suspend is finishing:

```http
POST /api/sessions/4f0c6c1e-…/suspend
```

```http
HTTP/1.1 204 No Content
```

```json
{ "data": { "status": "suspending" } }
```

(the second body is the `202` answer.) A session a turn is using returns
`409 {"error": "a turn is using this session", "code": "session_busy"}`.

The optional `repo` is stored as the session's `workspace_repo`. It must be a URL that:

- uses `https` or `ssh`;
- is on a host in `GIT_CLONE_ALLOWED_HOSTS` (default `github.com,gitlab.com,bitbucket.org`);
- embeds no credentials (no password, and no username except `git@`-style on `ssh`);
- is at most 2048 characters.

The scp form `git@github.com:org/repo.git` is rejected with the hint
`use ssh://git@host/org/repo.git`.

### Session modes

A session runs in one of four modes, whichever harness drives it. They form a ladder from the least
an agent may do on its own to the most: `plan` < `ask` < `auto_edit` < `auto`.

| Mode | read, search, think | fetch | edit, delete, move | command |
|------|---------------------|-------|--------------------|---------|
| `plan` | allowed | allowed | refused | refused |
| `ask` | allowed | asks a person | asks a person | asks a person |
| `auto_edit` | allowed | asks a person | allowed inside the workspace, otherwise asks a person | asks a person |
| `auto` | allowed | allowed | allowed | allowed |

A tool call the agent does not classify, and a request to switch its own mode, ask a person in
every mode below `auto`: a person decides what no rule covers. An edit that names no path counts as
outside the workspace. "Asks a person" is the ordinary approval: a `hitl_requests` row, the `hitl`
frame on the stream, and a decision before the turn's deadline; an unanswered request is denied.
"Refused" answers the agent's request with its reject option and puts a `denied` event on the
stream; no person is asked. The policy is one function (`nasiko_types::session_mode::decide`), so
everything that enforces a mode agrees.

The *workspace* is the session's working directory and its scratch area. Paths are compared as
text (`.` and `..` are resolved, symlinks are not), so this decides when a person is asked; the
sandbox is what contains an agent. A path written as a home directory (`~`, `~/x`, `~user`) or a variable
(`$HOME/x`) names no place that can be checked, so it counts as outside the workspace: an edit of
`~/.bashrc` is asked about in `auto_edit`, never allowed as if it were a file named `~` in the workspace.

**Picking a mode.**

```http
PUT /api/sessions/4f0c6c1e-…/mode
Content-Type: application/json

{ "mode": "auto_edit" }
```

```json
{ "data": { "desired": "auto_edit", "effective": "auto_edit", "applies": "next_turn", "warnings": [] } }
```

The pick is stored and takes effect at the session's next turn; a turn already running keeps the
mode it started in. Picking never touches the session's lease, so it is allowed at any time.
This holds for the session's MCP tool calls too: each turn records the mode it runs in
(`chat_sessions.turn_mode`, migration `0128_session_modes.sql`) after taking its lease, and the
MCP gateway holds the agent's MCP calls to that recorded mode, so the agent's own tools and its MCP
tools are always held to the same mode, and a pick reaches both at the next turn. A session no turn
has recorded a mode for yet (one from before the record existed) is held to what its pick resolves
to. When the gateway cannot work out a harness session's mode (its session or harness agent is
gone, the agent was deleted, or the database cannot be read) it refuses the call rather than run it
with no mode.
`mode` is one of the four names, or `agent:<id>` (below).

```http
GET /api/sessions/4f0c6c1e-…/modes
```

```json
{
  "data": {
    "desired": "auto_edit",
    "effective": "auto_edit",
    "managed": true,
    "ceiling": "auto",
    "canonical": [
      { "mode": "plan", "enabled": true },
      { "mode": "ask", "enabled": true },
      { "mode": "auto_edit", "enabled": true },
      { "mode": "auto", "enabled": true }
    ],
    "agent_modes": [
      { "id": "plan", "name": "Plan", "description": null, "selectable": true, "counts_as": "plan" }
    ],
    "current_agent_mode_id": "default",
    "warnings": []
  }
}
```

`effective` is what Nasiko enforces: the pick, or `ask` while nothing was picked, held under the cap. Nasiko's gate runs for every session. A mode above the cap has
`"enabled": false, "reason": "above_ceiling"`. `agent_modes` are the agent's own modes as it last
advertised them, so it is empty until a turn has opened the session; `counts_as` is the Nasiko mode
each one counts as against the cap. `warnings` explains a result that is not exactly what was asked for.

**A session that never picked** (`desired_mode` is `null`; every session opened from the web chat
or over A2A, which carry no mode) runs in `ask` (`plan` if an administrator capped the agent there).
An agent runs unrestricted only in a session picked into `auto`. A harness Nasiko has no way to make
ask (one that is not Claude Code, Codex or OpenCode) therefore runs only in a session picked into
`auto`.

**The cap.** An administrator can limit the highest mode a session on an agent may use:
`PUT /api/agents/{id}` with `"max_session_mode": "plan" | "ask" | "auto_edit" | "auto"`, or `null` to
clear it (superusers only, both to set and to clear: a cap the agent's owner could lift would not be
one; an update that leaves the field out keeps it). With no cap, `auto` is off by default
(TECH-2026-019 §3): a session can be picked into at most `auto_edit`, and no higher than its agent's
own configuration already allows, so `ask` while the agent's HITL flag is on. A harness agent is its
user's own and so is its HITL flag, which is why the flag alone does not decide: only a superuser's
cap lets `auto` in. A HITL agent stays at `ask` until an administrator raises its cap (to `auto_edit`
or `auto`). A pick above the ceiling is `403 mode_above_ceiling`; a cap lowered
afterwards holds the session down at its next turn, with a warning, and an `agent:<id>` pick the cap
no longer allows runs as the cap through the harness's map instead of switching the agent into its own
looser mode.

**How a mode is enforced.** Nasiko can only gate what an agent asks about, so three things work
together:

1. *The agent is forced to ask.* A session held to a mode below `auto` (or by HITL) has its
   sandbox created with the agent in its ask-everything posture (the profile's OpenCode
   `permission` rules, Claude Code's default). For those two the posture is the same for every mode
   below `auto`, so switching between them (`ask` to `auto_edit`, say) never restarts the harness.
   Codex has no native modes, so each mode is a posture of its own, its approval policy and sandbox
   (TECH-2026-019 §4, `coding::proxy::CodexPosture`):

   | Nasiko | Codex `sandbox_mode` | Codex `approval_policy` |
   |---|---|---|
   | `plan`, `ask` | `read-only` | `on-request` |
   | `auto_edit` | `workspace-write` | `on-request` |
   | `auto` | `workspace-write` | `never` |

   Below `auto` Codex's web search is also disabled (it never asks), and while the agent's HITL flag
   is on Codex runs no looser than `ask`. Switching a Codex session between `plan`/`ask`,
   `auto_edit` and `auto` therefore restarts Codex as below; switching between `plan` and `ask`
   does not. Opening a session starts its sandbox, so a session opened with `mode`
   (`POST /api/sessions`) has the posture from the outset. A sandbox made before the session needed
   it (an unpicked session, or one in `auto`, that is then held below `auto`, or a Codex session
   moved to a mode with another posture) gets it on the first turn that needs it, without losing its
   files (`chat_sessions.sandbox_posture` records the posture a sandbox was started with: `ask`, or
   `codex:<sandbox>:<approval>`; a sandbox with none recorded gets the posture applied on its next
   such turn, and `ask_posture` is still written for older replicas):
   - a running shim configured over the handshake (the `harness-agent` provider) is sent the
     posture's settings and restarts only the harness on them; the sandbox stays up;
   - a stopped sandbox on a provider that applies a new env on resume (`pod`, `harness-agent`) is
     resumed on them;
   - anything else (a Docker container, a running bare pod, a shim whose mode cannot be read) is
     stopped and created again with them.

   For Claude Code and OpenCode, leaving the posture (back to `auto`) stops nothing: a handshake shim restarts the harness without
   it at the next turn, a stopped sandbox resumes without it where the provider applies a new env,
   and anywhere else the agent keeps asking until its sandbox is next created, while the gate allows
   whatever `auto` allows.
2. *Nasiko's gate decides.* Each permission request the agent sends is answered by the table above.
3. *The agent is put in its own matching mode*, so it behaves accordingly (Claude's plan mode, say).
   This is done at the start of every turn. It is alignment, not enforcement, so a switch that
   fails or does not take (or an agent that sits in a looser mode with nowhere stricter to go)
   never stops the turn (TECH-2026-019 §11): the turn runs under the gate for the session's mode,
   and the `applied` mode event carries a `warning` saying the agent was not switched and that
   Nasiko holds the session to its mode itself. The gate still answers every permission request,
   Claude Code's writes and commands still need an approval at Nasiko's own client methods whatever
   its native mode, and OpenCode's and Codex's ask-before-acting settings come from how their
   sandbox was started, which no native mode undoes.

**Approval enforcement per harness** (`server/src/coding/modes/{gate,operation,approvals}.rs`). The
three adapters ask differently, and the gate reads each in its own shape (checked against their
source at the pinned versions: `claude-code-acp` 0.16.2, `codex-acp` 0.16.0, OpenCode 1.19.5):

| | Claude Code | Codex | OpenCode |
|---|---|---|---|
| How it asks | `canUseTool`: no `kind`, `rawInput` = the tool input (`Bash {command}`, `Write {file_path, content}`, `Edit {…old_string, new_string}`) | exec and patch approvals: `kind` from Codex's own command parser (`cat …` is `read`), `rawInput` = the Codex event (`command: [argv]`, `changes: {path: {type, move_path}}`) | `permission.asked`: `kind` from the permission name, `rawInput` = its metadata (`{command, cwd}`, `{filepath, diff}`, `{files: […]}`, `{url}`, `{query}`) |
| Who runs it | Nasiko, through the client methods (`fs/write_text_file`, `terminal/create`) | Codex itself | OpenCode itself |
| What makes it ask | its default mode, switched to every turn | its mode's posture (above): `approval_policy="on-request"` (Codex asks when it wants to act outside its sandbox), `sandbox_mode` `read-only` (`plan`, `ask`) or `workspace-write` (`auto_edit`), `web_search="disabled"` (Codex's web search never asks) | `permission: {edit, bash, webfetch, websearch: "ask"}` (`edit` covers edit, write and apply_patch) |

- *One reading of every request.* `rawInput` is normalized into one operation (a command, a file
  write or replacement, a set of file changes, a fetch), and the gate takes the stricter of what the
  ACP `kind` and what the operation say. `rawInput` can only tighten a decision: a shell command Codex
  labels `read` is still held as a command, and an unusual `rawInput` never loosens what the kind
  says. A Claude Code write therefore asks in `auto_edit` (its request carries no kind), while a
  Codex or OpenCode edit inside the workspace goes through unasked.
- *One time only.* Every adapter offers a standing permission it would remember and act on without
  asking again (Claude Code's and OpenCode's "always", Codex's `approved-for-session` and
  `approved-execpolicy-amendment`). The gate never answers with one: a person's "always" reaches the
  agent as its `allow_once` option, and below `auto` a request that offers no one-time option is
  refused.
- *Where Nasiko carries it out.* Claude Code's writes and commands come back to Nasiko, which runs
  them only if they are exactly what a person approved this turn (above). Codex and OpenCode apply
  their own patches and run their own commands in the sandbox, so for them the answer to the
  permission request is the enforcement point: they act only on an approval (a rejection, a
  cancellation or an option they never offered reads as "no" in each adapter), and the sandbox
  bounds what they can reach.

**The agent's own modes.** Which of the agent's modes stands for each Nasiko mode is data, the
harness's `mode_map` in `harness_catalog`, so a correction or an adapter upgrade needs no release.
A string switches the agent to that mode, an explicit `null` means "no switch" (the posture and the
gate already implement the mode), and an absent key falls back to the nearest stricter mode and
warns. The seeds:

| Nasiko | Claude Code | Codex | OpenCode |
|--------|-------------|-------|----------|
| `plan` | `plan` | no switch | `plan` |
| `ask` | `default` | no switch | `build` |
| `auto_edit` | `acceptEdits` | no switch | `auto-edit` |
| `auto` | `bypassPermissions` | no switch | `build` |

Claude's `auto_edit` is its own `acceptEdits`, as TECH-2026-019 §4 maps it: edits inside the
workspace go through without anyone being asked, and commands still ask. `acceptEdits` does not ask
before a write outside the workspace either, so that write never reaches a person: Nasiko's client
methods refuse it, and the agent is told it needs an approval. Codex's presets each bundle an approval policy that
would loosen the posture, so Nasiko does not switch them.

OpenCode's `auto_edit` is `build` with edits allowed (TECH-2026-019 §4). One agent cannot hold both
`edit: ask` (for `ask`) and `edit: allow`, so the ask posture adds a second primary agent,
`auto-edit` (`coding::proxy::opencode_ask_agents`): `build` with `edit: allow` and
`external_directory: ask`. OpenCode switches to it like any of its modes, with no restart. In it:

| Action | What happens |
|---|---|
| Read a file in the workspace | Allowed |
| Edit a file in the workspace | Allowed by OpenCode, no one is asked |
| Run a shell command | `bash: ask`; Nasiko's gate asks a person |
| Edit a file outside the workspace, `/tmp` included | OpenCode asks for the outside directory first (`external_directory`, an "other" request), and the gate asks a person |

`external_directory: ask` is there because OpenCode otherwise allows `/tmp` without asking. The
card for an outside edit names the directory OpenCode wants to reach, not the diff. A sandbox
started before the posture carried this agent does not advertise it, so `auto_edit` falls back to
`build` with a warning, where the gate asks before every edit instead.

**These seeds are checked against the real adapters** (`server/tests/real_adapter_approvals.rs`, run
with `--ignored`: each harness image in Docker, its model a scripted fake on the host, so no model key
is needed). For each of Claude Code, Codex and OpenCode:

- the seeded `mode_map` is applied for all four modes through the same `apply_session_mode` a turn
  uses, and the adapter ends up where the map says: Claude Code `plan`, `default`, `acceptEdits`,
  `bypassPermissions` (or `acceptEdits` with a warning, without failing, where the image runs as root and does
  not advertise it); OpenCode `plan`, `build`, `auto-edit`, `build`; Codex is never switched and every mode is accepted;
- the gate holds each mode on the agent's real requests: `plan` refuses a command without asking
  anyone, `ask` runs it only after a person approves (a rejection or a cancellation runs nothing),
  `auto_edit` still asks before a command, `auto` asks for nothing, and an "always" answer is turned
  into a one-time approval, so the agent asks again;
- Claude Code in `acceptEdits` under `auto_edit` writes inside the workspace without asking, still
  asks before a command, and does not ask before a write outside the workspace, which Nasiko's
  client methods refuse;
- OpenCode in `auto-edit` under `auto_edit`, in `/workspace`, writes there without asking, still asks
  before a command, and asks before writing to `/etc` or `/tmp`;
- Claude Code left in `acceptEdits` under `ask` still cannot write anything a person did not
  approve: its write reaches Nasiko's client methods and is refused.

The gate checks above ran Codex under the earlier `untrusted` posture. Codex's TRD postures were
checked on their own (`codex_read_only_on_request_*`, `codex_workspace_write_on_request_*` in the
same file), and they ask less than the gate's table expects, because `on-request` leaves the asking
to the model:
- under `read-only` (`plan`, `ask`) a patch and a command the model asks to escalate are put to a
  person, but a write the model does not escalate is never asked about: Codex's sandbox refuses it,
  or fails where the sandbox cannot start (it needs `bwrap` and unprivileged user namespaces, which
  Docker's default seccomp profile and Kubernetes' `RuntimeDefault` refuse);
- under `workspace-write` (`auto_edit`) a workspace edit runs unasked, as `auto_edit` wants, but a
  shell command runs unasked too, which `auto_edit` does not allow: such a command never reaches the
  gate.

Still unchecked live: what Claude Code's `ExitPlanMode` offers; how a call to an MCP gateway tool is named in a permission request (the names
the gate recognises come from the adapters' source); and that the web approval flow copes with several
approvals in one stream. The CLI's does: after an approval it keeps reading the stream the request
arrived on, and handled two approvals in one turn in a live check.

A seed that proves wrong is a data fix in `harness_catalog.mode_map`, with no release.

`agent:<id>` picks one of the agent's own modes. It is accepted only if the agent advertised that id
and the harness maps every Nasiko mode to a real agent mode (so the agent can always be put back:
Claude Code and OpenCode, not Codex). Until a turn has recorded what the agent advertises there is
nothing to check an id against, so a pick before the first turn is `409 agent_modes_unknown` rather
than stored unchecked. The id is read two ways, each in the direction that cannot loosen anything:
against the cap it counts as the most permissive Nasiko mode mapped to it, or `auto` if none is; the
gate holds it to the strictest mode mapped to it (Claude's `default` stands for `ask` and `auto_edit`,
and gates as `ask`), else to what its name says (`plan`/`read` as `plan`, `accept` as `auto_edit`,
`bypass` as `auto`, `default` as `ask`), else to `ask` (`dontAsk`, say). Codex's modes are listed but
not selectable.

**Mode events.** The stream carries `working` updates with `metadata.kind = "mode"` and one of:

```json
{ "event": "applied", "canonical": "plan", "agent_mode_id": "plan", "by": "user" }
{ "event": "switched", "agent_mode_id": "acceptEdits", "by": "agent" }
{ "event": "denied", "tool_call_id": "call-1", "tool_kind": "edit", "reason": "plan mode does not allow edit" }
```

`applied` opens a turn (`by` is `user` for a pick, `nasiko` for the `ask` default or a cap; a
`warning` appears when the result is not what was asked for). `switched` is the agent changing its own
mode, which can mean it now asks for less than the session's mode expects: the session's mode is
applied again at the next turn. `denied` is the gate refusing a call. An approval card gains a
`decision` object (`verdict`, `mode`, `action`) saying why a person is being asked.

## 5. CLI

```sh
nasiko harnesses                                  # list harnesses you can start a session on
nasiko session new --harness opencode             # open a session and start its sandbox (add --json for the raw object)
nasiko session new --harness opencode --repo https://github.com/acme/app.git
nasiko session new --harness opencode --mode plan # open it in a mode (plan, ask, auto_edit, auto); its sandbox starts set up for it
nasiko session show <id>                          # state, mode, sandbox, last turn, suspension, repo
nasiko session mode <id>                          # the mode, the cap on it, what can be picked, the agent's own modes
nasiko session mode <id> auto_edit                # pick the mode for the next turn (or agent:<id>)
nasiko session ls [--harness ID] [--state S] [--all] [--json]   # your sessions (--all follows every page)
nasiko session suspend <id>                       # stop the sandbox; chatting again resumes it
nasiko session rm <id> [--yes]                    # delete it (asks first); refused while a turn runs
nasiko chat --session <id>                        # chat in that session; the session picks the agent
nasiko chat --session <id> --mode ask "…"         # pick the mode first; it applies to this turn
```

An approval prompt shows what the agent wants to do (the command, or the start of the diff) and, when
a session mode is why you are being asked, which mode and what kind of action.

`chat --session` also shows **every** tool call as it happens, whether or not you were asked, each once
and with each fact when it first arrives (later events add lines and never repeat one):

```text
  ▸ Edit src/lib.rs (edit)
    where: src/lib.rs:12
    will do: modify src/lib.rs (+1 −1)
        + let x = 1;
    risk: low
    decision: allowed in auto_edit mode by the mode gate (Nasiko enforces it)
    status: in progress
    → completed
```

A call shows its name, title and kind; the files it touches; what it will do (the start of a diff, a
command and where it runs, the paths, a web request, an MCP tool's form, or the raw input); its risk and why;
for an MCP tool, the server, what the tool can do, whether it reaches outside the platform and whether the
server is trusted; who decided it could run, in which mode, and whether Nasiko could have stopped it; and
each status it moves through. What the agent sent is stripped of control characters before it reaches the
terminal. The web chat draws the same facts for each call (`ToolCallList`), but no web screen opens a harness
session yet. A call's result (the change as applied, terminal output) is not shown, and `chat --tui` does not
draw tool calls.

`session rm` answers "a turn is running; `nasiko session suspend <id>` first" when the server
refuses with `409`.

## 6. Idle policy and timeouts

A background reaper suspends a session only when all of these hold:

1. Its last turn ended more than `CODING_AGENT_IDLE_TTL_SECS` ago (or, if no turn has run, it was
   opened that long ago), with no live turn (a turn whose lease has lapsed counts as dead).
2. The sandbox's CPU stayed at or below `SESSION_CPU_QUIESCENT_MILLICORES` for a full
   `SESSION_IDLE_GRACE_SECS` window, measured inside the idle TTL. A busy sample restarts the window.
3. The sandbox made no model or MCP call for the session since the last turn.

The CPU read is the shim's whole process tree, so processes the harness started are counted (the
shim adopts them; section 2). A background process doing work keeps the session up; an idle one,
such as a dev server nobody calls, does not, and the suspend stops it. A sandbox started when the
session was opened and never used is suspended by the same rules.

A permission approval never holds an idle session up: it lives only as long as its turn (section
3), and a live turn already keeps the session out of the reaper's reach. The one approval that can
outlive its turn is one asked by a turn whose server replica stopped mid-turn; nothing can answer
it, and the session is suspended by the rules above like any other. Every suspend, whether the
reaper's, `POST /api/sessions/{id}/suspend` or a recovery, closes the approvals the session left
open, since the process that asked them is gone.

| Variable | Default | Meaning |
|----------|---------|---------|
| `CODING_AGENT_IDLE_TTL_SECS` | `900` | Idle time before a session is a suspend candidate. `0` turns suspension off. Sessions only: framework agents are parked by `AGENT_PARK_IDLE_SECS` ([Parked agents](AGENT_LIFECYCLE.md#parked-agents)). |
| `SESSION_IDLE_GRACE_SECS` | `120` | How long CPU must stay quiet. |
| `SESSION_CPU_QUIESCENT_MILLICORES` | `20` | CPU at or below this counts as quiet. |
| `SESSION_REAPER_INTERVAL_SECS` | `30` | How often the reaper scans. Clamped to 5-600. |
| `CODING_AGENT_TURN_LEASE_SECS` | `60` | How long a turn's lock on a session lasts without renewal. Bounds how long a crashed turn blocks the next one. |
| `CODING_AGENT_LEASE_HEARTBEAT_SECS` | `20` | How often a running turn renews its lease. |
| `AGENT_CALL_TIMEOUT_SECS` | `600` | Per-turn deadline. Also caps how long a turn waits for a human approval. |
| `SANDBOX_PROVIDER` | `docker` | Where sandboxes run. Docker is the only provider in this edition: `pod` and `harness-agent` are accepted but leave this edition with an unavailable provider that refuses every sandbox operation, so no turn can run; those providers come with other distributions. An unknown value fails startup, and so does the retired `shared-pod`, with a message naming `harness-agent` or `pod`. |
| `HARNESS_SHIM_MODE` | `env` | Read by the shim inside the sandbox, not by the server: `env` or `handshake` (section 8). Set by the provider on the sandbox, not by an operator. |
| `HARNESS_SHIM_LISTEN` | `0.0.0.0:7000` | Read by the shim: the address it serves on. The `--listen` flag wins. |
| `HARNESS_WORKSPACE` | `/workspace` | Read by the shim: the session's working directory and clone target. Must be absolute. The `--workspace` flag wins. |
| `HARNESS_IMAGE_PREFIX` | `nasiko/harness-` | Registry prefix of the harness images; override it to pull from a mirror. |

The server validates these at startup and refuses to boot when they conflict:

- `CODING_AGENT_IDLE_TTL_SECS` must be `0` or at least `SESSION_IDLE_GRACE_SECS`.
- `CODING_AGENT_TURN_LEASE_SECS` must be positive, and `CODING_AGENT_LEASE_HEARTBEAT_SECS` must be
  positive and at most half of it, so a live turn renews at least twice per lease.
- `AGENT_CALL_TIMEOUT_SECS` must not exceed 3600 (`SESSION_TOKEN_TTL_SECS`), the longest a turn
  may wait for a human approval.

## 7. Identity and credentials

A harness calls back into the platform: its model requests go to the platform's LLM router and its
tool calls go to the MCP gateway, both as the session's user. One token, the session's sandbox
token, makes that work. It names the session's agent, the user's own harness agent, so the router
and the gateway resolve the user's settings.

The per-sandbox token is placed in the sandbox environment (as `OPENAI_API_KEY`,
`ANTHROPIC_API_KEY` and `NASIKO_SESSION_TOKEN`, with `MCP_GATEWAY_URL` and
`MCP_GATEWAY_CONNECT_URL` alongside). It lives 30 days, is stored encrypted at rest so the sandbox
can be rebuilt, and is replaced when less than 24 hours remain. A replaced token reaches the
sandbox by stopping it before the turn starts it again: a provider whose resumed sandbox takes the
new environment suspends it, and one that fixes the environment when it creates the sandbox
(Docker) releases it, which keeps the workspace. It is revoked when the session is deleted, when the
sandbox is cleared, and when it is renewed. Treat it as readable by any process inside the sandbox,
including the code the harness runs.

The same token is the ACP MCP header the harness reaches the MCP gateway with. The harness keeps
its MCP connection from one turn to the next, so a credential of a single turn would leave every
later turn without tools; when the token is replaced, the sandbox is stopped first, so the harness
connects again with the new one. The gateway attributes each call to the turn it falls in.

It is signed with `AGENT_JWT_SECRET`. If it is unset, sessions cannot run: `GET /api/harnesses`
returns an empty list, `POST /api/sessions` answers `503` `harness_not_ready`, and the server logs
an error at startup while sessions are switched on. Rotating the secret invalidates every sandbox's token: the next
turn on each sandbox notices and replaces it, as above. The shim's WebSocket endpoint
(`/acp`) is authenticated with a per-sandbox bearer derived from the same secret.

### The profile

The harness images carry no model, provider or endpoint. On every turn the server renders the
session's *profile* — which model to ask the router for, and the harness-specific settings that
point it there — and sends it with the rest of the sandbox's configuration:

| Harness | What the profile sets |
|---------|-----------------------|
| OpenCode | `OPENCODE_CONFIG_CONTENT`: the router registered as an OpenAI provider on the Responses API (`nasiko`, `@ai-sdk/openai`: Chat Completions refuses tools for a model that only reasons) at `OPENAI_BASE_URL`, authenticated with `OPENAI_API_KEY`; `model` and `small_model`; `autoupdate: false`; and, when HITL is on or the session is held to a [mode](#session-modes) below `auto`, `edit`/`bash`/`webfetch` permissions set to `ask` |
| Codex | `~/.codex/config.toml` (Codex's default `$HOME/.codex`; `CODEX_HOME` is not set, so it follows the session's own HOME) naming the router as a Responses-API provider (`nasiko`) read from `OPENAI_API_KEY`, plus `model`. The approval flags (HITL, or a session mode below `auto`) stay on the command line and win over the file |
| Claude Code | `ANTHROPIC_MODEL` and `CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`; the router is reached through `ANTHROPIC_BASE_URL`/`ANTHROPIC_API_KEY` from the base env |

The model is the user's default LLM config (`/api/llm-configs`, the row with `is_default`; its
`model`, else its tier models in the router's own order), else the platform default
(`DEFAULT_PROVIDER`/`DEFAULT_MODEL`). Each harness speaks one provider dialect to the router
(OpenCode and Codex the OpenAI one, Claude Code the Anthropic one), and the router routes a
harness agent's calls by that dialect, so a model on another provider is not rendered: the platform
default is used when it is on the dialect, otherwise the harness keeps its own default and the
turn's failure says so. The profile is rendered per turn, so a changed config reaches a sandbox
on its next turn where the shim runs in handshake mode (it restarts the harness on a changed
configuration); an env-mode sandbox keeps the profile it was created with until it is released.

Files the profile needs on disk (Codex's `config.toml`) travel as `HARNESS_FILES`, a JSON array of
`{"path", "content", "mode"?}`, which the configure body turns into its `files` block; the shim
writes them (absolute paths, mode `0600` unless given) before every spawn and keeps the variable
out of the harness's environment. A leading `~` in a file path expands against the
session's `HOME` in both modes. Env values expand only in handshake mode (the configure body's
`env`); an env-mode child inherits the process environment unexpanded.

Two more variables carry the repository: `WORKSPACE_REPO` (the URL) and `WORKSPACE_REPO_TOKEN`
(the user's GitHub token, set only for `https://github.com/` repositories of a GitHub-connected
user). Like the sandbox token, the latter is readable by any process in the sandbox; the shim
keeps it out of the harness's environment and passes it to git only through a private,
short-lived `GIT_ASKPASS` file.

## 8. The shim

`harness-shim` runs inside every sandbox. It starts the harness's ACP command, serves the
command's stdio as a WebSocket at `/acp`, answers `GET /healthz`, and exposes a small control API.
Before a turn connects, the server uses that API to make sure the shim runs the settings this turn
wants.

### Two modes

`HARNESS_SHIM_MODE` selects where a session's settings come from.

| Mode | Settings arrive | Used by |
|------|-----------------|---------|
| `env` (default) | In the shim's process environment, set when the sandbox is created. The harness starts at once and the shim exits when it does. | Providers whose sandbox environment is chosen per sandbox, such as Docker |
| `handshake` | By `POST /control/configure`, after the sandbox is attached. The shim binds its port and answers `/healthz` first, and starts nothing until it is configured. | Providers that run several sessions in one pod under a supervisor (the per-user harness agent), whose pod is created before any of its sessions is known |

In handshake mode the configuration is held in memory only, so a resumed shim, a new process, is
configured again. If the harness process exits, a handshake shim keeps serving
(`child` reads `exited`) and starts it again on the next configure or restart.

The per-user harness-agent provider described here is not part of this edition; it comes with other
distributions. It gives each user one harness agent per harness: an agent of kind `harness` owned by
that user (named `harness-<harness id>`, never public and never shared; see section 1). The server
creates that agent when the user opens their first session of the harness; the provider never
creates it, and refuses a session whose user has none. The provider deploys it from the harness
image on the first acquire of one of its sessions. Its pod runs a pod-level supervisor
(`harness-supervisor`), and every session of that user and harness is a shim under it. Each session
gets its own directory in the agent's writable folder, which its shim serves as its workspace
(`--workspace` / `HARNESS_WORKSPACE`), and the server runs the ACP session there. When the pod has a
scratch area (`HARNESS_SCRATCH_ROOT`), each session also gets its own scratch directory in it,
`<root>/<sandbox key>`, the directory the server's env points at, and its `TMPDIR` is that
directory's `tmp/`, which the supervisor creates (node-local, and writable where the pod's root
filesystem is not). A release removes both. The supervisor does not confine a session to its
directories: the pod holds one user's sessions, so the pod is the isolation boundary.

The agent is parked as soon as none of its sessions runs (after each suspend or release, and a sweep
retries a park that failed), and woken by the next session start or turn; what was in the scratch
area goes with the parked pod. A message with a new `contextId` sent to that agent opens a session
on it (section 3). The platform deploys it: restarting or redeploying it through the agent lifecycle API, or uploading an
agent under its name, is refused with `409`.

### The control API

Control calls use the same port as `/acp`. A provider may put the sandbox behind a TLS endpoint with its
own CA; it then hands the server that CA with the attach, and the server trusts it for the WebSocket and
for every control call.

| Route | Purpose |
|-------|---------|
| `GET /healthz` | `200` `{"child": "waiting" \| "running" \| "exited", ...}`. In `env` mode a gone child is `503`; a handshake shim stays `200`. Never needs the bearer. |
| `POST /control/configure` | Handshake mode only (`409` in `env` mode). Body: `{"token": "<bearer>", "env": {..}, "workspace": {"repo", "token", "timeout_secs"} \| null, "files": [{"path", "content", "mode"?}], "env_hash": "<hex>"}` (`files` may be omitted). `204` when accepted. `400` for a body that does not parse, an empty `token`, or no harness command (neither `HARNESS_CMD` in `env` nor a default). `401` when a bearer is already set and the call lacks it. |
| `GET /control/status` | `200` with `mode` (`env` or `handshake`), `configured`, `env_hash` (the stored configuration), `running_env_hash` (what the live child was started with, `null` unless running), `child_generation` (spawn counter), `child` (`waiting`, `running` or `exited`), `evicting`, and `workspace` (the directory the shim serves; the server runs the ACP session there). |
| `GET /control/stats` | `200` with `processes` (`null` when `/proc` cannot be read, never `0`), `cpu_millicores`, `memory_bytes`, `sampled_at` and `evicting`, taken from the sandbox's own `/proc` for the shim's process tree. Works in both modes. On Linux the shim is a child subreaper, so a process whose parent exited (a backgrounded job whose shell exited, a server that daemonized itself) is re-parented to the shim and still counted. |
| `POST /control/restart` | Replaces the harness child, for a turn that ended while the child was blocked and may not answer the next prompt. `200` `{"child_generation": n}` once the new child is up; `409` while no child has been started yet; `500` `{"error": ...}` when the spawn failed (a handshake shim keeps serving); `503` while shutting down. |
| `POST /control/file` | `{"path"}`: one file's text, for exact diffs. `200` `{"state": "text", "text"}`, or `missing`, `binary {size}`, `too_large {size}` (over 1 MB). `400` for a path outside the workspace. |
| `POST /control/git-diff` | `{"paths"?}`: git's diff against `HEAD` (`-M`, untracked files as additions) of up to 20 paths (the control plane asks in requests of 20, up to 200 paths per call), or of every changed file when `paths` is empty or absent. `200` `{"state": "patch", "patch", "truncated"}` (1 MB cap) or `{"state": "no_repo"}`. |
| `POST /control/write-file` | `{"path", "content"}`: writes a file the agent asked Nasiko to write, creating its directories. `204`; `400` outside the workspace; `413` over 8 MB. |
| `POST /control/terminal/create` | `{"command", "args"?, "env"?: [{"name", "value"}], "cwd"?, "output_byte_limit"?}`: runs a command the agent asked Nasiko to run, with the harness's environment, in its own process group. A `command` with `args` runs as that program; one without is a shell line and runs under `sh -c` (Claude Code's adapter sends its `Bash` tool's whole command line that way). `200` `{"terminal_id"}`; `400` for a `cwd` outside the workspace; `429` past 32 terminals. |
| `POST /control/terminal/output` | `{"terminal_id"}`: `200` `{"output", "truncated", "stderr_lines", "exit_status": {"exit_code", "signal"} \| null}`. `output` is one stream in the order written, cut from the front past the limit (1 MB by default); `stderr_lines` are its 1-based lines that came from stderr. `404` for an unknown id. |
| `POST /control/terminal/wait` | `{"terminal_id"}`: waits up to 20 s for the command to end. `200` `{"exited": true, "exit_code", "signal"}`, or `{"exited": false}` while it runs; the server asks again. |
| `POST /control/terminal/kill` | `{"terminal_id"}`: SIGKILLs the command's process group; the terminal stays readable. `204`. |
| `POST /control/terminal/release` | `{"terminal_id"}`: kills it if it still runs and forgets it. `204`. |

Once a bearer is set, every route except `/healthz` needs `Authorization: Bearer <token>`; a missing
or wrong one is `401`. While none is set (an `env` shim without `HARNESS_SHIM_TOKEN`, or a handshake
shim before its first `configure`), requests are accepted without one. A repeated `configure` with the same `env_hash` changes
nothing. One with a different `env_hash` stores the new settings without touching a running child:
they apply on the next `POST /control/restart`, so configuring never interrupts a running turn. If
the child is gone, a configure starts it from the stored settings at once.

### The bearer

In `env` mode the bearer is `HARNESS_SHIM_TOKEN`, or none when unset. In handshake mode the first
`configure` claims it: the `token` in that call becomes the bearer, and from then on `/acp` and every
control route require it. The claim is atomic, so two simultaneous first calls cannot both win, and a
later `configure` carrying a different token is ignored (the bearer is never rotated). The server
derives the bearer from the session and `AGENT_JWT_SECRET`, so it can recompute it on any replica.

**Security note.** Until the first `configure`, whoever reaches the shim's port first sets the
bearer and the harness command (`HARNESS_CMD` in `env`). The shim has no other defence in that
window, so the sandbox's network isolation is the guard: only the platform's own path may reach the
port. Do not expose the port of an unconfigured handshake shim to anything else.

### What the server sends

Before every turn's WebSocket connect, the server reads `GET /control/status` and acts on it:

| Shim reports | Server does |
|--------------|-------------|
| `mode` is not `handshake` (an `env` shim, or an older shim with no `/control/status`, which answers `404`) | Connects as before |
| Not configured | `configure`, then connect |
| Configured with a different `env_hash`, child running | `configure`, then `restart`, then connect |
| Configured with a different `env_hash`, child not running | `configure`, then connect |
| Same `env_hash`, but the child runs an older one | `restart`, then connect |
| Same `env_hash`, child current | Connect |

After a `configure` or `restart` the server does not connect until the harness is running on the wanted
configuration: it polls `status` until `child` is `running` and `running_env_hash` equals the wanted
hash (or `child_generation` has reached the one the restart answered with), and fails the turn if
the child exits or the budget passes. The budget is 15 s, plus the repository clone timeout
(`WORKSPACE_CLONE_TIMEOUT_SECS`, default 300 s) after a first configure, because the shim clones before it
starts the harness. `restart` itself is synchronous: it answers only once the new child is spawned.

The configure body carries the env the turn would otherwise have set on the sandbox, except that
`WORKSPACE_REPO`, `WORKSPACE_REPO_TOKEN` and `WORKSPACE_CLONE_TIMEOUT_SECS` move into the
`workspace` block, so the harness's own environment never holds the git token, and `HARNESS_FILES`
moves into the `files` block. The `env_hash` is taken before that last move, so a changed file is a
changed configuration and restarts the harness. The shim clones the repository, then writes the
files, then starts the harness.

### Eviction

If the provider drains the node under a sandbox, it may signal the shim's process with `SIGTERM`. In
handshake mode the shim does not exit: it sets `evicting` (shown on `status` and `stats`) and keeps
relaying. A provider can also report `evicting` itself, for a pod that is being deleted. The
server's idle reaper suspends an `evicting` session at once, busy or not, unless a turn holds it. In
`env` mode `SIGTERM` ends the shim as before.

## 9. Limitations

- On a provider whose shim runs in `env` mode (Docker, pods), the profile and the HITL setting are
  frozen into a sandbox when it is created, so a change reaches an existing sandbox only after it
  is released and created again. Handshake-mode sandboxes pick them up on the next turn.
- The router routes a session's calls by the dialect the harness speaks and the config of the
  session's harness agent (one attached to it, else the user's default): a config on a provider of
  another dialect is not used, and the config overrides the model the harness asks for.
- Of the A2A methods, harness agents answer `message/send`, `message/stream` and the three task
  methods above. Task history (`tasks/list`) and push notifications are not supported.
- `tasks/resubscribe` on a replica that does not run the turn streams every chunk only while Redis
  is reachable (otherwise state changes and the final reply, polled from the row), never replays
  frames sent before subscribing, and `tasks/get` polling on the dispatch route counts against
  its rate limit.
- A [session mode](#session-modes) is a policy over what the agent says it is doing: the gate
  trusts a tool's kind and the paths it names, and compares paths as text. An agent that lies, or
  runs a tool it never asks about, is held by the sandbox, not by the mode. Forcing the agent to ask
  is what makes the gate see its actions at all.
- An MCP gateway tool is recognised in a permission request only by the name the harness gives it:
  Claude Code's `mcp__nasiko-gateway__<tool>` (its `_meta.claudeCode.toolName` or title) and OpenCode's
  `nasiko-gateway_<tool>`, plus whatever tool a `nasiko_call_tool` call names. Such a call is held to
  the tool's class (`server/src/coding/modes/mcp_call.rs`, `server/src/sessions/mcp_tools.rs`), the
  same class and mode the gateway applies: a read-only tool runs without asking, `plan` refuses a
  write or destructive tool, and where the mode asks, the person's approval in the permission request
  is handed to the gateway as a one-call approval (`nasiko_hitl::repo::grant_tool_approval_once`), so
  the gateway runs that call without asking again; an approval the gateway never used is retired when
  the turn ends. These names come from the adapters' source and have not been checked live (see the
  checklist above). A call named any other way (Codex's MCP calls, a Composio or system tool, which
  names no connector) is still an unknown tool: it asks a person below `auto`, and the gateway, which
  knows the session's mode, may ask again. The event stream reads a call's name the same way, so such a
  call is shown as any other tool (its arguments read as a command or a URL where they look like one), with
  no facts; a Composio or system tool is shown as the gateway's tool, with its arguments and no facts
  ([An MCP gateway tool's call](#an-mcp-gateway-tools-call)). The ACP `name` field of a tool call is not
  used to recognise a tool: nothing here has checked what an adapter puts in it.
- Claude Code's adapter implements only the legacy `session/set_mode`, whose reply is empty, so a
  switch there is confirmed only by the request succeeding.
- A rejection's note reaches the agent only with the session's next message, not when the rejection is answered: ACP has no
  text channel on a permission response. A rejection without a note, and the reason an approval was
  [not applied](#holding-an-approval-to-the-files-it-was-shown-for), are not carried to the agent at all.
- A cut diff's `full_url` serves the workspace's change now, and only while the session's sandbox runs; the call's own change
  and a proposal not yet applied are not stored anywhere (section 3, [Diffs in the stream](#diffs-in-the-stream)).
- Text, resource and raw-output blocks of a tool call (a file's contents a harness reads back, say) and a tool call's title and
  error message are not capped; only diffs, terminals and the approval question are. The broadcast behind `message/stream` and
  `tasks/resubscribe` keeps the last 256 frames whatever their size, so a lagging subscriber can hold a turn's worth of large frames in
  memory; it is bounded by frame size only once every surface is capped.
- A `Write` over an existing file whose new content is over 64 KB cannot be rebuilt as a `modify` from a read (it has no whole
  new text to rebuild from), so it stays an addition with an unread base. A move split across two of the shim's 20-path requests
  shows as a delete and an add.
- Only OpenCode, Claude Code and Codex ship.
