/**
 * Coding-session mocks (the `coding-sessions` MOCKABLE group): `GET /api/harnesses`, `GET /api/sessions`,
 * `POST /api/sessions`, `GET /api/sessions/{id}`, `POST /api/sessions/{id}/suspend` and `DELETE /api/sessions/{id}`, as
 * nasiko-cloud-rs `oss/server/src/sessions/routes.rs` answers them (`list_harnesses`, `list_sessions`,
 * `create_session`, `get_session`, `suspend_session`, `delete_session`): `{data}` envelopes (the list's with `has_more`
 * and an opaque `next_cursor`), `{error, code}` refusals, Axum's plain-text 422 for a body without `harness`, and the
 * auth middleware's 401 when signed out. A session's `title` is its chat's (the first message renames it), its
 * `last_turn_at` stamped as a turn starts, and every view carries `created_at` (the list sorts by
 * `COALESCE(last_turn_at, created_at)`).
 *
 * Suspend parks a running (or starting) sandbox (`204`), answers `202` `{data: {status: "suspending"}}` while one is
 * going to sleep and `409 session_busy` while a turn runs; with nothing to suspend it is a `204`. Delete removes the
 * session with its chat (`204`), `409 session_busy` while a turn runs or it is going to sleep; the chat mock's
 * `DELETE /api/chat/sessions/{id}` of a coding session is the same delete (sessions/delete.rs), through the handle.
 *
 * The catalog is `harness_catalog` as migration 0081 seeds it, ordered by id (`list_enabled`). An open runs the server's
 * checks in its order (repo, harness, sessions switched on, ready, the user's harness agent's name), then creates the
 * caller's harness agent once per harness in the agents mock (sessions/own_agent.rs `ensure`: `harness-<id>`,
 * "<Name> sessions", parked, private, `workload_kind: harness`) and the session's chat row in the chat mock, and answers
 * 201 `starting`. A `mode` is checked before the agent is created, as the server's `open_mode` does (sessionModes.ts
 * `openModeRefusal`: `400 unknown_mode`, `403 mode_above_ceiling` for `auto` on an agent with no cap, `409
 * agent_modes_unknown` for an agent's own mode), and stored as the session's `desired_mode`. OSS admits every session,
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
import { openModeRefusal } from './sessionModes'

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
  /** Starts a coding turn nobody reads (chatStore.ts `chatMockStartCodingTurn`): `coding-turn-running`'s. */
  startTurn?(sessionId: string, text: string): void
}

/** `harness_catalog` (oss/migrations/0081_harness_sessions.sql), enabled rows by id. */
export const MOCK_HARNESSES = [
  { id: 'claude-code', name: 'Claude Code' },
  { id: 'codex', name: 'Codex' },
  { id: 'opencode', name: 'OpenCode' },
].map((h) => ({ ...h, image: `nasiko/harness-${h.id}:latest`, protocol_version: 1, enabled: true }))

/** `GIT_CLONE_ALLOWED_HOSTS`' default (oss/config). */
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
export const resetCodingSessionsMock = () => {
  sessions = new Map()
  counter = 0
  seeded = false
}

/** A session as the server answers it: its view, titled with its chat's title, with when it was opened. */
const viewOf = (s: MockCodingSession): CodingSession => ({
  ...s.view,
  title: s.chat.title(),
  created_at: new Date(s.createdAt).toISOString(),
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
  if (seeded || (!ctx.hasVariant('coding-session') && !ctx.hasVariant('coding-turn-running')))
    return
  seeded = true
  clock = () => ctx.now()
  const harness = MOCK_HARNESSES.find((h) => h.id === 'codex')
  const agent = harness && ownHarnessAgent(ctx, harness)
  if (!harness || !agent) return
  const at = ctx.now() - 2 * 3_600_000
  const iso = (ms: number) => new Date(ms).toISOString()
  const view: CodingSession = {
    session_id: SEEDED_CODING_SESSION,
    harness: harness.id,
    agent_id: agent.id,
    runtime_state: 'parked',
    sandbox_ref: null,
    last_turn_at: iso(at + 60_000),
    suspended_at: iso(at + 16 * 60_000),
    workspace_repo: SEEDED_CODING_REPO,
    desired_mode: null,
    running_turn_id: null,
  }
  const chat = ctx.openChat({
    sessionId: SEEDED_CODING_SESSION,
    agent: { id: agent.id, name: agent.name },
    harness: harness.id,
    earlier: {
      title: SEEDED_CODING_TURN.user,
      at,
      runtimeState: 'parked',
      turns: [{ ...SEEDED_CODING_TURN, at }],
    },
  })
  sessions.set(SEEDED_CODING_SESSION, { view, userId: ctx.userId(), createdAt: at, chat })
  // A second turn, running as the page loads (another tab's, or this page's before a reload).
  if (ctx.hasVariant('coding-turn-running'))
    ctx.startTurn?.(SEEDED_CODING_SESSION, RUNNING_TURN_TEXT)
}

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
  /** A turn runs on the session (`running_turn_id`), or none (null), without streaming anything. */
  setRunningTurn: (sessionId: string, taskId: string | null) => {
    const s = sessions.get(sessionId)
    if (!s) throw new Error(`no mock coding session ${sessionId}`)
    s.view = { ...s.view, running_turn_id: taskId }
  },
})

/** What the chat mock's dispatch moves on a session as a turn runs (handlers.ts wires it as `codingSession`). */
export interface CodingSessionHandle {
  /** The session's sandbox state now. */
  readonly runtimeState: string
  /** The session's sandbox state; its chat row follows. */
  setRuntimeState(state: string): void
  /** `running_turn_id`: the task of the turn running now, null once it ended; a turn starting stamps `last_turn_at`. */
  setRunningTurn(taskId: string | null): void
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
    setRunningTurn: (taskId) => {
      s.view = {
        ...s.view,
        running_turn_id: taskId,
        ...(taskId ? { last_turn_at: new Date(clock()).toISOString() } : {}),
      }
    },
    get busy() {
      return holdsATurn(s)
    },
    remove: () => removeSession(s),
  }
}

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
      const mode = typeof b.mode === 'string' ? b.mode : null
      const modeRefused = mode === null ? null : openModeRefusal(harness.id, mode)
      if (modeRefused) return refusal(modeRefused.status, modeRefused.code, modeRefused.message)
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
