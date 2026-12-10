/**
 * Harness-session mode mocks (the `session-modes` MOCKABLE group): `GET /api/sessions/{id}/modes`,
 * `GET /api/harness-agents/{id}/modes` and `PUT /api/sessions/{id}/mode`, as the OSS server's `sessions/routes.rs`
 * answers them — the `{data}` envelope, `{error, code}` errors (`session_not_found`, `unknown_mode`, …) and Axum's
 * plain-text 422 for a body without `mode`.
 *
 * The rules are `sessions/modes.rs` ported to TypeScript (`resolve`, `validate_pick`, `view`), so the mock refuses what
 * the server refuses: a pick above the agent's ceiling is a 403, an id the harness has no mode with a 400
 * `unknown_agent_mode`, a level the harness has no mode at a 400 `mode_unsupported_harness`. Each harness's modes are
 * the server's tables (`coding/modes/harness_modes.rs`), which the harness catalog lists too (`catalogModes`). A view
 * also carries what the server keeps for the CLI (`canonical`, `agent_modes`, `current_agent_mode_id`).
 *
 * Four seeded sessions (ids `5eed0021-*`): a fresh Claude Code session that never picked a mode (Manual), one that
 * picked Plan, an OpenCode session whose pick (build) the agent's cap holds down to plan, and a Codex session on its
 * default. A PUT changes the session for the rest of the test; `resetSessionModesMock()` restores them.
 */
import { http, HttpResponse, type HttpHandler } from 'msw'
import {
  SESSION_MODES,
  type HarnessMode,
  type ModeChoice,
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
  /** The harness a harness agent runs sessions of (the agents mock's `harness_id`); `undefined` when not known. */
  harnessOfAgent?(agentId: string): string | undefined
}

type Harness = 'claude-code' | 'codex' | 'opencode'

/** `coding/modes/harness_modes.rs`: each harness's own modes, strictest first, its default flagged. */
const HARNESS_MODES: Record<Harness, HarnessMode[]> = {
  'claude-code': [
    {
      id: 'plan',
      name: 'Plan',
      description: 'Create a plan before making changes',
      level: 'plan',
      default: false,
    },
    {
      id: 'default',
      name: 'Manual',
      description: 'Always ask before making changes',
      level: 'ask',
      default: true,
    },
    {
      id: 'acceptEdits',
      name: 'Accept edits',
      description: 'Automatically accept all file edits',
      level: 'auto_edit',
      default: false,
    },
    {
      id: 'bypassPermissions',
      name: 'Bypass permissions',
      description: 'Accepts all permissions',
      level: 'auto',
      default: false,
    },
  ],
  opencode: [
    {
      id: 'plan',
      name: 'plan',
      description: 'Plan mode. Disallows all edit tools.',
      level: 'plan',
      default: false,
    },
    {
      id: 'auto-edit',
      name: 'auto-edit',
      description: 'Edits the workspace without asking; commands still ask',
      level: 'auto_edit',
      default: true,
    },
    {
      id: 'build',
      name: 'build',
      description: 'The default agent. Executes tools based on configured permissions.',
      level: 'auto',
      default: false,
    },
  ],
  codex: [
    {
      id: 'read-only',
      name: 'Read-only',
      description: 'Requires approval to edit files and access the internet.',
      level: 'plan',
      default: false,
    },
    {
      id: 'workspace-write',
      name: 'Workspace access',
      description:
        'Edit workspace files; ask before writing outside the workspace or accessing the network.',
      level: 'auto_edit',
      default: true,
    },
    {
      id: 'agent-full-access',
      name: 'Full access',
      description: 'Unrestricted access to the internet and any file on your computer',
      level: 'auto',
      default: false,
    },
  ],
}

const isHarness = (h: string): h is Harness => h in HARNESS_MODES

/** The harness catalog's `modes` for `harness` (`routes.rs` `HarnessView`); none for a harness Nasiko cannot drive. */
export const catalogModes = (harness: string): HarnessMode[] =>
  isHarness(harness) ? HARNESS_MODES[harness] : []

interface MockSession {
  id: string
  harness: Harness
  /** The agent's HITL flag: the legacy level is `ask` with it, `auto` without. */
  hitl: boolean
  /** `agents.max_session_mode`; null is no cap. */
  cap: SessionMode | null
  /** `chat_sessions.desired_mode`, as stored (`agent:<id>` or a level name); null until the user picks one. */
  desired: string | null
  /** The adapter mode the agent last reported being in; null before a turn. */
  currentAgentModeId: string | null
}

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
    currentAgentModeId: null,
  },
  {
    id: SESSION_MODE_IDS.planned,
    harness: 'claude-code',
    hitl: false,
    cap: null,
    desired: 'agent:plan',
    currentAgentModeId: 'plan',
  },
  {
    id: SESSION_MODE_IDS.capped,
    harness: 'opencode',
    hitl: true,
    cap: 'ask',
    desired: 'agent:build',
    currentAgentModeId: 'plan',
  },
  {
    id: SESSION_MODE_IDS.codex,
    harness: 'codex',
    hitl: false,
    cap: null,
    desired: null,
    currentAgentModeId: null,
  },
]

