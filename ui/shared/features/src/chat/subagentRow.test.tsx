/**
 * A harness turn's subagents on screen: the subagent row (folded, opened, running, done, failed; a long task folded),
 * its own work nested in the turn's log and its subagents nested in it, OpenCode's delegating call drawn as such a row,
 * an approval a subagent asked for saying who asked (in the log, held open, and as a card), the harness's mode name in
 * the mode line, and changed files the agent reported itself.
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from '@tanstack/react-router'
import { render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import type { ReactNode } from 'react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { emptyTurn } from './a2aReducer'
import {
  applyCoding,
  emptyCoding,
  type CodingEvent,
  type CodingState,
  type FileDiff,
  type SubagentFacts,
} from './codingEvents'
import type { SubagentCard } from './codingLog'
import { clearCodingMemory } from './codingMemory'
import { ChangedFiles } from './components/ChangedFiles'
import { CodingActivity } from './components/CodingActivity'
import { ModeLine } from './components/ModeNotes'
import { RequestCard } from './components/RequestCard'
import { SubagentRow } from './components/SubagentRow'
import { TurnView, type TurnHandlers } from './components/TurnView'
import type { LiveTurn } from './turnRegistry'
import type { HitlDto } from './types'

afterEach(() => clearCodingMemory())

const fold = (events: CodingEvent[]): CodingState => events.reduce(applyCoding, emptyCoding())
const facts = (id: string, over: Partial<SubagentFacts> = {}): CodingEvent => ({
  kind: 'subagent',
  facts: { id, parentId: null, state: 'running', ...over },
})
const SCOUT = 'a0e85200ce4e5f5a3'

const card = (over: Partial<SubagentCard> = {}): SubagentCard => ({
  title: 'Scout the host',
  role: 'general-purpose',
  model: 'claude-test',
  phase: 'done',
  ms: 65_000,
  toolCount: 3,
  prompt: 'SCOUT-TASK: look around',
  report: 'SCOUT-REPORT: all fine',
  ...over,
})

const trigger = () => screen.getByRole('button', { name: /Scout the host/ })

describe('the subagent row', () => {
  it('starts folded: its status in words, title, role, model, time and calls', () => {
    render(<SubagentRow card={card()} />)
    const row = screen.getByTestId('subagent')
    expect(row).toHaveAttribute('data-phase', 'done')
    expect(trigger()).toHaveAttribute('aria-expanded', 'false')
    expect(trigger()).toHaveTextContent('Done')
    expect(trigger()).toHaveTextContent('general-purpose')
    expect(trigger()).toHaveTextContent('claude-test · 1m 5s · 3 tool calls')
    expect(screen.queryByTestId('subagent-prompt')).not.toBeInTheDocument()
  })

  it('opens onto its task, its own work and its report, in that order', async () => {
    render(
      <SubagentRow card={card()}>
        <p>its work</p>
      </SubagentRow>,
    )
    await userEvent.click(trigger())
    const group = screen.getByRole('group', { name: 'What Scout the host did' })
    const prompt = within(group).getByTestId('subagent-prompt')
    const work = within(group).getByText('its work')
    const report = within(group).getByTestId('subagent-report')
    expect(prompt).toHaveTextContent('SCOUT-TASK: look around')
    expect(report).toHaveTextContent('SCOUT-REPORT: all fine')
    expect(prompt.compareDocumentPosition(work) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    expect(work.compareDocumentPosition(report) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
  })

  it('spins while it runs, and says why it failed', async () => {
    const { rerender } = render(<SubagentRow card={card({ phase: 'running', ms: undefined })} />)
    expect(trigger()).toHaveTextContent('Running')
    expect(trigger().querySelector('.animate-spin')).not.toBeNull()
    expect(trigger()).toHaveTextContent('claude-test · 3 tool calls')
    rerender(<SubagentRow card={card({ phase: 'failed', error: 'model overloaded' })} />)
    expect(trigger()).toHaveTextContent('Failed')
    await userEvent.click(trigger())
    expect(screen.getByTestId('subagent-error')).toHaveTextContent('Failed: model overloaded')
  })

  it('folds a long task to its first lines until Show all', async () => {
    const long = Array.from({ length: 8 }, (_, i) => `Step ${i + 1}`).join('\n')
    render(<SubagentRow card={card({ prompt: long })} />)
    await userEvent.click(trigger())
    const show = screen.getByRole('button', { name: 'Show all' })
    expect(show).toHaveAttribute('aria-expanded', 'false')
    await userEvent.click(show)
    expect(screen.getByRole('button', { name: 'Show less' })).toHaveAttribute(
      'aria-expanded',
      'true',
    )
  })

  it('stays open while one of its calls waits for an approval', () => {
    render(<SubagentRow card={card({ phase: 'asking' })} asking />)
    expect(trigger()).toHaveAttribute('aria-expanded', 'true')
    expect(trigger()).toHaveTextContent('Waiting for approval')
  })
})

describe('subagents in the turn’s work log', () => {
  const turn = fold([
    { kind: 'message', text: 'Sending a scout.', final: false },
    facts(SCOUT, { title: 'Scout the host', role: 'general-purpose', prompt: 'SCOUT-TASK' }),
    {
      kind: 'tool',
      subagent: SCOUT,
      tool: { id: `${SCOUT}:c1`, kind: 'read', title: 'Read package.json', status: 'completed' },
    },
    facts('deps', { parentId: SCOUT, title: 'Check the dependencies', role: 'Explore' }),
    {
      kind: 'tool',
      subagent: 'deps',
      tool: { id: 'deps:c1', kind: 'execute', title: 'npm ls', status: 'in_progress' },
    },
    { kind: 'message', text: 'Every dependency resolves.', final: false, subagent: 'deps' },
  ])

  it('a subagent is a row where it started, opening onto its own work with its subagent nested in it', async () => {
    render(<CodingActivity coding={turn} running />)
    const log = screen.getByTestId('coding-activity')
    expect(within(log).getByText('Sending a scout.')).toBeInTheDocument()
    expect(within(log).getAllByTestId('subagent')).toHaveLength(1)
    await userEvent.click(within(log).getByRole('button', { name: /Scout the host/ }))
    const scout = screen.getByRole('group', { name: 'What Scout the host did' })
    expect(within(scout).getByTestId('tool-call')).toHaveTextContent('Read package.json')
    const deps = within(scout).getByTestId('subagent')
    expect(deps).toHaveAttribute('data-phase', 'running')
    await userEvent.click(within(deps).getByRole('button', { name: /Check the dependencies/ }))
    const nested = screen.getByRole('group', { name: 'What Check the dependencies did' })
    expect(within(nested).getByTestId('tool-call')).toHaveTextContent('Running npm ls')
    expect(within(nested).getByText('Every dependency resolves.')).toBeInTheDocument()
  })

  it('once the turn is over, a subagent still said to run no longer spins', () => {
    render(<CodingActivity coding={turn} running={false} />)
    expect(screen.getByTestId('subagent')).toHaveAttribute('data-phase', 'unknown')
  })

  it('an OpenCode call that delegates is a subagent’s card, with no work of its own', async () => {
    const s = fold([
      {
        kind: 'tool',
        tool: {
          id: 'call_task',
          kind: 'think',
          title: 'task',
          status: 'completed',
          delegation: { description: 'Find the router', agent: 'explore' },
          output: 'It is in src/router.ts.',
        },
      },
    ])
    render(<CodingActivity coding={s} running={false} />)
    expect(screen.queryByTestId('tool-call')).not.toBeInTheDocument()
    const row = screen.getByTestId('subagent')
    expect(row).toHaveAttribute('data-phase', 'done')
    expect(within(row).getByRole('button', { name: /Find the router/ })).toHaveTextContent(
      'explore',
    )
    await userEvent.click(within(row).getByRole('button', { name: /Find the router/ }))
    expect(screen.getByTestId('subagent-report')).toHaveTextContent('It is in src/router.ts.')
  })
})

/** RequestCard links the agent (AgentLink needs the query client and a router). */
async function renderInApp(ui: ReactNode, find: string | RegExp) {
  const client = new QueryClient({ defaultOptions: { queries: { retry: false } } })
  const router = createRouter({
    routeTree: createRootRoute({ component: () => <>{ui}</> }),
    history: createMemoryHistory({ initialEntries: ['/'] }),
  })
  render(
    <QueryClientProvider client={client}>
      <RouterProvider router={router} />
    </QueryClientProvider>,
  )
  await screen.findByTestId(find)
}

