/**
 * Coding-session mocks (the `coding-sessions` MOCKABLE group): `GET /api/harnesses`, `GET /api/sessions`,
 * `POST /api/sessions`, `GET /api/sessions/{id}`, `POST /api/sessions/{id}/suspend` and `DELETE /api/sessions/{id}`, as
 * nasiko-cloud-rs `oss/server/src/sessions/routes.rs` answers them (`list_harnesses`, `list_sessions`,
 * `create_session`, `get_session`, `suspend_session`, `delete_session`): `{data}` envelopes (the list's with `has_more`
 * and an opaque `next_cursor`), `{error, code}` refusals, Axum's plain-text 422 for a body without `harness`, and the
 * auth middleware's 401 when signed out. A session's `title` is its chat's (the first message renames it), its
 * `last_turn_at` stamped as a turn starts and again as it ends (the server stamps it as the turn's lease is released,
 * coding/lifecycle.rs `release_turn`), and every view carries `created_at` (the list sorts by
 * `COALESCE(last_turn_at, created_at)`). A turn's end also records how it ended (`last_turn_state`: `completed`,
 * `failed`, `canceled`) and, as the harness sends its slash commands during its first turn, `available_commands`
 * (`MOCK_COMMANDS`; empty until then).
 *
 * Suspend parks a running (or starting) sandbox (`204`), answers `202` `{data: {status: "suspending"}}` while one is
 * going to sleep and `409 session_busy` while a turn runs; with nothing to suspend it is a `204`. Delete removes the
 * session with its chat (`204`), `409 session_busy` while a turn runs or it is going to sleep; the chat mock's
 * `DELETE /api/chat/sessions/{id}` of a coding session is the same delete (sessions/delete.rs), through the handle.
 * `POST /api/sessions/{id}/wake` starts a parked sandbox (`202`, running at once; `setSlowWake` leaves it `starting`),
 * answers a running one `200` and a starting or stopping one `409 session_busy`; the Files panel's routes on the
 * session's workspace are `codingFiles.ts`'s.
 *
 * The catalog is `harness_catalog` as migration 0081 seeds it, ordered by id (`list_enabled`). An open runs the server's
 * checks in its order (repo, harness, sessions switched on, ready, the user's harness agent's name), then creates the
 * caller's harness agent once per harness in the agents mock (sessions/own_agent.rs `ensure`: `harness-<id>`,
 * "<Name> sessions", parked, private, `workload_kind: harness`) and the session's chat row in the chat mock, and answers
 * 201 `starting`. A `mode` is checked before the agent is created, as the server's `open_mode` does (sessionModes.ts
 * `openMode`: `400 unknown_mode`, `400 unknown_agent_mode` for an id the harness has no mode with, `400
 * mode_unsupported_harness` for a level it has no mode at), and stored as the session's `desired_mode` (a harness mode
 * as `agent:<id>`). Each catalog entry lists its harness's modes (`catalogModes`). OSS admits every session,
 * so there is no `402` here (an edition's refusal; tests answer one with `server.use`).
 *
 * `?mock=coding-off` (`HARNESS_SESSIONS_ENABLED` off) and `coding-not-ready` (no `AGENT_JWT_SECRET` or sandbox provider)
 * empty the catalog and refuse opens as the server does; in tests, `configureMocks({ chatVariants: [...] })`.
 * `?mock=coding-session` seeds one session with a past (`seedCodingSession`): a Codex session opened two hours ago on a
 * repository, one turn done, its sandbox asleep and its harness agent parked.
 * `codingSessionsMockState()` hands tests the sessions; `setRuntimeState` moves one (and its chat row). A turn is the
 * chat mock's (chatStore.ts `codingDispatch`): it moves its session through `codingSessionHandle`, starting the sandbox
 * and naming the running turn.
 */
import { http, HttpResponse, type HttpHandler } from 'msw'
import type { CodingSession } from '@nasiko/features/chat/coding/types'
import type { MockAgent } from './agents'
import type { CodingChatSeed } from './chatStore'
import { codingFilesHandlers, resetCodingFilesMock } from './codingFiles'
import { catalogModes, openMode } from './sessionModes'

