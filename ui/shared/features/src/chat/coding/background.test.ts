/**
 * A background phase's frames folded into what the page draws (`foldBackground`: the subagents' news, the root's own
 * cycles split where a subagent ended, why it ended), that news laid over a turn's own subagents, and the saved shapes
 * read back.
 */
import { beforeEach, describe, expect, it } from 'vitest'
import {
  applyCoding,
  emptyCoding,
  type CodingEvent,
  type CodingState,
  type SubagentFacts,
} from '../codingEvents'
import { applyEvent, classifyFrame, emptyTurn } from '../a2aReducer'
import { savedCoding } from '../codingLog'
import type { ChatMessage } from '../types'
import {
  backgroundEnd,
  backgroundOver,
  cycleSaved,
  cycleTag,
  emptyBackground,
  foldBackground,
  launchedBackground,
  overlaySubagentFacts,
  overlaySubagents,
  pickSubagents,
  sessionBackgroundNews,
  withoutSubagents,
} from './background'
import { stopSubagentFailure, agentCopy } from './agentCopy'
import { ApiError } from '@nasiko/data-access/client'

/** The phase numbers its own frames from 1: each test's stream starts there. */
let seq = 0
beforeEach(() => {
  seq = 0
})
/** One coding event of the phase's stream, as an SSE event; `metadata` is the frame's own (the cycle marks). */
const frame = (
  body: Record<string, unknown>,
  text?: string,
  metadata?: Record<string, unknown>,
) => ({
  event: 'message',
  data: JSON.stringify({
    statusUpdate: {
      taskId: 'bg-1',
      contextId: 's',
      status: {
        state: 'TASK_STATE_WORKING',
        message: {
          parts: [
            ...(text ? [{ text }] : []),
            { data: { schema_version: '1.0', seq: ++seq, ...body } },
          ],
        },
      },
      ...(metadata ? { metadata } : {}),
    },
  }),
})
/** A frame that only marks (`background_cycle_ended`). */
const mark = (metadata: Record<string, unknown>) => ({
  event: 'message',
  data: JSON.stringify({
    statusUpdate: { taskId: 'bg-1', status: { state: 'TASK_STATE_WORKING' }, metadata },
  }),
})
const ended = (reason: string) => ({
  event: 'message',
  data: JSON.stringify({
    statusUpdate: {
      taskId: 'bg-1',
      status: { state: 'TASK_STATE_COMPLETED' },
      metadata: { background_ended: { reason } },
    },
  }),
})
const sub = (id: string, over: Record<string, unknown> = {}) =>
  frame({ event: 'subagent', id, parent_id: null, title: `Agent ${id}`, state: 'running', ...over })
const said = (text: string, subagent?: string) =>
  frame({ event: 'message', text, ...(subagent ? { subagent } : {}) }, text)

const fold = (events: CodingEvent[]): CodingState => events.reduce(applyCoding, emptyCoding())
const facts = (id: string, over: Partial<SubagentFacts> = {}): CodingEvent => ({
  kind: 'subagent',
  facts: { id, parentId: null, state: 'running', ...over },
})

