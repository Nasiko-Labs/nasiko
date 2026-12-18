import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { configureMocks, mcpMockState } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { recordRequestBodies, server } from '@nasiko/testing/setup'
import { renderApp } from '@nasiko/testing/renderApp'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() =>
  configureMocks({ seed, now, loggedIn: true, variant: null, superuser: null, orgAdmin: false }),
)

const T = { timeout: 8000 }
/** A catalog card, found by its title. */
const card = async (label: string) =>
  (await screen.findByText(label, { selector: 'a, span.font-medium' }, T)).closest(
    '[data-slot="card"]',
  ) as HTMLElement

describe('MCP catalog (plans/feat-mcp.md §2)', () => {
  it('lists custom servers and toolkits with counts, and filters by scope, tab and search', async () => {
    renderApp('/mcp')
    expect(await screen.findByRole('link', { name: 'Docs search' }, T)).toHaveAttribute(
      'href',
      expect.stringMatching(/^\/mcp\/5eed000e-/),
    )
    // A toolkit has no page: plain text, not a link.
    expect(screen.queryByRole('link', { name: 'Gmail' })).toBeNull()
    expect(within(await card('Gmail')).getByText(copy.toolkit)).toBeInTheDocument()
    expect(within(await card('Finance ledger')).getByText(/^Shared by \S+/)).toBeInTheDocument()

    const source = async (name: string) => {
      await userEvent.click(screen.getByRole('combobox', { name: copy.viewLabel }))
      await userEvent.click(await screen.findByRole('option', { name }))
    }
    await source(copy.views.toolkits)
    await waitFor(() => expect(screen.queryByText('Docs search')).toBeNull())
    expect(screen.getByText('Slack')).toBeInTheDocument()

    await source(copy.allViews)
    await userEvent.click(await screen.findByRole('tab', { name: /Connected/ }))
    await waitFor(() => expect(screen.queryByText('Slack')).toBeNull())
    expect(screen.getByText('Github')).toBeInTheDocument()

    await userEvent.click(screen.getByRole('tab', { name: /^All/ }))
    await userEvent.type(screen.getByRole('searchbox', { name: copy.searchLabel }), 'ledger')
    await waitFor(() => expect(screen.queryByText('Github')).toBeNull())
    expect(screen.getByText('Finance ledger')).toBeInTheDocument()
  })

  it('tags a built-in vendor server External and Official, never Yours, in its own source', async () => {
    // The platform's admin owns the rows it seeded, so the admin's own list carries them.
    const builtin = {
      connector_id: '5eed000e-0000-4000-8000-0000000000b1',
      name: 'linear',
      display_name: 'Linear External',
      description: 'Find, create and update Linear issues.',
      auth_type: 'oauth2',
      is_active: true,
      is_owner: true,
      official: true,
      builtin: true,
      tool_count: 90,
      is_connected: false,
      source_kind: 'external_url',
      build_status: null,
      owner_username: 'admin',
    }
    server.use(
      http.get('/api/mcp/connectors', () =>
        HttpResponse.json({
          data: { created_by_you: [builtin], shared_with_you: [], total: 1 },
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/mcp')
    const linear = await card('Linear External')
    expect(within(linear).getByText(copy.external)).toBeInTheDocument()
    expect(within(linear).getByText(copy.official)).toBeInTheDocument()
    expect(within(linear).queryByText(copy.yours)).toBeNull()

    const source = async (name: string) => {
      await userEvent.click(screen.getByRole('combobox', { name: copy.viewLabel }))
      await userEvent.click(await screen.findByRole('option', { name }))
    }
    await source(copy.views.yours)
    await waitFor(() => expect(screen.queryByText('Linear External')).toBeNull())
    await source(copy.views.external)
    expect(await screen.findByText('Linear External', {}, T)).toBeInTheDocument()
    expect(screen.queryByText('Gmail')).toBeNull()
  })

  it('tags a server on the private network, and only that one', async () => {
    const row = (over: Record<string, unknown>) => ({
      is_active: true,
      is_owner: true,
      tool_count: 1,
      is_connected: false,
      auth_type: 'none',
      source_kind: 'external_url',
      build_status: null,
      ...over,
    })
    server.use(
      http.get('/api/mcp/connectors', () =>
        HttpResponse.json({
          data: {
            created_by_you: [
              row({
                connector_id: '5eed000e-0000-4000-8000-0000000000c1',
                name: 'billing',
                display_name: 'Internal billing',
                private_network: true,
              }),
              row({
                connector_id: '5eed000e-0000-4000-8000-0000000000c2',
                name: 'weather',
                display_name: 'Public weather',
                private_network: false,
              }),
            ],
            shared_with_you: [],
            total: 2,
          },
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/mcp')
    const billing = within(await card('Internal billing')).getByText(copy.privateNetwork)
    expect(billing).toHaveAttribute('title', copy.privateNetworkHint)
    expect(within(await card('Public weather')).queryByText(copy.privateNetwork)).toBeNull()
  })

  it('shows build states on upload cards, with no Connect control', async () => {
    renderApp('/mcp')
    const building = await card('CRM sync')
    expect(within(building).getByText(copy.building)).toBeInTheDocument()
    expect(within(building).queryByRole('button', { name: /Connect/ })).toBeNull()
    const failed = await card('SQL runner')
    expect(within(failed).getByText(copy.buildFailedHint)).toBeInTheDocument()
    expect(within(failed).queryByRole('button', { name: /Connect/ })).toBeNull()
  })

  it('connects a no-auth server at once, and disconnects behind a confirm', async () => {
    renderApp('/mcp')
    const wiki = await card('Wiki reader')
    await userEvent.click(
      within(wiki).getByRole('button', { name: copy.connectNamed('Wiki reader') }),
    )
    expect(await screen.findByText(copy.connectedToast('Wiki reader'), {}, T)).toBeInTheDocument()
    const off = await within(wiki).findByRole(
      'button',
      { name: copy.disconnectNamed('Wiki reader') },
      T,
    )
    await userEvent.click(off)
    const dialog = await screen.findByRole('alertdialog')
    expect(within(dialog).getByText(copy.disconnectBody)).toBeInTheDocument()
    await userEvent.click(within(dialog).getByRole('button', { name: copy.disconnect }))
    expect(
      await within(wiki).findByRole('button', { name: copy.connectNamed('Wiki reader') }, T),
    ).toBeInTheDocument()
  })

  it('asks for the key on an API-key server and sends it as credentials.value', async () => {
    const bodies = recordRequestBodies()
    renderApp('/mcp')
    const ledger = await card('Finance ledger')
    await userEvent.click(
      within(ledger).getByRole('button', { name: copy.connectNamed('Finance ledger') }),
    )
    const dialog = await screen.findByRole('dialog')
    await userEvent.click(within(dialog).getByRole('button', { name: copy.connect }))
    expect(await within(dialog).findByText(copy.required)).toBeInTheDocument()
    await userEvent.type(within(dialog).getByLabelText(copy.keyLabel), 'sk-ledger')
    await userEvent.click(within(dialog).getByRole('button', { name: copy.connect }))
    expect(
      await screen.findByText(copy.connectedToast('Finance ledger'), {}, T),
    ).toBeInTheDocument()
    await bodies.flush()
    expect(bodies.requests.find((r) => r.url.pathname === '/api/mcp/connect')?.body).toEqual({
      connector_id: expect.stringMatching(/^5eed000e-/),
      credentials: { value: 'sk-ledger' },
    })
    bodies.stop()
  })

  it('opens a toolkit’s OAuth page in a popup and refreshes when it closes', async () => {
    const popup = { closed: false }
    const open = vi.spyOn(window, 'open').mockReturnValue(popup as Window)
    renderApp('/mcp')
    const gmail = await card('Gmail')
    await userEvent.click(within(gmail).getByRole('button', { name: copy.connectNamed('Gmail') }))
    await waitFor(() =>
      expect(open).toHaveBeenCalledWith(
        'about:blank#composio-oauth',
        'mcp-oauth',
        'width=600,height=720',
      ),
    )
    popup.closed = true
    expect(
      await within(gmail).findByRole('button', { name: copy.disconnectNamed('Gmail') }, T),
    ).toBeInTheDocument()
  })

  it('?add= opens Register or Upload from a link, and closing drops the param', async () => {
    const { router } = renderApp('/mcp?add=register')
    expect(await screen.findByRole('dialog', { name: copy.registerTitle })).toBeInTheDocument()
    await userEvent.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    expect(router.state.location.search).not.toHaveProperty('add')
    await router.navigate({ to: '/mcp', search: { add: 'upload' } })
    expect(await screen.findByRole('dialog', { name: copy.uploadTitle })).toBeInTheDocument()
  })

  it('offers both actions on an empty catalog, and not twice', async () => {
    configureMocks({ variant: 'mcp-empty' })
    renderApp('/mcp')
    expect(await screen.findByText(copy.empty.all.title, {}, T)).toBeInTheDocument()
    expect(screen.getAllByRole('button', { name: copy.register })).toHaveLength(1)
    expect(screen.getAllByRole('button', { name: copy.upload })).toHaveLength(1)
  })

  it('walks an admin to Settings → MCP toolkits while there are no toolkits', async () => {
    configureMocks({ variant: 'mcp-empty' })
    renderApp('/mcp?view=toolkits')
    expect(await screen.findByText(copy.toolkitSetup.title, {}, T)).toBeInTheDocument()
    // The steps are the Toolkits view's empty card, not a second one.
    expect(screen.queryByText(copy.empty.toolkits.title)).toBeNull()
    expect(screen.getByRole('link', { name: copy.toolkitSetup.open })).toHaveAttribute(
      'href',
      '/settings?section=mcp',
    )
  })

  it('walks a workspace admin who is not a superuser to Settings too', async () => {
    configureMocks({ variant: 'mcp-empty', superuser: false, orgAdmin: true })
    renderApp('/mcp?view=toolkits')
    expect(await screen.findByRole('link', { name: copy.toolkitSetup.open }, T)).toHaveAttribute(
      'href',
      '/settings?section=mcp',
    )
  })

  it('tells a member to ask an admin, with no Settings link', async () => {
    configureMocks({ variant: 'mcp-empty', superuser: false })
    renderApp('/mcp')
    expect(await screen.findByText(copy.toolkitSetup.askAdmin, {}, T)).toBeInTheDocument()
    expect(screen.queryByRole('link', { name: copy.toolkitSetup.open })).toBeNull()
  })

  it('still lists custom servers when the toolkit list fails, and says so', async () => {
    configureMocks({ variant: 'mcp-toolkits-fail' })
    renderApp('/mcp')
    expect(await screen.findByText(copy.toolkitsFailed, {}, T)).toBeInTheDocument()
    expect(screen.getByText('Docs search')).toBeInTheDocument()
  })

  it('registers a server after probing it, then opens its page', async () => {
    const bodies = recordRequestBodies()
    const { router } = renderApp('/mcp')
    await userEvent.click(await screen.findByRole('button', { name: copy.register }, T))
    const dialog = await screen.findByRole('dialog')
    await userEvent.type(within(dialog).getByLabelText(copy.fields.name.label), 'tickets')
    await userEvent.type(
      within(dialog).getByLabelText(copy.fields.url.label),
      'https://tickets.example.com/api/mcp',
    )
    await userEvent.click(within(dialog).getByRole('button', { name: copy.probe }))
    expect(await within(dialog).findByText(copy.probeResult('API key'))).toBeInTheDocument()
    // Probe set the auth type, so the bearer field shows.
    expect(
      within(dialog).getByLabelText(copy.fields.credential_header_name.label),
    ).toBeInTheDocument()
    await userEvent.click(within(dialog).getByRole('button', { name: copy.registerTitle }))
    await waitFor(() => expect(router.state.location.pathname).toMatch(/^\/mcp\/5eed000e-/), T)
    await bodies.flush()
    expect(
      bodies.requests.find((r) => r.method === 'POST' && r.url.pathname === '/api/mcp/connectors')
        ?.body,
    ).toEqual({
      name: 'tickets',
      url: 'https://tickets.example.com/api/mcp',
      auth_type: 'bearer',
    })
    bodies.stop()
  })

  it('says when a probed URL is on the private network', async () => {
    server.use(
      http.post('/api/mcp/connectors/probe', () =>
        HttpResponse.json({
          data: {
            url: 'http://10.20.0.5:8080/mcp',
            auth_type: 'none',
            requires: 'nothing',
            hint: 'This server requires no authentication.',
            private_network: true,
          },
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/mcp')
    await userEvent.click(await screen.findByRole('button', { name: copy.register }))
    const dialog = await screen.findByRole('dialog')
    await userEvent.type(
      within(dialog).getByLabelText(copy.fields.url.label),
      'http://10.20.0.5:8080/mcp',
    )
    await userEvent.click(within(dialog).getByRole('button', { name: copy.probe }))
    expect(await within(dialog).findByText(copy.probePrivateNetwork)).toBeInTheDocument()
  })

  it('shows a name clash from the server on the register form', async () => {
    renderApp('/mcp')
    await userEvent.click(await screen.findByRole('button', { name: copy.register }, T))
    const dialog = await screen.findByRole('dialog')
    await userEvent.type(within(dialog).getByLabelText(copy.fields.name.label), 'docs-search')
    await userEvent.type(
      within(dialog).getByLabelText(copy.fields.url.label),
      'https://x.example.com/mcp',
    )
    await userEvent.click(within(dialog).getByRole('button', { name: copy.registerTitle }))
    expect(
      await within(dialog).findByText(
        copy.registerFailed("conflict: you already have a connector named 'docs-search'"),
      ),
    ).toBeInTheDocument()
  })

  it('imports from GitHub: the new server shows as building', async () => {
    renderApp('/mcp')
    await userEvent.click(await screen.findByRole('button', { name: copy.upload }, T))
    await userEvent.click(await screen.findByRole('button', { name: new RegExp(copy.githubTitle) }))
    const dialog = await screen.findByRole('dialog')
    await userEvent.type(within(dialog).getByLabelText(copy.uploadName.label), 'repo-tools')
    await userEvent.type(
      within(dialog).getByLabelText(copy.githubUrl.label),
      'https://gitlab.com/x/y',
    )
    await userEvent.click(within(dialog).getByRole('button', { name: copy.uploadSubmit }))
    expect(
      await within(dialog).findByText(
        copy.uploadFailed('bad request: only https://github.com repositories can be cloned'),
      ),
    ).toBeInTheDocument()
    await userEvent.clear(within(dialog).getByLabelText(copy.githubUrl.label))
    await userEvent.type(
      within(dialog).getByLabelText(copy.githubUrl.label),
      'https://github.com/x/y',
    )
    await userEvent.click(within(dialog).getByRole('button', { name: copy.uploadSubmit }))
    expect(await screen.findByText(copy.uploadQueued('repo-tools'), {}, T)).toBeInTheDocument()
    const c = await card('repo-tools')
    expect(within(c).getByText(copy.building)).toBeInTheDocument()
    expect(mcpMockState().connectors.some((x) => x.name === 'repo-tools')).toBe(true)
  })

  it("the upload toast's Open goes to the Builds page, not the connector page — a first-time failure would 404 there", async () => {
    renderApp('/mcp')
    await userEvent.click(await screen.findByRole('button', { name: copy.upload }, T))
    await userEvent.click(await screen.findByRole('button', { name: new RegExp(copy.zipTitle) }))
    const dialog = await screen.findByRole('dialog')
    await userEvent.type(within(dialog).getByLabelText(copy.uploadName.label), 'edge-case-server')
    const file = new File(['dummy zip bytes'], 'edge-case-server.zip', { type: 'application/zip' })
    await userEvent.upload(within(dialog).getByLabelText(copy.file), file)
    await userEvent.click(within(dialog).getByRole('button', { name: copy.uploadSubmit }))
    const toastAction = await screen.findByRole('button', { name: copy.open }, T)
    await userEvent.click(toastAction)
    // Lands on the Builds page (its description, not a 404) with the name already searched.
    expect(await screen.findByText(copy.builds.description, {}, T)).toBeInTheDocument()
    expect(screen.getByRole('searchbox', { name: copy.builds.searchLabel })).toHaveValue(
      'edge-case-server',
    )
  })
})

// Track C (plan §5.3): All servers lists every member's custom server with its owner, for a workspace manager only.
describe('All servers', () => {
  it('a workspace admin sees members’ servers with their owners, never a superuser’s', async () => {
    configureMocks({ superuser: false, orgAdmin: true })
    renderApp('/mcp?view=managed')
    const table = await screen.findByRole('table', { name: copy.managedLabel }, { timeout: 8000 })
    const wiki = within(table).getByRole('link', { name: 'Wiki reader' })
    expect(within(wiki.closest('tr')!).getByText('Maya Okafor')).toBeInTheDocument()
    // finance-ledger's owner is a superuser: the platform's, out of an admin's reach.
    expect(within(table).queryByRole('link', { name: 'Finance ledger' })).toBeNull()
  })

  it('a member gets no All servers view, even from a link', async () => {
    configureMocks({ superuser: false })
    renderApp('/mcp?view=managed')
    await screen.findByRole('combobox', { name: copy.viewLabel }, { timeout: 8000 })
    expect(screen.queryByRole('table', { name: copy.managedLabel })).toBeNull()
    expect(screen.getByRole('combobox', { name: copy.viewLabel })).toHaveTextContent(copy.allViews)
  })
})
