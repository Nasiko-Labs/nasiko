/**
 * A harness turn's subagents (`codingEvents.ts`, `codingLog.ts`): the `subagent` event read off the wire and merged by
 * id (its task and report kept until they change), a subagent's own events routed into its own log and never the
 * turn's reply, nesting by `parent_id`, approvals joined to a subagent's calls and naming who asked, the subagent rows
 * in the turn's log, the cards, a saved reply's subagents placed back by `reply_offset`, OpenCode's delegating call, the
 * harness's mode name and where changed files came from.
 */
import { describe, expect, it } from 'vitest'
import {
  applyCoding,
  codingApprovalFor,
  emptyCoding,
  hasCodingContent,
  parseCodingEvent,
  questionAsker,
  type CodingEvent,
  type CodingState,
  type CodingTool,
  type SubagentFacts,
} from './codingEvents'
import {
  delegationCard,
  liveActivity,
  savedCoding,
  subagentAsks,
  subagentCard,
  subagentLog,
  subagentPhase,
  turnLog,
  withAnswers,
} from './codingLog'
import type { ChatMessage } from './types'

const fold = (events: CodingEvent[], from: CodingState = emptyCoding()) =>
  events.reduce(applyCoding, from)
const wire = (body: Record<string, unknown>): CodingEvent => {
  const e = parseCodingEvent({ schema_version: '1.0', ...body })
  if (!e) throw new Error(`unread: ${JSON.stringify(body)}`)
  return e
}
type Of<K extends CodingEvent['kind']> = Extract<CodingEvent, { kind: K }>
const facts = (id: string, over: Partial<SubagentFacts> = {}): Of<'subagent'> => ({
  kind: 'subagent',
  facts: { id, parentId: null, state: 'running', ...over },
})
const say = (text: string, subagent?: string): Of<'message'> => ({
  kind: 'message',
  text,
  final: false,
  subagent,
})
const call = (id: string, over: Partial<CodingTool> = {}, subagent?: string): CodingEvent => ({
  kind: 'tool',
  subagent,
  tool: { id, kind: 'execute', title: id, status: 'completed', ...over },
})
const entryKinds = (s: CodingState) => turnLog(s).entries.map((e) => e.kind)

const SCOUT = 'a0e85200ce4e5f5a3'

describe('the subagent event, off the wire', () => {
  it('reads the server’s fields, and a subagent’s own events carry its id', () => {
    const e = wire({
      event: 'subagent',
      seq: 3,
      id: SCOUT,
      parent_id: null,
      parent_tool_id: 'toolu_launch',
      title: 'Scout the host',
      role: 'general-purpose',
      state: 'idle',
      stop_reason: 'end_turn',
      model: { id: 'claude-test', name: 'claude-test' },
      started_at: '2026-12-09T10:00:00Z',
      ended_at: '2026-12-09T10:01:05Z',
      tool_calls: 1,
      prompt: 'SCOUT-TASK: look around',
      report: 'SCOUT-REPORT: all fine',
      shiny_new_field: true,
    })
    expect(e).toEqual({
      kind: 'subagent',
      seq: 3,
      facts: {
        id: SCOUT,
        parentId: null,
        parentToolId: 'toolu_launch',
        title: 'Scout the host',
        role: 'general-purpose',
        state: 'idle',
        stopReason: 'end_turn',
        error: undefined,
        model: { id: 'claude-test', name: 'claude-test' },
        startedAt: '2026-12-09T10:00:00Z',
        endedAt: '2026-12-09T10:01:05Z',
        toolCalls: 1,
        prompt: 'SCOUT-TASK: look around',
        report: 'SCOUT-REPORT: all fine',
      },
    })
    expect(wire({ event: 'message', seq: 4, text: 'hi', subagent: SCOUT })).toMatchObject({
      kind: 'message',
      subagent: SCOUT,
    })
    expect(wire({ event: 'tool', seq: 5, tool_id: `${SCOUT}:c1`, subagent: SCOUT })).toMatchObject({
      kind: 'tool',
      subagent: SCOUT,
      tool: { id: `${SCOUT}:c1` },
    })
  })

  it('drops a field it cannot read, not the event; and an event without an id is not one', () => {
    expect(
      wire({ event: 'subagent', id: 'x', state: 7, model: 'm', tool_calls: 'two' }),
    ).toMatchObject({
      facts: { id: 'x', state: undefined, model: undefined, toolCalls: undefined },
    })
    expect(
      parseCodingEvent({ schema_version: '1.0', event: 'subagent', title: 'No id' }),
    ).toBeNull()
  })
})

