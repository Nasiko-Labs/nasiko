/**
 * What a person sees of a harness session's tool call and plan: the argument views, the risk banner,
 * the approval's warnings and MCP facts, the task card, and what a call's row opens onto. Fixtures go through the same schemas the
 * reducer uses, so they are also the shapes the server sends.
 */
import { render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it } from 'vitest'
import {
  argsViewSchema,
  mcpInfoSchema,
  riskSchema,
  type CodingApprovalView,
  type CodingTool,
  type PlanEntry,
} from './codingEvents'
import { CodingAction } from './components/CodingAction'
import { PlanChecklist } from './components/PlanChecklist'
import { RiskBanner } from './components/RiskBanner'
import { ToolRow } from './components/ToolCallList'
import { ToolArgs } from './components/ToolArgs'

const args = (value: unknown) => argsViewSchema.parse(value)

const file = (over: Record<string, unknown> = {}) => ({
  op: 'modify',
  path: '/workspace/a.txt',
  added: 1,
  removed: 1,
  exact: true,
  hunks: [
    {
      old_start: 3,
      new_start: 3,
      lines: [
        { t: 'ctx', s: 'keep' },
        { t: 'del', s: 'old' },
        { t: 'add', s: 'new' },
      ],
    },
  ],
  ...over,
})

const diff = (over: Record<string, unknown> = {}) =>
  args({ view: 'diff', diff_source: 'acp_diff', files: [file(over)] })

describe('a file change', () => {
  it('names the change and the file, counts the lines and shows each one', () => {
    render(<ToolArgs args={diff()} />)
    expect(screen.getByText('Edit')).toBeInTheDocument()
    expect(screen.getByText('/workspace/a.txt')).toBeInTheDocument()
    expect(screen.getByText('1 added')).toBeInTheDocument()
    expect(screen.getByText('1 removed')).toBeInTheDocument()
    expect(screen.getByText('−old')).toBeInTheDocument()
    expect(screen.getByText('+new')).toBeInTheDocument()
    expect(screen.getByText(/keep/)).toBeInTheDocument()
    expect(screen.getByText('@@ −3 +3 @@')).toBeInTheDocument()
  })

  it('says the position is approximate only when the agent gave no line numbers', () => {
    const { rerender } = render(
      <ToolArgs
        args={diff({
          exact: false,
          exact_reason: 'snippet_only',
          hunks: [{ old_start: null, new_start: null, lines: [{ t: 'add', s: 'x' }] }],
        })}
      />,
    )
    expect(
      screen.getByText('Approximate position: the agent gave no line numbers.'),
    ).toBeInTheDocument()
    expect(screen.queryByText(/@@/)).not.toBeInTheDocument()
    rerender(<ToolArgs args={diff()} />)
    expect(screen.queryByText(/Approximate position/)).not.toBeInTheDocument()
  })

  it('says when part of the change is not shown', () => {
    render(<ToolArgs args={diff({ truncated: true, full_url: '/api/sessions/s/tools/t/diff' })} />)
    expect(screen.getByText('Part of this change is not shown.')).toBeInTheDocument()
  })

  it('says so when a change has no lines to show (a rename, a binary file)', () => {
    render(<ToolArgs args={diff({ op: 'move', old_path: '/workspace/b.txt', hunks: [] })} />)
    expect(screen.getByText('Move')).toBeInTheDocument()
    expect(screen.getByText('from /workspace/b.txt')).toBeInTheDocument()
    expect(screen.getByText('No changed lines to show.')).toBeInTheDocument()
  })

  it('shows the first files and counts the rest', () => {
    const files = Array.from({ length: 12 }, (_, i) => file({ path: `/workspace/f${i}.txt` }))
    render(<ToolArgs args={args({ view: 'diff', files })} />)
    expect(screen.getAllByTestId('file-diff')).toHaveLength(10)
    expect(screen.getByText('2 more files not shown')).toBeInTheDocument()
  })
})

