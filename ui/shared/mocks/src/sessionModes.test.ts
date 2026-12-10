/**
 * The session-mode mock keeps the server's rules (`oss/server/src/sessions/modes.rs`): what it answers parses as the
 * feature's wire types, and what the server refuses it refuses, with the server's codes and statuses.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { pickedSchema, sessionModesSchema } from '@nasiko/features/session-modes/types'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { configureMocks } from './handlers'
import { SESSION_MODE_IDS, sessionModesMockState } from './sessionModes'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true }))

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const modes = (id: string) => fetch(url(`/api/sessions/${id}/modes`))
const pick = (id: string, body: unknown) =>
  fetch(url(`/api/sessions/${id}/mode`), {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
const data = async (res: Response) => ((await res.json()) as { data: unknown }).data
const refusal = async (res: Response) => (await res.json()) as { error: string; code: string }
const view = async (id: string) => sessionModesSchema.parse(await data(await modes(id)))
const stored = (id: string) => sessionModesMockState().find((s) => s.id === id)!.desired

describe('GET /api/sessions/{id}/modes', () => {
  it('answers the feature’s wire type for every seeded session, with the CLI’s fields beside it', async () => {
    for (const id of Object.values(SESSION_MODE_IDS)) {
      const res = await modes(id)
      expect(res.status).toBe(200)
      const raw = (await data(res)) as Record<string, unknown>
      sessionModesSchema.parse(raw)
      expect(raw).toHaveProperty('canonical')
      expect(raw).toHaveProperty('agent_modes')
    }
  })

  it('runs a session that never picked a mode in its harness’s default', async () => {
    const fresh = await view(SESSION_MODE_IDS.fresh)
    expect(fresh).toMatchObject({
      current_mode_id: 'default',
      desired: null,
      effective: 'ask',
      ceiling: 'auto',
    })
    expect(fresh.modes?.map((m) => [m.id, m.name, m.level, m.default, m.selectable])).toEqual([
      ['plan', 'Plan', 'plan', false, true],
      ['default', 'Manual', 'ask', true, true],
      ['acceptEdits', 'Accept edits', 'auto_edit', false, true],
      ['bypassPermissions', 'Bypass permissions', 'auto', false, true],
    ])
    const codex = await view(SESSION_MODE_IDS.codex)
    expect([codex.current_mode_id, codex.effective]).toEqual(['workspace-write', 'auto_edit'])
    expect(codex.modes?.map((m) => m.name)).toEqual([
      'Read-only',
      'Workspace access',
      'Full access',
    ])
  })

  it('holds a pick under the agent’s ceiling and says so', async () => {
    const capped = await view(SESSION_MODE_IDS.capped)
    expect(capped).toMatchObject({
      desired: 'agent:build',
      current_mode_id: 'plan',
      effective: 'plan',
      ceiling: 'ask',
    })
    expect(capped.warnings).toEqual(['this agent allows at most ask, so build runs as plan'])
    expect(capped.modes?.map((m) => [m.id, m.selectable, m.reason])).toEqual([
      ['plan', true, null],
      ['auto-edit', false, 'above_ceiling'],
      ['build', false, 'above_ceiling'],
    ])
  })

  it('is a coded 404 for a session that is not there, and a 401 when signed out', async () => {
    const missing = await modes('5eed0021-0000-4000-8000-0000000000ff')
    expect(missing.status).toBe(404)
    expect(await refusal(missing)).toEqual({
      error: 'session not found',
      code: 'session_not_found',
    })
    configureMocks({ seed, now, loggedIn: false })
    expect((await modes(SESSION_MODE_IDS.fresh)).status).toBe(401)
  })
})

describe('PUT /api/sessions/{id}/mode', () => {
  it('stores a harness mode for the next turn, and what it runs as', async () => {
    const res = await pick(SESSION_MODE_IDS.fresh, { mode: 'agent:acceptEdits' })
    expect(res.status).toBe(200)
    expect(pickedSchema.parse(await data(res))).toEqual({
      desired: 'agent:acceptEdits',
      mode_id: 'acceptEdits',
      effective: 'auto_edit',
      applies: 'next_turn',
      warnings: [],
    })
    expect(stored(SESSION_MODE_IDS.fresh)).toBe('agent:acceptEdits')
    // The view reads the new pick back.
    expect(await view(SESSION_MODE_IDS.fresh)).toMatchObject({
      desired: 'agent:acceptEdits',
      current_mode_id: 'acceptEdits',
    })
  })

  it('reads a bare name as a level first: on Codex `auto` is Full access, `agent:<id>` its own mode', async () => {
    const level = await pick(SESSION_MODE_IDS.codex, { mode: 'auto' })
    expect(pickedSchema.parse(await data(level))).toMatchObject({
      desired: 'auto',
      mode_id: 'agent-full-access',
    })
    const own = await pick(SESSION_MODE_IDS.codex, { mode: 'agent:workspace-write' })
    expect(pickedSchema.parse(await data(own))).toMatchObject({
      desired: 'agent:workspace-write',
      mode_id: 'workspace-write',
      effective: 'auto_edit',
    })
  })

  it('stores a bare harness id as `agent:<id>`', async () => {
    const res = await pick(SESSION_MODE_IDS.fresh, { mode: 'acceptEdits' })
    expect(pickedSchema.parse(await data(res)).desired).toBe('agent:acceptEdits')
  })

  it.each([
    ['not a mode', { mode: 'yolo' }, 400, 'unknown_mode'],
    ['an empty agent id', { mode: 'agent:' }, 400, 'unknown_mode'],
    ['an id the harness has no mode with', { mode: 'agent:default' }, 400, 'unknown_agent_mode'],
    ['a level the harness has no mode at', { mode: 'ask' }, 400, 'mode_unsupported_harness'],
    ['above the ceiling', { mode: 'agent:auto-edit' }, 403, 'mode_above_ceiling'],
    ['a level above the ceiling', { mode: 'auto' }, 403, 'mode_above_ceiling'],
  ])('refuses %s on a capped OpenCode session', async (_why, body, status, code) => {
    const res = await pick(SESSION_MODE_IDS.capped, body)
    expect(res.status).toBe(status)
    expect((await refusal(res)).code).toBe(code)
    expect(stored(SESSION_MODE_IDS.capped)).toBe('agent:build')
  })

  it('is Axum’s plain-text 422 for a body without a mode, a 404 for a missing session, a 401 signed out', async () => {
    const bad = await pick(SESSION_MODE_IDS.fresh, {})
    expect(bad.status).toBe(422)
    expect(await bad.text()).toContain('missing field `mode`')
    expect(
      (await pick('5eed0021-0000-4000-8000-0000000000ff', { mode: 'agent:plan' })).status,
    ).toBe(404)
    configureMocks({ seed, now, loggedIn: false })
    expect((await pick(SESSION_MODE_IDS.fresh, { mode: 'agent:plan' })).status).toBe(401)
  })
})

describe('GET /api/harness-agents/{id}/modes', () => {
  it('answers a new session’s modes on a fresh agent of the agent’s harness', async () => {
    const res = await fetch(url('/api/harness-agents/not-a-known-agent/modes'))
    const fresh = sessionModesSchema.parse(await data(res))
    // An agent the mock doesn't know is judged as a Claude Code one.
    expect([fresh.current_mode_id, fresh.desired, fresh.ceiling]).toEqual(['default', null, 'auto'])
    expect(fresh.modes?.every((m) => m.selectable)).toBe(true)
  })
})
