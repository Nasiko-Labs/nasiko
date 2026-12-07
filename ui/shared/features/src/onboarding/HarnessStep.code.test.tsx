/**
 * The starting guide's Coding harnesses step. While coding sessions can run, it leads with running one in Nasiko (a
 * tile per harness into Code's launcher, leaving the guide as its other ways out do) and folds the CLI commands under
 * "Prefer your own machine?"; with no harness listed (`?mock=coding-off`) it is the CLI commands alone.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent, { type UserEvent } from '@testing-library/user-event'
import { afterEach, expect, it, vi } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'
import { clearSeededDeploys } from './api'
import { copy } from './copy'

// As OnboardingDialog.test.tsx: a short hold keeps the flow quick.
vi.mock('./logic', async (importOriginal) => ({
  ...(await importOriginal<typeof import('./logic')>()),
  CONTINUE_HOLD_SECONDS: 2,
}))

setupPinnedSeed()
afterEach(() => {
  clearSeededDeploys()
  server.events.removeAllListeners()
})

/** A first-time user; `off`: coding sessions switched off (`?mock=coding-off`). */
const firstTime = (coding: 'on' | 'off' = 'on') =>
  configureMocks({
    onboarding: { persona: null, completed: false },
    variant: null,
    chatVariants: coding === 'off' ? ['coding-off'] : [],
  })

async function advance(user: UserEvent, name: RegExp = /continue/i) {
  const button = screen.getByRole('button', { name })
  await waitFor(() => expect(button).not.toHaveAttribute('aria-disabled', 'true'))
  await user.click(button)
}

/** Through the guide to its Coding harnesses step, whose heading is `title`. */
async function harnessStep(user: UserEvent, title: string) {
  await screen.findByRole('dialog', { name: /welcome to nasiko/i })
  await advance(user, /get started/i)
  await screen.findByRole('heading', { name: '2. Your model key' })
  await advance(user)
  await screen.findByRole('heading', { name: title }, { timeout: 8000 })
}

const commands = () => screen.queryAllByText(/^(curl|nasiko) /)

it('leads with running a coding agent in Nasiko, the CLI commands folded under it', async () => {
  firstTime()
  const user = userEvent.setup()
  renderApp('/')
  await harnessStep(user, copy.harness.run.title)
  const tiles = screen.getAllByTestId('run-in-nasiko')
  expect(tiles.map((t) => t.getAttribute('href'))).toEqual([
    '/code?harness=claude-code',
    '/code?harness=codex',
    '/code?harness=opencode',
  ])
  expect(tiles[0]).toHaveTextContent(`Claude Code${copy.harness.run.start}`)
  expect(screen.getByText(copy.harness.run.stepSub)).toBeInTheDocument()
  // Folded until asked for.
  expect(commands()).toEqual([])
  await user.click(screen.getByRole('button', { name: /Prefer your own machine/ }))
  expect(commands()).toHaveLength(2)
})

it('opens Code on the harness picked, closing the guide', async () => {
  firstTime()
  const user = userEvent.setup()
  const { router } = renderApp('/')
  await harnessStep(user, copy.harness.run.title)
  const list = screen.getByRole('list', { name: copy.harness.run.title })
  await user.click(within(list).getByRole('link', { name: /Codex/ }))
  await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
  expect(router.state.location.search).toMatchObject({ harness: 'codex' })
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
})

it('is the CLI commands alone while coding sessions are off', async () => {
  firstTime('off')
  const user = userEvent.setup()
  renderApp('/')
  await harnessStep(user, copy.harness.title)
  expect(commands()).toHaveLength(2)
  expect(screen.queryByTestId('run-in-nasiko')).toBeNull()
  expect(screen.queryByTestId('local-setup')).toBeNull()
  expect(screen.getByText(copy.steps.harness.sub)).toBeInTheDocument()
})
