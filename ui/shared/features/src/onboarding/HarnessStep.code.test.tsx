/**
 * The starting guide's Coding harnesses step links into Code ("Run one on Open Runtime"), leaving the guide as its
 * other ways out do; with no harness listed (`?mock=coding-off`) there is no link.
 */
import { screen, waitFor } from '@testing-library/react'
import userEvent, { type UserEvent } from '@testing-library/user-event'
import { afterEach, expect, it, vi } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequests, server } from '@nasiko/testing/setup'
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

/** Through the guide to its Coding harnesses step. */
async function harnessStep(user: UserEvent) {
  await screen.findByRole('dialog', { name: /welcome to nasiko/i })
  await advance(user, /get started/i)
  await screen.findByRole('heading', { name: '2. Your model key' })
  await advance(user)
  await screen.findByRole('heading', { name: copy.harness.title })
}

it('links to Code, closing the guide', async () => {
  firstTime()
  const user = userEvent.setup()
  const { router } = renderApp('/')
  await harnessStep(user)
  const link = await screen.findByRole('link', { name: copy.harness.runOnOpenRuntime })
  expect(link).toHaveAttribute('href', '/code')
  await user.click(link)
  await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
  await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
})

it('has no link while coding sessions are off', async () => {
  firstTime('off')
  const rec = recordRequests()
  const user = userEvent.setup()
  renderApp('/')
  await harnessStep(user)
  await waitFor(() => expect(rec.urls.some((u) => u.pathname === '/api/harnesses')).toBe(true))
  await new Promise((r) => setTimeout(r, 50))
  expect(screen.queryByRole('link', { name: copy.harness.runOnOpenRuntime })).toBeNull()
  rec.stop()
})
