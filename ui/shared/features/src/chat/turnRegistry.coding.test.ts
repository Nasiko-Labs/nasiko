/**
 * Stop on a coding turn (oss/docs/HARNESS_SESSIONS.md §3 "Tasks"): a harness turn runs on after its stream closes, so
 * Stop cancels its task through the agent proxy first, and ends the turn whatever the cancel does. A plain direct
 * turn's Stop only stops reading, as before.
 */
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  CHAT_SCENARIOS,
  CODING_CONNECTION_LOST_TEXT,
  CODING_PARTIAL_REPLY,
  CODING_REPLY,
} from '@nasiko/mocks/chat'
import { replyText } from './a2aReducer'
import { tuning } from './tuning'
import {
  codingStopped,
  createTurnRegistry,
  isLivePhase,
  type ChatDeps,
  type TurnRegistry,
} from './turnRegistry'
import type { ChatMessage, ChatSessionRow, SaveMessageBody } from './types'

const enc = new TextEncoder()

/** A turn's stream that sends `frames` and then stays open until the request is aborted. */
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

/** A turn's stream whose frames the test sends (`push`) and ends (`end`); aborting the request errors it. */
function liveStream() {
  let ctl!: ReadableStreamDefaultController<Uint8Array>
  const dispatch = vi.fn(
    async (_body: unknown, signal: AbortSignal) =>
      new Response(
        new ReadableStream<Uint8Array>({
          start(c) {
            ctl = c
            signal.addEventListener('abort', () =>
              c.error(new DOMException('Aborted', 'AbortError')),
            )
          },
        }),
        { status: 200, headers: { 'Content-Type': 'text/event-stream' } },
      ),
  )
  return {
    dispatch,
    push: (f: unknown) => ctl.enqueue(enc.encode(`data: ${JSON.stringify(f)}\n\n`)),
    end: () => ctl.close(),
  }
}

