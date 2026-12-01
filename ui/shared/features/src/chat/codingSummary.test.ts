import { describe, expect, it } from 'vitest'
import { applyCoding, emptyCoding, type CodingEvent, type CodingState } from './codingEvents'
import { summarize } from './codingSummary'

const fold = (events: CodingEvent[]): CodingState => events.reduce(applyCoding, emptyCoding())
const file = (path: string, added: number, removed: number) => ({
  op: 'modify' as const,
  path,
  added,
  removed,
  exact: true,
  hunks: [],
})
const tool = (id: string, over: Record<string, unknown> = {}): CodingEvent => ({
  kind: 'tool',
  tool: { id, ...over },
})

describe('summarize', () => {
  it('has nothing to say of a turn that did nothing', () => {
    expect(summarize(emptyCoding())).toEqual({
      files: [],
      added: 0,
      removed: 0,
      commands: [],
      failedCommands: 0,
      calls: 0,
      failedCalls: 0,
    })
  })

  it('totals the files changed', () => {
    const s = summarize(
      fold([
        { kind: 'changes', files: [file('a.rs', 3, 1), file('b.rs', 2, 5)], removed: [] },
        { kind: 'changes', files: [file('a.rs', 10, 0)], removed: [] },
      ]),
    )
    expect(s.files).toEqual([
      { path: 'a.rs', added: 10, removed: 0 },
      { path: 'b.rs', added: 2, removed: 5 },
    ])
    expect([s.added, s.removed]).toEqual([12, 5])
  })

  it('counts a file no longer changed out', () => {
    const s = summarize(
      fold([
        { kind: 'changes', files: [file('a.rs', 3, 1), file('b.rs', 2, 5)], removed: [] },
        { kind: 'changes', files: [], removed: ['a.rs'] },
      ]),
    )
    expect(s.files.map((f) => f.path)).toEqual(['b.rs'])
  })

  it('lists the commands that ran and which failed', () => {
    const s = summarize(
      fold([
        tool('c1', {
          kind: 'execute',
          title: 'Run tests',
          status: 'completed',
          args: { view: 'command', cmd: 'cargo test\n--all' },
        }),
        tool('c2', { kind: 'execute', title: 'Deploy', status: 'failed' }),
        tool('c3', { kind: 'edit', title: 'Edit a.rs', status: 'completed' }),
      ]),
    )
    expect(s.commands).toEqual([
      { id: 'c1', text: 'cargo test', failed: false },
      { id: 'c2', text: 'Deploy', failed: true },
    ])
    expect(s.failedCommands).toBe(1)
    expect([s.calls, s.failedCalls]).toEqual([3, 1])
  })

  it('counts a refused or canceled call as failed', () => {
    const s = summarize(
      fold([
        tool('a', { status: 'rejected' }),
        tool('b', { status: 'canceled' }),
        tool('c', { status: 'expired' }),
        tool('d', { status: 'completed' }),
      ]),
    )
    expect(s.failedCalls).toBe(3)
  })
})