const handlers = (): TurnHandlers => ({
  viewTrace: vi.fn(),
  refresh: vi.fn(),
  runAgain: vi.fn(),
  saveAgain: vi.fn(),
  discard: vi.fn(),
  tryAgain: vi.fn(),
  editMessage: vi.fn(),
  requests: {
    resolve: vi.fn().mockResolvedValue({ id: 'h1', status: 'resolved' }),
    cancel: vi.fn().mockResolvedValue({ id: 'h1', status: 'canceled' }),
    onDone: vi.fn(),
  },
})

describe('an approval a subagent asked for', () => {
  const asking = fold([
    { kind: 'mode', frame: { event: 'applied', canonical: 'ask', by: 'nasiko' } },
    facts(SCOUT, { title: 'Scout the host', state: 'requires_action' }),
    {
      kind: 'tool',
      subagent: SCOUT,
      tool: {
        id: `${SCOUT}:c2`,
        kind: 'execute',
        title: 'uname -a',
        status: 'awaiting_approval',
        args: { view: 'command', cmd: 'uname -a' },
      },
    },
    {
      kind: 'approval',
      approval: {
        hitlId: 'h1',
        toolId: `${SCOUT}:c2`,
        status: 'pending',
        subagent: SCOUT,
        askedBy: { id: SCOUT, title: 'Scout the host' },
      },
    },
  ])
  const question = {
    kind: 'acp_tool_permission',
    tool_name: 'uname -a',
    subagent: { id: SCOUT, title: 'Scout the host' },
  }

  it('sits in the subagent’s open row, saying who asked', async () => {
    const live: LiveTurn = {
      id: 't1',
      sessionId: 's',
      agentId: 'harness-agent',
      userText: 'check the host',
      phase: 'streaming',
      startedAt: 0,
      idle: false,
      stopped: false,
      finalized: false,
      error: null,
      saved: null,
      pendingSave: null,
      frames: [],
      chatMode: 'direct',
      coding: true,
      operation: 'send',
      attempt: 'send',
      state: {
        ...emptyTurn(),
        taskId: 'task-1',
        taskState: 'input_required',
        coding: asking,
        request: { id: 'h1', kind: 'tool_approval', question },
      },
    }
    await renderInApp(
      <TurnView
        turn={{ key: 't', user: null, replies: [], requests: [], live }}
        latest
        agentName="Claude Code sessions"
        agentId="harness-agent"
        sessionId="s"
        now={0}
        status={null}
        handlers={handlers()}
        harness="Claude Code"
      />,
      'approval-row',
    )
    const scout = screen.getByTestId('subagent')
    expect(within(scout).getByRole('button', { name: /Scout the host/ })).toHaveAttribute(
      'aria-expanded',
      'true',
    )
    const row = within(scout).getByTestId('approval-row')
    expect(within(row).getByTestId('asked-by')).toHaveTextContent('Asked by Scout the host')
    expect(screen.queryByTestId('request-card')).not.toBeInTheDocument()
  })

  it('as a card, says who asked from the stored question', async () => {
    const request: HitlDto = {
      id: 'h9',
      kind: 'tool_approval',
      status: 'pending',
      resume_status: 'not_started',
      question,
      human_response: null,
      execution: {
        origin: 'coding_agent',
        agent_id: 'a1',
        task_id: null,
        context_id: 's1',
        chat_session_id: 's1',
        maf_execution_id: null,
        maf_step_index: null,
      },
      allowed_actions: ['approve', 'reject', 'cancel'],
      expires_at: '2026-12-10T00:00:00Z',
      created_at: '2026-12-09T00:00:00Z',
      resolved_at: null,
    }
    await renderInApp(
      <RequestCard
        request={request}
        agentName="Claude Code sessions"
        actions={handlers().requests}
      />,
      'request-card',
    )
    expect(screen.getByTestId('asked-by')).toHaveTextContent('Asked by Scout the host')
  })
})

