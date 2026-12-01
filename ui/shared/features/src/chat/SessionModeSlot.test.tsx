/**
 * The session-mode picker in a chat's composer: shown for a conversation with a platform harness agent, hidden for
 * every other chat (which has no modes, so it must not even ask the server), and heard through the chat's own live
 * region. The real picker runs against the mock server (`shared/mocks/src/sessionModes.ts`).
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { SESSION_MODE_IDS } from '@nasiko/mocks/sessionModes'
import { trackQueryClient } from '@nasiko/testing/queryClients'
import { server } from '@nasiko/testing/setup'
import type { Agent } from '@nasiko/features/agents/types'
import { announce } from './announce'
import { SessionModeSlot } from './components/SessionModeSlot'
import { StatusAnnouncer } from './components/StatusAnnouncer'

// The generated `Agent` type predates `workload_kind`, which the server sends on every agent.
const harnessAgent = {
  id: 'a1',
  name: 'harness-claude-code',
  workload_kind: 'harness',
} as unknown as Agent
const ordinaryAgent = { id: 'a2', name: 'weather', workload_kind: 'agent' } as unknown as Agent
const withoutKind = { id: 'a3', name: 'older-server' } as unknown as Agent

function renderSlot(agent: Agent | undefined, sessionId: string) {
  const client = trackQueryClient(
    new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } }),
  )
  return render(
    <QueryClientProvider client={client}>
      <SessionModeSlot agent={agent} sessionId={sessionId} />
      <StatusAnnouncer live={undefined} agentName="ops" />
    </QueryClientProvider>,
  )
}

/** The paths the page asks the server for while `run` runs. */
async function requestedPaths(run: () => Promise<void> | void): Promise<string[]> {
  const paths: string[] = []
  const onStart = ({ request }: { request: Request }) => {
    paths.push(new URL(request.url).pathname)
  }
  server.events.on('request:start', onStart)
  try {
    await run()
  } finally {
    server.events.removeListener('request:start', onStart)
  }
  return paths
}

afterEach(() => act(() => announce('')))

describe('the mode picker in a chat with a harness agent', () => {
  it('shows the session’s mode, here the default for a session that never picked one', async () => {
    renderSlot(harnessAgent, SESSION_MODE_IDS.fresh)
    expect(
      await screen.findByRole('button', { name: 'Session mode: Ask (default)' }),
    ).toBeInTheDocument()
  })

  it('shows the mode a session already picked', async () => {
    renderSlot(harnessAgent, SESSION_MODE_IDS.planned)
    expect(await screen.findByRole('button', { name: 'Session mode: Plan' })).toBeInTheDocument()
  })

  it('says a pick through the chat’s live region, not a second one', async () => {
    renderSlot(harnessAgent, SESSION_MODE_IDS.fresh)
    const user = userEvent.setup()
    await user.click(await screen.findByRole('button', { name: 'Session mode: Ask (default)' }))
    await user.click(await screen.findByTestId('mode-row-plan'))
    await waitFor(() => expect(screen.getByRole('status')).toHaveTextContent(/plan/i))
    expect(screen.getAllByRole('status')).toHaveLength(1)
  })
})

describe('every other chat', () => {
  it('has no picker and asks the server nothing about modes', async () => {
    const paths = await requestedPaths(async () => {
      const { container } = renderSlot(ordinaryAgent, SESSION_MODE_IDS.fresh)
      // Let any query the slot might wrongly start go out before looking.
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 50))
      })
      expect(screen.queryByRole('button', { name: /^Session mode/ })).not.toBeInTheDocument()
      expect(container.querySelector('[data-slot="skeleton"]')).toBeNull()
    })
    expect(paths.filter((path) => path.includes('/modes'))).toEqual([])
  })

  it('treats an agent with no kind (an older server) as an ordinary one', async () => {
    const paths = await requestedPaths(async () => {
      renderSlot(withoutKind, SESSION_MODE_IDS.fresh)
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 50))
      })
    })
    expect(screen.queryByRole('button', { name: /^Session mode/ })).not.toBeInTheDocument()
    expect(paths.filter((path) => path.includes('/modes'))).toEqual([])
  })

  it('has none while the chat’s agent is not known yet', async () => {
    const paths = await requestedPaths(async () => {
      renderSlot(undefined, SESSION_MODE_IDS.fresh)
      await act(async () => {
        await new Promise((resolve) => setTimeout(resolve, 50))
      })
    })
    expect(screen.queryByRole('button', { name: /^Session mode/ })).not.toBeInTheDocument()
    expect(paths.filter((path) => path.includes('/modes'))).toEqual([])
  })
})