/** A turn's stream that sends a mock scenario's frames (oss/server/src/coding/sse.rs), then ends. */
const scriptStream = (name: 'coding-plain' | 'coding-fails-midway') =>
  vi.fn(
    async () =>
      new Response(
        new ReadableStream<Uint8Array>({
          start(c) {
            for (const f of CHAT_SCENARIOS[name])
              c.enqueue(enc.encode(`data: ${JSON.stringify(f.data)}\n\n`))
            c.close()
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
  const saved: SaveMessageBody[] = []
  const deps: ChatDeps = {
    userId: 'u-1',
    createSession: vi.fn(async (b) => ({ session_id: b.session_id }) as ChatSessionRow),
    uploadFiles: vi.fn(async () => []),
    saveMessage: vi.fn(async (sessionId: string, body: SaveMessageBody) => {
      saved.push(body)
      return { id: `m-${saved.length}`, session_id: sessionId, ...body } as ChatMessage
    }),
    dispatch: openStream([sandbox]),
    replyExists: vi.fn(async () => false),
    onUnauthorized: vi.fn(),
    newId: () => `id-${++n}`,
    now: () => 0,
    locks: null,
    warn: vi.fn(),
    ...over,
  }
  return { deps, saved, reg: createTurnRegistry(deps) }
}

const settle = (reg: TurnRegistry, id: string) =>
  vi.waitFor(
    () => {
      const t = reg.get(id)
      if (!t || isLivePhase(t.phase)) throw new Error(`still ${t?.phase}`)
    },
    { timeout: 2000 },
  )

const CODING = { user: 'client', assistant: 'server' } as const
const sendCoding = (reg: TurnRegistry) =>
  reg.send({
    sessionId: 's',
    agentId: 'harness-agent',
    text: 'fix it',
    coding: true,
    transcript: CODING,
  })

afterEach(() => vi.restoreAllMocks())

describe('Stop on a coding turn', () => {
  it('cancels the turn’s task first, then stops reading once the server answered', async () => {
    let answer!: (v: unknown) => void
    const cancelTask = vi.fn(() => new Promise((r) => (answer = r)))
    const { reg, saved } = setup({ cancelTask })
    await sendCoding(reg)
    await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
    reg.stop('s')
    expect(cancelTask).toHaveBeenCalledExactlyOnceWith(
      'harness-agent',
      'task-7',
      expect.any(AbortSignal),
    )
    // Still reading while the cancel is out: the server's `canceled` frame may yet end the stream.
    expect(reg.get('s')).toMatchObject({ stopped: true, phase: 'streaming' })
    // A second press sends no second cancel.
    reg.stop('s')
    expect(cancelTask).toHaveBeenCalledOnce()
    answer({ jsonrpc: '2.0', id: 'r', result: { status: { state: 'TASK_STATE_CANCELED' } } })
    await settle(reg, 's')
    // Stopped, not "no reply": the person ended it.
    expect(reg.get('s')).toMatchObject({ stopped: true, phase: 'done', error: null })
    // The server owns the reply: the client saved only the user's message.
    expect(saved.map((b) => b.role)).toEqual(['user'])
  })

  it('a cancel that fails still ends the turn', async () => {
    const warn = vi.fn()
    const { reg } = setup({
      cancelTask: vi.fn(async () => Promise.reject(new Error('down'))),
      warn,
    })
    await sendCoding(reg)
    await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
    reg.stop('s')
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ stopped: true, phase: 'done' })
    expect(warn).toHaveBeenCalledWith(expect.stringContaining('could not cancel'), {
      taskId: 'task-7',
    })
  })

  it('a cancel that never answers stops reading after CANCEL_TASK_TIMEOUT_MS', async () => {
    const before = tuning.CANCEL_TASK_TIMEOUT_MS
    tuning.CANCEL_TASK_TIMEOUT_MS = 30
    try {
      const cancelTask = vi.fn(
        (_a: string, _t: string, _signal: AbortSignal) => new Promise(() => undefined),
      )
      const { reg } = setup({ cancelTask })
      await sendCoding(reg)
      await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
      reg.stop('s')
      await settle(reg, 's')
      expect(reg.get('s')?.stopped).toBe(true)
      // The cancel's own request is given up too.
      expect(cancelTask.mock.calls[0][2].aborted).toBe(true)
    } finally {
      tuning.CANCEL_TASK_TIMEOUT_MS = before
    }
  })

  it('before the first frame, it reads on until a frame names the task, then cancels that task', async () => {
    const cancelTask = vi.fn(async () => undefined)
    const runningTask = vi.fn(async () => 'task-other')
    const stream = liveStream()
    const { reg } = setup({ cancelTask, runningTask, dispatch: stream.dispatch })
    await sendCoding(reg)
    await vi.waitFor(() => expect(stream.dispatch).toHaveBeenCalled())
    reg.stop('s')
    // Nothing to cancel yet, and the stream is still read: its first frame carries the task id.
    expect(cancelTask).not.toHaveBeenCalled()
    expect(reg.get('s')).toMatchObject({ stopped: true })
    expect(isLivePhase(reg.get('s')!.phase)).toBe(true)
    stream.push(sandbox)
    await vi.waitFor(() =>
      expect(cancelTask).toHaveBeenCalledExactlyOnceWith(
        'harness-agent',
        'task-7',
        expect.any(AbortSignal),
      ),
    )
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ stopped: true, phase: 'done' })
    expect(runningTask).not.toHaveBeenCalled()
    // A second press sent nothing more.
    reg.stop('s')
    expect(cancelTask).toHaveBeenCalledOnce()
  })

  it('with no frame by CANCEL_TASK_TIMEOUT_MS, it cancels the turn the session says is running', async () => {
    const before = tuning.CANCEL_TASK_TIMEOUT_MS
    tuning.CANCEL_TASK_TIMEOUT_MS = 30
    try {
      const cancelTask = vi.fn(async () => undefined)
      const runningTask = vi.fn(async () => 'task-9')
      const { reg } = setup({ cancelTask, runningTask, dispatch: openStream([]) })
      await sendCoding(reg)
      await vi.waitFor(() => expect(reg.get('s')?.phase).toBe('waiting'))
      reg.stop('s')
      await settle(reg, 's')
      expect(runningTask).toHaveBeenCalledExactlyOnceWith('s', expect.any(AbortSignal))
      expect(cancelTask).toHaveBeenCalledExactlyOnceWith(
        'harness-agent',
        'task-9',
        expect.any(AbortSignal),
      )
      expect(reg.get('s')?.stopped).toBe(true)
    } finally {
      tuning.CANCEL_TASK_TIMEOUT_MS = before
    }
  })

  it('a stream that ends without naming its task cancels the session’s running turn; none running, nothing', async () => {
    for (const running of ['task-9', null]) {
      const cancelTask = vi.fn(async () => undefined)
      const runningTask = vi.fn(async () => running)
      const stream = liveStream()
      const { reg } = setup({ cancelTask, runningTask, dispatch: stream.dispatch })
      await sendCoding(reg)
      await vi.waitFor(() => expect(stream.dispatch).toHaveBeenCalled())
      reg.stop('s')
      stream.end()
      await settle(reg, 's')
      await vi.waitFor(() => expect(runningTask).toHaveBeenCalledOnce())
      if (running) await vi.waitFor(() => expect(cancelTask).toHaveBeenCalledOnce())
      else expect(cancelTask).not.toHaveBeenCalled()
      expect(reg.get('s')?.stopped).toBe(true)
    }
  })

  it('a turn refused before it ran cancels nothing: the session’s running turn is someone else’s', async () => {
    const cancelTask = vi.fn(async () => undefined)
    const runningTask = vi.fn(async () => 'task-other-tab')
    let refuse!: (r: Response) => void
    const dispatch = vi.fn(() => new Promise<Response>((r) => (refuse = r)))
    const { reg } = setup({ cancelTask, runningTask, dispatch })
    await sendCoding(reg)
    await vi.waitFor(() => expect(dispatch).toHaveBeenCalled())
    reg.stop('s')
    refuse(
      new Response(
        JSON.stringify({
          jsonrpc: '2.0',
          id: null,
          error: { code: -32608, message: 'another turn is already running for this session' },
        }),
        { status: 409 },
      ),
    )
    await settle(reg, 's')
    expect(reg.get('s')?.error?.key).toBe('codingTurnRunning')
    expect(runningTask).not.toHaveBeenCalled()
    expect(cancelTask).not.toHaveBeenCalled()
  })
})

