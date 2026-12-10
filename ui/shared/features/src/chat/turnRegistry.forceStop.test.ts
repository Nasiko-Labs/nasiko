/**
 * Force stop on a coding turn (`registry.forceStop`): once Stop was pressed and the stop hasn't landed, the turn stops
 * being read here, ends stopped and `forced`, and the cancel already sent goes on. Nothing else is force-stopped: a turn
 * not stopped first, a plain chat's, or one that already ended. Stop records when it was pressed (`stoppedAt`).
 */
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  codingStopping,
  createTurnRegistry,
  isLivePhase,
  type ChatDeps,
  type TurnRegistry,
} from './turnRegistry'
import type { ChatMessage, ChatSessionRow, SaveMessageBody } from './types'

const enc = new TextEncoder()

/** A turn's stream that sends `frames` and stays open until the request is aborted. */
const openStream = (frames: unknown[]) =>
  vi.fn(
    async (_body: unknown, signal: AbortSignal) =>
      new Response(
        new ReadableStream<Uint8Array>({
          start(c) {
            for (const f of frames) c.enqueue(enc.encode(`data: ${JSON.stringify(f)}\n\n`))
            signal.addEventListener('abort', () =>
              c.error(new DOMException('Aborted', 'AbortError')),
            )
          },
        }),
        { status: 200, headers: { 'Content-Type': 'text/event-stream' } },
      ),
  )

/** A coding turn's first frame: the sandbox wait, which names its task. */
const sandbox = {
  statusUpdate: {
    taskId: 'task-7',
    contextId: 's',
    status: {
      state: 'TASK_STATE_WORKING',
      message: { role: 'ROLE_AGENT', parts: [{ data: { event: 'starting' } }] },
    },
    metadata: { kind: 'sandbox' },
  },
}

function setup(over: Partial<ChatDeps>) {
  let n = 0
  const deps: ChatDeps = {
    userId: 'u-1',
    createSession: vi.fn(async (b) => ({ session_id: b.session_id }) as ChatSessionRow),
    uploadFiles: vi.fn(async () => []),
    saveMessage: vi.fn(
      async (sessionId: string, body: SaveMessageBody) =>
        ({ id: `m-${++n}`, session_id: sessionId, ...body }) as ChatMessage,
    ),
    dispatch: openStream([sandbox]),
    replyExists: vi.fn(async () => false),
    onUnauthorized: vi.fn(),
    newId: () => `id-${++n}`,
    now: () => 1_000,
    locks: null,
    warn: vi.fn(),
    ...over,
  }
  return createTurnRegistry(deps)
}

const settle = (reg: TurnRegistry, id: string) =>
  vi.waitFor(
    () => {
      const t = reg.get(id)
      if (!t || isLivePhase(t.phase)) throw new Error(`still ${t?.phase}`)
    },
    { timeout: 2000 },
  )

const send = (reg: TurnRegistry, coding = true) =>
  reg.send({
    sessionId: 's',
    agentId: 'harness-agent',
    text: 'fix it',
    ...(coding ? { coding: true } : {}),
    transcript: { user: 'client', assistant: 'server' },
  })

afterEach(() => vi.restoreAllMocks())

describe('Force stop', () => {
  it('stops reading a stopped turn whose cancel hasn’t answered; the cancel goes on', async () => {
    const cancelTask = vi.fn(
      (_a: string, _t: string, _signal: AbortSignal) => new Promise(() => undefined),
    )
    const reg = setup({ cancelTask })
    await send(reg)
    await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
    reg.stop('s')
    expect(reg.get('s')).toMatchObject({ stopped: true, stoppedAt: 1_000, phase: 'streaming' })
    expect(codingStopping(reg.get('s'))).toBe(true)
    reg.forceStop('s')
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ stopped: true, forced: true, phase: 'done', error: null })
    expect(codingStopping(reg.get('s'))).toBe(false)
    // The cancel already sent is not given up.
    expect(cancelTask).toHaveBeenCalledOnce()
    expect(cancelTask.mock.calls[0]![2].aborted).toBe(false)
  })

  it('does nothing to a turn that wasn’t stopped first', async () => {
    const reg = setup({ cancelTask: vi.fn(() => new Promise(() => undefined)) })
    await send(reg)
    await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
    reg.forceStop('s')
    expect(reg.get('s')).toMatchObject({ stopped: false, phase: 'streaming' })
    expect(reg.get('s')?.forced).toBeUndefined()
    reg.abort('s')
  })

  it('does nothing to a plain chat’s turn, which Stop already ended', async () => {
    const reg = setup({})
    await send(reg, false)
    await vi.waitFor(() => expect(reg.get('s')?.phase).toBe('streaming'))
    reg.stop('s')
    await settle(reg, 's')
    reg.forceStop('s')
    expect(reg.get('s')?.forced).toBeUndefined()
  })
})
