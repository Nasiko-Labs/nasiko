/**
 * The coding-session mock keeps the server's contract (`oss/server/src/sessions/routes.rs`): what it answers parses as
 * the feature's wire types, it refuses what the server refuses in the server's order, and an open leaves what the
 * server leaves behind: the caller's harness agent (once per harness) and the session's chat.
 */
import { afterEach, describe, expect, it } from 'vitest'
import {
  codingSessionSchema,
  codingSessionsPageSchema,
  harnessesSchema,
} from '@nasiko/features/chat/coding/types'
import { chatKind } from '@nasiko/features/chat/format'
import { toolCallsToSteps } from '@nasiko/features/chat/recorded'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { chatMockRows } from './chatStore'
import {
  codingSessionsMockState,
  SEEDED_CODING_SESSION,
  SEEDED_CODING_TURN,
} from './codingSessions'
import { configureMocks, mockCtx } from './handlers'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, chatVariants: [] }))

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const harnesses = () => fetch(url('/api/harnesses'))
const open = (body: unknown) =>
  fetch(url('/api/sessions'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
  })
const read = (id: string) => fetch(url(`/api/sessions/${id}`))
const data = async (res: Response) => ((await res.json()) as { data: unknown }).data
const refusal = async (res: Response) => (await res.json()) as { error: string; code: string }
const agents = async () =>
  (await (await fetch(url('/api/agents?limit=100'))).json()) as {
    id: string
    name: string
    display_name: string
    status: string
    owner_id: string
    workload_kind: string
    harness_id: string | null
  }[]

describe('GET /api/harnesses', () => {
  it('lists the three harnesses by id, in a one-page envelope', async () => {
    const res = await harnesses()
    expect(res.status).toBe(200)
    const body = (await res.json()) as Record<string, unknown>
    expect(body).toMatchObject({ has_more: false, next_cursor: null, prev_cursor: null })
    const list = harnessesSchema.parse(body.data)
    expect(list.map((h) => [h.id, h.name])).toEqual([
      ['claude-code', 'Claude Code'],
      ['codex', 'Codex'],
      ['opencode', 'OpenCode'],
    ])
    expect(list[1]).toMatchObject({
      id: 'codex',
      name: 'Codex',
      image: 'nasiko/harness-codex:latest',
      protocol_version: 1,
      enabled: true,
    })
    // Each harness lists its own modes, its default flagged (`HarnessView.modes`).
    expect(list[1]!.modes?.map((m) => [m.id, m.name, m.level, m.default])).toEqual([
      ['read-only', 'Read-only', 'plan', false],
      ['workspace-write', 'Workspace access', 'auto_edit', true],
      ['agent-full-access', 'Full access', 'auto', false],
    ])
  })

  it.each(['coding-off', 'coding-not-ready'] as const)(
    'is empty under %s, and a 401 signed out',
    async (v) => {
      configureMocks({ chatVariants: [v] })
      expect(harnessesSchema.parse(await data(await harnesses()))).toEqual([])
      configureMocks({ loggedIn: false })
      expect((await harnesses()).status).toBe(401)
    },
  )
})

