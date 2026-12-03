/**
 * A coding session opened while a turn runs in it (another tab, the CLI, or this page before a reload): Code's workspace
 * picks the turn up from its session's `running_turn_id` through `tasks/resubscribe`, under the message waiting for it,
 * shows it from there on with Stop, and hands over to the reply the server saves. Nothing is sent or saved again. The
 * seed is `?mock=coding-turn-running` (mocks/codingSessions.ts `seedCodingSession`), shortened for the test.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { configureChatMock } from '@nasiko/mocks/chatStore'
import { RUNNING_TURN_TEXT, SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const transcript = () => within(document.getElementById('chat-transcript')!)

type Recorder = ReturnType<typeof recordRequestBodies>
const posts = (rec: Recorder, path: RegExp) =>
  rec.requests.filter((r) => r.method === 'POST' && path.test(r.url.pathname))
const taskCalls = (rec: Recorder, method: string) =>
  posts(rec, /^\/api\/agents\/[^/]+$/).filter(
    (r) => (r.body as { method?: string }).method === method,
  )

/**
 * Open the seeded session while its second turn runs, slowed so the page catches it mid-turn even under a loaded
 * test run: `stretchMs` per frame, about 16 frames.
 */
function openRunning(stretchMs: number) {
  configureChatMock({ runningTurnStretchMs: stretchMs })
  configureMocks({ chatVariants: ['coding-turn-running'] })
  const rec = recordRequestBodies()
  renderApp(`/code/${SEEDED_CODING_SESSION}`)
  return rec
}

const pickedUp = () => screen.findByTestId('turn-reattached', {}, { timeout: 10_000 })

describe('a coding turn already running when the page opens', () => {
  it(
    'is picked up under its message, and its saved reply takes over when it ends',
    { timeout: 30_000 },
    async () => {
      const rec = openRunning(500)
      expect(await pickedUp()).toHaveTextContent(/Codex was already working on this/)
      expect(transcript().getByText(RUNNING_TURN_TEXT)).toBeInTheDocument()
      expect(screen.getByRole('button', { name: copy.stopTurn })).toBeInTheDocument()
      // The saved rendering: each saved reply has its own Copy button, the live one none.
      await waitFor(
        () => expect(transcript().getAllByRole('button', { name: copy.copyReply })).toHaveLength(2),
        { timeout: 20_000 },
      )
      expect(screen.queryByTestId('turn-reattached')).toBeNull()
      expect(taskCalls(rec, 'tasks/resubscribe')).toHaveLength(1)
      expect(posts(rec, /^\/api\/orchestrator\/a2a$/)).toHaveLength(0)
      expect(posts(rec, /^\/api\/chat\/sessions\/[^/]+\/messages$/)).toHaveLength(0)
    },
  )

  it('Stop cancels the turn it picked up', { timeout: 30_000 }, async () => {
    const rec = openRunning(2_000)
    await pickedUp()
    await userEvent.click(screen.getByRole('button', { name: copy.stopTurn }))
    expect(await screen.findByTestId('turn-stopped', {}, { timeout: 4000 })).toHaveTextContent(
      copy.turnStopped,
    )
    const resubscribed = taskCalls(rec, 'tasks/resubscribe')[0]?.body as {
      params: { id: string }
    }
    expect(taskCalls(rec, 'tasks/cancel').map((r) => r.body)).toEqual([
      expect.objectContaining({ params: { id: resubscribed.params.id } }),
    ])
  })
})
