import { screen, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { recordRequestBodies } from '@nasiko/testing/setup'
import { renderApp } from '@nasiko/testing/renderApp'
import { STATUS, displayStatus, isExternal } from '@nasiko/features/agents/status'
import { copy } from './copy'

const t = copy.external

setupPinnedSeed()
afterEach(() => {
  configureMocks({ seed, now, loggedIn: true, variant: null, superuser: null })
})

const field = () => screen.findByRole('textbox', { name: t.url }, { timeout: 5000 })

async function check(url: string) {
  renderApp('/deploy?method=external')
  await userEvent.type(await field(), url)
  await userEvent.click(screen.getByRole('button', { name: t.check }))
}

describe('external agents in the status matrix', () => {
  it('an external agent has no lifecycle actions, running or not', () => {
    expect(displayStatus('running', false, true)).toBe('external')
    expect(displayStatus('unreachable', false, true)).toBe('unreachable')
    expect(displayStatus('unreachable', false)).toBe('unreachable')
    expect(displayStatus('running', false)).toBe('running')
    expect(STATUS.external.actions).toEqual([])
    expect(STATUS.unreachable.actions).toEqual([])
    expect(isExternal({ metadata: { source: 'external' } })).toBe(true)
    expect(isExternal({ metadata: { source: 'nasiko-cli-discovery' } })).toBe(false)
  })
})

describe('Deploy: external agent', () => {
  it('checks the card without writing, adds the agent, then hands out its connection settings', async () => {
    const rec = recordRequestBodies()
    await check('https://weather.example.com')

    const preview = await screen.findByTestId('external-preview')
    expect(within(preview).getByRole('heading', { name: 'Weather Agent' })).toBeInTheDocument()
    expect(within(preview).getByText('https://weather.example.com/a2a')).toBeInTheDocument()
    await rec.flush()
    expect(rec.requests.find((r) => r.url.pathname === '/api/agents/external')?.body).toEqual({
      url: 'https://weather.example.com',
      dry_run: true,
    })

    await userEvent.click(within(preview).getByRole('button', { name: t.add }))
    const added = await screen.findByTestId('external-added')
    expect(within(added).getByRole('status')).toHaveTextContent(t.added('Weather Agent'))
    expect(within(added).getByText(STATUS.external.label)).toBeInTheDocument()
    // The card asks for no credential, so there is no credential form.
    expect(within(added).queryByText(t.credential.title)).not.toBeInTheDocument()

    await userEvent.click(within(added).getByRole('button', { name: t.connect.show }))
    const env = await within(added).findByTestId('connect-env')
    expect(env).toHaveTextContent('OPENAI_BASE_URL=')
    expect(env).toHaveTextContent('MCP_GATEWAY_TOKEN=ngt_')
    expect(env).toHaveTextContent('OTEL_EXPORTER_OTLP_ENDPOINT=')
    expect(within(added).getByRole('button', { name: t.connect.again })).toBeInTheDocument()
    expect(within(added).getByRole('link', { name: t.openAgent })).toHaveAttribute(
      'href',
      expect.stringMatching(/^\/agents\/5eed0017-/),
    )
    rec.stop()
  })

  it('says what the owner should know before adding: no answer, a credential to set', async () => {
    await check('https://secure-asleep.example.com')
    const preview = await screen.findByTestId('external-preview')
    expect(within(preview).getByText(t.notAnswering)).toBeInTheDocument()
    expect(within(preview).getByText(t.authNeeded('Authorization'))).toBeInTheDocument()

    await userEvent.click(within(preview).getByRole('button', { name: t.add }))
    const added = await screen.findByTestId('external-added')
    expect(within(added).getByText(STATUS.unreachable.label)).toBeInTheDocument()

    // The credential the card asks for: saved, then never shown back.
    const input = within(added).getByLabelText(t.credential.label('Authorization', 'bearer'))
    await userEvent.type(input, 's3cret')
    await userEvent.click(within(added).getByRole('button', { name: t.credential.save }))
    expect(await within(added).findByText(t.credential.saved)).toBeInTheDocument()
    expect(input).toHaveValue('')
  })

  it('shows the server’s refusal on the field and lets the user try another URL', async () => {
    await check('https://billing.internal')
    expect(await screen.findByText(/agent url refused/)).toBeInTheDocument()
    expect(await field()).toHaveAttribute('aria-invalid', 'true')

    await userEvent.clear(await field())
    await userEvent.type(await field(), 'https://nocard.example.com')
    await userEvent.click(screen.getByRole('button', { name: t.check }))
    expect(await screen.findByText(/no agent card could be read/)).toBeInTheDocument()
  })

  it('an agent added before is recognised, and adding it again updates it', async () => {
    await check('https://notes.example.com')
    await userEvent.click(
      within(await screen.findByTestId('external-preview')).getByRole('button', { name: t.add }),
    )
    const added = await screen.findByTestId('external-added')
    await userEvent.click(within(added).getByRole('button', { name: t.another }))

    await userEvent.click(screen.getByRole('button', { name: t.check }))
    const preview = await screen.findByTestId('external-preview')
    expect(within(preview).getByText(t.already('notes-agent'))).toBeInTheDocument()
    await userEvent.click(within(preview).getByRole('button', { name: t.update }))
    expect(
      within(await screen.findByTestId('external-added')).getByRole('status'),
    ).toHaveTextContent(t.updated('Notes Agent'))
  })
})

describe('An external agent’s page', () => {
  it('offers Sync, which reads the card again, and its connection settings', async () => {
    // Add one first, then open its page.
    await check('https://mover.example.com')
    await userEvent.click(
      within(await screen.findByTestId('external-preview')).getByRole('button', { name: t.add }),
    )
    const added = await screen.findByTestId('external-added')
    const href = within(added).getByRole('link', { name: t.openAgent }).getAttribute('href') ?? ''
    renderApp(href)

    const panel = await screen.findByRole('heading', { name: t.sync.title }, { timeout: 8000 })
    const card = panel.closest('[data-slot="card"]') as HTMLElement
    expect(
      within(card).getByText('https://mover.example.com/.well-known/agent-card.json'),
    ).toBeInTheDocument()

    await userEvent.type(within(card).getByLabelText(t.sync.moved), 'https://mover.example.net')
    await userEvent.click(within(card).getByRole('button', { name: t.sync.button }))
    expect(await within(card).findByText(t.sync.doneChanged)).toBeInTheDocument()

    // A URL whose card has another name is a new agent: Sync says so.
    await userEvent.clear(within(card).getByLabelText(t.sync.moved))
    await userEvent.type(within(card).getByLabelText(t.sync.moved), 'https://other.example.com')
    await userEvent.click(within(card).getByRole('button', { name: t.sync.button }))
    expect(await within(card).findByText(/a renamed card is a new agent/)).toBeInTheDocument()
    expect(within(card).getByRole('button', { name: t.connect.show })).toBeInTheDocument()
  })
})