describe('folding a background phase', () => {
  it('keeps the subagents’ news apart from the root’s own cycles, split where a subagent ended', () => {
    const state = [
      sub('a'),
      sub('b'),
      said('a is reading', 'a'),
      sub('a', { state: 'idle', stop_reason: 'end_turn', report: 'A done' }),
      said('A reported.'),
      frame({ event: 'tool', tool_id: 'root-1', tool_kind: 'read', title: 'Read notes.md' }),
      sub('b', { state: 'idle', stop_reason: 'end_turn' }),
      said('Both done.'),
    ].reduce(foldBackground, emptyBackground())
    expect(state.subagents.subagentOrder).toEqual(['a', 'b'])
    expect(state.subagents.subagents.a).toMatchObject({ state: 'idle', report: 'A done' })
    // A subagent's own text is its own, never a cycle's.
    expect(state.subagents.subagents.a!.coding.reply).toBe('a is reading')
    expect(state.cycles.map((c) => c.coding.reply)).toEqual(['A reported.', 'Both done.'])
    expect(state.cycles[0]!.coding.order).toEqual(['root-1'])
    expect(backgroundOver(state)).toBe(false)
  })

  it('ends on its terminal frame, which says why', () => {
    const state = [sub('a'), ended('handed_over')].reduce(foldBackground, emptyBackground())
    expect(backgroundOver(state)).toBe(true)
    expect(state.turn.backgroundEnded).toEqual({ reason: 'handed_over' })
  })

  it('counts an unreadable frame and goes on', () => {
    const state = [{ event: 'message', data: '{oops' }, sub('a')].reduce(
      foldBackground,
      emptyBackground(),
    )
    expect(state.turn.badFrames).toBe(1)
    expect(state.subagents.subagentOrder).toEqual(['a'])
  })

  it('reads each of the contract’s end reasons as itself, never as the generic end', () => {
    for (const reason of ['done', 'handed_over', 'timed_out', 'idle', 'stopped'] as const) {
      expect(backgroundEnd(reason)).toBe(reason)
      const state = [ended(reason)].reduce(foldBackground, emptyBackground())
      expect(backgroundEnd(state.turn.backgroundEnded?.reason)).toBe(reason)
    }
  })

  it('tolerates the words a server from before the contract wrote', () => {
    expect(backgroundEnd('finished')).toBe('done')
    expect(backgroundEnd('yielded')).toBe('handed_over')
    expect(backgroundEnd('max_duration')).toBe('timed_out')
    expect(backgroundEnd('closed')).toBe('ended')
    expect(backgroundEnd('lease_lost')).toBe('ended')
    expect(backgroundEnd('constructor')).toBe('ended')
    expect(backgroundEnd(undefined)).toBe('ended')
  })
})

describe('a stream that marks its cycles', () => {
  const started = (id: string, origin = 'task-notification') => ({
    background_cycle: { cycle_id: id, origin, started_at: '2026-12-10T10:00:00Z' },
  })

  it('opens a cycle where the stream says, keeps it whole across a subagent’s end, and closes it as saved', () => {
    const state = [
      sub('a'),
      frame({ event: 'message', text: 'Cycle one.' }, 'Cycle one.', started('c1')),
      // Marked from here on: the fallback split is off.
      sub('a', { state: 'idle', stop_reason: 'end_turn' }),
      said(' Still cycle one.'),
      mark({ background_cycle_ended: { cycle_id: 'c1', message_id: 'm-c1' } }),
      frame({ event: 'message', text: 'Cycle two.' }, 'Cycle two.', started('c2', 'backlog')),
    ].reduce(foldBackground, emptyBackground())
    expect(state.marked).toBe(true)
    expect(
      state.cycles.map((c) => [c.id, c.coding.reply, c.closed, c.messageId, c.partial]),
    ).toEqual([
      ['c1', 'Cycle one. Still cycle one.', true, 'm-c1', undefined],
      ['c2', 'Cycle two.', undefined, undefined, undefined],
    ])
    expect(state.cycles[0]).toMatchObject({ key: 'cycle:c1', origin: 'task-notification' })
    expect(state.cycles[1]).toMatchObject({ origin: 'backlog' })
  })

  it('a cycle joined mid-way is partial, and takes the id its end mark names, so its saved message replaces it', () => {
    // This page subscribed while cycle c0 ran: its first frames, and the mark that opened it, came before.
    seq = 4
    const state = [
      said('…and that is the route map.'),
      mark({ background_cycle_ended: { cycle_id: 'c0', message_id: 'm-c0' } }),
      frame({ event: 'message', text: 'Next.' }, 'Next.', started('c1')),
    ].reduce(foldBackground, emptyBackground())
    expect(state.cycles.map((c) => [c.id, c.closed, c.messageId, c.partial])).toEqual([
      ['c0', true, 'm-c0', true],
      ['c1', undefined, undefined, undefined],
    ])
  })

  it('a skipped seq makes the open cycle partial', () => {
    const state = [
      frame({ event: 'message', text: 'One.' }, 'One.', started('c1')),
      (seq++, said(' Two.')),
    ].reduce(foldBackground, emptyBackground())
    expect(state.cycles[0]).toMatchObject({ id: 'c1', partial: true })
    expect(state.lastSeq).toBe(3)
  })

  it('takes root work after a saved cycle that no mark opened as a cycle of its own', () => {
    const state = [
      frame({ event: 'message', text: 'One.' }, 'One.', started('c1')),
      mark({ background_cycle_ended: { cycle_id: 'c1', message_id: 'm1' } }),
      said('Unmarked.'),
    ].reduce(foldBackground, emptyBackground())
    expect(state.cycles.map((c) => c.coding.reply)).toEqual(['One.', 'Unmarked.'])
  })
})

