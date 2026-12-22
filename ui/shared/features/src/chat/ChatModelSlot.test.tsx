/**
 * The model and effort control under the chat box: what it draws for each answer of the server (nothing, a menu, the
 * agent's own model), what it sends when a pick is saved or when a new chat is created, and what it says
 * when the server refuses. It runs against the chat mock (`shared/mocks/src/chatStore.ts`), whose view a test sets with
 * `setChatModelOffer`, or replaces with `server.use` for an answer the mock never gives.
 */
import { QueryClient, QueryClientProvider } from '@tanstack/react-query'
import { act, render, screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { setChatModelOffer, type ChatModelOffer } from '@nasiko/mocks/chatStore'
import { trackQueryClient } from '@nasiko/testing/queryClients'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { renderApp } from '@nasiko/testing/renderApp'
import { Toaster } from '@nasiko/ui/primitives/sonner'
import { announce } from './announce'
import { modelKeys, type ChatModelView } from './api'
import { ChatModelSlot } from './components/ChatModelSlot'
import { StatusAnnouncer } from './components/StatusAnnouncer'
import { copy } from './copy'
import { clearDrafts } from './drafts'
import { clearChatRegistry } from './registry'

/** An ordinary chat, and a recorded coding-harness chat (the only kind the mock gives an effort). */
const PLAIN = '5eedc000-0000-4000-8000-00000000c001'
const CODING = '5eedc000-0000-4000-8000-00000000c004'

const GPT = { provider: 'openai', model: 'gpt-4o' }
const MINI = { provider: 'openai', model: 'gpt-4o-mini' }
const SONNET = { provider: 'anthropic', model: 'claude-sonnet-4-5' }
const MODELS = [GPT, MINI, SONNET]
const youPick = (): ChatModelOffer => ({ decided_by: 'you', models: MODELS, default: GPT })

function renderSlot(sessionId: string, props: { routed?: boolean } = {}) {
  const client = trackQueryClient(
    new QueryClient({ defaultOptions: { queries: { retry: false }, mutations: { retry: false } } }),
  )
  const view = render(
    <QueryClientProvider client={client}>
      <ChatModelSlot sessionId={sessionId} {...props} />
      <StatusAnnouncer live={undefined} agentName="ops" />
      <Toaster />
    </QueryClientProvider>,
  )
  return { client, user: userEvent.setup(), ...view }
}

const modelTrigger = () => screen.findByTestId('chat-model-trigger')
const effortTrigger = () => screen.findByTestId('chat-effort-trigger')
const putBodies = (recorded: ReturnType<typeof recordRequestBodies>) =>
  recorded.requests.filter((r) => r.method === 'PUT')

afterEach(() => {
  setChatModelOffer(null)
  clearChatRegistry()
  clearDrafts()
  act(() => announce(''))
})

describe('the model control of an open chat', () => {
  it('with nothing to pick and no efforts it renders nothing', async () => {
    const { client } = renderSlot(PLAIN)
    await waitFor(() =>
      expect(client.getQueryState(modelKeys.session(PLAIN))?.status).toBe('success'),
    )
    // The announcer and the toaster beside the slot always draw their own regions, so the slot's own output is
    // what is checked: no menu, no reason, no stale note.
    expect(screen.queryByRole('button')).not.toBeInTheDocument()
    expect(screen.queryByTestId('chat-model-reason')).not.toBeInTheDocument()
    expect(screen.queryByTestId('chat-model-unavailable')).not.toBeInTheDocument()
  })

  it('it lists the allowed models, marks the default, and saves a pick', async () => {
    setChatModelOffer(() => youPick())
    const recorded = recordRequestBodies()
    try {
      const { user } = renderSlot(PLAIN)
      const trigger = await modelTrigger()
      expect(trigger).toHaveTextContent('gpt-4o')
      expect(trigger).toHaveTextContent(copy.defaultMark)

      await user.click(trigger)
      expect(await screen.findByTestId('chat-model-row-gpt-4o')).toHaveTextContent(copy.defaultMark)
      expect(screen.getByTestId('chat-model-row-gpt-4o-mini')).not.toHaveTextContent(
        copy.defaultMark,
      )
      expect(screen.getByTestId('chat-model-use-default')).toHaveTextContent(copy.useDefault)
      await user.click(screen.getByTestId('chat-model-row-claude-sonnet-4-5'))

      await waitFor(() =>
        expect(screen.getByTestId('chat-model-trigger')).toHaveTextContent('claude-sonnet-4-5'),
      )
      await recorded.flush()
      const puts = putBodies(recorded)
      expect(puts).toHaveLength(1)
      expect(puts[0].url.pathname).toBe(`/api/chat/sessions/${PLAIN}/model`)
      expect(puts[0].body).toEqual({ model: 'claude-sonnet-4-5' })
      await waitFor(() =>
        expect(screen.getByRole('status')).toHaveTextContent(copy.modelSaved('claude-sonnet-4-5')),
      )

      // Back to the default clears the pick.
      await user.click(screen.getByTestId('chat-model-trigger'))
      await user.click(await screen.findByTestId('chat-model-use-default'))
      await recorded.flush()
      await waitFor(() => expect(putBodies(recorded)).toHaveLength(2))
      expect(putBodies(recorded)[1].body).toEqual({ model: null })
      await waitFor(() =>
        expect(screen.getByTestId('chat-model-trigger')).toHaveTextContent(copy.defaultMark),
      )
    } finally {
      recorded.stop()
    }
  })

  it('an agent that decides shows its model and the reason, with no menu', async () => {
    setChatModelOffer(() => ({ decided_by: 'agent', models: [], default: MINI }))
    renderSlot(PLAIN)
    expect(await screen.findByText(copy.agentDecides)).toBeInTheDocument()
    expect(screen.getByText('gpt-4o-mini')).toBeInTheDocument()
    expect(screen.queryByTestId('chat-model-trigger')).toBeNull()
    expect(screen.queryByRole('button')).toBeNull()
  })

  it('an agent that decides says nothing about an earlier pick it does not allow', async () => {
    const view: ChatModelView = {
      decided_by: 'agent',
      models: [],
      default: MINI,
      efforts: [],
      pick: { model: 'gpt-4o', effort: null, model_available: false },
    }
    server.use(http.get('/api/chat/sessions/:id/model', () => HttpResponse.json({ data: view })))
    renderSlot(PLAIN)
    expect(await screen.findByText(copy.agentDecides)).toBeInTheDocument()
    expect(screen.queryByTestId('chat-model-unavailable')).toBeNull()
  })

  it('a pick that is no longer available says the default runs', async () => {
    const view: ChatModelView = {
      decided_by: 'you',
      models: MODELS,
      default: GPT,
      efforts: [],
      pick: { model: 'gpt-3.5', effort: null, model_available: false },
    }
    server.use(http.get('/api/chat/sessions/:id/model', () => HttpResponse.json({ data: view })))
    const { user } = renderSlot(PLAIN)
    const struck = await screen.findByText('gpt-3.5')
    expect(struck).toHaveClass('line-through')
    expect(screen.getByText(copy.pickUnavailable)).toBeInTheDocument()

    // The person can still choose another.
    await user.click(await modelTrigger())
    expect(await screen.findByTestId('chat-model-row-gpt-4o-mini')).toBeInTheDocument()
  })

  it('a coding chat offers effort, and saves it without touching the model', async () => {
    setChatModelOffer(() => youPick())
    const recorded = recordRequestBodies()
    try {
      const { user } = renderSlot(CODING)
      expect(await modelTrigger()).toHaveTextContent('gpt-4o')
      const effort = await effortTrigger()
      expect(effort).toHaveTextContent(copy.effortDefault)

      await user.click(effort)
      await user.click(await screen.findByTestId('chat-effort-row-high'))

      await waitFor(() =>
        expect(screen.getByTestId('chat-effort-trigger')).toHaveTextContent(copy.effort.high),
      )
      await recorded.flush()
      const puts = putBodies(recorded)
      expect(puts).toHaveLength(1)
      expect(puts[0].body).toEqual({ effort: 'high' })
      expect(screen.getByTestId('chat-model-trigger')).toHaveTextContent('gpt-4o')
      await waitFor(() =>
        expect(screen.getByRole('status')).toHaveTextContent(copy.effortSaved(copy.effort.high)),
      )
    } finally {
      recorded.stop()
    }
  })

  it('a coding chat with no model to pick still offers effort', async () => {
    renderSlot(CODING)
    expect(await effortTrigger()).toBeInTheDocument()
    expect(screen.queryByTestId('chat-model-trigger')).toBeNull()
  })

  it('with no agent chosen it says an agent with its own model access keeps its own', async () => {
    setChatModelOffer(() => youPick())
    const { user } = renderSlot(PLAIN, { routed: true })
    await user.click(await modelTrigger())
    expect(await screen.findByText(copy.agentKeepsOwn)).toBeInTheDocument()
  })

  it('shows the server’s reason and keeps the old pick when a save is refused', async () => {
    setChatModelOffer(() => youPick())
    server.use(
      http.put('/api/chat/sessions/:id/model', () =>
        HttpResponse.json(
          { error: 'that model is not allowed for this chat', code: 'model_not_allowed' },
          { status: 409 },
        ),
      ),
    )
    const { user } = renderSlot(PLAIN)
    await user.click(await modelTrigger())
    await user.click(await screen.findByTestId('chat-model-row-gpt-4o-mini'))

    expect(await screen.findByText('that model is not allowed for this chat')).toBeInTheDocument()
    await waitFor(() =>
      expect(screen.getByTestId('chat-model-trigger')).not.toHaveTextContent('gpt-4o-mini'),
    )
    expect(screen.getByTestId('chat-model-trigger')).toHaveTextContent('gpt-4o')
  })
})

describe('the model control of a new chat', () => {
  async function runningAgent(): Promise<{ id: string; name: string }> {
    for (let offset = 0; offset < 1000; offset += 100) {
      const rows = (await (
        await fetch(new URL(`/api/agents?limit=100&offset=${offset}`, location.origin))
      ).json()) as { id: string; name: string; status: string; tags: string[] }[]
      const hit = rows.find((a) => a.status === 'running' && !a.tags.includes('coding-agent'))
      if (hit) return hit
      if (rows.length < 100) break
    }
    throw new Error('no running agent in the mock seed')
  }

  it('a new chat sends its pick with the create call', async () => {
    setChatModelOffer(() => youPick())
    const recorded = recordRequestBodies()
    try {
      const agent = await runningAgent()
      renderApp(`/chat?agent=${agent.id}`)
      const user = userEvent.setup()
      await user.click(await modelTrigger())
      await user.click(await screen.findByTestId('chat-model-row-gpt-4o-mini'))
      await waitFor(() =>
        expect(screen.getByTestId('chat-model-trigger')).toHaveTextContent('gpt-4o-mini'),
      )
      await user.type(await screen.findByLabelText(/^Message /), 'which model runs this{Enter}')

      const created = () =>
        recorded.requests.find(
          (r) => r.method === 'POST' && r.url.pathname === '/api/chat/sessions',
        )
      await waitFor(() => expect(created()).toBeDefined())
      expect(created()!.body).toMatchObject({
        agent_id: agent.id,
        first_prompt: 'which model runs this',
        model: 'gpt-4o-mini',
      })
      expect(created()!.body).not.toHaveProperty('effort')
    } finally {
      recorded.stop()
    }
  })

  it('a new chat that picked nothing sends neither model nor effort', async () => {
    setChatModelOffer(() => youPick())
    const recorded = recordRequestBodies()
    try {
      const agent = await runningAgent()
      renderApp(`/chat?agent=${agent.id}`)
      const user = userEvent.setup()
      await modelTrigger()
      await user.type(await screen.findByLabelText(/^Message /), 'defaults please{Enter}')

      await waitFor(() =>
        expect(
          recorded.requests.some(
            (r) => r.method === 'POST' && r.url.pathname === '/api/chat/sessions',
          ),
        ).toBe(true),
      )
      const body = recorded.requests.find(
        (r) => r.method === 'POST' && r.url.pathname === '/api/chat/sessions',
      )!.body
      expect(body).not.toHaveProperty('model')
      expect(body).not.toHaveProperty('effort')
    } finally {
      recorded.stop()
    }
  })
})
