/**
 * Subagents that work on after a coding turn's answer (its background phase), in Code's workspace: the page follows the
 * phase (`tasks/resubscribe` on the task the turn's end names, or the one the session says runs after a reload), merges
 * its news into the launching turn's own subagent rows and the agent map beside the composer, shows the agent's own
 * cycles as messages of their own, says "Agents working" in the header, and stops following on the phase's terminal
 * frame. The map lists the agents, opens one onto its task, calls and report, stops it, and reads its transcript (Wake
 * first when the session sleeps). A stream that keeps dropping is read again later each time, never in a loop. The seed
 * is `?mock=coding-session` with `coding-background`'s turn; each test holds the phase where it looks
 * (`backgroundHeld`) and lets it go on (`chatMockPlayBackground`), so nothing races the mock's clock.
 */
import { cleanup, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it, vi } from 'vitest'
import {
  CODING_BG_BUILD_COMMAND,
  CODING_BG_BUILD_NAME,
  CODING_BG_COMMANDS_REPLY,
  CODING_BG_CYCLES,
  CODING_BG_LINT_NAME,
  CODING_BG_MAPPER_REPORT,
  CODING_BG_MAPPER_TASK,
  CODING_BG_MAPPER_TITLE,
  CODING_BG_REPLY,
  CODING_BG_WRITER_TITLE,
  CODING_CARRIED_REPLY,
  CODING_SKILL,
  type CodingScenario,
} from '@nasiko/mocks/chat'
import {
  chatMockBackgroundTasks,
  chatMockCodingTasks,
  chatMockPlayBackground,
  configureChatMock,
} from '@nasiko/mocks/chatStore'
import {
  BACKGROUND_TURN_TEXT,
  codingSessionsMockState,
  SEEDED_CODING_SESSION,
} from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { FIXED, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { agentCopy } from './coding/agentCopy'
import { agentTuning } from './coding/agentTuning'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const QUESTION = 'Map the routes and write the migration'
const LONG = { timeout: 10_000 }
/** The file's first page render pays for the React Compiler's pass over the page's modules: slow under a full run. */
let rendered = false
const firstRender = () => (rendered ? LONG : { timeout: 30_000 })
const MAPPER = `${SEEDED_CODING_SESSION}:subagent:1`

const transcript = () => within(document.getElementById('chat-transcript')!)
const chip = () => screen.findByTestId('agent-map-chip', {}, LONG)

type User = ReturnType<typeof userEvent.setup>
type Recorder = ReturnType<typeof recordRequestBodies>
const rpcCalls = (rec: Recorder, method: string) =>
  rec.requests.filter((r) => (r.body as { method?: string } | null)?.method === method)

/**
 * Open the seeded session and send a message whose two subagents work on after its answer, the phase held at once
 * (`coding-background`, or another scenario whose turn answers `reply`).
 */
async function launch(
  user: User = userEvent.setup(),
  scenario: CodingScenario = 'coding-background',
  reply = CODING_BG_REPLY,
) {
  configureMocks({ chatVariants: ['coding-session'] })
  configureChatMock({
    scenario,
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
  await user.type(screen.getByLabelText('Message Codex'), QUESTION)
  await user.click(screen.getByRole('button', { name: copy.send }))
  await transcript().findByText(reply, undefined, LONG)
  return rec
}

/** The map, opened from its chip, once its body (its own chunk) has loaded. */
async function openMap() {
  await userEvent.click(await chip())
  const map = within(await screen.findByTestId('agent-map'))
  await map.findByRole('heading', { name: agentCopy.agentMap.title }, LONG)
  return map
}

/** The agent map's rows' titles and states, in order. */
const rows = (map: { getAllByTestId(id: string): HTMLElement[] }) =>
  map
    .getAllByTestId('agent-map-row')
    .map((row) => [
      row.textContent?.match(/(Map the API routes|Write the migration)/)?.[0],
      row.dataset.phase,
    ])

/** Open the launching turn's folded work log (the last turn's timer row). */
async function openLaunchingLog() {
  const timer = screen.getAllByTestId('turn-timer').at(-1)!
  if (timer.getAttribute('aria-expanded') !== 'true') await userEvent.click(timer)
}

const subagentPhases = () => screen.getAllByTestId('subagent').map((s) => s.dataset.phase)

describe('a turn whose subagents work on after its answer', () => {
  it(
    'opens an agent as an overlay that goes full screen, and closes from the list and from the agent',
    { timeout: 60_000 },
    async () => {
      await launch()
      let map = await openMap()
      await userEvent.click(map.getByTestId('agent-map-close'))
      await waitFor(() => expect(screen.queryByTestId('agent-map')).toBeNull())
      map = await openMap()
      await userEvent.click((await map.findAllByTestId('agent-map-row'))[0]!)
      // The agent opens in an overlay of its own (the list's panel closes), its heading focused.
      const overlay = await screen.findByRole('dialog')
      expect(overlay).toHaveAttribute('data-testid', 'agent-map')
      expect(within(overlay).getByTestId('agent-map-detail')).toBeInTheDocument()
      // Full screen, and back.
      const full = within(overlay).getByTestId('agent-map-full-screen')
      expect(full).toHaveAttribute('aria-pressed', 'false')
      await userEvent.click(full)
      expect(full).toHaveAttribute('aria-pressed', 'true')
      expect(overlay).toHaveAttribute('data-full', 'true')
      expect(full).toHaveAccessibleName(agentCopy.agentMap.exitFullScreen)
      await userEvent.click(within(overlay).getByTestId('agent-map-close'))
      await waitFor(() => expect(screen.queryByTestId('agent-map')).toBeNull())
      // Reopened, it starts at the list again.
      map = await openMap()
      expect(map.getByTestId('agent-map-list')).toBeInTheDocument()
    },
  )

  it(
    'is followed to its end: the chip, the header, the launching turn’s rows and the agent’s own messages agree',
    { timeout: 60_000 },
    async () => {
      const rec = await launch()
      // The phase the turn's end named is followed through the agent proxy.
      await waitFor(() => expect(rpcCalls(rec, 'tasks/resubscribe')).toHaveLength(1), LONG)
      expect(await screen.findByTestId('agents-working', {}, LONG)).toHaveTextContent(
        agentCopy.agentMap.working,
      )
      expect(await chip()).toHaveTextContent('2 agents · 2 running')
      // The launching turn's rows say the same as the map: at work, not ended with the turn.
      await openLaunchingLog()
      await waitFor(() => expect(subagentPhases()).toEqual(['running', 'running']))
      // The composer stays usable while they work.
      await userEvent.type(screen.getByLabelText('Message Codex'), 'meanwhile')
      expect(screen.getByRole('button', { name: copy.send })).toBeEnabled()
      // The mapper reports and goes idle; the agent writes a cycle of its own, shown as a message while it streams.
      chatMockPlayBackground(6)
      expect(
        await transcript().findByText(CODING_BG_CYCLES[0]!, undefined, LONG),
      ).toBeInTheDocument()
      await waitFor(() => expect(subagentPhases()).toEqual(['done', 'running']))
      expect(await chip()).toHaveTextContent('2 agents · 1 running')
      // The rest, then the terminal frame: every agent done, the header quiet, each cycle shown once (saved now).
      chatMockPlayBackground()
      await waitFor(() => expect(screen.queryByTestId('agents-working')).toBeNull(), LONG)
      expect(await chip()).toHaveTextContent(/^2 agents$/)
      await waitFor(() => expect(subagentPhases()).toEqual(['done', 'done']))
      await waitFor(() => {
        expect(transcript().getAllByTestId('cycle-message')).toHaveLength(2)
        for (const text of CODING_BG_CYCLES) expect(transcript().getAllByText(text)).toHaveLength(1)
      }, LONG)
      expect(transcript().getAllByTestId('cycle-message')[0]).toHaveTextContent(
        /Codex, on its own, after a subagent finished/,
      )
      const map = await openMap()
      expect(map.getByTestId('agent-map-ended')).toHaveTextContent(agentCopy.agentMap.ended.done)
    },
  )

  it(
    'lists the commands an agent left running, each with its state and command, until the phase says they ended',
    { timeout: 60_000 },
    async () => {
      await launch(undefined, 'coding-background-commands', CODING_BG_COMMANDS_REPLY)
      // The linter ended during the turn; the build runs on with the agents.
      expect(await chip()).toHaveTextContent('2 agents · 2 commands · 3 running')
      const commandRows = async () => {
        const map = await openMap()
        const section = within(await map.findByTestId('agent-map-commands'))
        expect(
          section.getByRole('heading', { name: agentCopy.agentMap.commandsTitle }),
        ).toBeInTheDocument()
        const found = section.getAllByTestId('agent-map-command')
        await userEvent.click(map.getByTestId('agent-map-close'))
        return found.map((row) => [
          row.textContent?.match(new RegExp(`${CODING_BG_BUILD_NAME}|${CODING_BG_LINT_NAME}`))?.[0],
          row.dataset.phase,
          row.querySelector('code')?.textContent,
        ])
      }
      expect(await commandRows()).toEqual([
        [CODING_BG_BUILD_NAME, 'running', CODING_BG_BUILD_COMMAND],
        [CODING_BG_LINT_NAME, 'done', 'npm run lint'],
      ])
      // The phase goes on to its end: the build's own end is in its news, and stays once the phase is over.
      chatMockPlayBackground()
      await waitFor(() => expect(screen.queryByTestId('agents-working')).toBeNull(), LONG)
      expect(await chip()).toHaveTextContent(/^2 agents · 2 commands$/)
      expect(await commandRows()).toEqual([
        [CODING_BG_BUILD_NAME, 'done', CODING_BG_BUILD_COMMAND],
        [CODING_BG_LINT_NAME, 'done', 'npm run lint'],
      ])
    },
  )

  it(
    'the agent map lists the agents and opens one onto its task, calls and report; Stop asks the route',
    { timeout: 60_000 },
    async () => {
      const rec = await launch()
      await screen.findByTestId('agents-working', {}, LONG)
      // The mapper has read its file; the phase waits there.
      chatMockPlayBackground(3)
      const map = await openMap()
      expect(map.getByRole('heading', { name: agentCopy.agentMap.title })).toHaveFocus()
      // Both at work, started together: in the order they were launched.
      expect(rows(map)).toEqual([
        [CODING_BG_MAPPER_TITLE, 'running'],
        [CODING_BG_WRITER_TITLE, 'running'],
      ])
      await userEvent.click(map.getByRole('button', { name: new RegExp(CODING_BG_MAPPER_TITLE) }))
      const detail = within(await screen.findByTestId('agent-map-detail'))
      expect(detail.getByRole('heading', { name: CODING_BG_MAPPER_TITLE })).toHaveFocus()
      expect(detail.getByTestId('subagent-prompt')).toHaveTextContent(CODING_BG_MAPPER_TASK)
      // Its calls from the turn, and the one its phase has sent since.
      expect(detail.getByTestId('agent-map-calls')).toHaveTextContent(/router\./)
      await waitFor(() =>
        expect(detail.getByTestId('agent-map-calls')).toHaveTextContent(/routes\.ts/),
      )
      // Its name says what it does and whose it is, as its text changes ("Stop", then "Stopping…").
      await userEvent.click(
        detail.getByRole('button', {
          name: `${agentCopy.agentMap.stop} ${CODING_BG_MAPPER_TITLE}`,
        }),
      )
      // The subagent's id holds `:`, sent encoded.
      await waitFor(() => {
        const stops = rec.requests.filter((r) => r.url.pathname.endsWith('/stop'))
        expect(stops.map((r) => r.url.pathname)).toEqual([
          `/api/sessions/${SEEDED_CODING_SESSION}/subagents/${encodeURIComponent(MAPPER)}/stop`,
        ])
      })
      // Its own news says it stopped: the detail, and the map's row, agree.
      await waitFor(() => expect(detail.queryByTestId('agent-map-stop')).toBeNull(), LONG)
      expect(screen.getByTestId('agent-map-detail')).toHaveAttribute('data-phase', 'stopped')
      await userEvent.click(detail.getByRole('button', { name: agentCopy.agentMap.back }))
      const row = within(await screen.findByTestId('agent-map-list'))
        .getAllByTestId('agent-map-row')
        .find((r) => r.textContent?.includes(CODING_BG_MAPPER_TITLE))!
      expect(row).toHaveAttribute('data-phase', 'stopped')
      expect(row).toHaveFocus()
    },
  )

  it(
    'Open transcript reads the agent’s whole conversation; a starting session is waited for, a sleeping one offers Wake',
    { timeout: 60_000 },
    async () => {
      await launch()
      chatMockPlayBackground()
      // The phase has run to its end.
      await waitFor(() => {
        const phases = chatMockBackgroundTasks()
        expect(phases.length > 0 && phases.every((t) => !t.live)).toBe(true)
      }, LONG)
      expect(await chip()).toHaveTextContent(/^2 agents$/)
      // The session's sandbox is starting: its transcript can't be read yet, and there is nothing to press.
      codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'starting')
      const map = await openMap()
      await userEvent.click(map.getByRole('button', { name: new RegExp(CODING_BG_MAPPER_TITLE) }))
      await userEvent.click(await screen.findByTestId('agent-map-open-transcript'))
      const view = within(await screen.findByTestId('subagent-transcript'))
      expect(
        view.getByRole('heading', {
          name: agentCopy.agentMap.transcriptOf(CODING_BG_MAPPER_TITLE),
        }),
      ).toHaveFocus()
      expect(await view.findByTestId('transcript-waiting')).toHaveTextContent(
        agentCopy.agentMap.transcriptStarting,
      )
      expect(view.queryByRole('button', { name: agentCopy.agentMap.wake })).toBeNull()
      // It went back to sleep instead: Wake, then its transcript.
      codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'parked')
      expect(await view.findByTestId('transcript-asleep', {}, LONG)).toHaveTextContent(
        agentCopy.agentMap.transcriptAsleep,
      )
      // A start that fails says why, even when it leaves the session `starting`.
      codingSessionsMockState().setSlowWake(true)
      await userEvent.click(view.getByRole('button', { name: agentCopy.agentMap.wake }))
      expect(await view.findByTestId('transcript-waiting')).toBeInTheDocument()
      // The clock is pinned: a read counts as made after the Wake only once time has moved.
      vi.setSystemTime(FIXED.getTime() + 1_000)
      codingSessionsMockState().failStart(SEEDED_CODING_SESSION, 'runtime_error')
      codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'starting')
      expect(await view.findByText(agentCopy.agentMap.wakeFailed, {}, LONG)).toBeInTheDocument()
      vi.setSystemTime(FIXED)
      codingSessionsMockState().setSlowWake(false)
      codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'parked')
      await userEvent.click(view.getByRole('button', { name: agentCopy.agentMap.wake }))
      const entries = await view.findAllByTestId('transcript-entry', {}, LONG)
      expect(entries[0]).toHaveAttribute('data-role', 'user')
      expect(entries[0]).toHaveTextContent(agentCopy.agentMap.sentToIt)
      expect(entries.at(-1)).toHaveTextContent(CODING_BG_MAPPER_REPORT)
      expect(view.getAllByTestId('transcript-call').length).toBeGreaterThan(0)
      await userEvent.click(
        view.getByRole('button', { name: agentCopy.agentMap.backTo(CODING_BG_MAPPER_TITLE) }),
      )
      expect(await screen.findByTestId('agent-map-detail')).toBeInTheDocument()
    },
  )

  it(
    'Stop all cancels the phase’s task, and the map says the agents were stopped',
    { timeout: 60_000 },
    async () => {
      const rec = await launch()
      await screen.findByTestId('agents-working', {}, LONG)
      const map = await openMap()
      await userEvent.click(map.getByRole('button', { name: agentCopy.agentMap.stopAll }))
      await waitFor(() => expect(rpcCalls(rec, 'tasks/cancel')).toHaveLength(1))
      expect(await map.findByTestId('agent-map-ended', {}, LONG)).toHaveTextContent(
        agentCopy.agentMap.ended.stopped,
      )
      expect(rows(map).map(([, phase]) => phase)).toEqual(['stopped', 'stopped'])
      expect(screen.queryByTestId('agents-working')).toBeNull()
    },
  )

  it(
    'Stop all stays pressed until the phase says the agents stopped, and is never asked twice',
    { timeout: 60_000 },
    async () => {
      // The cancel is taken, but the agents' word that they stopped has not come yet.
      server.use(
        http.post('/api/agents/:agentId', async ({ request }) => {
          const body = (await request
            .clone()
            .json()
            .catch(() => null)) as { id?: unknown; method?: string } | null
          if (body?.method !== 'tasks/cancel') return undefined
          return HttpResponse.json({
            jsonrpc: '2.0',
            id: body.id ?? null,
            result: { status: { state: 'TASK_STATE_WORKING' } },
          })
        }),
      )
      const rec = await launch()
      await screen.findByTestId('agents-working', {}, LONG)
      const map = await openMap()
      await userEvent.click(map.getByRole('button', { name: agentCopy.agentMap.stopAll }))
      await waitFor(() => expect(rpcCalls(rec, 'tasks/cancel')).toHaveLength(1))
      const button = await map.findByRole('button', { name: agentCopy.agentMap.stopping })
      expect(button).toBeDisabled()
      await userEvent.click(button)
      expect(rpcCalls(rec, 'tasks/cancel')).toHaveLength(1)
      // The phase goes on to its end: Stop all goes with it.
      chatMockPlayBackground()
      expect(await map.findByTestId('agent-map-ended', {}, LONG)).toHaveTextContent(
        agentCopy.agentMap.ended.done,
      )
      expect(map.queryByTestId('agent-map-stop-all')).toBeNull()
      expect(rpcCalls(rec, 'tasks/cancel')).toHaveLength(1)
    },
  )

  it(
    'shows a skill its agent loaded as a row of its own, the skill’s name with a skill tag, live and after a reload',
    { timeout: 60_000 },
    async () => {
      await launch(undefined, 'coding-background-commands', CODING_BG_COMMANDS_REPLY)
      for (const reload of [false, true]) {
        if (reload) {
          cleanup()
          clearChatRegistry()
          renderApp(`/code/${SEEDED_CODING_SESSION}`)
          await screen.findByText(CODING_BG_COMMANDS_REPLY, undefined, LONG)
        }
        // The turn is redrawn, its log folded, as it settles and again as its saved reply takes its place: open the
        // log until its skill row is there, and check the row in the same pass, before a later redraw can fold it.
        await waitFor(async () => {
          await openLaunchingLog()
          const tag = screen.getByTestId('skill-tag')
          expect(tag).toHaveTextContent(copy.coding.skillTag)
          const row = tag.closest<HTMLElement>('[data-testid="tool-call"]')!
          expect(within(row).getByText(CODING_SKILL)).toBeInTheDocument()
          // Never folded into a group's sentence with the calls around it.
          expect(row.closest('[data-testid="tool-group"]')).toBeNull()
        }, LONG)
      }
    },
  )
})