describe('the mode line and changed files', () => {
  it('names the harness’s own mode, with the level it counts as; without a name, the level', () => {
    const { rerender } = render(
      <ModeLine
        mode={{ canonical: 'ask', agentModeId: 'default', modeName: 'Manual', by: 'nasiko' }}
      />,
    )
    expect(screen.getByTestId('mode-line')).toHaveTextContent('Manual')
    expect(screen.getByTestId('mode-line')).toHaveTextContent('Counts as Ask mode')
    expect(screen.getByTestId('mode-line')).not.toHaveTextContent('“default”')
    rerender(<ModeLine mode={{ canonical: 'ask', agentModeId: 'default', by: 'nasiko' }} />)
    expect(screen.getByTestId('mode-line')).toHaveTextContent('Ask mode')
    expect(screen.getByTestId('mode-line')).toHaveTextContent('“default” mode')
  })

  const file = (path: string, source?: string): FileDiff => ({
    op: 'modify',
    path,
    added: 1,
    removed: 0,
    exact: true,
    hunks: [],
    source,
  })

  it('says when the agent reported the changes itself (no git repository)', () => {
    const { rerender } = render(
      <ChangedFiles files={[file('a.ts', 'agent'), file('b.ts', 'agent')]} />,
    )
    expect(screen.getByTestId('changes-from-agent')).toHaveTextContent(
      'Reported by the agent (no git repository)',
    )
    rerender(<ChangedFiles files={[file('a.ts', 'agent'), file('b.ts', 'git')]} />)
    expect(screen.queryByTestId('changes-from-agent')).not.toBeInTheDocument()
    rerender(<ChangedFiles files={[file('a.ts')]} />)
    expect(screen.queryByTestId('changes-from-agent')).not.toBeInTheDocument()
  })
})
