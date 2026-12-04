import { describe, expect, it } from 'vitest'
import { toolCallsToSteps } from './recorded'

describe('recorded sub_tasks', () => {
  it('carries execution_id and sub_tasks from stored calls', () => {
    const r = toolCallsToSteps({
      coding_agent: {
        capture_policy: 'content',
        tool_calls: [
          {
            id: 'p1',
            name: 'run_dynamic_workflow',
            status: 'succeeded',
            execution_id: 'exec-1',
            sub_tasks: [
              { step_index: 1, agent: 'beta', status: 'failed' },
              { step_index: 0, agent: 'alpha', status: 'success', duration_ms: 7, input_tokens: 3 },
              { agent: 'bad' },
            ],
          },
          { id: 'c2', name: 'web_search', status: 'succeeded' },
        ],
      },
    })
    expect(r?.steps[0].executionId).toBe('exec-1')
    expect(r?.steps[0].subTasks).toEqual([
      {
        stepIndex: 0,
        agent: 'alpha',
        status: 'success',
        executionId: 'exec-1',
        durationMs: 7,
        inputTokens: 3,
        outputTokens: undefined,
      },
      {
        stepIndex: 1,
        agent: 'beta',
        status: 'failed',
        executionId: 'exec-1',
        durationMs: undefined,
        inputTokens: undefined,
        outputTokens: undefined,
      },
    ])
    expect(r?.steps[1].subTasks).toBeUndefined()
    expect(r?.steps[1].executionId).toBeUndefined()
  })
})
