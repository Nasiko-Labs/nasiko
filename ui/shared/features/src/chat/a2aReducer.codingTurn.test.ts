/**
 * A coding turn's stream as the reducer reads it (nasiko-cloud-rs oss/server/src/coding/sse.rs `frames`): its task id,
 * the `sandbox` wait, the reply streamed as `message` events, thoughts, warnings and the `error` that says why it failed.
 */
import { describe, expect, it } from 'vitest'
import { emptyTurn, reduceSseEvent, replyText, type TurnState } from './a2aReducer'
import { turnFailure } from './errors'

type Json = Record<string, unknown>

/** `working_sse_tagged`: a 1.0 WORKING status-update tagged `metadata.kind`. */
const working = (kind: string, parts: Json[], taskId = 't1'): Json => ({
  statusUpdate: {
    taskId,
    contextId: 's1',
    status: { state: 'TASK_STATE_WORKING', message: { role: 'ROLE_AGENT', parts } },
    metadata: { kind },
  },
})

/** `event_sse`: the event's text part (reply and thought only), then its data part with the envelope. */
const event = (seq: number, body: Json & { event: string }, text?: string): Json =>
  working(body.event, [
    ...(text === undefined ? [] : [{ text }]),
    {
      data: {
        schema_version: '1.0',
        seq,
        ts: '2026-12-01T09:00:00Z',
        session_id: 's1',
        turn_id: 't1',
        ...body,
      },
    },
  ])

const terminal = (state: string, text?: string): Json => ({
  statusUpdate: {
    taskId: 't1',
    contextId: 's1',
    status: {
      state,
      ...(text ? { message: { role: 'ROLE_AGENT', parts: [{ text }] } } : {}),
    },
  },
})

const sandbox = working('sandbox', [{ data: { event: 'starting' } }])
const message = (seq: number, text: string, final = false) =>
  event(
    seq,
    final ? { event: 'message', text, final: true } : { event: 'message', text },
    final ? undefined : text,
  )

const feed = (frames: Json[], from: TurnState = emptyTurn()): TurnState =>
  frames.reduce(
    (s, f) => reduceSseEvent(s, { event: 'message', data: JSON.stringify(f) }).state,
    from,
  )

describe('a coding turn’s task id', () => {
  it('keeps the first status update’s taskId', () => {
    const s = feed([sandbox, working('mode', [{ data: { event: 'applied' } }], 't2')])
    expect(s.taskId).toBe('t1')
  })

  it('is null until a status update names one', () => {
    expect(emptyTurn().taskId).toBeNull()
    expect(feed([{ artifactUpdate: { artifact: { parts: [{ text: 'x' }] } } }]).taskId).toBeNull()
  })
})

describe('the sandbox wait', () => {
  it('is set by the sandbox frame and cleared by the next frame of another kind', () => {
    const waiting = feed([sandbox])
    expect(waiting.sandbox).toBe('starting')
    expect(waiting.taskState).toBe('working')
    expect(feed([sandbox], waiting).sandbox).toBe('starting')
    expect(
      feed([working('mode', [{ data: { event: 'applied', canonical: 'ask' } }])], waiting).sandbox,
    ).toBeNull()
  })

  it('is cleared by a terminal status', () => {
    const failed = feed([sandbox, terminal('TASK_STATE_FAILED', 'no room')])
    expect(failed.sandbox).toBeNull()
    expect(failed.error).toEqual({ message: 'no room' })
  })

  it('ignores a sandbox event it doesn’t know', () => {
    expect(feed([working('sandbox', [{ data: { event: 'ready' } }])]).sandbox).toBeNull()
  })
})

