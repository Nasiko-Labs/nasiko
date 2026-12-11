/**
 * The connected picker against the mock server (`shared/mocks/src/sessionModes.ts`, the server's rules ported): what it
 * reads, what it sends (`agent:<id>`), what it shows while a pick is saved, and what it does when the server refuses or
 * has no modes.
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { render, screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { describe, expect, it } from 'vitest'
import { SESSION_MODE_IDS, sessionModesMockState } from '@nasiko/mocks/sessionModes'
import { trackQueryClient } from '@nasiko/testing/queryClients'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { Announcer } from '@nasiko/ui/composites/announcer'
import { Toaster } from '@nasiko/ui/primitives/sonner'
import { copy } from './copy'
import { sessionModeKeys } from './api'
import { useNextTurnNote } from './nextTurn'
import { SessionModePicker } from './SessionModePicker'

/** The note as the page shows it, under the composer. */
function NextTurnNote({ sessionId, runningMode }: { sessionId: string; runningMode?: string }) {
  const note = useNextTurnNote(sessionId, runningMode, true)
  return note ? <p data-testid="mode-next-turn">{note}</p> : null
}

function renderPicker(sessionId: string, runningMode?: string) {
  const qc = trackQueryClient(
    new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } }),
  )
  render(
    <QueryClientProvider client={qc}>
      <Announcer testId="live">
        <SessionModePicker sessionId={sessionId} />
        <NextTurnNote sessionId={sessionId} runningMode={runningMode} />
      </Announcer>
      <Toaster />
    </QueryClientProvider>,
  )
  return { qc, user: userEvent.setup() }
}

const trigger = (name: string) => screen.findByRole('button', { name: `Session mode: ${name}` })
const row = (value: string) => screen.findByTestId(`mode-row-${value}`)
const stored = (id: string) => sessionModesMockState().find((s) => s.id === id)!

describe('a pick made while a turn runs', () => {
  it('says it applies from the next message, and the turn keeps its mode', async () => {
    const { user } = renderPicker(SESSION_MODE_IDS.fresh, 'ask')
    await user.click(await trigger('Manual'))
    expect(screen.queryByTestId('mode-next-turn')).toBeNull()
    await user.click(await row('agent:plan'))

    expect(await trigger('Plan')).toBeInTheDocument()
    expect(await screen.findByTestId('mode-next-turn')).toHaveTextContent(
      copy.nextTurn('Plan', 'Manual'),
    )
  })
})

describe('a session that never picked a mode', () => {
  it("shows its harness's default, saves a pick as `agent:<id>` for the next turn and shows it", async () => {
    const recorded = recordRequestBodies()
    try {
      const { user } = renderPicker(SESSION_MODE_IDS.fresh)
      await user.click(await trigger('Manual'))
      const accept = await row('agent:acceptEdits')
      expect(within(accept).getByText('Automatically accept all file edits')).toBeInTheDocument()
      expect(within(accept).getByText(copy.countsAs('Auto-edit'))).toBeInTheDocument()
      await user.click(accept)

      expect(await trigger('Accept edits')).toBeInTheDocument()
      await recorded.flush()
      const put = recorded.requests.find((r) => r.method === 'PUT')!
      expect(put.url.pathname).toBe(`/api/sessions/${SESSION_MODE_IDS.fresh}/mode`)
      expect(put.body).toEqual({ mode: 'agent:acceptEdits' })
      expect(stored(SESSION_MODE_IDS.fresh).desired).toBe('agent:acceptEdits')
      // One live region, the page's: the confirmation goes through it.
      await waitFor(() =>
        expect(screen.getByTestId('live')).toHaveTextContent(copy.picked('Accept edits')),
      )
    } finally {
      recorded.stop()
    }
  })

  it('shows the pick while it saves, and puts the old one back when the server refuses it', async () => {
    let release!: () => void
    const gate = new Promise<void>((resolve) => (release = resolve))
    server.use(
      http.put('/api/sessions/:id/mode', async () => {
        await gate
        return HttpResponse.json(
          { error: 'that mode is above what this agent allows', code: 'mode_above_ceiling' },
          { status: 403 },
        )
      }),
    )
    const { user } = renderPicker(SESSION_MODE_IDS.fresh)
    await user.click(await trigger('Manual'))
    await user.click(await row('agent:plan'))

    const saving = await trigger('Plan')
    expect(saving).toHaveAttribute('aria-busy', 'true')
    release()

    expect(
      await screen.findByText("Couldn't change the mode. This agent does not allow that mode."),
    ).toBeInTheDocument()
    expect(await trigger('Manual')).toHaveAttribute('aria-busy', 'false')
    expect(stored(SESSION_MODE_IDS.fresh).desired).toBeNull()
  })
})

