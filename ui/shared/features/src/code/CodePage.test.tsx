/**
 * `/code`: the sidebar's Code item (hidden while the catalog lists no harness), the launcher (the harness, `?harness=`
 * and the remembered pick, the optional repository and its checks, the first message, Start session: open the session,
 * then send into it as a coding turn, and land in its workspace; each refusal of the open) and "Your sessions".
 */
import { cleanup, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { copy as chatCopy, errorCopy } from '@nasiko/features/chat/copy'
import { CODE_DRAFT_KEY, clearDrafts, readDraft, writeDraft } from '@nasiko/features/chat/drafts'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import { tuning } from '@nasiko/features/chat/tuning'
import {
  codingSessionsMockState,
  SEEDED_CODING_SESSION,
  SEEDED_CODING_TURN,
} from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { ADMIN_ID } from '@nasiko/mocks/seed-harness'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { readRememberedHarness } from './remember'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const REPLY = /converts every date to UTC before formatting/

/** Coding sessions switched off on the server (`?mock=coding-off` in the browser): the catalog is empty. */
const sessionsOff = () =>
  configureMocks({ seed, now, loggedIn: true, chatVariants: ['coding-off'] })

const nav = () => screen.findByRole('navigation', { name: 'Main' })
const message = () => screen.getByRole('textbox', { name: copy.start.message })
const repoField = () => screen.getByRole('textbox', { name: /^Repository/ })
const startButton = () => screen.getByRole('button', { name: /^(Start session|Starting )/ })

/** Answer `POST /api/sessions` once with this refusal; the mock answers any later one. */
const refuseOpen = (status: number, body: Record<string, unknown>) =>
  server.use(http.post('/api/sessions', () => HttpResponse.json(body, { status }), { once: true }))

/** Write the first message for the picked harness and start the session. */
async function start(text: string) {
  await userEvent.type(await screen.findByRole('textbox', { name: copy.start.message }), text)
  await userEvent.click(startButton())
}

const posts = (rec: ReturnType<typeof recordRequestBodies>, path: RegExp) =>
  rec.requests.filter((r) => r.method === 'POST' && path.test(r.url.pathname))

describe('the sidebar', () => {
  it('shows Code right under Chat once the catalog lists a harness', async () => {
    renderApp('/agents')
    const main = await nav()
    const code = await within(main).findByRole('link', { name: 'Code' })
    expect(code).toHaveAttribute('href', '/code')
    const links = within(main)
      .getAllByRole('link')
      .map((l) => l.textContent)
    expect(links.indexOf('Code')).toBe(links.indexOf('Chat') + 1)
  })

  it('hides it while coding sessions are off (`?mock=coding-off`)', async () => {
    sessionsOff()
    const rec = recordRequests()
    renderApp('/agents')
    const main = await nav()
    await within(main).findByRole('link', { name: 'Chat' })
    await waitFor(() => expect(rec.urls.some((u) => u.pathname === '/api/harnesses')).toBe(true))
    // Proves an absence (no late item once the empty catalog lands).
    await new Promise((r) => setTimeout(r, 50))
    expect(within(main).queryByRole('link', { name: 'Code' })).toBeNull()
    rec.stop()
  })

  it('marks Code current on a session’s workspace too', async () => {
    configureMocks({ chatVariants: ['coding-session'] })
    renderApp(`/code/${SEEDED_CODING_SESSION}`)
    const main = await nav()
    await waitFor(() =>
      expect(within(main).getByRole('link', { name: 'Code' })).toHaveAttribute(
        'aria-current',
        'page',
      ),
    )
  })
})

describe('the launcher', () => {
  it('offers every harness, the first picked, and asks what it should do', async () => {
    renderApp('/code')
    expect(await screen.findByRole('heading', { level: 1, name: copy.title })).toBeInTheDocument()
    expect(screen.getByText(copy.subline)).toBeInTheDocument()
    const group = await screen.findByRole('radiogroup', { name: copy.start.harness })
    expect(
      within(group)
        .getAllByRole('radio')
        .map((r) => r.closest('label')?.textContent),
    ).toEqual(['Claude Code', 'Codex', 'OpenCode'])
    expect(within(group).getByRole('radio', { name: 'Claude Code' })).toBeChecked()
    expect(message()).toHaveAttribute('placeholder', copy.start.messagePlaceholder('Claude Code'))
    expect(repoField()).toHaveAccessibleDescription(copy.start.repoHint)
  })

  it('?harness=claude-code picks it; a pick is the URL’s and is remembered', async () => {
    const { router } = renderApp('/code?harness=opencode')
    expect(await screen.findByRole('radio', { name: 'OpenCode' })).toBeChecked()
    await userEvent.click(screen.getByRole('radio', { name: 'Codex' }))
    await waitFor(() => expect(router.state.location.search).toMatchObject({ harness: 'codex' }))
    expect(screen.getByRole('radio', { name: 'Codex' })).toBeChecked()
    expect(message()).toHaveAttribute('placeholder', copy.start.messagePlaceholder('Codex'))
    expect(readRememberedHarness(ADMIN_ID)).toBe('codex')
  })

  it('a remembered harness is picked on the next visit; an unlisted ?harness= is ignored', async () => {
    renderApp('/code?harness=claude-code')
    expect(await screen.findByRole('radio', { name: 'Claude Code' })).toBeChecked()
    await userEvent.click(screen.getByRole('radio', { name: 'OpenCode' }))
    await waitFor(() => expect(readRememberedHarness(ADMIN_ID)).toBe('opencode'))
    cleanup()
    renderApp('/code?harness=cursor')
    expect(await screen.findByRole('radio', { name: 'OpenCode' })).toBeChecked()
  })

  it('keyboard: arrows move the pick, as a radio group does', async () => {
    renderApp('/code?harness=claude-code')
    const claude = await screen.findByRole('radio', { name: 'Claude Code' })
    claude.focus()
    await userEvent.keyboard('{ArrowRight}')
    await waitFor(() => expect(screen.getByRole('radio', { name: 'Codex' })).toBeChecked())
  })

  it('says sessions aren’t available while the catalog is empty, with no form', async () => {
    sessionsOff()
    renderApp('/code')
    expect(await screen.findByTestId('sessions-unavailable')).toHaveTextContent(
      copy.start.unavailable,
    )
    expect(screen.queryByRole('radiogroup')).toBeNull()
    expect(screen.queryByRole('button', { name: copy.start.submit })).toBeNull()
  })

  it('a stored draft survives a cold load', async () => {
    writeDraft(ADMIN_ID, CODE_DRAFT_KEY, 'half a thought')
    renderApp('/code?harness=codex')
    await waitFor(() => expect(message()).toHaveValue('half a thought'))
  })

  it('wants a first message before it opens anything', async () => {
    const rec = recordRequestBodies()
    renderApp('/code?harness=codex')
    await screen.findByRole('radio', { name: 'Codex' })
    await userEvent.click(startButton())
    expect(await screen.findByTestId('message-problem')).toHaveTextContent(copy.start.needMessage)
    expect(message()).toHaveFocus()
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/)).toEqual([])
    rec.stop()
  })
})