describe('POST /api/sessions', () => {
  it('opens a session starting, with the caller’s harness agent and a coding chat', async () => {
    const res = await open({ harness: 'codex', repo: '  https://github.com/acme/app.git ' })
    expect(res.status).toBe(201)
    const view = codingSessionSchema.parse(await data(res))
    expect(view).toMatchObject({
      harness: 'codex',
      runtime_state: 'starting',
      workspace_repo: 'https://github.com/acme/app.git',
      sandbox_ref: null,
      last_turn_at: null,
      suspended_at: null,
      desired_mode: null,
      running_turn_id: null,
      title: 'Coding session',
    })
    // Every view carries when the session was opened.
    expect(view.created_at).toBe(new Date(now()).toISOString())
    const agent = (await agents()).find((a) => a.id === view.agent_id)
    expect(agent).toMatchObject({
      name: 'harness-codex',
      display_name: 'Codex sessions',
      status: 'parked',
      workload_kind: 'harness',
      harness_id: 'codex',
    })
    const row = chatMockRows().find((r) => r.session_id === view.session_id)!
    expect(row).toMatchObject({
      agent_id: view.agent_id,
      agent_url: null,
      agent_name: 'harness-codex',
      title: 'Coding session',
      is_coding_agent: false,
      harness: 'codex',
      runtime_state: 'starting',
    })
    expect(chatKind(row)).toBe('coding')
    // The chat list answers it too.
    const list = (await (await fetch(url('/api/chat/sessions?limit=100'))).json()) as {
      data: { session_id: string; harness: string | null }[]
    }
    expect(list.data.find((r) => r.session_id === view.session_id)?.harness).toBe('codex')
  })

  it('creates the harness agent once per harness, and none for a refused open', async () => {
    const first = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    const second = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    const other = codingSessionSchema.parse(await data(await open({ harness: 'opencode' })))
    expect(second.agent_id).toBe(first.agent_id)
    expect(second.session_id).not.toBe(first.session_id)
    expect(other.agent_id).not.toBe(first.agent_id)
    expect(first.workspace_repo).toBeNull()
    await open({ harness: 'claude-code', repo: 'http://github.com/acme/app' })
    const own = (await agents()).filter((a) => a.workload_kind === 'harness')
    expect(own.map((a) => a.name).sort()).toEqual(['harness-codex', 'harness-opencode'])
  })

  it.each([
    ['not a URL', 'github.com/acme/app', 'repo must be a URL'],
    ['the scp form', 'git@github.com:acme/app.git', 'use ssh://git@host/org/repo.git'],
    ['http', 'http://github.com/acme/app', 'repo scheme must be https or ssh'],
    ['a password', 'https://me:secret@github.com/acme/app', 'repo URL must not embed credentials'],
    ['a user on https', 'https://me@github.com/acme/app', 'repo URL must not embed credentials'],
    ['another host', 'https://example.com/acme/app', 'repo host is not in the allowed list'],
    ['a long URL', `https://github.com/${'a'.repeat(2048)}`, 'repo is too long'],
  ])('refuses a repo with %s (400 invalid_repo)', async (_why, repo, error) => {
    const res = await open({ harness: 'codex', repo })
    expect(res.status).toBe(400)
    expect(await refusal(res)).toEqual({ error, code: 'invalid_repo' })
  })

  it('takes ssh with a git user', async () => {
    const res = await open({ harness: 'codex', repo: 'ssh://git@gitlab.com/acme/app.git' })
    expect(res.status).toBe(201)
  })

  it('checks the repo, then the harness, then whether sessions are on, then readiness', async () => {
    const unknown = await open({ harness: 'cursor' })
    expect([unknown.status, (await refusal(unknown)).code]).toEqual([400, 'unknown_harness'])
    configureMocks({ chatVariants: ['coding-off'] })
    const badRepo = await open({ harness: 'cursor', repo: 'nope' })
    expect((await refusal(badRepo)).code).toBe('invalid_repo')
    expect((await refusal(await open({ harness: 'cursor' }))).code).toBe('unknown_harness')
    const off = await open({ harness: 'codex' })
    expect([off.status, await refusal(off)]).toEqual([
      403,
      {
        error: 'coding sessions are not enabled on this server',
        code: 'harness_sessions_disabled',
      },
    ])
    configureMocks({ chatVariants: ['coding-not-ready'] })
    const notReady = await open({ harness: 'codex' })
    expect([notReady.status, (await refusal(notReady)).code]).toEqual([503, 'harness_not_ready'])
    expect(codingSessionsMockState().sessions).toEqual([])
  })

  it('is a 409 when another agent of the caller holds the harness agent’s name', async () => {
    // An ordinary agent of the caller's renamed to what the harness agent would be called.
    const own = mockCtx
      .agents()
      .agents.find((a) => !a.deleted && a.owner_id === mockCtx.adminId && !a.workload_kind)!
    own.name = 'harness-codex'
    const res = await open({ harness: 'codex' })
    expect([res.status, (await refusal(res)).code]).toEqual([409, 'harness_agent_name_taken'])
    expect((await agents()).some((a) => a.workload_kind === 'harness')).toBe(false)
  })

  it('opens in a picked mode, stored as the session’s desired mode; none picked stays null', async () => {
    const planned = codingSessionSchema.parse(
      await data(await open({ harness: 'codex', mode: 'plan' })),
    )
    expect(planned.desired_mode).toBe('plan')
    expect(codingSessionSchema.parse(await data(await read(planned.session_id))).desired_mode).toBe(
      'plan',
    )
    const plain = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    expect(plain.desired_mode).toBeNull()
  })

  it('answers an opened session’s modes, from its harness and the mode it was opened in', async () => {
    const opened = codingSessionSchema.parse(
      await data(await open({ harness: 'claude-code', mode: 'agent:acceptEdits' })),
    )
    expect(opened.desired_mode).toBe('agent:acceptEdits')
    const res = await fetch(url(`/api/sessions/${opened.session_id}/modes`))
    expect(res.status).toBe(200)
    const view = (await data(res)) as {
      desired: string
      current_mode_id: string
      effective: string
    }
    expect([view.desired, view.current_mode_id, view.effective]).toEqual([
      'agent:acceptEdits',
      'acceptEdits',
      'auto_edit',
    ])
    expect((await fetch(url('/api/sessions/no-such-session/modes'))).status).toBe(404)
  })

  it('refuses a mode as `open_mode` does, before it creates the agent or the session', async () => {
    const unknown = await open({ harness: 'codex', mode: 'yolo' })
    expect([unknown.status, (await refusal(unknown)).code]).toEqual([400, 'unknown_mode'])
    // A mode the harness doesn't have: an id, or a level it has no mode at.
    const agentMode = await open({ harness: 'claude-code', mode: 'agent:build' })
    expect([agentMode.status, (await refusal(agentMode)).code]).toEqual([400, 'unknown_agent_mode'])
    const level = await open({ harness: 'opencode', mode: 'ask' })
    expect([level.status, (await refusal(level)).code]).toEqual([400, 'mode_unsupported_harness'])
    expect(codingSessionsMockState().sessions).toEqual([])
    expect((await agents()).some((a) => a.workload_kind === 'harness')).toBe(false)
    // The checks before it come first: a bad repo is the repo's refusal.
    expect((await refusal(await open({ harness: 'codex', repo: 'nope', mode: 'yolo' }))).code).toBe(
      'invalid_repo',
    )
    // A new agent has no cap and approvals off, so every mode can be picked, Full access included.
    expect((await open({ harness: 'codex', mode: 'agent:agent-full-access' })).status).toBe(201)
  })

  it('is Axum’s plain-text 422 without a harness, and a 401 signed out', async () => {
    const bad = await open({ repo: 'https://github.com/acme/app' })
    expect(bad.status).toBe(422)
    expect(await bad.text()).toContain('missing field `harness`')
    configureMocks({ loggedIn: false })
    expect((await open({ harness: 'codex' })).status).toBe(401)
  })
})

