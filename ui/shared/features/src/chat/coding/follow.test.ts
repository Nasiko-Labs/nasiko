/**
 * Following a background phase: read once at a time through `tasks/resubscribe`, folded as it streams, ended by its
 * terminal frame (or by an answer that it is over), let go when the page leaves and read again when it comes back,
 * lost on a cut stream, with history read again when what the server saved changed.
 */
import { act, renderHook } from '@testing-library/react'
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { tuning } from '../tuning'
import { agentTuning } from './agentTuning'
import {
  clearBackgroundFollows,
  followBackground,
  releaseSessionBackground,
  retryAfterMs,
  retryBackground,
  stopBackgroundAgents,
  useBackgroundFollows,
  type Follow,
  type FollowDeps,
} from './follow'

/** The session's follows as a render reads them. */
let follows: { current: readonly Follow[] }
beforeEach(() => {
  follows = renderHook(() => useBackgroundFollows('s')).result
})
afterEach(() => act(() => clearBackgroundFollows()))

const enc = new TextEncoder()
const frame = (body: unknown) => `data: ${JSON.stringify(body)}\n\n`
const subagent = (id: string, state: string, seq?: number) =>
  frame({
    statusUpdate: {
      taskId: 'bg-1',
      status: {
        state: 'TASK_STATE_WORKING',
        message: {
          parts: [{ data: { schema_version: '1.0', event: 'subagent', id, state, seq } }],
        },
      },
    },
  })
const terminal = (reason: string) =>
  frame({
    statusUpdate: {
      taskId: 'bg-1',
      status: { state: 'TASK_STATE_COMPLETED' },
      metadata: { background_ended: { reason } },
    },
  })

/** A stream that sends `chunks`, then ends (or is cut: `cut`), or stays open until aborted. */
function stream(chunks: string[], end: 'close' | 'cut' | 'open' = 'close') {
  return new Response(
    new ReadableStream<Uint8Array>({
      start(controller) {
        for (const c of chunks) controller.enqueue(enc.encode(c))
        if (end === 'close') controller.close()
        // Cut after what it sent has been read (an error discards what is still queued).
        if (end === 'cut') setTimeout(() => controller.error(new TypeError('network error')), 20)
      },
    }),
    { headers: { 'Content-Type': 'text/event-stream' } },
  )
}
const json = (body: unknown) =>
  new Response(JSON.stringify(body), { headers: { 'Content-Type': 'application/json' } })

function deps(answers: (() => Response)[], clock = { now: 1_000 }) {
  let i = 0
  return {
    resubscribe: vi.fn<FollowDeps['resubscribe']>((_agent, _task, signal) => {
      const answer = answers[Math.min(i++, answers.length - 1)]!()
      signal.addEventListener('abort', () => void answer.body?.cancel().catch(() => undefined))
      return Promise.resolve(answer)
    }),
    cancel: vi.fn<FollowDeps['cancel']>(() => Promise.resolve({ result: { id: 'bg-1' } })),
    refresh: vi.fn<FollowDeps['refresh']>(),
    now: () => clock.now,
  }
}

const target = { sessionId: 's', agentId: 'agent', taskId: 'bg-1', userMessageId: 'u1' }
/** The store's follow of `bg-1`, as a render reads it. */
const current = (): Follow | undefined => follows.current.find((f) => f.taskId === 'bg-1')
const follow = (d: FollowDeps) => act(() => followBackground(d, target))
const retry = (d: FollowDeps) => act(() => retryBackground(d, target))