describe('Start session', () => {
  it('opens the session, sends into it as a coding turn and lands in its workspace, where the reply shows', async () => {
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    await start('Does the date helper handle time zones?')
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    const [session] = codingSessionsMockState().sessions
    expect(router.state.location.pathname).toBe(`/code/${session!.session_id}`)
    expect(
      await screen.findByText(REPLY, undefined, {
        timeout: 8000,
      }),
    ).toBeInTheDocument()
    await rec.flush()
    // The open, then the user row, then the turn: never the chat create, never an assistant row.
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([{ harness: 'codex' }])
    expect(posts(rec, /^\/api\/chat\/sessions$/)).toEqual([])
    const saved = posts(rec, /^\/api\/chat\/sessions\/[^/]+\/messages$/)
    expect(saved.map((r) => [r.url.pathname, (r.body as { role: string }).role])).toEqual([
      [`/api/chat/sessions/${session!.session_id}/messages`, 'user'],
    ])
    expect(rec.assistantPosts()).toEqual([])
    const [dispatch] = posts(rec, /^\/api\/orchestrator\/a2a$/)
    const params = (
      dispatch!.body as {
        params: { message: { contextId: string }; metadata: { agent_id: string } }
      }
    ).params
    expect(params.metadata.agent_id).toBe(session!.agent_id)
    expect(params.message.contextId).toBe(session!.session_id)
    // The harness is remembered and the launcher's draft is gone.
    expect(readRememberedHarness(ADMIN_ID)).toBe('codex')
    expect(readDraft(ADMIN_ID, CODE_DRAFT_KEY)).toBe('')
    rec.stop()
  })

  it('a double press opens one session; the button says the session is starting meanwhile', async () => {
    let release!: () => void
    const gate = new Promise<void>((r) => {
      release = r
    })
    server.use(
      http.post('/api/sessions', async () => {
        await gate
        return undefined
      }),
    )
    const rec = recordRequestBodies()
    renderApp('/code?harness=codex')
    await userEvent.type(await screen.findByRole('textbox', { name: copy.start.message }), 'hello')
    await userEvent.click(startButton())
    await userEvent.click(startButton())
    await waitFor(() => expect(startButton()).toHaveTextContent(copy.start.starting('Codex')))
    expect(startButton()).toHaveAttribute('aria-disabled', 'true')
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/)).toHaveLength(1)
    release()
    await waitFor(() => expect(codingSessionsMockState().sessions).toHaveLength(1))
    rec.stop()
  })

  it('a message too long to send is refused before any session opens, and stays', async () => {
    const before = tuning.MESSAGE_MAX_CHARS
    tuning.MESSAGE_MAX_CHARS = 10
    try {
      const rec = recordRequestBodies()
      renderApp('/code?harness=codex')
      await start('a message longer than ten')
      expect(await screen.findByTestId('message-problem')).toHaveTextContent(
        errorCopy.tooLong.problem,
      )
      expect(message()).toHaveValue('a message longer than ten')
      await rec.flush()
      expect(posts(rec, /^\/api\/sessions$/)).toEqual([])
      expect(codingSessionsMockState().sessions).toEqual([])
      rec.stop()
    } finally {
      tuning.MESSAGE_MAX_CHARS = before
    }
  })
})