describe('the other views of what a call will do', () => {
  it('a command is shown whole, with where it runs and what it sets', () => {
    render(
      <ToolArgs
        args={args({
          view: 'command',
          cmd: 'make deploy ENV=prod',
          cwd: '/workspace/app',
          env_changes: [{ key: 'AWS_REGION', value: 'eu-west-1' }],
        })}
      />,
    )
    expect(screen.getByText('make deploy ENV=prod')).toBeInTheDocument()
    expect(screen.getByText('in /workspace/app')).toBeInTheDocument()
    expect(screen.getByText(/Sets AWS_REGION/)).toBeInTheDocument()
  })

  it('paths say what is done to them and how many there are', () => {
    render(
      <ToolArgs
        args={args({
          view: 'paths',
          op: 'search',
          paths: [{ path: '/workspace/a.rs', line: 12 }, { path: '/workspace/b.rs' }],
          count: 40,
          query: 'TODO',
          matches: 7,
        })}
      />,
    )
    expect(screen.getByText(/Searches 2 of 40 paths for “TODO” · 7 matches/)).toBeInTheDocument()
    expect(screen.getByText('/workspace/a.rs:12')).toBeInTheDocument()
    expect(screen.getByText('/workspace/b.rs')).toBeInTheDocument()
  })

  it('a web request shows the method, the address and where it goes', () => {
    render(
      <ToolArgs
        args={args({
          view: 'fetch',
          method: 'POST',
          url: 'https://api.example.com/v1/items',
          domain: 'api.example.com',
          body_preview: '{"name":"x"}',
        })}
      />,
    )
    expect(screen.getByText('POST')).toBeInTheDocument()
    expect(screen.getByText('https://api.example.com/v1/items')).toBeInTheDocument()
    expect(screen.getByText('to api.example.com')).toBeInTheDocument()
    expect(screen.getByText('{"name":"x"}')).toBeInTheDocument()
  })

  it('an MCP form lists its fields, and shows a default for one left out', () => {
    render(
      <ToolArgs
        args={args({
          view: 'form',
          fields: [
            { name: 'to', label: 'To', type: 'string', value: 'ana@example.com' },
            { name: 'count', label: 'Count', type: 'number', value: null, default: 3 },
            { name: 'cc', label: 'Cc', type: 'string', value: null },
          ],
          truncated: true,
        })}
      />,
    )
    expect(screen.getByText('To')).toBeInTheDocument()
    expect(screen.getByText('ana@example.com')).toBeInTheDocument()
    expect(screen.getByText('default 3')).toBeInTheDocument()
    expect(screen.getByText('not given')).toBeInTheDocument()
    expect(screen.getByText('Part of this form is not shown.')).toBeInTheDocument()
  })

  it('raw input is shown as text, and a binary value by its size and kind', () => {
    const { rerender } = render(
      <ToolArgs args={args({ view: 'raw', input: { path: '/x' }, note: 'No better view.' })} />,
    )
    expect(screen.getByText(/"path": "\/x"/)).toBeInTheDocument()
    expect(screen.getByText(/No better view\./)).toBeInTheDocument()
    rerender(
      <ToolArgs
        args={args({ view: 'raw', input: null, binary: { size_bytes: 2048, mime: 'image/png' } })}
      />,
    )
    expect(screen.getByText('2048 bytes of image/png')).toBeInTheDocument()
  })
})

describe('the risk banner', () => {
  const risk = (severity: string, reasons: unknown[] = []) =>
    riskSchema.parse({ severity, reasons })

  it('draws nothing for a call with no risk', () => {
    const { container } = render(<RiskBanner risk={risk('none')} />)
    expect(container).toBeEmptyDOMElement()
  })

  it('says the severity in words and lists why', () => {
    render(
      <RiskBanner
        risk={risk('high', [
          {
            code: 'outside_workspace',
            message: 'It writes outside the workspace.',
            origin: 'path_check',
          },
          { code: 'rm_rf', message: 'It deletes recursively.', origin: 'heuristic' },
        ])}
      />,
    )
    expect(screen.getByTestId('risk-banner')).toHaveAttribute('data-severity', 'high')
    expect(screen.getByText('High risk')).toBeInTheDocument()
    expect(screen.getByText('It writes outside the workspace.')).toBeInTheDocument()
    expect(screen.getByText('It deletes recursively.')).toBeInTheDocument()
  })

  it('is not a live region: the page announcer is the only one', () => {
    render(<RiskBanner risk={risk('medium', [{ code: 'x', message: 'Careful.' }])} />)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.getByText('Medium risk')).toBeInTheDocument()
  })
})

