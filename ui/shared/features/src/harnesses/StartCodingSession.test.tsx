/**
 * Coding harnesses' header button into Code ("Start a coding session"), shown only while Code lists a harness.
 */
import { screen, waitFor } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() => server.events.removeAllListeners())

it('links to Code from the header', async () => {
  renderApp('/harnesses')
  expect(
    await screen.findByRole('link', { name: copy.startCodingSession }, { timeout: 8000 }),
  ).toHaveAttribute('href', '/code')
})

it('is absent while coding sessions are off', async () => {
  configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-off'] })
  const rec = recordRequests()
  renderApp('/harnesses')
  await screen.findByRole('heading', { level: 1, name: copy.title })
  await waitFor(() => expect(rec.urls.some((u) => u.pathname === '/api/harnesses')).toBe(true))
  await new Promise((r) => setTimeout(r, 50))
  expect(screen.queryByRole('link', { name: copy.startCodingSession })).toBeNull()
  rec.stop()
})
