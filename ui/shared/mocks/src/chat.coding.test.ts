/**
 * A coding session's turn in the chat mock, as nasiko-server answers it (oss/server/src/coding/sse.rs `frames`,
 * sessions/turn.rs, a2a_dispatch.rs, sessions/admission.rs, sessions/tasks.rs): the dispatch reaches the user's own
 * harness agent, streams the server's frames (the reducer reads them as it reads the server's), keeps the server's
 * books (the reply saved, the user row only when the client doesn't own it, the title from the first message, the
 * sandbox started), refuses as the server does, and `tasks/cancel` on the agent proxy cuts the turn short.
 */
import { afterEach, describe, expect, it } from 'vitest'
import { readSse, type SseEvent } from '@nasiko/data-access/sse'
import {
  emptyTurn,
  reduceSseEvent,
  replyText,
  type TurnState,
} from '@nasiko/features/chat/a2aReducer'
import { saveMessage } from '@nasiko/features/chat/api'
import { cancelCodingTask } from '@nasiko/features/chat/coding/api'
import { codingSessionSchema } from '@nasiko/features/chat/coding/types'
import { dispatchError, turnFailure } from '@nasiko/features/chat/errors'
import { toolCallsToSteps } from '@nasiko/features/chat/recorded'
import { dispatchBody } from '@nasiko/features/chat/send'
import { createTurnRegistry, isLivePhase } from '@nasiko/features/chat/turnRegistry'
import type { ChatSessionRow } from '@nasiko/features/chat/types'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { CODING_REPLY, CODING_SESSION_LIMIT_TEXT } from './chat'
import {
  chatMockCodingTasks,
  chatMockMessages,
  chatMockRows,
  codingTitle,
  configureChatMock,
} from './chatStore'
import { configureMocks } from './handlers'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, chatVariants: [] }))

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const post = (p: string, body: unknown) =>
  fetch(url(p), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream' },
    body: JSON.stringify(body),
  })

/** Open a Codex session; its chat and the user's harness agent come with it. */
async function openSession() {
  const res = await post('/api/sessions', { harness: 'codex' })
  expect(res.status).toBe(201)
  return codingSessionSchema.parse(((await res.json()) as { data: unknown }).data)
}
const readSession = async (id: string) =>
  codingSessionSchema.parse(
    ((await (await fetch(url(`/api/sessions/${id}`))).json()) as { data: unknown }).data,
  )

let n = 0
/** The UI's own dispatch body: `metadata.session_id` says the client saves the user's message. */
const send = (session: { session_id: string; agent_id: string | null }, text: string) =>
  post(
    '/api/orchestrator/a2a',
    dispatchBody({
      rpcId: `r${++n}`,
      messageId: `m${n}`,
      sessionId: session.session_id,
      chatMode: 'direct',
      agentId: session.agent_id ?? '',
      text,
    }),
  )

async function frames(res: Response): Promise<SseEvent[]> {
  const out: SseEvent[] = []
  await readSse(res, (events) => out.push(...events))
  return out
}
const kindOf = (e: SseEvent) =>
  (JSON.parse(e.data) as { statusUpdate?: { metadata?: { kind?: string } } }).statusUpdate?.metadata
    ?.kind
const stateOf = (e: SseEvent) =>
  (JSON.parse(e.data) as { statusUpdate?: { status?: { state?: string } } }).statusUpdate?.status
    ?.state
const reduce = (events: SseEvent[]): TurnState =>
  events.reduce((s, e) => reduceSseEvent(s, e).state, emptyTurn())
const chatRow = (id: string) => chatMockRows().find((r) => r.session_id === id)

