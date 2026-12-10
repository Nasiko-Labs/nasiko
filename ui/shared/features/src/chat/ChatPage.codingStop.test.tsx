/**
 * Stopping a coding turn on its session's page (`/code/<id>`): Esc in the composer is Stop, Stop reads "Stopping…" and
 * is held with a counting line until the stop lands, and Force stop, once offered, stops reading the turn here and says
 * the agent may still be running (the server can't suspend a session a turn holds). Also the composer's "/" menu of the
 * session's commands, whose Esc closes the menu and leaves the turn running.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { chatMockCodingTasks } from '@nasiko/mocks/chatStore'
import { SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'
import { tuning } from './tuning'

setupPinnedSeed()

const FORCE_AFTER = tuning.FORCE_STOP_AFTER_MS
let releaseCancels = () => undefined as void

afterEach(() => {
  releaseCancels()
  tuning.FORCE_STOP_AFTER_MS = FORCE_AFTER
  clearChatRegistry()
  clearDrafts()
})

/** `tasks/cancel` waits until `releaseCancels()`: the stop doesn't land meanwhile. Other proxy calls go through. */
function holdCancels() {
  let release!: () => void
  const gate = new Promise<void>((r) => (release = r))
  releaseCancels = release
  server.use(
    http.post('/api/agents/:id', async ({ request }) => {
      const body = (await request.clone().json()) as { method?: string }
      if (body.method === 'tasks/cancel') await gate
      return undefined
    }),
  )
}

async function openSeeded() {
  configureMocks({ chatVariants: ['coding-session'] })
  renderApp(`/code/${SEEDED_CODING_SESSION}`)
  await screen.findByText(/three cases: UTC, a positive offset and a negative one/)
}

const composer = () => screen.getByLabelText('Message Codex')
/** Said through the page's live region (StatusAnnouncer). */
const announced = (text: string) =>
  waitFor(() =>
    expect(screen.getAllByRole('status').some((r) => r.textContent?.includes(text))).toBe(true),
  )

async function startTurn() {
  await userEvent.type(composer(), 'Does the date helper handle time zones?')
  await userEvent.click(screen.getByRole('button', { name: copy.send }))
  await screen.findByRole('button', { name: copy.stopTurn })
}

describe('stopping a coding turn', () => {
  it('Esc in the composer stops it: Stopping… is held with a counting line until it lands', async () => {
    holdCancels()
    await openSeeded()
    await startTurn()
    composer().focus()
    await userEvent.keyboard('{Escape}')
    const held = await screen.findByRole('button', { name: copy.stoppingTurn })
    expect(held).toHaveAttribute('aria-disabled', 'true')
    expect(screen.getByTestId('turn-stopping')).toHaveTextContent(copy.stoppingFor(0))
    await announced(copy.announceStopping)
    // A second press, by click or key, sends nothing more.
    await userEvent.click(held)
    expect(screen.queryByRole('button', { name: copy.forceStop })).toBeNull()

    releaseCancels()
    await waitFor(() => expect(chatMockCodingTasks().map((t) => t.live)).toEqual([false]), {
      timeout: 8000,
    })
    expect(await screen.findByRole('button', { name: copy.send })).toBeInTheDocument()
    expect(screen.queryByTestId('turn-stopping')).toBeNull()
  })

  it('Force stop stops reading here and says the agent may still be running', async () => {
    holdCancels()
    tuning.FORCE_STOP_AFTER_MS = 0
    await openSeeded()
    await startTurn()
    await userEvent.click(screen.getByRole('button', { name: copy.stopTurn }))
    await userEvent.click(await screen.findByRole('button', { name: copy.forceStop }))
    expect(await screen.findByTestId('turn-force-stopped')).toHaveTextContent(
      copy.forceStopped('Codex'),
    )
    // The page is free again, while the turn on the server hasn't been cancelled yet.
    expect(await screen.findByRole('button', { name: copy.send })).toBeInTheDocument()
    expect(chatMockCodingTasks().map((t) => t.live)).toEqual([true])
    await announced(copy.forceStopped('Codex'))
  })
})

describe('the "/" menu', () => {
  it('lists the session’s commands, and its Esc leaves a running turn alone', async () => {
    holdCancels()
    await openSeeded()
    await userEvent.type(composer(), '/re')
    const menu = screen.getByRole('listbox', { name: copy.commandsLabel })
    expect(
      within(menu)
        .getAllByRole('option')
        .map((o) => o.textContent),
    ).toEqual([expect.stringMatching(/^\/review/)])
    await userEvent.keyboard('{Enter}')
    expect(composer()).toHaveValue('/review ')

    await userEvent.clear(composer())
    await startTurn()
    await userEvent.type(composer(), '/')
    expect(screen.getByRole('listbox', { name: copy.commandsLabel })).toBeInTheDocument()
    await userEvent.keyboard('{Escape}')
    expect(screen.queryByRole('listbox', { name: copy.commandsLabel })).toBeNull()
    expect(screen.getByRole('button', { name: copy.stopTurn })).toBeInTheDocument()
    expect(chatMockCodingTasks().map((t) => t.live)).toEqual([true])
  })
})