let sessions: MockSession[] = seedSessions()
export const resetSessionModesMock = () => {
  sessions = seedSessions()
}
export const sessionModesMockState = () => sessions

/** A session (or a first one) on a harness agent as `own_agent::ensure` creates it: approvals off, no cap. */
const freshSession = (id: string, harness: Harness, desired: string | null): MockSession => ({
  id,
  harness,
  hitl: false,
  cap: null,
  desired,
  currentAgentModeId: null,
})

const rank = (mode: SessionMode) => SESSION_MODES.indexOf(mode)
/** `modes::ceiling_of`: the administrator's cap, else what the agent's own HITL flag allows (`auto`, or `ask`). */
const ceilingOf = (s: MockSession): SessionMode => s.cap ?? (s.hitl ? 'ask' : 'auto')

/** `HarnessModes::held_under`: the loosest mode no looser than `level`, else the strictest. */
function heldUnder(modes: readonly HarnessMode[], level: SessionMode): HarnessMode {
  const fits = modes.filter((m) => rank(m.level) <= rank(level))
  return fits.at(-1) ?? modes[0]!
}

type Selection = { kind: 'canonical'; mode: SessionMode } | { kind: 'agent'; id: string }

/** `ModeSelection::from_str`: `agent:<id>` (a non-empty id), or a level name; anything else is unreadable. */
function parseSelection(raw: string): Selection | null {
  if (raw.startsWith('agent:'))
    return raw.length > 'agent:'.length ? { kind: 'agent', id: raw.slice('agent:'.length) } : null
  const mode = SESSION_MODES.find((m) => m === raw)
  return mode ? { kind: 'canonical', mode } : null
}

/** `modes::picked_mode`: the mode a stored pick names, or the harness's default; a pick naming none runs stricter. */
function pickedMode(
  modes: readonly HarnessMode[],
  requested: Selection | null,
  warnings: string[],
): HarnessMode {
  if (!requested) return modes.find((m) => m.default)!
  const named =
    requested.kind === 'agent'
      ? modes.find((m) => m.id === requested.id)
      : modes.find((m) => m.level === requested.mode)
  if (named) return named
  const [level, label] =
    requested.kind === 'agent'
      ? (['plan', requested.id] as const)
      : ([requested.mode, requested.mode] as const)
  const held = heldUnder(modes, level)
  warnings.push(`this harness has no mode ${label}; running as ${held.name}`)
  return held
}

/** `modes::resolve`: the pick (or the default) held under the ceiling. */
function resolve(s: MockSession) {
  const warnings: string[] = []
  const ceiling = ceilingOf(s)
  let requested: Selection | null = null
  if (s.desired !== null) {
    requested = parseSelection(s.desired)
    if (!requested) {
      warnings.push('the stored session mode could not be read; running as plan')
      requested = { kind: 'canonical', mode: 'plan' }
    }
  }
  const modes = HARNESS_MODES[s.harness]
  const wanted = pickedMode(modes, requested, warnings)
  let mode = wanted
  if (rank(wanted.level) > rank(ceiling)) {
    mode = heldUnder(modes, ceiling)
    warnings.push(`this agent allows at most ${ceiling}, so ${wanted.name} runs as ${mode.name}`)
  }
  return { mode, effective: mode.level, ceiling, warnings }
}

/** What the server sends besides the picker's fields, for the CLI (`canonical`, `agent_modes`). */
interface CliFields {
  canonical: { mode: SessionMode; enabled: boolean; reason?: string }[]
  agent_modes: {
    id: string
    name: string
    description: string | null
    selectable: boolean
    counts_as: SessionMode
    reason?: string
  }[]
  current_agent_mode_id: string | null
}

/** `modes::view`. */
function viewOf(s: MockSession): SessionModes & CliFields {
  const { mode, effective, ceiling, warnings } = resolve(s)
  const harnessModes = HARNESS_MODES[s.harness]
  const above = (level: SessionMode) => rank(level) > rank(ceiling)
  const modes: ModeChoice[] = harnessModes.map((m) => ({
    ...m,
    selectable: !above(m.level),
    reason: above(m.level) ? 'above_ceiling' : null,
  }))
  return {
    modes,
    current_mode_id: mode.id,
    desired: s.desired,
    effective,
    ceiling,
    canonical: SESSION_MODES.map((level) => {
      const reason = above(level)
        ? 'above_ceiling'
        : harnessModes.some((m) => m.level === level)
          ? undefined
          : 'mode_unsupported_harness'
      return { mode: level, enabled: reason === undefined, ...(reason ? { reason } : {}) }
    }),
    agent_modes: harnessModes.map((m) => ({
      id: m.id,
      name: m.name,
      description: m.description ?? null,
      selectable: !above(m.level),
      counts_as: m.level,
      ...(above(m.level) ? { reason: 'above_ceiling' } : {}),
    })),
    current_agent_mode_id: s.currentAgentModeId,
    warnings,
  }
}

