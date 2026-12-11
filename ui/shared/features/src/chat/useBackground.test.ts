/**
 * The cycles a page shows live, after their phase's turn, until history holds them: replaced by the message the stream
 * says each was saved as (by its id, whatever its text), else (a stream that marks none) by its text or calls. A read
 * that was only lost while the phase runs hides none of them.
 */
import { describe, expect, it } from 'vitest'
import { applyCoding, emptyCoding } from './codingEvents'
import { emptyBackground, foldBackground } from './coding/background'
import type { Follow } from './coding/follow'
import type { LiveTurn } from './turnRegistry'
import type { DisplayTurn } from './turnModel'
import type { ChatMessage } from './types'
import { turnCoding } from './shownCoding'
import { liveCycles, newsByTurn, ownedBy } from './useBackground'

const event = (statusUpdate: Record<string, unknown>) => ({
  event: 'message',
  data: JSON.stringify({ statusUpdate }),
})
const root = (text: string, metadata?: Record<string, unknown>) =>
  event({
    taskId: 'bg-1',
    status: {
      state: 'TASK_STATE_WORKING',
      message: {
        parts: [{ text }, { data: { schema_version: '1.0', event: 'message', text } }],
      },
    },
    ...(metadata ? { metadata } : {}),
  })

const follow = (
  frames: ReturnType<typeof event>[],
  phase: Follow['phase'] = 'following',
): Follow => ({
  taskId: 'bg-1',
  sessionId: 's',
  agentId: 'agent',
  userMessageId: 'u1',
  phase,
  state: frames.reduce(foldBackground, emptyBackground()),
  failures: 0,
  openedAt: null,
  settledAt: phase === 'following' ? null : 5,
  stopAsked: false,
  gone: 0,
})

const message = (id: string, content: string, over: Partial<ChatMessage> = {}): ChatMessage => ({
  id,
  session_id: 's',
  role: 'assistant',
  content,
  timestamp: '2026-12-10T10:00:00Z',
  ...over,
})
const launching: DisplayTurn<LiveTurn> = {
  key: 'u1',
  user: message('u1', 'go', { role: 'user' }),
  replies: [
    message('r1', 'Started.', { metadata: { coding_agent: { background_task_id: 'bg-1' } } }),
  ],
  requests: [],
}
const savedCycle = (id: string, content: string): DisplayTurn<LiveTurn> => ({
  key: `cycle-${id}`,
  user: null,
  replies: [message(id, content)],
  requests: [],
  cycle: { taskId: 'bg-1', origin: 'task-notification' },
})

describe('live cycles', () => {
  const marked = follow([
    root('Cycle one.', {
      background_cycle: {
        cycle_id: 'c1',
        origin: 'task-notification',
        started_at: '2026-12-10T10:00:00Z',
      },
    }),
    event({
      taskId: 'bg-1',
      status: { state: 'TASK_STATE_WORKING' },
      metadata: { background_cycle_ended: { cycle_id: 'c1', message_id: 'm-c1' } },
    }),
  ])

  it('follow their phase’s launching turn, with their origin, until history holds the message they were saved as', () => {
    const shown = liveCycles([launching], [marked], 0, 'bg-1').get('u1')
    expect(shown?.map((c) => [c.coding.reply, c.origin, c.running])).toEqual([
      ['Cycle one.', 'task-notification', false],
    ])
    // History holds the saved message, by its id, whatever its text says: it replaces the live cycle.
    expect(
      liveCycles([launching, savedCycle('m-c1', 'Cycle one, as saved.')], [marked], 0, 'bg-1').size,
    ).toBe(0)
  })

  it('a stream that marks none is matched by text, and the newest cycle of a phase still read is running', () => {
    const unmarked = follow([root('Both done.')])
    expect(liveCycles([launching], [unmarked], 0, 'bg-1').get('u1')?.[0]).toMatchObject({
      running: true,
    })
    expect(
      liveCycles([launching, savedCycle('m9', ' Both done. ')], [unmarked], 0, 'bg-1').size,
    ).toBe(0)
  })

  it('are all history’s once it has been read after the phase ended', () => {
    const over = follow([root('Late.')], 'ended')
    expect(liveCycles([launching], [over], 1, null).size).toBe(1)
    expect(liveCycles([launching], [over], 10, null).size).toBe(0)
  })

  it('a read lost while the session still names the phase hides nothing, however new history is', () => {
    const lost = follow([root('Still writing.')], 'lost')
    expect(liveCycles([launching], [lost], 10, 'bg-1').get('u1')?.[0]?.coding.reply).toBe(
      'Still writing.',
    )
    // Once the session no longer names it, the phase is over: history read since holds all of it.
    expect(liveCycles([launching], [lost], 10, null).size).toBe(0)
  })
})

describe('an approval a background phase asked', () => {
  const asked = (taskId: string | null) => ({
    id: 'h1',
    execution: {
      origin: 'coding_agent',
      agent_id: 'agent',
      task_id: taskId,
      context_id: 's',
      chat_session_id: 's',
      maf_execution_id: null,
      maf_step_index: null,
    },
  })

  it('is known by the phase’s task, whether this page reads it, read it once, or only history names it', () => {
    // Only the saved launching reply names the phase.
    expect(ownedBy(asked('bg-1'), [launching], [], null)).toBe(true)
    // The session says it runs.
    expect(ownedBy(asked('bg-2'), [], [], 'bg-2')).toBe(true)
    // A phase this page followed, ended now.
    expect(ownedBy(asked('bg-1'), [], [follow([], 'ended')], null)).toBe(true)
    // A turn's own approval (its task is the turn's): not the phase's.
    expect(ownedBy(asked('turn-1'), [launching], [follow([])], 'bg-1')).toBe(false)
    expect(ownedBy(asked(null), [launching], [], 'bg-1')).toBe(false)
  })
})

