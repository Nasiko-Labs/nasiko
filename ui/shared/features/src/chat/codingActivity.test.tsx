/**
 * A harness turn's work log (one layout for every mode): the split/unified diff, the changed files with their counts,
 * the mode line and notices, folded thoughts, a call's row and a group's, and how the log is laid out with the plan,
 * the notices and a pending approval in their places.
 */
import { render, screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it } from 'vitest'
import {
  applyCoding,
  emptyCoding,
  changedFiles,
  type CodingEvent,
  type CodingState,
  type CodingTool,
  type FileDiff,
} from './codingEvents'
import { ChangedFiles } from './components/ChangedFiles'
import { CodingActivity } from './components/CodingActivity'
import { FileDiffView } from './components/FileDiffView'
import { ModeLine, ModeNotice } from './components/ModeNotes'
import { Thoughts } from './components/Thoughts'
import { ToolGroup, ToolRow } from './components/ToolCallList'

const fold = (events: CodingEvent[], from = emptyCoding()): CodingState =>
  events.reduce(applyCoding, from)

const file = (path: string, over: Partial<FileDiff> = {}): FileDiff => ({
  op: 'modify',
  path,
  added: 2,
  removed: 1,
  exact: true,
  hunks: [
    {
      old_start: 3,
      new_start: 3,
      lines: [
        { t: 'ctx', s: 'keep' },
        { t: 'del', s: 'old line' },
        { t: 'add', s: 'new line' },
        { t: 'add', s: 'extra line' },
      ],
    },
  ],
  ...over,
})

const tool = (id: string, over: Partial<CodingTool> = {}): CodingEvent => ({
  kind: 'tool',
  tool: { id, title: `Call ${id}`, status: 'completed', ...over },
})
const changes = (...files: FileDiff[]): CodingEvent => ({ kind: 'changes', files, removed: [] })
const inMode = (canonical: string): CodingEvent => ({
  kind: 'mode',
  frame: { event: 'applied', canonical, agent_mode_id: null, by: 'user' },
})

/** `a` appears before `b` in the document. */
const before = (a: HTMLElement, b: HTMLElement) =>
  !!(a.compareDocumentPosition(b) & Node.DOCUMENT_POSITION_FOLLOWING)

describe('a diff, unified or side by side', () => {
  it('starts unified, and the toggle says which layout is on', () => {
    render(<FileDiffView file={file('a.rs')} />)
    expect(screen.getByTestId('diff-unified')).toBeInTheDocument()
    expect(screen.queryByTestId('diff-split')).not.toBeInTheDocument()
    expect(screen.getByRole('radio', { name: 'Unified' })).toBeChecked()
  })

  it('switches to the split view: removed lines on the left, added on the right, context on both', async () => {
    render(<FileDiffView file={file('a.rs')} />)
    await userEvent.click(screen.getByRole('radio', { name: 'Split' }))
    const split = screen.getByTestId('diff-split')
    expect(screen.getByRole('radio', { name: 'Split' })).toBeChecked()
    expect(within(split).getAllByText('keep', { exact: false })).toHaveLength(2)
    expect(within(split).getByText('−old line')).toBeInTheDocument()
    expect(within(split).getByText('+new line')).toBeInTheDocument()
    expect(within(split).getByText('+extra line')).toBeInTheDocument()
    // The old line shares a row with the new one it was replaced by.
    const row = within(split).getByText('−old line').parentElement as HTMLElement
    expect(within(row).getByText('+new line')).toBeInTheDocument()
    expect(within(row).queryByText('+extra line')).not.toBeInTheDocument()
  })

  it('switches back', async () => {
    render(<FileDiffView file={file('a.rs')} />)
    await userEvent.click(screen.getByRole('radio', { name: 'Split' }))
    await userEvent.click(screen.getByRole('radio', { name: 'Unified' }))
    expect(screen.getByTestId('diff-unified')).toBeInTheDocument()
  })

  it('keeps each file’s layout to itself', async () => {
    render(
      <>
        <FileDiffView file={file('a.rs')} />
        <FileDiffView file={file('b.rs')} />
      </>,
    )
    await userEvent.click(screen.getAllByRole('radio', { name: 'Split' })[0]!)
    expect(screen.getAllByTestId('diff-split')).toHaveLength(1)
    expect(screen.getAllByTestId('diff-unified')).toHaveLength(1)
  })

  it('has no layout to choose for a change with no lines', () => {
    render(<FileDiffView file={file('a.rs', { hunks: [], op: 'move' })} />)
    expect(screen.queryByRole('radio', { name: 'Split' })).not.toBeInTheDocument()
    expect(screen.getByText('No changed lines to show.')).toBeInTheDocument()
  })

  it('can leave the file’s name to a row that opens onto it', () => {
    render(<FileDiffView file={file('a.rs')} hideHeader />)
    expect(screen.queryByText('a.rs')).not.toBeInTheDocument()
    expect(screen.getByRole('radio', { name: 'Split' })).toBeInTheDocument()
  })
})

