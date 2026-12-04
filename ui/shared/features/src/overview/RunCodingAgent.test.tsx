/**
 * Home's "Run a coding agent" card, Code's way in: one button per harness the catalog lists (to the launcher on that
 * harness), how the caller's sessions stand, and nothing at all while the catalog lists none (`?mock=coding-off`).
 */
import { screen, waitFor, within } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { codingSessionsMockState, SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() => server.events.removeAllListeners())

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const card = () => screen.findByTestId('home-run-coding-agent', {}, { timeout: 8000 })

it('offers each harness, opening Code on it', async () => {
  renderApp('/')
  const c = await card()
  expect(within(c).getByRole('heading', { level: 2, name: copy.code.title })).toBeInTheDocument()
  expect(c).toHaveTextContent(copy.code.line)
  const buttons = within(within(c).getByRole('list', { name: copy.code.harnesses })).getAllByRole(
    'link',
  )
  expect(buttons.map((b) => [b.textContent, b.getAttribute('href')])).toEqual([
    ['Claude Code', '/code?harness=claude-code'],
    ['Codex', '/code?harness=codex'],
    ['OpenCode', '/code?harness=opencode'],
  ])
  expect(within(c).getByRole('link', { name: /^Coding sessions\s*$/ })).toHaveAttribute(
    'href',
    '/code',
  )
  // No sessions yet: no count line.
  await new Promise((r) => setTimeout(r, 50))
  expect(within(c).queryByTestId('coding-session-counts')).toBeNull()
})

it('counts the running and the sleeping sessions', async () => {
  configureMocks({ chatVariants: ['coding-session'] })
  await fetch(url('/api/sessions'))
  for (const harness of ['codex', 'opencode'])
    await fetch(url('/api/sessions'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness }),
    })
  const [, second] = codingSessionsMockState().sessions.filter(
    (s) => s.session_id !== SEEDED_CODING_SESSION,
  )
  codingSessionsMockState().setRuntimeState(second!.session_id, 'running')
  renderApp('/')
  // Opened (starting) and running count as running; the seeded one sleeps.
  expect(await within(await card()).findByTestId('coding-session-counts')).toHaveTextContent(
    '2 sessions running · 1 sleeping',
  )
})

it('is absent while coding sessions are off', async () => {
  configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-off'] })
  const rec = recordRequests()
  renderApp('/')
  await waitFor(() => expect(rec.urls.some((u) => u.pathname === '/api/harnesses')).toBe(true))
  await screen.findByTestId('overview-needs', {}, { timeout: 8000 })
  await new Promise((r) => setTimeout(r, 50))
  expect(screen.queryByTestId('home-run-coding-agent')).toBeNull()
  rec.stop()
})

it('says one of each in the singular', () => {
  expect(copy.code.counts(1, 3)).toBe('1 session running · 3 sleeping')
  expect(copy.code.counts(0, 1)).toBe('1 session sleeping')
  expect(copy.code.counts(0, 0)).toBeNull()
})
