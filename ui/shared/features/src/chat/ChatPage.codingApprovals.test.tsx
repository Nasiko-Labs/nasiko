/**
 * Answering a coding agent's approval, in Code's workspace. A coding approval is never resumed (contract revision 2: the
 * server refuses a reconnect for one, and its `execution.task_id` is null): the turn's or the phase's own stream shows
 * what follows. A page reloaded mid-turn follows the turn to its end, whether the person answers here or another tab or
 * device does; an approval a subagent asks while its background phase runs shows in that subagent's row and in the
 * agent map as needing approval and is answered in place; one the turn asked and its phase carried is answered with the
 * composer free, and the subagent goes on.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  CODING_BG_APPROVAL_COMMAND,
  CODING_BG_CYCLES,
  CODING_BG_REPLY,
  CODING_BG_WRITER_TITLE,
} from '@nasiko/mocks/chat'
import {
  chatMockBackgroundTasks,
  chatMockCodingTasks,
  chatMockRequests,
  configureChatMock,
} from '@nasiko/mocks/chatStore'
import { SEEDED_CODING_SESSION } from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { FIXED, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

setupPinnedSeed()

afterEach(() => {
  vi.setSystemTime(FIXED)
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const LONG = { timeout: 10_000 }
/** The file's first page render pays for the React Compiler's pass over the page's modules: slow under a full run. */
let rendered = false
const firstRender = () => (rendered ? LONG : { timeout: 30_000 })
/** `coding-subagents`' answer: the paragraph its turn ends on, once the scout's approval is answered. */
const SCOUT_ANSWER = /The scout found Linux with Node 22\.11/

const transcript = () => within(document.getElementById('chat-transcript')!)

type Recorder = ReturnType<typeof recordRequestBodies>
/** Dispatches that would resume a turn after an answer (`reconnect_after_hitl_id`): none for a coding approval here. */
const resumes = (rec: Recorder) =>
  rec.requests.filter(
    (r) =>
      r.method === 'POST' &&
      r.url.pathname === '/api/orchestrator/a2a' &&
      JSON.stringify(r.body).includes('reconnect_after_hitl_id'),
  )

/** Open the seeded session while its second turn (`coding-subagents`) runs and waits on the scout's approval. */
async function openMidTurn() {
  configureChatMock({ scenario: 'coding-subagents', runningTurnStretchMs: 120 })
  configureMocks({ chatVariants: ['coding-turn-running'] })
  const rec = recordRequestBodies()
  renderApp(`/code/${SEEDED_CODING_SESSION}`)
  await screen.findByTestId('turn-reattached', {}, firstRender())
  rendered = true
  return rec
}

/** The pending approval, in the work log ("Approve") or, picked up after it was asked, as a card ("Approve once"). */
const approve = () => screen.findByRole('button', { name: /^Approve( once)?$/ }, LONG)

describe('a turn’s approval after a reload mid-turn', () => {
  it(
    'answered here: the page reads the turn on to its end, and nothing is resumed',
    { timeout: 60_000 },
    async () => {
      const rec = await openMidTurn()
      await userEvent.click(await approve())
      await waitFor(() =>
        expect(
          rec.requests.filter((r) => r.method === 'POST' && r.url.pathname.endsWith('/resolve')),
        ).toHaveLength(1),
      )
      expect(await transcript().findByText(SCOUT_ANSWER, undefined, LONG)).toBeInTheDocument()
      // The saved reply takes over once the turn ends: shown once, with its own Copy.
      await waitFor(() => expect(transcript().getAllByText(SCOUT_ANSWER)).toHaveLength(1), LONG)
      await waitFor(
        () => expect(screen.queryByRole('button', { name: copy.stopTurn })).toBeNull(),
        LONG,
      )
      await rec.flush()
      expect(resumes(rec)).toEqual([])
    },
  )

  it(
    'answered in another tab or on the phone: the page reads the turn on to its end',
    { timeout: 60_000 },
    async () => {
      const rec = await openMidTurn()
      await waitFor(
        () =>
          expect(
            chatMockRequests(SEEDED_CODING_SESSION).filter((r) => r.status === 'pending'),
          ).toHaveLength(1),
        LONG,
      )
      const [request] = chatMockRequests(SEEDED_CODING_SESSION)
      // Not this page: a request of its own, as another tab or the paired phone sends it.
      const answered = await fetch(
        new URL(`/api/hitl/${request!.id}/resolve`, globalThis.location.origin),
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ decision: 'approve' }),
        },
      )
      expect(answered.status).toBe(200)
      expect(await transcript().findByText(SCOUT_ANSWER, undefined, LONG)).toBeInTheDocument()
      await waitFor(
        () => expect(screen.queryByRole('button', { name: copy.stopTurn })).toBeNull(),
        LONG,
      )
      await rec.flush()
      expect(resumes(rec)).toEqual([])
    },
  )
})

