/**
 * Steering a running turn: in a Claude Code session the composer stays open while a turn runs, and a message sent then
 * goes to `POST /api/sessions/{id}/steer`, shows once in that turn marked as sent while it worked (its `steered` event
 * and the saved row included), and the turn ends as ever. A turn the server had already ended (`409 turn_not_running`)
 * shows it as queued, then gets it as a new message, sent once more if the session was still busy. The seed is
 * `?mock=coding-turn-running` on Claude Code, shortened for the test.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { configureChatMock } from '@nasiko/mocks/chatStore'
import { codingSessionsMockState, SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { agentCopy } from './coding/agentCopy'
import { copy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const STEER = 'Also cover February 29'
const transcript = () => within(document.getElementById('chat-transcript')!)
const posts = (rec: ReturnType<typeof recordRequestBodies>, path: RegExp) =>
  rec.requests.filter((r) => r.method === 'POST' && path.test(r.url.pathname))

/** Open the seeded Claude Code session while its turn runs, and send a message to it. */
async function sendWhileRunning() {
  configureMocks({ chatVariants: ['coding-turn-running'] })
  codingSessionsMockState().setSeedHarness('claude-code')
  configureChatMock({ runningTurnStretchMs: 400 })
  const rec = recordRequestBodies()
  renderApp(`/code/${SEEDED_CODING_SESSION}`)
  await screen.findByTestId('turn-reattached', {}, { timeout: 10_000 })
  expect(screen.getByRole('button', { name: copy.stopTurn })).toBeInTheDocument()
  await userEvent.type(
    screen.getByRole('textbox', { name: copy.composerLabel('Claude Code') }),
    STEER,
  )
  // Send shows beside Stop once the turn streams.
  await userEvent.click(await screen.findByRole('button', { name: copy.send }))
  return rec
}

describe('a message sent while a coding turn runs', () => {
  it(
    'goes to the running turn, shows once in it, and the turn ends as ever',
    { timeout: 30_000 },
    async () => {
      const rec = await sendWhileRunning()
      expect(await screen.findByTestId('steered-message')).toHaveTextContent(
        `${STEER}${agentCopy.sentWhileWorking}`,
      )
      expect(posts(rec, /\/steer$/).map((r) => r.body)).toEqual([{ text: STEER }])
      // The turn ends and its saved reply takes over (each saved reply has its own Copy); the message is still shown once.
      await waitFor(
        () => expect(transcript().getAllByRole('button', { name: copy.copyReply })).toHaveLength(2),
        { timeout: 20_000 },
      )
      expect(screen.getAllByTestId('steered-message')).toHaveLength(1)
      expect(transcript().getAllByText(STEER)).toHaveLength(1)
      expect(posts(rec, /^\/api\/orchestrator\/a2a$/)).toHaveLength(0)
    },
  )

  it(
    'waits as queued while the turn ends, then is a new message, sent again once if the session was busy',
    { timeout: 30_000 },
    async () => {
      server.use(
        http.post('/api/sessions/:id/steer', () =>
          HttpResponse.json({ error: 'no turn', code: 'turn_not_running' }, { status: 409 }),
        ),
        http.post(
          '/api/orchestrator/a2a',
          () =>
            HttpResponse.json(
              { jsonrpc: '2.0', id: null, error: { code: -32608, message: 'session busy' } },
              { status: 409 },
            ),
          { once: true },
        ),
      )
      const rec = await sendWhileRunning()
      expect(await screen.findByTestId('queued-message')).toHaveTextContent(
        `${STEER}${agentCopy.sendsAfterTurn}`,
      )
      const dispatched = () => posts(rec, /^\/api\/orchestrator\/a2a$/)
      await waitFor(() => expect(dispatched()).toHaveLength(2), { timeout: 20_000 })
      expect(dispatched().every((r) => JSON.stringify(r.body).includes(STEER))).toBe(true)
      // One user row: the retry sends the same message again.
      expect(posts(rec, /^\/api\/chat\/sessions\/[^/]+\/messages$/)).toHaveLength(1)
      expect(screen.queryByTestId('queued-message')).toBeNull()
      expect(screen.queryByTestId('steered-message')).toBeNull()
      expect(transcript().getByText(STEER)).toBeInTheDocument()
    },
  )
})
