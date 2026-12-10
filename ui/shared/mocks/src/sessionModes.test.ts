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

describe('GET /api/sessions/{id}/modes', () => {
  it('answers the feature’s wire type for every seeded session', async () => {
    for (const id of Object.values(SESSION_MODE_IDS)) {
      const res = await modes(id)
      expect(res.status).toBe(200)
      sessionModesSchema.parse(await data(res))
    }
  })

  it('runs a session that never picked a mode in ask', async () => {
    const view = sessionModesSchema.parse(await data(await modes(SESSION_MODE_IDS.fresh)))
    expect(view).toMatchObject({
      desired: null,
      effective: 'ask',
      ceiling: 'auto_edit',
    })
    expect(view.agent_modes).toEqual([])
    expect(view.canonical.map((c) => c.enabled)).toEqual([true, true, true, false])
  })

  it('holds a pick under the agent’s ceiling and says so', async () => {
    const view = sessionModesSchema.parse(await data(await modes(SESSION_MODE_IDS.capped)))
    expect(view).toMatchObject({ desired: 'auto', effective: 'ask', ceiling: 'ask' })
    expect(view.warnings).toEqual(['this agent allows at most ask, so auto runs as ask'])
    expect(view.canonical.filter((c) => !c.enabled).map((c) => [c.mode, c.reason])).toEqual([
      ['auto_edit', 'above_ceiling'],
      ['auto', 'above_ceiling'],
    ])
    // OpenCode's `build` is what Ask and Auto map to, so it counts as Auto: over the cap, as is
    // `auto-edit`, Auto-edit's own agent.
    expect(view.agent_modes.map((m) => [m.id, m.counts_as, m.selectable, m.reason])).toEqual([
      ['build', 'auto', false, 'above_ceiling'],
      ['plan', 'plan', true, undefined],
      ['auto-edit', 'auto_edit', false, 'above_ceiling'],
    ])
  })

  it('lists a harness’s own modes but will not select them when it cannot be reset natively', async () => {
    const view = sessionModesSchema.parse(await data(await modes(SESSION_MODE_IDS.codex)))
    expect(view.agent_modes.every((m) => !m.selectable)).toBe(true)
    expect(new Set(view.agent_modes.map((m) => m.reason))).toEqual(
      new Set(['agent_mode_not_selectable']),
    )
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
  it('stores a pick for the next turn, and what it runs as', async () => {
    const res = await pick(SESSION_MODE_IDS.fresh, { mode: 'ask' })
    expect(res.status).toBe(200)
    expect(pickedSchema.parse(await data(res))).toEqual({
      desired: 'ask',
      effective: 'ask',
      applies: 'next_turn',
      warnings: [],
    })
    expect(sessionModesMockState().find((s) => s.id === SESSION_MODE_IDS.fresh)!.desired).toBe(
      'ask',
    )
    // The view reads the new pick back.
    expect(sessionModesSchema.parse(await data(await modes(SESSION_MODE_IDS.fresh)))).toMatchObject(
      {
        desired: 'ask',
      },
    )
  })

  it('takes an agent’s own mode, and runs it as the Nasiko mode it counts as', async () => {
    const res = await pick(SESSION_MODE_IDS.planned, { mode: 'agent:default' })
    expect(pickedSchema.parse(await data(res))).toMatchObject({
      desired: 'agent:default',
      effective: 'ask',
    })
  })

  it.each([
    ['not a mode', { mode: 'yolo' }, 400, 'unknown_mode'],
    ['an empty agent id', { mode: 'agent:' }, 400, 'unknown_mode'],
    ['above the ceiling', { mode: 'auto' }, 403, 'mode_above_ceiling'],
    ['an agent mode above the ceiling', { mode: 'agent:build' }, 403, 'mode_above_ceiling'],
  ])('refuses %s on a capped session', async (_why, body, status, code) => {
    const res = await pick(SESSION_MODE_IDS.capped, body)
    expect(res.status).toBe(status)
    expect((await refusal(res)).code).toBe(code)
    expect(sessionModesMockState().find((s) => s.id === SESSION_MODE_IDS.capped)!.desired).toBe(
      'auto',
    )
  })

  it('refuses an agent mode the agent does not offer, and any on a harness it cannot reset', async () => {
    const unknown = await pick(SESSION_MODE_IDS.planned, { mode: 'agent:nope' })
    expect([unknown.status, (await refusal(unknown)).code]).toEqual([400, 'unknown_agent_mode'])
    const codex = await pick(SESSION_MODE_IDS.codex, { mode: 'agent:read-only' })
    expect([codex.status, (await refusal(codex)).code]).toEqual([400, 'agent_mode_not_selectable'])
  })

  it('is Axum’s plain-text 422 for a body without a mode, a 404 for a missing session, a 401 signed out', async () => {
    const bad = await pick(SESSION_MODE_IDS.fresh, {})
    expect(bad.status).toBe(422)
    expect(await bad.text()).toContain('missing field `mode`')
    expect((await pick('5eed0021-0000-4000-8000-0000000000ff', { mode: 'plan' })).status).toBe(404)
    configureMocks({ seed, now, loggedIn: false })
    expect((await pick(SESSION_MODE_IDS.fresh, { mode: 'plan' })).status).toBe(401)
  })
})