describe('a subagent a later turn carries on', () => {
  /** Open every turn's folded work log. */
  async function openLogs() {
    for (const timer of screen.getAllByTestId('turn-timer'))
      if (timer.getAttribute('aria-expanded') !== 'true') await userEvent.click(timer)
  }
  /** Each turn's rows for the writer, in order (the seeded session's own turn first). */
  const writerRows = () =>
    screen.getAllByTestId('turn').map((turn) =>
      within(turn)
        .queryAllByTestId('subagent')
        .filter((row) => row.textContent?.includes(CODING_BG_WRITER_TITLE)),
    )

  it(
    'shows it once, under the turn that started it, with what the later turn said of it, live and after a reload',
    { timeout: 60_000 },
    async () => {
      // The server's clock moves on between the two turns (each message's time orders the transcript).
      let at = FIXED.getTime()
      configureMocks({ now: () => at })
      await launch()
      await screen.findByTestId('agents-working', {}, LONG)
      // The first turn has saved its reply (its phase was named before it drained, so it may still be finishing).
      await waitFor(() => expect(chatMockCodingTasks().every((t) => !t.live)).toBe(true), LONG)
      // A new message while the writer works takes the session over; its turn carries the writer on, which reports.
      at += 60_000
      configureChatMock({ scenario: 'coding-carried' })
      await userEvent.type(screen.getByLabelText('Message Codex'), 'Is the migration done?')
      await userEvent.click(screen.getByRole('button', { name: copy.send }))
      await transcript().findByText(CODING_CARRIED_REPLY, undefined, LONG)
      await openLogs()
      await waitFor(() => {
        const rows = writerRows()
        expect(rows.map((r) => r.length)).toEqual([0, 1, 0])
        expect(rows[1]![0]).toHaveAttribute('data-phase', 'done')
      }, LONG)
      // The map lists it once too.
      expect(await chip()).toHaveTextContent(/^2 agents/)
      // A reload: history alone (each turn's saved reply lists the writer) says the same.
      cleanup()
      clearChatRegistry()
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      await screen.findByText(CODING_CARRIED_REPLY, undefined, LONG)
      await openLogs()
      await waitFor(() => {
        const rows = writerRows()
        expect(rows.map((r) => r.length)).toEqual([0, 1, 0])
        expect(rows[1]![0]).toHaveAttribute('data-phase', 'done')
      }, LONG)
    },
  )
})