describe('the reply as it streams', () => {
  it('shows each message chunk as it arrives, never doubled by the closing final event', () => {
    const one = feed([message(1, 'Hello ')])
    expect(replyText(one)).toBe('Hello ')
    // The chunk's text part isn't activity too.
    expect(one.activity).toEqual([])
    const two = feed([message(2, 'world.')], one)
    expect(replyText(two)).toBe('Hello world.')
    const closing = feed([message(3, 'Hello world.', true)], two)
    expect(replyText(closing)).toBe('Hello world.')
  })

  it('becomes the terminal completed text, which replaces the chunks', () => {
    const streamed = feed([message(1, 'Hello '), message(2, 'wor')])
    const done = feed([terminal('TASK_STATE_COMPLETED', 'Hello world.')], streamed)
    expect(replyText(done)).toBe('Hello world.')
    expect(done.taskState).toBe('completed')
  })

  it('drops an event it has already seen (a replay after a reconnect)', () => {
    const s = feed([message(1, 'Hello '), message(1, 'Hello ')])
    expect(replyText(s)).toBe('Hello ')
  })
})

describe('thoughts, warnings and unknown kinds', () => {
  it('keeps the thought text apart from the reply and from activity', () => {
    const s = feed([
      event(1, { event: 'thought', text: 'Reading ' }, 'Reading '),
      event(2, { event: 'thought', text: 'the file.' }, 'the file.'),
    ])
    expect(s.coding.thoughts).toBe('Reading the file.')
    expect(replyText(s)).toBe('')
    expect(s.activity).toEqual([])
  })

  it('keeps each warning', () => {
    const s = feed([
      event(1, {
        event: 'warning',
        code: 'changes_incomplete',
        message: 'The list of changed files may be out of date.',
      }),
    ])
    expect(s.coding.warnings).toEqual([
      { code: 'changes_incomplete', message: 'The list of changed files may be out of date.' },
    ])
  })

  it('reads the mode frame and ignores the legacy tool_call frame', () => {
    const before = feed([sandbox])
    const after = feed(
      [
        working('mode', [{ data: { event: 'applied', canonical: 'ask', by: 'nasiko' } }]),
        working('tool_call', [{ data: { id: 'c1', title: 'Read', status: 'pending' } }]),
      ],
      before,
    )
    expect(after.sandbox).toBeNull()
    expect(after.coding.mode?.canonical).toBe('ask')
    expect(after.coding.order).toEqual([])
  })
})

describe('why a coding turn failed', () => {
  const failed = (code: string, retryable: boolean, message = 'the reason') =>
    feed([
      sandbox,
      event(1, { event: 'error', code, message, retryable }),
      terminal('TASK_STATE_FAILED', message),
    ])

  it('keeps the error event for the failure', () => {
    expect(failed('session_limit', true).coding.failure).toEqual({
      code: 'session_limit',
      message: 'the reason',
      retryable: true,
    })
  })

  it.each([
    ['session_limit', 'codingSessionLimit', true],
    ['session_busy', 'codingSessionBusy', true],
    ['start_failed', 'codingStartFailed', true],
    ['not_configured', 'codingNotConfigured', false],
  ] as const)('maps %s to %s, refused before it ran', (code, key, retryable) => {
    const s = failed(code, retryable)
    const error = turnFailure(s.coding.failure, s.error?.message)
    expect(error).toMatchObject({ key, certainty: 'rejected-before-run', retryable })
    // Only not_configured shows the server's words: they say what to change.
    expect(error.serverDetail).toBe(code === 'not_configured' ? 'the reason' : undefined)
  })

  it('any other code is the agent’s failure, with its message, and Run again only when retryable', () => {
    const timeout = turnFailure(failed('agent_timeout', true, 'took too long').coding.failure, 'x')
    expect(timeout).toMatchObject({
      key: 'agentFailed',
      certainty: 'unknown',
      serverDetail: 'took too long',
      retryable: true,
    })
    expect(turnFailure(failed('agent_error', false).coding.failure, 'x').retryable).toBe(false)
  })

  it('a turn without an error event fails as today', () => {
    expect(turnFailure(null, 'upstream timeout')).toMatchObject({
      key: 'agentFailed',
      certainty: 'unknown',
      serverDetail: 'upstream timeout',
      retryable: undefined,
    })
  })
})
