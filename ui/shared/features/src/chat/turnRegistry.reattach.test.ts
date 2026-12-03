/**
 * Picking up a coding turn that was already running when the page loaded (oss/docs/HARNESS_SESSIONS.md §3 "Tasks"):
 * the registry reads it through `tasks/resubscribe` from the moment it subscribes, never sends or saves anything, and
 * settles it through history like a resume. A turn that ended first, or a server still setting it up, is handled
 * without an error; Stop cancels the task it already knows.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'
import { CHAT_SCENARIOS, CODING_REPLY } from '@nasiko/mocks/chat'
import { replyText } from './a2aReducer'
import { tuning } from './tuning'
import { createTurnRegistry, isLivePhase, type ChatDeps, type TurnRegistry } from './turnRegistry'
import type { ChatMessage, ChatSessionRow, SaveMessageBody } from './types'

const enc = new TextEncoder()
const sse = (body: ReadableStream<Uint8Array>) =>
  new Response(body, { status: 200, headers: { 'Content-Type': 'text/event-stream' } })
const json = (body: unknown) =>
  new Response(JSON.stringify(body), {
    status: 200,
    headers: { 'Content-Type': 'application/json' },
  })

/** The rest of a plain coding turn, as a resubscriber hears it: its frames from now on, ending with its reply. */
const restOfTurn = () =>
  sse(
    new ReadableStream<Uint8Array>({
      start(c) {
        for (const f of CHAT_SCENARIOS['coding-plain'].slice(4))
          c.enqueue(enc.encode(`data: ${JSON.stringify(f.data)}\n\n`))
        c.close()
      },
    }),
  )

/** A turn that keeps running until the request is aborted, having sent nothing yet. */
const quietTurn = (_agentId: string, _taskId: string, signal: AbortSignal) =>
  Promise.resolve(
    sse(
      new ReadableStream<Uint8Array>({
        start(c) {
          signal.addEventListener('abort', () => c.error(new DOMException('Aborted', 'AbortError')))
        },
      }),
    ),
  )

const TURN = { agentId: 'agent-1', taskId: 'task-9', userMessageId: 'm-1', userText: 'Add a test' }

function setup(over: Partial<ChatDeps>) {
  let n = 0
  const deps: ChatDeps = {
    userId: 'u-1',
    createSession: vi.fn(async (b) => ({ session_id: b.session_id }) as ChatSessionRow),
    uploadFiles: vi.fn(async () => []),
    saveMessage: vi.fn(
      async (sessionId: string, body: SaveMessageBody) =>
        ({ id: 'm-x', session_id: sessionId, ...body }) as ChatMessage,
    ),
    dispatch: vi.fn(async () => new Response(null, { status: 500 })),
    replyExists: vi.fn(async () => false),
    onUnauthorized: vi.fn(),
    newId: () => `id-${++n}`,
    now: () => 0,
    locks: null,
    warn: vi.fn(),
    ...over,
  }
  return { deps, reg: createTurnRegistry(deps) }
}

const settle = (reg: TurnRegistry, id: string, timeout = 2000) =>
  vi.waitFor(
    () => {
      const t = reg.get(id)
      if (!t || isLivePhase(t.phase)) throw new Error(`still ${t?.phase}`)
    },
    { timeout },
  )

afterEach(() => vi.useRealTimers())

describe('picking up a coding turn already running', () => {
  it('reads it through tasks/resubscribe and settles it as the server saves it, sending nothing', async () => {
    const resubscribeTask = vi.fn(async () => restOfTurn())
    const { deps, reg } = setup({ resubscribeTask })
    await reg.reattach('s', TURN)
    expect(resubscribeTask).toHaveBeenCalledWith('agent-1', 'task-9', expect.any(AbortSignal))
    await settle(reg, 's')
    const t = reg.get('s')!
    expect(t.phase).toBe('done')
    expect(t).toMatchObject({
      operation: 'reattach',
      coding: true,
      userMessageId: 'm-1',
      reattachTaskId: 'task-9',
    })
    expect(replyText(t.state)).toBe(CODING_REPLY)
    expect(deps.dispatch).not.toHaveBeenCalled()
    expect(deps.saveMessage).not.toHaveBeenCalled()
  })

  it('takes a turn that ended before it could join as over: history holds its reply', async () => {
    const resubscribeTask = vi.fn(async () =>
      json({ jsonrpc: '2.0', id: 'r', error: { code: -32001, message: 'Task not found: task-9' } }),
    )
    const { deps, reg } = setup({ resubscribeTask })
    await reg.reattach('s', TURN)
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ phase: 'done', error: null })
    expect(resubscribeTask).toHaveBeenCalledTimes(1)
    expect(deps.dispatch).not.toHaveBeenCalled()
  })

  it('asks again while the server is still setting the turn up, then reads it', async () => {
    const notYet = json({
      jsonrpc: '2.0',
      id: 'r',
      error: {
        code: -32603,
        message: 'the task is not streamable yet; retry',
        data: { retryable: true, reason: 'task-not-registered' },
      },
    })
    const resubscribeTask = vi
      .fn<NonNullable<ChatDeps['resubscribeTask']>>()
      .mockResolvedValueOnce(notYet)
      .mockImplementation(async () => restOfTurn())
    const { reg } = setup({ resubscribeTask })
    await reg.reattach('s', TURN)
    await settle(reg, 's', tuning.REATTACH_RETRY_MS + 2000)
    expect(resubscribeTask).toHaveBeenCalledTimes(2)
    expect(replyText(reg.get('s')!.state)).toBe(CODING_REPLY)
  })

  it('gives up quietly after REATTACH_RETRIES "retry" answers', async () => {
    vi.useFakeTimers()
    const resubscribeTask = vi.fn(async () =>
      json({ jsonrpc: '2.0', id: 'r', error: { code: -32603, data: { retryable: true } } }),
    )
    const { reg } = setup({ resubscribeTask })
    await reg.reattach('s', TURN)
    await vi.advanceTimersByTimeAsync(tuning.REATTACH_RETRY_MS * (tuning.REATTACH_RETRIES + 1))
    expect(reg.get('s')).toMatchObject({ phase: 'done', error: null })
    expect(resubscribeTask).toHaveBeenCalledTimes(tuning.REATTACH_RETRIES + 1)
  })

  it('Stop cancels the task it picked up at once, before any frame names it', async () => {
    const cancelTask = vi.fn(async () => ({}))
    const { reg } = setup({ resubscribeTask: quietTurn, cancelTask })
    await reg.reattach('s', TURN)
    await vi.waitFor(() => expect(reg.get('s')?.phase).toBe('waiting'))
    reg.stop('s')
    expect(cancelTask).toHaveBeenCalledWith('agent-1', 'task-9', expect.any(AbortSignal))
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ phase: 'done', stopped: true })
  })

  it('reads each task once, and never over a turn this tab runs', async () => {
    const resubscribeTask = vi.fn(quietTurn)
    const { reg } = setup({ resubscribeTask })
    await reg.reattach('s', TURN)
    await reg.reattach('s', TURN)
    await reg.reattach('s', { ...TURN, taskId: 'task-10' })
    expect(resubscribeTask).toHaveBeenCalledTimes(1)
    reg.abort('s')
  })
})