describe('a page that opens while the background phase runs (a reload)', () => {
  it(
    'rebuilds the map from the saved reply and the session’s word, follows the phase, and ends with it',
    { timeout: 60_000 },
    async () => {
      // `?mock=coding-agents-working`: the turn ran in another tab, or in this one before the reload, and its subagents
      // still work. Reading the sessions seeds it; the page opens once its turn has answered.
      configureMocks({ chatVariants: ['coding-agents-working'] })
      configureChatMock({ backgroundStretchMs: 0, backgroundHeld: true })
      await fetch(new URL('/api/sessions', globalThis.location.origin))
      // The phase is named as it starts, before its turn drains: wait for the turn to end too.
      await waitFor(() => {
        expect(chatMockBackgroundTasks().some((t) => t.live)).toBe(true)
        expect(chatMockCodingTasks().every((t) => !t.live)).toBe(true)
      }, LONG)
      const rec = recordRequestBodies()
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      await screen.findByText(
        /three cases: UTC, a positive offset and a negative one/,
        {},
        firstRender(),
      )
      rendered = true
      await transcript().findByText(CODING_BG_REPLY, undefined, LONG)
      expect(transcript().getByText(BACKGROUND_TURN_TEXT)).toBeInTheDocument()
      expect(await screen.findByTestId('agents-working', {}, LONG)).toBeInTheDocument()
      expect(await chip()).toHaveTextContent('2 agents · 2 running')
      await waitFor(() => expect(rpcCalls(rec, 'tasks/resubscribe')).toHaveLength(1))
      chatMockPlayBackground()
      await waitFor(() => expect(screen.queryByTestId('agents-working')).toBeNull(), LONG)
      expect(await chip()).toHaveTextContent(/^2 agents$/)
      await waitFor(
        () => expect(transcript().getAllByTestId('cycle-message')).toHaveLength(2),
        LONG,
      )
    },
  )
})