export interface CodingSessionsCtx {
  loggedIn(): boolean
  unauthorized(): Response
  now(): number
  /** The caller: the chat mock's user, so the session's chat lands in their list. */
  userId(): string
  /** The agents mock's live rows: the caller's harness agent is added here, once per harness. */
  agents(): MockAgent[]
  /** Writes the session's chat row in the chat mock (chatStore.ts `chatMockOpenCodingSession`). */
  openChat(session: {
    sessionId: string
    agent: { id: string; name: string }
    harness: string
    earlier?: CodingChatSeed
  }): MockChat
  /** A `?mock=` page variant (`coding-off`, `coding-not-ready`, `coding-session`) is on. */
  hasVariant(v: string): boolean
  /** Under `coding-session`, seeds the chats (and with them `seedCodingSession`), so a session read first finds it. */
  ensureSeed?(): void
  /**
   * Starts a coding turn nobody reads (chatStore.ts `chatMockStartCodingTurn`): `coding-turn-running`'s, and
   * `coding-agents-working`'s (`scenario` `coding-background`, whose subagents work on after it).
   */
  startTurn?(sessionId: string, text: string, scenario?: 'coding-background'): void
  /** Asks a subagent of the session's background phase to stop (chatStore.ts `chatMockStopSubagent`). */
  stopSubagent?(
    sessionId: string,
    subagentId: string,
  ): 'asked' | 'not_found' | 'not_running' | 'unreachable'
  /** One of the session's subagents as its newest saved reply keeps it (chatStore.ts `chatMockSubagent`). */
  subagent?(sessionId: string, subagentId: string): Record<string, unknown> | null
  /** The session's running turn takes a message (chatStore.ts `chatMockSteer`); null when none runs. */
  steer?(sessionId: string, text: string): { message_id: string; turn_task_id: string } | null
}

/** `harness_catalog` (oss/migrations/0081_harness_sessions.sql), enabled rows by id, each with its own modes. */
export const MOCK_HARNESSES = [
  { id: 'claude-code', name: 'Claude Code' },
  { id: 'codex', name: 'Codex' },
  { id: 'opencode', name: 'OpenCode' },
].map((h) => ({
  ...h,
  image: `nasiko/harness-${h.id}:latest`,
  protocol_version: 1,
  enabled: true,
  modes: catalogModes(h.id),
}))

/**
 * The slash commands a mock harness lists (ACP `available_commands_update`), once its session's first turn has run: one
 * with a hint (what to type after it).
 */
export const MOCK_COMMANDS = [
  { name: 'compact', description: 'Summarize the conversation to free up context', hint: null },
  { name: 'init', description: 'Write an AGENTS.md with notes about this repository', hint: null },
  {
    name: 'review',
    description: 'Review the changes in the working tree',
    hint: 'what to focus on',
  },
]

/** How a turn ended, as the server records it (`last_turn_state`, coding/lifecycle.rs `TurnOutcome`). */
export type TurnOutcome = 'completed' | 'failed' | 'canceled'

/** `GIT_CLONE_ALLOWED_HOSTS`' default (oss/config). */
/** The port an OpenCode session's mock sandbox listens on (`GET /api/sessions/{id}/ports`). */
export const MOCK_OPENCODE_PORT = 5173

const ALLOWED_HOSTS = ['github.com', 'gitlab.com', 'bitbucket.org']
/** routes.rs `MAX_REPO_LEN`. */
const MAX_REPO_LEN = 2048

/** The session's chat in the chat mock: its sandbox state follows the session's, its title is the session's. */
interface MockChat {
  setRuntimeState(state: string): void
  title(): string | null
  /** Deletes the chat with its messages (the session's delete takes it along). */
  remove(): void
}

interface MockCodingSession {
  /** Without `title`, which is the chat's (`chat.title()`). */
  view: CodingSession
  userId: string
  /** When it was opened (`chat_sessions.created_at`): the list's order, and the views' `created_at`. */
  createdAt: number
  chat: MockChat
}

let sessions = new Map<string, MockCodingSession>()
let counter = 0
let seeded = false
/** The mock's clock (the handlers' `ctx.now`), for `last_turn_at`. */
let clock: () => number = () => Date.now()
/** `POST /api/sessions/{id}/wake` leaves the sandbox `starting` (a test then moves it on) instead of running at once. */
let slowWake = false
/** The harness the seeded session runs (tests: `setSeedHarness`). */
let seedHarness = 'codex'
export const resetCodingSessionsMock = () => {
  sessions = new Map()
  counter = 0
  seeded = false
  slowWake = false
  seedHarness = 'codex'
  resetCodingFilesMock()
}

