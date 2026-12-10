/**
 * The New chat picker against the mock server: it reads the modes a new session on the agent would offer, keeps the
 * pick locally (nothing is written until the first message creates the session), and steps out when the read fails.
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { useState } from 'react'
import { describe, expect, it } from 'vitest'
import { trackQueryClient } from '@nasiko/testing/queryClients'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { Announcer } from '@nasiko/ui/composites/announcer'
import { copy } from './copy'
import { NewSessionModePicker } from './NewSessionModePicker'

const AGENT = '5eed0022-0000-4000-8000-000000000001'

function Host({ onPick }: { onPick?: (mode: string) => void }) {
  const [picked, setPicked] = useState<string | null>(null)
  return (
    <NewSessionModePicker
      agentId={AGENT}
      picked={picked}
      onPick={(mode) => {
        setPicked(mode)
        onPick?.(mode)
      }}
    />
  )
}

function renderPicker(onPick?: (mode: string) => void) {
  const qc = trackQueryClient(new QueryClient({ defaultOptions: { queries: { retry: false } } }))
  render(
    <QueryClientProvider client={qc}>
      <Announcer testId="live">
        <Host onPick={onPick} />
      </Announcer>
    </QueryClientProvider>,
  )
  return userEvent.setup()
}

const trigger = (name: string) => screen.findByRole('button', { name: `Session mode: ${name}` })

describe('the session-mode picker on a new chat', () => {
  it("shows the harness's default, then the pick, without writing anything", async () => {
    const recorded = recordRequestBodies()
    const picks: string[] = []
    try {
      const user = renderPicker((mode) => picks.push(mode))
      await user.click(await trigger('Manual'))
      expect(await screen.findByTestId('mode-row-agent:default')).toHaveAttribute(
        'aria-checked',
        'true',
      )
      // With no cap set and approvals off, the agent allows its loosest mode, as on an open session.
      expect(await screen.findByTestId('mode-row-agent:bypassPermissions')).not.toHaveAttribute(
        'aria-disabled',
        'true',
      )
      await user.click(await screen.findByTestId('mode-row-agent:plan'))

      expect(await trigger('Plan')).toBeInTheDocument()
      expect(picks).toEqual(['agent:plan'])
      await recorded.flush()
      expect(recorded.requests.map((r) => `${r.method} ${r.url.pathname}`)).toEqual([
        `GET /api/harness-agents/${AGENT}/modes`,
      ])
      await waitFor(() => expect(screen.getByTestId('live')).toHaveTextContent(copy.picked('Plan')))
    } finally {
      recorded.stop()
    }
  })

  it('draws nothing when the server has no such read', async () => {
    server.use(
      http.get('/api/harness-agents/:id/modes', () => new HttpResponse(null, { status: 404 })),
    )
    renderPicker()
    await waitFor(() => expect(screen.queryByText(copy.loading)).not.toBeInTheDocument())
    expect(screen.queryByTestId('mode-trigger')).not.toBeInTheDocument()
  })
})