describe('a session whose agent is capped', () => {
  it('explains the pick it holds down, and will not offer what the cap forbids', async () => {
    const { user } = renderPicker(SESSION_MODE_IDS.capped)
    // OpenCode, picked build before the cap came down to Ask: plan is what runs.
    await user.click(await trigger('plan'))
    expect(
      await screen.findByText('this agent allows at most ask, so build runs as plan'),
    ).toBeInTheDocument()
    for (const id of ['auto-edit', 'build']) {
      const disabled = await row(`agent:${id}`)
      expect(disabled).toHaveAttribute('aria-disabled', 'true')
      expect(within(disabled).getByText('Above what this agent allows')).toBeInTheDocument()
    }
    expect(await row('agent:plan')).toHaveAttribute('aria-checked', 'true')
  })
})

describe('a Codex session', () => {
  it("lists Codex's own modes, every one pickable, and sends one as `agent:<id>`", async () => {
    const recorded = recordRequestBodies()
    try {
      const { user } = renderPicker(SESSION_MODE_IDS.codex)
      await user.click(await trigger('Workspace access'))
      const rows = await screen.findAllByRole('menuitemradio')
      expect(rows.map((r) => r.dataset.testid)).toEqual([
        'mode-row-agent:read-only',
        'mode-row-agent:workspace-write',
        'mode-row-agent:agent-full-access',
      ])
      for (const r of rows) expect(r).not.toHaveAttribute('aria-disabled', 'true')
      await user.click(await row('agent:agent-full-access'))
      await recorded.flush()
      expect(recorded.requests.find((r) => r.method === 'PUT')!.body).toEqual({
        mode: 'agent:agent-full-access',
      })
      expect(stored(SESSION_MODE_IDS.codex).desired).toBe('agent:agent-full-access')
    } finally {
      recorded.stop()
    }
  })
})

describe('when the server cannot say', () => {
  it('waits with a labelled placeholder, then shows nothing for a session it has no modes for', async () => {
    const { qc } = renderPicker('5eed0021-0000-4000-8000-0000000000ff')
    expect(screen.getByText(copy.loading)).toBeInTheDocument()
    await waitFor(() =>
      expect(
        qc.getQueryState(sessionModeKeys.modes('5eed0021-0000-4000-8000-0000000000ff'))?.status,
      ).toBe('error'),
    )
    expect(screen.queryByTestId('mode-trigger')).toBeNull()
    expect(screen.queryByText(copy.loadFailed)).toBeNull()
  })

  it('shows nothing for a harness without modes of its own, or a server older than them', async () => {
    server.use(
      http.get('/api/sessions/:id/modes', () =>
        HttpResponse.json({
          data: { desired: null, effective: 'auto', ceiling: 'auto', warnings: [] },
        }),
      ),
    )
    const { qc } = renderPicker(SESSION_MODE_IDS.fresh)
    await waitFor(() =>
      expect(qc.getQueryState(sessionModeKeys.modes(SESSION_MODE_IDS.fresh))?.status).toBe(
        'success',
      ),
    )
    expect(screen.queryByTestId('mode-trigger')).toBeNull()
  })

  it('offers a retry when the read failed, and shows the picker once it works', async () => {
    server.use(
      http.get(
        '/api/sessions/:id/modes',
        () =>
          HttpResponse.json({ error: 'internal error', code: 'internal_error' }, { status: 500 }),
        { once: true },
      ),
    )
    const { user } = renderPicker(SESSION_MODE_IDS.fresh)
    expect(await screen.findByText(copy.loadFailed)).toBeInTheDocument()
    await user.click(screen.getByRole('button', { name: copy.retry }))
    expect(await trigger('Manual')).toBeInTheDocument()
    expect(screen.queryByText(copy.loadFailed)).toBeNull()
  })
})
