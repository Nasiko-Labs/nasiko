/**
 * A session's one status in Code's list and rail (logic.ts `sessionStatus`): first match wins, Needs approval, Working,
 * Failed, Finished, then the sandbox's state; what counts as unseen (`turnUnseen`); and the per-person record of what
 * was seen (seen.ts), under the drafts prefix so a sign-out clears it. Chat's `pendingBySession` places approvals.
 */
import { act, renderHook } from '@testing-library/react'
import { describe, expect, it } from 'vitest'
import { DRAFT_PREFIX } from '@nasiko/app-core/draftKeys'
import type { CodingSession } from '@nasiko/features/chat/coding/api'
import { pendingBySession } from '@nasiko/features/chat/pending'
import type { HitlDto } from '@nasiko/features/chat/types'
import { isUnread, sessionStatus, statusLabel, turnUnseen } from './logic'
import { markSeen, useSeen, type Seen } from './seen'

const T0 = Date.parse('2026-12-08T10:00:00Z')
const iso = (ms: number) => new Date(ms).toISOString()

const session = (over: Partial<CodingSession>): CodingSession => ({
  session_id: 's',
  harness: 'codex',
  agent_id: 'a',
  runtime_state: 'running',
  sandbox_ref: null,
  last_turn_at: null,
  suspended_at: null,
  workspace_repo: null,
  desired_mode: null,
  running_turn_id: null,
  ...over,
})
const NONE_SEEN: Seen = { since: T0, seen: {} }
const at = (over: Partial<Parameters<typeof sessionStatus>[1]> = {}) => ({
  approvals: 0,
  live: false,
  open: false,
  seen: NONE_SEEN,
  ...over,
})

describe('sessionStatus', () => {
  // A session where everything applies at once: an approval waits, a turn runs, and a failed turn ended unseen.
  const everything = session({
    running_turn_id: 'task-2',
    last_turn_at: iso(T0 + 60_000),
    last_turn_state: 'failed',
  })

  it('takes the first that applies: approval, working, failed, finished, then the state', () => {
    expect(sessionStatus(everything, at({ approvals: 1, live: true }))).toEqual({
      kind: 'approval',
    })
    expect(sessionStatus(everything, at({ live: true }))).toEqual({ kind: 'working' })
    expect(sessionStatus({ ...everything, running_turn_id: null }, at())).toEqual({
      kind: 'failed',
    })
    expect(
      sessionStatus({ ...everything, running_turn_id: null, last_turn_state: 'completed' }, at()),
    ).toEqual({ kind: 'finished' })
    expect(
      sessionStatus({ ...everything, running_turn_id: null, last_turn_at: iso(T0 - 1) }, at()),
    ).toEqual({ kind: 'state', state: 'running' })
  })

  it('is working while this tab runs a turn the server hasn’t listed yet', () => {
    expect(sessionStatus(session({}), at({ live: true }))).toEqual({ kind: 'working' })
  })

  it('reads a stopped turn that ended unseen as finished, not failed', () => {
    const s = session({ last_turn_at: iso(T0 + 1), last_turn_state: 'canceled' })
    expect(sessionStatus(s, at())).toEqual({ kind: 'finished' })
  })

  it('has nothing unseen in the open session, and a failed one opened since reads its state', () => {
    const s = session({ last_turn_at: iso(T0 + 1), last_turn_state: 'failed' })
    expect(sessionStatus(s, at({ open: true }))).toEqual({ kind: 'state', state: 'running' })
    const seen = { since: T0, seen: { s: iso(T0 + 1) } }
    expect(sessionStatus(s, at({ seen }))).toEqual({ kind: 'state', state: 'running' })
    // An older server sends no last_turn_state: an unseen turn is Finished.
    expect(sessionStatus({ ...s, last_turn_state: undefined }, at())).toEqual({ kind: 'finished' })
  })

  it('is null for a state this client doesn’t know, and words each status', () => {
    expect(sessionStatus(session({ runtime_state: 'hibernating' }), at())).toBeNull()
    expect(statusLabel({ kind: 'approval' })).toBe('Needs approval')
    expect(statusLabel({ kind: 'state', state: 'parked' })).toBe('Sleeping')
    expect(isUnread({ kind: 'finished' })).toBe(true)
    expect(isUnread({ kind: 'failed' })).toBe(true)
    expect(isUnread({ kind: 'working' })).toBe(false)
    expect(isUnread(null)).toBe(false)
  })
})

