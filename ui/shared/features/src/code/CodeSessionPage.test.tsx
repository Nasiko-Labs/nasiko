/**
 * `/code/<id>`, a coding session's workspace: the rail of the caller's sessions (the open one marked, New session back
 * to the launcher) beside the session's conversation, Chat's own, with "Code › <title>" as its breadcrumb. The
 * conversation's behaviour is tested where it lives (`chat/ChatPage.codingSession.test.tsx`).
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, expect, it } from 'vitest'
import { copy as chatCopy } from '@nasiko/features/chat/copy'
import { clearDrafts } from '@nasiko/features/chat/drafts'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import { SEEDED_CODING_SESSION, SEEDED_CODING_TURN } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'
import { copy } from './copy'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const transcript = () => within(document.getElementById('chat-transcript')!)

/** The seeded Codex session plus one opened since, so the rail has two. */
async function twoSessions() {
  configureMocks({ chatVariants: ['coding-session'] })
  await fetch(new URL('/api/sessions', globalThis.location.origin))
  const res = await fetch(new URL('/api/sessions', globalThis.location.origin), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ harness: 'claude-code' }),
  })
  return ((await res.json()) as { data: { session_id: string } }).data.session_id
}

it('shows the rail and the conversation, under "Code › <title>"', async () => {
  const other = await twoSessions()
  renderApp(`/code/${SEEDED_CODING_SESSION}`)
  await screen.findByText(/three cases: UTC/)
  expect(transcript().getByText(SEEDED_CODING_TURN.user)).toBeInTheDocument()
  const rail = screen.getByRole('navigation', { name: copy.rail.label })
  const rows = await within(rail).findAllByTestId('code-rail-row')
  expect(rows).toHaveLength(2)
  const open = rows.find((r) => r.getAttribute('aria-current') === 'page')
  expect(open).toHaveTextContent(SEEDED_CODING_TURN.user)
  expect(open).toHaveTextContent(/Codex · nasiko-labs\/date-utils · \d+ hours? ago/)
  expect(open).toHaveTextContent(chatCopy.sessionState.parked)
  expect(rows.find((r) => r !== open)).toHaveAttribute('href', `/code/${other}`)
  const crumbs = screen.getByRole('navigation', { name: 'Breadcrumb' })
  expect(within(crumbs).getByRole('link', { name: 'Coding sessions' })).toHaveAttribute(
    'href',
    '/code',
  )
  expect(crumbs).toHaveTextContent(SEEDED_CODING_TURN.user)
  expect(within(crumbs).queryByRole('link', { name: chatCopy.chatsNav })).toBeNull()
  // The conversation is Chat's: a coding session's composer, its state and repository in the header.
  expect(screen.getByLabelText('Message Codex')).toBeInTheDocument()
  expect(screen.getByTestId('session-state')).toHaveTextContent(chatCopy.sessionState.parked)
})

it('a rail row opens that session; New session goes back to the launcher', async () => {
  const other = await twoSessions()
  const { router } = renderApp(`/code/${SEEDED_CODING_SESSION}`)
  const rail = await screen.findByRole('navigation', { name: copy.rail.label })
  const rows = await within(rail).findAllByTestId('code-rail-row')
  await userEvent.click(rows.find((r) => r.getAttribute('href') === `/code/${other}`)!)
  await waitFor(() => expect(router.state.location.pathname).toBe(`/code/${other}`))
  expect(await screen.findByLabelText('Message Claude Code')).toBeInTheDocument()
  await userEvent.click(within(rail).getByRole('link', { name: copy.rail.newSession }))
  await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
})

it('Previous/Next steps through the rail', async () => {
  const other = await twoSessions()
  const { router } = renderApp(`/code/${other}`)
  await screen.findByLabelText('Message Claude Code')
  const step = await screen.findByRole('group', { name: /session 1 of 2/i })
  await userEvent.click(within(step).getByRole('button', { name: /next/i }))
  await waitFor(() => expect(router.state.location.pathname).toBe(`/code/${SEEDED_CODING_SESSION}`))
})