export interface Refusal {
  status: number
  code: string
  message: string
}

const UNKNOWN_MODE: Refusal = {
  status: 400,
  code: 'unknown_mode',
  message:
    "unknown session mode; use one of the harness's modes (agent:<id>) or plan, ask, auto_edit, auto",
}

/**
 * `modes::validate_pick`, in the server's order: what to store (`agent:<id>` for a harness mode, by id or bare id; a
 * level name as itself), or the refusal.
 */
function checkPick(s: MockSession, raw: string): { stored: string } | { refusal: Refusal } {
  const modes = HARNESS_MODES[s.harness]
  let mode: HarnessMode | undefined
  let stored: string
  if (raw.startsWith('agent:')) {
    const selection = parseSelection(raw)
    if (!selection) return { refusal: UNKNOWN_MODE }
    mode = modes.find((m) => selection.kind === 'agent' && m.id === selection.id)
    if (!mode)
      return {
        refusal: {
          status: 400,
          code: 'unknown_agent_mode',
          message: 'the harness has no mode with that id',
        },
      }
    stored = `agent:${mode.id}`
  } else {
    const level = SESSION_MODES.find((m) => m === raw)
    if (level) {
      mode = modes.find((m) => m.level === level)
      if (!mode)
        return {
          refusal: {
            status: 400,
            code: 'mode_unsupported_harness',
            message: 'this harness cannot be held to that session mode',
          },
        }
      stored = level
    } else {
      // A bare id names a harness mode too; it is stored the way the picker sends it.
      mode = modes.find((m) => m.id === raw)
      if (!mode) return { refusal: UNKNOWN_MODE }
      stored = `agent:${mode.id}`
    }
  }
  if (rank(mode.level) > rank(ceilingOf(s)))
    return {
      refusal: {
        status: 403,
        code: 'mode_above_ceiling',
        message: 'that mode is above what this agent allows',
      },
    }
  return { stored }
}

/**
 * `routes.rs` `open_mode` (`POST /api/sessions` with a `mode`): the pick checked as `validate_pick` checks it against the
 * caller's harness agent for `harness`. The mock's harness agents are all as `own_agent::ensure` creates them
 * (approvals off, no cap: `ModeContext::for_new_agent`), so an existing one is judged as a new one; a harness the mock
 * doesn't know is judged as Claude Code. What to store, or the refusal.
 */
export function openMode(harness: string, raw: string): { stored: string } | { refusal: Refusal } {
  return checkPick(freshSession('', isHarness(harness) ? harness : 'claude-code', null), raw)
}

const coded = (r: Refusal) =>
  HttpResponse.json({ error: r.message, code: r.code }, { status: r.status })
const notFound = () =>
  coded({ status: 404, code: 'session_not_found', message: 'session not found' })

export function sessionModesHandlers(ctx: SessionModesCtx): HttpHandler[] {
  const find = (id: unknown): MockSession | undefined => {
    const known = sessions.find((s) => s.id === String(id))
    if (known) return known
    // A session the coding-sessions mock opened: a fresh agent of its harness (no cap, HITL off), holding the mode it
    // was opened in.
    const coding = ctx.codingSession?.(String(id))
    if (!coding || !isHarness(coding.harness)) return undefined
    const session = freshSession(String(id), coding.harness, coding.desiredMode)
    sessions.push(session)
    return session
  }
  return [
    http.get('/api/sessions/:id/modes', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const session = find(params.id)
      return session ? HttpResponse.json({ data: viewOf(session) }) : notFound()
    }),
    // `get_new_session_modes`: what a new session on one's own harness agent offers, judged as the mock's agents all
    // are (no cap, HITL off), on the agent's harness (Claude Code when the agents mock doesn't name one).
    http.get('/api/harness-agents/:id/modes', ({ params }) => {
      if (!ctx.loggedIn()) return ctx.unauthorized()
      const harness = ctx.harnessOfAgent?.(String(params.id)) ?? 'claude-code'
      const fresh = freshSession('', isHarness(harness) ? harness : 'claude-code', null)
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
      const checked = checkPick(session, mode)
      if ('refusal' in checked) return coded(checked.refusal)
      session.desired = checked.stored
      const resolved = resolve(session)
      return HttpResponse.json({
        data: {
          desired: checked.stored,
          mode_id: resolved.mode.id,
          effective: resolved.effective,
          applies: 'next_turn',
          warnings: resolved.warnings,
        },
      })
    }),
  ]
}