describe('a phase named early, replayed, and saying a cycle’s origin at its end (contract revision 2)', () => {
  it('a working frame of the turn naming its phase is enough to follow it, before the turn’s end', () => {
    const named = {
      statusUpdate: {
        taskId: 't1',
        status: { state: 'TASK_STATE_WORKING' },
        metadata: { background_task_id: 'bg-1' },
      },
    }
    const turn = classifyFrame(named).reduce(applyEvent, emptyTurn())
    expect(turn).toMatchObject({ backgroundTaskId: 'bg-1', taskState: 'working' })
  })

  it('drops what a replay sends again (by its seq): no doubled text, calls or cycles', () => {
    const frames = [
      sub('a'),
      said('Mapping.', 'a'),
      sub('a', { state: 'idle' }),
      said('One cycle.', undefined),
    ]
    const once = frames.reduce(foldBackground, emptyBackground())
    // A new read sends the same frames again (their seq kept), then one more.
    const more = said('And on.', undefined)
    const replayed = [...frames, more].reduce(foldBackground, once)
    expect(replayed.cycles.map((c) => c.coding.reply)).toEqual(['One cycle.And on.'])
    expect(replayed.subagents.subagents.a!.coding.log).toEqual(
      once.subagents.subagents.a!.coding.log,
    )
    expect(replayed.lastSeq).toBe(5)
  })

  it('a cycle whose start says no origin takes the one its end names', () => {
    const state = [
      said('Root.', undefined),
      mark({ background_cycle_ended: { cycle_id: 'c1', message_id: 'm1', origin: 'backlog' } }),
    ].reduce(foldBackground, {
      ...emptyBackground(),
      cycles: [],
    })
    expect(state.cycles[0]).toMatchObject({ id: 'c1', origin: 'backlog', closed: true })
  })
})

