/**
 * Your agents folding and search, and "How routing works" (plans/feat-llm-router.md §4.1-§4.2 amendment, 2026-09-28):
 * agents that follow your default fold into one row (remembered per viewer), filters and searches unfold, a row
 * changed on the page stays visible, and the polished explainer opens, closes and links to its numbers.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import axe from 'axe-core'
import { http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks } from '@nasiko/mocks/handlers'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { server } from '@nasiko/testing/setup'
import { copy } from './copy'
import { AGENTS_PAGE } from './tuning'

setupPinnedSeed()
afterEach(() => configureMocks({ seed, now, loggedIn: true, routerVariants: [] }))

const ready = async () => {
  await screen.findByRole('table', { name: copy.agentsTitle })
  await waitFor(() => expect(screen.queryAllByText(copy.readingRouting)).toHaveLength(0))
}
const agentsTable = () => screen.getByRole('table', { name: copy.agentsTitle })
/** The table's agent rows on the page shown, in order. */
const dataRows = () => [...agentsTable().querySelectorAll<HTMLElement>('tr[data-agent]')]
const rowOf = (name: string) =>
  within(agentsTable()).getByRole('link', { name }).closest('tr') as HTMLElement

describe('Agents table: pages, sorting and rows', () => {
  it('shows every agent a page at a time: yours first, none folded away, then the ones shared with you', async () => {
    renderApp('/router')
    await ready()
    // The viewer's 19 come first, each on its own row whatever its routing: ten here, nine on the next page.
    expect(dataRows()).toHaveLength(AGENTS_PAGE)
    expect(dataRows().some((r) => r.hasAttribute('data-shared'))).toBe(false)
    expect(rowOf('Doc Writer')).toHaveTextContent(copy.source.default)
    expect(screen.getByText(copy.pageRange('1', '10', '138'))).toBeInTheDocument()
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    await waitFor(() =>
      expect(screen.getByText(copy.pageRange('11', '20', '138'))).toBeInTheDocument(),
    )
    // Then the ones shared with them: the page's last row is the first.
    expect(dataRows().map((r) => r.hasAttribute('data-shared'))).toEqual([
      ...Array<boolean>(9).fill(false),
      true,
    ])
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    await waitFor(() => expect(dataRows().every((r) => r.hasAttribute('data-shared'))).toBe(true))
  })

  it('the "on your default" filter lists those agents, and pages them too', async () => {
    renderApp('/router?source=default')
    await ready()
    expect(dataRows()).toHaveLength(AGENTS_PAGE)
    expect(screen.getByText(copy.pageRange('1', '10', '14'))).toBeInTheDocument()
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    await waitFor(() => expect(dataRows()).toHaveLength(4))
  })

  it('Spend sorts the largest first, then the smallest, and Agent sorts by name', async () => {
    renderApp('/router')
    await ready()
    const head = (name: RegExp) => screen.getByRole('columnheader', { name })
    const spendOf = (r: HTMLElement) => Number(/\$([\d.,]+)/.exec(r.textContent)?.[1] ?? NaN)
    await waitFor(() => expect(rowOf('Code Reviewer')).toHaveTextContent(/\$[\d.,]+/))
    await userEvent.click(within(head(/^Spend/)).getByRole('button'))
    expect(head(/^Spend/)).toHaveAttribute('aria-sort', 'descending')
    const down = dataRows()
      .map(spendOf)
      .filter((n) => !Number.isNaN(n))
    expect(down.length).toBeGreaterThan(2)
    expect(down).toEqual([...down].sort((a, b) => b - a))
    await userEvent.click(within(head(/^Spend/)).getByRole('button'))
    expect(head(/^Spend/)).toHaveAttribute('aria-sort', 'ascending')
    const up = dataRows()
      .map(spendOf)
      .filter((n) => !Number.isNaN(n))
    expect(up).toEqual([...up].sort((a, b) => a - b))
    // By name, the viewer's agents and the shared ones mix.
    await userEvent.click(within(head(/^Agent/)).getByRole('button'))
    expect(head(/^Agent/)).toHaveAttribute('aria-sort', 'ascending')
    expect(head(/^Spend/)).not.toHaveAttribute('aria-sort')
    const names = dataRows().map((r) => within(r).getAllByRole('link')[0]!.textContent)
    expect(names).toEqual([...names].sort((a, b) => a.localeCompare(b)))
    expect(dataRows().some((r) => r.hasAttribute('data-shared'))).toBe(true)
  })

  it('a click on a row opens its Change; a click on its tick box or its name does not', async () => {
    renderApp('/router?source=attached')
    await ready()
    const row = rowOf('Research Agent')
    await userEvent.click(within(row).getByRole('checkbox'))
    expect(screen.queryByRole('dialog')).toBeNull()
    await userEvent.click(within(row).getAllByRole('cell')[4]!)
    expect(
      await screen.findByRole('dialog', { name: copy.routingTitle('Research Agent') }),
    ).toBeInTheDocument()
  })

  it('an agent moved onto the default on this page stays in its place, and the tab counts it', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(
      screen.getByRole('button', { name: `${copy.changeRouting}: Code Reviewer` }),
    )
    const sheet = await screen.findByRole('dialog', { name: copy.routingTitle('Code Reviewer') })
    await userEvent.click(await within(sheet).findByRole('radio', { name: copy.useMyDefault }))
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await within(sheet).findByText(copy.savedPlan('Code Reviewer'))
    await userEvent.click(within(sheet).getByRole('button', { name: copy.done }))
    await waitFor(() => expect(rowOf('Code Reviewer')).toHaveTextContent(copy.source.default))
    expect(
      within(screen.getByRole('tablist', { name: copy.summaryLabel })).getByRole('tab', {
        name: /^15 on your default/,
      }),
    ).toBeInTheDocument()
  })

  it('a search appears from 20 agents and matches names across pages', async () => {
    const base = seed.agents.find((a) => !a.deleted)!
    const many = Array.from({ length: 22 }, (_, i) => ({
      ...base,
      id: `0000feed-0000-4000-8000-${String(i).padStart(12, '0')}`,
      name: `extra-${i}`,
      display_name: i === 7 ? 'Needle Agent' : `Extra ${i}`,
      owner_id: '5eed0000-0000-4000-8000-00000000a001',
      status: 'running',
      tags: [],
      skills: [],
    }))
    server.use(
      http.get('/api/agents', ({ request }) =>
        new URL(request.url).searchParams.get('offset') === '0'
          ? HttpResponse.json(many)
          : HttpResponse.json([]),
      ),
      http.get('/api/agents/:id/llm-config', ({ params }) =>
        HttpResponse.json({
          data: {
            agent_id: String(params.id),
            llm_config_id: null,
            llm_config: null,
            source: 'owner-default',
            inbound_format: 'openai',
            pinned_model: null,
          },
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/router')
    const search = await screen.findByRole('searchbox', { name: copy.searchAgents })
    await ready()
    expect(dataRows()).toHaveLength(AGENTS_PAGE)
    expect(screen.getByText(copy.pageRange('1', '10', '22'))).toBeInTheDocument()
    await userEvent.type(search, 'needle')
    expect(dataRows()).toHaveLength(1)
    expect(within(agentsTable()).getByRole('link', { name: 'Needle Agent' })).toBeInTheDocument()
    await userEvent.clear(search)
    await userEvent.type(search, 'zzz')
    expect(screen.getByText(copy.searchNone('zzz'))).toBeInTheDocument()
  })

  it('a routing change returns focus to that agent’s button', async () => {
    renderApp('/router')
    await ready()
    const name = `${copy.changeRouting}: Doc Writer`
    await userEvent.click(within(agentsTable()).getByRole('button', { name }))
    const sheet = await screen.findByRole('dialog', { name: copy.routingTitle('Doc Writer') })
    await userEvent.type(await within(sheet).findByLabelText(copy.overrideModel), 'gpt-4o{Tab}')
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await within(sheet).findByText(copy.savedPlan('Doc Writer'))
    await userEvent.click(within(sheet).getByRole('button', { name: copy.done }))
    await waitFor(() =>
      expect(document.activeElement).toBe(within(agentsTable()).getByRole('button', { name })),
    )
  })

  it('under 20 agents there is no search', async () => {
    // The viewer's 19 and none shared with them (the directory lists nothing of anyone else's).
    server.use(
      http.get('/api/agents', ({ request }) =>
        new URL(request.url).searchParams.has('owner') ? undefined : HttpResponse.json([]),
      ),
    )
    renderApp('/router')
    await ready()
    expect(screen.queryByRole('searchbox', { name: copy.searchAgents })).toBeNull()
  })
})

describe('How routing works', () => {
  it('shows five numbered steps, your numbers, and closes from its own button (remembered)', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(screen.getByRole('button', { name: copy.howItWorks }))
    const how = await screen.findByRole('region', { name: copy.howTitle })
    const steps = within(how).getAllByRole('listitem')
    expect(steps).toHaveLength(5)
    for (const [i, s] of copy.howSteps.entries()) {
      expect(steps[i]).toHaveTextContent(String(i + 1))
      expect(steps[i]).toHaveTextContent(s.title)
      expect(steps[i]).toHaveTextContent(s.detail)
    }
    expect(how).toHaveTextContent(copy.howCounts('14', '19', 'anthropic-default'))
    await userEvent.click(within(how).getByRole('button', { name: copy.howClose }))
    await waitFor(() => expect(screen.queryByRole('region', { name: copy.howTitle })).toBeNull())
    expect(screen.getByRole('button', { name: copy.howItWorks })).toHaveFocus()
    expect(localStorage.getItem('openruntime.router.howItWorks')).toBe('closed')
    expect(screen.getByRole('button', { name: copy.howItWorks })).toHaveAttribute(
      'aria-expanded',
      'false',
    )
  })

  it('"Show them" filters Your agents to the ones on your default', async () => {
    const { router } = renderApp('/router')
    await ready()
    await userEvent.click(screen.getByRole('button', { name: copy.howItWorks }))
    await userEvent.click(await screen.findByRole('button', { name: copy.howShowDefaults }))
    await waitFor(() => expect(router.state.location.search).toEqual({ source: 'default' }))
    await waitFor(() =>
      expect(screen.getByText(copy.pageRange('1', '10', '14'))).toBeInTheDocument(),
    )
  })

  it('axe: the explainer open over the paged table', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(screen.getByRole('button', { name: copy.howItWorks }))
    await screen.findByRole('region', { name: copy.howTitle })
    const result = await axe.run(document.body, {
      rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
    })
    expect(
      result.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(', ')}`),
    ).toEqual([])
  })
})
