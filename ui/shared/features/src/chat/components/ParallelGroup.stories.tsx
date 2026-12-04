// The parallel tasks under a run_dynamic_workflow tool row: running, done, and one failed.
import type { Meta, StoryObj } from '@storybook/react-vite'
import { expect } from 'storybook/test'
import type { SubTask } from '../a2aReducer'
import { ParallelGroup } from './ParallelGroup'

const meta: Meta = { title: 'Chat/ParallelGroup' }
export default meta

const EXEC = '3f2a9c1e-0000-4000-8000-000000000001'
const t = (stepIndex: number, agent: string, over: Partial<SubTask> = {}): SubTask => ({
  stepIndex,
  agent,
  status: 'started',
  executionId: EXEC,
  ...over,
})

const shot =
  (name: string): StoryObj['play'] =>
  async ({ canvasElement }) => {
    const el = canvasElement.querySelector('[data-testid="parallel-group"]') as HTMLElement
    await expect(el).toBeTruthy()
    const { page } = await import('vitest/browser')
    await page.elementLocator(el).screenshot({ path: `__screenshots__/parallel-${name}.png` })
  }

const Frame = ({ tasks }: { tasks: SubTask[] }) => (
  <div className="max-w-md">
    <ParallelGroup tasks={tasks} executionId={EXEC} />
  </div>
)

export const Running: StoryObj = {
  render: () => <Frame tasks={[t(0, 'research'), t(1, 'billing'), t(2, 'shipping')]} />,
  play: shot('running'),
}

export const Done: StoryObj = {
  render: () => (
    <Frame
      tasks={[
        t(0, 'research', {
          status: 'success',
          durationMs: 2400,
          inputTokens: 812,
          outputTokens: 140,
        }),
        t(1, 'billing', {
          status: 'success',
          durationMs: 1800,
          inputTokens: 401,
          outputTokens: 96,
        }),
      ]}
    />
  ),
  play: shot('done'),
}

export const WithTools: StoryObj = {
  render: () => (
    <Frame
      tasks={[
        t(0, 'nutrition-agent', { status: 'working', tools: ['usda', 'open_food_facts'] }),
        t(1, 'paper', {
          status: 'success',
          durationMs: 3100,
          inputTokens: 950,
          outputTokens: 210,
          tools: ['arxiv_search', 'semantic_scholar'],
        }),
      ]}
    />
  ),
  play: shot('with-tools'),
}

export const OneFailed: StoryObj = {
  render: () => (
    <Frame
      tasks={[
        t(0, 'research', {
          status: 'success',
          durationMs: 2400,
          inputTokens: 812,
          outputTokens: 140,
        }),
        t(1, 'billing', { status: 'failed', durationMs: 900 }),
        t(2, 'shipping'),
      ]}
    />
  ),
  play: shot('one-failed'),
}