describe('laying a phase’s news over a turn', () => {
  const turn = fold([
    { kind: 'message', text: 'Starting two agents.', final: false },
    facts('a', { title: 'Map', prompt: 'TASK-A' }),
    { kind: 'tool', subagent: 'a', tool: { id: 'a:c1', kind: 'read', status: 'completed' } },
  ])

  it('replaces what was known of a subagent, adds its later calls, and adopts one the turn never saw', () => {
    const news = fold([
      facts('a', { state: 'idle', report: 'A done' }),
      { kind: 'tool', subagent: 'a', tool: { id: 'a:c2', kind: 'execute', status: 'completed' } },
      facts('n', { parentId: 'a', title: 'Nested' }),
    ])
    const merged = overlaySubagents(turn, news)
    const a = merged.subagents.a!
    // Its facts, but never its parent, from the later word; its task kept.
    expect(a).toMatchObject({ state: 'idle', report: 'A done', prompt: 'TASK-A', parentId: null })
    expect(a.coding.order).toEqual(['a:c1', 'a:c2'])
    // The nested one sits in its parent's log once.
    expect(a.coding.log.filter((i) => i.kind === 'subagent')).toEqual([
      { kind: 'subagent', id: 'n' },
    ])
    expect(merged.subagentOrder).toEqual(['a', 'n'])
    // The turn's own log is untouched: its reply stays its answer.
    expect(merged.log).toEqual(turn.log)
    expect(turn.subagents.a!.state).toBe('running')
  })

  it('updates a call a saved reply kept in place, matched by its own id', () => {
    const saved = savedCoding([
      {
        id: 'm1',
        session_id: 's',
        role: 'assistant',
        content: 'x',
        timestamp: '2026-12-10T00:00:00Z',
        metadata: {
          coding_agent: {
            subagents: [{ id: 'a', tool_calls: [{ id: 'c1', name: 'Read a', status: 'running' }] }],
          },
        },
      },
    ])!
    const news = fold([
      { kind: 'tool', subagent: 'a', tool: { id: 'a:c1', kind: 'read', status: 'completed' } },
    ])
    const calls = overlaySubagents(saved, news).subagents.a!.coding
    expect(calls.order).toEqual(['m1:a:c1'])
    expect(calls.tools['m1:a:c1']).toMatchObject({ status: 'completed' })
  })

  it('keeps the earliest start and the larger call count when a later word says less', () => {
    const known = fold([
      facts('a', { title: 'Map', startedAt: '2026-12-10T10:00:00Z', toolCalls: 4 }),
    ])
    const later = fold([facts('a', { startedAt: '2026-12-10T10:05:00Z', toolCalls: 2 })])
    expect(overlaySubagents(known, later).subagents.a).toMatchObject({
      startedAt: '2026-12-10T10:00:00Z',
      toolCalls: 4,
    })
    const fuller = fold([facts('a', { toolCalls: 6 })])
    expect(overlaySubagents(known, fuller).subagents.a?.toolCalls).toBe(6)
  })

  it('matches a call two saved replies each kept, so a carried subagent’s calls show once', () => {
    const savedIn = (messageId: string, status: string) =>
      savedCoding([
        {
          id: messageId,
          session_id: 's',
          role: 'assistant',
          content: 'x',
          timestamp: '2026-12-10T00:00:00Z',
          metadata: {
            coding_agent: {
              subagents: [{ id: 'a', tool_calls: [{ id: 'a:c1', name: 'Read a', status }] }],
            },
          },
        },
      ])!
    const merged = overlaySubagents(savedIn('m1', 'running'), savedIn('m2', 'succeeded'))
    expect(merged.subagents.a!.coding.order).toEqual(['m1:a:a:c1'])
    expect(merged.subagents.a!.coding.tools['m1:a:a:c1']).toMatchObject({ status: 'completed' })
  })

  it('picks some subagents as news for another turn, and hides them from one that shows them elsewhere', () => {
    const both = fold([
      facts('a', { title: 'A' }),
      facts('b', { title: 'B' }),
      facts('c', { parentId: 'b', title: 'C' }),
    ])
    expect(pickSubagents(both, (id) => id === 'z')).toBeNull()
    expect(pickSubagents(both, (id) => id !== 'a')?.subagentOrder).toEqual(['b', 'c'])
    const without = withoutSubagents(both, ['c'])
    expect(without.subagentOrder).toEqual(['a', 'b'])
    expect(without.subagents.b!.coding.log.some((i) => i.kind === 'subagent')).toBe(false)
    expect(withoutSubagents(both, ['z'])).toBe(both)
  })

  it('takes a subagent’s parent from the session’s word, so one it started stays nested', () => {
    const snapshot = sessionBackgroundNews({
      task_id: 'bg-1',
      subagents: [
        { id: 'p', title: 'Parent' },
        { id: 'k', title: 'Kid', parent_id: 'p' },
      ],
    })
    expect(snapshot.subagents.k?.parentId).toBe('p')
    const merged = overlaySubagents(emptyCoding(), snapshot)
    expect(merged.subagents.p!.coding.log).toEqual([{ kind: 'subagent', id: 'k' }])
  })

  it('takes only the facts of a snapshot for a subagent the turn knows', () => {
    const snapshot = sessionBackgroundNews({
      task_id: 'bg-1',
      subagents: [
        { id: 'a', state: 'idle', agent_type: 'Explore', model: 'Sonnet' },
        { id: 'z', title: 'Late', model: { id: 'm', name: 'Haiku' } },
      ],
    })
    const merged = overlaySubagentFacts(turn, snapshot)
    expect(merged.subagents.a).toMatchObject({
      state: 'idle',
      role: 'Explore',
      model: { name: 'Sonnet' },
    })
    expect(merged.subagents.a!.coding.order).toEqual(['a:c1'])
    expect(merged.subagents.z).toMatchObject({ title: 'Late', model: { id: 'm', name: 'Haiku' } })
  })
})

