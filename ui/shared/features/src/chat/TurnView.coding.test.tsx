/**
 * A coding turn in the turn view: "Starting Codex…" while its session's sandbox starts, its thinking collapsed, its
 * warnings under the turn, the failures that name the harness and offer Retry only when it may work, its timer row
 * folding its work log, the live activity row, an approval drawn in its call's place, and the calls a reply was saved
 * with after a reload.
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
import { emptyTurn, type TurnState } from './a2aReducer'
import { TurnView, type TurnHandlers } from './components/TurnView'
import { TurnTimer } from './components/TurnTimer'
import {
  applyCoding,
  emptyCoding,
  type CodingEvent,
  type CodingState,
  type CodingTool,
} from './codingEvents'
import { clearCodingMemory } from './codingMemory'
import { copy } from './copy'
import { ChatError, dispatchError, turnFailure } from './errors'
import type { DisplayTurn } from './turnModel'
import type { LiveTurn } from './turnRegistry'
import type { ChatMessage, HitlDto } from './types'

afterEach(() => clearCodingMemory())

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
  requests: {
    resolve: vi.fn().mockResolvedValue({ id: 'h1', status: 'resolved' }),
    cancel: vi.fn().mockResolvedValue({ id: 'h1', status: 'canceled' }),
    onDone: vi.fn(),
  },
})

/** Whether `a` comes before `b` in the page. */
const before = (a: HTMLElement, b: HTMLElement) =>
  !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING)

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

const showTurn = (
  turn: Partial<DisplayTurn<LiveTurn>>,
  { h = handlers(), harness, now = 0 }: { h?: TurnHandlers; harness?: string; now?: number } = {},
) =>
  renderInApp(
    <TurnView
      turn={{ key: 't', user: null, replies: [], requests: [], ...turn }}
      latest
      agentName="Codex sessions"
      agentId="harness-agent"
      sessionId="s"
      now={now}
      status={null}
      handlers={h}
      harness={harness}
    />,
  )

const show = (live: LiveTurn, h: TurnHandlers = handlers(), harness?: string) =>
  showTurn({ live }, { h, harness })

describe('a coding turn waiting for its sandbox', () => {
  it('says "Starting Codex…" with the harness’s name', async () => {
    await show(liveTurn({ state: { sandbox: 'starting' } }), handlers(), 'Codex')
    expect(screen.getByText('Starting Codex…')).toBeInTheDocument()
  })

  it('says "Starting the session…" when the page doesn’t know the harness', async () => {
    await show(liveTurn({ state: { sandbox: 'starting' } }))
    expect(screen.getByText('Starting the session…')).toBeInTheDocument()
  })

  it('says it is working once the sandbox is up and nothing more is known', async () => {
    await show(liveTurn(), handlers(), 'Codex')
    expect(screen.getByTestId('turn-working')).toHaveTextContent(copy.coding.nowWorking)
    expect(screen.queryByText('Starting Codex…')).toBeNull()
  })
})

