/**
 * Recent chats names a coding session for its harness as Chat does: from the harness catalog ("OpenCode"), never the
 * id made readable ("Opencode"), and opens it in Code, its home.
 */
import { screen, waitFor, within } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
})

it('a coding session is named as its harness’s catalog names it, and links to its workspace', async () => {
  const res = await fetch(new URL('/api/sessions', globalThis.location.origin), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ harness: 'opencode' }),
  })
  const opened = ((await res.json()) as { data: { session_id: string } }).data
  renderApp('/')
  const card = await screen.findByTestId('overview-chats')
  await waitFor(() => expect(within(card).getByText('OpenCode')).toBeInTheDocument())
  expect(within(card).queryByText('Opencode')).toBeNull()
  const row = within(card)
    .getAllByTestId('recent-chat')
    .find((r) => r.textContent?.includes('OpenCode'))
  expect(within(row!).getByRole('link')).toHaveAttribute('href', `/code/${opened.session_id}`)
})
