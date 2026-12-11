/**
 * The agent map's entries: every subagent (and OpenCode delegation) a session's turns launched, once each, those at work
 * first; the chip's words; the turn labels.
 */
import { describe, expect, it } from 'vitest'
import {
  agentCounts,
  agentEntries,
  atWork,
  chipText,
  severalTurns,
  taskCard,
  taskPhase,
  turnLabel,
  type MapTurn,
} from './agentMap'
import { applyCoding, emptyCoding, type CodingEvent, type SubagentFacts } from './codingEvents'

const facts = (id: string, over: Partial<SubagentFacts> = {}): CodingEvent => ({
  kind: 'subagent',
  facts: { id, parentId: null, state: 'running', title: `Agent ${id}`, ...over },
})
const turn = (key: string, events: CodingEvent[], live = true): MapTurn => ({
  key,
  text: `Message ${key}`,
  coding: events.reduce(applyCoding, emptyCoding()),
  live,
})

describe('the agent map’s entries', () => {
  it('lists those at work first (waiting for approval, then running), then the rest, newest turn first', () => {
    const entries = agentEntries([
      turn('t1', [facts('done', { state: 'idle', stopReason: 'end_turn' }), facts('run')]),
      turn('t2', [
        facts('ask', { state: 'requires_action' }),
        facts('new-done', { state: 'idle' }),
      ]),
    ])
    expect(entries.map((e) => e.key)).toEqual(['ask', 'run', 'new-done', 'done'])
    expect(entries.map((e) => e.card.phase)).toEqual(['asking', 'running', 'done', 'done'])
    expect(entries.filter(atWork).map((e) => e.key)).toEqual(['ask', 'run'])
  })

  it('reads a subagent of a turn that is over, with no phase running, as ended', () => {
    const [entry] = agentEntries([turn('t1', [facts('a')], false)])
    expect(entry!.card.phase).toBe('unknown')
  })

  it('lists a subagent once: by the turn that launched it, with the later turn’s word on it', () => {
    const entries = agentEntries([
      turn('t1', [facts('a', { title: 'Old title' })]),
      turn('t2', [facts('a', { title: 'New title', state: 'idle' })]),
    ])
    expect(entries).toHaveLength(1)
    expect(entries[0]).toMatchObject({ turnKey: 't1', turnText: 'Message t1' })
    expect(entries[0]!.card).toMatchObject({ title: 'New title', phase: 'done' })
  })

  it('says which subagent started a nested one, and lists OpenCode’s delegations', () => {
    const entries = agentEntries([
      turn('t1', [
        facts('parent', { title: 'Scout' }),
        facts('child', { parentId: 'parent', title: 'Deps' }),
        {
          kind: 'tool',
          tool: {
            id: 'call-1',
            status: 'completed',
            delegation: { agent: 'explore', description: 'Look' },
          },
        },
      ]),
    ])
    const child = entries.find((e) => e.key === 'child')
    expect(child).toMatchObject({ kind: 'subagent', parentTitle: 'Scout' })
    const call = entries.find((e) => e.kind === 'delegation')
    expect(call).toMatchObject({ key: 'call:call-1', card: { title: 'Look', phase: 'done' } })
  })

  it('counts them for the chip', () => {
    const entries = agentEntries([
      turn('t1', [
        facts('a'),
        facts('b'),
        facts('c', { state: 'requires_action' }),
        facts('d', { state: 'idle' }),
      ]),
    ])
    const counts = agentCounts(entries)
    expect(counts).toEqual({ total: 4, running: 2, asking: 1 })
    expect(chipText(counts)).toBe('4 agents · 2 running · 1 needs approval')
    expect(chipText({ total: 1, running: 0, asking: 0 })).toBe('1 agent')
    expect(severalTurns(entries)).toBe(false)
    // A paused background command says so, and is neither at work nor counted as running.
    expect(taskPhase({ state: 'paused' }, true)).toBe('paused')
    expect(atWork({ card: taskCard({ id: 'p', state: 'paused' }, true) })).toBe(false)
  })

  it('names a turn by the start of its message, on one line', () => {
    expect(turnLabel('Fix   the\nbuild')).toBe('Fix the build')
    expect(turnLabel('x'.repeat(80))).toMatch(/^x+…$/)
    expect(turnLabel('x'.repeat(80)).length).toBeLessThanOrEqual(48)
  })
})
