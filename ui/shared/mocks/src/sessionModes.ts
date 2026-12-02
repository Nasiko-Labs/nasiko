/**
 * Harness-session mode mocks (the `session-modes` MOCKABLE group): `GET /api/sessions/{id}/modes` and
 * `PUT /api/sessions/{id}/mode`, as the OSS server's `sessions/routes.rs` answers them — the `{data}` envelope,
 * `{error, code}` errors (`session_not_found`, `unknown_mode`, …) and Axum's plain-text 422 for a body without `mode`.
 *
 * The rules are `sessions/modes.rs` ported to TypeScript (`resolve`, `validate_pick`, `view`), so the mock refuses what
 * the server refuses: a pick above the agent's ceiling is a 403, an agent mode of a harness that cannot be reset
 * natively is not selectable, a canonical pick below `auto` needs a gateable harness. The harness mode maps are the
 * seeds of `oss/migrations/0128_session_modes.sql`.
 *
 * Four seeded sessions (ids `5eed0021-*`): a fresh Claude Code session that never picked a mode, one that ran a turn
 * and picked Plan, an OpenCode session whose pick was held down by the agent's ceiling, and a Codex session whose own
 * modes are display-only. A PUT changes the session for the rest of the test; `resetSessionModesMock()` restores them.
 */
import { http, HttpResponse, type HttpHandler } from 'msw'
import {
  SESSION_MODES,
  type AgentModeChoice,
  type CanonicalChoice,
  type SessionMode,
  type SessionModes,
} from '@nasiko/features/session-modes/types'

export interface SessionModesCtx {
  loggedIn(): boolean
  unauthorized(): Response
  /**
   * A coding session the coding-sessions mock opened (mocks/codingSessions.ts), so its modes answer like a seeded
   * session's: its harness and the mode it was opened in. `undefined` for an id that mock does not know.
   */
  codingSession?(id: string): { harness: string; desiredMode: string | null } | undefined
}

type Harness = 'claude-code' | 'codex' | 'opencode'

interface AdvertisedMode {
  id: string
  name: string
  description: string | null
}

interface MockSession {
  id: string
  harness: Harness
  /** The agent's HITL flag: the legacy level is `ask` with it, `auto` without. */
  hitl: boolean
  /** `agents.max_session_mode`; null is no cap. */
  cap: SessionMode | null
  /** `chat_sessions.desired_mode`; null until the user picks one. */
  desired: string | null
  /** The modes the agent advertised on its last turn; none before a turn opened the session. */
  advertised: AdvertisedMode[]
  currentAgentModeId: string | null
}

/** `harness_catalog.mode_map` as migration 0128 seeds it: a canonical mode to the agent's own id, or null for none. */
const MODE_MAPS: Record<Harness, Record<SessionMode, string | null>> = {
  'claude-code': {
    plan: 'plan',
    ask: 'default',
    auto_edit: 'acceptEdits',
    auto: 'bypassPermissions',
  },
  opencode: { plan: 'plan', ask: 'build', auto_edit: 'auto-edit', auto: 'build' },
  codex: { plan: null, ask: null, auto_edit: null, auto: null },
}

const CLAUDE_MODES: AdvertisedMode[] = [
  { id: 'default', name: 'Default', description: 'Standard behavior: asks before it acts' },
  { id: 'acceptEdits', name: 'Accept Edits', description: 'Applies file edits without asking' },
  { id: 'plan', name: 'Plan Mode', description: 'Plans without making changes' },
  { id: 'dontAsk', name: "Don't Ask", description: "Denies anything that isn't pre-approved" },
  {
    id: 'bypassPermissions',
    name: 'Bypass Permissions',
    description: 'Skips every permission prompt',
  },
]
const OPENCODE_MODES: AdvertisedMode[] = [
  { id: 'build', name: 'build', description: 'The default agent, with every tool' },
  { id: 'plan', name: 'plan', description: 'A read-only agent for planning' },
  {
    id: 'auto-edit',
    name: 'auto-edit',
    description: 'Edits the workspace without asking; commands still ask',
  },
]
const CODEX_MODES: AdvertisedMode[] = [
  { id: 'read-only', name: 'Read Only', description: 'Reads files; asks before anything else' },
  { id: 'auto', name: 'Auto', description: 'Works in the workspace; asks before leaving it' },
  { id: 'full-access', name: 'Full Access', description: 'No sandbox, no approvals' },
]

const sessionId = (n: number) => `5eed0021-0000-4000-8000-${String(n).padStart(12, '0')}`

export const SESSION_MODE_IDS = {
  fresh: sessionId(1),
  planned: sessionId(2),
  capped: sessionId(3),
  codex: sessionId(4),
}

