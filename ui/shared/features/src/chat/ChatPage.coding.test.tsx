/**
 * Coding sessions from Chat: they start in Code, so New chat's Coding group and the picker's are shortcuts into Code's
 * launcher (`/code?harness=<id>`, the typed text moving along), `/chat?harness=` goes there too, and a user's harness
 * agents stay out of New chat's agent lists while their coding chats open in Code. Starting a session is Code's
 * (`features/code/CodePage.test.tsx`).
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { MOCK_HARNESSES } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { ADMIN_ID } from '@nasiko/mocks/seed-harness'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { CODE_DRAFT_KEY, clearDrafts, readDraft, writeDraft } from './drafts'
import { clearChatRegistry } from './registry'
import { readRememberedTarget } from './rememberTarget'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const url = (p: string) => new URL(p, globalThis.location.origin).toString()

/** Open a Codex session outside the page, as another tab would: the user's harness agent comes with the first one. */
async function openedSession() {
  const res = await fetch(url('/api/sessions'), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ harness: 'codex' }),
  })
  return ((await res.json()) as { data: { session_id: string; agent_id: string } }).data
}

/** Coding sessions switched off on the server (`?mock=coding-off` in the browser): the catalog is empty. */
const sessionsOff = () =>
  configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-off'] })

const composer = () => screen.getByRole('textbox', { name: /^(Message|Ask the Orchestrator)/ })
const codingPanel = () => screen.queryByRole('region', { name: copy.codingGroup })

describe('the Coding group', () => {
  it('lists the catalog in the target list and the picker', async () => {
    renderApp('/chat')
    const panel = await screen.findByRole('region', { name: copy.codingGroup })
    expect(
      within(panel)
        .getAllByRole('button')
        .map((b) => b.textContent),
    ).toEqual(MOCK_HARNESSES.map((h) => `${h.name}${copy.identityCodingSubline}`))
    await userEvent.click(screen.getByTestId('target-chip'))
    const group = await screen.findByRole('group', { name: copy.codingGroup })
    expect(
      within(group)
        .getAllByRole('option')
        .map((o) => o.textContent),
    ).toEqual(MOCK_HARNESSES.map((h) => `${h.name}${copy.identityCodingSubline}`))
  })

  it('is absent while sessions are off', async () => {
    sessionsOff()
    renderApp('/chat')
    await screen.findByRole('region', { name: 'Choose where to send' })
    expect(codingPanel()).toBeNull()
    await userEvent.click(screen.getByTestId('target-chip'))
    await screen.findByRole('combobox', { name: 'Send to' })
    expect(screen.queryByRole('group', { name: copy.codingGroup })).toBeNull()
    expect(screen.queryByRole('option', { name: /^Codex/ })).toBeNull()
  })

  it('picking Codex opens Code on Codex, and the typed text becomes its first message', async () => {
    const { router } = renderApp('/chat')
    await screen.findByRole('region', { name: 'Choose where to send' })
    await userEvent.type(composer(), 'fix the date bug')
    await userEvent.click(screen.getByTestId('target-chip'))
    await userEvent.click(await screen.findByRole('option', { name: /^Codex/ }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
    expect(router.state.location.search).toMatchObject({ harness: 'codex' })
    expect(await screen.findByRole('button', { name: 'Coding agent: Codex' })).toBeInTheDocument()
    expect(await screen.findByRole('textbox', { name: /^Task for / })).toHaveValue(
      'fix the date bug',
    )
    expect(readDraft(ADMIN_ID, CODE_DRAFT_KEY)).toBe('fix the date bug')
    // New chat remembers no coding target: sessions start in Code.
    expect(readRememberedTarget(ADMIN_ID)).toBeNull()
  })

  it("a Coding panel row is the same shortcut; a draft already in Code's launcher is kept", async () => {
    writeDraft(ADMIN_ID, CODE_DRAFT_KEY, 'an earlier thought')
    const { router } = renderApp('/chat')
    const panel = await screen.findByRole('region', { name: copy.codingGroup })
    await userEvent.type(composer(), 'fix the date bug')
    await userEvent.click(within(panel).getByRole('button', { name: /^Claude Code/ }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
    expect(router.state.location.search).toMatchObject({ harness: 'claude-code' })
    expect(await screen.findByRole('textbox', { name: /^Task for / })).toHaveValue(
      'an earlier thought',
    )
  })
})

describe('/chat?harness=', () => {
  it("opens Code's launcher on that harness", async () => {
    const { router } = renderApp('/chat?harness=claude-code')
    await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
    expect(router.state.location.search).toMatchObject({ harness: 'claude-code' })
    expect(
      await screen.findByRole('button', { name: 'Coding agent: Claude Code' }),
    ).toBeInTheDocument()
  })

  it('?agent= still decides first', async () => {
    const { router } = renderApp('/chat?agent=no-such-agent&harness=codex')
    expect(await screen.findByText(copy.targetInvalid('no-such-agent'))).toBeInTheDocument()
    expect(router.state.location.pathname).toBe('/chat')
  })
})

describe('the user harness agent', () => {
  it('never shows as an agent in New chat once a session exists', async () => {
    await openedSession()
    renderApp('/chat')
    const list = await screen.findByRole('region', { name: 'Choose where to send' })
    await within(list).findAllByRole('button')
    // The directory has it, parked: as an agent it would count as taking messages.
    expect(within(list).queryByText('Codex sessions')).toBeNull()
    await userEvent.click(screen.getByTestId('target-chip'))
    await screen.findByRole('combobox', { name: 'Send to' })
    expect(screen.getAllByRole('option').length).toBeGreaterThan(1)
    expect(screen.queryByRole('option', { name: /Codex sessions/ })).toBeNull()
  })

  it('is not a target by id either', async () => {
    const opened = await openedSession()
    renderApp(`/chat?agent=${opened.agent_id}`)
    expect(await screen.findByText(copy.targetInvalid(opened.agent_id))).toBeInTheDocument()
  })

  it('its coding chat opens in Code, writable', async () => {
    const opened = await openedSession()
    const { router } = renderApp(`/chat/${opened.session_id}`)
    await waitFor(() => expect(router.state.location.pathname).toBe(`/code/${opened.session_id}`))
    expect(await screen.findByRole('textbox', { name: /^Message / })).toBeInTheDocument()
    expect(screen.queryByText(copy.agentRemoved)).toBeNull()
  })

  it('a session opened elsewhere after this tab read the directory still opens writable, never "Agent removed"', async () => {
    const { router, queryClient } = renderApp('/chat')
    await screen.findByRole('region', { name: 'Choose where to send' })
    // Another tab (or the CLI) opens the first session, so the harness agent is new since the directory was read. The
    // rail's list is read again (as on window focus), the directory isn't (it is kept for minutes).
    const opened = await openedSession()
    await queryClient.refetchQueries({ queryKey: ['chat', 'list'] })
    await router.navigate({ to: '/chat/$sessionId', params: { sessionId: opened.session_id } })
    await waitFor(() => expect(router.state.location.pathname).toBe(`/code/${opened.session_id}`))
    expect(await screen.findByRole('textbox', { name: 'Message Codex' })).toBeInTheDocument()
    expect(screen.queryByText(copy.agentRemoved)).toBeNull()
    expect(screen.getByTestId('identity-chip')).toHaveTextContent(/^Codex,/)
  })
})
