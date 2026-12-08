import { screen, waitFor } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { recordRequestBodies } from '@nasiko/testing/setup'
import { renderApp } from '@nasiko/testing/renderApp'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, variant: null, superuser: null }))

const T = { timeout: 12000 }
const c = copy.builtinMcp
const toggle = (name: string) => screen.findByRole('switch', { name: c.switchLabel(name) }, T)

describe('Settings: popular MCP servers (`?section=mcp`)', () => {
  it('lists the built-in servers, each on, with its logo', async () => {
    renderApp('/settings?section=mcp')
    expect(await screen.findByText(c.label, {}, T)).toBeInTheDocument()
    expect(await toggle('Linear External')).toBeChecked()
    expect(await toggle('GitHub External')).toBeChecked()
    expect(screen.getByText(c.auth.bearer)).toBeInTheDocument()
    expect(screen.getByText(`${c.auth.oauth2} · ${c.tools(90)}`)).toBeInTheDocument()
    const card = (await toggle('Linear External')).closest('li')
    expect(card?.querySelector('img[src^="data:image/png;base64,"]')).not.toBeNull()
  })

  it('switches a server nobody uses off at once', async () => {
    const bodies = recordRequestBodies()
    renderApp('/settings?section=mcp')
    await userEvent.click(await toggle('Notion External'))
    expect(await screen.findByText(c.switchedOff('Notion External'), {}, T)).toBeInTheDocument()
    await bodies.flush()
    const put = bodies.requests
      .filter((r) => r.method === 'PUT' && r.url.pathname === '/api/settings/mcp-catalog/notion')
      .at(-1)
    expect(put?.body).toEqual({ enabled: false })
    bodies.stop()
    await waitFor(async () => expect(await toggle('Notion External')).not.toBeChecked())
  })

  it('asks before switching off a server agents use, and keeps it on if you cancel', async () => {
    renderApp('/settings?section=mcp')
    await userEvent.click(await toggle('Linear External'))
    expect(await screen.findByText(c.offTitle('Linear External'), {}, T)).toBeInTheDocument()
    expect(screen.getByText(c.offBody(2))).toBeInTheDocument()
    await userEvent.click(screen.getByRole('button', { name: /^cancel$/i }))
    await waitFor(() =>
      expect(screen.queryByText(c.offTitle('Linear External'))).not.toBeInTheDocument(),
    )
    expect(await toggle('Linear External')).toBeChecked()

    await userEvent.click(await toggle('Linear External'))
    await userEvent.click(await screen.findByRole('button', { name: c.offConfirm }, T))
    expect(await screen.findByText(c.switchedOff('Linear External'), {}, T)).toBeInTheDocument()
    await waitFor(async () => expect(await toggle('Linear External')).not.toBeChecked())
  })
})