describe('a subagent’s own events', () => {
  it('go to its own log, in order, and never into the turn’s reply or its answer', () => {
    const s = fold([
      say('Sending a scout.'),
      facts(SCOUT, { title: 'Scout the host' }),
      { kind: 'thought', text: 'package.json first', subagent: SCOUT },
      call(`${SCOUT}:c1`, { kind: 'read', title: 'Read package.json' }, SCOUT),
      say('The host runs Linux.', SCOUT),
      say('The scout says Linux.'),
    ])
    expect(s.reply).toBe('Sending a scout.\n\nThe scout says Linux.')
    expect(s.order).toEqual([])
    expect(s.log.map((i) => i.kind)).toEqual(['text', 'subagent', 'text'])
    const sub = s.subagents[SCOUT]!
    expect(sub.coding.log.map((i) => i.kind)).toEqual(['thought', 'tool', 'text'])
    expect(sub.coding.reply).toBe('The host runs Linux.')
    expect(sub.coding.tools[`${SCOUT}:c1`]).toMatchObject({ title: 'Read package.json' })
    // Only the turn's own text is its answer.
    const log = turnLog(s)
    expect(log.answer).toBe('The scout says Linux.')
    expect(log.entries.map((e) => e.kind)).toEqual(['text', 'subagent'])
  })

  it('a subagent’s call after the turn’s last text leaves that text its answer', () => {
    const s = fold([
      facts(SCOUT),
      say('Done, here is the answer.'),
      call(`${SCOUT}:late`, {}, SCOUT),
    ])
    expect(turnLog(s).answer).toBe('Done, here is the answer.')
  })

  it('drops a repeat by seq before routing, and keeps the turn’s seq', () => {
    const s = fold([
      { ...facts(SCOUT), seq: 1 },
      { ...say('once', SCOUT), seq: 2 },
      { ...say('once', SCOUT), seq: 2 },
    ])
    expect(s.lastSeq).toBe(2)
    expect(s.subagents[SCOUT]!.coding.reply).toBe('once')
  })

  it('activity from a subagent never announced is kept, under the turn’s own session', () => {
    const s = fold([call('ghost:c1', {}, 'ghost')])
    expect(s.subagentOrder).toEqual(['ghost'])
    expect(s.log).toEqual([{ kind: 'subagent', id: 'ghost' }])
    expect(hasCodingContent(s)).toBe(true)
  })

  it('a subagent’s own log keeps every piece of text: only the turn’s text is an answer', () => {
    const s = fold([facts(SCOUT), call(`${SCOUT}:c1`, {}, SCOUT), say('Its last words.', SCOUT)])
    const entries = subagentLog(s.subagents[SCOUT]!)
    expect(entries.map((e) => e.kind)).toEqual(['tool', 'text'])
  })
})