describe('a subagent carried into a later turn', () => {
  const sub = (over: Record<string, unknown>) => ({
    id: 'W',
    title: 'Write the migration',
    started_at: '2026-12-10T10:00:00Z',
    ...over,
  })
  const turnWith = (
    key: string,
    at: string,
    subagents: unknown[],
    extra = {},
  ): DisplayTurn<LiveTurn> => ({
    key,
    user: message(key, 'go', { role: 'user', timestamp: at }),
    replies: [
      message(`r-${key}`, 'Answered.', {
        timestamp: at,
        metadata: { coding_agent: { subagents, ...extra } },
      }),
    ],
    requests: [],
  })
  // The first turn started it (its phase handed over while it worked); the next carried it on, and it reported there.
  const first = turnWith(
    'u1',
    '2026-12-10T10:00:00Z',
    [
      sub({ state: 'running', tool_calls: [{ id: 'W:c1', name: 'Write', status: 'succeeded' }] }),
      { id: 'M', title: 'Map the routes', state: 'idle' },
    ],
    { background_task_id: 'bg-1', background_ended: { reason: 'handed_over' } },
  )
  const second = turnWith('u2', '2026-12-10T10:10:00Z', [
    sub({
      state: 'idle',
      started_at: '2026-12-10T10:10:00Z',
      report: 'The migration is in.',
      tool_calls: [
        { id: 'W:c1', name: 'Write', status: 'succeeded' },
        { id: 'W:c3', name: 'Read README', status: 'succeeded' },
      ],
    }),
  ])
  const shown = (turns: DisplayTurn<LiveTurn>[]) => {
    const news = newsByTurn(turns, [], null, () => undefined)
    return turns.map((t) =>
      turnCoding({
        stream: undefined,
        saved: t.replies,
        fromHistory: true,
        partial: false,
        news: news.get(t.key),
      }),
    )
  }

  it('shows under the turn that started it only, with what the later turn said of it', () => {
    const [a, b] = shown([first, second])
    expect(a?.subagentOrder).toEqual(['W', 'M'])
    expect(a?.subagents.W).toMatchObject({
      state: 'idle',
      report: 'The migration is in.',
      startedAt: '2026-12-10T10:00:00Z',
    })
    // Its calls once each: the one both turns kept, and the one the later turn added.
    expect(a?.subagents.W?.coding.order).toHaveLength(2)
    expect(b?.subagentOrder ?? []).toEqual([])
  })

  it('a subagent the later turn started itself stays with it', () => {
    const third = turnWith('u3', '2026-12-10T10:20:00Z', [
      { id: 'X', title: 'New', state: 'running' },
    ])
    const [, , c] = shown([first, second, third])
    expect(c?.subagentOrder).toEqual(['X'])
  })
})

describe('a command a Codex turn left running', () => {
  const callId = 'call_1'
  const turnOf = (status: string): DisplayTurn<LiveTurn> => ({
    ...launching,
    replies: [
      message('r1', 'Started the build.', {
        metadata: {
          coding_agent: {
            background_task_id: 'bg-1',
            tool_calls: [{ id: callId, name: 'sleep 10; echo BUILD-OK', kind: 'execute', status }],
          },
        },
      }),
    ],
  })
  // What this tab streamed of the turn: the call still running when Codex answered.
  const seen = applyCoding(emptyCoding(), {
    kind: 'tool',
    seq: 1,
    tool: { id: callId, kind: 'execute', title: 'sleep 10; echo BUILD-OK', status: 'in_progress' },
  })
  const rowOf = (turn: DisplayTurn<LiveTurn>, follows: Follow[]) =>
    turnCoding({
      stream: seen,
      saved: turn.replies,
      fromHistory: true,
      partial: false,
      news: newsByTurn([turn], follows, null, () => seen).get(turn.key),
    })?.tools[callId]

  it('ends on the turn’s own row as the phase says it, opening no cycle; a re-read history’s end wins too', () => {
    const ended = follow([
      event({
        taskId: 'bg-1',
        status: {
          state: 'TASK_STATE_WORKING',
          message: {
            parts: [
              {
                data: {
                  schema_version: '1.0',
                  seq: 1,
                  event: 'tool',
                  tool_id: callId,
                  status: 'completed',
                  turn_call: true,
                },
              },
            ],
          },
        },
      }),
    ])
    expect(ended.state.cycles).toEqual([])
    // Live: the phase's word, though the saved reply still says it runs.
    expect(rowOf(turnOf('running'), [ended])?.status).toBe('completed')
    // No phase followed (a reload): the saved reply's end wins over what this tab last streamed.
    expect(rowOf(turnOf('succeeded'), [])?.status).toBe('completed')
    // A saved reply with no end yet leaves what this tab saw.
    expect(rowOf(turnOf('running'), [])?.status).toBe('in_progress')
  })
})