describe('a coding turn cancelled elsewhere (another tab, the CLI, the server)', () => {
  const canceled = {
    statusUpdate: {
      taskId: 'task-7',
      contextId: 's',
      status: { state: 'TASK_STATE_CANCELED', timestamp: 't' },
    },
  }
  const said = {
    statusUpdate: {
      taskId: 'task-7',
      contextId: 's',
      status: {
        state: 'TASK_STATE_WORKING',
        message: { role: 'ROLE_AGENT', parts: [{ text: 'Half an answer' }] },
      },
      metadata: { kind: 'message' },
    },
  }

  it('reads as stopped, never as the agent’s error, with or without what it said', async () => {
    for (const frames of [
      [sandbox, canceled],
      [sandbox, said, canceled],
    ]) {
      const stream = liveStream()
      const { reg, saved } = setup({ dispatch: stream.dispatch })
      await sendCoding(reg)
      await vi.waitFor(() => expect(stream.dispatch).toHaveBeenCalled())
      for (const f of frames) stream.push(f)
      stream.end()
      await settle(reg, 's')
      const t = reg.get('s')!
      expect(t).toMatchObject({ phase: 'done', error: null })
      expect(codingStopped(t)).toBe(true)
      expect(saved.map((b) => b.role)).toEqual(['user'])
    }
  })

  it('while a plain direct turn that ends canceled still reads as failed, as before', async () => {
    const stream = liveStream()
    const { reg } = setup({ dispatch: stream.dispatch })
    await reg.send({ sessionId: 's', agentId: 'agent-1', text: 'hi' })
    await vi.waitFor(() => expect(stream.dispatch).toHaveBeenCalled())
    stream.push(canceled)
    stream.end()
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ phase: 'error' })
    expect(codingStopped(reg.get('s')!)).toBe(false)
  })
})

describe('Stop on a plain direct turn', () => {
  it('never sends a cancel: it stops reading at once, as before', async () => {
    const cancelTask = vi.fn(async () => undefined)
    const { reg } = setup({ cancelTask })
    await reg.send({ sessionId: 's', agentId: 'agent-1', text: 'hi' })
    await vi.waitFor(() => expect(reg.get('s')?.state.taskId).toBe('task-7'))
    reg.stop('s')
    await settle(reg, 's')
    expect(cancelTask).not.toHaveBeenCalled()
    expect(reg.get('s')).toMatchObject({ stopped: true, phase: 'no_reply' })
    expect(reg.get('s')?.coding).toBeUndefined()
  })
})

describe('a coding turn’s reply', () => {
  it('is the server’s to save, even with no transcript known (a Run again after a reload)', async () => {
    const { reg, saved } = setup({ dispatch: scriptStream('coding-plain') })
    await reg.runAgain('s', {
      agentId: 'harness-agent',
      userText: 'fix it',
      userMessageId: 'u-1',
      coding: true,
    })
    await settle(reg, 's')
    expect(reg.get('s')).toMatchObject({ phase: 'done', coding: true })
    expect(replyText(reg.get('s')!.state)).toBe(CODING_REPLY)
    // No user row (Run again re-sends the saved one) and no reply: the server writes it.
    expect(saved).toEqual([])
  })

  it('one that said part of its reply and then failed ends failed, with its reason, and saves nothing', async () => {
    const { reg, saved } = setup({ dispatch: scriptStream('coding-fails-midway') })
    await sendCoding(reg)
    await settle(reg, 's')
    const t = reg.get('s')!
    expect(t.phase).toBe('error')
    expect(t.error).toMatchObject({
      key: 'agentFailed',
      retryable: true,
      serverDetail: CODING_CONNECTION_LOST_TEXT,
    })
    expect(replyText(t.state)).toBe(CODING_PARTIAL_REPLY)
    expect(saved.map((b) => b.role)).toEqual(['user'])
  })
})
