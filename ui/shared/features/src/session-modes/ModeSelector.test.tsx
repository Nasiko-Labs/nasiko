/**
 * The presentational picker: what it shows for the server's view of a session, and what it reports when a row is
 * chosen. No network: `SessionModePicker.test.tsx` covers the connected one.
 */
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { describe, expect, it, vi } from 'vitest'
import { copy } from './copy'
import { ModeSelector, ModeWarnings } from './ModeSelector'
import {
  agentModes,
  cappedAt,
  chooseByKeyboard,
  freshModes,
  modesView,
  openAgentModes,
} from './testing'
import type { SessionModes } from './types'

function setup(modes: SessionModes, props: { saving?: boolean } = {}) {
  const onPick = vi.fn()
  const user = userEvent.setup()
  render(<ModeSelector modes={modes} onPick={onPick} {...props} />)
  return { onPick, user, open: () => user.click(screen.getByTestId('mode-trigger')) }
}

const row = (value: string) => screen.findByTestId(`mode-row-${value}`)

describe('the trigger', () => {
  it('names the mode in force, and says default until one is picked', () => {
    setup(freshModes)
    const trigger = screen.getByRole('button', { name: 'Session mode: Auto (default)' })
    expect(trigger).toHaveTextContent('Auto (default)')
  })

  it('names the mode that was picked', () => {
    setup(modesView({ desired: 'ask', effective: 'ask', managed: true }))
    expect(screen.getByRole('button', { name: 'Session mode: Ask' })).toBeInTheDocument()
  })

  it("carries the agent's own name when one of its modes was picked", () => {
    setup(
      modesView({
        desired: 'agent:plan',
        effective: 'plan',
        managed: true,
        agent_modes: agentModes,
      }),
    )
    expect(screen.getByRole('button', { name: 'Session mode: Plan Mode' })).toBeInTheDocument()
  })

  it('says it is busy while a pick is saved', () => {
    setup(freshModes, { saving: true })
    expect(screen.getByTestId('mode-trigger')).toHaveAttribute('aria-busy', 'true')
  })
})

describe('the four modes', () => {
  it('are rows in order, the one in force chosen and tagged as the default', async () => {
    const { open } = setup(freshModes)
    await open()
    const rows = await screen.findAllByRole('menuitemradio')
    expect(rows.map((r) => r.getAttribute('data-testid'))).toEqual([
      'mode-row-plan',
      'mode-row-ask',
      'mode-row-auto_edit',
      'mode-row-auto',
    ])
    expect(rows.map((r) => r.getAttribute('aria-checked'))).toEqual([
      'false',
      'false',
      'false',
      'true',
    ])
    expect(within(rows[3]!).getByText(copy.defaultTag)).toBeInTheDocument()
    expect(within(rows[0]!).queryByText(copy.defaultTag)).toBeNull()
  })

  it('say what each one does, and that a change waits for the next message', async () => {
    const { open } = setup(freshModes)
    await open()
    expect(await screen.findByText(/Never edits, deletes or runs anything/)).toBeInTheDocument()
    expect(screen.getByText(copy.appliesNext)).toBeInTheDocument()
  })

  it('drop the default tag once a mode is picked', async () => {
    const { open } = setup(modesView({ desired: 'auto', effective: 'auto', managed: true }))
    await open()
    await screen.findAllByRole('menuitemradio')
    expect(screen.queryByText(copy.defaultTag)).toBeNull()
  })

  it('report the row chosen, and close', async () => {
    const { open, user, onPick } = setup(freshModes)
    await open()
    await user.click(await row('plan'))
    expect(onPick).toHaveBeenCalledTimes(1)
    expect(onPick).toHaveBeenCalledWith('plan')
    await waitFor(() => expect(screen.queryByRole('menu')).toBeNull())
  })

  it('count the row already shown as a pick: a default can be pinned', async () => {
    const { open, user, onPick } = setup(freshModes)
    await open()
    await user.click(await row('auto'))
    expect(onPick).toHaveBeenCalledWith('auto')
  })

  it('can be chosen from the keyboard', async () => {
    const { user, onPick } = setup(freshModes)
    screen.getByTestId('mode-trigger').focus()
    await user.keyboard('{Enter}')
    await screen.findAllByRole('menuitemradio')
    await user.keyboard('{ArrowDown}')
    await user.keyboard('{Enter}')
    expect(onPick).toHaveBeenCalledTimes(1)
    expect(['plan', 'ask', 'auto_edit', 'auto']).toContain(onPick.mock.calls[0]![0])
  })

  it('wait for a save that is running', async () => {
    const { open, user, onPick } = setup(freshModes, { saving: true })
    await open()
    await user.click(await row('plan'))
    expect(onPick).not.toHaveBeenCalled()
  })
})