describe('an approval a subagent asks while its background phase runs', () => {
  it(
    'shows in its row and in the agent map as needing approval; answered there, the subagent goes on',
    { timeout: 60_000 },
    async () => {
      configureMocks({ chatVariants: ['coding-session'] })
      // The phase waits on the writer's request until it is answered: nothing here races its clock.
      configureChatMock({ scenario: 'coding-background-approval', backgroundStretchMs: 0 })
      const rec = recordRequestBodies()
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      await screen.findByText(
        /three cases: UTC, a positive offset and a negative one/,
        {},
        firstRender(),
      )
      rendered = true
      await userEvent.type(screen.getByLabelText('Message Codex'), 'Write the migration')
      await userEvent.click(screen.getByRole('button', { name: copy.send }))
      const chip = await screen.findByTestId('agent-map-chip', {}, LONG)
      await waitFor(() => expect(chip).toHaveTextContent(/1 needs approval/), LONG)
      // The writer's row, held open in the launching turn's work log, with the approval in it.
      const writerRow = () =>
        screen
          .getAllByTestId('subagent')
          .find((row) => row.textContent?.includes(CODING_BG_WRITER_TITLE))!
      await waitFor(() => expect(writerRow()).toHaveAttribute('data-phase', 'asking'), LONG)
      const approveHere = await within(writerRow()).findByRole('button', { name: 'Approve' }, LONG)
      // The map says the same.
      await userEvent.click(chip)
      const map = within(await screen.findByTestId('agent-map'))
      await map.findByRole('heading', { name: 'Agents' }, LONG)
      const mapRow = map
        .getAllByTestId('agent-map-row')
        .find((row) => row.textContent?.includes(CODING_BG_WRITER_TITLE))!
      expect(mapRow).toHaveAttribute('data-phase', 'asking')
      expect(mapRow).toHaveTextContent(copy.coding.subagentStatus.asking)
      await userEvent.keyboard('{Escape}')
      await userEvent.click(approveHere)
      // The writer goes on: its Bash runs, it reports, and the phase ends with every agent done.
      await waitFor(() => expect(screen.queryByTestId('agents-working')).toBeNull(), LONG)
      expect(chip).toHaveTextContent(/^2 agents$/)
      await userEvent.click(chip)
      const after = within(await screen.findByTestId('agent-map'))
      await userEvent.click(
        await after.findByRole('button', { name: new RegExp(CODING_BG_WRITER_TITLE) }, LONG),
      )
      const detail = within(await screen.findByTestId('agent-map-detail'))
      expect(screen.getByTestId('agent-map-detail')).toHaveAttribute('data-phase', 'done')
      expect(detail.getByTestId('agent-map-calls')).toHaveTextContent(
        `Ran ${CODING_BG_APPROVAL_COMMAND}`,
      )
      // Answered to the agent where it waits: no resume for it.
      await rec.flush()
      expect(
        rec.requests.filter((r) => r.method === 'POST' && r.url.pathname.endsWith('/resolve')),
      ).toHaveLength(1)
      expect(resumes(rec)).toEqual([])
    },
  )
})