describe('following a background phase', () => {
  it('reads it once, folds what it sends, and ends on its terminal frame, reading history again', async () => {
    const d = deps([
      () => stream([subagent('a', 'running'), subagent('a', 'idle'), terminal('done')]),
    ])
    follow(d)
    // Asked again while it reads: nothing more is opened.
    follow(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('ended'))
    expect(d.resubscribe).toHaveBeenCalledTimes(1)
    const f = current()!
    expect(f.state.subagents.subagents.a).toMatchObject({ state: 'idle' })
    expect(f.state.turn.backgroundEnded).toEqual({ reason: 'done' })
    expect(f.userMessageId).toBe('u1')
    // A subagent that ended, and the end itself, are news history holds.
    expect(d.refresh).toHaveBeenCalledWith('s')
    // Ended is final: asked again, nothing is read.
    follow(d)
    expect(d.resubscribe).toHaveBeenCalledTimes(1)
  })

  it('an answer that the task is gone (-32001) is read again a few times, later each, then ends it without a stream', async () => {
    const d = deps([
      () => json({ jsonrpc: '2.0', id: 'r', error: { code: -32001, message: 'Task not found' } }),
    ])
    follow(d)
    // Not over yet as far as the page knows: it may start on another replica, or after its turn named it. The session's
    // word is read again, and the phase too, later (the retry is the page's, while a turn or the session names it).
    await vi.waitFor(() => expect(current()).toMatchObject({ phase: 'lost', gone: 1, failures: 1 }))
    expect(d.refresh).toHaveBeenCalledTimes(1)
    // A plain follow doesn't read it again early.
    follow(d)
    expect(d.resubscribe).toHaveBeenCalledTimes(1)
    retry(d)
    await vi.waitFor(() => expect(current()).toMatchObject({ phase: 'lost', gone: 2, failures: 2 }))
    // The last time it is over: ended, never read again.
    retry(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('ended'))
    expect(current()?.state.turn.backgroundEnded).toBeNull()
    retry(d)
    expect(d.resubscribe).toHaveBeenCalledTimes(3)
  })

  it('a stream that opens forgets the earlier "no such task" answers', async () => {
    const d = deps([
      () => json({ jsonrpc: '2.0', id: 'r', error: { code: -32001, message: 'Task not found' } }),
      () => stream([subagent('a', 'running', 1)], 'open'),
    ])
    follow(d)
    await vi.waitFor(() => expect(current()?.gone).toBe(1))
    retry(d)
    await vi.waitFor(() => expect(current()).toMatchObject({ phase: 'following', gone: 0 }))
  })

  it('a cut stream is lost, and counted, so the next read waits longer; history is not read for it', async () => {
    const d = deps([() => stream([subagent('a', 'running', 1)], 'cut')])
    follow(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('lost'))
    expect(current()?.failures).toBe(1)
    expect(retryAfterMs(1)).toBeLessThan(retryAfterMs(3))
    // A dropped stream saved nothing.
    expect(d.refresh).not.toHaveBeenCalled()
    // Asked to follow it, nothing is read before its wait is over: only a retry reads it again.
    follow(d)
    expect(current()?.phase).toBe('lost')
    expect(d.resubscribe).toHaveBeenCalledTimes(1)
    retry(d)
    expect(d.resubscribe).toHaveBeenCalledTimes(2)
    // Read again, it keeps what it had folded.
    expect(current()?.state.subagents.subagentOrder).toEqual(['a'])
  })

  it('a stream that only replays what was seen, then drops, counts as one more failure each time', async () => {
    // The first read brings seq 1; every later one replays it and is cut at once: no news, so no reset.
    const d = deps([
      () => stream([subagent('a', 'running', 1)], 'cut'),
      () => stream([subagent('a', 'running', 1)], 'cut'),
    ])
    for (const expected of [1, 2, 3]) {
      retry(d)
      await vi.waitFor(() => expect(current()?.phase).toBe('lost'))
      expect(current()?.failures).toBe(expected)
    }
    expect(retryAfterMs(3)).toBe(4 * retryAfterMs(1))
    expect(d.refresh).not.toHaveBeenCalled()
  })

  it('a frame past the last seq seen, or a read that stayed open long enough, starts the count again', async () => {
    const clock = { now: 1_000 }
    let cut: (() => void) | undefined
    const held = () =>
      new Response(
        new ReadableStream<Uint8Array>({
          start(controller) {
            cut = () => controller.error(new TypeError('network error'))
          },
        }),
        { headers: { 'Content-Type': 'text/event-stream' } },
      )
    const d = deps(
      [
        () => stream([subagent('a', 'running', 1)], 'cut'),
        () => stream([subagent('a', 'running', 1)], 'cut'),
        () => stream([subagent('a', 'running', 1), subagent('b', 'running', 2)], 'cut'),
        () => stream([subagent('a', 'running', 1)], 'cut'),
        held,
      ],
      clock,
    )
    follow(d)
    await vi.waitFor(() => expect(current()?.failures).toBe(1))
    retry(d)
    await vi.waitFor(() => expect(current()?.failures).toBe(2))
    // News (seq 2): the count starts again, so this drop is the first of a new run.
    retry(d)
    await vi.waitFor(() => expect(current()?.state.lastSeq).toBe(2))
    await vi.waitFor(() => expect(current()?.phase).toBe('lost'))
    expect(current()?.failures).toBe(1)
    retry(d)
    await vi.waitFor(() => expect(current()?.failures).toBe(2))
    // A read open past the longest wait is no flap: cut then, it is the first failure of a new run.
    retry(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('following'))
    clock.now += agentTuning.BACKGROUND_RETRY_MAX_MS
    act(() => cut!())
    await vi.waitFor(() => expect(current()?.phase).toBe('lost'))
    expect(current()?.failures).toBe(1)
  })

  it('leaving the session lets it go; coming back reads it again', async () => {
    const d = deps([() => stream([subagent('a', 'running')], 'open')])
    follow(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('following'))
    act(() => releaseSessionBackground('s'))
    expect(current()?.phase).toBe('detached')
    follow(d)
    expect(current()?.phase).toBe('joining')
    await vi.waitFor(() => expect(d.resubscribe).toHaveBeenCalledTimes(2))
  })

  it('leaving the session forgets a phase that ended: history holds all of it', async () => {
    const d = deps([() => stream([terminal('done')])])
    follow(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('ended'))
    act(() => releaseSessionBackground('s'))
    expect(follows.current).toEqual([])
  })

  it('a retry waiting between attempts stops waiting when the page lets it go', async () => {
    vi.useFakeTimers()
    try {
      const busy = () =>
        json({ jsonrpc: '2.0', id: 'r', error: { code: -32603, data: { retryable: true } } })
      const d = deps([busy])
      follow(d)
      await vi.advanceTimersByTimeAsync(0)
      expect(d.resubscribe).toHaveBeenCalledTimes(1)
      act(() => releaseSessionBackground('s'))
      // Let go mid-wait: no further attempt, ever.
      await vi.advanceTimersByTimeAsync(tuning.REATTACH_RETRY_MS * (tuning.REATTACH_RETRIES + 1))
      expect(d.resubscribe).toHaveBeenCalledTimes(1)
      expect(current()?.phase).toBe('detached')
    } finally {
      vi.useRealTimers()
    }
  })

  it('Stop all cancels the phase’s task once, and stays asked until the phase ends', async () => {
    const d = deps([() => stream([subagent('a', 'running', 1)], 'open')])
    follow(d)
    await vi.waitFor(() => expect(current()?.phase).toBe('following'))
    expect(await act(() => stopBackgroundAgents(d, target))).toBe('asked')
    expect(current()?.stopAsked).toBe(true)
    d.cancel.mockResolvedValueOnce({ error: { code: -32002, message: 'over' } })
    expect(await stopBackgroundAgents(d, target)).toBe('over')
    d.cancel.mockRejectedValueOnce(new Error('offline'))
    expect(await stopBackgroundAgents(d, target)).toBe('failed')
  })
})