describe('nesting and merging', () => {
  it('a subagent started by another sits in that one’s log, where it was first seen', () => {
    const s = fold([
      facts(SCOUT, { title: 'Scout' }),
      call(`${SCOUT}:c1`, {}, SCOUT),
      facts('deps', { parentId: SCOUT, title: 'Deps' }),
      call(`${SCOUT}:c2`, {}, SCOUT),
      call('deps:c1', {}, 'deps'),
    ])
    expect(s.log).toEqual([{ kind: 'subagent', id: SCOUT }])
    expect(s.subagents[SCOUT]!.coding.log).toEqual([
      { kind: 'tool', id: `${SCOUT}:c1` },
      { kind: 'subagent', id: 'deps' },
      { kind: 'tool', id: `${SCOUT}:c2` },
    ])
    expect(s.subagents.deps!.coding.order).toEqual(['deps:c1'])
    expect(subagentLog(s.subagents[SCOUT]!).map((e) => e.kind)).toEqual([
      'tool',
      'subagent',
      'tool',
    ])
  })

  it('takes each event’s state whole, but keeps the task and report until they change', () => {
    const s = fold([
      facts(SCOUT, { title: 'Scout', prompt: 'TASK', startedAt: 'a' }),
      facts(SCOUT, {
        title: 'Scout',
        state: 'idle',
        stopReason: 'end_turn',
        endedAt: 'b',
        report: 'REPORT 1',
      }),
      // Running again: its end is cleared, its task and report stay.
      facts(SCOUT, { title: 'Scout', state: 'running' }),
    ])
    const sub = s.subagents[SCOUT]!
    expect(sub).toMatchObject({ state: 'running', prompt: 'TASK', report: 'REPORT 1' })
    expect(sub.endedAt).toBeUndefined()
    expect(sub.stopReason).toBeUndefined()
    expect(fold([facts(SCOUT, { report: 'REPORT 2' })], s).subagents[SCOUT]!.report).toBe(
      'REPORT 2',
    )
    expect(s.subagentOrder).toEqual([SCOUT])
  })

  it('a subagent’s last message is left out of its log when it is the report it sent', () => {
    const s = fold([
      facts(SCOUT),
      call(`${SCOUT}:c1`, {}, SCOUT),
      say('All  fine.\n', SCOUT),
      facts(SCOUT, { state: 'idle', report: 'All fine.' }),
    ])
    expect(subagentLog(s.subagents[SCOUT]!).map((e) => e.kind)).toEqual(['tool'])
  })
})

describe('an approval a subagent asked for', () => {
  const asking = fold([
    facts(SCOUT, { title: 'Scout the host' }),
    call(`${SCOUT}:c2`, { status: 'awaiting_approval', title: 'uname -a' }, SCOUT),
    wire({
      event: 'approval',
      hitl_id: 'h1',
      tool_id: `${SCOUT}:c2`,
      status: 'pending',
      subagent: SCOUT,
      asked_by: { id: SCOUT, title: 'Scout the host' },
    }),
  ])

  it('joins the subagent’s call and says who asked', () => {
    expect(codingApprovalFor(asking, 'h1')).toMatchObject({
      tool: { id: `${SCOUT}:c2`, title: 'uname -a' },
      askedBy: { id: SCOUT, title: 'Scout the host' },
    })
  })

  it('names the subagent from what the turn knows when the approval gives no title', () => {
    const s = fold([
      facts(SCOUT, { title: 'Scout the host' }),
      call(`${SCOUT}:c2`, { status: 'awaiting_approval' }, SCOUT),
      wire({
        event: 'approval',
        hitl_id: 'h2',
        tool_id: `${SCOUT}:c2`,
        status: 'pending',
        subagent: SCOUT,
      }),
    ])
    expect(codingApprovalFor(s, 'h2')?.askedBy).toEqual({ id: SCOUT, title: 'Scout the host' })
    expect(
      codingApprovalFor(
        fold([
          call('c'),
          wire({ event: 'approval', hitl_id: 'h3', tool_id: 'c', status: 'pending' }),
        ]),
        'h3',
      ),
    ).not.toHaveProperty('askedBy')
  })

  it('reads who asked off a stored question too', () => {
    expect(questionAsker({ subagent: { id: SCOUT, title: 'Scout the host' } })).toEqual({
      id: SCOUT,
      title: 'Scout the host',
    })
    expect(questionAsker({ subagent: { id: SCOUT } })).toEqual({ id: SCOUT, title: undefined })
    expect(questionAsker({ tool_name: 'bash' })).toBeNull()
    expect(questionAsker(null)).toBeNull()
  })

  it('is drawn in the subagent’s own log, which stays open while it waits', () => {
    const ids = new Set([`${SCOUT}:c2`])
    expect(subagentLog(asking.subagents[SCOUT]!, ids).map((e) => e.kind)).toEqual(['approval'])
    expect(subagentAsks(asking, SCOUT, ids)).toBe(true)
    expect(subagentAsks(asking, SCOUT, new Set(['other']))).toBe(false)
    const nested = fold(
      [facts('deep', { parentId: SCOUT }), call('deep:c', { status: 'awaiting_approval' }, 'deep')],
      asking,
    )
    expect(subagentAsks(nested, SCOUT, new Set(['deep:c']))).toBe(true)
  })

  it('an answer reads as the subagent’s call’s outcome', () => {
    const s = withAnswers(asking, { h1: 'rejected' })
    expect(s.subagents[SCOUT]!.coding.tools[`${SCOUT}:c2`]!.status).toBe('rejected')
    expect(asking.subagents[SCOUT]!.coding.tools[`${SCOUT}:c2`]!.status).toBe('awaiting_approval')
  })
})

