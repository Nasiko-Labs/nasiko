/**
 * A coding session's conversation (part 4 of 4), Chat's `SessionView` as Code's workspace (`/code/<id>`) shows it:
 * named for its harness, its repository and its sandbox's state in the header, later messages sent as coding turns (the
 * client saves the user row, the server the reply), the hand-over from the live turn to the saved rows, a turn that
 * fails after saying part of its reply, and the composer's rules. The seed is `?mock=coding-session`
 * (mocks/codingSessions.ts `seedCodingSession`).
 */
import { cleanup, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { CODING_PARTIAL_REPLY } from '@nasiko/mocks/chat'
import { chatMockCodingTasks, chatMockMessages, configureChatMock } from '@nasiko/mocks/chatStore'
import {
  CODING_TURN_ERROR,
  codingSessionHandle,
  codingSessionsMockState,
  FAILED_TURN_TEXT,
  LOST_TURN_TEXT,
  MOCK_OPENCODE_PORT,
  SEEDED_CODING_SESSION,
  SEEDED_CODING_TURN,
} from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { copy, errorCopy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const QUESTION = 'Does the date helper handle time zones?'
const REPLY = /converts every date to UTC before formatting/

/** Open the seeded session in its workspace once its history shows. */
async function openSeeded() {
  configureMocks({ chatVariants: ['coding-session'] })
  const view = renderApp(`/code/${SEEDED_CODING_SESSION}`)
  await screen.findByText(/three cases: UTC, a positive offset and a negative one/)
  return view
}

const transcript = () => within(document.getElementById('chat-transcript')!)
const composer = () => screen.getByLabelText('Message Codex')
const sendButton = () => screen.getByRole('button', { name: copy.send })

async function send(text: string) {
  await userEvent.type(composer(), text)
  await userEvent.click(sendButton())
}

/** The turn's reply in its saved rendering: each saved reply has its own Copy button, the live one none. */
const savedReplies = (n: number) =>
  waitFor(
    () => expect(transcript().getAllByRole('button', { name: copy.copyReply })).toHaveLength(n),
    {
      timeout: 8000,
    },
  )

/** A rendered Markdown paragraph whose text (code spans included) is `markdown`'s. */
const paragraph = (markdown: string) => (_: string, el: Element | null) =>
  el?.tagName === 'P' && el.textContent?.trim() === markdown.replace(/`/g, '').trim()

const posts = (rec: ReturnType<typeof recordRequestBodies>, path: RegExp) =>
  rec.requests.filter((r) => r.method === 'POST' && path.test(r.url.pathname))
const userRows = (rec: ReturnType<typeof recordRequestBodies>) =>
  posts(rec, /^\/api\/chat\/sessions\/[^/]+\/messages$/).filter(
    (r) => (r.body as { role?: string }).role === 'user',
  )

describe('opening a coding session', () => {
  it('reads as its harness, with its repository and its sandbox asleep', async () => {
    await openSeeded()
    const chip = screen.getByTestId('identity-chip')
    expect(chip).toHaveTextContent(/^Codex,/)
    expect(screen.queryByText('Codex sessions')).toBeNull()
    // The header's link (Code's rail names the repository too, as text inside its row's link).
    expect(
      await screen.findByRole('link', { name: /^Repository:\s*nasiko-labs\/date-utils$/ }),
    ).toHaveAttribute('href', 'https://github.com/nasiko-labs/date-utils')
    expect(await screen.findByTestId('session-state')).toHaveTextContent(copy.sessionState.parked)
    expect(screen.getByTestId('session-sleeping')).toHaveTextContent(copy.sessionSleeping)
    expect(transcript().getByText(SEEDED_CODING_TURN.user)).toBeInTheDocument()
  })

  it('a parked harness agent never holds the composer, which takes no attachments', async () => {
    await openSeeded()
    // The harness agent is parked, as it is whenever no session runs.
    expect(screen.queryByText(copy.targetNotRunning('Codex'))).toBeNull()
    await userEvent.type(composer(), 'next')
    expect(sendButton()).toBeEnabled()
    expect(sendButton()).not.toHaveAttribute('aria-disabled')
    expect(screen.queryByRole('button', { name: copy.attach })).toBeNull()
  })
})

describe('a later message', () => {
  it('is a coding turn: the client saves the user row, the server the reply, and the saved rows show once', async () => {
    const rec = recordRequestBodies()
    await openSeeded()
    const [session] = codingSessionsMockState().sessions
    await send(QUESTION)
    // The parked sandbox wakes first.
    expect(await screen.findByText(copy.phaseStartingHarness('Codex'))).toBeInTheDocument()
    expect(screen.getByTestId('session-state')).toHaveTextContent(copy.sessionState.starting)
    expect(screen.queryByTestId('session-sleeping')).toBeNull()
    expect(await transcript().findByText(REPLY, undefined, { timeout: 8000 })).toBeInTheDocument()
    // Then history: the seeded reply and this one, each once, under one bubble of the question.
    await savedReplies(2)
    expect(transcript().getAllByText(QUESTION)).toHaveLength(1)
    expect(transcript().getAllByText(REPLY)).toHaveLength(1)
    await waitFor(() =>
      expect(screen.getByTestId('session-state')).toHaveTextContent(copy.sessionState.running),
    )
    expect(screen.queryByTestId('session-sleeping')).toBeNull()
    await rec.flush()
    expect(userRows(rec).map((r) => (r.body as { content: string }).content)).toEqual([QUESTION])
    expect(rec.assistantPosts()).toEqual([])
    const [dispatch] = posts(rec, /^\/api\/orchestrator\/a2a$/)
    const params = (
      dispatch!.body as {
        params: { message: { contextId: string }; metadata: { agent_id: string } }
      }
    ).params
    expect(params.metadata.agent_id).toBe(session!.agent_id)
    expect(params.message.contextId).toBe(SEEDED_CODING_SESSION)
    // The session was read again once the turn ended.
    expect(
      rec.requests.filter(
        (r) => r.method === 'GET' && r.url.pathname === `/api/sessions/${SEEDED_CODING_SESSION}`,
      ).length,
    ).toBeGreaterThanOrEqual(2)
    rec.stop()
  })

  it("a new session's first turn retitles it in Code's rail", async () => {
    const res = await fetch(new URL('/api/sessions', globalThis.location.origin), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness: 'codex' }),
    })
    const opened = ((await res.json()) as { data: { session_id: string } }).data
    renderApp(`/code/${opened.session_id}`)
    const rail = await screen.findByRole('navigation', { name: 'Coding sessions' })
    expect(await within(rail).findByText('Coding session')).toBeInTheDocument()
    await send('Fix the flaky date test')
    expect(
      await within(rail).findByText('Fix the flaky date test', undefined, { timeout: 8000 }),
    ).toBeInTheDocument()
    expect(within(rail).queryByText('Coding session')).toBeNull()
  })
})

describe('a coding turn that fails', () => {
  it('after saying part of its reply still shows its notice, beside the saved partial reply', async () => {
    configureChatMock({ scenario: 'coding-fails-midway' })
    await openSeeded()
    await send(QUESTION)
    const notice = await screen.findByTestId('error-notice', undefined, { timeout: 8000 })
    expect(notice).toHaveTextContent(errorCopy.agentFailed.problem)
    expect(within(notice).getByRole('button', { name: copy.runAgain })).toBeInTheDocument()
    // The server saved what it said: history shows it once, and the notice stays.
    await savedReplies(2)
    expect(transcript().getAllByText(paragraph(CODING_PARTIAL_REPLY))).toHaveLength(1)
    expect(screen.getByTestId('error-notice')).toBeInTheDocument()
  })

  it(
    'after a reload: its saved error reads as the live one did, and one the session says ended is not waited for',
    {
      timeout: 60_000,
    },
    async () => {
      configureMocks({ chatVariants: ['coding-turn-failed'] })
      renderApp(`/code/${SEEDED_CODING_SESSION}`)
      // A first render in a run pays for compiling the page: a long first wait.
      await screen.findByText(LOST_TURN_TEXT, undefined, { timeout: 30_000 })
      // Both cards once the session's own view has loaded.
      await waitFor(() => expect(screen.getAllByTestId('error-notice')).toHaveLength(2))
      const [saved, lost] = screen.getAllByTestId('error-notice')
      // The error the server saved for the earlier turn: the live turn's card, with the agent's words, and no empty reply.
      expect(saved).toHaveTextContent(errorCopy.agentFailed.problem)
      expect(within(saved!).getByTestId('error-notice-reason')).toHaveTextContent(CODING_TURN_ERROR)
      expect(transcript().getAllByText(FAILED_TURN_TEXT)).toHaveLength(1)
      expect(transcript().getAllByRole('button', { name: copy.copyReply })).toHaveLength(1)
      // The newest turn saved nothing, but the session says it ended since: no checking, the composer free, Run again.
      expect(lost).toHaveTextContent(errorCopy.noReply.problem)
      expect(within(lost!).getByRole('button', { name: copy.runAgain })).toBeInTheDocument()
      expect(screen.queryByTestId('checking-reply')).toBeNull()
      expect(screen.queryByText(copy.lockedChecking)).toBeNull()
      expect(composer()).toBeEnabled()
    },
  )

  it('Run again after a retryable failure re-sends the message without a second user row', async () => {
    configureChatMock({ scenario: 'coding-fails-midway' })
    const rec = recordRequestBodies()
    await openSeeded()
    await send(QUESTION)
    await screen.findByTestId('error-notice', undefined, { timeout: 8000 })
    // Once history has the partial reply (the turn moves onto its saved row, so the notice is drawn anew).
    await savedReplies(2)
    const notice = screen.getByTestId('error-notice')
    configureChatMock({ scenario: 'coding-plain' })
    await userEvent.click(within(notice).getByRole('button', { name: copy.runAgain }))
    const dialog = await screen.findByRole('alertdialog', { name: copy.runAgainConfirmTitle })
    await userEvent.click(within(dialog).getByRole('button', { name: copy.runAgain }))
    expect(await transcript().findByText(REPLY, undefined, { timeout: 8000 })).toBeInTheDocument()
    // The seeded reply, the partial one and this one.
    await savedReplies(3)
    expect(transcript().getAllByText(QUESTION)).toHaveLength(1)
    expect(screen.queryByTestId('error-notice')).toBeNull()
    await rec.flush()
    expect(userRows(rec)).toHaveLength(1)
    expect(posts(rec, /^\/api\/orchestrator\/a2a$/)).toHaveLength(2)
    expect(rec.assistantPosts()).toEqual([])
    rec.stop()
  })

  it('refused because sessions are off: no Retry, and Send stays off with the reason', async () => {
    configureChatMock({ scenario: 'coding-sessions-off' })
    await openSeeded()
    await send(QUESTION)
    const notice = await screen.findByTestId('error-notice')
    expect(notice).toHaveTextContent(errorCopy.codingSessionsOff.problem)
    expect(within(notice).queryByRole('button', { name: copy.retry })).toBeNull()
    await userEvent.type(composer(), 'again')
    expect(composer()).toHaveAccessibleDescription(new RegExp(copy.lockedSessionsOff))
    expect(sendButton()).toHaveAttribute('aria-disabled', 'true')
  })
})

/** The proxy's `tasks/cancel` for a coding turn's task (sessions/tasks.rs), as another tab or the CLI sends it. */
const cancelElsewhere = (agentId: string, taskId: string) =>
  fetch(new URL(`/api/agents/${agentId}`, globalThis.location.origin), {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: 'other-tab',
      method: 'tasks/cancel',
      params: { id: taskId },
    }),
  })

describe('one home', () => {
  it("names a coding session in Code's rail as its header does, from the harness catalog", async () => {
    const res = await fetch(new URL('/api/sessions', globalThis.location.origin), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness: 'opencode' }),
    })
    const opened = ((await res.json()) as { data: { session_id: string } }).data
    renderApp(`/code/${opened.session_id}`)
    const rail = await screen.findByRole('navigation', { name: 'Coding sessions' })
    await waitFor(() => expect(within(rail).getByText(/^OpenCode/)).toBeInTheDocument())
    expect(within(rail).queryByText(/Opencode/)).toBeNull()
    expect(screen.getByTestId('identity-chip')).toHaveTextContent(/^OpenCode,/)
  })

  it('/chat/<coding session> moves to /code/<id>, and the Chat rail never lists it', async () => {
    configureMocks({ chatVariants: ['coding-session'] })
    const { router } = renderApp(`/chat/${SEEDED_CODING_SESSION}`)
    await waitFor(() =>
      expect(router.state.location.pathname).toBe(`/code/${SEEDED_CODING_SESSION}`),
    )
    await screen.findByText(/three cases: UTC, a positive offset and a negative one/)
    await router.navigate({ to: '/chat' })
    const rail = await screen.findByRole('navigation', { name: 'Chats' })
    await within(rail).findAllByTestId('rail-row')
    expect(within(rail).queryByText(SEEDED_CODING_TURN.user)).toBeNull()
  })

  it('a chat that is no coding session moves from /code/<id> back to Chat', async () => {
    const { router } = renderApp('/chat')
    const rail = await screen.findByRole('navigation', { name: 'Chats' })
    const [first] = await within(rail).findAllByTestId('rail-row')
    const sessionId = first!.getAttribute('href')!.split('/').pop()!
    await router.navigate({ to: '/code/$sessionId', params: { sessionId } })
    await waitFor(() => expect(router.state.location.pathname).toBe(`/chat/${sessionId}`))
  })
})

describe('Stop', () => {
  it('says Stop, cancels the turn on the server, and the turn reads as stopped', async () => {
    const rec = recordRequestBodies()
    await openSeeded()
    const [session] = codingSessionsMockState().sessions
    await send(QUESTION)
    const stop = await screen.findByRole('button', { name: copy.stopTurn })
    expect(screen.queryByRole('button', { name: copy.stopReceiving })).toBeNull()
    await userEvent.click(stop)
    expect(
      await screen.findByTestId('turn-stopped', undefined, { timeout: 8000 }),
    ).toHaveTextContent(copy.turnStopped)
    // The server's turn ended too, not only this page's reading of it.
    await waitFor(() => expect(chatMockCodingTasks().map((t) => t.live)).toEqual([false]))
    await rec.flush()
    const cancels = posts(rec, new RegExp(`^/api/agents/${session!.agent_id}$`))
    expect(cancels.map((r) => (r.body as { method: string }).method)).toEqual(['tasks/cancel'])
    expect(screen.queryByTestId('error-notice')).toBeNull()
    rec.stop()
  })

  it('before the turn named its task, reads on until it does, then cancels it (the mock turn runs on unread)', async () => {
    // The dispatch answers after Stop was pressed: nothing names the task until its first frame.
    let release!: () => void
    const gate = new Promise<void>((r) => (release = r))
    server.use(
      http.post(
        '/api/orchestrator/a2a',
        async () => {
          await gate
          return undefined
        },
        { once: true },
      ),
    )
    const rec = recordRequestBodies()
    await openSeeded()
    const [session] = codingSessionsMockState().sessions
    await send(QUESTION)
    await userEvent.click(await screen.findByRole('button', { name: copy.stopTurn }))
    expect(chatMockCodingTasks()).toEqual([])
    release()
    await waitFor(() => expect(chatMockCodingTasks().map((t) => t.live)).toEqual([false]), {
      timeout: 8000,
    })
    await waitFor(() => expect(screen.getByTestId('turn-stopped')).toBeInTheDocument())
    // Cancelled, not left to run: the task was cancelled by its id, and it said nothing, so no reply was saved.
    await rec.flush()
    const [cancel] = posts(rec, new RegExp(`^/api/agents/${session!.agent_id}$`))
    expect(cancel?.body).toMatchObject({
      method: 'tasks/cancel',
      params: { id: chatMockCodingTasks()[0]!.taskId },
    })
    expect(
      chatMockMessages(SEEDED_CODING_SESSION).filter((m) => m.role === 'assistant'),
    ).toHaveLength(1)
    rec.stop()
  })
})

describe('a turn cancelled elsewhere', () => {
  it('reads as stopped, not as the agent reporting an error, and offers no Run again', async () => {
    await openSeeded()
    const [session] = codingSessionsMockState().sessions
    await send(QUESTION)
    await waitFor(() => expect(chatMockCodingTasks()).toHaveLength(1))
    const [task] = chatMockCodingTasks()
    await cancelElsewhere(session!.agent_id!, task!.taskId)
    expect(
      await screen.findByTestId('turn-stopped', undefined, { timeout: 8000 }),
    ).toHaveTextContent(copy.turnStopped)
    expect(screen.queryByText(errorCopy.agentFailed.problem)).toBeNull()
    expect(screen.queryByTestId('error-notice')).toBeNull()
    expect(screen.queryByRole('button', { name: copy.runAgain })).toBeNull()
  })
})

describe('refusals before any frame, in a coding session’s words', () => {
  const refuseDispatch = (status: number, code: number, message: string) =>
    server.use(
      http.post(
        '/api/orchestrator/a2a',
        () => HttpResponse.json({ jsonrpc: '2.0', id: null, error: { code, message } }, { status }),
        { once: true },
      ),
    )

  it('a 503 with a reason is the session not running as the server is set up: the reason, no Run again, no Agents', async () => {
    const reason = 'no model is configured for this harness; ask an admin to set one'
    refuseDispatch(503, -32603, reason)
    await openSeeded()
    await send(QUESTION)
    const notice = await screen.findByTestId('error-notice')
    expect(notice).toHaveTextContent(errorCopy.codingNotConfigured.problem)
    expect(notice).toHaveTextContent(reason)
    expect(within(notice).queryByRole('button', { name: copy.runAgain })).toBeNull()
    expect(within(notice).queryByRole('button', { name: copy.retry })).toBeNull()
    expect(within(notice).queryByRole('link', { name: copy.agentsPage })).toBeNull()
  })

  it('a 404 session_not_found says the session no longer exists, with no Agents link', async () => {
    refuseDispatch(404, -32607, 'session_not_found')
    await openSeeded()
    await send(QUESTION)
    const notice = await screen.findByTestId('error-notice')
    expect(notice).toHaveTextContent(errorCopy.codingSessionGone.problem)
    expect(notice).not.toHaveTextContent(errorCopy.agentGone.problem)
    expect(within(notice).queryByRole('link', { name: copy.agentsPage })).toBeNull()
    expect(within(notice).queryByRole('button', { name: copy.runAgain })).toBeNull()
  })

  it('a 409 -32611 (every session busy) names the harness and offers Retry', async () => {
    configureChatMock({ scenario: 'coding-limit-refused' })
    await openSeeded()
    await send(QUESTION)
    const notice = await screen.findByTestId('error-notice')
    expect(notice).toHaveTextContent(copy.sessionsAllBusy('Codex'))
    expect(within(notice).getByRole('button', { name: copy.retry })).toBeInTheDocument()
  })
})

describe('saved tool calls', () => {
  it('a past reply’s calls, as the server saved them, fold under its turn’s timer row above the reply', async () => {
    await openSeeded()
    const timer = await screen.findByTestId('turn-timer')
    expect(timer).toHaveTextContent('Worked')
    expect(screen.queryByTestId('recorded-calls')).toBeNull()
    const reply = transcript().getByText(/three cases: UTC, a positive offset and a negative one/)
    expect(timer.compareDocumentPosition(reply) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy()
    await userEvent.click(timer)
    await userEvent.click(screen.getByRole('button', { name: 'Edited 1 file, ran 1 command' }))
    const rows = screen.getAllByTestId('tool-call').map((row) => row.textContent)
    expect(rows).toEqual(['Edited src/date.test.ts', 'Ran npm test -- date'])
  })

  it('a turn’s calls stay once the live turn hands over to the saved reply', async () => {
    await openSeeded()
    await send(QUESTION)
    await savedReplies(2)
    // Each turn has its timer row: the seeded one folds the calls its reply was saved with, the one this tab ran
    // keeps its work log in memory (CodingActivity), folded once it ended.
    const ran = () => screen.getAllByTestId('turn-timer')[1]!
    await waitFor(() => expect(ran()).toHaveAttribute('aria-expanded', 'false'))
    expect(screen.getAllByTestId('turn-timer')).toHaveLength(2)
    await userEvent.click(ran())
    expect(screen.getByText('Read src/date.ts')).toBeInTheDocument()
  })
})

describe("an OpenCode session's background commands", () => {
  it('lists the ports its sandbox listens on, which a Codex session never reads', async () => {
    const rec = recordRequestBodies()
    await openSeeded()
    expect(screen.queryByText(/Listening on :/)).toBeNull()
    cleanup()
    const res = await fetch(new URL('/api/sessions', globalThis.location.origin), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness: 'opencode' }),
    })
    const opened = ((await res.json()) as { data: { session_id: string } }).data
    codingSessionHandle(opened.session_id)!.setRuntimeState('running')
    renderApp(`/code/${opened.session_id}`)
    // The dev server OpenCode started with `&`: a background command in the chip and the map, from no turn.
    const chip = await screen.findByTestId('agent-map-chip')
    expect(chip).toHaveTextContent('1 command · 1 running')
    await userEvent.click(chip)
    const commands = await screen.findByTestId('agent-map-commands')
    expect(within(commands).getByText(`Listening on :${MOCK_OPENCODE_PORT}`)).toBeInTheDocument()
    expect(within(commands).queryByText(/^From /)).toBeNull()
    await rec.flush()
    // Read once as the page opened and again as the map did; never for the Codex session.
    const reads = rec.requests.filter((r) => r.url.pathname.endsWith('/ports'))
    expect(reads.map((r) => r.url.pathname)).toEqual(
      Array(2).fill(`/api/sessions/${opened.session_id}/ports`),
    )
  })
})