describe('a coding turn (coding-plain)', () => {
  it('starts the sandbox first, streams the server’s frames and keeps the server’s books', async () => {
    const session = await openSession()
    expect(session.runtime_state).toBe('starting')
    const events = await frames(await send(session, '  Does the date helper handle time zones?  '))
    expect(events.map(kindOf)).toEqual([
      'sandbox',
      'mode',
      'thought',
      'plan',
      'tool_call',
      'tool',
      'tool_call',
      'tool',
      'plan',
      'message',
      'message',
      'message',
      undefined,
    ])
    expect(stateOf(events.at(-1)!)).toBe('TASK_STATE_COMPLETED')

    const s = reduce(events)
    expect(s.taskId).toMatch(/^5eedc0de-/)
    expect(s.sandbox).toBeNull()
    expect(replyText(s)).toBe(CODING_REPLY)
    expect(s.coding.thoughts).toMatch(/date helper/)
    expect(s.coding.plan?.map((e) => e.status)).toEqual(['completed', 'completed', 'in_progress'])
    expect(s.coding.tools['call-1']).toMatchObject({
      kind: 'read',
      status: 'completed',
      title: 'Read src/date.ts',
    })

    // The sandbox runs, no turn does, and only the reply was saved: the client owns the user's message.
    expect(await readSession(session.session_id)).toMatchObject({
      runtime_state: 'running',
      running_turn_id: null,
    })
    expect(chatRow(session.session_id)?.runtime_state).toBe('running')
    expect(chatMockMessages(session.session_id).map((m) => [m.role, m.content])).toEqual([
      ['assistant', CODING_REPLY],
    ])
    expect(chatRow(session.session_id)?.title).toBe('Does the date helper handle time zones?')
  })

  it('on a running sandbox sends no sandbox frame, and a later message keeps the title', async () => {
    const session = await openSession()
    await frames(await send(session, 'first'))
    const again = await frames(await send(session, 'second'))
    expect(kindOf(again[0])).toBe('mode')
    expect(again.some((e) => kindOf(e) === 'sandbox')).toBe(false)
    expect(chatRow(session.session_id)?.title).toBe('first')
  })

  it('cuts a long first message to 60 characters', async () => {
    const session = await openSession()
    await frames(await send(session, 'x'.repeat(70)))
    expect(chatRow(session.session_id)?.title).toBe(`${'x'.repeat(60)}…`)
  })

  it('cuts the title at 60 bytes of UTF-8 on a character boundary, as the server does', () => {
    // 'é' is 2 bytes: 30 fit. '😀' is 4: 15 fit, never half of one.
    expect(codingTitle('é'.repeat(40))).toBe(`${'é'.repeat(30)}…`)
    expect(codingTitle(`${'x'.repeat(58)}😀`)).toBe(`${'x'.repeat(58)}…`)
    expect(codingTitle(`${'x'.repeat(56)}😀`)).toBe(`${'x'.repeat(56)}😀`)
    expect(codingTitle('😀'.repeat(20))).toBe(`${'😀'.repeat(15)}…`)
  })

  it('saves the turn’s tool calls with its reply, metadata only', async () => {
    const session = await openSession()
    await frames(await send(session, 'hi'))
    const [reply] = chatMockMessages(session.session_id)
    expect(reply!.metadata).toEqual({
      coding_agent: {
        capture_policy: 'metadata_only',
        tool_calls: [
          {
            id: 'call-1',
            name: 'Read src/date.ts',
            kind: 'read',
            status: 'succeeded',
            started_at: new Date(now()).toISOString(),
            ended_at: new Date(now()).toISOString(),
            duration_ms: 0,
            association: 'exact',
            timestamp_quality: 'exact',
          },
        ],
      },
    })
    // The UI reads them as a recorded chat's calls.
    expect(toolCallsToSteps(reply!.metadata)?.steps.map((c) => [c.name, c.recordedStatus])).toEqual(
      [['Read src/date.ts', 'succeeded']],
    )
  })

  it('runs on when its reader leaves, as the server’s turn does, and saves its reply at the end', async () => {
    const session = await openSession()
    const res = await send(session, 'hi')
    const reader = res.body!.getReader()
    await reader.read()
    // Not awaited: under msw/node a cancelled body's promise never settles.
    void reader.cancel()
    expect(chatMockCodingTasks().map((t) => t.live)).toEqual([true])
    expect((await readSession(session.session_id)).running_turn_id).toBe(
      chatMockCodingTasks()[0]!.taskId,
    )
    await expect.poll(() => chatMockCodingTasks()[0]!.live, { timeout: 5000 }).toBe(false)
    expect(chatMockMessages(session.session_id).map((m) => [m.role, m.content])).toEqual([
      ['assistant', CODING_REPLY],
    ])
    expect(await readSession(session.session_id)).toMatchObject({
      runtime_state: 'running',
      running_turn_id: null,
    })
  })

  it('saves the user’s message itself when the client doesn’t say it owns it', async () => {
    const session = await openSession()
    const body = dispatchBody({
      rpcId: 'r',
      messageId: 'm',
      sessionId: session.session_id,
      chatMode: 'direct',
      agentId: session.agent_id ?? '',
      text: 'hi',
    })
    const { session_id: _owned, ...metadata } = body.params.metadata
    await frames(
      await post('/api/orchestrator/a2a', { ...body, params: { ...body.params, metadata } }),
    )
    expect(chatMockMessages(session.session_id).map((m) => m.role)).toEqual(['user', 'assistant'])
  })
})