/** A session as the server answers it: its view, titled with its chat's title, with when it was opened. */
const viewOf = (s: MockCodingSession): CodingSession => ({
  ...s.view,
  title: s.chat.title(),
  created_at: new Date(s.createdAt).toISOString(),
  background: s.view.background ?? null,
})

/** A turn holds the session, or a suspend does (`delete_idle`'s test, sessions/delete.rs `holds_a_turn`). */
const holdsATurn = (s: MockCodingSession) =>
  s.view.running_turn_id !== null || s.view.runtime_state === 'stopping'

/** Delete a session with its chat. */
function removeSession(s: MockCodingSession) {
  sessions.delete(s.view.session_id)
  s.chat.remove()
}

/** The seeded session (`?mock=coding-session`): its id, also its chat's, and the repository it cloned. */
export const SEEDED_CODING_SESSION = '5eed0022-0000-4000-8000-00000000c0de'
export const SEEDED_CODING_REPO = 'https://github.com/nasiko-labs/date-utils.git'
/**
 * Its one turn so far: the first message is also its title (the server's retitle). Its reply carries the turn's two
 * tool calls, as the server saves them (coding/turn.rs `reply_metadata`): metadata only.
 */
export const SEEDED_CODING_TURN = {
  user: "Add a test for the date helper's time zones",
  reply:
    'Added `src/date.test.ts` with three cases: UTC, a positive offset and a negative one. All three pass.',
  toolCalls: [
    {
      id: 'seed-call-1',
      name: 'Edit src/date.test.ts',
      kind: 'edit',
      status: 'succeeded',
      afterMs: 10_000,
      ms: 1_200,
    },
    {
      id: 'seed-call-2',
      name: 'Run npm test -- date',
      kind: 'execute',
      status: 'succeeded',
      afterMs: 20_000,
      ms: 4_800,
    },
  ],
}

/**
 * `?mock=coding-session` (tests: `configureMocks({ chatVariants: ['coding-session'] })`), once per reset: the caller's
 * Codex session, opened two hours ago on `SEEDED_CODING_REPO`, with one turn done (the user row the client saved, the
 * reply the server saved), its sandbox suspended for idleness since (`parked`, files kept) and its harness agent parked.
 * The chat mock calls it as it seeds its chats (`ChatMockContext.seedCoding`).
 */
export function seedCodingSession(ctx: CodingSessionsCtx) {
  if (
    seeded ||
    (!ctx.hasVariant('coding-session') &&
      !ctx.hasVariant('coding-turn-running') &&
      !ctx.hasVariant('coding-agents-working') &&
      !ctx.hasVariant('coding-turn-failed'))
  )
    return
  seeded = true
  clock = () => ctx.now()
  const harness = MOCK_HARNESSES.find((h) => h.id === seedHarness)
  const agent = harness && ownHarnessAgent(ctx, harness)
  if (!harness || !agent) return
  const at = ctx.now() - 2 * 3_600_000
  const iso = (ms: number) => new Date(ms).toISOString()
  // `coding-turn-failed`: two later turns that failed, the key rejected: the first saved its error on an empty row, the
  // newest (a minute ago) nothing at all, and the session says it ended since.
  const failed = ctx.hasVariant('coding-turn-failed')
  const lostAt = ctx.now() - 60_000
  const view: CodingSession = {
    session_id: SEEDED_CODING_SESSION,
    harness: harness.id,
    agent_id: agent.id,
    runtime_state: 'parked',
    sandbox_ref: null,
    last_turn_at: iso(failed ? lostAt + 5_000 : at + 60_000),
    suspended_at: iso(at + 16 * 60_000),
    workspace_repo: SEEDED_CODING_REPO,
    desired_mode: null,
    running_turn_id: null,
    available_commands: MOCK_COMMANDS,
    last_turn_state: failed ? 'failed' : 'completed',
    last_start_error: null,
  }
  const chat = ctx.openChat({
    sessionId: SEEDED_CODING_SESSION,
    agent: { id: agent.id, name: agent.name },
    harness: harness.id,
    earlier: {
      title: SEEDED_CODING_TURN.user,
      at,
      runtimeState: 'parked',
      turns: [
        { ...SEEDED_CODING_TURN, at },
        ...(failed
          ? [
              {
                user: FAILED_TURN_TEXT,
                reply: '',
                turnError: CODING_TURN_ERROR,
                at: at + 1_800_000,
              },
              { user: LOST_TURN_TEXT, at: lostAt },
            ]
          : []),
      ],
    },
  })
  sessions.set(SEEDED_CODING_SESSION, { view, userId: ctx.userId(), createdAt: at, chat })
  // A second turn, running as the page loads (another tab's, or this page's before a reload).
  if (ctx.hasVariant('coding-turn-running'))
    ctx.startTurn?.(SEEDED_CODING_SESSION, RUNNING_TURN_TEXT)
  // A second turn that answered at once, its two subagents working on in its background phase as the page loads.
  else if (ctx.hasVariant('coding-agents-working'))
    ctx.startTurn?.(SEEDED_CODING_SESSION, BACKGROUND_TURN_TEXT, 'coding-background')
}

