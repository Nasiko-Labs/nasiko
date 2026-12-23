/** Built-in orchestrator tools (`tool` key on the wire) are tools in Activity, never agents. */
import { describe, expect, it } from 'vitest'
import { dataPart, status } from '@nasiko/mocks/chat'
import { emptyTurn, reduceSseEvent, type TurnState } from './a2aReducer'
import { agentsAsked, statusLine, toolActivity } from './activity'
import { copy } from './copy'

const frame = (s: TurnState, data: Record<string, unknown>) =>
  reduceSseEvent(s, {
    event: 'message',
    data: JSON.stringify(status('TASK_STATE_WORKING', [dataPart(data)])),
  }).state

describe('tool steps in a routed turn', () => {
  const s = [
    { type: 'tool_call', tool: 'tool_spec_list', turn: 1, message: '' },
    { type: 'tool_result', tool: 'tool_spec_list', turn: 1, success: true, result: 'ok' },
    { type: 'tool_call', tool: 'insights_pg_query', turn: 2, message: '' },
  ].reduce(frame, emptyTurn())

  it('are not agents', () => {
    expect(agentsAsked(s)).toEqual([])
    expect(s.steps.every((x) => x.kind === 'tool')).toBe(true)
  })

  it('get a row each, with their own summary', () => {
    expect(toolActivity(s.steps, false).map((r) => [r.name, r.summary])).toEqual([
      ['tool_spec_list', 'completed'],
      ['insights_pg_query', 'running'],
    ])
  })

  it('read "Using …" on the status line, not "Asking"', () => {
    expect(statusLine(s)).toEqual({ kind: 'using', tool: 'insights_pg_query' })
    expect(copy.statusUsing('insights_pg_query')).toBe('Using insights_pg_query…')
  })
})

describe('activity label', () => {
  it('counts agents and tools apart', () => {
    expect(copy.activity(2)).toBe('Activity · 2 agents')
    expect(copy.activity(0, 2)).toBe('Activity · 2 tools')
    expect(copy.activity(0, 1)).toBe('Activity · 1 tool')
    expect(copy.activity(1, 2)).toBe('Activity · 1 agent · 2 tools')
  })
})