describe('an open with no clear answer', () => {
  it('finds the session the server opened all the same and sends there: one session', async () => {
    // The server opens it, but the answer never arrives (a dropped connection).
    server.use(
      http.post(
        '/api/sessions',
        async ({ request }) => {
          await fetch(url('/api/sessions'), {
            method: 'POST',
            headers: { 'Content-Type': 'application/json' },
            body: await request.text(),
          })
          return HttpResponse.error()
        },
        { once: true },
      ),
    )
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    await start('Does the date helper handle time zones?')
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    const sessions = codingSessionsMockState().sessions
    expect(sessions).toHaveLength(1)
    expect(router.state.location.pathname).toBe(`/code/${sessions[0]!.session_id}`)
    expect(await screen.findByText(REPLY, undefined, { timeout: 8000 })).toBeInTheDocument()
    await rec.flush()
    const [dispatch] = posts(rec, /^\/api\/orchestrator\/a2a$/)
    expect(
      (dispatch!.body as { params: { message: { contextId: string } } }).params.message.contextId,
    ).toBe(sessions[0]!.session_id)
    rec.stop()
  })

  it('with no session to find, offers Retry, which looks again before it opens one', async () => {
    server.use(http.post('/api/sessions', () => HttpResponse.error(), { once: true }))
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    await start('try me')
    const note = await screen.findByTestId('open-session-error')
    expect(note).toHaveTextContent(chatCopy.openSession.failed)
    expect(message()).toHaveValue('try me')
    await userEvent.click(within(note).getByRole('button', { name: copy.retry }))
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    expect(codingSessionsMockState().sessions).toHaveLength(1)
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/)).toHaveLength(2)
    // The chat list was read before the open, after the unclear answer, and again before the second open.
    const lists = rec.requests.filter(
      (r) => r.method === 'GET' && r.url.pathname === '/api/chat/sessions',
    )
    expect(lists.length).toBeGreaterThanOrEqual(3)
    rec.stop()
  })
})