describe('the changed files', () => {
  const state = fold([
    changes(
      file('/workspace/src/a.rs'),
      file('/workspace/src/b.rs', { added: 5, removed: 0, op: 'add' }),
    ),
  ])

  it('names each file in the workspace with its change and its +/- counts, and totals them', () => {
    render(<ChangedFiles files={changedFiles(state)} />)
    const region = screen.getByRole('region', { name: 'Changed files' })
    expect(within(region).getByText('2 files')).toBeInTheDocument()
    const rows = screen.getAllByTestId('changed-file')
    expect(rows).toHaveLength(2)
    expect(within(rows[0]!).getByText('src/a.rs')).toBeInTheDocument()
    expect(within(rows[0]!).getByText('+2')).toHaveClass('text-success')
    expect(within(rows[0]!).getByText('+2').parentElement).toHaveClass('font-mono')
    expect(within(rows[0]!).getByText('−1')).toHaveClass('text-destructive')
    expect(within(rows[0]!).getByText('2 added, 1 removed')).toBeInTheDocument()
    expect(within(rows[1]!).getByText('New file')).toBeInTheDocument()
    expect(within(region).getAllByText('+7')).toHaveLength(1)
  })

  it('opens a file onto its diff', async () => {
    render(<ChangedFiles files={changedFiles(state)} />)
    const [first] = screen.getAllByTestId('changed-file')
    expect(within(first!).queryByTestId('file-diff')).not.toBeInTheDocument()
    await userEvent.click(within(first!).getByRole('button'))
    expect(within(first!).getByTestId('file-diff')).toBeInTheDocument()
    expect(within(first!).getByText('+new line')).toBeInTheDocument()
  })

  it('can start closed, with its totals still showing', () => {
    render(<ChangedFiles files={changedFiles(state)} defaultOpen={false} />)
    expect(screen.getByText('2 files')).toBeInTheDocument()
    expect(screen.queryByTestId('changed-file')).not.toBeInTheDocument()
  })

  it('draws nothing when no file changed', () => {
    const { container } = render(<ChangedFiles files={[]} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('the mode line and notices', () => {
  it('say the mode the turn runs in, in the picker’s names', () => {
    for (const [canonical, label] of [
      ['plan', 'Plan mode'],
      ['ask', 'Ask mode'],
      ['auto_edit', 'Auto-edit mode'],
      ['auto', 'Auto mode'],
    ] as const) {
      const { unmount } = render(<ModeLine mode={fold([inMode(canonical)]).mode} />)
      expect(screen.getByText(label)).toBeInTheDocument()
      unmount()
    }
  })

  it('say why the mode is not what was asked, and the agent’s own mode', () => {
    const { mode } = fold([
      {
        kind: 'mode',
        frame: {
          event: 'applied',
          canonical: 'ask',
          agent_mode_id: 'default',
          by: 'nasiko',
          warning: 'this agent allows at most ask, so auto runs as ask',
        },
      },
    ])
    render(<ModeLine mode={mode} />)
    expect(screen.getByText('Ask mode')).toBeInTheDocument()
    expect(screen.getByText("the agent's “default” mode")).toBeInTheDocument()
    expect(
      screen.getByText('this agent allows at most ask, so auto runs as ask'),
    ).toBeInTheDocument()
  })

  it('tell of a switch the agent made and of a call the mode refused', () => {
    render(
      <>
        <ModeNotice notice={{ kind: 'switched', agentModeId: 'acceptEdits', by: 'agent' }} />
        <ModeNotice
          notice={{
            kind: 'denied',
            toolId: 'c1',
            toolKind: 'edit',
            reason: 'plan mode never edits',
          }}
        />
      </>,
    )
    expect(screen.getByText('The agent switched to its “acceptEdits” mode.')).toBeInTheDocument()
    expect(screen.getByText('Refused edit: plan mode never edits')).toBeInTheDocument()
  })

  it('are not a live region: the page’s announcer is the only one', () => {
    render(<ModeLine mode={fold([inMode('plan')]).mode} />)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
  })

  it('draw nothing for a turn that has said nothing of its mode', () => {
    const { container } = render(<ModeLine mode={null} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('what the agent thought', () => {
  it('is folded until opened, as "Thinking" while the turn runs and "Thought" after', async () => {
    const { rerender } = render(<Thoughts text="First I will read the file." running />)
    expect(screen.queryByText('First I will read the file.')).not.toBeInTheDocument()
    expect(screen.getByRole('button', { name: 'Thinking' })).toBeInTheDocument()
    rerender(<Thoughts text="First I will read the file." />)
    await userEvent.click(screen.getByRole('button', { name: 'Thought' }))
    expect(screen.getByText('First I will read the file.')).toBeInTheDocument()
  })

  it('draws nothing when there was no thought', () => {
    const { container } = render(<Thoughts text={'  \n'} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('a call’s row and a group’s', () => {
  const call = (over: Partial<CodingTool>): CodingTool => ({
    id: 'c1',
    status: 'completed',
    ...over,
  })

  it('says what the call did, and is a plain line when there is nothing more to show', () => {
    render(<ToolRow tool={call({ kind: 'execute', title: 'npm test' })} />)
    const row = screen.getByTestId('tool-call')
    expect(row).toHaveTextContent('Ran npm test')
    expect(row).toHaveAttribute('data-status', 'completed')
    expect(within(row).queryByRole('button')).not.toBeInTheDocument()
  })

  it('tints a failed call in the destructive color', () => {
    render(<ToolRow tool={call({ kind: 'execute', title: 'npm test', status: 'failed' })} />)
    // Its line takes the destructive tone (`TraceLine` status `error`).
    expect(screen.getByText('Failed npm test').closest('[data-slot=trace-line]')).toHaveAttribute(
      'data-status',
      'error',
    )
  })

  it('opens onto what the call does when the stream said more', async () => {
    render(
      <ToolRow
        tool={call({
          kind: 'read',
          locations: [{ path: '/workspace/src/a.rs', line: 4 }],
        })}
      />,
    )
    const toggle = screen.getByRole('button', { name: /Read src\/a\.rs/ })
    expect(toggle).toHaveAttribute('aria-expanded', 'false')
    await userEvent.click(toggle)
    expect(screen.getByText('src/a.rs:4')).toBeInTheDocument()
  })

  it('counts a group’s calls in one sentence, says how many failed, and opens onto each', async () => {
    const step = (tool: CodingTool) => ({ kind: 'tool' as const, key: tool.id, tool })
    render(
      <ToolGroup
        steps={[
          step(call({ id: 'a', kind: 'read', title: 'Read a.rs' })),
          { kind: 'thought', key: 't', text: 'Now the tests.' },
          step(call({ id: 'b', kind: 'read', title: 'Read b.rs' })),
          step(call({ id: 'c', kind: 'execute', title: 'cargo test', status: 'failed' })),
        ]}
      />,
    )
    const group = screen.getByTestId('tool-group')
    const toggle = within(group).getByRole('button')
    expect(toggle).toHaveTextContent('Read 2 files, ran 1 command')
    expect(toggle).toHaveTextContent('1 failed')
    expect(within(group).queryByTestId('tool-call')).not.toBeInTheDocument()
    await userEvent.click(toggle)
    expect(
      within(group)
        .getAllByTestId('tool-call')
        .map((row) => row.textContent),
    ).toEqual(['Read a.rs', 'Read b.rs', 'Failed cargo test'])
    // What the agent thought between them sits in its place, folded like any thought.
    expect(
      before(within(group).getByTestId('thoughts'), within(group).getAllByTestId('tool-call')[1]!),
    ).toBe(true)
  })
})

describe('a harness turn’s work log', () => {
  const events = (mode: string | null): CodingEvent[] => [
    ...(mode ? [inMode(mode)] : []),
    { kind: 'message', text: 'Looking first.', final: false },
    { kind: 'thought', text: 'Let me look.' },
    { kind: 'plan', entries: [{ content: 'Fix it', status: 'in_progress', priority: 'high' }] },
    tool('r', { kind: 'read', title: 'Read lib.rs' }),
    tool('e', { kind: 'edit', title: 'Edit lib.rs' }),
    {
      kind: 'mode',
      frame: { event: 'denied', tool_call_id: 'x', tool_kind: 'execute', reason: 'no commands' },
    },
    tool('x', { kind: 'execute', title: 'Run npm test', status: 'rejected' }),
    { kind: 'message', text: 'Done: npm test was refused.', final: false },
    changes(file('/workspace/src/lib.rs')),
  ]
  const at = (id: string) => screen.getByTestId(id)

  it('is laid out the same in every mode, in the order things happened: mode, message, thinking, plan, the calls with the notice between, the files', () => {
    for (const mode of ['plan', 'ask', 'auto_edit', 'auto', null]) {
      const { unmount } = render(<CodingActivity coding={fold(events(mode))} running={false} />)
      const message = screen.getByText('Looking first.')
      if (mode) expect(before(at('mode-line'), message)).toBe(true)
      else expect(screen.queryByTestId('mode-line')).not.toBeInTheDocument()
      expect(before(message, at('thoughts'))).toBe(true)
      expect(before(at('thoughts'), at('plan-checklist'))).toBe(true)
      expect(before(at('plan-checklist'), at('tool-group'))).toBe(true)
      expect(before(at('tool-group'), at('mode-notice'))).toBe(true)
      expect(before(at('mode-notice'), at('tool-call'))).toBe(true)
      expect(before(at('tool-call'), at('changed-files'))).toBe(true)
      expect(at('tool-group')).toHaveTextContent('Read 1 file, edited 1 file')
      expect(at('tool-call')).toHaveTextContent('Declined npm test')
      expect(screen.getAllByTestId('changed-file')).toHaveLength(1)
      expect(screen.queryByText('Let me look.')).not.toBeInTheDocument()
      // The message the turn ended on is its answer, shown as the reply, not in the log.
      expect(screen.queryByText('Done: npm test was refused.')).not.toBeInTheDocument()
      unmount()
    }
  })

  it('leaves thinking at the end of a running turn to the live activity row', () => {
    const coding = fold([tool('r', { kind: 'read' }), { kind: 'thought', text: 'Hmm.' }])
    const { unmount } = render(<CodingActivity coding={coding} running />)
    expect(screen.queryByTestId('thoughts')).not.toBeInTheDocument()
    unmount()
    render(<CodingActivity coding={coding} running={false} />)
    expect(at('thoughts')).toHaveTextContent('Thought')
  })

  it('draws a pending approval in its call’s place, breaking the group', () => {
    render(
      <CodingActivity
        coding={fold([
          tool('a', { kind: 'read' }),
          tool('b', { kind: 'edit', status: 'awaiting_approval' }),
          tool('c', { kind: 'read' }),
        ])}
        running
        approvals={new Map([['b', <p key="b">Approve b?</p>]])}
      />,
    )
    const [first, second] = screen.getAllByTestId('tool-call')
    const approval = screen.getByText('Approve b?')
    expect(before(first!, approval)).toBe(true)
    expect(before(approval, second!)).toBe(true)
    expect(screen.queryByTestId('tool-group')).not.toBeInTheDocument()
  })

  it('says its mode on the block, for whoever styles or tests it', () => {
    render(<CodingActivity coding={fold(events('auto_edit'))} running />)
    expect(at('coding-activity')).toHaveAttribute('data-mode', 'auto_edit')
  })
})
