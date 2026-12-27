/**
 * A coding session's actions, wherever they are offered: the ⋯ menu on a "Your sessions" row and on a workspace rail
 * row, and the workspace header's menu. Suspend (only while the sandbox runs: 204 asleep, 202 already going to sleep,
 * 409 a turn runs, 502 the provider failed, 404 gone), Rename (the chat's own `PUT`) and Delete
 * (`DELETE /api/sessions/{id}` behind a confirm: 204, 409 a turn runs, 404 gone; the open session's lands on `/code`).
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { copy as chatCopy } from '@nasiko/features/chat/copy'
import { clearDrafts } from '@nasiko/features/chat/drafts'
import { clearChatRegistry } from '@nasiko/features/chat/registry'
import {
  codingSessionsMockState,
  SEEDED_CODING_SESSION,
  SEEDED_CODING_TURN,
} from '@nasiko/mocks/codingSessions'
import { configureMocks } from '@nasiko/mocks/handlers'
import { setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { copy } from './copy'

setupPinnedSeed()

afterEach(() => {
  server.events.removeAllListeners()
  clearChatRegistry()
  clearDrafts()
})

const url = (p: string) => new URL(p, globalThis.location.origin).toString()
const words = chatCopy.sessionActions
const TITLE = SEEDED_CODING_TURN.user
const SESSION_PATH = `/api/sessions/${SEEDED_CODING_SESSION}`

/** The seeded Codex session (`?mock=coding-session`), read once so it exists, in `state` when given. */
async function seeded(state?: string) {
  configureMocks({ chatVariants: ['coding-session'] })
  await fetch(url('/api/sessions'))
  if (state) codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, state)
}

/** The seeded session's row in "Your sessions", once listed. */
const listRow = async () => {
  const [row] = await screen.findAllByTestId('code-session')
  return row!
}

/** Opens a ⋯ menu (`scope`'s, for the seeded session) and picks `item`. */
async function pick(scope: HTMLElement, item: string) {
  await userEvent.click(within(scope).getByRole('button', { name: copy.actions.menu(TITLE) }))
  await userEvent.click(await screen.findByRole('menuitem', { name: item }))
}

/** The items a ⋯ menu offers. */
async function items(scope: HTMLElement) {
  await userEvent.click(within(scope).getByRole('button', { name: copy.actions.menu(TITLE) }))
  const menu = await screen.findByRole('menu')
  const names = within(menu)
    .getAllByRole('menuitem')
    .map((i) => i.textContent)
  await userEvent.keyboard('{Escape}')
  return names
}

/** The page's one live region says `text`. */
const said = (text: string) =>
  waitFor(() =>
    expect(screen.getAllByRole('status').some((s) => s.textContent?.includes(text))).toBe(true),
  )

const confirmDelete = async () => {
  const dialog = await screen.findByRole('alertdialog', { name: words.deleteTitle })
  expect(within(dialog).getByTestId('delete-session-body')).toHaveTextContent(words.deleteBody)
  await userEvent.click(within(dialog).getByRole('button', { name: copy.actions.delete }))
  return dialog
}

describe('"Your sessions": Suspend', () => {
  it('is offered only while the sandbox runs', async () => {
    await seeded()
    renderApp('/code')
    expect(await items(await listRow())).toEqual([copy.actions.rename, copy.actions.delete])
  })

  it('puts a running session to sleep (204): the row reads Sleeping and the page says so', async () => {
    await seeded('running')
    const rec = recordRequestBodies()
    renderApp('/code')
    const row = await listRow()
    expect(await items(row)).toEqual([words.suspend, copy.actions.rename, copy.actions.delete])
    await pick(row, words.suspend)
    await waitFor(() =>
      expect(within(row).getByTestId('session-state')).toHaveTextContent(
        chatCopy.sessionState.parked,
      ),
    )
    await said(words.suspended)
    expect(within(row).queryByTestId('session-action-note')).toBeNull()
    await rec.flush()
    expect(
      rec.requests.filter((r) => r.method === 'POST' && r.url.pathname.endsWith('/suspend')),
    ).toHaveLength(1)
    rec.stop()
  })

  it('202 while it is already going to sleep says so on the row', async () => {
    await seeded('running')
    renderApp('/code')
    const row = await listRow()
    codingSessionsMockState().setRuntimeState(SEEDED_CODING_SESSION, 'stopping')
    await pick(row, words.suspend)
    expect(await within(row).findByTestId('session-action-note')).toHaveTextContent(
      words.alreadySuspending,
    )
  })

  it('409 while a turn runs says to stop it or wait', async () => {
    await seeded('running')
    renderApp('/code')
    const row = await listRow()
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, 'task-1')
    await pick(row, words.suspend)
    expect(await within(row).findByTestId('session-action-note')).toHaveTextContent(
      words.suspendBusy,
    )
    await said(words.suspendBusy)
  })

  it('502 from the sandbox provider says to try again', async () => {
    await seeded('running')
    server.use(
      http.post(
        `${SESSION_PATH}/suspend`,
        () =>
          HttpResponse.json(
            { error: 'sandbox provider failed', code: 'sandbox_error' },
            { status: 502 },
          ),
        { once: true },
      ),
    )
    renderApp('/code')
    const row = await listRow()
    await pick(row, words.suspend)
    expect(await within(row).findByTestId('session-action-note')).toHaveTextContent(
      words.suspendFailed,
    )
  })

  it('404 (deleted elsewhere) drops the row', async () => {
    await seeded('running')
    renderApp('/code')
    const row = await listRow()
    await fetch(url(SESSION_PATH), { method: 'DELETE' })
    await pick(row, words.suspend)
    // The last session gone, the list goes with it: only the launcher.
    await waitFor(() => expect(screen.queryByTestId('code-session')).toBeNull())
    expect(screen.getByRole('textbox', { name: /^Task for / })).toHaveFocus()
    await said(words.gone)
  })
})

