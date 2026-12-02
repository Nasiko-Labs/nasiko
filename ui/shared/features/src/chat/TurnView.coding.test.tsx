/**
 * A coding turn in the turn view: "Starting Codex…" while its session's sandbox starts, its thinking collapsed, its
 * warnings under the turn, and the failures that name the harness and offer Retry only when it may work.
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from '@tanstack/react-router'
import { render, screen } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import type { ReactNode } from 'react'
import { describe, expect, it, vi } from 'vitest'
import { emptyTurn, type TurnState } from './a2aReducer'
import { TurnView, type TurnHandlers } from './components/TurnView'
import { emptyCoding } from './codingEvents'
import { ChatError, dispatchError, turnFailure } from './errors'
import type { LiveTurn } from './turnRegistry'

async function renderInApp(ui: ReactNode) {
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
  await screen.findByTestId('turn')
}

const handlers = (): TurnHandlers => ({
  viewTrace: vi.fn(),
  refresh: vi.fn(),
  runAgain: vi.fn(),
  saveAgain: vi.fn(),
  discard: vi.fn(),
  tryAgain: vi.fn(),
  editMessage: vi.fn(),
  requests: { resolve: vi.fn(), cancel: vi.fn(), onDone: vi.fn() },
})

const liveTurn = (
  over: Omit<Partial<LiveTurn>, 'state'> & { state?: Partial<TurnState> } = {},
): LiveTurn => ({
  id: 't1',
  sessionId: 's',
  agentId: 'harness-agent',
  userText: 'fix the date helper',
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
  ...over,
  state: { ...emptyTurn(), taskId: 'task-1', taskState: 'working', ...over.state },
})

const show = (live: LiveTurn, h: TurnHandlers = handlers(), harness?: string) =>
  renderInApp(
    <TurnView
      turn={{ key: 't', user: null, replies: [], requests: [], live }}
      latest
      agentName="Codex sessions"
      agentId="harness-agent"
      sessionId="s"
      now={0}
      status={null}
      handlers={h}
      harness={harness}
    />,
  )

describe('a coding turn waiting for its sandbox', () => {
  it('says "Starting Codex…" with the harness’s name', async () => {
    await show(liveTurn({ state: { sandbox: 'starting' } }), handlers(), 'Codex')
    expect(screen.getByText('Starting Codex…')).toBeInTheDocument()
  })

  it('says "Starting the session…" when the page doesn’t know the harness', async () => {
    await show(liveTurn({ state: { sandbox: 'starting' } }))
    expect(screen.getByText('Starting the session…')).toBeInTheDocument()
  })

  it('waits for the agent as before once the sandbox is up', async () => {
    await show(liveTurn(), handlers(), 'Codex')
    expect(screen.getByText('Waiting for Codex sessions…')).toBeInTheDocument()
    expect(screen.queryByText('Starting Codex…')).toBeNull()
  })
})

describe('a coding turn’s thinking and warnings', () => {
  it('keeps the thinking collapsed under "Thinking" until opened', async () => {
    const coding = { ...emptyCoding(), thoughts: 'Reading src/date.ts first.' }
    await show(liveTurn({ state: { coding } }), handlers(), 'Codex')
    const toggle = screen.getByRole('button', { name: 'Thinking' })
    expect(toggle).toHaveAttribute('aria-expanded', 'false')
    expect(screen.queryByText('Reading src/date.ts first.')).toBeNull()
    await userEvent.click(toggle)
    expect(await screen.findByText('Reading src/date.ts first.')).toBeInTheDocument()
  })

  it('shows the streamed reply and a warning as a quiet line under the turn', async () => {
    const coding = {
      ...emptyCoding(),
      reply: 'It already converts to UTC.',
      warnings: [
        { code: 'changes_incomplete', message: 'The list of changed files may be out of date.' },
      ],
    }
    await show(liveTurn({ state: { coding } }), handlers(), 'Codex')
    expect(screen.getByText('It already converts to UTC.')).toBeInTheDocument()
    expect(screen.getByTestId('turn-warnings')).toHaveTextContent(
      'The list of changed files may be out of date.',
    )
  })
})

describe('a coding turn that failed', () => {
  const failedTurn = (error: ChatError) => liveTurn({ phase: 'error', finalized: true, error })

  it('a session limit names the harness and offers Retry, with no agent logs', async () => {
    const h = handlers()
    const error = turnFailure(
      { code: 'session_limit', message: 'in use', retryable: true },
      'in use',
    )
    await show(failedTurn(error), h, 'Codex')
    expect(screen.getByText('All your running Codex sessions are busy.')).toBeInTheDocument()
    expect(
      screen.getByText(/Wait for a turn to finish or stop one, then send again\./),
    ).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: 'Retry' }))
    expect(h.runAgain).toHaveBeenCalledOnce()
    expect(screen.queryByRole('link', { name: 'Agent logs' })).toBeNull()
    expect(screen.queryByRole('button', { name: 'Run again' })).toBeNull()
  })

  it('"not configured" shows the server’s reason and no Retry', async () => {
    const error = turnFailure(
      { code: 'not_configured', message: 'set AGENT_JWT_SECRET', retryable: false },
      'set AGENT_JWT_SECRET',
    )
    await show(failedTurn(error), handlers(), 'Codex')
    expect(screen.getByTestId('error-notice-reason')).toHaveTextContent('set AGENT_JWT_SECRET')
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull()
  })

  it('sessions turned off offer nothing to press', async () => {
    const error = dispatchError(403, { error: { code: -32610, message: 'off' } })
    await show(failedTurn(error), handlers(), 'Codex')
    expect(screen.getByText('Coding sessions are turned off on this server.')).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Retry' })).toBeNull()
  })

  it('an agent failure the server says won’t work again offers Refresh status only', async () => {
    const error = turnFailure({ code: 'agent_error', message: 'bad', retryable: false }, 'bad')
    await show(failedTurn(error), handlers(), 'Codex')
    expect(screen.getByText('The agent reported an error.')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Refresh status' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: 'Run again' })).toBeNull()
  })
})