describe('a background phase whose stream keeps dropping', () => {
  it(
    'is read again later each time, and history is not read again for a drop',
    { timeout: 60_000 },
    async () => {
      vi.useFakeTimers({ shouldAdvanceTime: true, now: FIXED })
      try {
        /** When each read of the phase was asked, on the page's clock. */
        const reads: number[] = []
        // Every read of the phase gets what it had before (its seq 1 again: no news), then the stream drops.
        server.use(
          http.post('/api/agents/:agentId', async ({ request }) => {
            const body = (await request
              .clone()
              .json()
              .catch(() => null)) as { method?: string; params?: { id?: string } } | null
            const taskId = body?.params?.id
            if (
              body?.method !== 'tasks/resubscribe' ||
              !chatMockBackgroundTasks().some((t) => t.taskId === taskId)
            )
              return undefined
            reads.push(Date.now())
            const frame = {
              statusUpdate: {
                taskId,
                contextId: SEEDED_CODING_SESSION,
                status: {
                  state: 'TASK_STATE_WORKING',
                  message: {
                    parts: [
                      {
                        data: {
                          schema_version: '1.0',
                          event: 'subagent',
                          id: MAPPER,
                          state: 'running',
                          seq: 1,
                        },
                      },
                    ],
                  },
                },
              },
            }
            return new HttpResponse(`data: ${JSON.stringify(frame)}\n\n`, {
              headers: { 'Content-Type': 'text/event-stream' },
            })
          }),
        )
        const rec = await launch(userEvent.setup({ advanceTimers: vi.advanceTimersByTime }))
        const historyReads = () =>
          rec.requests.filter(
            (r) =>
              r.method === 'GET' &&
              r.url.pathname === `/api/chat/sessions/${SEEDED_CODING_SESSION}/messages`,
          ).length
        await waitFor(() => expect(reads).toHaveLength(1), LONG)
        /** Let the page's clock run on to `at`. */
        const runTo = (at: number) => vi.advanceTimersByTimeAsync(Math.max(0, at - Date.now()))
        // The first read brought news (seq 1), so its drop is the first failure: the next waits the shortest time.
        // Each later read only replays it, so each drop doubles the wait. Nothing is read before a wait is over.
        const first = agentTuning.BACKGROUND_RETRY_MS
        let before = 0
        for (const [n, wait] of [
          [1, first],
          [2, first * 2],
          [3, first * 4],
        ] as const) {
          const last = reads[n - 1]!
          await runTo(last + wait - first / 4)
          expect(reads).toHaveLength(n)
          await runTo(last + wait + first / 4)
          await waitFor(() => expect(reads).toHaveLength(n + 1), LONG)
          if (n === 1) before = historyReads()
        }
        const waits = reads.slice(1).map((at, i) => at - reads[i]!)
        expect(waits[0]).toBeGreaterThanOrEqual(first)
        expect(waits[1]).toBeGreaterThanOrEqual(first * 2)
        expect(waits[2]).toBeGreaterThanOrEqual(first * 4)
        // A dropped stream saved nothing: history is not read again for it.
        await rec.flush()
        expect(historyReads()).toBe(before)
        // The page still says the agents work: the session names the phase.
        expect(screen.getByTestId('agents-working')).toBeInTheDocument()
      } finally {
        vi.useFakeTimers({ toFake: ['Date'], now: FIXED })
      }
    },
  )
})