describe('a subagent’s card', () => {
  it('reads its state, stop reason and end as a phase; once the turn is over nothing runs', () => {
    expect(subagentPhase({ state: 'running' }, true)).toBe('running')
    expect(subagentPhase({ state: 'running' }, false)).toBe('unknown')
    expect(subagentPhase({ state: 'requires_action' }, true)).toBe('asking')
    expect(subagentPhase({ state: 'idle', stopReason: 'end_turn' }, true)).toBe('done')
    expect(subagentPhase({ state: 'idle' }, false)).toBe('done')
    expect(subagentPhase({ state: 'idle', stopReason: 'error' }, true)).toBe('failed')
    expect(subagentPhase({ state: 'idle', stopReason: 'cancelled' }, true)).toBe('stopped')
    expect(subagentPhase({ state: 'paused-by-agent', endedAt: 'x' }, true)).toBe('done')
    expect(subagentPhase({ state: 'unknown' }, true)).toBe('running')
  })

  it('has its title, role, model, time, calls, task, report and error', () => {
    const s = fold([
      facts(SCOUT, {
        title: 'Scout the host',
        role: 'general-purpose',
        state: 'idle',
        stopReason: 'error',
        error: 'model overloaded',
        model: { id: 'claude-test', name: 'Claude Test' },
        startedAt: '2026-12-09T10:00:00Z',
        endedAt: '2026-12-09T10:01:05Z',
        toolCalls: 3,
        prompt: '  TASK  ',
        report: 'REPORT',
      }),
    ])
    expect(subagentCard(s.subagents[SCOUT]!, false)).toEqual({
      title: 'Scout the host',
      role: 'general-purpose',
      model: 'Claude Test',
      phase: 'failed',
      ms: 65_000,
      toolCount: 3,
      prompt: 'TASK',
      report: 'REPORT',
      error: 'model overloaded',
    })
  })

  it('is named by its role when it has no title, and shows no time while it runs', () => {
    const s = fold([
      facts('x', { role: 'Explore', startedAt: '2026-12-09T10:00:00Z' }),
      call('x:c', {}, 'x'),
    ])
    const card = subagentCard(s.subagents.x!, true)
    expect(card).toMatchObject({
      title: 'Explore',
      role: undefined,
      phase: 'running',
      ms: undefined,
    })
    expect(card.toolCount).toBe(1)
  })
})