const seedSessions = (): MockSession[] => [
  {
    id: SESSION_MODE_IDS.fresh,
    harness: 'claude-code',
    hitl: false,
    cap: null,
    desired: null,
    advertised: [],
    currentAgentModeId: null,
  },
  {
    id: SESSION_MODE_IDS.planned,
    harness: 'claude-code',
    hitl: false,
    cap: null,
    desired: 'plan',
    advertised: CLAUDE_MODES,
    currentAgentModeId: 'plan',
  },
  {
    id: SESSION_MODE_IDS.capped,
    harness: 'opencode',
    hitl: true,
    cap: 'ask',
    desired: 'auto',
    advertised: OPENCODE_MODES,
    currentAgentModeId: 'build',
  },
  {
    id: SESSION_MODE_IDS.codex,
    harness: 'codex',
    hitl: false,
    cap: null,
    desired: null,
    advertised: CODEX_MODES,
    currentAgentModeId: 'auto',
  },
]

let sessions: MockSession[] = seedSessions()
export const resetSessionModesMock = () => {
  sessions = seedSessions()
}
export const sessionModesMockState = () => sessions

const rank = (mode: SessionMode) => SESSION_MODES.indexOf(mode)
const min = (a: SessionMode, b: SessionMode) => (rank(a) <= rank(b) ? a : b)
/** What the agent's own HITL flag amounts to (`modes::legacy_level`). */
const legacyLevel = (s: MockSession): SessionMode => (s.hitl ? 'ask' : 'auto')
/** `DEFAULT_PICK_CEILING`: everything but `auto`, which an administrator has to allow and a user has to pick. */
const DEFAULT_PICK_CEILING: SessionMode = 'auto_edit'
/** `ModeContext::ceiling`: the administrator's cap, else the default ceiling held to the HITL level. */
const ceilingOf = (s: MockSession): SessionMode =>
  s.cap ?? min(DEFAULT_PICK_CEILING, legacyLevel(s))
/** `DEFAULT_MODE`: what a session that never picked runs in. */
const DEFAULT_MODE: SessionMode = 'ask'

/** Every canonical mode maps to a real agent id, so the agent can always be put back where a mode wants it. */
const resetsNatively = (s: MockSession) =>
  SESSION_MODES.every((mode) => MODE_MAPS[s.harness][mode] !== null)

/** The most permissive canonical mode mapped to the id; `auto` when none is. */
function countsAs(s: MockSession, id: string): SessionMode {
  const mapped = SESSION_MODES.filter((mode) => MODE_MAPS[s.harness][mode] === id)
  return mapped.at(-1) ?? 'auto'
}

type Selection = { kind: 'canonical'; mode: SessionMode } | { kind: 'agent'; id: string }

function parseSelection(raw: string): Selection | null {
  const mode = SESSION_MODES.find((m) => m === raw)
  if (mode) return { kind: 'canonical', mode }
  if (raw.startsWith('agent:') && raw.length > 'agent:'.length)
    return { kind: 'agent', id: raw.slice('agent:'.length) }
  return null
}

/** `modes::resolve`: the pick held under the ceiling, or with none the default mode. */
function resolve(s: MockSession) {
  const warnings: string[] = []
  let requested: Selection | null = null
  if (s.desired !== null) {
    requested = parseSelection(s.desired)
    if (!requested) {
      warnings.push('the stored session mode could not be read; running as plan')
      requested = { kind: 'canonical', mode: 'plan' }
    }
  }
  const ceiling = ceilingOf(s)
  const base: SessionMode = !requested
    ? DEFAULT_MODE
    : requested.kind === 'canonical'
      ? requested.mode
      : countsAs(s, requested.id)
  const effective = min(base, ceiling)
  if (effective !== base)
    warnings.push(`this agent allows at most ${ceiling}, so ${base} runs as ${effective}`)
  return { effective, ceiling, warnings }
}

function viewOf(s: MockSession): SessionModes {
  const { effective, ceiling, warnings } = resolve(s)
  const canonical: CanonicalChoice[] = SESSION_MODES.map((mode) =>
    rank(mode) <= rank(ceiling)
      ? { mode, enabled: true }
      : { mode, enabled: false, reason: 'above_ceiling' },
  )
  const agentModes: AgentModeChoice[] = s.advertised.map((m) => {
    const counts = countsAs(s, m.id)
    const reason = !resetsNatively(s)
      ? 'agent_mode_not_selectable'
      : rank(counts) > rank(ceiling)
        ? 'above_ceiling'
        : undefined
    return {
      id: m.id,
      name: m.name,
      description: m.description,
      selectable: reason === undefined,
      counts_as: counts,
      ...(reason ? { reason } : {}),
    }
  })
  return {
    desired: s.desired,
    effective,
    ceiling,
    canonical,
    agent_modes: agentModes,
    current_agent_mode_id: s.currentAgentModeId,
    warnings,
  }
}

export interface Refusal {
  status: number
  code: string
  message: string
}

