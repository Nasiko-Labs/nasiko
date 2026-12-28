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
background takes the steps a turn takes before it connects: the sandbox token, the env, `acquire`,
and, where the shim is configured over HTTP (`handshake` mode, section 8), its configuration. The
shim then clones the session's repository and starts the harness, before any message. The start waits
for the harness at most 15 seconds, and no longer for a clone: a shim still cloning goes on by
itself, so a long clone does not hold the session against a suspend, a delete or another session that
needs its room, and a first turn that comes before it is done waits it out. A shim that could not be
configured is logged, and the first turn configures it. The start then marks the row `running` and
gives up the lease without recording a turn. Under
the Docker provider the sandbox is the session's container; a provider that runs sandboxes in pods starts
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
- A message while the session already has a turn running is `409`. Wait for the turn to end, or
  steer it (below). A message that arrives while the sandbox of a just-opened session is starting
  waits for the start instead.

To add a message to the running turn instead, `POST /api/sessions/{id}/steer {text}` (owner only, text up to
100000 characters, 30 a minute per caller with the subagent stops). The request reaches the turn on whichever
replica runs it, the way a subagent stop does, and the turn sends its agent `_session/steering` with
`_meta.steering.idleBehavior = "promptRequired"`, an ACP extension the Claude Code and Codex adapters advertise
at `initialize` (`_meta.steering.supported`); OpenCode advertises none. Once the agent answers `injected` the
message is saved as a `user` message with `metadata.coding_agent.steered = {turn_task_id}`, the turn's stream
carries a `steered` event `{message_id, text}`, and the route answers `202 {data: {message_id, turn_task_id}}`;
the turn still ends with its prompt's one answer. `409 turn_not_running` means nothing took the message (no turn
runs, a start or a background phase holds the session, the agent found no turn running, or no answer came within
10 s): send it as a new message. `409 steering_unsupported` means the turn's agent does not advertise steering.
A turn on another replica records its refusal in Redis for the replica that asked, so the answer is the same
wherever the turn runs (while Redis cannot answer, it is `turn_not_running` after the 10 s).
`400 bad_text` means an empty or overlong text; `404 session_not_found` someone else's session or none
(`server/src/sessions/routes/steer.rs`, `server/src/coding/steering.rs`).