describe('turnUnseen', () => {
  it('compares the server’s stamps when the session was seen, else the time records began', () => {
    expect(turnUnseen(iso(T0 + 5), iso(T0), 0)).toBe(true)
    expect(turnUnseen(iso(T0), iso(T0), 0)).toBe(false)
    // The same instant written differently is still the same turn.
    expect(turnUnseen('2026-12-08T10:00:00.000Z', '2026-12-08T10:00:00Z', 0)).toBe(false)
    // Seen before its first turn ended ('').
    expect(turnUnseen(iso(T0), '', 0)).toBe(true)
    expect(turnUnseen(iso(T0 + 1), undefined, T0)).toBe(true)
    expect(turnUnseen(iso(T0 - 1), undefined, T0)).toBe(false)
  })

  it('is false with no turn, or a stamp that isn’t a time', () => {
    expect(turnUnseen(null, undefined, 0)).toBe(false)
    expect(turnUnseen('soon', undefined, 0)).toBe(false)
  })
})

describe('the seen record', () => {
  const stored = (sub: string) =>
    JSON.parse(localStorage.getItem(`${DRAFT_PREFIX}${sub}:meta:codeSeen`) ?? 'null') as Seen | null

  it('starts now, under the drafts prefix, and records what an open session showed', () => {
    const before = Date.now()
    const { result } = renderHook(() => useSeen('u-1'))
    expect(result.current.since).toBeGreaterThanOrEqual(before)
    expect(stored('u-1')).toEqual({ since: result.current.since, seen: {} })
    act(() => markSeen('u-1', 's-1', iso(T0)))
    act(() => markSeen('u-1', 's-2', null))
    expect(result.current.seen).toEqual({ 's-1': iso(T0), 's-2': '' })
    expect(stored('u-1')?.seen).toEqual({ 's-1': iso(T0), 's-2': '' })
  })

  it('is each person’s own, and read back from storage as a list mounts', () => {
    localStorage.setItem(
      `${DRAFT_PREFIX}u-2:meta:codeSeen`,
      JSON.stringify({ since: 5, seen: { s: iso(T0) } }),
    )
    const { result } = renderHook(() => useSeen('u-2'))
    expect(result.current).toMatchObject({ since: 5, seen: { s: iso(T0) } })
    // Another person's record isn't theirs.
    const other = renderHook(() => useSeen('u-3'))
    expect(other.result.current.seen).toEqual({})
  })

  it('survives blocked storage for the page', () => {
    const real = Object.getOwnPropertyDescriptor(globalThis, 'localStorage')
    Object.defineProperty(globalThis, 'localStorage', {
      configurable: true,
      get() {
        throw new Error('blocked')
      },
    })
    try {
      const { result } = renderHook(() => useSeen('u-4'))
      act(() => markSeen('u-4', 's', iso(T0)))
      expect(result.current.seen).toEqual({ s: iso(T0) })
    } finally {
      if (real) Object.defineProperty(globalThis, 'localStorage', real)
    }
  })
})

describe('pendingBySession', () => {
  const row = (id: string, execution: Partial<HitlDto['execution']>, status = 'pending') =>
    ({
      id,
      status,
      execution: {
        origin: 'coding_agent',
        agent_id: null,
        task_id: null,
        context_id: null,
        chat_session_id: null,
        maf_execution_id: null,
        maf_step_index: null,
        ...execution,
      },
    }) as HitlDto

  it('places a coding agent’s approval by its session, others by the index or their chat', () => {
    const counts = pendingBySession(
      [
        row('h1', { context_id: 's1' }),
        row('h2', { context_id: 's1' }),
        // The orchestrator's chat id on a coding approval doesn't hide its session.
        row('h3', { context_id: 's2', chat_session_id: 'orchestrator-chat' }),
        row('h4', { origin: 'mcp_tool', context_id: 's3' }),
        row('h5', { origin: 'mcp_tool' }),
        row('h6', { context_id: 's1' }, 'resolved'),
        // Not one of the caller's sessions (a superuser's view of someone else's).
        row('h7', { context_id: 'someone-else' }),
      ],
      new Set(['s1', 's2', 's3']),
      new Map([['h5', 's3']]),
    )
    expect(Object.fromEntries(counts)).toEqual({ s1: 2, s2: 1, s3: 1 })
  })
})