describe('a coding turn the server refuses or cannot start', () => {
  it('coding-busy: HTTP 409, JSON-RPC -32608', async () => {
    const session = await openSession()
    configureChatMock({ scenario: 'coding-busy' })
    const res = await send(session, 'hi')
    expect(res.status).toBe(409)
    expect(await res.json()).toMatchObject({ error: { code: -32608 } })
  })

  it.each([
    [
      'the coding-sessions-off scenario',
      () => configureChatMock({ scenario: 'coding-sessions-off' }),
    ],
    ['the coding-off page variant', () => configureMocks({ chatVariants: ['coding-off'] })],
  ])('%s: HTTP 403, JSON-RPC -32610 under the request’s id', async (_name, arrange) => {
    const session = await openSession()
    arrange()
    const res = await send(session, 'hi')
    expect(res.status).toBe(403)
    expect(await res.json()).toEqual({
      jsonrpc: '2.0',
      id: `r${n}`,
      error: {
        code: -32610,
        message: 'coding sessions are not enabled on this server',
        data: {
          error: 'coding sessions are not enabled on this server',
          code: 'harness_sessions_disabled',
        },
      },
    })
    expect(chatMockMessages(session.session_id)).toEqual([])
  })

  it.each([
    ['coding-session-limit', 'session_limit', 'codingSessionLimit'],
    ['coding-start-failed', 'start_failed', 'codingStartFailed'],
  ] as const)(
    '%s: the sandbox frame, the error event, then failed',
    async (scenario, code, key) => {
      const session = await openSession()
      configureChatMock({ scenario })
      const events = await frames(await send(session, 'hi'))
      expect(events.map(kindOf)).toEqual(['sandbox', 'error', undefined])
      expect(stateOf(events[2])).toBe('TASK_STATE_FAILED')
      const s = reduce(events)
      expect(s.coding.failure).toMatchObject({ code, retryable: true })
      expect(turnFailure(s.coding.failure, s.error?.message)).toMatchObject({
        key,
        retryable: true,
      })
      // The turn never ran: the session's sandbox is as it was, and nothing was saved.
      expect((await readSession(session.session_id)).runtime_state).toBe('starting')
      expect(chatMockMessages(session.session_id)).toEqual([])
    },
  )

  it('coding-limit-refused: HTTP 409, JSON-RPC -32611, before any frame', async () => {
    const session = await openSession()
    configureChatMock({ scenario: 'coding-limit-refused' })
    const res = await send(session, 'hi')
    expect(res.status).toBe(409)
    const body: unknown = await res.json()
    expect(body).toMatchObject({ error: { code: -32611, message: CODING_SESSION_LIMIT_TEXT } })
    expect(
      dispatchError(409, body, { chatMode: 'direct', operation: 'send', coding: true }),
    ).toMatchObject({
      key: 'codingSessionLimit',
      retryable: true,
    })
    expect(chatMockCodingTasks()).toEqual([])
  })

  it('a second message while a turn runs is 409 -32608', async () => {
    const session = await openSession()
    const first = await send(session, 'first')
    const second = await send(session, 'second')
    expect(second.status).toBe(409)
    expect(await second.json()).toMatchObject({ error: { code: -32608 } })
    await frames(first)
  })
})

