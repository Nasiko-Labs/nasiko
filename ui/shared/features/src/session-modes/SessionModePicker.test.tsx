/**
 * The connected picker against the mock server (`shared/mocks/src/sessionModes.ts`, the server's rules ported): what it
 * reads, what it sends, what it shows while a pick is saved, and what it does when the server refuses or has no modes.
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
import { chooseByKeyboard, openAgentModes } from './testing'
import { SessionModePicker } from './SessionModePicker'

function renderPicker(sessionId: string) {
  const qc = trackQueryClient(
    new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } }),
  )
  render(
    <QueryClientProvider client={qc}>
      <Announcer testId="live">
        <SessionModePicker sessionId={sessionId} />
      </Announcer>
      <Toaster />
    </QueryClientProvider>,
  )
  return { qc, user: userEvent.setup() }
}

const trigger = (name: string) => screen.findByRole('button', { name: `Session mode: ${name}` })
const row = (value: string) => screen.findByTestId(`mode-row-${value}`)
const stored = (id: string) => sessionModesMockState().find((s) => s.id === id)!

describe('a session that never picked a mode', () => {
  it('shows its default, saves a pick for the next turn and shows it', async () => {
    const recorded = recordRequestBodies()
    try {
      const { user } = renderPicker(SESSION_MODE_IDS.fresh)
      await user.click(await trigger('Auto (default)'))
      await user.click(await row('plan'))

      expect(await trigger('Plan')).toBeInTheDocument()
      await recorded.flush()
      const put = recorded.requests.find((r) => r.method === 'PUT')!
      expect(put.url.pathname).toBe(`/api/sessions/${SESSION_MODE_IDS.fresh}/mode`)
      expect(put.body).toEqual({ mode: 'plan' })
      expect(stored(SESSION_MODE_IDS.fresh).desired).toBe('plan')
      // One live region, the page's: the confirmation goes through it.
      await waitFor(() => expect(screen.getByTestId('live')).toHaveTextContent(copy.picked('Plan')))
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
    await user.click(await trigger('Auto (default)'))
    await user.click(await row('plan'))

    const saving = await trigger('Plan')
    expect(saving).toHaveAttribute('aria-busy', 'true')
    release()

    expect(
      await screen.findByText("Couldn't change the mode. This agent does not allow that mode."),
    ).toBeInTheDocument()
    expect(await trigger('Auto (default)')).toHaveAttribute('aria-busy', 'false')
    expect(stored(SESSION_MODE_IDS.fresh).desired).toBeNull()
  })
})

describe('a session whose agent is capped', () => {
  it('explains the pick it holds down, and will not offer what the cap forbids', async () => {
    const { user } = renderPicker(SESSION_MODE_IDS.capped)
    // Picked auto before the cap came down: ask is what runs.
    await user.click(await trigger('Ask'))
    expect(
      await screen.findByText('this agent allows at most ask, so auto runs as ask'),
    ).toBeInTheDocument()
    for (const mode of ['auto_edit', 'auto']) {
      const disabled = await row(mode)
      expect(disabled).toHaveAttribute('aria-disabled', 'true')
      expect(within(disabled).getByText('Above what this agent allows')).toBeInTheDocument()
    }
  })
})

describe("the coding agent's own modes", () => {
  it('can be picked when the harness can always be put back, and show under the agent’s name', async () => {
    const { user } = renderPicker(SESSION_MODE_IDS.planned)
    await user.click(await trigger('Plan'))
    await openAgentModes(user)
    // Claude's `default` is what Ask and Auto-edit both map to: it counts as the more permissive, Auto-edit.
    const standard = await row('agent:default')
    expect(within(standard).getByText(copy.countsAs('Auto-edit'))).toBeInTheDocument()
    await chooseByKeyboard(user, standard)

    expect(await trigger('Default')).toBeInTheDocument()
    expect(stored(SESSION_MODE_IDS.planned).desired).toBe('agent:default')
  })

  it('are listed but not selectable on a harness that cannot be reset natively', async () => {
    const { user } = renderPicker(SESSION_MODE_IDS.codex)
    await user.click(await trigger('Auto (default)'))
    await openAgentModes(user)
    for (const id of ['read-only', 'auto', 'full-access']) {
      const displayOnly = await row(`agent:${id}`)
      expect(displayOnly).toHaveAttribute('aria-disabled', 'true')
      expect(within(displayOnly).getByText("Can't be picked here")).toBeInTheDocument()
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
    expect(await trigger('Auto (default)')).toBeInTheDocument()
    expect(screen.queryByText(copy.loadFailed)).toBeNull()
  })
})
