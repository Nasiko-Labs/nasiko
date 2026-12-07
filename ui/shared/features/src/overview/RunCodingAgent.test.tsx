/**
 * Home's "Run a coding agent" card, Code's way in: one button per harness the catalog lists (to the launcher on that
 * harness), how the caller's sessions stand, and nothing at all while the catalog lists none (`?mock=coding-off`).
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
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

it('shows on the first-run Home too, under "Works before your first agent": a session needs no agent', async () => {
  server.use(http.get('*/api/agents', () => HttpResponse.json([])))
  renderApp('/')
  const cells = await screen.findByTestId('overview-actions', {}, { timeout: 8000 })
  const c = await card()
  // After the cells, as part of what works before the first agent.
  expect(cells.compareDocumentPosition(c) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
})

it('is absent from the first-run Home while coding sessions are off', async () => {
  configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-off'] })
  server.use(http.get('*/api/agents', () => HttpResponse.json([])))
  const rec = recordRequests()
  renderApp('/')
  await screen.findByTestId('overview-actions', {}, { timeout: 8000 })
  await waitFor(() => expect(rec.urls.some((u) => u.pathname === '/api/harnesses')).toBe(true))
  await new Promise((r) => setTimeout(r, 50))
  expect(screen.queryByTestId('home-run-coding-agent')).toBeNull()
  rec.stop()
})

/** Turns "Did you know?" with Next until a tip linking to `/code` shows, or every tip has. */
async function findCodingTip(tip: HTMLElement) {
  const shown = () => tip.querySelector('[aria-hidden="false"]')
  for (let i = 0; i < copy.tips.items.length; i++) {
    if (shown()?.querySelector('a[href="/code"]')) return shown()
    await userEvent.click(within(tip).getByRole('button', { name: copy.tips.next }))
  }
  return null
}

it('says in "Did you know?" what a coding session is, while they can run', async () => {
  window.history.replaceState(null, '', '/?mock=no-activity')
  configureMocks({ seed, now, loggedIn: true, variant: 'no-spend' })
  renderApp('/')
  const tip = await screen.findByTestId('overview-tip', {}, { timeout: 8000 })
  await card()
  const coding = await findCodingTip(tip)
  expect(coding).toHaveTextContent(copy.tips.items.find((t) => t.to === '/code')!.text)
})

it('leaves the coding tip out while coding sessions are off', async () => {
  window.history.replaceState(null, '', '/?mock=no-activity')
  configureMocks({ seed, now, loggedIn: true, variant: 'no-spend', chatVariants: ['coding-off'] })
  renderApp('/')
  const tip = await screen.findByTestId('overview-tip', {}, { timeout: 8000 })
  expect(tip.querySelector('a[href="/code"]')).toBeNull()
})

it('says one of each in the singular', () => {
  expect(copy.code.counts(1, 3)).toBe('1 session running · 3 sleeping')
  expect(copy.code.counts(0, 1)).toBe('1 session sleeping')
  expect(copy.code.counts(0, 0)).toBeNull()
})