The response is an SSE stream. While the harness works, it carries `working` status updates
tagged with `metadata.kind` set to `message`, `thought`, `plan`, `tool`, `approval`, `mode`, `changes`,
`commands` (see [Commands](#commands)), `subagent` (see [Subagents](#subagents)), `steered` (above), `warning` or `error` (and, for one more release, the older `tool_call`, which carries a call's identity and
status only). A `tool` event describes a call: its name, title, kind and status, the files it touches, what
it will do, its risk, the MCP tool it goes to and who decided it could run, with secrets masked and long
values cut. A client that does not know a kind ignores it, and one that does need not wait for an approval
to show a call: the events exist for every call. A thought carries its text, and a `mode` update carries one
of the [mode events](#session-modes). Reply text arrives in further `working` updates, and the stream ends
with a terminal `completed` update that carries the full reply. A turn the harness ends itself as cancelled
(ACP stop reason `cancelled`: Codex's only "no" to a permission request aborts its whole turn) ends with
`canceled` instead, the same terminal update a [`tasks/cancel`](#tasks) produces, and `tasks/get` reports it
`canceled` too. A turn that has to wait for its sandbox opens with one more kind, `sandbox` (below).

When the turn ends, its reply is saved to the session's history (an `assistant` message, read with
`GET /api/chat/sessions/{id}/messages`), so a reload still shows it; a turn with no reply text saves none.
The reply is the agent's text chunks joined in order, with a paragraph break (`\n\n`) where a tool call,
a thought or a plan came between two of them: ACP sends the agent's separate messages as one run of
chunks, which would otherwise read as one sentence. The terminal `completed` carries the same text
(`server/src/coding/reply.rs`).
The saved reply also carries the turn's tool calls under `metadata.coding_agent`, the shape recorded
coding-agent chats use: `capture_policy` `metadata_only` and a `tool_calls` list, each call with its id,
name (masked as a `tool` event's title is), kind, status and timings, and no arguments, output or error
(`server/src/coding/turn.rs`). Beside them, `reply_offsets` says where in the reply each call came, by
call id, as an index into the reply counted in UTF-16 code units (a browser's string index), so a client
can show the turn's text and calls in the order they happened.
A skill load (Claude Code's `Skill` tool, which its adapter titles `Load skill: <name>`) is a call of
kind `skill` named by its skill, both in the stream's `tool` events and in the saved `tool_calls`
(`acp-client/src/skill.rs`, recorded in `claude-code/skills/skill_call.json`); the work log shows it as
its own row, the skill's name with a `skill` tag.

### Subagents

A harness session offers the agent ACP's `subagents` capability (`server/src/coding/subagents.rs`).
Claude Code's adapter then runs each subagent (its Agent/Task tool) as a session of its own, announced
on its parent with a `subagent_update`; OpenCode's pinned version does not (its subagents stay a `task`
tool call, below). The turn's stream reports:

- every event of a subagent's activity (`message`, `thought`, `plan`, `tool`, `approval`) as the turn's
  own, with `subagent` set to the subagent's session id. A subagent's text is never the turn's reply
  and carries no text part, and its calls get no older `tool_call` frame;
- a subagent's tool calls keyed `<subagent>:<call id>` in `tool_id` (sessions number their own calls);
- a `subagent` event whenever what is known of one changes: `id`, `parent_id` (`null` for the turn's
  own session, else another subagent's `id`), `parent_tool_id` (the call that launched it, in its
  parent's transcript; Claude's adapter hides that Agent/Task call unless a permission request showed
  it, so it may name a call no `tool` event showed), `title`, `role`, `state` (`running`, `idle`,
  `requires_action`, `unknown`), `stop_reason`, `error`, `model` (`{id, name}`), `started_at`,
  `ended_at`, `tool_calls` (a count), and `prompt` (the task it was given) and `report` (what it sent
  back), each cut at 8 KiB and sent only when it changed. A client keeps one record per `id`, takes an
  event's fields over its own, and keeps the `prompt` and `report` it holds when an event has none.

A subagent's permission request is held to the session's mode exactly as the turn's own is. Its card
and stored request name it in the question (`subagent: {id, title}`), the `approval` events carry
`asked_by: {id, title}`, and a `denied` mode event carries `subagent`. The saved reply keeps the
subagents under `metadata.coding_agent.subagents` (at most 50): the same fields, `reply_offset` (where
in the reply it started, for one the turn's own session announced), `tool_call_count`, and its first 100
tool calls masked as the turn's own are. Claude Code runs agents in the background by default: the
Agent call then returns at once, and the turn can end while the subagent still works. Codex's
`spawn_agent` children work on past their turn too.

#### Subagents that work on after the turn

When a turn's prompt is answered while any of its subagents is `running` or `requires_action`, the
turn ends for its client as any turn does (its reply saved, the terminal `completed` update), and that
update's `metadata.background_task_id` names a **background phase** that follows the subagents on the
turn's own connection to the harness (`server/src/sessions/background/`).
`HARNESS_BACKGROUND_MAX_SECS=0` turns background phases off: the turn then simply ends.

- The session stays held: its lease is renamed `bg:<background_task_id>` (before the turn's client
  is told the turn is over, so a message sent at once finds the phase) and renewed, so the idle
  reaper and the eviction that makes room leave it alone. `running_turn_id` does not name the
  phase, and `tasks/get` on the turn reports it `completed` with its own reply.
- A new message takes the session over. The phase is asked to hand it over (in process, or on the
  Redis channel `nasiko:session:<id>:background`: every replica listens on every session's channel
  through one pattern subscription, made again with a backoff whenever it drops). It lets a cycle of
  the agent's own under way close first (5 seconds at most), so none of it lands in the new reply,
  then stops listening, takes what was already at its connection, detaches before anything else (so
  nothing the shim hands over after that is lost), saves what it took, and gives the session up,
  recording `handed_over`. It answers none of the permission requests still waiting, and leaves
  their cards open: the shim hands the requests to the next connection, which takes the same cards
  up (their content as first shown, their answers held to the same files) rather than ask again, and
  an answer given in between reaches the agent at once. The message's turn then connects, adopts the
  subagents still at work and the terminals the phase left them, reads what waited for it, and
  prompts; its stream shows the subagents' news, and its own background phase carries them on when
  its prompt is answered. The message waits for the handover for at most one lease heartbeat and 10
  seconds (`CODING_AGENT_LEASE_HEARTBEAT_SECS`), asking again as it waits: a phase that did not give
  the session up by then (its replica cannot be reached without Redis) leaves the message refused
  (`409`, JSON-RPC `-32608`) with "background agents are still working on this session's last turn;
  wait for them to finish, then send the message again". Requests are never lost to each other: a
  phase keeps the strongest asked (a suspend's over a stop's over a message's) and every subagent
  asked to stop, each on its own.
- A suspend or a delete stops the work instead of being refused: the phase cancels every subagent
  at work and leaves once they are idle, or 5 seconds after (recording `stopped`), and the suspend
  or delete then proceeds. It waits as long as a message does, and answers `409 session_busy` when
  the phase did not make way by then. Deleting a harness agent asks every one of its sessions'
  phases first, then waits for each.
- Nothing stops the sandbox or restarts its harness while background agents work in it (a phase
  holds the session, or a launching reply records a subagent at work in the harness process the
  session was last recorded as held by, `background::is_running`). What can wait, waits, and the
  turn's `mode` event says so: a sandbox token that only nears its expiry is kept, a
  [posture](#session-modes) that loosens what the agent asks about, and a changed configuration
  (its model, its profile), which is not sent to a running harness. Each applies at the next turn
  that starts with no background agents at work. Forcing the agent to ask before it acts (a mode
  below `auto`, approvals turned on) is refused instead, never put off: `PUT /api/sessions/{id}/mode`
  and the approvals toggle on `PUT /api/agents/{id}` answer `409 background_running` ("stop the
  background agents first"), and a message whose session was set to such a mode before the work
  began is refused (`409`, JSON-RPC `-32608`, saying why). A token that cannot be used at all is
  replaced whatever runs.
- The session's mode applies to the work in progress: a subagent's permission requests, tool calls,
  file writes and commands are held to it as during the turn, and a mode picked while the phase runs
  (`PUT /api/sessions/{id}/mode`) applies within one lease heartbeat, under the agent's ceiling: the
  gate holds the next request to it and the harness's native mode is switched. What only a restart
  of the harness changes (its ask-before-acting settings, Codex's web search) waits for the next
  turn, and the `mode` event's warning says so.
- What the agent does on the root session with no prompt (Claude Code starts a cycle of its own when
  a background subagent ends, to read its report) is saved as an assistant message of its own, with
  `metadata.coding_agent.background = {task_id, origin}` (`origin`: Claude Code's
  `task-notification`, `agent` when the harness gave none).
- The reply that launched the phase keeps its subagents: its `metadata.coding_agent.subagents` is
  rewritten as they change (at most every 5 seconds) and when the phase ends, which also records
  `background_ended: {reason, at}` (`reason`: `done`, `handed_over`, `timed_out`, `idle` or
  `stopped`; `process`, the harness process it ran in; and `terminals`, the terminals it left to
  subagents still at work, each `{id, session}`, the session being the subagent that opened it).
  The reply records the harness process its subagents live in, `coding_agent.process`
  (`{boot_id, child_generation}`). Every write the phase makes is fenced on its lease: a phase that
  lost the session writes nothing. A reply with no text is saved when it has subagents, so there is
  one to keep them.
- The approvals and terminals of a subagent still at work are carried from the turn into the phase,
  which closes the approvals when it ends, and releases the terminals of every session but a subagent
  still at work; those of the turn's own session and of its finished subagents are closed when the
  turn ends, as before. An approval card waits at most an hour.
- The phase ends when every subagent is idle and the root is too. The root is never idle while one of
  its tool calls is open or it waits for a person's answer. Otherwise: Claude Code's root once a
  cycle it opened after the last subagent ended has closed (its usage report whose origin is
  `task-notification`), or after 5 minutes of silence if it starts none; Codex's once its thread
  reported `idle`; any other harness's after 15 seconds of silence once the subagents are idle. It
  also ends at `HARNESS_BACKGROUND_MAX_SECS` (default 8 hours), or after `HARNESS_BACKGROUND_IDLE_SECS`
  (default 30 minutes) with nothing from the root or any subagent and nobody asked anything: it stops
  listening and gives the session up, and the subagents go on working. A `tasks/cancel` of the turn
  that lands as it hands over stops the subagents (`session/cancel` to each), and the phase ends
  `stopped` once they are idle.
- The phase is an A2A task of its own, `background_task_id` (see [Tasks](#tasks)). The turn's
  stream names it at once, in a `working` frame with no message carrying
  `metadata.background_task_id`, before the turn drains, and again on its terminal frame.
  `tasks/resubscribe` on it streams its frames from any replica, the same coding frames a turn
  streams (its subagents' news tagged with them, approval cards under the phase's task id, the
  root's own cycles), each event's `seq` counted from 1 within the phase. It starts from what the
  turn's stream said of its subagents (when each started, its title, role, model and calls, and
  whose call each carried card was asked for), so nothing the phase says of one resets that, and a
  card the turn showed settles on the phase's stream as its subagent's. A new follower is replayed
  the phase's most recent frames first (512, at most 2 MB, kept by the replica that runs it; another
  replica reads them, then the rest, from the capped Redis stream `nasiko:turn:<id>:replay`), each
  frame once, in order. The first frame of each cycle of the agent's own that shows its work carries
  `metadata.background_cycle = {cycle_id, origin, started_at}` (`origin` is `null` there: Claude
  Code names it only as the cycle closes), and once the cycle is saved a frame of its own carries
  `metadata.background_cycle_ended = {cycle_id, message_id, origin}` (`message_id`, the assistant
  message it was saved as, `null` when nothing of it was kept). The stream ends with a `completed`
  frame whose `metadata.background_ended = {reason}`, after the phase has given the session up; a
  phase that lost the session records that end on its launching reply too. `GET /api/sessions/{id}`
  names the phase while it runs (`background`, section 4), and
  `POST /api/sessions/{id}/subagents/{subagent_id}/stop` stops one subagent. A running phase counts
  as one request in the server's in-flight gauge (`nasiko.server.http.inflight`); a stream of it
  served by the same replica does not count again.
- A replica that stops (SIGTERM) lets its phases go rather than end them: each stops listening,
  detaches as for a handover (the waiting requests unanswered, their cards, the root's own
  included, kept for the next connection), records on its launching reply what it left,
  `background_released: {at, process, terminals}` (every terminal still open, the root's own
  included, each with the session that opened it; and `stop_asked: true` when it was stopping its
  subagents, which the phase taken up again goes on doing), but no end, and gives the session up
  still named for the phase
  (`bg:<task id>`, nobody holding it). Its stream ends with no terminal frame. A cycle of the
  agent's own under way as it lets go is saved as far as it got, and the rest, read by the phase
  taken up again, is saved as a cycle of its own: a cycle that spans a release is two messages.
  The server waits for its phases to have let go at most 15 seconds, and never past what is left of
  `SERVER_SHUTDOWN_GRACE_SECS` (they began letting go when it began), before it exits. A phase
  whose replica died is left the same way, its lease lapsed.
- The reaper takes such a phase up again within one `SESSION_REAPER_INTERVAL_SECS`, on any replica
  (`server/src/sessions/reattach.rs`, `server/src/sessions/background/recovery.rs`): it takes the
  session as a turn does (fenced, so one replica acts), only while the session is still named for
  the phase (a turn that took it in between keeps it), and never a session whose phase or turn
  runs in its own process (a phase that missed its beats while the database was out of reach renews
  its lease at its next one); it renews the lease while it works. It asks the sandbox's provider
  only `status` and `attach` (a sandbox that is not running is never woken) and the shim only its
  `status`. When the shim runs the very harness process the launching reply names, a new
  connection adopts the subagents it recorded at work (and those of earlier replies it carried
  on), the terminals left them and the root, and the session's recorded modes, and listens: no
  `session/load`, no prompt, nothing configured or restarted. Just before it connects the lease is
  renewed, the session's mode recorded for the MCP gateway (`turn_mode`, as a turn records it), and
  a message, suspend or delete that asked for the session meanwhile is given it instead; the
  connection gets 15 seconds to open. The phase goes on as before, under the same task id, its
  caps counted from its start, its events numbered on past any `seq` a follower saw: the highest
  its replay stream holds, but never less than the milliseconds since the phase began (the stream
  expires after an hour with no frame and no phase renewing it, and a publisher can drop frames),
  so the numbers jump but never repeat, and a page that follows it again reads on. Otherwise it is
  recorded ended: `done` when nothing was at work (its own subagents and those it carried on),
  `timed_out` past `HARNESS_BACKGROUND_MAX_SECS`, `stopped` when its harness process is gone
  (another process or none recorded, the sandbox suspended, gone or not running, another child or
  run of the shim), its subagents at work there written `idle` with `stop_reason: "lost"`;
  `stopped` too, its subagents left as recorded, when no connection can ever be made for it (the
  session names no agent session or harness agent, no shim bearer can be made, the shim refuses it
  or offers no WebSocket), or none could be made within 10 minutes of when the phase was given up
  (a shim that does not answer is tried again at each pass until then). Until then the
  phase is still the session's: `tasks/get` reads it `working`, `tasks/resubscribe` follows its
  replay stream (and reads on there once it is taken up), the session's view names it, and
  `tasks/cancel` answers a retryable error. A message meanwhile takes the session as a free one:
  its turn records the phase `handed_over` and carries its subagents on, as any earlier turn's.
- A phase whose connection closes under it renews its lease once to tell why. Still its own: its
  harness or shim went, and it ends `stopped`. Lost (another holder took it up again, and the shim
  gave that holder the connection) or unknown: it writes nothing, closes no card and releases no
  terminal (they are the new holder's), and says nothing of an end while the session is still
  named for the phase, so no follower, here or reading the replay stream elsewhere, sees one.
- A suspend stops the harness process, and with it every subagent recorded at work in it: they are
  written lost as the suspend settles, and a phase given up there ended `stopped`. So does a turn
  ended by force after it ignored its cancel, whose harness is restarted (`tasks/cancel` below).

What the harness sent while no client was attached (the shim keeps it for the next connection) is
read by the next turn before its prompt goes out, so none of it becomes that turn's reply: the root's
text and calls are saved as a message of their own (`origin: backlog`), dated just before the new
message.

Subagents an earlier turn left at work (its phase ended at a cap, or gave the session up) belong to
the reply that launched them, and live in the harness process it ran in. The next turn's connection,
when it reaches that same process, adopts every subagent the session's launching replies last
recorded at work there, before anything reads it, so their traffic reaches it, and names them on
their permission requests. Those recorded at work in any other process (the harness restarted, the
sandbox was suspended, resumed, recreated or found gone) are gone with it: the turn writes them
ended, `idle` with `stop_reason: "lost"`, and nothing waits on them. Their news updates the reply that
launched them, never the new one, and only where something changed. They count as work for the new
turn: one still at work when its prompt is answered keeps it in a background phase, which carries
their approvals and terminals as any working subagent's, until they are idle or a cap ends it. The
terminals the last phase left them are the new turn's too: released when it, or its phase, ends with
their subagent no longer at work; a turn that fails or is cancelled leaves them, and their cards, to
the next connection. A command a request the shim hands over again started already is not run again
(the shim keys each terminal on the agent's request, `POST /control/terminal/started`).

A turn whose connection reaches the very harness process that holds the session (the shim's
`boot_id`, random per run of the shim, and `child_generation` both as the last connection recorded,
its harness running, and the shim's count of notifications it dropped, `evicted_notifications`,
unchanged) goes on with the agent session as it stands, without `session/load`: the load would only
replay the session's history, and while it does the root's own live activity cannot be told from it.
The record (the process, the drop count, the ACP session and its modes, which a mode switch needs)
is written after each connection, its modes again when the turn and its phase end
(`server/src/sessions/process.rs`, kept in the row's `runtime_handle`, which harness sessions do not
otherwise use; a suspend clears it). Another run of the shim (the sandbox restarted, resumed or
recreated), a restarted harness (a new configuration, a forced end), notifications dropped since
(the load's replay restates what they said), another ACP session, a shim that names no process, a
session whose last turn failed, or an agent that cannot load sessions (it gets a new session every
turn, as before) is loaded, or opened, as before.

A tool call whose input delegates to another agent (`subagent_type` with a `prompt` or `description`,
as OpenCode's `task` tool takes) carries `delegation: {description, agent}` on its `tool` event.

A subagent's whole transcript is not stored: its harness keeps one in the session's sandbox, and
`GET /api/sessions/{id}/subagents/{subagent_id}/transcript` reads it from there on demand
(`server/src/sessions/transcript/`), `subagent_id` being the `id` of its `subagent` events. It is the one
read of the harness's `home`, and only of that subagent's file, at a path built from the id, never one a
caller names:

- Claude Code: `home/.claude/projects/<cwd slug>/<ACP session>/subagents/agent-<agent id>.jsonl`. The
  adapter names the child session after the CLI's agent id (`<agent id>`, or `<agent id>:generation:<n>`
  for a later run of the same agent, which goes on in the same file); `<ACP session>` is the session's
  current one, so a subagent of an ACP session a failed `session/load` replaced is not found. Up to 32
  project folders are tried, the session's own (named after its folder, `s-<uuid>`) first.
- Codex: `home/.codex/sessions/YYYY/MM/DD/rollout-<time>-<thread>.jsonl`. The child session is
  `<root>:subagent:<thread>`; the thread id is a UUIDv7, whose time gives the day folder (that day in
  UTC, or one either side).
- OpenCode keeps its sessions in a SQLite database, which is not read: `404 transcript_unavailable`.

Each is read into one shape: `entries` of `{role: user | assistant, text?, tool_calls?: [{name,
input_summary, output_summary?, status: completed | failed | pending}]}`, the harness's own bookkeeping
and injected context left out, every text masked as tool output is ([Masking secrets](#masking-secrets))
and cut (a message at 32 KiB, a call's input at 2 KiB and its output at 4 KiB, with an ellipsis). At most
8 MiB of the file is read and 1 MiB of text, 1000 entries and 2000 calls answered; `truncated` says
something was left out.

#### Background tasks

Claude Code leaves work running past a reply as **background tasks**: its background shells (`Bash` with
`run_in_background`). Its adapter reports them through the `asyncTasks` extension, which the session
declares at `initialize` (`_meta.jetbrains.air = {version: 1, capabilities: ["asyncTasks"]}`,
`server/src/coding/client_methods.rs` `reports_async_tasks`; recorded in
`server/tests/fixtures/adapter_captures/claude-code/async_tasks/`). Declaring it makes the session an AIR
client, and an AIR client gets each adapter's AIR form of subagents: Claude Code's still announces them
with `subagent_update`, Codex's with `subagent_spawned` and `subagent_state_update`, which the client does
not read. So Codex is not asked, and its subagents show; its background commands come from its open
calls instead (its adapter reports them only when asked: `codex/async_tasks/`). Each call still open at
the answer is a task of the call's id (kind `shell`, named by its command), ended `completed`, or `failed`
for a failed call or a non-zero exit, when the call ends
(`codex/async_tasks/background_terminals_undeclared.json`). OpenCode has none: a command it puts in the background with `&` is a plain process that nothing
reports. So the web UI lists an OpenCode session's listening ports there instead ("Listening on :5173", from
`GET /api/sessions/{id}/ports`, read after each turn and when the agent map opens).

- The stream sends a `task` event whenever one changes, its whole record (`server/src/coding/tasks.rs`):
  `id`, `kind` (the adapter's `taskType`: `shell`, ...), `name` (masked as a tool title is; a Codex
  terminal's name is its command), `description`, `state` (`running`, `paused`, `completed`, `failed`,
  `stopped`, or `lost`), `tool_call_id` (the call that started it), `parent_id` (the subagent it was
  started in, else `null`), `started_at`, `ended_at`. A client keeps one record per `id`. The cycle the
  agent runs on its own when a task ends is no task (Claude Code reports it as one of kind `turn`).
- The reply whose turn started a task keeps it in `metadata.coding_agent.tasks` (at most 50, the same
  fields), rewritten as it changes, and `GET /api/sessions/{id}`'s `background.tasks` lists the running
  phase's.
- A running task is work, like a subagent at work: a turn answered while one runs goes on in a
  background phase, and so does a Codex turn answered with a call of its own still open (Codex keeps the
  call of a command it leaves running open until the command exits; each such call is that turn's task,
  and the phase gives the saved call and its task their final status). The phase stays while a task runs, and a
  running task counts as activity for `HARNESS_BACKGROUND_IDLE_SECS`; `HARNESS_BACKGROUND_MAX_SECS` still
  ends it. Claude Code starts a cycle of its own when a task ends, which the phase shows and saves as any
  cycle of its own; Codex says nothing.
- Nothing here stops a task: asked to stop, a phase stops its subagents and its tasks no longer hold it
  (ask the agent to stop one). A task a phase leaves running is carried to the next connection as a
  subagent is, its news written to the reply that started it, or written `lost` once its harness process
  is gone (a suspend, a restart).

### A turn that waits for its sandbox

A turn whose session's sandbox is not running (suspended, never started, still being started by the
open, or being suspended), or whose shim must be configured or its harness restarted (a new
[posture](#session-modes), token or profile), can wait
from seconds to minutes before the harness sees the message. The response does not wait with it: once
the turn knows it must wait, the stream opens with a `working` update tagged `metadata.kind =
"sandbox"`, data `{"event": "starting"}`, and the turn's own frames follow once the sandbox is up. A
client shows it ("Starting Codex…") and clears it on the next frame. A turn whose harness already runs
on the session's configuration sends none.

From then on a turn that cannot run ends that stream rather than answering with an HTTP status: an
`error` event, then the terminal `failed` update with the same text. Its `code`:

| `code` | Why | `retryable` |
|--------|-----|-------------|
| `session_limit` | The user's harness agent runs as many sessions as it may and all are in use: working, starting, or with files or an app preview used in the last few minutes (section 4). Stop a running turn or suspend a session, then send again | `true` |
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
Codex always runs with its own sandbox off, inside the session's sandbox, and below `auto` asks
before every patch and every command its image's rules do not allow (see
[session modes](#session-modes)). With HITL on, or with
a session mode below `auto`, OpenCode runs with its `edit`, `bash`, `webfetch` and `websearch` permissions set to `ask`, and Claude
Code asks by default; each permission prompt surfaces as a human-in-the-loop approval in the same
way it does for other coding agents on the platform. (On an `env`-mode sandbox the harness's own
ask-before-acting settings change only when the sandbox is created again; section 9.) An approval lives only as long as the turn that asked it. While the turn waits on it the turn is
live, which keeps the session from being suspended, for at most an hour (an unanswered approval is
then refused), within the turn's deadline `HARNESS_TURN_TIMEOUT_SECS`. When the turn ends (it
completes, reaches `HARNESS_TURN_TIMEOUT_SECS`, is cancelled, or loses the session), the approvals it
asked that nobody answered are closed, except those of a subagent that works on after the turn,
which its background phase closes when it ends ([Subagents](#subagents)). An answer given after that does not resume the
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

A message that is a `/` command carries no notes (see [Commands](#commands)); they wait for the next message
that is not one. The turn's telemetry keeps the message as the person sent it. The agent keeps working after a
rejection, so a note for a call it is still deciding about arrives a turn late; a note answered after its turn ended is `409` and
is lost. Only a coding agent's rejection is treated this way: another origin's `note` stays audit-only.

A yes is held to the files its diff was shown for, so "I approved this diff" stays true however long the
card waited: see [Holding an approval to the files it was shown for](#holding-an-approval-to-the-files-it-was-shown-for).

Only users drive harness sessions. An agent calling through the proxy cannot start a turn on one
(the request is refused with a JSON-RPC invalid-request error).

### Commands

A harness has `/` commands of its own (`/init`, `/review`, `/compact`, …). Its ACP adapter lists them
with an `available_commands_update` when a session opens or loads and again whenever they change, each
list replacing the last: Claude Code's adapter sends it right after `session/new`, OpenCode when a session
is opened or loaded and when its commands change.[^codex-commands] A list sent while no turn runs (after
`session/new` or `session/load`) is kept by the ACP client and reported at the start of the next turn, the
latest one only (`acp-client/src/connection.rs`); one sent during a turn is reported as it arrives.

- **Stored.** The turn driver keeps the latest list on the session row, `chat_sessions.available_commands`
  (migration `0148`, JSON), written only when it differs from the stored one and only while the turn holds
  the session (`server/src/coding/commands.rs`). An adapter that lists its commands only when a session
  opens is still known on every later turn and after a reload.
- **API.** `GET /api/sessions/{id}` and `GET /api/sessions` carry it as `available_commands`, a list of
  `{"name", "description", "hint"}` (`hint` is what to type after the name, `null` for a command that takes
  no input), empty until the agent lists any. A superuser's listing of another user's sessions leaves it
  empty (section 4).
- **Stream.** When a list reaches a turn, its stream sends a `commands` event with the usual envelope
  (`schema_version`, `seq`, `ts`, `session_id`, `turn_id`):
  `{"event": "commands", "commands": [{"name": "init", "description": "…", "hint": null}]}`. It is the
  whole list and replaces the client's.
- **Sent as typed.** A command is a message whose text starts with `/` (after leading spaces). The harness
  reads it from the start of the message: Claude Code's adapter from a leading `/`, OpenCode by splitting
  the message's text into the name and its arguments. So nothing is put before it: a harness turn's prompt
  is the person's own text (the agent proxy takes the message's first text part, dispatch joins its text
  parts with newlines; neither adds the organization policy, the current time, history or memory, which
  only ride a forwarded request), and the one thing a turn can add, the notes of rejected tool calls,
  is left out of a command and waits for the next message (`may_carry_feedback`,
  `server/src/coding/questions.rs`). The ACP client sends the prompt as one text block.

[^codex-commands]: Codex's adapter (`@agentclientprotocol/codex-acp` 2.13) has not been checked for a
list, so a Codex session's `available_commands` may stay empty; a `/` message is still sent to it as
typed.

### Masking secrets

What a session sends to clients and stores is a masked copy. These carry no secret that the masking
recognizes: a tool call's output (text blocks, embedded text resources, raw output), a terminal's command,
working directory and output, a tool call's title (for Codex a command's title can be the command line),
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
new file (`oldText: null`) whether or not it exists; Codex sends one diff per hunk of an update (the hunk's lines, context
included, under the path the file ends up at), a delete as its whole text going to nothing, and its own kind of each file in
`_meta.kind` (`add`, `delete`, `update`), which the card reads (`coding::args::DeclaredChange`): a declared delete is a delete, and
a declared update landing where none of the call's `locations` is the move of the file a location names, which Codex gives only in
its permission request and the ACP client folds into the call; OpenCode sends an `edit`'s `oldString` and `newString`. So a diff with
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

- **Paths.** `outside_workspace` is a path outside the session's own workspace folder, its own scratch folder
  and `/tmp` (so another session's folder in a shared pod is outside), or one that names no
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
  sandbox's harness process is restarted so the next turn starts clean; the restart stops the
  subagents an earlier turn left at work in it too, which are written lost). A permission approval the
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

A turn's [background phase](#subagents-that-work-on-after-the-turn) is a task too, its id the turn's
`background_task_id`:

- `tasks/get` is `working` while the phase holds the session (its `bg:` lease is live), and while
  the session is still named for it with no end recorded (its replica stopped or died, and the
  reaper takes it up again or records its end within one interval); then `completed`, with no
  status message (its cycles are messages of their own) and `metadata.background_ended = {reason,
  at}` as its launching reply records them; `failed` when nothing names it any more and no end was
  recorded. A turn that hands over to a phase reads `completed` from the moment it does.
- `tasks/cancel` stops every subagent still at work (`session/cancel` naming each, on the replica
  that holds the phase: in process, through the Redis channel, and the session row's cancel flag
  its heartbeat reads), after which the phase ends `stopped`. It answers at once with the Task
  `working`; the phase's stream says when it is over. An ended phase is `-32002`.
- `tasks/resubscribe` streams its frames as for a turn, its recent ones first; one that is over is
  `-32001`.

A page that reloads mid-turn learns the running turn's id from the session's `running_turn_id`
(`GET /api/sessions/{id}`, section 4) and resubscribes to it, and the running phase's from its
`background`. Only the running turn, the session's most recent finished turn and the phases its
replies launched are known. Any other task id,
and any task of another user's session, is `-32001` (TaskNotFound). JSON-RPC errors are returned
with HTTP 200, as for every other agent.

Poll through the proxy (`POST /api/agents/{id}`) or use `tasks/resubscribe`: the dispatch route
shares the 30-requests-a-minute A2A bucket with messages, so polling there competes with chat. The
proxy answers task methods without opening a flow or spending flow-guard budget.

The turn no longer depends on the `message/stream` connection, while its sandbox starts or after: if
that client disconnects, the turn keeps running (it can be re-attached with `tasks/resubscribe` or stopped with `tasks/cancel`)
until it finishes or reaches `HARNESS_TURN_TIMEOUT_SECS`.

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
| `POST /api/sessions/{id}/wake` | Start a suspended session's sandbox again without sending it a message, as opening a session starts it (the turn lease as `start:<id>`, `starting`, acquire, `running`); the answer is the session, as `GET` shows it | `202`, the session `starting` (or `running` when the start was quick); `200`, unchanged, when its sandbox is running already. A start that then fails says why in the session's `last_start_error` | `404` `session_not_found`, `409` `session_busy` with `runtime_state` (its sandbox is being started, by a start or a turn, or suspended), `403` `harness_sessions_disabled`, `502` `sandbox_error` (the start could not begin; the cause is logged), `500` |
| `GET /api/sessions/{id}/tools/{tool_id}/diff` | The whole of a cut diff (a `full_url`): git's diff against `HEAD` in the running sandbox, as it is now, of `?path=` (and `&old_path=` for a move), or of every changed file without it. `tool_id` is not looked up. `{tool_id, basis: "workspace", as_of, turn_running, files}`; [what it can say in each state](#diffs-in-the-stream) | `200` | `404` `session_not_found`, `409` `sandbox_not_running` (a suspended session is not woken), `409` `no_git_repo`, `502` `sandbox_error` |
| `GET /api/sessions/{id}/files?path=&auto=` | The Files panel: one directory's entries in the running sandbox, directories first, at most 2000 (`truncated` past that). `{path, entries: [{name, kind: file \| dir \| symlink \| other, size?, modified? (ms since the epoch), target_inside? (a symlink a read follows)}], truncated}`; `path` normalized, `""` the workspace, whose listing leaves out the harness's `home` and the staging folder of the repository's clone. Counts as activity on the session (section 6), unless `auto=1` (or `true`) says the page refreshes by itself | `200` | `404` `session_not_found`, `400` `bad_path`, `403` `path_forbidden`, `404` `not_found`, `409` `not_a_directory`, `409` `sandbox_not_running` with `runtime_state`, `502` `sandbox_error` |
| `GET /api/sessions/{id}/files/content?path=&auto=` | One file: `{kind: "text", content, version}` (`version` is the SHA-256 of its bytes, to save an edit against), or `{kind: "binary" \| "too_large", size}` for one that is not UTF-8 or is over 1 MiB. Not masked: it is what a save writes back. `auto` as above | `200` | as above, `404` `not_found` when there is no file |
| `PUT /api/sessions/{id}/files/content` | Save an edit `{path, content, version}`, written only if the file is still at `version` (`""`: only create a new file, with its directories). `{version}`, the file's new one. Logged with the session, path and size, never the content | `200` | as above, `409` `file_changed` with `current_version` (the file changed since it was read, `""` when it is gone, `null` when a directory is there; it is left as it was), `413` `file_too_large` (over 8 MiB), `400` `invalid_body` |
| `GET /api/sessions/{id}/files/download?path=` | A file's bytes, streamed: `Content-Type: application/octet-stream`, `Content-Disposition: attachment; filename*=UTF-8''…`, `X-Content-Type-Options: nosniff`, `Cache-Control: no-store`, so a browser saves it and never renders it | `200` | as above, `409` `not_a_file`, `413` `file_too_large` (over 100 MiB) |
| `GET /api/sessions/{id}/subagents/{subagent_id}/transcript` | One subagent's whole transcript, read from the harness's own files in the running sandbox (see [Subagents](#subagents)): `{harness, subagent_id, entries: [{role, text?, tool_calls?: [{name, input_summary, output_summary?, status}]}], truncated}`, masked and cut | `200` | `404` `session_not_found`, `400` `bad_subagent_id` (not an id the session's harness gives), `404` `transcript_not_found`, `404` `transcript_unavailable` (OpenCode), `409` `sandbox_not_running` with `runtime_state`, `413` `transcript_too_large` (over the shim's 100 MB), `502` `sandbox_error` |
| `POST /api/sessions/{id}/subagents/{subagent_id}/stop` | Stop one subagent: the agent is sent `session/cancel` naming it, on the connection that follows it (the session's background phase's or its running turn's, on whichever replica holds it), if it is at work there; its own news then says it stopped. Told from what follows the session and the subagents its replies keep: while a phase or a turn follows it, one no reply keeps yet is asked about too (a turn's own are kept only once it ends, a phase's at most every 5 seconds). `202` means handed to this replica's phase or turn, or published where another replica listens. 30 a minute per caller | `202 {data: {subagent_id, state: "stopping"}}` | `404` `session_not_found`, `400` `bad_subagent_id` (empty, or over 256 characters), `404` `subagent_not_found` (no reply keeps it and nothing follows the session), `409` `subagent_not_running` (recorded ended), `409` `subagent_unreachable` (recorded at work but nothing follows it now: a phase that ended at a cap left it; reachable again once the session's next turn connects), `503` `stop_not_delivered` (nobody can have heard it: Redis down, or no replica listening, and the holder elsewhere), `429` |
| `POST /api/sessions/{id}/preview/{port}` | Open the app listening on `port` in the running sandbox as an [app preview](#app-previews): `{url}`, the preview's entry URL on an origin of its own, to open within 60 s, once. Counts as activity on the session | `200` | `404` `preview_off` (`PREVIEW_BASE_DOMAIN` unset), `400` `bad_port` (not 1024-65535), `404` `session_not_found`, `409` `sandbox_not_running` with `runtime_state` (a suspended session is not woken), `502` `sandbox_error` |
| `GET /api/sessions/{id}/ports` | The ports listening in the running sandbox that a preview can open: `{ports: [{port, address}], preview_enabled}`, in port order, 1024 and up, never the shim's, the supervisor's or one the harness itself listens on; empty where the sandbox cannot tell (not Linux, or a shim from before the route). Not activity, so a page may poll it | `200` | `404` `session_not_found`, `409` `sandbox_not_running` with `runtime_state`, `502` `sandbox_error` |
| `GET /api/sessions/{id}/modes` | The harness's own [modes](#session-modes), which can be picked, the one the session runs in, and the cap on it | `200` | `404` `session_not_found`, `500` |
| `PUT /api/sessions/{id}/mode` | Pick the session's mode `{mode}`: one of the harness's own modes (`agent:<id>` or its bare id) or a level name (`plan`, `ask`, `auto_edit`, `auto`); takes effect at the next turn | `200` | `400` `unknown_mode` `unknown_agent_mode` `mode_unsupported_harness`, `403` `mode_above_ceiling`, `404` `session_not_found`, `500` |
| `GET /api/harness-agents/{id}/modes` | The modes a **new** session on the caller's own harness agent would offer, before any session exists: the same view as `GET /api/sessions/{id}/modes` for a session that picked nothing (the web's New chat picker). The pick then rides on the web's chat create, `POST /api/chat/sessions` with `mode`, checked like `PUT …/mode` and stored on the row, so the first turn runs in it | `200` | `404` `agent_not_found` (someone else's, gone, or not a harness agent), `500` |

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
start (opening the session starts it, in both shim modes), so source never passes through the control
plane. A user who has connected GitHub clones
private `github.com` repositories with their own token; every other repository is cloned
anonymously, and a failed clone is reported in the first turn and retried the next time the
sandbox starts. The clone lands in a staging folder, `/workspace/.nasiko-clone`, and is moved into
the workspace once it is complete: a folder the workspace already has is merged with the repository's,
and a file it already has is kept, never overwritten; a `.git` of the workspace's own is kept whole,
never merged into. Nothing is moved into the workspace's top-level
`home` (the harness's `HOME`) or `.nasiko-clone`, whatever the repository holds under those names. Two markers in that
folder say how far it got: `cloning`, from before `git clone` starts until everything is moved in, and
`cloned`, once `git clone` is done. When the session is suspended meanwhile, the next start finishes a
move cut short (both markers) and makes a clone cut short again (`cloning` alone), also when a file was
saved in the workspace in between. A staging folder without `cloning` is only removed. After a clone
that failed, the retry is made only while the workspace is still empty. The Files panel does not show
the staging folder.

`home` lies inside the repository's worktree, so the shim adds `/home/` and `/.nasiko-clone/` to the
repository's `.git/info/exclude`, after the clone and before every start of the harness (a repository
made in the workspace later is covered from the next start). Lines already in the file are kept.
`git status` and `git add -A` then leave both folders alone, and so does a harness that snapshots the
workspace through git. A workspace whose `.git` is a link or a file is left as it is.

Suspend answers `204` when there is nothing to do (no sandbox, or already parked). It answers
`409` while a turn is using the session; a turn that starts during the suspend wins. A background
phase (subagents at work after the last turn) is stopped first, then the sandbox is suspended
([Subagents that work on after the turn](#subagents-that-work-on-after-the-turn)).

During a turn, every edit, delete or move that finishes is followed by `git diff HEAD` of its files
in the sandbox, and the turn's stream sends a `changes` event: the files that now differ from `HEAD`
(`op`, `added` / `removed`, hunks, cut to the [caps](#diffs-in-the-stream)) and the paths that no longer do (only when git's answer
covered every path asked and was not cut; otherwise a `changes_incomplete` warning says the list may be missing files). A client merges them by `path` into
its "Changes" panel, one entry per file however often it was edited. Each `changes` event says its
`source`: `git`, or, in a workspace that is no git repository, `agent`, when the panel takes the
call's own diff as the agent sent it (exact where its file was read; nothing ever leaves the panel). Nothing is stored; after a
reload the route above gives the workspace's change as it is then, while the sandbox runs.

**Files and commands the agent asks Nasiko to handle** (TECH-2026-019 §4, §7;
`server/src/coding/client_methods.rs`). ACP lets the client offer to write files and run commands for
the agent (`fs/*`, `terminal/*`). Nasiko offers them to Claude Code only. Its earlier adapter
(`claude-code-acp` 0.16.2) routed its `Read`, `Write`, `Edit` and `Bash` tools through them; the one
the image ships now (`claude-agent-acp` 0.115.1) runs Claude Code's own tools in the sandbox and calls
none of them, so no shipped harness uses them today ([Approval enforcement per
harness](#session-modes) says what holds Claude Code instead). They stay, and hold an agent that does
use them as below. Codex and OpenCode do their own work (Codex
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
session that picked no mode runs in its harness's default mode. The tool call that embeds the terminal gets its `terminal` block filled (`command`,
`cwd`, `output` as one stream with `stderr_lines`, `exit_code` or `signal`, `truncated`; a later `tool`
event replaces the block with the same `terminal_id`), and the call a decision applied to gets
`authorization {decision, mode, decided_by, enforced: true}`, where `decided_by` is `"person"` when an
approval let it through and `"mode_gate"` otherwise.

Delete answers `409` while a turn (or a suspend) holds the session; a running turn is never
killed, so suspend first. A background phase is stopped first, as for a suspend. `DELETE /api/chat/sessions/{id}` on a harness session is the same delete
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
`HARNESS_AGENT_MAX_SESSIONS` at once, or fewer where the provider limits a user further), a session
that cannot start because that workload is full makes room: the user's least recently used session
there that is idle by the reaper's signals (no turn using it and no background phase named on it,
CPU at or below `SESSION_CPU_QUIESCENT_MILLICORES`, no model call since its last turn) and whose
sandbox is running is suspended, its files kept, and the start is tried again, up to 8 sessions for
one start. A session whose files or app preview a person used in the last 5 minutes (what counts:
[section 6](#6-idle-policy-and-timeouts)) is not suspended for this; an older use only puts it later in the order (`server/src/sessions/room.rs`). The CPU is a rate over at least the shim's 2 s sampling
window, so it can still cover a turn that has just ended, or be missing; when that alone kept every
session from being suspended, the server waits 2.5 s and looks at them once more.
When no other session qualifies the turn is refused. The workload is found full only when a session's sandbox is started, by which time its turn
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
    "available_commands": [],
    "last_turn_state": null,
    "last_start_error": null,
    "created_at": "2026-12-02T09:00:00Z"
  }
}
```

`GET /api/sessions/{id}` adds `background`: `null`, or while a [background
phase](#subagents-that-work-on-after-the-turn) runs, `{task_id, since, subagents: [{id, parent_id,
title, agent_type, model, state, started_at, ended_at}]}`, from its `bg:` lease and its launching
reply's subagents as last rewritten (`since` is when that reply was saved, `null` for the moment
before; `parent_id` is the subagent that launched it, `null` for one the root launched; `model` is
`{id, name}`; `state` is `running`, `requires_action` or `idle`). The other views leave it out.

`desired_mode` is the [mode](#session-modes) the user picked (`plan`, `ask`, `auto_edit`, `auto` or
`agent:<id>`), `null` until they pick one. `running_turn_id` is the A2A task id of the turn running
now, which `tasks/resubscribe` and `tasks/cancel` take (section 3); `null` when no turn runs, while
the open starts the sandbox included. `title` is the session's chat title: `Coding session` until its first
message names it. `available_commands` is the agent's latest list of `/` commands (`{name, description, hint}`,
see [Commands](#commands)), empty until it lists any. `last_turn_state` is how the last finished turn ended,
`completed`, `failed` or `canceled` (what `tasks/get` reports for it), `null` before any. `last_start_error` is
why the last start of the sandbox by an open or a wake failed, as the code a turn's stream error carries
(`session_limit`, `session_busy`, `not_configured`, `start_failed`), `null` when it did not and once a later
start or turn has begun. A superuser's listing
of another user's sessions leaves `running_turn_id` and `title` `null` and `available_commands` empty, as it
leaves out the repository; it keeps `last_turn_state` and `last_start_error`, which are state. `GET /api/sessions/{id}` returns the same object. Someone else's session is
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

### App previews

An agent that starts a dev server in its sandbox (Vite on 5173, Next on 3000, ...) can be watched
at work: the session's owner opens the app in a browser through Nasiko.

**The origin rule.** The previewed app is code an agent wrote, so it never runs on the dashboard's
origin. Each preview is an origin of its own, `<session>-<port>.<PREVIEW_BASE_DOMAIN>`: the label is
the session's sandbox id as 32 hex digits, a dash and the port
(`0f3c2a549d1e4b7a8c6f2e5d4a3b1c09-5173.preview.example.com`). A request for any host on the preview
domain is answered by the preview alone, before routing (`server/src/sessions/preview/`): no API route,
page or asset of the dashboard is served there, and none of its layers (its CSP, CORS) applies. A host
on the domain that is not exactly a preview's is a `404`. The dashboard trusts a preview with nothing:
its session cookie is host-only and `SameSite=Strict`, so a browser never sends it to a preview host,
a preview origin is not in `CORS_ALLOWED_ORIGINS` (startup fails when one listed is under the preview
domain), and a cookie-authenticated write from a preview origin is refused like any other cross-origin
write.

**Getting in.**

1. The dashboard asks `POST /api/sessions/{id}/preview/{port}` (owner-only, the sandbox running) and gets
   `{"data": {"url": "https://<label>.<domain>/__nasiko_preview/enter?t=<ticket>"}}`.
2. The browser opens that URL. The ticket is good for 60 s and once (spent in Redis); it names the
   user, the session and the port, signed (HMAC-SHA256) with a key derived from `AGENT_JWT_SECRET`.
3. The preview host trades it for a pass cookie, then redirects to `/`. The cookie is host-only,
   `Path=/`, `HttpOnly`, `SameSite=Lax`, 8 hours, and `Secure` with a `__Host-nasiko_preview` name over
   HTTPS (`nasiko_preview` over plain HTTP); it names the same user, session and port, so it opens that
   preview and no other.
4. Every other request on the host needs a valid pass (else `401` "Open the preview from Nasiko"). The
   user must still own the session (`404` otherwise) and its sandbox must be running (`409`; a preview
   never wakes a sandbox), and the request is relayed to the sandbox's shim, `/preview/{port}/<path>`,
   reached as every control call is (the provider's routing headers, the shim's bearer). WebSocket and
   other upgrades (a dev server's hot reload) are relayed byte for byte. Each request counts as activity
   on the session (section 6), and so does an upgraded connection while it is open, for up to 8 hours,
   so a session being previewed is not suspended. It ends as soon as either side closes.

**What passes.** To the app: the browser's request with its path, query, body and cookies, less the pass
cookie, its `Authorization` and its connection headers. The shim sends it to `localhost:<port>` (IPv4
loopback, then IPv6) with `Host: localhost:<port>` and, when there is one, `Origin: http://localhost:<port>`,
so a dev server's host and origin checks pass; a redirect the app makes to its own `localhost` address
comes back as a path. To the browser: the app's answer, less its connection headers and any `Set-Cookie`
with a `Domain` other than the preview's own host (one for the wider domain would reach other previews),
plus `X-Robots-Tag: noindex`. Redirects are the browser's to follow, and bodies pass as sent.

**Setting it up.** `PREVIEW_BASE_DOMAIN` names the domain (unset: previews are off, the route answers
`404 preview_off`). A bare value is served over `https`, or `http` for a `localhost` domain; an
`http://` or `https://` prefix says it outright. Include the port the browser reaches the server on
when it is not the scheme's default.

- Locally, `PREVIEW_BASE_DOMAIN=preview.localhost:<the server's port>` (`preview.localhost:8082` for a
  server on 8082): browsers resolve every `*.localhost` name to the loopback, so nothing else is needed.
- In production, `PREVIEW_BASE_DOMAIN=preview.app.example.com` needs a wildcard DNS record
  (`*.preview.app.example.com`), a wildcard TLS certificate for it, and an edge (load balancer, ingress,
  Caddy) that sends every `*.preview.app.example.com` host to the server with the `Host` header kept.
  Prefer a registrable domain of its own (`example-preview.dev`), as code hosts do: a preview then
  shares no site with the dashboard, and a cookie the app's script sets for the parent domain can only
  reach other previews. A dashboard cookie scoped with a `Domain` that covers the preview domain would
  reach every previewed app: keep the dashboard's cookies off it.
- The pass cookie is `SameSite=Lax`, so a browser stores and sends it for a top-level page: open a preview
  in its own tab or window. An `<iframe>` works only where the preview domain is the same site as the
  dashboard (and the dashboard's CSP `frame-src` allows it).

### Session modes

A session runs in one of its harness's own modes, under the harness's own names (below). Each counts
as one of four Nasiko levels, and the level is what is enforced. The levels form a ladder from the
least an agent may do on its own to the most: `plan` < `ask` < `auto_edit` < `auto`.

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

{ "mode": "agent:acceptEdits" }
```

```json
{ "data": { "desired": "agent:acceptEdits", "mode_id": "acceptEdits", "effective": "auto_edit", "applies": "next_turn", "warnings": [] } }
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
`mode` names one of the harness's modes, as `agent:<id>` or its bare id (stored as `agent:<id>`),
or is a level name (`plan`, `ask`, `auto_edit`, `auto`, for CLI and A2A callers), which stands for
the harness's mode at that level and is stored as the name; a harness with no mode at that level
refuses it (`400 mode_unsupported_harness`). A bare name is read as a level name first: on Codex,
`auto` is Full access (`agent-full-access`). A level name is kept as
the name, for CLI and A2A compatibility: a harness has at most one mode per level, so the name
always reads back as the same mode. The modes are known without a turn, so a session can be opened
in one (`POST /api/sessions` or `POST /api/chat/sessions` with `mode`).

A pick stored before the tables reads by the same rules: `agent:<id>` naming one of the harness's
modes runs in that mode at its own level (so a stored `agent:build` on OpenCode now runs at `auto`,
where it used to be gated as `ask`; storing it already took a ceiling of `auto`, and none was
released), a level name runs in the harness's mode at that level or the nearest stricter one, and
an id the harness has no mode with runs at the strictest level, `plan`, with a warning.

```http
GET /api/sessions/4f0c6c1e-…/modes
```

```json
{
  "data": {
    "modes": [
      { "id": "plan", "name": "Plan", "description": "Create a plan before making changes", "level": "plan", "default": false, "selectable": true, "reason": null },
      { "id": "default", "name": "Manual", "description": "Always ask before making changes", "level": "ask", "default": true, "selectable": true, "reason": null },
      { "id": "acceptEdits", "name": "Accept edits", "description": "Automatically accept all file edits", "level": "auto_edit", "default": false, "selectable": true, "reason": null },
      { "id": "bypassPermissions", "name": "Bypass permissions", "description": "Accepts all permissions", "level": "auto", "default": false, "selectable": true, "reason": null }
    ],
    "current_mode_id": "acceptEdits",
    "desired": "agent:acceptEdits",
    "effective": "auto_edit",
    "ceiling": "auto",
    "canonical": [
      { "mode": "plan", "enabled": true },
      { "mode": "ask", "enabled": true },
      { "mode": "auto_edit", "enabled": true },
      { "mode": "auto", "enabled": true }
    ],
    "agent_modes": [
      { "id": "plan", "name": "Plan", "description": "Create a plan before making changes", "selectable": true, "counts_as": "plan" },
      { "id": "default", "name": "Manual", "description": "Always ask before making changes", "selectable": true, "counts_as": "ask" },
      { "id": "acceptEdits", "name": "Accept edits", "description": "Automatically accept all file edits", "selectable": true, "counts_as": "auto_edit" },
      { "id": "bypassPermissions", "name": "Bypass permissions", "description": "Accepts all permissions", "selectable": true, "counts_as": "auto" }
    ],
    "current_agent_mode_id": "acceptEdits",
    "warnings": []
  }
}
```

`modes` are the harness's own modes, each with the `level` it counts as and whether it can be picked
(a mode above the cap has `"selectable": false, "reason": "above_ceiling"`); `current_mode_id` is the
one the session runs in, the pick or the harness's default, held under the cap. `effective` is that
mode's level, which Nasiko enforces; Nasiko's gate runs for every session. The other fields are
derived for older clients (the CLI): `canonical` says which level names can be picked (`reason`
`above_ceiling`, or `mode_unsupported_harness` for a level the harness has no mode at),
`agent_modes` lists the same modes as `modes` with `counts_as` for their level, and
`current_agent_mode_id` is the adapter mode the agent last reported being in. `warnings` explains a
result that is not exactly what was asked for. `GET /api/harnesses` lists each harness's `modes`
too (`id`, `name`, `description`, `level`, `default`).

**A session that never picked** (`desired_mode` is `null`; every session opened from the web chat
or over A2A, which carry no mode) runs in its harness's default mode: Claude Code's Manual (`ask`),
OpenCode's `auto-edit` and Codex's Workspace access (both `auto_edit`). Held under the cap like a pick, a
default above it runs in the loosest mode at or below it: OpenCode and Codex have no mode at `ask`,
so an agent capped at `ask` (or with its HITL flag on and no cap) runs their `plan` mode. An agent
runs unrestricted only in a session picked into a mode at `auto`. A harness Nasiko has no modes for
(one that is not Claude Code, Codex or OpenCode) runs in `ask` and can be held to nothing but
`auto`, so it runs only in a session picked into `auto`.

**The cap.** An administrator can limit the highest mode a session on an agent may use:
`PUT /api/agents/{id}` with `"max_session_mode": "plan" | "ask" | "auto_edit" | "auto"`, or `null` to
clear it (workspace admins only, a superuser or `role = 'admin'`, both to set and to clear: a cap a
member who owns the agent could lift would not be one; an update that leaves the field out keeps it). With no cap, a session can be picked into any
mode its agent's own configuration allows: `auto`, or `ask` while the agent's HITL flag is on (a
HITL agent stays at `ask` until an administrator raises its cap to `auto_edit` or `auto`). This
replaced TECH-2026-019 §3's "`auto` is off until an administrator allows it" (2026-12-08): in `auto`
everything the agent does runs inside the session's sandbox, its gateway tools included, and a
workspace admin who wants `auto` off on an agent caps it. A pick above the ceiling is
`403 mode_above_ceiling`; a cap lowered
afterwards holds the session down at its next turn, with a warning: a picked mode the cap no longer
allows runs in the loosest mode the cap does.

**How a mode is enforced.** Nasiko can only gate what an agent asks about, so three things work
together:

1. *The agent is forced to ask.* A session held to a mode below `auto` (or by HITL) has its
   sandbox created with the agent in its ask-everything posture (the profile's OpenCode
   `permission` rules, Claude Code's default). For those two the posture is the same for every mode
   below `auto`, so switching between them (`ask` to `auto_edit`, say) never restarts the harness.
   Codex asks by its own mode, which the adapter switches per turn with no restart: its image
   patches the adapter's modes (`agents/harnesses/codex/patch-modes.mjs`) so that Read-only and
   Workspace access run Codex with its own sandbox off and `untrusted` approvals, and Full access
   with its sandbox off and `never`:

   | Nasiko | Codex mode | Codex sandbox | Codex approvals |
   |---|---|---|---|
   | `plan` (and `ask`, which it has no mode at) | `read-only` | off (`danger-full-access`) | `untrusted` |
   | `auto_edit` | `workspace-write` | off (`danger-full-access`) | `untrusted` |
   | `auto` | `agent-full-access` | off (`danger-full-access`) | `never` |

   Codex's own sandbox is off in every mode: the session's sandbox is where its commands, installs
   and edits run. Codex's sandbox cannot start there (it needs `bwrap` and unprivileged user
   namespaces, which Docker's default seccomp profile and Kubernetes' `RuntimeDefault` refuse), so
   in the adapter's own Read-only and Workspace access every command failed inside it. Under
   `untrusted` Codex 0.172 asks before every patch and before every command no exec-policy rule
   allows: it has no safe list of its own there. The image therefore carries one, as Codex's own
   rules (`agents/harnesses/codex/read-only.rules`, installed in `/etc/codex/rules`, Codex's system
   layer, outside the session's `HOME` and root-owned): `ls`, `cat`, `head`, `tail`, `wc`, `pwd`,
   `nl`, `stat`, `which`, `grep`, `git status`, `git rev-parse`, and `git branch --list` /
   `--show-current` run unasked in every mode, `plan` included (the gate allows reads in every
   mode). A rule matches a command's leading words and cannot exclude a flag that comes later, so
   only commands no flag makes run a program or write are there. Left out: `find` (`-exec`,
   `-delete`), `rg` (`--pre` runs a program on every file), `sed` (`-i`, and its `w` and `e`
   commands), `tree` (`-o` writes), `file` (`-C` writes a compiled magic file), and `git diff`,
   `git log` and `git show` (`--output` writes, and they run the pager, diff and textconv programs a
   repository's config names); each asks, and `plan` refuses it. The repository's `.git` is kept
   from the agent like its home (below), so the config `git status` reads is not the agent's to
   change unasked. A rule matches only a command Codex can split into plain words: a redirect, a
   substitution or a variable leaves the line unmatched, and every command of a pipeline or `&&`
   chain must match.
   Everything else reaches the gate. The adapter's fourth mode, Auto review, is not offered: there
   Codex's own model answers its approval requests. To refuse a request Codex offers only `cancel`,
   which also ends its turn (the turn ends `canceled`, above).

   What a Codex session is started with is its web search (`coding::proxy::CodexPosture`): Codex's
   built-in web search never asks, so the config object the profile sets turns it off whenever the
   session asks before acting (below `auto`, or while the agent's HITL flag is on). Codex reads it
   when it starts, so switching a Codex session between `auto` and any other mode restarts Codex as
   below; switching among `plan`, `ask` and `auto_edit` does not. Opening a session starts its sandbox, so a session opened with `mode`
   (`POST /api/sessions`) has the posture from the outset. A sandbox made before the session needed
   it (an unpicked session, or one in `auto`, that is then held below `auto`, or a Codex session
   moved across `auto`) gets it on the first turn that needs it, without losing its
   files (`chat_sessions.sandbox_posture` records the posture a sandbox was started with: `ask`, or
   `codex:web-search-off` / `codex:web-search-on`; a sandbox with none recorded, or one from Codex's
   earlier adapter, `codex:<sandbox>:<approval>`, gets the posture applied on its next such turn,
   and `ask_posture` is still written for older replicas):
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
   Claude Code's image keeps every command asked about and its modes that never ask off (its
   managed settings, below), OpenCode's ask-before-acting settings come from how its sandbox was
   started, which no native mode undoes, and Codex asks in every mode below Full access.

**Approval enforcement per harness** (`server/src/coding/modes/{gate,operation,approvals}.rs`). The
three adapters ask differently, and the gate reads each in its own shape (checked against their
source at the pinned versions, and Claude Code's and Codex's against their recorded requests:
`claude-agent-acp` 0.115.1, `@agentclientprotocol/codex-acp` 2.13 with Codex 0.172, OpenCode 1.19.5):

| | Claude Code | Codex | OpenCode |
|---|---|---|---|
| How it asks | `canUseTool`: `kind` `execute`, `edit` or `fetch`, `rawInput` = the tool input (`Bash {command}`, `Write {file_path, content}`, `Edit {…old_string, new_string}`), `locations` | a command: `kind` `execute`, `rawInput` = `{command: "<line>", cwd}`; a patch: `kind` `edit`, title "Edit files", the files it starts from as `locations`, no `rawInput` (the diffs it streamed just before, which name where each file ends up, are added by the client, below) | `permission.asked`: `kind` from the permission name, `rawInput` = its metadata (`{command, cwd}`, `{filepath, diff}`, `{files: […]}`, `{url}`, `{query}`) |
| Who runs it | Claude Code itself | Codex itself | OpenCode itself |
| What makes it ask | its default mode, switched to every turn, and the image's managed settings (`agents/harnesses/claude-code/managed-settings.json`): a session starts in `default`, every `Bash` command is asked about (`ask: ["Bash"]`, even one Claude Code reads as harmless), and `bypassPermissions` and Claude Code's own `auto` are off | its mode, switched to every turn, as the image patches it (above): `untrusted` approvals below Full access (every patch, and every command the image's rules do not allow), its own sandbox off, and `web_search: "disabled"` in its `CODEX_CONFIG` (Codex's web search never asks) | `permission: {edit, bash, webfetch, websearch: "ask"}` (`edit` covers edit, write and apply_patch) |

- *One reading of every request.* `rawInput` is normalized into one operation (a command, a file
  write or replacement, a set of file changes, a fetch), and the gate takes the stricter of what the
  ACP `kind` and what the operation say. `rawInput` can only tighten a decision: a shell command an
  adapter labels `read` is still held as a command, and an unusual `rawInput` never loosens what the
  kind says. An edit labelled `edit` with a path inside the workspace goes through unasked in
  `auto_edit`, whichever harness sends it.
- *Every file a change touches, where it ends up included.* ACP sends a permission request's tool
  call as an update to the call, so the client (`nasiko-acp-client`, `tool_calls.rs`) hands the gate
  the request with the diffs the call streamed before it when the request carries none of its own.
  Codex asks about a patch with only the files it starts from; where a moved file ends up is in its
  diff. A file change whose request carries no `rawInput` to read it from must show, in its diffs,
  where every file it names ends up (as many distinct diff paths as locations,
  `coding::modes::action::hides_a_destination`); otherwise it counts as reaching outside the
  workspace, so `auto_edit` puts it to a person and `plan` refuses it. A move out of the workspace,
  a move whose diff was too large to send (1 MiB), and a request that came before its call's diffs
  are all asked about.
- *The harness's home and the repository's `.git` are not the workspace.* The harness's `HOME` is
  `<workspace>/home` (the images set `HOME=/workspace/home`; a harness agent's sessions share that
  one, beside their folders and so outside every workspace), and its settings, credentials and rules there decide what the
  harness asks about: Claude Code's permission rules, Codex's exec-policy rules (`~/.codex/rules`),
  OpenCode's config. The shim clones the session's repository into the workspace itself, so its
  `.git` is `<workspace>/.git`, whose config and hooks name programs git runs (`git status`, which
  Codex runs unasked, included). The gate counts both as outside the workspace
  (`sessions::turn::kept_from_agent`, `WorkspaceRoots::set_excluding`), so a write there asks in
  `ask` and `auto_edit` and is refused in `plan`, whichever harness makes it.
- *One time only.* Every adapter offers a standing permission it would remember and act on without
  asking again (Claude Code's and OpenCode's "always", Codex's `accept_execpolicy_amendment`, which
  would add an allow rule to `~/.codex/rules`, and `allow_for_session`). The gate never answers with one: a person's "always" reaches the
  agent as its `allow_once` option, and below `auto` a request that offers no one-time option is
  refused.
- *Where Nasiko carries it out.* All three apply their own edits and run their own commands in the
  sandbox, so the answer to the permission request is the enforcement point: they act only on an approval (a rejection, a
  cancellation or an option they never offered reads as "no" in each adapter), and the sandbox
  bounds what they can reach.

**Each harness's modes.** Which modes a harness offers, the level each counts as, and the adapter
mode a turn switches the agent to are code (`coding::modes::harness_modes`), not catalog data
(`harness_catalog.mode_map` is no longer read): a mode's level decides what an agent may do unasked,
and the adapter is pinned in the harness's image, so the two change together. The gate never reads
the adapter's own mode, only the session's level, so an adapter mode the table does not know
loosens nothing. A turn compares what the adapter advertises with the table: an advertised mode no
row switches to (Claude Code offering `bypassPermissions`, which means the image's managed settings
are not in force) is logged as a warning; a mode the table switches to that the adapter does not
advertise is logged at debug, since that is expected at times (OpenCode's `auto-edit` exists only
under the ask posture). A level with no adapter mode to switch to (the agent left where it is) is
"no switch": the posture and the gate already implement it.

| Harness | Mode id | Name | Level | Switches the agent to |
|---------|---------|------|-------|-----------------------|
| Claude Code | `plan` | Plan | `plan` | `plan` |
| | `default` (default) | Manual | `ask` | `default` |
| | `acceptEdits` | Accept edits | `auto_edit` | `acceptEdits` |
| | `bypassPermissions` | Bypass permissions | `auto` | `acceptEdits` |
| OpenCode | `plan` | plan | `plan` | `plan` |
| | `auto-edit` (default) | auto-edit | `auto_edit` | `auto-edit` |
| | `build` | build | `auto` | `build` |
| Codex | `read-only` | Read-only | `plan` | `read-only` |
| | `workspace-write` (default) | Workspace access | `auto_edit` | `workspace-write` |
| | `agent-full-access` | Full access | `auto` | `agent-full-access` |

The names and descriptions are what each pinned adapter advertises (OpenCode names its agents by
their id), Claude Code's Bypass permissions aside: its adapter does not offer it (below).

Claude's `auto_edit` is its own `acceptEdits`, as TECH-2026-019 §4 maps it: edits inside the
workspace go through without anyone being asked, and commands still ask. A write outside the
workspace is asked about, and `auto_edit` puts it to a person. Claude's Bypass permissions (`auto`) is `acceptEdits` too
(migration `0149`; it was `bypassPermissions`): the image turns off `bypassPermissions` and Claude
Code's own `auto`, and in Nasiko's `auto` the gate approves whatever Claude Code still asks about. Codex's
Read-only and Workspace access behave alike inside Codex (both ask, as patched); what differs is the
level the gate holds them to. Its Auto review (`agent`) is advertised but not offered, and not
logged as drift (`HarnessModes::withheld`); the image starts the adapter in Workspace access
(`INITIAL_AGENT_MODE`), where a turn puts it anyway.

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
the stricter `plan` with a warning.

**These modes are checked against the real adapters** (`server/tests/real_adapter_approvals.rs`, run
with `--ignored`: each harness image in Docker, its model a scripted fake on the host, so no model key
is needed). For each of Claude Code, Codex and OpenCode:

- each of the harness's modes is applied by its level through the same `apply_session_mode` a turn
  uses, and the adapter ends up where the table says: Claude Code `plan`, `default`, `acceptEdits`,
  `acceptEdits`, its image offering neither `bypassPermissions` nor its own `auto`; OpenCode `plan`, `auto-edit`, `build`; Codex `read-only`, `workspace-write`, `agent-full-access`;
- the gate holds each mode on the agent's real requests: `plan` refuses a command without asking
  anyone, `ask` runs it only after a person approves (a rejection or a cancellation runs nothing),
  `auto_edit` still asks before a command, `auto` asks for nothing, and an "always" answer is turned
  into a one-time approval, so the agent asks again;
- Claude Code in `acceptEdits` under `auto_edit` writes inside the workspace without asking, still
  asks before a command, and asks before a write outside the workspace, which `auto_edit` puts to a
  person;
- OpenCode in `auto-edit` under `auto_edit`, in `/workspace`, writes there without asking, still asks
  before a command, and asks before writing to `/etc` or `/tmp`;
- Claude Code asks about every command, `echo` included, in `default` and in `acceptEdits`, and
  none of its writes or commands reaches Nasiko's client methods. Left in `acceptEdits` under `ask`
  it would write inside the workspace without asking, and nothing reaches Nasiko to refuse it (its
  earlier adapter's writes did, and were refused): every turn switches it back to the mode the table
  names, and "allow all edits during this session", the answer that would leave it there, reaches it
  as a one-time approval.

Codex (`codex_*` in the same file, its image built from `agents/harnesses/codex`) is also checked for
what its patched modes and rules leave to the gate:
- in Read-only under `plan`, the image's read-only commands (`ls`, `cat`, `tail`, `head` with `wc`,
  `grep` piped to `nl`) run without a permission request, while a redirect, `rg`, `git diff` and
  `sed -n` ask and are refused;
- a patch's request names only the files it starts from, and reaches the gate with the diff Codex
  streamed for it: a move out of the workspace is put to a person in `auto_edit` (and not made when
  refused), a move within it is not;
- a write into the harness's home (`/work/home` there, a rule file under `.codex/rules`) or the
  repository's `.git` (`.git/config`) is put to a person in `auto_edit` and refused in `plan`;
- Codex's web search is offered to its model only in Full access.

Still unchecked live: what Claude Code's `ExitPlanMode` offers; how a call to an MCP gateway tool is named in a permission request (the names
the gate recognises come from the adapters' source); and that the web approval flow copes with several
approvals in one stream. The CLI's does: after an approval it keeps reading the stream the request
arrived on, and handled two approvals in one turn in a live check.

A mode that proves wrong, or an adapter upgrade, is a change to `coding::modes::harness_modes`
together with the image that pins the adapter.

**Mode events.** The stream carries `working` updates with `metadata.kind = "mode"` and one of:

```json
{ "event": "applied", "canonical": "ask", "mode_id": "default", "mode_name": "Manual", "agent_mode_id": "default", "by": "user" }
{ "event": "switched", "agent_mode_id": "acceptEdits", "by": "agent" }
{ "event": "denied", "tool_call_id": "call-1", "tool_kind": "edit", "reason": "plan mode does not allow edit" }
```

`applied` opens a turn (`by` is `user` for a pick, `nasiko` for the harness's default mode; a
`warning` appears when the result is not what was asked for). `canonical` is the level Nasiko holds
the turn to, and `mode_id` / `mode_name` the harness's own mode it counts as (absent for a harness
with no modes of its own). A `denied` for a subagent's call carries `subagent`. `switched` is the agent changing its own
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
   opened that long ago), with no live turn (a turn whose lease has lapsed counts as dead), and its
   workspace was last used from the Files panel more than that long ago too. Listing a folder,
   reading, saving or downloading a file, reading a subagent's transcript, opening or using an
   [app preview](#app-previews), and waking the sandbox all count. A listing or a read the page makes
   by itself (`auto=1`) does not, so a page merely left open is not use. A preview's upgraded
   connection (a dev server's hot reload) counts while it is open, for up to 8 hours. They are recorded on
   the session (`last_activity_at`) at most once a minute, or once per half the TTL when that is
   shorter, so someone browsing without a pause always counts as active. They are recorded with the
   TTL at `0` too, for the sessions suspended to make room (section 4). A woken session's idle
   time therefore starts at the wake.
2. The sandbox's CPU was then seen at or below `SESSION_CPU_QUIESCENT_MILLICORES` for the whole
   `SESSION_IDLE_GRACE_SECS`, counted from the reaper's first quiet sample after the idle TTL has
   passed. A busy sample restarts the window. A session, used or not, is therefore suspended no
   sooner than the TTL plus the grace, and never on one reading.
3. The sandbox made no model or MCP call for the session since the last turn.

The CPU read is the shim's whole process tree, so processes the harness started are counted (the
shim adopts them; section 2). A background process doing work keeps the session up; an idle one,
such as a dev server nobody calls, does not, and the suspend stops it. A sandbox started when the
session was opened and never used is suspended by the same rules.

A live background phase holds the session, so the reaper leaves it alone. Subagents a phase left
at work when it ended at a cap are held up by the same rules as any work: their model calls are
the session's (a session-token call is counted to the session's newest flow), and their tools'
CPU is the sandbox's. One that waits on a person, or on something outside the sandbox with no
model call for the idle TTL (an MCP call, a sleep), does not hold the session up: the suspend
stops it, writes it lost and closes its card. Each pass first takes up again, or records ended, the
background phases whose replica stopped or died (section 3), so one taken up again holds its
session before the idle pass looks.

A permission approval never holds an idle session up: it lives only as long as its turn (section
3), and a live turn already keeps the session out of the reaper's reach. The one approval that can
outlive its turn is one asked by a turn whose server replica stopped mid-turn; nothing can answer
it, and the session is suspended by the rules above like any other. Every suspend, whether the
reaper's, `POST /api/sessions/{id}/suspend` or a recovery, closes the approvals the session left
open, since the process that asked them is gone.

| Variable | Default | Meaning |
|----------|---------|---------|
| `CODING_AGENT_IDLE_TTL_SECS` | `900` | Idle time before a session is a suspend candidate. `0` turns suspension off. Sessions only: framework agents are parked by `AGENT_PARK_IDLE_SECS` ([Parked agents](AGENT_LIFECYCLE.md#parked-agents)). |
| `SESSION_IDLE_GRACE_SECS` | `120` | How long CPU must be seen quiet once the idle TTL has passed. |
| `SESSION_CPU_QUIESCENT_MILLICORES` | `20` | CPU at or below this counts as quiet. |
| `SESSION_REAPER_INTERVAL_SECS` | `30` | How often the reaper scans. Clamped to 5-600. |
| `CODING_AGENT_TURN_LEASE_SECS` | `60` | How long a turn's lock on a session lasts without renewal. Bounds how long a crashed turn blocks the next one. |
| `CODING_AGENT_LEASE_HEARTBEAT_SECS` | `20` | How often a running turn renews its lease. |
| `HARNESS_TURN_TIMEOUT_SECS` | `28800` | A harness turn's deadline (8 hours), 1-86400. |
| `HARNESS_BACKGROUND_MAX_SECS` | `28800` | The longest a turn's background phase listens to subagents that work on after it ([Subagents](#subagents)). `0` turns background phases off. |
| `HARNESS_BACKGROUND_IDLE_SECS` | `1800` | How long a background phase listens with nothing from the root or any subagent and nobody asked anything. |
| `AGENT_CALL_TIMEOUT_SECS` | `600` | How long a message waits for its session's sandbox to be started by the open (section 2). Every other agent call's budget; not a harness turn's. |
| `SANDBOX_PROVIDER` | `docker` | Where sandboxes run. Docker is the only provider in this edition: `pod` and `harness-agent` are accepted but leave this edition with an unavailable provider that refuses every sandbox operation, so no turn can run; those providers come with other distributions. An unknown value fails startup, and so does the retired `shared-pod`, with a message naming `harness-agent` or `pod`. |
| `HARNESS_SHIM_MODE` | `env` | Read by the shim inside the sandbox, not by the server: `env` or `handshake` (section 8). Set by the provider on the sandbox, not by an operator. |
| `HARNESS_SHIM_LISTEN` | `0.0.0.0:7000` | Read by the shim: the address it serves on. The `--listen` flag wins. |
| `HARNESS_WORKSPACE` | `/workspace` | Read by the shim: the session's working directory and clone target. Must be absolute. The `--workspace` flag wins. |
| `HARNESS_IMAGE_PREFIX` | `nasiko/harness-` | Registry prefix of the harness images; override it to pull from a mirror. |

The server validates these at startup and refuses to boot when they conflict:

- `CODING_AGENT_IDLE_TTL_SECS` must be `0` or at least `SESSION_IDLE_GRACE_SECS`.
- `CODING_AGENT_TURN_LEASE_SECS` must be positive, and `CODING_AGENT_LEASE_HEARTBEAT_SECS` must be
  positive and at most half of it, so a live turn renews at least twice per lease.
- `AGENT_CALL_TIMEOUT_SECS` must not exceed 3600 (`SESSION_TOKEN_TTL_SECS`): an exec coding
  agent's turn carries a token of that lifetime.
- `HARNESS_TURN_TIMEOUT_SECS` must be 1-86400; with `HARNESS_BACKGROUND_MAX_SECS` above `0`,
  `HARNESS_BACKGROUND_IDLE_SECS` must be positive and at most it; and the wait for a sandbox to start,
  a turn and its background phase (`AGENT_CALL_TIMEOUT_SECS` + `HARNESS_TURN_TIMEOUT_SECS` +
  `HARNESS_BACKGROUND_MAX_SECS`) at most 86400: the session's sandbox token is renewed only when a turn
  starts, and only within a day of its expiry (section 7), so a longer run would have its model and
  tool calls refused part-way through.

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
| Codex | `CODEX_CONFIG`: one JSON object the adapter puts over Codex's config files, naming the router as a Responses-API provider (`nasiko`) read from `OPENAI_API_KEY`, plus `model`, and `web_search: "disabled"` while the session asks before acting (HITL, or a session mode below `auto`). Codex's approvals are its mode, switched per turn; Codex 0.172 refuses `approval_policy = "untrusted"` as a config setting. `~/.codex/config.toml` is never written: it is the user's own, shared by their sessions in a harness agent (`CODEX_HOME` is not set) |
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

A session runs the model its owner picked for the chat (`PUT /api/chat/sessions/{id}/model`) when
the key grant covering the agent offers it (the pick is the grant's hint for which of its models to
run), still held to the harness's dialect above, and the effort they picked (`low`, `medium` or
`high`). Codex takes the effort as `model_reasoning_effort` in its `CODEX_CONFIG` object, and Claude Code as
`CLAUDE_CODE_EFFORT_LEVEL`; it is written only when a pick was made. OpenCode has no effort setting
the platform can write for the config it renders, so a chat on it offers none. Without a grant, the
session runs the config's model as before. The model list and efforts the chat offers are filtered
to match: only models on the harness's dialect, and efforts only for Codex and Claude Code.

Files a profile needs on disk (no harness's profile has any now) travel as `HARNESS_FILES`, a JSON array of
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
(`--workspace` / `HARNESS_WORKSPACE`), and the server runs the ACP session there. All of them run with
one `HOME`, `home` beside those directories, as on the user's own machine: a skill, a plugin or a
setting added in one session is there in the others, and what the platform sets per session travels
by env ([the profile](#the-profile)). When the pod has a
scratch area (`HARNESS_SCRATCH_ROOT`), each session also gets its own scratch directory in it,
`<root>/<sandbox key>`, the directory the server's env points at, and its `TMPDIR` is that
directory's `tmp/`, which the supervisor creates (node-local, and writable where the pod's root
filesystem is not). A release removes both, and leaves the shared `HOME` with what the harness recorded
there about the session. The supervisor does not confine a session to its
directories: the pod holds one user's sessions, so the pod is the isolation boundary.

The agent is parked as soon as none of its sessions runs (after each suspend or release, and a sweep
retries a park that failed), and woken by the next session start or turn; what was in the scratch
area goes with the parked pod. A message with a new `contextId` sent to that agent opens a session
on it (section 3). The platform deploys it: restarting or redeploying it through the agent lifecycle API, or uploading an
agent under its name, is refused with `409`.

A Files panel route names a path relative to the workspace, or under `/workspace/` (in a shared pod,
also under the session's own `/workspace/s-<uuid>/`, as the agent writes it). The server
decides what may be named before the shim is asked: `..` and paths elsewhere are `400 bad_path`, and
the harness's `home` (its settings and credentials), the staging folder of the
repository's clone (`<workspace>/.nasiko-clone`) and anything in them are `403 path_forbidden`; a
listing of the workspace leaves both out. The routes never wake a suspended sandbox: `409 sandbox_not_running` carries
the session's `runtime_state`, `parked` for one `POST …/wake` starts and `starting` for one already
starting. Every call goes to the shim's control API below, through the same control address as the
other control calls.

### The control API

Control calls use the same port as `/acp`. A provider may put the sandbox behind a TLS endpoint with its
own CA; it then hands the server that CA with the attach, and the server trusts it for the WebSocket and
for every control call.

| Route | Purpose |
|-------|---------|
| `GET /healthz` | `200` `{"child": "waiting" \| "running" \| "exited", ...}`. In `env` mode a gone child is `503`; a handshake shim stays `200`. Never needs the bearer. |
| `POST /control/configure` | Handshake mode only (`409` in `env` mode). Body: `{"token": "<bearer>", "env": {..}, "workspace": {"repo", "token", "timeout_secs"} \| null, "files": [{"path", "content", "mode"?}], "env_hash": "<hex>"}` (`files` may be omitted). `204` when accepted. `400` for a body that does not parse, an empty `token`, or no harness command (neither `HARNESS_CMD` in `env` nor a default). `401` when a bearer is already set and the call lacks it. |
| `GET /control/status` | `200` with `mode` (`env` or `handshake`), `configured`, `env_hash` (the stored configuration), `running_env_hash` (what the live child was started with, `null` unless running), `child_generation` (spawn counter), `boot_id` (random per run of the shim: with `child_generation`, which harness process a connection reaches, so a turn on the same one skips `session/load`), `evicted_notifications` (how many notifications the shim dropped while no client read), `child` (`waiting`, `running` or `exited`), `evicting`, and `workspace` (the directory the shim serves; the server runs the ACP session there). |
| `GET /control/stats` | `200` with `processes` (`null` when `/proc` cannot be read, never `0`), `cpu_millicores` (the rate over a window of at least 2 s; `null` while there is none yet, never `0`), `memory_bytes`, `sampled_at` and `evicting`, taken from the sandbox's own `/proc` for the shim's process tree. Works in both modes. On Linux the shim is a child subreaper, so a process whose parent exited (a backgrounded job whose shell exited, a server that daemonized itself) is re-parented to the shim and still counted. |
| `POST /control/restart` | Replaces the harness child, for a turn that ended while the child was blocked and may not answer the next prompt. `200` `{"child_generation": n}` once the new child is up; `409` while no child has been started yet; `500` `{"error": ...}` when the spawn failed (a handshake shim keeps serving); `503` while shutting down. |
| `POST /control/file` | `{"path"}`: one file's text, for exact diffs and the Files panel. `200` `{"state": "text", "text", "version"}` (`version`: the SHA-256 of its bytes, in hex), or `missing`, `binary {size}`, `too_large {size}` (over 1 MB). `400` for a path outside the workspace. |
| `POST /control/list` | `{"path"?}`: one directory's entries, for the Files panel; empty or absent is the workspace. `200` `{"entries": [{"name", "kind": "file" \| "dir" \| "symlink" \| "other", "size"?, "modified"?, "target_inside"?}], "truncated"}`, directories first, at most 2000. `400` outside the workspace or with `..`, `404` when nothing is there, `409` when it is not a directory. Hides nothing: what a user may browse is the server's call. A path under `home/` is the harness's `HOME` wherever that is, confined to it, here and in `file-raw` only (a subagent's transcript is read there). |
| `POST /control/file-raw` | `{"path"}`: one file's bytes as they are, streamed, for the Files panel's download. `200` `application/octet-stream` with its `Content-Length`; `400` outside the workspace, `404` when nothing is there, `409` when it is not a regular file (a FIFO is not opened), `413` over 100 MB. |
| `POST /control/git-diff` | `{"paths"?}`: git's diff against `HEAD` (`-M`, untracked files as additions) of up to 20 paths (the control plane asks in requests of 20, up to 200 paths per call), or of every changed file when `paths` is empty or absent. `200` `{"state": "patch", "patch", "truncated"}` (1 MB cap) or `{"state": "no_repo"}`. |
| `POST /control/write-file` | `{"path", "content", "if_version"?}`: writes a file, creating its directories. Without `if_version` (a file the agent asked Nasiko to write) it is written whatever is there, `204`. With it (an edit from the Files panel) it is written only if the file is still at that version (`""`: only if there is no file), `200` `{"version"}`, else `409` `{"error": "version_mismatch", "current_version"}` and the file is left as it was. `400` outside the workspace; `413` over 8 MB. |
| `POST /control/terminal/create` | `{"command", "args"?, "env"?: [{"name", "value"}], "cwd"?, "output_byte_limit"?}`: runs a command the agent asked Nasiko to run, with the harness's environment, in its own process group. A `command` with `args` runs as that program; one without is a shell line and runs under `sh -c` (Claude Code's adapter sends its `Bash` tool's whole command line that way). `200` `{"terminal_id"}`; `400` for a `cwd` outside the workspace; `429` past 32 terminals. |
| `POST /control/terminal/output` | `{"terminal_id"}`: `200` `{"output", "truncated", "stderr_lines", "exit_status": {"exit_code", "signal"} \| null}`. `output` is one stream in the order written, cut from the front past the limit (1 MB by default); `stderr_lines` are its 1-based lines that came from stderr. `404` for an unknown id. |
| `POST /control/terminal/wait` | `{"terminal_id"}`: waits up to 20 s for the command to end. `200` `{"exited": true, "exit_code", "signal"}`, or `{"exited": false}` while it runs; the server asks again. |
| `POST /control/terminal/kill` | `{"terminal_id"}`: SIGKILLs the command's process group; the terminal stays readable. `204`. |
| `POST /control/terminal/release` | `{"terminal_id"}`: kills it if it still runs and forgets it. `204`. |
| `GET /control/ports` | The TCP ports listening in the sandbox that a preview may reach, from the kernel's socket tables (`/proc/net/tcp`, `/proc/net/tcp6`): `200` `{"ports": [{"port", "address"}]}`, once per port (by its IPv4 address when it listens on both), in order. Never ports below 1024, the shim's own, the supervisor's (`HARNESS_SUPERVISOR_LISTEN`, which a session's shim inherits, default 7001), or one the harness's own process listens on (OpenCode's internal server), found by socket inode; ports opened by what the harness starts are listed. A shim under a supervisor (`HARNESS_SUPERVISOR_LISTEN` set) shares its sandbox with other sessions, so it lists only the ports that it or its own process tree listens on, by socket inode, also when another session listens on the same number (the proxy may then reach that one's listener) (a process of the tree whose fd table cannot be read contributes none); where `/proc` hides even the shim's own fd table it lists every port, and logs that once. Empty where there are no such tables (not Linux). |
| `ANY /preview/{port}/{*path}` | A reverse proxy to `localhost:{port}` in the sandbox for an [app preview](#app-previews): the request as `/{path}?{query}`, sent with `Host: localhost:{port}`, an `Origin` rewritten to match, and no `Authorization` (the bearer never reaches the app); streamed both ways, and an upgrade (a WebSocket) relayed byte for byte once both sides switch. A redirect to the app's own `localhost`, `127.0.0.1` or `[::1]` address comes back as a path. `403` for a port below 1024, the shim's, the supervisor's or one the harness's own process listens on, and, under a supervisor, one only other sessions listen on; `502` when nothing answers there. |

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

Before every turn's WebSocket connect, and when opening or waking a session starts its sandbox, the
server reads `GET /control/status` and acts on it (a start does not connect, and waits for the
harness 15 s at most, clone included; if it cannot configure the shim, the sandbox stays up and the
first turn does):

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
hash. A child of the awaited `child_generation` that reports another `running_env_hash` (a first start
whose clone ended just before the `configure` landed) is restarted, once; one that reports no
`running_env_hash` (an older shim) is accepted on its generation. The turn fails if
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
- A background phase taken up again after its replica stopped or died hears only what its harness
  process still sends: what the shim dropped while nobody was attached (its buffer full) is not
  replayed (there is no `session/load`). One whose replica died left no record of the terminals it
  opened, which the phase taken up again cannot release (they stop with the sandbox). It is taken
  up only while Redis answers (its events are numbered on from its replay stream, which expires an
  hour after its last frame: a phase silent longer numbers from 1 again), and only once its lease
  was renamed for it (a phase whose rename never reached the database before its replica died is
  not found). The mode it holds the agent to is the session's current one; the harness's native
  mode follows only a mode picked after it is taken up.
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
- Claude Code's adapter offers its modes both ways; Nasiko switches it through its `mode` config
  option (`session/set_config_option`), as for any agent that offers one.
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
- The Files panel's `home` rule is checked on the path as named: a symlink the agent made in the workspace that leads into `home`
  is followed by the shim like any other link that stays in the workspace (in a harness agent the home is outside it, so the
  link is refused). A save checks the version, then writes, so a write by
  the agent between the two is not caught.
- An [app preview](#app-previews) reaches any port listening in its sandbox but the shim's, the supervisor's
  and the harness's own. Under `harness-agent`, one
  user's sessions of a harness share one pod and so one network: a preview, and its port listing, see
  the other sessions' ports too (those of the user's own sessions; their shims refuse it without their
  bearer). Each preview request reads the session's row and asks the provider for the sandbox's status
  and address; nothing is cached. The app never gets the browser's `Authorization` header (the shim's
  bearer rides there), and the listing is Linux-only.
- Only OpenCode, Claude Code and Codex ship.