/** `modes::validate_pick`, in the server's order. Null: the pick may be stored. */
function refusalFor(s: MockSession, raw: string): Refusal | null {
  const selection = parseSelection(raw)
  if (!selection)
    return {
      status: 400,
      code: 'unknown_mode',
      message: 'unknown session mode; use plan, ask, auto_edit, auto or agent:<id>',
    }
  if (selection.kind === 'agent') {
    if (!resetsNatively(s))
      return {
        status: 400,
        code: 'agent_mode_not_selectable',
        message: "this harness's own modes cannot be selected",
      }
    if (s.advertised.length > 0 && !s.advertised.some((m) => m.id === selection.id))
      return {
        status: 400,
        code: 'unknown_agent_mode',
        message: 'the agent has no mode with that id',
      }
  }
  const counts = selection.kind === 'canonical' ? selection.mode : countsAs(s, selection.id)
  if (rank(counts) > rank(ceilingOf(s)))
    return {
      status: 403,
      code: 'mode_above_ceiling',
      message: 'that mode is above what this agent allows',
    }
  return null
}

/**
 * `routes.rs` `open_mode` (`POST /api/sessions` with a `mode`): the pick checked as `validate_pick` checks it against the
 * caller's harness agent for `harness`, with no modes advertised yet (no turn has run). The mock's harness agents are
 * all as `own_agent::ensure` creates them (approvals off, no cap: `ModeContext::for_new_agent`), so an existing one is
 * judged as a new one; a harness the mock doesn't know is judged as Claude Code. Null: the pick may be stored.
 */
export function openModeRefusal(harness: string, raw: string): Refusal | null {
  const known: Harness = harness === 'codex' || harness === 'opencode' ? harness : 'claude-code'
  const s: MockSession = {
    id: '',
    harness: known,
    hitl: false,
    cap: null,
    desired: null,
    advertised: [],
    currentAgentModeId: null,
  }
  const selection = parseSelection(raw)
  if (!selection)
    return {
      status: 400,
      code: 'unknown_mode',
      message: 'unknown session mode; use plan, ask, auto_edit, auto or agent:<id>',
    }
  // `check_agent_mode` with nothing advertised: the agent's own modes wait for the first turn.
  if (selection.kind === 'agent')
    return resetsNatively(s)
      ? {
          status: 409,
          code: 'agent_modes_unknown',
          message:
            "the agent's own modes are known only after the session's first turn; pick a canonical mode now or the agent's mode after that turn",
        }
      : {
          status: 400,
          code: 'agent_mode_not_selectable',
          message: "this harness's own modes cannot be selected",
        }
  if (rank(selection.mode) > rank(ceilingOf(s)))
    return {
      status: 403,
      code: 'mode_above_ceiling',
      message: 'that mode is above what this agent allows',
    }
  return null
}

const coded = (r: Refusal) =>
  HttpResponse.json({ error: r.message, code: r.code }, { status: r.status })
const notFound = () =>
  coded({ status: 404, code: 'session_not_found', message: 'session not found' })

export function sessionModesHandlers(ctx: SessionModesCtx): HttpHandler[] {
  const isHarness = (h: string): h is Harness => h in MODE_MAPS
  const find = (id: unknown): MockSession | undefined => {
    const known = sessions.find((s) => s.id === String(id))
    if (known) return known
    // A session the coding-sessions mock opened: a fresh agent of its harness (no cap, HITL off), as the server
    // judges a session no turn has run in yet, holding the mode it was opened in.
    const coding = ctx.codingSession?.(String(id))
    if (!coding || !isHarness(coding.harness)) return undefined
    const session: MockSession = {
      id: String(id),
      harness: coding.harness,
      hitl: false,
      cap: null,
      desired: coding.desiredMode,
      advertised: [],
      currentAgentModeId: null,
    }
    sessions.push(session)
    return session
  }
  return [
    http.get('/api/sessions/:id/modes', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const session = find(params.id)
      return session ? HttpResponse.json({ data: viewOf(session) }) : notFound()
    }),
    // `get_new_session_modes`: what a new session on one's own harness agent offers. The mock judges every agent as a
    // fresh Claude Code agent (no cap, HITL off), as the server judges a new session that picked nothing.
    http.get('/api/harness-agents/:id/modes', () => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const fresh: MockSession = {
        id: '',
        harness: 'claude-code',
        hitl: false,
        cap: null,
        desired: null,
        advertised: [],
        currentAgentModeId: null,
      }
      return HttpResponse.json({ data: viewOf(fresh) })
    }),
    http.put('/api/sessions/:id/mode', async ({ params, request }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const session = find(params.id)
      if (!session) return notFound()
      const body: unknown = await request.json().catch(() => null)
      const mode = body && typeof body === 'object' ? (body as { mode?: unknown }).mode : undefined
      // Axum's Json rejection for a body the handler cannot read (plain text, 422).
      if (typeof mode !== 'string')
        return new HttpResponse(
          'Failed to deserialize the JSON body into the target type: missing field `mode`',
          { status: 422 },
        )
      const refusal = refusalFor(session, mode)
      if (refusal) return coded(refusal)
      session.desired = mode
      const { effective, warnings } = resolve(session)
      return HttpResponse.json({
        data: { desired: mode, effective, applies: 'next_turn', warnings },
      })
    }),
  ]
}