describe('"Your sessions": Rename', () => {
  it("renames the session's chat, and the row follows", async () => {
    await seeded()
    const rec = recordRequestBodies()
    renderApp('/code')
    await pick(await listRow(), copy.actions.rename)
    const dialog = await screen.findByRole('dialog', { name: copy.actions.renameTitle })
    const field = within(dialog).getByRole('textbox', { name: copy.actions.titleLabel })
    expect(field).toHaveValue(TITLE)
    await userEvent.clear(field)
    await userEvent.type(field, 'Time zone tests{Enter}')
    expect(await screen.findByRole('link', { name: 'Time zone tests' })).toHaveAttribute(
      'href',
      `/code/${SEEDED_CODING_SESSION}`,
    )
    expect(screen.queryByRole('dialog')).toBeNull()
    await rec.flush()
    const put = rec.requests.find((r) => r.method === 'PUT')!
    expect(put.url.pathname).toBe(`/api/chat/sessions/${SEEDED_CODING_SESSION}`)
    expect(put.body).toEqual({ title: 'Time zone tests' })
    rec.stop()
  })

  it('an empty title is refused in the dialog', async () => {
    await seeded()
    renderApp('/code')
    await pick(await listRow(), copy.actions.rename)
    const dialog = await screen.findByRole('dialog', { name: copy.actions.renameTitle })
    const field = within(dialog).getByRole('textbox', { name: copy.actions.titleLabel })
    await userEvent.clear(field)
    await userEvent.click(within(dialog).getByRole('button', { name: copy.actions.save }))
    expect(field).toHaveAccessibleDescription(copy.actions.titleEmpty)
    expect(field).toHaveAttribute('aria-invalid', 'true')
  })
})

describe('"Your sessions": Delete', () => {
  it('deletes behind a confirm (204): DELETE /api/sessions/{id}, and the row goes', async () => {
    await seeded()
    const rec = recordRequestBodies()
    renderApp('/code')
    await pick(await listRow(), copy.actions.delete)
    await confirmDelete()
    // The last session gone, the list goes with it: only the launcher.
    await waitFor(() => expect(screen.queryByTestId('code-session')).toBeNull())
    expect(screen.getByRole('textbox', { name: /^Task for / })).toHaveFocus()
    await said(words.deleted)
    expect(codingSessionsMockState().sessions).toEqual([])
    await rec.flush()
    expect(rec.requests.filter((r) => r.method === 'DELETE').map((r) => r.url.pathname)).toEqual([
      SESSION_PATH,
    ])
    rec.stop()
  })

  it('409 while a turn runs keeps the dialog open and says to stop it first', async () => {
    await seeded('running')
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, 'task-1')
    renderApp('/code')
    await pick(await listRow(), copy.actions.delete)
    const dialog = await confirmDelete()
    await waitFor(() =>
      expect(within(dialog).getByTestId('delete-session-body')).toHaveTextContent(words.deleteBusy),
    )
    expect(screen.getAllByTestId('code-session')).toHaveLength(1)
  })

  it('404 (deleted elsewhere) drops the row', async () => {
    await seeded()
    renderApp('/code')
    const row = await listRow()
    await fetch(url(SESSION_PATH), { method: 'DELETE' })
    await pick(row, copy.actions.delete)
    await confirmDelete()
    // The last session gone, the list goes with it: only the launcher.
    await waitFor(() => expect(screen.queryByTestId('code-session')).toBeNull())
    expect(screen.getByRole('textbox', { name: /^Task for / })).toHaveFocus()
    await said(words.gone)
  })
})

