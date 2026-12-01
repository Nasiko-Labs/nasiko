/**
 * An open chat hands its agent and its session id to the composer's session-mode slot (what the slot then draws, or
 * not, is `SessionModeSlot.test.tsx`). The slot is stubbed here so the page's wiring is checked on its own.
 */
import { screen, waitFor } from '@testing-library/react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { renderApp } from '@nasiko/testing/renderApp'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

vi.mock('./components/SessionModeSlot', () => ({
  SessionModeSlot: ({ agent, sessionId }: { agent?: { id: string }; sessionId: string }) => (
    <span data-testid="mode-slot" data-agent={agent?.id ?? ''} data-session={sessionId} />
  ),
}))

const DONE = '5eedc000-0000-4000-8000-00000000c001'

afterEach(() => {
  clearChatRegistry()
  clearDrafts()
})

describe('the composer of an open chat', () => {
  it('has the session-mode slot, given the chat’s own agent and session', async () => {
    renderApp(`/chat/${DONE}`)
    // The slot is there from the first render; the agent arrives with the directory.
    expect(await screen.findByTestId('mode-slot')).toHaveAttribute('data-session', DONE)
    await waitFor(() =>
      expect(screen.getByTestId('mode-slot').getAttribute('data-agent')).toMatch(
        /^[0-9a-f-]{36}$/i,
      ),
    )
  })
})
