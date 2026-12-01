/**
 * The pieces that show a harness turn by mode: the split/unified diff, the changed files, the mode notes, folded
 * thoughts, the turn summary, and how the calls and panels are laid out for `plan`, `ask`, `auto_edit` and `auto`.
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
import { summarize } from './codingSummary'
import { ChangedFiles } from './components/ChangedFiles'
import { CodingActivity } from './components/CodingActivity'
import { FileDiffView } from './components/FileDiffView'
import { ModeNotes } from './components/ModeNotes'
import { Thoughts } from './components/Thoughts'
import { ToolCallList } from './components/ToolCallList'
import { TurnSummary } from './components/TurnSummary'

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
    changes(file('src/a.rs'), file('src/b.rs', { added: 5, removed: 0, op: 'add' })),
  ])

  it('names each file with its change and counts, and totals them', () => {
    render(<ChangedFiles files={changedFiles(state)} />)
    expect(screen.getByText('2 files · +7 −1')).toBeInTheDocument()
    const rows = screen.getAllByTestId('changed-file')
    expect(rows).toHaveLength(2)
    expect(within(rows[0]!).getByText('src/a.rs')).toBeInTheDocument()
    expect(within(rows[0]!).getByText('2 added')).toBeInTheDocument()
    expect(within(rows[1]!).getByText('New file')).toBeInTheDocument()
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
    expect(screen.getByText('2 files · +7 −1')).toBeInTheDocument()
    expect(screen.queryByTestId('changed-file')).not.toBeInTheDocument()
  })

  it('draws nothing when no file changed', () => {
    const { container } = render(<ChangedFiles files={[]} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('the mode notes', () => {
  it('say the mode the turn runs in, in the picker’s names', () => {
    for (const [canonical, label] of [
      ['plan', 'Plan mode'],
      ['ask', 'Ask mode'],
      ['auto_edit', 'Auto-edit mode'],
      ['auto', 'Auto mode'],
    ] as const) {
      const { unmount } = render(<ModeNotes coding={fold([inMode(canonical)])} />)
      expect(screen.getByText(label)).toBeInTheDocument()
      unmount()
    }
  })

  it('say why the mode is not what was asked, and the agent’s own mode', () => {
    render(
      <ModeNotes
        coding={fold([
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
        ])}
      />,
    )
    expect(screen.getByText('Ask mode')).toBeInTheDocument()
    expect(screen.getByText("the agent's “default” mode")).toBeInTheDocument()
    expect(
      screen.getByText('this agent allows at most ask, so auto runs as ask'),
    ).toBeInTheDocument()
  })

  it('tell of a switch the agent made and of a call the mode refused', () => {
    render(
      <ModeNotes
        coding={fold([
          inMode('plan'),
          { kind: 'mode', frame: { event: 'switched', agent_mode_id: 'acceptEdits', by: 'agent' } },
          {
            kind: 'mode',
            frame: {
              event: 'denied',
              tool_call_id: 'c1',
              tool_kind: 'edit',
              reason: 'plan mode never edits',
            },
          },
        ])}
      />,
    )
    expect(screen.getByText('The agent switched to its “acceptEdits” mode.')).toBeInTheDocument()
    expect(screen.getByText('Refused edit: plan mode never edits')).toBeInTheDocument()
  })

  it('are not a live region: the page’s announcer is the only one', () => {
    render(<ModeNotes coding={fold([inMode('plan')])} />)
    expect(screen.queryByRole('alert')).not.toBeInTheDocument()
    expect(screen.queryByRole('status')).not.toBeInTheDocument()
  })

  it('draw nothing for a turn that has said nothing of its mode', () => {
    const { container } = render(<ModeNotes coding={emptyCoding()} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('what the agent thought', () => {
  it('is folded until opened', async () => {
    render(<Thoughts text="First I will read the file." />)
    expect(screen.queryByText('First I will read the file.')).not.toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: /Thinking/ }))
    expect(screen.getByText('First I will read the file.')).toBeInTheDocument()
  })

  it('draws nothing when there was no thought', () => {
    const { container } = render(<Thoughts text={'  \n'} />)
    expect(container).toBeEmptyDOMElement()
  })
})

describe('the turn summary', () => {
  it('names the files changed and the commands run, with the failures', () => {
    const coding = fold([
      changes(file('src/a.rs'), file('src/b.rs', { added: 5, removed: 0 })),
      tool('c1', { kind: 'execute', title: 'Run tests', status: 'completed' }),
      tool('c2', { kind: 'execute', title: 'Deploy', status: 'failed' }),
      tool('c3', { kind: 'edit', status: 'completed' }),
    ])
    render(<TurnSummary summary={summarize(coding)} />)
    const summary = screen.getByTestId('turn-summary')
    expect(within(summary).getByText('Changed 2 files (+7 −1)')).toBeInTheDocument()
    expect(within(summary).getByText('src/a.rs')).toBeInTheDocument()
    expect(within(summary).getByText('Ran 2 commands, 1 failed')).toBeInTheDocument()
    expect(within(summary).getByText('Run tests')).toBeInTheDocument()
    expect(within(summary).getByText('Deploy')).toBeInTheDocument()
    expect(within(summary).getByText('3 tool calls, 1 failed')).toBeInTheDocument()
  })

  it('says so when nothing changed and nothing ran', () => {
    render(<TurnSummary summary={summarize(emptyCoding())} />)
    expect(screen.getByText('No files changed')).toBeInTheDocument()
    expect(screen.getByText('Ran no commands')).toBeInTheDocument()
  })

  it('names the first few and counts the rest', () => {
    const many = Array.from({ length: 13 }, (_, i) => file(`f${i}.rs`))
    render(<TurnSummary summary={summarize(fold([changes(...many)]))} />)
    expect(screen.getByText('…and 3 more')).toBeInTheDocument()
    expect(screen.queryByText('f12.rs')).not.toBeInTheDocument()
  })
})

describe('the calls, by mode', () => {
  const calls = fold([
    tool('r', { kind: 'read', title: 'Read lib.rs', locations: [{ path: 'src/lib.rs', line: 4 }] }),
    tool('s', { kind: 'search', title: 'Search TODO' }),
    tool('e', { kind: 'edit', title: 'Edit lib.rs' }),
  ])
  const list = (mode: string | null, coding = calls) => (
    <ToolCallList tools={Object.values(coding.tools)} mode={mode} />
  )

  it('in plan, shows a call that only reads or searches as one quiet line and the rest as rows', () => {
    render(list('plan'))
    const quiet = screen.getAllByTestId('tool-call-compact')
    expect(quiet.map((row) => row.textContent)).toEqual([
      expect.stringContaining('Read lib.rs'),
      expect.stringContaining('Search TODO'),
    ])
    expect(within(quiet[0]!).getByText('src/lib.rs:4')).toBeInTheDocument()
    expect(screen.getAllByTestId('tool-call')).toHaveLength(1)
    expect(within(screen.getByTestId('tool-call')).getByText('Edit lib.rs')).toBeInTheDocument()
  })

  it('in plan, still gives a quiet call a full row when it failed, is risky or was refused', () => {
    const coding = fold([
      tool('f', { kind: 'read', title: 'Read secrets', status: 'failed' }),
      tool('k', {
        kind: 'search',
        title: 'Search outside',
        risk: { severity: 'high', reasons: [] },
      }),
      tool('d', {
        kind: 'read',
        title: 'Read denied',
        authorization: { decision: 'deny', mode: 'plan', decided_by: 'mode_gate', enforced: true },
      }),
      tool('w', { kind: 'read', title: 'Read waiting', status: 'awaiting_approval' }),
    ])
    render(list('plan', coding))
    expect(screen.queryByTestId('tool-call-compact')).not.toBeInTheDocument()
    expect(screen.getAllByTestId('tool-call')).toHaveLength(4)
  })

  it('in other modes, every call is a row', () => {
    for (const mode of ['ask', 'auto_edit', null]) {
      const { unmount } = render(list(mode))
      expect(screen.getAllByTestId('tool-call')).toHaveLength(3)
      expect(screen.queryByTestId('tool-call-compact')).not.toBeInTheDocument()
      unmount()
    }
  })

  it('in auto, folds them into one timeline that says how many, how many failed and what is going', async () => {
    const coding = fold([
      tool('a', { title: 'Edit a', status: 'completed' }),
      tool('b', { title: 'Deploy', status: 'failed' }),
      tool('c', { title: 'Run suite', status: 'in_progress' }),
    ])
    render(list('auto', coding))
    const timeline = screen.getByTestId('tool-timeline')
    expect(
      within(timeline).getByText('3 tool calls · 1 failed · running: Run suite'),
    ).toBeInTheDocument()
    expect(within(timeline).queryByTestId('tool-call')).not.toBeInTheDocument()
    await userEvent.click(within(timeline).getByRole('button', { name: /Timeline/ }))
    expect(within(timeline).getAllByTestId('tool-call')).toHaveLength(3)
  })

  it('draws nothing for no calls in any mode', () => {
    for (const mode of ['plan', 'auto', null]) {
      const { container, unmount } = render(<ToolCallList tools={[]} mode={mode} />)
      expect(container).toBeEmptyDOMElement()
      unmount()
    }
  })
})

describe('a harness turn laid out for its mode', () => {
  const events = (mode: string | null): CodingEvent[] => [
    ...(mode ? [inMode(mode)] : []),
    { kind: 'plan', entries: [{ content: 'Fix it', status: 'in_progress', priority: 'high' }] },
    { kind: 'thought', text: 'Let me look.' },
    tool('r', { kind: 'read', title: 'Read lib.rs' }),
    tool('e', { kind: 'edit', title: 'Edit lib.rs' }),
    tool('x', { kind: 'execute', title: 'Run tests' }),
    changes(file('src/lib.rs')),
  ]
  const show = (mode: string | null, turnOver = true) =>
    render(<CodingActivity coding={fold(events(mode))} turnOver={turnOver} />)
  const at = (id: string) => screen.getByTestId(id)

  it('plan: the checklist first, then the calls, the quiet ones compact', () => {
    show('plan')
    expect(before(at('plan-checklist'), at('tool-calls'))).toBe(true)
    expect(screen.getAllByTestId('tool-call-compact')).toHaveLength(1)
    expect(screen.queryByTestId('turn-summary')).not.toBeInTheDocument()
  })

  it('ask: every call as a row, then the changed files', () => {
    show('ask')
    expect(screen.getAllByTestId('tool-call')).toHaveLength(3)
    expect(before(at('tool-calls'), at('changed-files'))).toBe(true)
    expect(screen.queryByTestId('turn-summary')).not.toBeInTheDocument()
  })

  it('auto_edit: the changed files first, open, then the calls', () => {
    show('auto_edit')
    expect(before(at('changed-files'), at('tool-calls'))).toBe(true)
    expect(screen.getAllByTestId('changed-file')).toHaveLength(1)
    expect(screen.queryByTestId('turn-summary')).not.toBeInTheDocument()
  })

  it('auto: one folded timeline, the changed files folded, and a summary once the turn is over', () => {
    show('auto')
    expect(screen.getByTestId('tool-timeline')).toBeInTheDocument()
    expect(screen.queryByTestId('tool-calls')).not.toBeInTheDocument()
    expect(screen.queryByTestId('changed-file')).not.toBeInTheDocument()
    expect(within(at('changed-files')).getByText('1 file · +2 −1')).toBeInTheDocument()
    const summary = at('turn-summary')
    expect(within(summary).getByText('Changed 1 file (+2 −1)')).toBeInTheDocument()
    expect(within(summary).getByText('Run tests')).toBeInTheDocument()
  })

  it('auto: no summary while the turn is still going', () => {
    show('auto', false)
    expect(screen.queryByTestId('turn-summary')).not.toBeInTheDocument()
    expect(screen.getByTestId('tool-timeline')).toBeInTheDocument()
  })

  it('no mode known: the calls as rows, then the changed files', () => {
    show(null)
    expect(screen.getAllByTestId('tool-call')).toHaveLength(3)
    expect(before(at('tool-calls'), at('changed-files'))).toBe(true)
    expect(screen.queryByTestId('mode-notes')).not.toBeInTheDocument()
  })

  it('every mode: the mode, the plan and the thoughts, the thoughts folded', () => {
    for (const mode of ['plan', 'ask', 'auto_edit', 'auto']) {
      const { unmount } = show(mode)
      expect(screen.getByTestId('mode-notes')).toBeInTheDocument()
      expect(screen.getByTestId('plan-checklist')).toBeInTheDocument()
      expect(screen.getByTestId('thoughts')).toBeInTheDocument()
      expect(screen.queryByText('Let me look.')).not.toBeInTheDocument()
      unmount()
    }
  })

  it('says its mode on the block, for whoever styles or tests it', () => {
    show('auto_edit')
    expect(at('coding-activity')).toHaveAttribute('data-mode', 'auto_edit')
  })
})