describe('tasks/cancel on the agent proxy', () => {
  it('answers the Task canceled and ends the turn’s stream with canceled', async () => {
    const session = await openSession()
    const res = await send(session, 'hi')
    const seen: SseEvent[] = []
    let taskId = ''
    let answer: unknown = null
    await readSse(res, (events) => {
      seen.push(...events)
      if (!taskId && seen.length) {
        taskId = reduce(seen).taskId ?? ''
        void cancelCodingTask(session.agent_id ?? '', taskId, 'c1').then((a) => (answer = a))
      }
    })
    expect(answer).toEqual({
      jsonrpc: '2.0',
      id: 'c1',
      result: {
        id: taskId,
        contextId: session.session_id,
        status: { state: 'TASK_STATE_CANCELED', timestamp: new Date(now()).toISOString() },
      },
    })
    expect(stateOf(seen.at(-1)!)).toBe('TASK_STATE_CANCELED')
    expect(seen.length).toBeLessThan(6)
    expect(chatMockCodingTasks()).toEqual([
      { taskId, sessionId: session.session_id, agentId: session.agent_id, live: false },
    ])
    expect((await readSession(session.session_id)).running_turn_id).toBeNull()
  })

  it('a finished turn is -32002 and an unknown task -32001, both HTTP 200', async () => {
    const session = await openSession()
    const s = reduce(await frames(await send(session, 'hi')))
    const ended = await cancelCodingTask(session.agent_id ?? '', s.taskId ?? '', 'c2')
    expect(ended).toMatchObject({ id: 'c2', error: { code: -32002 } })
    const unknown = await cancelCodingTask(session.agent_id ?? '', 'nope', 'c3')
    expect(unknown).toMatchObject({ id: 'c3', error: { code: -32001 } })
  })
})

describe('Stop through the real turn registry', () => {
  it('sends tasks/cancel to the harness agent’s proxy, and the turn ends stopped', async () => {
    const session = await openSession()
    let ids = 0
    const reg = createTurnRegistry({
      userId: 'u',
      createSession: async (b) => ({ session_id: b.session_id }) as ChatSessionRow,
      saveMessage,
      uploadFiles: async () => [],
      dispatch: (body, signal) =>
        fetch(url('/api/orchestrator/a2a'), {
          method: 'POST',
          headers: { 'Content-Type': 'application/json', Accept: 'text/event-stream' },
          body: JSON.stringify(body),
          signal,
        }),
      replyExists: async () => false,
      onUnauthorized: () => undefined,
      newId: () => `id-${++ids}`,
      now: () => 0,
      locks: null,
      cancelTask: (agentId, taskId, signal) => cancelCodingTask(agentId, taskId, 'stop', signal),
    })
    await reg.send({
      sessionId: session.session_id,
      agentId: session.agent_id ?? '',
      text: 'fix it',
      coding: true,
      transcript: { user: 'client', assistant: 'server' },
    })
    await expect.poll(() => reg.get(session.session_id)?.state.taskId).toBeTruthy()
    reg.stop(session.session_id)
    await expect
      .poll(() => {
        const t = reg.get(session.session_id)
        return t && !isLivePhase(t.phase) && t.stopped
      })
      .toBe(true)
    expect(chatMockCodingTasks().map((t) => t.live)).toEqual([false])
    // The client saved the user's message; the server saved nothing more, since nothing was said yet.
    expect(chatMockMessages(session.session_id).map((m) => m.role)).toEqual(['user'])
  })
})
