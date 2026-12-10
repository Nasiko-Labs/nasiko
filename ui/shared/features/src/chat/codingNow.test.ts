/**
 * What a running coding turn is doing now (`codingNow`, its status line) and whether it ended right after the mode
 * refused a call (`endingRefusal`), from the order of the stream's events (`CodingState.latest`).
 */
import { describe, expect, it } from 'vitest'
import {
  applyCoding,
  codingNow,
  emptyCoding,
  endingRefusal,
  type CodingEvent,
} from './codingEvents'

const fold = (events: CodingEvent[]) => events.reduce(applyCoding, emptyCoding())
const tool = (id: string, status: string, title = id): CodingEvent => ({
  kind: 'tool',
  tool: { id, kind: 'execute', title, status },
})
const thought = (text: string): CodingEvent => ({ kind: 'thought', text })
const message = (text: string): CodingEvent => ({ kind: 'message', text, final: false })
const denied = (id: string): CodingEvent => ({
  kind: 'mode',
  frame: {
    event: 'denied',
    tool_call_id: id,
    tool_kind: 'execute',
    reason: 'plan mode does not allow execute',
  },
})

describe('what a running turn is doing now', () => {
  it('is the newest call still going', () => {
    const now = codingNow(fold([tool('a', 'completed'), tool('b', 'in_progress', 'pwd')]))
    expect(now?.kind === 'tool' && now.tool.title).toBe('pwd')
  })

  it('is waiting for a person while a call waits for approval', () => {
    expect(codingNow(fold([tool('a', 'awaiting_approval')]))).toEqual({ kind: 'asking' })
  })

  it('is thinking once the agent thinks, even with an earlier call never closed', () => {
    expect(codingNow(fold([tool('a', 'in_progress'), thought('hmm')]))).toEqual({
      kind: 'thinking',
    })
  })

  it('is not known while it writes, or before it has said anything', () => {
    expect(codingNow(fold([tool('a', 'completed'), message('Done.')]))).toBeNull()
    expect(codingNow(emptyCoding())).toBeNull()
  })
})

describe('a turn that ended on a refusal', () => {
  it('is one whose last act was the refusal, a later update of the refused call included', () => {
    const s = fold([
      message('I’ll check whether Python starts.'),
      tool('a', 'pending'),
      denied('a'),
      tool('a', 'failed'),
    ])
    expect(endingRefusal(s)).toMatchObject({ kind: 'denied', toolId: 'a' })
  })

  it('is not one whose agent went on after the refusal', () => {
    expect(endingRefusal(fold([tool('a', 'pending'), denied('a'), message('Instead…')]))).toBeNull()
    expect(endingRefusal(fold([denied('a'), tool('b', 'in_progress')]))).toBeNull()
  })
})