describe('GET /api/sessions/{id}', () => {
  it('reads an opened session back, following its sandbox, and is a coded 404 for any other id', async () => {
    const opened = codingSessionSchema.parse(await data(await open({ harness: 'opencode' })))
    expect(codingSessionSchema.parse(await data(await read(opened.session_id)))).toEqual(opened)
    codingSessionsMockState().setRuntimeState(opened.session_id, 'running')
    expect(codingSessionSchema.parse(await data(await read(opened.session_id)))).toMatchObject({
      runtime_state: 'running',
    })
    expect(chatMockRows().find((r) => r.session_id === opened.session_id)?.runtime_state).toBe(
      'running',
    )
    const missing = await read('5eed0022-0000-4000-8000-0000000000ff')
    expect([missing.status, await refusal(missing)]).toEqual([
      404,
      { error: 'session not found', code: 'session_not_found' },
    ])
    configureMocks({ loggedIn: false })
    expect((await read(opened.session_id)).status).toBe(401)
  })
})

describe('GET /api/sessions', () => {
  const list = async (query = '') => {
    const res = await fetch(url(`/api/sessions${query}`))
    return { status: res.status, body: (await res.json()) as unknown }
  }

  it('lists the caller’s sessions newest activity first, titled as their chats, a page at a time', async () => {
    configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-session'] })
    const first = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    const second = codingSessionSchema.parse(await data(await open({ harness: 'opencode' })))
    const all = codingSessionsPageSchema.parse((await list()).body)
    // Opened now (no turn yet: their opening sorts them) before the seeded one, whose last turn was two hours ago.
    expect(all.data.map((s) => s.session_id)).toEqual([
      second.session_id,
      first.session_id,
      SEEDED_CODING_SESSION,
    ])
    expect(all).toMatchObject({ has_more: false, next_cursor: null, prev_cursor: null })
    expect(all.data[2]).toMatchObject({
      title: SEEDED_CODING_TURN.user,
      runtime_state: 'parked',
      workspace_repo: 'https://github.com/nasiko-labs/date-utils.git',
    })
    const page1 = codingSessionsPageSchema.parse((await list('?limit=2')).body)
    expect(page1.data).toHaveLength(2)
    expect(page1.has_more).toBe(true)
    const page2 = codingSessionsPageSchema.parse(
      (await list(`?limit=2&cursor=${page1.next_cursor}`)).body,
    )
    expect(page2.data.map((s) => s.session_id)).toEqual([SEEDED_CODING_SESSION])
    expect(page2.has_more).toBe(false)
    const codex = codingSessionsPageSchema.parse((await list('?harness=codex')).body)
    expect(codex.data.map((s) => s.harness)).toEqual(['codex', 'codex'])
    const parked = codingSessionsPageSchema.parse((await list('?state=parked')).body)
    expect(parked.data.map((s) => s.session_id)).toEqual([SEEDED_CODING_SESSION])
  })

  it('refuses a bad limit, state or cursor as the server does, and is a 401 signed out', async () => {
    for (const q of ['?limit=0', '?limit=201', '?state=asleep', '?cursor=not-a-cursor'])
      expect(await list(q)).toEqual({
        status: 400,
        body: { error: expect.any(String) as string, code: 'invalid_parameter' },
      })
    configureMocks({ loggedIn: false })
    expect((await fetch(url('/api/sessions'))).status).toBe(401)
  })
})