/** `coding-turn-failed`'s turns: one whose error was saved, then the newest, for which nothing was saved. */
export const FAILED_TURN_TEXT = 'Run the date tests again'
export const LOST_TURN_TEXT = 'Try once more'
/** What codex-acp said when OpenAI rejected the key. */
export const CODING_TURN_ERROR = 'Authentication required'

/** `coding-agents-working`'s message. */
export const BACKGROUND_TURN_TEXT = 'Map the API routes and write the archived_at migration'

/** `coding-turn-running`'s message. */
export const RUNNING_TURN_TEXT = 'Now add a test for the leap-year case'

/** Tests: the sessions opened so far, and ways to move one's sandbox (its chat row follows) or hold it with a turn. */
export const codingSessionsMockState = () => ({
  sessions: [...sessions.values()].map(viewOf),
  setRuntimeState: (sessionId: string, state: string) => {
    const s = sessions.get(sessionId)
    if (!s) throw new Error(`no mock coding session ${sessionId}`)
    s.view = { ...s.view, runtime_state: state }
    s.chat.setRuntimeState(state)
  },
  /** A start (an open or a wake) failed in the background: the session is asleep again and says why. */
  failStart: (sessionId: string, code: string) => {
    codingSessionsMockState().setRuntimeState(sessionId, 'parked')
    const s = sessions.get(sessionId)!
    s.view = { ...s.view, last_start_error: code }
  },
  /** A turn runs on the session (`running_turn_id`), or none (null), without streaming anything. */
  setRunningTurn: (sessionId: string, taskId: string | null) => {
    const s = sessions.get(sessionId)
    if (!s) throw new Error(`no mock coding session ${sessionId}`)
    s.view = { ...s.view, running_turn_id: taskId }
  },
  /** Wake answers `202` with the sandbox `starting` and leaves it there (`setRuntimeState` moves it on). */
  setSlowWake: (slow: boolean) => {
    slowWake = slow
  },
  /** The seeded session runs this harness instead of Codex; before the page first reads the chats. */
  setSeedHarness: (id: string) => {
    seedHarness = id
  },
  /** A turn on the session ended `outcome`, `at` (ms; the mock clock's now by default): what its end records. */
  endTurn: (sessionId: string, outcome: TurnOutcome, at?: number) => {
    const s = sessions.get(sessionId)
    if (!s) throw new Error(`no mock coding session ${sessionId}`)
    s.view = turnEnded(s.view, outcome, at ?? clock())
  },
})

/** What the chat mock's dispatch moves on a session as a turn runs (handlers.ts wires it as `codingSession`). */
export interface CodingSessionHandle {
  /** The session's sandbox state now. */
  readonly runtimeState: string
  /** The session's sandbox state; its chat row follows. */
  setRuntimeState(state: string): void
  /**
   * `running_turn_id`: the task of the turn running now, null once it ended (`outcome` says how; `completed` unless
   * given). A turn starting stamps `last_turn_at`, and so does its end, which also records the outcome and the
   * harness's commands.
   */
  setRunningTurn(taskId: string | null, outcome?: TurnOutcome): void
  /** The background phase running now (`background`, from the `bg:` lease and the launching reply), or none. */
  setBackground(background: CodingSession['background']): void
  /** A turn or a suspend holds the session: it can't be deleted. */
  readonly busy: boolean
  /** Deletes the session with its chat (the chat mock's delete of a coding session's chat). */
  remove(): void
}

