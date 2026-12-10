/**
 * The presentational picker: what it shows for the server's view of a session, and what it reports when a row is
 * chosen. No network: `SessionModePicker.test.tsx` covers the connected one.
 */
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { copy } from './copy'
import { ModeSelector, ModeWarnings } from './ModeSelector'
import { choicesUnder, freshModes, modesView } from './testing'
import type { SessionModes } from './types'

function setup(modes: SessionModes, props: { saving?: boolean } = {}) {
  const onPick = vi.fn()
  const user = userEvent.setup()
  render(<ModeSelector modes={modes} onPick={onPick} {...props} />)
  return { onPick, user, open: () => user.click(screen.getByTestId('mode-trigger')) }
}

const row = (value: string) => screen.findByTestId(`mode-row-${value}`)

describe('the trigger', () => {
  it("names the mode in force by the harness's own name", () => {
    setup(freshModes)
    const trigger = screen.getByRole('button', { name: 'Session mode: Manual' })
    expect(trigger).toHaveTextContent('Manual')
  })

  it('names the mode that was picked', () => {
    setup(modesView({ desired: 'agent:acceptEdits', current_mode_id: 'acceptEdits' }))
    expect(screen.getByRole('button', { name: 'Session mode: Accept edits' })).toBeInTheDocument()
  })

  it('says it is busy while a pick is saved', () => {
    setup(freshModes, { saving: true })
    expect(screen.getByTestId('mode-trigger')).toHaveAttribute('aria-busy', 'true')
  })
})

describe("the harness's modes", () => {
  it('are the rows, in its order, the one in force chosen and its default tagged', async () => {
    const { open } = setup(freshModes)
    await open()
    const rows = await screen.findAllByRole('menuitemradio')
    expect(rows.map((r) => r.getAttribute('data-testid'))).toEqual([
      'mode-row-agent:plan',
      'mode-row-agent:default',
      'mode-row-agent:acceptEdits',
      'mode-row-agent:bypassPermissions',
    ])
    expect(rows.map((r) => r.getAttribute('aria-checked'))).toEqual([
      'false',
      'true',
      'false',
      'false',
    ])
    expect(within(rows[1]!).getByText(copy.defaultTag)).toBeInTheDocument()
    expect(within(rows[0]!).queryByText(copy.defaultTag)).toBeNull()
    // No submenu of the agent's modes and no rows for Nasiko's four levels: the harness's modes are the list.
    expect(screen.queryAllByRole('menuitem')).toEqual([])
  })

  it('show their own names and descriptions, the level each counts as, and that a change waits', async () => {
    const { open } = setup(freshModes)
    await open()
    const accept = await row('agent:acceptEdits')
    expect(within(accept).getByText('Accept edits')).toBeInTheDocument()
    expect(within(accept).getByText('Automatically accept all file edits')).toBeInTheDocument()
    expect(within(accept).getByText(copy.countsAs('Auto-edit'))).toBeInTheDocument()
    expect(screen.getByText(copy.appliesNext)).toBeInTheDocument()
  })

  it('keep the default tag on the default after another mode is picked', async () => {
    const { open } = setup(
      modesView({ desired: 'agent:plan', current_mode_id: 'plan', effective: 'plan' }),
    )
    await open()
    expect(await row('agent:plan')).toHaveAttribute('aria-checked', 'true')
    expect(within(await row('agent:default')).getByText(copy.defaultTag)).toBeInTheDocument()
  })

  it('report the row chosen as `agent:<id>`, and close', async () => {
    const { open, user, onPick } = setup(freshModes)
    await open()
    await user.click(await row('agent:acceptEdits'))
    expect(onPick).toHaveBeenCalledTimes(1)
    expect(onPick).toHaveBeenCalledWith('agent:acceptEdits')
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
  })

  it('count the row already shown as a pick: a default can be pinned', async () => {
    const { open, user, onPick } = setup(freshModes)
    await open()
    await user.click(await row('agent:default'))
    expect(onPick).toHaveBeenCalledWith('agent:default')
  })

  it('can be chosen from the keyboard', async () => {
    const { user, onPick } = setup(freshModes)
    screen.getByTestId('mode-trigger').focus()
    await user.keyboard('{Enter}')
    await screen.findAllByRole('menuitemradio')
    await user.keyboard('{ArrowDown}')
    await user.keyboard('{Enter}')
    expect(onPick).toHaveBeenCalledTimes(1)
    expect(onPick.mock.calls[0]![0]).toMatch(/^agent:/)
  })

  it('wait for a save that is running', async () => {
    const { open, user, onPick } = setup(freshModes, { saving: true })
    await open()
    await user.click(await row('agent:plan'))
    expect(onPick).not.toHaveBeenCalled()
  })
})

describe("above the agent's ceiling", () => {
  const capped = modesView({ ceiling: 'ask', modes: choicesUnder('ask') })

  it('a row is disabled, with the reason inside it, and picks nothing', async () => {
    const { open, user, onPick } = setup(capped)
    await open()
    for (const id of ['acceptEdits', 'bypassPermissions']) {
      const disabled = await row(`agent:${id}`)
      expect(disabled).toHaveAttribute('aria-disabled', 'true')
      expect(within(disabled).getByText('Above what this agent allows')).toBeInTheDocument()
      await user.click(disabled)
    }
    expect(onPick).not.toHaveBeenCalled()
  })

  it('the rows under it can still be picked', async () => {
    const { open, user, onPick } = setup(capped)
    await open()
    const plan = await row('agent:plan')
    expect(plan).not.toHaveAttribute('aria-disabled', 'true')
    await user.click(plan)
    expect(onPick).toHaveBeenCalledWith('agent:plan')
  })
})

describe('the warnings', () => {
  it('list what the server said, with a name for the group', () => {
    render(
      <ModeWarnings
        warnings={['this agent allows at most ask, so Bypass permissions runs as Manual', 'second']}
      />,
    )
    const list = screen.getByRole('list', { name: copy.warningsLabel })
    expect(within(list).getAllByRole('listitem')).toHaveLength(2)
    expect(list).toHaveTextContent(
      'this agent allows at most ask, so Bypass permissions runs as Manual',
    )
  })

  it('show nothing when there are none', () => {
    const { container } = render(<ModeWarnings warnings={[]} />)
    expect(container).toBeEmptyDOMElement()
  })
})