describe('the repository', () => {
  it('is optional, checked before opening, and a scp-like URL gets its ssh form in one click', async () => {
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    await userEvent.type(await screen.findByRole('textbox', { name: copy.start.message }), 'look')
    await userEvent.type(repoField(), 'git@github.com:org/repo.git')
    await userEvent.click(startButton())
    const problem = await screen.findByTestId('repo-problem')
    expect(problem).toHaveTextContent(chatCopy.repo.scpLike)
    expect(repoField()).toHaveAttribute('aria-invalid', 'true')
    expect(repoField()).toHaveFocus()
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/)).toEqual([])
    await userEvent.click(
      within(problem).getByRole('button', {
        name: chatCopy.repo.useFix('ssh://git@github.com/org/repo.git'),
      }),
    )
    expect(repoField()).toHaveValue('ssh://git@github.com/org/repo.git')
    expect(screen.queryByTestId('repo-problem')).toBeNull()
    await userEvent.click(startButton())
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([
      { harness: 'codex', repo: 'ssh://git@github.com/org/repo.git' },
    ])
    rec.stop()
  })

  it.each([
    ['http://github.com/org/repo', chatCopy.repo.scheme],
    ['https://me:token@github.com/org/repo', chatCopy.repo.credentials],
    [`https://github.com/${'a'.repeat(2048)}`, chatCopy.repo.tooLong],
  ])('%s is refused in the browser', async (value, words) => {
    renderApp('/code?harness=codex')
    await userEvent.type(await screen.findByRole('textbox', { name: copy.start.message }), 'hi')
    // Pasted: typing 2,000 characters one by one is slow.
    await userEvent.click(repoField())
    await userEvent.paste(value)
    await userEvent.click(startButton())
    expect(await screen.findByTestId('repo-problem')).toHaveTextContent(words)
    expect(codingSessionsMockState().sessions).toEqual([])
  })

  it("the server's refusal shows under the field, and the message stays", async () => {
    renderApp('/code?harness=codex')
    await userEvent.type(
      await screen.findByRole('textbox', { name: copy.start.message }),
      'clone it',
    )
    await userEvent.type(repoField(), 'https://example.com/org/repo.git')
    await userEvent.click(startButton())
    expect(await screen.findByTestId('repo-problem')).toHaveTextContent(
      'repo host is not in the allowed list',
    )
    expect(screen.queryByTestId('open-session-error')).toBeNull()
    expect(message()).toHaveValue('clone it')
    // An edit clears it.
    await userEvent.type(repoField(), 'x')
    expect(screen.queryByTestId('repo-problem')).toBeNull()
  })
})

describe('a refused open', () => {
  it('an edition refusal (402) shows in the server words, without Retry; the draft stays', async () => {
    refuseOpen(402, {
      error: 'This workspace can add no more agents.',
      code: 'agent_limit_reached',
      actions: [{ kind: 'upgrade' }],
    })
    renderApp('/code?harness=codex')
    await start('start')
    const note = await screen.findByTestId('open-session-error')
    expect(note).toHaveTextContent('This workspace can add no more agents.')
    expect(within(note).queryByRole('button', { name: copy.retry })).toBeNull()
    expect(message()).toHaveValue('start')
    expect(readDraft(ADMIN_ID, CODE_DRAFT_KEY)).toBe('start')
  })

  it('a taken agent name (409) says what to rename', async () => {
    refuseOpen(409, { error: 'taken', code: 'harness_agent_name_taken' })
    renderApp('/code?harness=codex')
    await start('start')
    expect(await screen.findByTestId('open-session-error')).toHaveTextContent(
      chatCopy.openSession.nameTaken('codex', 'Codex'),
    )
  })

  it('sessions not set up (503): the words, and Start holds', async () => {
    refuseOpen(503, { error: 'not set up', code: 'harness_not_ready' })
    const rec = recordRequestBodies()
    renderApp('/code?harness=codex')
    await start('start')
    expect(await screen.findByTestId('open-session-error')).toHaveTextContent(
      chatCopy.openSession.notReady,
    )
    expect(startButton()).toHaveAttribute('aria-disabled', 'true')
    await userEvent.click(startButton())
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/)).toHaveLength(1)
    rec.stop()
  })

  it('sessions turned off (403) say so', async () => {
    refuseOpen(403, { error: 'off', code: 'harness_sessions_disabled' })
    renderApp('/code?harness=codex')
    await start('start')
    expect(await screen.findByTestId('open-session-error')).toHaveTextContent(
      chatCopy.openSession.disabled,
    )
  })

  it('a failure that may pass offers Retry, which opens the session', async () => {
    refuseOpen(500, { error: 'internal error', code: 'internal' })
    const { router } = renderApp('/code?harness=codex')
    await start('try me')
    const note = await screen.findByTestId('open-session-error')
    expect(note).toHaveTextContent(chatCopy.openSession.failed)
    await userEvent.click(within(note).getByRole('button', { name: copy.retry }))
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    expect(codingSessionsMockState().sessions).toHaveLength(1)
  })
})