describe('a request the turn asked and its background phase carried', () => {
  it(
    'answered while the phase runs: nothing is resumed, the composer stays free, and the subagent goes on',
    { timeout: 60_000 },
    async () => {
      configureMocks({ chatVariants: ['coding-session'] })
      configureChatMock({ scenario: 'coding-background-carried', backgroundStretchMs: 0 })
      const rec = recordRequestBodies()
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      await screen.findByText(
        /three cases: UTC, a positive offset and a negative one/,
        {},
        firstRender(),
      )
      rendered = true
      await userEvent.type(screen.getByLabelText('Message Codex'), 'Write the migration')
      await userEvent.click(screen.getByRole('button', { name: copy.send }))
      // The turn answers with the writer's request still open; the phase carries it.
      await transcript().findByText(CODING_BG_REPLY, undefined, LONG)
      await screen.findByTestId('agents-working', {}, LONG)
      await waitFor(
        () =>
          expect(chatMockRequests(SEEDED_CODING_SESSION).map((r) => r.execution.task_id)).toEqual([
            null,
          ]),
        LONG,
      )
      // The phase has played up to where the writer waits (the agent's first cycle is in): the page has settled.
      await transcript().findByText(CODING_BG_CYCLES[0]!, undefined, LONG)
      const chip = await screen.findByTestId('agent-map-chip', {}, LONG)
      await waitFor(() => expect(chip).toHaveTextContent(/1 needs approval/), LONG)
      const writerRow = () =>
        screen
          .getAllByTestId('subagent')
          .find((row) => row.textContent?.includes(CODING_BG_WRITER_TITLE))!
      // The page's clock moves on, as a real one does: history read after the answer is newer than the turn's end.
      vi.setSystemTime(FIXED.getTime() + 60_000)
      await userEvent.click(
        await within(writerRow()).findByRole('button', { name: 'Approve' }, LONG),
      )
      await waitFor(() =>
        expect(
          rec.requests.filter((r) => r.method === 'POST' && r.url.pathname.endsWith('/resolve')),
        ).toHaveLength(1),
      )
      // No resume, so no lock: the composer takes a message at once, with no Stop in its place.
      expect(screen.queryByRole('button', { name: copy.stopTurn })).toBeNull()
      await userEvent.type(screen.getByLabelText('Message Codex'), 'meanwhile')
      await waitFor(
        () => expect(screen.getByRole('button', { name: copy.send })).toBeEnabled(),
        LONG,
      )
      expect(screen.queryByRole('button', { name: copy.stopTurn })).toBeNull()
      // The writer goes on where it waited, and the phase ends with every agent done.
      await waitFor(() => expect(screen.queryByTestId('agents-working')).toBeNull(), LONG)
      await rec.flush()
      expect(resumes(rec)).toEqual([])
      expect(chatMockRequests(SEEDED_CODING_SESSION)[0]).toMatchObject({ status: 'resolved' })
    },
  )

  it(
    'the turn ends with it open: the composer stays free, the card answerable, and a message sent hands over; the new turn asks it again',
    { timeout: 60_000 },
    async () => {
      // The server's clock moves on between the two turns (each message's time orders the transcript).
      let at = FIXED.getTime()
      configureMocks({ chatVariants: ['coding-session'], now: () => at })
      configureChatMock({
        scenario: 'coding-background-carried',
        backgroundStretchMs: 0,
        backgroundHeld: true,
      })
      const rec = recordRequestBodies()
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      await screen.findByText(
        /three cases: UTC, a positive offset and a negative one/,
        {},
        firstRender(),
      )
      rendered = true
      await userEvent.type(screen.getByLabelText('Message Codex'), 'Write the migration')
      await userEvent.click(screen.getByRole('button', { name: copy.send }))
      await transcript().findByText(CODING_BG_REPLY, undefined, LONG)
      await screen.findByTestId('agents-working', {}, LONG)
      // The turn is over, with the writer's request still open: the phase carries it.
      await waitFor(() => expect(chatMockCodingTasks().every((t) => !t.live)).toBe(true), LONG)
      expect(chatMockRequests(SEEDED_CODING_SESSION).map((r) => r.status)).toEqual(['pending'])
      const [carried] = chatMockRequests(SEEDED_CODING_SESSION)
      // Answerable where it shows: the writer's row asks, and the map says so.
      const writerRow = () =>
        screen
          .getAllByTestId('subagent')
          .find((row) => row.textContent?.includes(CODING_BG_WRITER_TITLE))!
      await waitFor(() => expect(writerRow()).toHaveAttribute('data-phase', 'asking'), LONG)
      expect(within(writerRow()).getByRole('button', { name: 'Approve' })).toBeEnabled()
      expect(await screen.findByTestId('agent-map-chip')).toHaveTextContent(/1 needs approval/)
      // The composer is free: nothing to go to first, and Send takes a message.
      expect(screen.queryByRole('button', { name: copy.goToRequest })).toBeNull()
      configureChatMock({ scenario: 'coding-plain' })
      at += 60_000
      await userEvent.type(screen.getByLabelText('Message Codex'), 'Leave the tests for later')
      const send = screen.getByRole('button', { name: copy.send })
      expect(send).toBeEnabled()
      await userEvent.click(send)
      // Sent: the session is handed over (the new turn asks again what is still open), and the new turn runs.
      await waitFor(() => {
        const sent = rec.requests.filter(
          (r) => r.method === 'POST' && r.url.pathname === '/api/orchestrator/a2a',
        )
        expect(sent).toHaveLength(2)
        expect(JSON.stringify(sent[1]!.body)).toContain('Leave the tests for later')
      }, LONG)
      await waitFor(() => expect(chatMockBackgroundTasks().every((t) => !t.live)).toBe(true), LONG)
      // The hand-over keeps the request open (the same id): the new turn takes it up and asks it again on its own
      // stream, and waits for the answer.
      await waitFor(() => expect(chatMockCodingTasks().filter((t) => t.live)).toHaveLength(1), LONG)
      expect(chatMockRequests(SEEDED_CODING_SESSION).map((r) => [r.id, r.status])).toEqual([
        [carried!.id, 'pending'],
      ])
      // One card, still where it was (the writer's row), never a second one for the new turn's asking.
      await waitFor(() => expect(writerRow()).toHaveAttribute('data-phase', 'asking'), LONG)
      const approveButtons = () => screen.getAllByRole('button', { name: /^Approve( once)?$/ })
      expect(approveButtons()).toHaveLength(1)
      // The page's clock moves on, as a real one does: history read after the answer is newer than each turn's end.
      vi.setSystemTime(FIXED.getTime() + 60_000)
      await userEvent.click(within(writerRow()).getByRole('button', { name: 'Approve' }))
      // Answered once: resolved, delivered where the new turn waits, and the writer goes on and finishes.
      await waitFor(() =>
        expect(
          rec.requests.filter((r) => r.method === 'POST' && r.url.pathname.endsWith('/resolve')),
        ).toHaveLength(1),
      )
      expect(chatMockRequests(SEEDED_CODING_SESSION)[0]).toMatchObject({
        id: carried!.id,
        status: 'resolved',
      })
      await waitFor(() => expect(chatMockCodingTasks().every((t) => !t.live)).toBe(true), LONG)
      expect(screen.queryAllByRole('button', { name: /^Approve( once)?$/ })).toHaveLength(0)
      // Its row, under the turn that started it (its log folds once nothing waits in it): done.
      for (const timer of screen.getAllByTestId('turn-timer'))
        if (timer.getAttribute('aria-expanded') !== 'true') await userEvent.click(timer)
      await waitFor(() => expect(writerRow()).toHaveAttribute('data-phase', 'done'), LONG)
      await rec.flush()
      expect(resumes(rec)).toEqual([])
    },
  )
})