describe('what a person is shown before answering', () => {
  const mcp = (over: Record<string, unknown> = {}) =>
    mcpInfoSchema.parse({
      server: 'Mail',
      tool: 'send_email',
      class: 'destructive',
      external: true,
      trusted: false,
      ...over,
    })

  const view = (
    over: Partial<CodingApprovalView['approval']> = {},
    tool = {},
  ): CodingApprovalView => ({
    approval: { hitlId: 'h1', toolId: 'c1', status: 'pending', ...over },
    tool: { id: 'c1', ...tool },
  })

  it('shows the MCP facts, then the risk, then what changed, then the call', () => {
    render(
      <CodingAction
        view={view(
          {
            warnings: [
              {
                code: 'file_changed_since_preview',
                message: 'a.txt changed after this diff was made.',
              },
            ],
          },
          {
            mcp: mcp(),
            risk: riskSchema.parse({ severity: 'high', reasons: [] }),
            args: args({ view: 'command', cmd: 'make deploy' }),
          },
        )}
      />,
    )
    const order = ['mcp-facts', 'risk-banner', 'approval-warnings', 'args-command'].map((id) =>
      screen.getByTestId(id),
    )
    for (let i = 1; i < order.length; i++)
      expect(
        order[i - 1].compareDocumentPosition(order[i]) & Node.DOCUMENT_POSITION_FOLLOWING,
        order[i].dataset.testid,
      ).toBeTruthy()
    expect(screen.getByText('a.txt changed after this diff was made.')).toBeInTheDocument()
  })

  it('names the MCP server and tool, what the tool can do, and where it reaches', () => {
    render(<CodingAction view={view({}, { mcp: mcp() })} />)
    expect(screen.getByText('from Mail · send_email')).toBeInTheDocument()
    expect(screen.getByText('Can destroy data')).toBeInTheDocument()
    expect(screen.getByText('Reaches outside the platform')).toBeInTheDocument()
    expect(screen.getByText('Server not trusted')).toBeInTheDocument()
  })

  it('does not call a trusted, closed MCP tool untrusted or external', () => {
    render(
      <CodingAction
        view={view({}, { mcp: mcp({ class: 'read', external: false, trusted: true }) })}
      />,
    )
    expect(screen.getByText('Reads data')).toBeInTheDocument()
    expect(screen.queryByText('Reaches outside the platform')).not.toBeInTheDocument()
    expect(screen.queryByText('Server not trusted')).not.toBeInTheDocument()
  })

  it('draws nothing when the stream has said nothing about the call', () => {
    const { container } = render(<CodingAction view={view()} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('the plan as a task card', () => {
  const plan: PlanEntry[] = [
    { content: 'Read the failing test', status: 'completed', priority: 'medium' },
    { content: 'Fix the parser', status: 'in_progress', priority: 'high' },
    { content: 'Run the suite', status: 'pending', priority: 'low' },
  ]
  const toggle = () => screen.getByRole('button', { name: /^Tasks/ })

  it('says how far along it is and, folded, only the step it is on', () => {
    render(<PlanChecklist entries={plan} />)
    expect(screen.getByRole('region', { name: 'Tasks' })).toBeInTheDocument()
    expect(toggle()).toHaveTextContent('Tasks1/3')
    expect(toggle()).toHaveAccessibleName('Tasks, 1 of 3 done')
    expect(toggle()).toHaveAttribute('aria-expanded', 'false')
    const items = screen.getAllByRole('listitem')
    expect(items).toHaveLength(1)
    expect(items[0]).toHaveTextContent('In progress: Fix the parser')
  })

  it('opens onto every step, each with its state in words', async () => {
    render(<PlanChecklist entries={plan} />)
    await userEvent.click(toggle())
    const items = screen.getAllByRole('listitem')
    expect(items).toHaveLength(3)
    expect(items[0]).toHaveTextContent('Done: Read the failing test')
    expect(items[1]).toHaveTextContent('In progress: Fix the parser')
    expect(items[2]).toHaveTextContent('To do: Run the suite')
    expect(screen.getAllByText('High priority')).toHaveLength(1)
  })

  it('folded with nothing in progress, shows the first step still to do', () => {
    render(
      <PlanChecklist
        entries={plan.map((e) => (e.status === 'in_progress' ? { ...e, status: 'pending' } : e))}
      />,
    )
    expect(screen.getByRole('listitem')).toHaveTextContent('To do: Fix the parser')
  })

  it('counts in the success color, and says all done, once every step is done', () => {
    render(<PlanChecklist entries={plan.map((e) => ({ ...e, status: 'completed' }))} />)
    expect(screen.getByText('3/3')).toHaveClass('text-success')
    expect(screen.getByText('All done')).toBeInTheDocument()
  })

  it('draws nothing for an empty plan', () => {
    const { container } = render(<PlanChecklist entries={[]} />)
    expect(container).toBeEmptyDOMElement()
  })

  it('keeps two steps with the same words apart', async () => {
    render(
      <PlanChecklist
        entries={[
          { content: 'Run tests', status: 'completed', priority: 'medium' },
          { content: 'Run tests', status: 'pending', priority: 'medium' },
        ]}
      />,
    )
    await userEvent.click(toggle())
    expect(screen.getAllByText('Run tests')).toHaveLength(2)
  })
})

describe('what a call’s row opens onto', () => {
  const full = (over: Partial<CodingTool> = {}): CodingTool => ({
    id: 'c1',
    kind: 'edit',
    name: 'Edit',
    title: 'Edit /workspace/a.txt',
    status: 'in_progress',
    history: ['pending', 'awaiting_approval', 'approved', 'in_progress'],
    locations: [{ path: '/workspace/a.txt', line: 12 }],
    args: args({ view: 'command', cmd: 'make deploy', cwd: '/workspace/app' }),
    risk: riskSchema.parse({
      severity: 'high',
      reasons: [{ code: 'rm_rf', message: 'It deletes recursively.' }],
    }),
    mcp: mcpInfoSchema.parse({
      server: 'Mail',
      tool: 'send_email',
      class: 'destructive',
      external: true,
      trusted: false,
    }),
    authorization: {
      decision: 'allow',
      mode: 'auto_edit',
      decided_by: 'mode_gate',
      enforced: true,
    },
    ...over,
  })
  /** Every call starts closed: open the one row to read its details. */
  const openRow = () => userEvent.click(within(screen.getByTestId('tool-call')).getByRole('button'))

  it('names the call, where it stands, and how risky it is when that matters', () => {
    render(<ToolRow tool={full()} />)
    const row = screen.getByTestId('tool-call')
    expect(within(row).getByRole('button')).toHaveAttribute('aria-expanded', 'false')
    expect(row).toHaveAttribute('data-status', 'in_progress')
    expect(within(row).getByText('Calling make deploy')).toBeInTheDocument()
    expect(within(row).getByText('High risk')).toBeInTheDocument()
  })

  it('shows the statuses it has been through, the files it touches and what it will do', async () => {
    render(<ToolRow tool={full()} />)
    await openRow()
    expect(
      screen.getByText('Pending → Awaiting approval → Approved → In progress'),
    ).toBeInTheDocument()
    expect(screen.getByText('a.txt:12')).toBeInTheDocument()
    expect(screen.getByText('make deploy')).toBeInTheDocument()
    expect(screen.getByText('in /workspace/app')).toBeInTheDocument()
  })

  it('shows why it is risky, the MCP tool it goes to, and who decided it could run', async () => {
    render(<ToolRow tool={full()} />)
    await openRow()
    expect(screen.getByText('It deletes recursively.')).toBeInTheDocument()
    expect(screen.getByText('from Mail · send_email')).toBeInTheDocument()
    expect(screen.getByText('Can destroy data')).toBeInTheDocument()
    expect(screen.getByText('Reaches outside the platform')).toBeInTheDocument()
    expect(screen.getByText('Server not trusted')).toBeInTheDocument()
    expect(screen.getByTestId('tool-decision')).toHaveTextContent(
      'Allowed in auto_edit mode by the mode gate. Nasiko enforces this.',
    )
  })

  it('says when Nasiko could not have stopped a call, and when it was denied', async () => {
    render(
      <ToolRow
        tool={full({
          authorization: {
            decision: 'deny',
            mode: 'plan',
            decided_by: 'mode_gate',
            enforced: false,
          },
        })}
      />,
    )
    await openRow()
    expect(screen.getByTestId('tool-decision')).toHaveTextContent(
      "Denied in plan mode by the mode gate. Nasiko can't enforce this: the agent runs it itself.",
    )
  })

  it('says every status it went through in words', async () => {
    const statuses = [
      ['pending', 'Pending'],
      ['awaiting_approval', 'Awaiting approval'],
      ['approved', 'Approved'],
      ['in_progress', 'In progress'],
      ['completed', 'Completed'],
      ['failed', 'Failed'],
      ['rejected', 'Rejected'],
      ['expired', 'Expired'],
      ['canceled', 'Canceled'],
    ] as const
    render(<ToolRow tool={full({ history: statuses.map(([status]) => status) })} />)
    await openRow()
    expect(screen.getByText(statuses.map(([, word]) => word).join(' → '))).toBeInTheDocument()
  })

  it('leaves out a risk there is none of', () => {
    render(<ToolRow tool={full({ risk: riskSchema.parse({ severity: 'none', reasons: [] }) })} />)
    expect(screen.queryByText('No risk found')).not.toBeInTheDocument()
    expect(screen.queryByTestId('risk-banner')).not.toBeInTheDocument()
  })

  it('keeps going when the stream has said little: an id is enough', () => {
    render(<ToolRow tool={{ id: 'c1' }} />)
    expect(screen.getByTestId('tool-call')).toHaveTextContent('Calling a tool')
    expect(screen.queryByText('Where')).not.toBeInTheDocument()
    expect(screen.queryByTestId('tool-decision')).not.toBeInTheDocument()
  })
})