describe('the saved shapes', () => {
  const message = (over: Partial<ChatMessage>): ChatMessage => ({
    id: 'm',
    session_id: 's',
    role: 'assistant',
    content: '',
    timestamp: '2026-12-10T00:00:00Z',
    ...over,
  })

  it('a launching reply names its phase, and once it is over why it ended', () => {
    expect(launchedBackground([message({ metadata: { coding_agent: {} } })])).toBeNull()
    expect(
      launchedBackground([message({ metadata: { coding_agent: { background_task_id: 'bg-1' } } })]),
    ).toEqual({ taskId: 'bg-1', ended: null })
    expect(
      launchedBackground([
        message({
          metadata: {
            coding_agent: { background_task_id: 'bg-1', background_ended: { reason: 'finished' } },
          },
        }),
      ]),
    ).toEqual({ taskId: 'bg-1', ended: 'done' })
  })

  it('a cycle is an assistant message tagged with its phase and origin', () => {
    const tagged = message({
      metadata: { coding_agent: { background: { task_id: 'bg-1', origin: 'task-notification' } } },
    })
    expect(cycleTag(tagged)).toEqual({ taskId: 'bg-1', origin: 'task-notification' })
    expect(cycleTag({ ...tagged, role: 'user' })).toBeNull()
    expect(cycleTag(message({}))).toBeNull()
  })

  it('a partial live cycle is saved once history holds a message ending with what was seen of it', () => {
    seq = 7
    const [cycle] = [said('the end of it.')].reduce(foldBackground, emptyBackground()).cycles
    expect(cycle!.partial).toBe(true)
    expect(cycleSaved(cycle!, [message({ content: 'The start, and the end of it.' })])).toBe(true)
    expect(cycleSaved(cycle!, [message({ content: 'Something else.' })])).toBe(false)
  })

  it('a live cycle is saved once history holds its text or one of its calls', () => {
    const state = [said('Both done.')].reduce(foldBackground, emptyBackground())
    const [cycle] = state.cycles
    expect(cycleSaved(cycle!, [message({ content: 'Other.' })])).toBe(false)
    expect(cycleSaved(cycle!, [message({ content: ' Both done. ' })])).toBe(true)
    const withCall = [
      frame({ event: 'tool', tool_id: 'root-9', tool_kind: 'read', title: 'Read' }),
    ].reduce(foldBackground, emptyBackground()).cycles[0]!
    expect(
      cycleSaved(withCall, [
        message({ metadata: { coding_agent: { tool_calls: [{ id: 'root-9', name: 'Read' }] } } }),
      ]),
    ).toBe(true)
  })
})

describe('a stop refused, in words (contract revision 2)', () => {
  const refused = (status: number, code: string) =>
    new ApiError(status, { error: code, code }, '/api/sessions/s/subagents/a/stop', code)

  it('never known, already stopped, and not reachable until the next turn read differently', () => {
    const t = agentCopy.agentMap
    expect(stopSubagentFailure(refused(404, 'subagent_not_found'))).toBe(t.stopGone)
    expect(stopSubagentFailure(refused(409, 'subagent_not_running'))).toBe(t.stopNotRunning)
    expect(stopSubagentFailure(refused(409, 'subagent_unreachable'))).toBe(t.stopUnreachable)
    expect(stopSubagentFailure(new Error('offline'))).toBe(t.stopFailed)
  })
})