describe('in the turn’s log', () => {
  it('a subagent breaks a group of calls, as text does', () => {
    const s = fold([call('a'), call('b'), facts(SCOUT), call('c'), call('d')])
    expect(entryKinds(s)).toEqual(['group', 'subagent', 'group'])
  })

  it('a subagent the log had no room for goes after everything', () => {
    const s = fold([facts(SCOUT)])
    const homeless: CodingState = { ...s, log: [] }
    expect(entryKinds(homeless)).toEqual(['subagent'])
  })

  it('the live activity says what a running subagent does, until the turn itself acts again', () => {
    const s = fold([
      say('Sending a scout.'),
      facts(SCOUT, { title: 'Scout the host' }),
      call(`${SCOUT}:c1`, { status: 'in_progress', title: 'npm test' }, SCOUT),
    ])
    expect(liveActivity(s, false)).toMatchObject({
      kind: 'subagent',
      title: 'Scout the host',
      now: { kind: 'tool', tool: { id: `${SCOUT}:c1` } },
    })
    expect(liveActivity(fold([{ kind: 'thought', text: 'hm' }], s), false)).toEqual({
      kind: 'thinking',
    })
    expect(liveActivity(fold([facts(SCOUT, { state: 'idle' })], s), false)).toEqual({
      kind: 'working',
    })
    expect(liveActivity(s, true)).toEqual({ kind: 'asking' })
  })
})

describe('OpenCode’s delegating call', () => {
  const task = (over: Partial<CodingTool> = {}): CodingEvent =>
    wire({
      event: 'tool',
      tool_id: 'call_task',
      tool_kind: 'think',
      title: 'task',
      status: 'in_progress',
      delegation: { description: 'Find the router', agent: 'explore' },
      args: {
        view: 'form',
        fields: [{ name: 'prompt', label: 'Prompt', type: 'text', value: 'Where is the router?' }],
      },
      ...over,
    })

  it('is a subagent’s card in the log, with the call’s own task and output', () => {
    const s = fold([
      call('a'),
      call('b'),
      task(),
      wire({
        event: 'tool',
        tool_id: 'call_task',
        status: 'completed',
        blocks: [
          { type: 'text', text: 'It is in src/router.ts.' },
          { type: 'diff', files: [] },
        ],
      }),
    ])
    const entries = turnLog(s).entries
    expect(entries.map((e) => e.kind)).toEqual(['group', 'delegation'])
    const tool = s.tools.call_task!
    expect(tool.delegation).toEqual({ description: 'Find the router', agent: 'explore' })
    expect(delegationCard(tool, false)).toEqual({
      title: 'Find the router',
      role: 'explore',
      phase: 'done',
      prompt: 'Where is the router?',
      report: 'It is in src/router.ts.',
    })
    expect(delegationCard({ ...tool, status: 'in_progress' }, true).phase).toBe('running')
    expect(delegationCard({ ...tool, status: 'failed' }, true).phase).toBe('failed')
  })

  it('keeps no output for a call that delegates nothing', () => {
    const s = fold([
      wire({
        event: 'tool',
        tool_id: 'c',
        status: 'completed',
        blocks: [{ type: 'text', text: 'out' }],
      }),
    ])
    expect(s.tools.c!.output).toBeUndefined()
  })
})