describe('the workspace', () => {
  it("a rail row's Delete of the open session lands on /code", async () => {
    await seeded()
    const { router } = renderApp(`/code/${SEEDED_CODING_SESSION}`)
    const rail = await screen.findByRole('navigation', { name: copy.rail.label })
    await within(rail).findByTestId('code-rail-row')
    await pick(rail, copy.actions.delete)
    await confirmDelete()
    await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
    // The last session gone, the list goes with it: only the launcher.
    expect(await screen.findByRole('textbox', { name: /^Task for / })).toBeInTheDocument()
    expect(screen.queryByTestId('code-session')).toBeNull()
  })

  it("the header's menu offers Suspend while the session runs, and it puts it to sleep", async () => {
    await seeded('running')
    renderApp(`/code/${SEEDED_CODING_SESSION}`)
    await screen.findByText(/three cases: UTC/)
    await waitFor(() =>
      expect(screen.getByTestId('session-state')).toHaveTextContent(chatCopy.sessionState.running),
    )
    await userEvent.click(screen.getByRole('button', { name: chatCopy.moreChatActions }))
    await userEvent.click(await screen.findByRole('menuitem', { name: words.suspend }))
    await waitFor(() =>
      expect(screen.getByTestId('session-state')).toHaveTextContent(chatCopy.sessionState.parked),
    )
    expect(await screen.findByTestId('session-sleeping')).toBeInTheDocument()
  })

  it("the header's menu has no Suspend while the session sleeps", async () => {
    await seeded()
    renderApp(`/code/${SEEDED_CODING_SESSION}`)
    await screen.findByText(/three cases: UTC/)
    await userEvent.click(screen.getByRole('button', { name: chatCopy.moreChatActions }))
    await screen.findByRole('menuitem', { name: chatCopy.rename })
    expect(screen.queryByRole('menuitem', { name: words.suspend })).toBeNull()
  })

  it("the header's Suspend button shows only while the session runs, and suspends it", async () => {
    await seeded('running')
    renderApp(`/code/${SEEDED_CODING_SESSION}`)
    const button = await screen.findByRole('button', { name: words.suspend })
    await userEvent.click(button)
    await waitFor(() =>
      expect(screen.getByTestId('session-state')).toHaveTextContent(chatCopy.sessionState.parked),
    )
    expect(screen.queryByRole('button', { name: words.suspend })).toBeNull()
  })

  it("the header's menu leaves Suspend to the bar's button when that shows, and draws no empty row", async () => {
    await seeded('running')
    renderApp(`/code/${SEEDED_CODING_SESSION}`)
    await screen.findByText(/three cases: UTC/)
    // jsdom lays nothing out: a box is what a bar wide enough for the button gives it.
    const button = await screen.findByRole('button', { name: words.suspend })
    button.getClientRects = () => [new DOMRect()] as unknown as DOMRectList
    await userEvent.click(screen.getByRole('button', { name: chatCopy.moreChatActions }))
    const menu = await screen.findByRole('menu')
    expect(within(menu).queryByRole('menuitem', { name: words.suspend })).toBeNull()
    // These replies report no usage, so there is no totals row to lead the menu.
    expect(menu.querySelector('[data-slot=dropdown-menu-label]')).toBeNull()
  })

  it("the header's Delete is the session's: refused while a turn runs, then done, landing on /code", async () => {
    await seeded()
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, 'task-1')
    const rec = recordRequestBodies()
    const { router } = renderApp(`/code/${SEEDED_CODING_SESSION}`)
    await screen.findByText(/three cases: UTC/)
    await userEvent.click(screen.getByRole('button', { name: chatCopy.moreChatActions }))
    await userEvent.click(await screen.findByRole('menuitem', { name: chatCopy.delete }))
    const dialog = await screen.findByRole('alertdialog', { name: words.deleteTitle })
    expect(dialog).toHaveTextContent(words.deleteBody)
    await userEvent.click(within(dialog).getByRole('button', { name: chatCopy.delete }))
    await waitFor(() => expect(dialog).toHaveTextContent(words.deleteBusy))
    // The turn ends; the second try deletes it.
    codingSessionsMockState().setRunningTurn(SEEDED_CODING_SESSION, null)
    await userEvent.click(within(dialog).getByRole('button', { name: chatCopy.delete }))
    await waitFor(() => expect(router.state.location.pathname).toBe('/code'))
    await rec.flush()
    expect(rec.requests.filter((r) => r.method === 'DELETE').map((r) => r.url.pathname)).toEqual([
      SESSION_PATH,
      SESSION_PATH,
    ])
    rec.stop()
  })
})