/** The chat mock's handle on one session, or null for a chat that isn't one. */
export function codingSessionHandle(sessionId: string): CodingSessionHandle | null {
  const s = sessions.get(sessionId)
  if (!s) return null
  return {
    get runtimeState() {
      return s.view.runtime_state
    },
    setRuntimeState: (state) => {
      s.view = { ...s.view, runtime_state: state }
      s.chat.setRuntimeState(state)
    },
    setRunningTurn: (taskId, outcome = 'completed') => {
      const ending = !taskId && s.view.running_turn_id !== null
      s.view = {
        ...s.view,
        running_turn_id: taskId,
        ...(taskId
          ? { last_turn_at: new Date(clock()).toISOString(), last_start_error: null }
          : {}),
      }
      if (ending) s.view = turnEnded(s.view, outcome, clock())
    },
    setBackground: (background) => {
      s.view = { ...s.view, background }
    },
    get busy() {
      return holdsATurn(s)
    },
    remove: () => removeSession(s),
  }
}

/** What a turn's end writes on its session: when, how, and the commands its harness listed by then. */
const turnEnded = (view: CodingSession, outcome: TurnOutcome, at: number): CodingSession => ({
  ...view,
  running_turn_id: null,
  last_turn_at: new Date(at).toISOString(),
  last_turn_state: outcome,
  available_commands: MOCK_COMMANDS,
})

const pad = (n: number) => String(n).padStart(12, '0')