describe('POST /api/sessions/{id}/suspend', () => {
  const suspend = (id: string) => fetch(url(`/api/sessions/${id}/suspend`), { method: 'POST' })

  it('puts a running sandbox to sleep (204), and a parked one is nothing to do (204)', async () => {
    const opened = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    codingSessionsMockState().setRuntimeState(opened.session_id, 'running')
    const res = await suspend(opened.session_id)
    expect([res.status, await res.text()]).toEqual([204, ''])
    expect(codingSessionSchema.parse(await data(await read(opened.session_id)))).toMatchObject({
      runtime_state: 'parked',
      suspended_at: new Date(now()).toISOString(),
    })
    expect(chatMockRows().find((r) => r.session_id === opened.session_id)?.runtime_state).toBe(
      'parked',
    )
    expect((await suspend(opened.session_id)).status).toBe(204)
  })

  it('is 202 while it is already going to sleep, 409 while a turn runs, a coded 404 for none', async () => {
    const opened = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    codingSessionsMockState().setRuntimeState(opened.session_id, 'stopping')
    const going = await suspend(opened.session_id)
    expect([going.status, await going.json()]).toEqual([202, { data: { status: 'suspending' } }])
    codingSessionsMockState().setRuntimeState(opened.session_id, 'running')
    codingSessionsMockState().setRunningTurn(opened.session_id, 'task-1')
    const busy = await suspend(opened.session_id)
    expect([busy.status, await refusal(busy)]).toEqual([
      409,
      { error: 'a turn is using this session', code: 'session_busy' },
    ])
    const missing = await suspend('5eed0022-0000-4000-8000-0000000000ff')
    expect([missing.status, (await refusal(missing)).code]).toEqual([404, 'session_not_found'])
    configureMocks({ loggedIn: false })
    expect((await suspend(opened.session_id)).status).toBe(401)
  })
})

describe('deleting a session', () => {
  const remove = (path: string) => fetch(url(path), { method: 'DELETE' })

  it('DELETE /api/sessions/{id} takes the session and its chat (204); 409 while a turn runs; then 404', async () => {
    const opened = codingSessionSchema.parse(await data(await open({ harness: 'opencode' })))
    codingSessionsMockState().setRunningTurn(opened.session_id, 'task-1')
    const busy = await remove(`/api/sessions/${opened.session_id}`)
    expect([busy.status, (await refusal(busy)).code]).toEqual([409, 'session_busy'])
    codingSessionsMockState().setRunningTurn(opened.session_id, null)
    expect((await remove(`/api/sessions/${opened.session_id}`)).status).toBe(204)
    expect(codingSessionsMockState().sessions).toEqual([])
    expect(chatMockRows().some((r) => r.session_id === opened.session_id)).toBe(false)
    const again = await remove(`/api/sessions/${opened.session_id}`)
    expect([again.status, (await refusal(again)).code]).toEqual([404, 'session_not_found'])
  })

  it('DELETE /api/chat/sessions/{id} of a coding session is the same delete', async () => {
    const opened = codingSessionSchema.parse(await data(await open({ harness: 'codex' })))
    codingSessionsMockState().setRuntimeState(opened.session_id, 'stopping')
    const busy = await remove(`/api/chat/sessions/${opened.session_id}`)
    expect([busy.status, (await refusal(busy)).code]).toEqual([409, 'session_busy'])
    codingSessionsMockState().setRuntimeState(opened.session_id, 'parked')
    expect((await remove(`/api/chat/sessions/${opened.session_id}`)).status).toBe(204)
    expect(codingSessionsMockState().sessions).toEqual([])
    expect((await read(opened.session_id)).status).toBe(404)
  })
})

describe('?mock=coding-session', () => {
  it('seeds a past reply that carries its turn’s two tool calls, metadata only', async () => {
    configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-session'] })
    const res = await fetch(url(`/api/chat/sessions/${SEEDED_CODING_SESSION}/messages`))
    const page = (await res.json()) as { data: { role: string; metadata: unknown }[] }
    const reply = page.data.find((m) => m.role === 'assistant')
    const calls = toolCallsToSteps(reply?.metadata)
    expect(calls?.steps.map((c) => [c.name, c.recordedStatus, c.durationMs])).toEqual(
      SEEDED_CODING_TURN.toolCalls.map((c) => [c.name, 'succeeded', c.ms]),
    )
    expect(calls?.captured).toBe(false)
    expect(calls?.steps.every((c) => c.sections.length === 0)).toBe(true)
  })
})