describe("above the agent's ceiling", () => {
  const capped = modesView({
    desired: null,
    effective: 'ask',
    managed: true,
    ceiling: 'ask',
    canonical: cappedAt('ask'),
  })

  it('a row is disabled, with the reason inside it, and picks nothing', async () => {
    const { open, user, onPick } = setup(capped)
    await open()
    for (const mode of ['auto_edit', 'auto']) {
      const disabled = await row(mode)
      expect(disabled).toHaveAttribute('aria-disabled', 'true')
      expect(within(disabled).getByText('Above what this agent allows')).toBeInTheDocument()
      await user.click(disabled)
    }
    expect(onPick).not.toHaveBeenCalled()
  })

  it('the rows under it can still be picked', async () => {
    const { open, user, onPick } = setup(capped)
    await open()
    const ask = await row('ask')
    expect(ask).not.toHaveAttribute('aria-disabled', 'true')
    await user.click(ask)
    expect(onPick).toHaveBeenCalledWith('ask')
  })
})

describe("the agent's own modes", () => {
  it('have no submenu until the agent has advertised some', async () => {
    const { open } = setup(freshModes)
    await open()
    await screen.findAllByRole('menuitemradio')
    expect(screen.queryByRole('menuitem', { name: copy.agentModes })).toBeNull()
  })

  it('sit in a submenu of their own, each with the mode it counts as', async () => {
    const { open, user, onPick } = setup(modesView({ agent_modes: agentModes }))
    await open()
    expect(screen.queryByTestId('mode-row-agent:plan')).toBeNull()
    await openAgentModes(user)

    const plan = await row('agent:plan')
    expect(within(plan).getByText('Plan Mode')).toBeInTheDocument()
    expect(within(plan).getByText('Plans without making changes')).toBeInTheDocument()
    expect(within(plan).getByText(copy.countsAs('Plan'))).toBeInTheDocument()
    await chooseByKeyboard(user, plan)
    expect(onPick).toHaveBeenCalledTimes(1)
    expect(onPick).toHaveBeenCalledWith('agent:plan')
  })

  it('cannot be picked above the ceiling, or where the harness resets no other way', async () => {
    const { open, user, onPick } = setup(modesView({ agent_modes: agentModes }))
    await open()
    await openAgentModes(user)

    const above = await row('agent:bypassPermissions')
    expect(above).toHaveAttribute('aria-disabled', 'true')
    expect(within(above).getByText('Above what this agent allows')).toBeInTheDocument()
    const displayOnly = await row('agent:read-only')
    expect(displayOnly).toHaveAttribute('aria-disabled', 'true')
    expect(within(displayOnly).getByText("Can't be picked here")).toBeInTheDocument()
    await chooseByKeyboard(user, above)
    await chooseByKeyboard(user, displayOnly)
    expect(onPick).not.toHaveBeenCalled()
  })

  it('show the one picked as chosen, and none of the four', async () => {
    const { open, user } = setup(
      modesView({
        desired: 'agent:plan',
        effective: 'plan',
        managed: true,
        agent_modes: agentModes,
      }),
    )
    await open()
    const canonical = await screen.findAllByRole('menuitemradio')
    expect(canonical.map((r) => r.getAttribute('aria-checked'))).toEqual([
      'false',
      'false',
      'false',
      'false',
    ])
    await openAgentModes(user)
    expect(await row('agent:plan')).toHaveAttribute('aria-checked', 'true')
  })
})

describe('the warnings', () => {
  it('list what the server said, with a name for the group', () => {
    render(
      <ModeWarnings warnings={['this agent allows at most ask, so auto runs as ask', 'second']} />,
    )
    const list = screen.getByRole('list', { name: copy.warningsLabel })
    expect(within(list).getAllByRole('listitem')).toHaveLength(2)
    expect(list).toHaveTextContent('this agent allows at most ask, so auto runs as ask')
  })

  it('show nothing when there are none', () => {
    const { container } = render(<ModeWarnings warnings={[]} />)
    expect(container).toBeEmptyDOMElement()
  })
})