/** routes.rs `DEFAULT_LIST_LIMIT`, `MAX_LIST_LIMIT`. */
const DEFAULT_LIST_LIMIT = 50
const MAX_LIST_LIMIT = 200
/** The list's sort key: `COALESCE(last_turn_at, created_at)`. */
const sortAt = (s: MockCodingSession) => Date.parse(s.view.last_turn_at ?? '') || s.createdAt
/** routes.rs `encode_cursor`: the last row's sort key and id, base64url. */
const encodeCursor = (s: MockCodingSession) =>
  btoa(`${new Date(sortAt(s)).toISOString()}|${s.view.session_id}`)
    .replace(/\+/g, '-')
    .replace(/\//g, '_')
    .replace(/=+$/, '')
function decodeCursor(cursor: string): { at: number; id: string } | null {
  try {
    const raw = atob(cursor.replace(/-/g, '+').replace(/_/g, '/'))
    const [at, id] = raw.split('|')
    const ms = Date.parse(at ?? '')
    return id && !Number.isNaN(ms) ? { at: ms, id } : null
  } catch {
    return null
  }
}
const refusal = (status: number, code: string, error: string) =>
  HttpResponse.json({ error, code }, { status })
const notFound = () => refusal(404, 'session_not_found', 'session not found')
const busy = () => refusal(409, 'session_busy', 'a turn is using this session')

/** routes.rs `valid_repo`: the refusal's message, or null for a usable (or absent) repo. */
function repoProblem(repo: string): string | null {
  if (repo.length > MAX_REPO_LEN) return 'repo is too long'
  let url: URL
  try {
    url = new URL(repo)
  } catch {
    return repo.includes('@') && !repo.includes('://')
      ? 'use ssh://git@host/org/repo.git'
      : 'repo must be a URL'
  }
  const scheme = url.protocol.replace(/:$/, '')
  if (scheme !== 'https' && scheme !== 'ssh') return 'repo scheme must be https or ssh'
  if (url.password || (url.username && scheme !== 'ssh'))
    return 'repo URL must not embed credentials'
  return ALLOWED_HOSTS.includes(url.hostname) ? null : 'repo host is not in the allowed list'
}

/** `own_agent::ensure`: the caller's harness agent for `harness`, created if absent; null when another agent holds its name. */
function ownHarnessAgent(
  ctx: CodingSessionsCtx,
  harness: (typeof MOCK_HARNESSES)[number],
): MockAgent | null {
  const name = `harness-${harness.id}`
  const agents = ctx.agents()
  const held = agents.find((a) => !a.deleted && a.owner_id === ctx.userId() && a.name === name)
  if (held) return held.workload_kind === 'harness' && held.harness_id === harness.id ? held : null
  const at = new Date(ctx.now()).toISOString()
  const agent: MockAgent = {
    id: `5eed0023-0000-4000-8000-${pad(++counter)}`,
    name,
    display_name: `${harness.name} sessions`,
    description: `Runs your ${harness.name} sessions with your own model settings and tools. Created by the platform and never shared.`,
    owner_id: ctx.userId(),
    status: 'parked',
    version: '1.0.0',
    tags: [],
    skills: [],
    capabilities: {},
    created_at: at,
    updated_at: at,
    image: harness.image,
    icon_url: null,
    documentation_url: null,
    is_public: false,
    harness: null,
    compress: false,
    compressSeeded: false,
    deleted: false,
    versions: [],
    deployment: null,
    secrets: [],
    userGrants: [],
    agentAcl: [],
    rollback: null,
    parking_policy: 'auto',
    workload_kind: 'harness',
    harness_id: harness.id,
  }
  agents.push(agent)
  return agent
}

/** `KeptSubagent.tool_calls[].status` as a transcript's call status (`sessions/transcript/entries.rs` `ToolStatus`). */
const TRANSCRIPT_STATUS: Record<string, string> = {
  succeeded: 'completed',
  failed: 'failed',
  timed_out: 'failed',
  denied: 'failed',
  cancelled: 'failed',
}

/**
 * A subagent's transcript as the server reads it from the harness's own files (`sessions/transcript/`): its task, the
 * calls it made with their input and what came back, and its report. Built from what the chat mock saved of it.
 */
function transcriptOf(sub: Record<string, unknown>) {
  const calls = Array.isArray(sub.tool_calls) ? (sub.tool_calls as Record<string, unknown>[]) : []
  const text = (v: unknown) => (typeof v === 'string' && v.trim() ? v : undefined)
  return [
    ...(text(sub.prompt) ? [{ role: 'user', text: sub.prompt }] : []),
    ...(calls.length
      ? [
          {
            role: 'assistant',
            tool_calls: calls.map((c) => ({
              name: String(c.kind ?? 'tool'),
              input_summary: JSON.stringify({ description: c.name }),
              ...(c.status === 'succeeded' ? { output_summary: 'ok' } : {}),
              status: TRANSCRIPT_STATUS[String(c.status)] ?? 'pending',
            })),
          },
        ]
      : []),
    ...(text(sub.report) ? [{ role: 'assistant', text: sub.report }] : []),
  ]
}

export function codingSessionsHandlers(ctx: CodingSessionsCtx): HttpHandler[] {
  /** The caller's own session by id; someone else's, or none, is undefined (a 404, `owned_session`). */
  const owned = (id: unknown) => {
    const s = sessions.get(String(id))
    return s && s.userId === ctx.userId() ? s : undefined
  }
  /** Sessions switched off, or unable to run: the catalog is empty either way (`list_harnesses`). */
  const off = () => ctx.hasVariant('coding-off')
  const notReady = () => ctx.hasVariant('coding-not-ready')
  clock = () => ctx.now()
  return [
    http.get('/api/harnesses', () => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      return HttpResponse.json({
        data: off() || notReady() ? [] : MOCK_HARNESSES,
        has_more: false,
        next_cursor: null,
        prev_cursor: null,
      })
    }),
    http.post('/api/sessions', async ({ request }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const body: unknown = await request.json().catch(() => null)
      const b = (body && typeof body === 'object' ? body : {}) as {
        harness?: unknown
        repo?: unknown
        mode?: unknown
      }
      // Axum's Json rejection for a body `CreateSession` cannot read (plain text, 422).
      if (
        typeof b.harness !== 'string' ||
        (b.repo != null && typeof b.repo !== 'string') ||
        (b.mode != null && typeof b.mode !== 'string')
      )
        return new HttpResponse(
          'Failed to deserialize the JSON body into the target type: missing field `harness`',
          { status: 422, headers: { 'Content-Type': 'text/plain' } },
        )
      const repo = typeof b.repo === 'string' && b.repo.trim() ? b.repo.trim() : null
      const problem = repo ? repoProblem(repo) : null
      if (problem) return refusal(400, 'invalid_repo', problem)
      const harness = MOCK_HARNESSES.find((h) => h.id === b.harness)
      if (!harness) return refusal(400, 'unknown_harness', 'unknown or disabled harness')
      if (off())
        return refusal(
          403,
          'harness_sessions_disabled',
          'coding sessions are not enabled on this server',
        )
      if (notReady())
        return refusal(503, 'harness_not_ready', 'coding sessions are not set up on this server')
      // `open_mode`: before anything is written, so a refused mode creates neither the agent nor a session.
      const picked = typeof b.mode === 'string' ? openMode(harness.id, b.mode) : null
      if (picked && 'refusal' in picked)
        return refusal(picked.refusal.status, picked.refusal.code, picked.refusal.message)
      const mode = picked ? picked.stored : null
      const agent = ownHarnessAgent(ctx, harness)
      if (!agent)
        return refusal(
          409,
          'harness_agent_name_taken',
          "you already have an agent named after this harness's agent (harness-<harness id>); rename it to open a session of this harness",
        )
      const sessionId = `5eed0022-0000-4000-8000-${pad(++counter)}`
      const view: CodingSession = {
        session_id: sessionId,
        harness: harness.id,
        agent_id: agent.id,
        runtime_state: 'starting',
        sandbox_ref: null,
        last_turn_at: null,
        suspended_at: null,
        workspace_repo: repo,
        desired_mode: mode,
        running_turn_id: null,
        available_commands: [],
        last_turn_state: null,
        last_start_error: null,
      }
      const chat = ctx.openChat({
        sessionId,
        agent: { id: agent.id, name: agent.name },
        harness: harness.id,
      })
      const opened = { view, userId: ctx.userId(), createdAt: ctx.now(), chat }
      sessions.set(sessionId, opened)
      return HttpResponse.json({ data: viewOf(opened) }, { status: 201 })
    }),
    // The caller's own sessions, newest activity first (`list_sessions`, sessions/model.rs `list_for_user`).
    http.get('/api/sessions', ({ request }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const q = new URL(request.url).searchParams
      const rawLimit = q.get('limit')
      const limit = rawLimit === null ? DEFAULT_LIST_LIMIT : Number(rawLimit)
      if (!Number.isInteger(limit) || limit < 1 || limit > MAX_LIST_LIMIT)
        return refusal(400, 'invalid_parameter', 'limit must be between 1 and 200')
      const state = q.get('state')
      if (state !== null && !['parked', 'starting', 'running', 'stopping'].includes(state))
        return refusal(
          400,
          'invalid_parameter',
          'state must be parked, starting, running or stopping',
        )
      const rawCursor = q.get('cursor')
      const after = rawCursor === null ? null : decodeCursor(rawCursor)
      if (rawCursor !== null && !after)
        return refusal(400, 'invalid_parameter', 'cursor is not valid')
      const harness = q.get('harness')
      const rows = [...sessions.values()]
        .filter(
          (s) =>
            s.userId === ctx.userId() &&
            (harness === null || s.view.harness === harness) &&
            (state === null || s.view.runtime_state === state) &&
            (!after ||
              sortAt(s) < after.at ||
              (sortAt(s) === after.at && s.view.session_id < after.id)),
        )
        .sort((a, b) => sortAt(b) - sortAt(a) || (b.view.session_id < a.view.session_id ? -1 : 1))
      const page = rows.slice(0, limit)
      const hasMore = rows.length > limit
      return HttpResponse.json({
        data: page.map(viewOf),
        has_more: hasMore,
        next_cursor: hasMore ? encodeCursor(page[page.length - 1]!) : null,
        prev_cursor: null,
      })
    }),
    http.get('/api/sessions/:id', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      // Someone else's session is the same 404 as one that does not exist (`owned_session`).
      return s ? HttpResponse.json({ data: viewOf(s) }) : notFound()
    }),
    // `suspend_session`: a turn using the session wins (409); one already going to sleep is 202 while that suspend
    // finishes; a running or starting sandbox is put to sleep, files kept (204); nothing to suspend is 204 too.
    http.post('/api/sessions/:id/suspend', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      if (s.view.running_turn_id !== null) return busy()
      if (s.view.runtime_state === 'stopping')
        return HttpResponse.json({ data: { status: 'suspending' } }, { status: 202 })
      if (s.view.runtime_state === 'running' || s.view.runtime_state === 'starting') {
        s.view = {
          ...s.view,
          runtime_state: 'parked',
          sandbox_ref: null,
          suspended_at: new Date(ctx.now()).toISOString(),
        }
        s.chat.setRuntimeState('parked')
      }
      return new HttpResponse(null, { status: 204 })
    }),
    // `wake_session`: a running sandbox is answered as is (200); one starting (a lease holds it) or going to sleep is
    // `409 session_busy` with its state; a parked one is started (`202`, running at once unless `setSlowWake`).
    http.post('/api/sessions/:id/wake', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      if (off())
        return refusal(
          403,
          'harness_sessions_disabled',
          'coding sessions are not enabled on this server',
        )
      const state = s.view.runtime_state
      if (state === 'running') return HttpResponse.json({ data: viewOf(s) })
      if (state === 'stopping' || state === 'starting' || s.view.running_turn_id !== null)
        return HttpResponse.json(
          { error: 'the session is busy', code: 'session_busy', runtime_state: state },
          { status: 409 },
        )
      const next = slowWake ? 'starting' : 'running'
      s.view = { ...s.view, runtime_state: next, suspended_at: null, last_start_error: null }
      s.chat.setRuntimeState(next)
      return HttpResponse.json({ data: viewOf(s) }, { status: 202 })
    }),
    ...codingFilesHandlers({
      loggedIn: () => ctx.loggedIn(),
      unauthorized: () => ctx.unauthorized(),
      now: () => ctx.now(),
      session: (id) => {
        ctx.ensureSeed?.()
        const s = owned(id)
        return s
          ? { runtimeState: () => s.view.runtime_state, repo: s.view.workspace_repo }
          : undefined
      },
    }),
    // `POST …/subagents/{id}/stop`: the holder of the session's background phase asks that subagent to stop: `202
    // {data: {subagent_id, state: "stopping"}}`.
    http.post('/api/sessions/:id/subagents/:subagentId/stop', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      const said = ctx.stopSubagent?.(s.view.session_id, String(params.subagentId)) ?? 'not_found'
      if (said === 'not_found')
        return refusal(404, 'subagent_not_found', 'no subagent of this session has that id')
      if (said === 'not_running')
        return refusal(409, 'subagent_not_running', 'that subagent is not at work')
      if (said === 'unreachable')
        return refusal(
          409,
          'subagent_unreachable',
          "that subagent is recorded at work, but nothing follows it until the session's next turn",
        )
      return HttpResponse.json(
        { data: { subagent_id: String(params.subagentId), state: 'stopping' } },
        { status: 202 },
      )
    }),
    // `POST …/steer {text}` (design note "Steering a running turn"): Claude Code and Codex fold a message into the
    // running turn, `202 {data: {message_id, turn_task_id}}`; OpenCode can't, and with no turn running it's a new message.
    http.post('/api/sessions/:id/steer', async ({ params, request }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const s = owned(params.id)
      if (!s) return notFound()
      const { text } = (await request.json()) as { text: string }
      if (s.view.harness === 'opencode')
        return refusal(409, 'steering_unsupported', 'this harness cannot take a message mid-turn')
      const steered = ctx.steer?.(s.view.session_id, text)
      return steered
        ? HttpResponse.json({ data: steered }, { status: 202 })
        : refusal(409, 'turn_not_running', 'no turn is running in this session')
    }),
    // `GET …/ports` (sessions/routes/preview.rs `list_ports`): never wakes the sandbox. An OpenCode session's dev server
    // listens on MOCK_OPENCODE_PORT (started with `&`, which nothing else reports); the other harnesses' sandboxes on none.
    http.get('/api/sessions/:id/ports', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      if (s.view.runtime_state !== 'running')
        return HttpResponse.json(
          {
            error: "the session's sandbox is not running; wake it to preview its apps",
            code: 'sandbox_not_running',
            runtime_state: s.view.runtime_state,
          },
          { status: 409 },
        )
      const ports =
        s.view.harness === 'opencode' ? [{ port: MOCK_OPENCODE_PORT, address: '0.0.0.0' }] : []
      return HttpResponse.json({ data: { ports, preview_enabled: false } })
    }),
    // `GET …/subagents/{id}/transcript` (sessions/routes/transcript.rs): never wakes the sandbox.
    http.get('/api/sessions/:id/subagents/:subagentId/transcript', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      if (s.view.harness === 'opencode')
        return refusal(
          404,
          'transcript_unavailable',
          "this session's harness keeps no subagent transcript that can be read",
        )
      if (s.view.runtime_state !== 'running')
        return HttpResponse.json(
          {
            error: 'the session is not running',
            code: 'sandbox_not_running',
            runtime_state: s.view.runtime_state,
          },
          { status: 409 },
        )
      const subagentId = String(params.subagentId)
      const sub = ctx.subagent?.(s.view.session_id, subagentId)
      if (!sub)
        return refusal(
          404,
          'transcript_not_found',
          "the session's sandbox holds no transcript of that subagent",
        )
      return HttpResponse.json({
        data: {
          harness: s.view.harness,
          subagent_id: subagentId,
          entries: transcriptOf(sub),
          truncated: false,
        },
      })
    }),
    // `delete_session`: never while a turn (or a suspend) holds the session; otherwise the session and its chat go.
    http.delete('/api/sessions/:id', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      ctx.ensureSeed?.()
      const s = owned(params.id)
      if (!s) return notFound()
      if (holdsATurn(s)) return busy()
      removeSession(s)
      return new HttpResponse(null, { status: 204 })
    }),
  ]
}