describe('the mode', () => {
  it('before a first session offers the modes, Ask by default, Auto held back, and sends one only once picked', async () => {
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    const group = await screen.findByRole('radiogroup', { name: copy.start.mode })
    expect(
      within(group)
        .getAllByRole('radio')
        .map((r) => r.closest('label')?.textContent),
    ).toEqual(['Plan', 'Ask', 'Auto-edit', 'Auto'])
    expect(within(group).getByRole('radio', { name: 'Ask' })).toBeChecked()
    // The server refuses Auto on a first session every time (no cap set yet), so it isn't offered; the hint says why.
    expect(within(group).getByRole('radio', { name: 'Auto' })).toBeDisabled()
    expect(group).toHaveAccessibleDescription(expect.stringContaining(copy.start.modeHint))
    // Never asked of an agent that doesn't exist yet.
    expect(rec.requests.some((r) => r.url.pathname.startsWith('/api/harness-agents/'))).toBe(false)
    await userEvent.click(within(group).getByRole('radio', { name: 'Plan' }))
    await start('Plan the date helper’s time zone tests')
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([
      { harness: 'codex', mode: 'plan' },
    ])
    expect(codingSessionsMockState().sessions[0]?.desired_mode).toBe('plan')
    rec.stop()
  })

  it('a mode the server refuses is shown under the pick; another pick opens the session', async () => {
    // An agent whose settings allow less than a new one's (refused as the server words it).
    let refused = false
    server.use(
      http.post('/api/sessions', async ({ request }) => {
        const body = (await request.clone().json()) as { mode?: string }
        if (body.mode !== 'auto_edit' || refused) return undefined
        refused = true
        return HttpResponse.json(
          { error: 'that mode is above what this agent allows', code: 'mode_above_ceiling' },
          { status: 403 },
        )
      }),
    )
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    const group = await screen.findByRole('radiogroup', { name: copy.start.mode })
    await userEvent.click(within(group).getByRole('radio', { name: 'Auto-edit' }))
    await start('Fix everything')
    expect(await screen.findByTestId('mode-problem')).toHaveTextContent(
      chatCopy.openSession.modeAboveCeiling,
    )
    expect(group).toHaveAccessibleDescription(
      new RegExp(`^${chatCopy.openSession.modeAboveCeiling}`),
    )
    expect(screen.queryByTestId('open-session-error')).toBeNull()
    expect(codingSessionsMockState().sessions).toEqual([])
    expect(message()).toHaveValue('Fix everything')
    await userEvent.click(within(group).getByRole('radio', { name: 'Ask' }))
    expect(screen.queryByTestId('mode-problem')).toBeNull()
    await userEvent.click(startButton())
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([
      { harness: 'codex', mode: 'auto_edit' },
      { harness: 'codex', mode: 'ask' },
    ])
    rec.stop()
  })

  it('with the person’s harness agent there, is Chat’s picker over the modes that agent offers', async () => {
    configureMocks({ chatVariants: ['coding-session'] })
    // The seed (the Codex session and its harness agent) is made on the first read.
    await fetch(url('/api/sessions'))
    const [seeded] = codingSessionsMockState().sessions
    const rec = recordRequestBodies()
    const { router } = renderApp('/code?harness=codex')
    const trigger = await screen.findByRole('button', { name: 'Session mode: Ask (default)' })
    expect(screen.queryByRole('radiogroup', { name: copy.start.mode })).toBeNull()
    await userEvent.click(trigger)
    await userEvent.click(await screen.findByTestId('mode-row-plan'))
    expect(await screen.findByRole('button', { name: 'Session mode: Plan' })).toBeInTheDocument()
    await start('Plan it first')
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/code\/5eed0022-/))
    expect(router.state.location.pathname).not.toBe(`/code/${SEEDED_CODING_SESSION}`)
    await rec.flush()
    expect(
      rec.requests.some((r) => r.url.pathname === `/api/harness-agents/${seeded!.agent_id}/modes`),
    ).toBe(true)
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([
      { harness: 'codex', mode: 'plan' },
    ])
    rec.stop()
  })

  it('another harness forgets the pick', async () => {
    const rec = recordRequestBodies()
    renderApp('/code?harness=codex')
    const group = await screen.findByRole('radiogroup', { name: copy.start.mode })
    await userEvent.click(within(group).getByRole('radio', { name: 'Plan' }))
    await userEvent.click(screen.getByRole('radio', { name: 'OpenCode' }))
    await waitFor(() =>
      expect(
        within(screen.getByRole('radiogroup', { name: copy.start.mode })).getByRole('radio', {
          name: 'Ask',
        }),
      ).toBeChecked(),
    )
    await start('hello')
    await waitFor(() => expect(codingSessionsMockState().sessions).toHaveLength(1))
    await rec.flush()
    expect(posts(rec, /^\/api\/sessions$/).map((r) => r.body)).toEqual([{ harness: 'opencode' }])
    rec.stop()
  })
})