describe('a saved reply’s subagents', () => {
  const reply = (coding: Record<string, unknown>, content: string): ChatMessage =>
    ({
      id: 'm1',
      session_id: 's',
      role: 'assistant',
      content,
      timestamp: '2026-12-09T10:00:00Z',
      metadata: { coding_agent: coding },
    }) as ChatMessage
  const scout = (over: Record<string, unknown> = {}) => ({
    id: SCOUT,
    parent_id: null,
    parent_tool_id: 'toolu_launch',
    title: 'Scout the host',
    role: 'general-purpose',
    model: { id: 'claude-test', name: 'claude-test' },
    state: 'idle',
    stop_reason: 'end_turn',
    started_at: '2026-12-09T10:00:10Z',
    ended_at: '2026-12-09T10:00:40Z',
    prompt: 'SCOUT-TASK',
    report: 'SCOUT-REPORT',
    tool_calls: [{ id: 'toolu_1', name: 'uname -a', kind: 'execute', status: 'succeeded' }],
    tool_call_count: 4,
    reply_offset: 'Let me scout.'.length,
    ...over,
  })

  it('places each subagent the turn started at its reply_offset, among the calls and the text', () => {
    const content = 'Let me scout.\n\nNow I read.\n\nAll good.'
    const s = savedCoding([
      reply(
        {
          tool_calls: [
            { id: 'r1', name: 'Read a.ts', kind: 'read', status: 'succeeded' },
            { id: 'r2', name: 'Read b.ts', kind: 'read', status: 'succeeded' },
          ],
          reply_offsets: { r1: 0, r2: content.indexOf('\n\nAll') },
          subagents: [
            scout(),
            {
              id: 'deps',
              parent_id: SCOUT,
              title: 'Deps',
              tool_calls: [{ id: 'd1', name: 'npm ls', kind: 'execute', status: 'succeeded' }],
              tool_call_count: 1,
            },
          ],
        },
        content,
      ),
    ])!
    expect(s.log.map((i) => (i.kind === 'text' ? i.text.trim() : i.kind))).toEqual([
      'tool',
      'Let me scout.',
      'subagent',
      'Now I read.',
      'tool',
      'All good.',
    ])
    const log = turnLog(s)
    expect(log.answer).toBe('All good.')
    expect(log.entries.map((e) => e.kind)).toEqual(['tool', 'text', 'subagent', 'text', 'tool'])
    const sub = s.subagents[SCOUT]!
    expect(sub).toMatchObject({
      title: 'Scout the host',
      prompt: 'SCOUT-TASK',
      report: 'SCOUT-REPORT',
    })
    expect(sub.coding.tools[`m1:${SCOUT}:toolu_1`]).toMatchObject({
      title: 'uname -a',
      status: 'completed',
    })
    // Nested: after its parent's calls.
    expect(sub.coding.log).toEqual([
      { kind: 'tool', id: `m1:${SCOUT}:toolu_1` },
      { kind: 'subagent', id: 'deps' },
    ])
    expect(subagentCard(sub, false)).toMatchObject({ phase: 'done', ms: 30_000, toolCount: 4 })
  })

  it('at one place, a subagent comes before a call that started after it, and after one that started before', () => {
    const content = 'Go.'
    const at = (started: string) =>
      savedCoding([
        reply(
          {
            tool_calls: [
              { id: 'c', name: 'ls', kind: 'execute', status: 'succeeded', started_at: started },
            ],
            reply_offsets: { c: 3 },
            subagents: [scout({ reply_offset: 3 })],
          },
          content,
        ),
      ])!.log.map((i) => i.kind)
    expect(at('2026-12-09T10:00:20Z')).toEqual(['text', 'subagent', 'tool'])
    expect(at('2026-12-09T10:00:05Z')).toEqual(['text', 'tool', 'subagent'])
  })

  it('a reply with subagents and no calls is still a work log', () => {
    const s = savedCoding([reply({ subagents: [scout({ reply_offset: 0 })] }, 'Done.')])
    expect(s?.log.map((i) => i.kind)).toEqual(['subagent', 'text'])
    expect(turnLog(s!).answer).toBe('Done.')
  })
})

describe('the mode the turn runs in, and where its changes came from', () => {
  it('reads the harness’s mode name, and forgets it once the agent switches', () => {
    const applied = fold([
      wire({
        event: 'applied',
        canonical: 'ask',
        mode_id: 'default',
        mode_name: 'Manual',
        agent_mode_id: 'default',
        by: 'nasiko',
      }),
    ])
    expect(applied.mode).toMatchObject({ canonical: 'ask', modeId: 'default', modeName: 'Manual' })
    const switched = fold(
      [wire({ event: 'switched', agent_mode_id: 'plan', by: 'agent' })],
      applied,
    )
    expect(switched.mode).toMatchObject({ agentModeId: 'plan', modeName: undefined })
  })

  it('marks each changed file with its event’s source', () => {
    const file = { op: 'modify', path: 'a.ts', added: 1, removed: 0, exact: true, hunks: [] }
    const s = fold([wire({ event: 'changes', files: [file], source: 'agent' })])
    expect(s.changes['a.ts']!.source).toBe('agent')
    expect(
      fold([wire({ event: 'changes', files: [file] })]).changes['a.ts']!.source,
    ).toBeUndefined()
  })
})
