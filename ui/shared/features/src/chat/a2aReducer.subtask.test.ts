import { describe, expect, it } from 'vitest'
import { emptyTurn, reduceSseEvent, type TurnState } from './a2aReducer'

type Json = Record<string, unknown>

const statusFrame = (data: Json): Json => ({
  jsonrpc: '2.0',
  id: '1',
  result: { kind: 'status-update', status: { state: 'working', message: { parts: [{ data }] } } },
})

const call = statusFrame({ type: 'tool_call', tool: 'run_dynamic_workflow', id: 'p1', turn: 1 })
const result = (over: Json = {}) =>
  statusFrame({
    type: 'tool_result',
    tool: 'run_dynamic_workflow',
    id: 'p1',
    turn: 1,
    success: true,
    execution_id: 'exec-1',
    ...over,
  })
const sub = (over: Json): Json =>
  statusFrame({
    type: 'sub_task',
    parent_id: 'p1',
    turn: 1,
    execution_id: 'exec-1',
    step_index: 0,
    agent: 'alpha',
    status: 'started',
    ...over,
  })

const run = (frames: Json[]): TurnState =>
  frames.reduce(
    (s, f) => reduceSseEvent(s, { event: 'message', data: JSON.stringify(f) }).state,
    emptyTurn(),
  )

describe('sub_task nesting', () => {
  it('started then success upserts one lane with usage', () => {
    const s = run([
      call,
      sub({}),
      sub({ status: 'success', duration_ms: 1200, input_tokens: 10, output_tokens: 5 }),
      result(),
    ])
    expect(s.steps).toHaveLength(1)
    expect(s.steps[0].executionId).toBe('exec-1')
    expect(s.steps[0].subTasks).toEqual([
      {
        stepIndex: 0,
        agent: 'alpha',
        status: 'success',
        executionId: 'exec-1',
        durationMs: 1200,
        inputTokens: 10,
        outputTokens: 5,
      },
    ])
  })

  it('records a failed lane beside a running one, ordered by step_index', () => {
    const s = run([
      call,
      sub({ step_index: 1, agent: 'beta' }),
      sub({}),
      sub({ step_index: 1, agent: 'beta', status: 'failed' }),
    ])
    expect(s.steps[0].subTasks?.map((t) => [t.stepIndex, t.status])).toEqual([
      [0, 'started'],
      [1, 'failed'],
    ])
  })

  it('a late started never downgrades an earlier finish', () => {
    const s = run([call, sub({ status: 'success', duration_ms: 5 }), sub({})])
    expect(s.steps[0].subTasks?.[0]).toMatchObject({ status: 'success', durationMs: 5 })
  })

  it('working events collect tools in order without repeats', () => {
    const s = run([
      call,
      sub({}),
      sub({ status: 'working', tool: 'web_search' }),
      sub({ status: 'working', tool: 'usda' }),
      sub({ status: 'working', tool: 'web_search' }),
    ])
    expect(s.steps[0].subTasks?.[0]).toMatchObject({
      status: 'working',
      tools: ['web_search', 'usda'],
    })
  })

  it('a late working never reopens a finished lane but keeps its tools', () => {
    const s = run([
      call,
      sub({ status: 'working', tool: 'usda' }),
      sub({ status: 'success', duration_ms: 7 }),
      sub({ status: 'working', tool: 'late' }),
    ])
    expect(s.steps[0].subTasks?.[0]).toMatchObject({ status: 'success', durationMs: 7 })
    expect(s.steps[0].subTasks?.[0].tools).toContain('usda')
  })

  it('a late started/working keeps the finished lane token totals', () => {
    const s = run([
      call,
      sub({ status: 'success', input_tokens: 10, output_tokens: 5 }),
      sub({ input_tokens: 0, output_tokens: 0 }),
      sub({ status: 'working', tool: 'late', input_tokens: 0, output_tokens: 0 }),
    ])
    expect(s.steps[0].subTasks?.[0]).toMatchObject({
      status: 'success',
      inputTokens: 10,
      outputTokens: 5,
      tools: ['late'],
    })
  })

  it('ignores an unknown parent', () => {
    const s = run([call, sub({ parent_id: 'nope' })])
    expect(s.steps[0].subTasks).toBeUndefined()
  })

  it('ignores a malformed status', () => {
    const s = run([call, sub({ status: 'weird' })])
    expect(s.steps[0].subTasks).toBeUndefined()
  })
})
