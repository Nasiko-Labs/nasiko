import { describe, expect, it } from 'vitest'
import { savedParallelSteps } from './recorded'

describe('savedParallelSteps', () => {
  it('rebuilds one parallel step per execution from saved sub_tasks', () => {
    const steps = savedParallelSteps({
      sub_tasks: [
        { execution_id: 'e1', step_index: 1, agent: 'paper', status: 'success', duration_ms: 900 },
        { execution_id: 'e1', step_index: 0, agent: 'legal-agent', status: 'failed' },
      ],
    })
    expect(steps).toHaveLength(1)
    expect(steps[0]).toMatchObject({
      name: 'run_dynamic_workflow',
      executionId: 'e1',
      status: 'error',
    })
    expect(steps[0]!.subTasks?.map((s) => s.agent)).toEqual(['legal-agent', 'paper'])
  })

  it('returns nothing for rows without saved lanes', () => {
    expect(savedParallelSteps(null)).toEqual([])
    expect(savedParallelSteps({ sub_tasks: 'x' })).toEqual([])
    expect(savedParallelSteps({ sub_tasks: [{ step_index: 0, status: 'bogus' }] })).toEqual([])
  })

  it('rebuilds saved built-in tool calls as tool steps, skipping malformed ones', () => {
    const steps = savedParallelSteps({
      builtin_tools: [
        { name: 'insights_pg_query', success: true, duration_ms: 40 },
        { name: 'cp_deploy_agent', success: false },
        { success: true },
      ],
    })
    expect(steps.map((s) => [s.kind, s.name, s.status, s.durationMs])).toEqual([
      ['tool', 'insights_pg_query', 'ok', 40],
      ['tool', 'cp_deploy_agent', 'error', undefined],
    ])
  })
})