describe('a coding turn’s thinking and warnings', () => {
  it('keeps the thinking collapsed under "Thought", in its place, until opened', async () => {
    const events: CodingEvent[] = [
      { kind: 'thought', text: 'Reading src/date.ts first.' },
      { kind: 'tool', tool: { id: 'c1', kind: 'read', status: 'completed' } },
    ]
    const coding = events.reduce(applyCoding, emptyCoding())
    await show(liveTurn({ state: { coding } }), handlers(), 'Codex')
    const toggle = screen.getByRole('button', { name: 'Thought' })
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
      screen.getByText(
        /Stop a running turn, or suspend a session from its header, then try again\./,
      ),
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

describe('a running coding turn’s activity row', () => {
  const running = (over: Partial<CodingState>) =>
    liveTurn({ state: { coding: { ...emptyCoding(), ...over } } })
  const call = (status: string) => ({
    call_1: { id: 'call_1', kind: 'execute', title: 'pwd; ls -a', status },
  })

  it('stays under the reply once it starts, naming the command that runs', async () => {
    await show(
      running({
        reply: 'I’ll check the workspace.',
        tools: call('in_progress'),
        order: ['call_1'],
        latest: 'tool',
      }),
      handlers(),
      'Codex',
    )
    expect(screen.getByText('I’ll check the workspace.')).toBeInTheDocument()
    expect(screen.getByTestId('turn-working')).toHaveTextContent('Running pwd; ls -a')
  })

  it('says it waits for the person while a call waits for approval', async () => {
    await show(
      running({ tools: call('awaiting_approval'), order: ['call_1'], latest: 'tool' }),
      handlers(),
      'Codex',
    )
    expect(screen.getByTestId('turn-working')).toHaveTextContent(copy.coding.nowAsking)
  })

  it('says Thinking while the agent thinks, under the end of its thinking', async () => {
    await show(
      running({ thoughts: '**Plan**\none\ntwo\nthree\nfour\nfive', latest: 'thought' }),
      handlers(),
      'Codex',
    )
    expect(screen.getByTestId('turn-working')).toHaveTextContent(copy.coding.nowThinking)
    expect(screen.getByTestId('turn-thought').textContent).toBe('two\nthree\nfour\nfive')
  })

  it('sweeps a light band across its words while it works, still under reduced motion', async () => {
    await show(running({ tools: call('in_progress'), order: ['call_1'], latest: 'tool' }))
    expect(within(screen.getByTestId('turn-working')).getByText('Running pwd; ls -a')).toHaveClass(
      // The shared `shimmer` utility stops itself under reduced motion (index.css).
      'shimmer',
    )
  })

  it('holds the band still while it waits for a person', async () => {
    await show(running({ tools: call('awaiting_approval'), order: ['call_1'], latest: 'tool' }))
    expect(screen.getByText(copy.coding.nowAsking)).not.toHaveClass('shimmer')
  })

  it('says Working once the reply started and nothing else is known', async () => {
    await show(running({ reply: 'Looking now.', latest: 'message' }), handlers(), 'Codex')
    expect(screen.getByTestId('turn-working')).toHaveTextContent(copy.coding.nowWorking)
  })

  it('is gone once the turn ends', async () => {
    await show(
      liveTurn({
        phase: 'done',
        finalized: true,
        state: { taskState: 'completed', coding: { ...emptyCoding(), reply: 'Done.' } },
      }),
      handlers(),
      'Codex',
    )
    expect(screen.queryByTestId('turn-working')).toBeNull()
  })
})

describe('a coding turn that ended right after the mode refused a call', () => {
  const ended = (over: Partial<CodingState>) =>
    liveTurn({
      phase: 'done',
      finalized: true,
      state: {
        taskState: 'completed',
        coding: {
          ...emptyCoding(),
          reply: 'I’ll check whether Python can start.',
          mode: { canonical: 'plan', agentModeId: null, by: 'nasiko' },
          notices: [
            {
              kind: 'denied',
              toolId: 'call_1',
              toolKind: 'execute',
              reason: 'plan mode does not allow execute',
            },
          ],
          latest: 'denied',
          ...over,
        },
      },
    })

  it('says Plan mode stopped it and how to allow what it tried', async () => {
    await show(ended({}), handlers(), 'Codex')
    expect(screen.getByTestId('turn-ended-on-refusal')).toHaveTextContent(
      copy.coding.endedOnPlanRefusal('Codex'),
    )
  })

  it('says nothing when the agent went on after the refusal', async () => {
    await show(ended({ latest: 'message' }), handlers(), 'Codex')
    expect(screen.queryByTestId('turn-ended-on-refusal')).toBeNull()
  })
})

describe('a coding turn’s timer row', () => {
  it('says its agents still work, not "Worked", while its background phase runs', () => {
    render(
      <TurnTimer time="done" ms={4_000} open={false} onOpenChange={() => {}} stillWorking={2}>
        <p>log</p>
      </TurnTimer>,
    )
    const row = screen.getByTestId('turn-timer')
    expect(row).toHaveTextContent('2 agents still working')
    expect(row).toHaveTextContent('Replied in 4s')
    expect(row).not.toHaveTextContent('Worked')
    expect(row).toHaveAttribute('data-time', 'agents')
  })

  const read: CodingTool = {
    id: 'c1',
    kind: 'read',
    status: 'completed',
    locations: [{ path: '/workspace/src/date.ts' }],
  }
  const withLog = { ...emptyCoding(), tools: { c1: read }, order: ['c1'] }
  const timer = () => screen.getByTestId('turn-timer')

  it('counts how long the turn has worked, its work log open under it', async () => {
    await showTurn({ live: liveTurn({ state: { coding: withLog } }) }, { now: 83_000 })
    expect(timer()).toHaveTextContent('Working for 1m 23s')
    expect(timer()).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByTestId('tool-call')).toHaveTextContent('Read src/date.ts')
  })

  it('says only that it works when it was picked up already running', async () => {
    await showTurn(
      { live: liveTurn({ operation: 'reattach', state: { coding: withLog } }) },
      { now: 83_000 },
    )
    expect(timer()).toHaveTextContent('Working…')
    expect(timer()).not.toHaveTextContent('1m 23s')
  })

  it('is a plain line while the turn has done nothing yet', async () => {
    await showTurn({ live: liveTurn() }, { now: 5_000 })
    expect(timer()).toHaveTextContent('Working for 5s')
    expect(timer().tagName).not.toBe('BUTTON')
  })

  it('once the turn ends, says how long it worked and folds the log, which opens', async () => {
    await showTurn(
      { live: liveTurn({ phase: 'done', finalized: true, state: { coding: withLog } }) },
      { now: 133_000 },
    )
    expect(timer()).toHaveTextContent('Worked for 2m 13s')
    expect(timer()).toHaveAttribute('aria-expanded', 'false')
    expect(screen.queryByTestId('tool-call')).toBeNull()
    await userEvent.click(timer())
    expect(screen.getByTestId('tool-call')).toHaveTextContent('Read src/date.ts')
  })

  it('says you stopped it when this tab stopped it, and keeps the stopped line', async () => {
    await showTurn(
      {
        live: liveTurn({
          phase: 'done',
          finalized: true,
          stopped: true,
          state: { coding: withLog },
        }),
      },
      { now: 42_000 },
    )
    expect(timer()).toHaveTextContent('You stopped after 42s')
    expect(screen.getByTestId('turn-stopped')).toHaveTextContent(copy.turnStopped)
  })

  it('says it was stopped when it was cancelled elsewhere', async () => {
    await showTurn(
      {
        live: liveTurn({
          phase: 'done',
          finalized: true,
          state: { taskState: 'canceled', coding: withLog },
        }),
      },
      { now: 42_000 },
    )
    expect(timer()).toHaveTextContent('Stopped after 42s')
  })

  it('says it failed, and the failure stays outside the fold', async () => {
    const error = turnFailure({ code: 'agent_error', message: 'bad', retryable: true }, 'bad')
    await showTurn(
      {
        live: liveTurn({ phase: 'error', finalized: true, error, state: { coding: withLog } }),
      },
      { now: 12_000 },
    )
    expect(timer()).toHaveTextContent('Failed after 12s')
    expect(timer()).toHaveAttribute('aria-expanded', 'false')
    expect(screen.getByTestId('error-notice')).toBeVisible()
  })

  it('does not say the turn was stopped when it stopped on a refusal, which says more', async () => {
    await showTurn({
      live: liveTurn({
        phase: 'done',
        finalized: true,
        stopped: true,
        state: {
          coding: {
            ...withLog,
            notices: [{ kind: 'denied', toolId: 'c2', reason: 'plan mode does not allow execute' }],
            latest: 'denied',
          },
        },
      }),
    })
    expect(screen.getByTestId('turn-ended-on-refusal')).toBeInTheDocument()
    expect(screen.queryByTestId('turn-stopped')).toBeNull()
  })
})

describe('a coding approval in the work log', () => {
  const npm: CodingTool = {
    id: 'c1',
    kind: 'execute',
    title: 'npm test',
    status: 'awaiting_approval',
    args: { view: 'command', cmd: 'npm test' },
  }
  const asking: CodingState = {
    ...emptyCoding(),
    mode: { canonical: 'ask', agentModeId: null, by: 'user' },
    tools: {
      c0: { ...npm, id: 'c0', status: 'completed', args: { view: 'command', cmd: 'ls' } },
      c1: npm,
    },
    order: ['c0', 'c1'],
    approvals: { h1: { hitlId: 'h1', toolId: 'c1', status: 'pending' } },
    latest: 'tool',
  }
  const frame = {
    id: 'h1',
    kind: 'tool_approval' as const,
    question: { kind: 'acp_tool_permission', tool_name: 'npm test' },
  }
  const row = () => screen.getByTestId('approval-row')

  it('sits at its call’s place, saying what it wants and why, with Approve and Decline', async () => {
    const h = handlers()
    await show(liveTurn({ state: { coding: asking, request: frame } }), h, 'Codex')
    expect(screen.queryByTestId('request-card')).toBeNull()
    const log = screen.getByTestId('coding-activity')
    expect(within(log).getByTestId('tool-call')).toHaveTextContent('Ran ls')
    expect(within(log).getByTestId('approval-row')).toBe(row())
    expect(row()).toHaveAttribute('id', 'request-h1')
    expect(within(row()).getByText('Command')).toBeInTheDocument()
    expect(within(row()).getByText('npm test')).toBeInTheDocument()
    expect(within(row()).getByText(copy.coding.asksBecause.ask!)).toBeInTheDocument()
    expect(within(row()).getByText('Waiting for approval')).toBeInTheDocument()
    await userEvent.click(within(row()).getByRole('button', { name: 'Approve' }))
    expect(h.requests.resolve).toHaveBeenCalledWith('h1', { decision: 'approve', scope: 'once' })
  })

  it('declines, and offers the rest behind ⋯: a reason for the agent, or dismissing it', async () => {
    const h = handlers()
    await show(liveTurn({ state: { coding: asking, request: frame } }), h, 'Codex')
    await userEvent.click(within(row()).getByRole('button', { name: 'Decline' }))
    expect(h.requests.resolve).toHaveBeenCalledWith('h1', { decision: 'reject' })
    await userEvent.click(within(row()).getByRole('button', { name: 'More ways to answer' }))
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Decline with feedback…' }))
    await userEvent.type(
      within(row()).getByRole('textbox', { name: 'Why are you rejecting this?' }),
      'use vitest',
    )
    await userEvent.click(within(row()).getByRole('button', { name: 'Reject and send feedback' }))
    expect(h.requests.resolve).toHaveBeenCalledWith('h1', {
      decision: 'reject',
      note: 'use vitest',
    })
    await userEvent.click(within(row()).getByRole('button', { name: 'More ways to answer' }))
    await userEvent.click(await screen.findByRole('menuitem', { name: 'Dismiss request' }))
    expect(h.requests.cancel).toHaveBeenCalledWith('h1')
  })

  it('keeps the log open while it waits, and the activity row says so without its band', async () => {
    await show(liveTurn({ state: { coding: asking, request: frame } }), handlers(), 'Codex')
    const toggle = screen.getByTestId('turn-timer')
    await userEvent.click(toggle)
    expect(toggle).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByTestId('turn-working')).toHaveTextContent(copy.coding.nowAsking)
  })

  it('once answered, is its call’s row with the outcome, and no receipt', async () => {
    const answered = {
      id: 'h1',
      kind: 'tool_approval',
      status: 'rejected',
      question: frame.question,
      execution: { origin: 'coding_agent' },
      allowed_actions: ['cancel'],
      created_at: '2026-12-01T10:00:00Z',
    } as unknown as HitlDto
    await showTurn({ requests: [answered], live: liveTurn({ state: { coding: asking } }) })
    expect(screen.queryByTestId('approval-row')).toBeNull()
    expect(screen.queryByTestId('request-receipt')).toBeNull()
    // Back among the calls, it joins the one before it.
    await userEvent.click(screen.getByRole('button', { name: 'Ran 2 commands' }))
    expect(screen.getByText('Declined npm test')).toBeInTheDocument()
  })

  it('stays a card when the log has no call for it', async () => {
    await show(
      liveTurn({ state: { coding: { ...asking, approvals: {} }, request: frame } }),
      handlers(),
      'Codex',
    )
    expect(screen.queryByTestId('approval-row')).toBeNull()
    expect(screen.getByTestId('request-card')).toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Approve once' })).toBeInTheDocument()
  })
})

describe('a coding session’s turn after a reload', () => {
  const user = {
    id: 'u1',
    session_id: 's',
    role: 'user',
    content: 'add a test',
    timestamp: '2026-12-01T10:00:00Z',
  } as unknown as ChatMessage
  const reply = (over: Partial<ChatMessage> = {}) =>
    ({
      id: 'r1',
      session_id: 's',
      role: 'assistant',
      content: 'Added it.',
      timestamp: '2026-12-01T10:01:00Z',
      metadata: {
        coding_agent: {
          capture_policy: 'metadata_only',
          tool_calls: [
            { id: 'a', name: 'Edit src/date.test.ts', kind: 'edit', status: 'succeeded' },
            { id: 'b', name: 'Run npm test -- date', kind: 'execute', status: 'succeeded' },
          ],
        },
      },
      ...over,
    }) as unknown as ChatMessage

  it('folds the calls its reply was saved with under "Worked", as the work log’s rows', async () => {
    await showTurn({ user, replies: [reply()] }, { harness: 'Codex' })
    const timer = screen.getByTestId('turn-timer')
    expect(timer).toHaveTextContent(/^Worked$/)
    expect(screen.queryByTestId('recorded-calls')).toBeNull()
    await userEvent.click(timer)
    await userEvent.click(screen.getByRole('button', { name: 'Edited 1 file, ran 1 command' }))
    expect(screen.getAllByTestId('tool-call').map((r) => r.textContent)).toEqual([
      'Edited src/date.test.ts',
      'Ran npm test -- date',
    ])
  })

  it('says how long it worked when the reply was saved with its time', async () => {
    await showTurn({ user, replies: [reply({ duration_ms: 4_800 })] }, { harness: 'Codex' })
    expect(screen.getByTestId('turn-timer')).toHaveTextContent('Worked for 4s')
  })

  it('reads a reply saved with its calls’ places back in order: its answer as the reply, the rest between the calls', async () => {
    const placed = reply({
      content: 'Writing the test.\n\nAdded it.',
      metadata: {
        coding_agent: {
          capture_policy: 'metadata_only',
          tool_calls: [
            { id: 'a', name: 'Edit src/date.test.ts', kind: 'edit', status: 'succeeded' },
            { id: 'b', name: 'Run npm test -- date', kind: 'execute', status: 'succeeded' },
          ],
          reply_offsets: { a: 17, b: 17 },
        },
      },
    })
    await showTurn({ user, replies: [placed] }, { harness: 'Codex' })
    expect(screen.getByText('Added it.')).toBeInTheDocument()
    expect(screen.queryByText('Writing the test.')).toBeNull()
    await userEvent.click(screen.getByTestId('turn-timer'))
    const log = screen.getByTestId('coding-activity')
    expect(
      before(within(log).getByText('Writing the test.'), within(log).getByTestId('tool-group')),
    ).toBe(true)
    expect(within(log).queryByText('Added it.')).toBeNull()
  })
})

describe('a coding turn, in order', () => {
  const say = (text: string): CodingEvent => ({ kind: 'message', text, final: false })
  const run = (id: string, cmd: string): CodingEvent => ({
    kind: 'tool',
    tool: { id, kind: 'execute', status: 'completed', args: { view: 'command', cmd } },
  })
  const events: CodingEvent[] = [
    say('I’ll check the workspace.'),
    run('c1', 'ls'),
    run('c2', 'go version'),
    say('I’ll route by model alias.'),
    run('c3', 'go build'),
    say('Built the router.'),
  ]
  const coding = events.reduce(applyCoding, emptyCoding())

  it('shows its messages between its calls while it runs, each its own paragraph', async () => {
    await show(liveTurn({ state: { coding } }), handlers(), 'Codex')
    const log = screen.getByTestId('coding-activity')
    const first = within(log).getByText('I’ll check the workspace.')
    const group = within(log).getByTestId('tool-group')
    const second = within(log).getByText('I’ll route by model alias.')
    const call = within(log).getByTestId('tool-call')
    expect(before(first, group) && before(group, second) && before(second, call)).toBe(true)
    // The text so far after the last call is the reply, under the log.
    expect(before(call, screen.getByText('Built the router.'))).toBe(true)
    expect(within(log).queryByText('Built the router.')).toBeNull()
  })

  it('once over, folds the steps away and keeps the answer it ended on', async () => {
    const done = liveTurn({
      phase: 'done',
      finalized: true,
      state: { coding, statusText: coding.reply, taskState: 'completed' },
    })
    await showTurn({ live: done }, { now: 60_000, harness: 'Codex' })
    expect(screen.getByTestId('turn-timer')).toHaveAttribute('aria-expanded', 'false')
    expect(screen.getByText('Built the router.')).toBeInTheDocument()
    expect(screen.queryByText('I’ll check the workspace.')).toBeNull()
  })

  it('stays open when it ended on a call, so what it said is not folded away', async () => {
    const onCall = [...events, run('c4', 'go vet')].reduce(applyCoding, emptyCoding())
    const done = liveTurn({ phase: 'done', finalized: true, state: { coding: onCall } })
    await showTurn({ live: done }, { now: 60_000, harness: 'Codex' })
    expect(screen.getByTestId('turn-timer')).toHaveAttribute('aria-expanded', 'true')
    expect(screen.getByText('Built the router.')).toBeInTheDocument()
  })
})