describe('your sessions', () => {
  it('lists the seeded session with its harness, repository, state and last activity', async () => {
    configureMocks({ chatVariants: ['coding-session'] })
    renderApp('/code')
    const [row] = await screen.findAllByTestId('code-session')
    expect(within(row!).getByRole('link', { name: SEEDED_CODING_TURN.user })).toHaveAttribute(
      'href',
      `/code/${SEEDED_CODING_SESSION}`,
    )
    expect(row).toHaveTextContent('Codex')
    expect(row).toHaveTextContent('nasiko-labs/date-utils')
    expect(within(row!).getByTestId('session-state')).toHaveTextContent(
      chatCopy.sessionState.parked,
    )
    expect(row).toHaveTextContent(/hours? ago/)
    expect(screen.getByTestId('session-count')).toHaveTextContent('1 session')
  })

  it('counts the running ones', async () => {
    configureMocks({ chatVariants: ['coding-session'] })
    // The seed is made on the first read; then a second session opens and the seeded one wakes.
    await fetch(url('/api/sessions'))
    await fetch(url('/api/sessions'), {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ harness: 'opencode', repo: 'https://github.com/acme/web' }),
    })
    codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'running')
    renderApp('/code')
    expect(await screen.findByTestId('session-count')).toHaveTextContent('2 sessions · 1 running')
    const rows = screen.getAllByTestId('code-session')
    // Newest activity first: the one just opened (no turn yet: its opening sorts it), then the seeded one.
    expect(rows[0]).toHaveTextContent(copy.untitled)
    expect(rows[0]).toHaveTextContent('OpenCode')
    expect(rows[0]).toHaveTextContent('acme/web')
    expect(within(rows[1]!).getByTestId('session-state')).toHaveTextContent(
      chatCopy.sessionState.running,
    )
  })

  it('says none yet when there are none', async () => {
    renderApp('/code')
    expect(await screen.findByTestId('sessions-empty')).toHaveTextContent(copy.list.empty)
  })

  it('loads more while the server has more', async () => {
    const page = (n: number, more: boolean) => ({
      data: [
        {
          session_id: `5eed0022-0000-4000-8000-00000000010${n}`,
          harness: 'codex',
          agent_id: 'a',
          runtime_state: 'parked',
          sandbox_ref: null,
          last_turn_at: null,
          suspended_at: null,
          workspace_repo: null,
          desired_mode: null,
          running_turn_id: null,
          title: `Session ${n}`,
        },
      ],
      has_more: more,
      next_cursor: more ? 'next' : null,
      prev_cursor: null,
    })
    server.use(
      http.get('/api/sessions', ({ request }) =>
        HttpResponse.json(
          new URL(request.url).searchParams.get('cursor') === 'next'
            ? page(2, false)
            : page(1, true),
        ),
      ),
    )
    renderApp('/code')
    expect(await screen.findByRole('link', { name: 'Session 1' })).toBeInTheDocument()
    expect(screen.getByTestId('session-count')).toHaveTextContent('1+ sessions')
    expect(screen.getByText(copy.list.noRepo)).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: copy.list.loadMore }))
    expect(await screen.findByRole('link', { name: 'Session 2' })).toBeInTheDocument()
    expect(screen.queryByRole('button', { name: copy.list.loadMore })).toBeNull()
  })
})
