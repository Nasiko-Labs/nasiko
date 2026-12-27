/**
 * The LLM router page (plans/feat-llm-router.md §8, page tests): section order and states, the summary strip and its
 * filters, spend, configs (first config, edit, default, duplicate, delete), legacy warnings, the secrets rules and axe.
 * The agent sheet, keys and custom providers have their own files.
 */
import { screen, waitFor, within } from '@testing-library/react'
import userEvent from '@testing-library/user-event'
import axe from 'axe-core'
import { delay, http, HttpResponse } from 'msw'
import { afterEach, describe, expect, it } from 'vitest'
import { configureMocks, routerMockState } from '@nasiko/mocks/handlers'
import { configId } from '@nasiko/mocks/router'
import { now, seed, setupPinnedSeed } from '@nasiko/testing/pinnedSeed'
import { renderApp } from '@nasiko/testing/renderApp'
import { recordRequestBodies, recordRequests, server } from '@nasiko/testing/setup'
import { copy } from './copy'

setupPinnedSeed()
afterEach(() =>
  configureMocks({
    seed,
    now,
    loggedIn: true,
    superuser: null,
    routerVariants: [],
    routerFirstRun: false,
  }),
)

const ready = async () => {
  await screen.findByRole('heading', { level: 1, name: copy.title })
  await screen.findByRole('table', { name: copy.agentsTitle })
  await waitFor(() => expect(screen.queryAllByText(copy.readingRouting)).toHaveLength(0))
}
/** The table's rows for the viewer's own agents (and its header): shared agents' rows come after them. */
const agentRows = () =>
  within(screen.getByRole('table', { name: copy.agentsTitle }))
    .getAllByRole('row')
    .filter((r) => !r.hasAttribute('data-shared'))
const rowFor = (name: string) => screen.getByRole('link', { name }).closest('tr') as HTMLElement
/** The providers list on the Model providers page. */
const providers = () => screen.getByRole('region', { name: copy.providersTitle })
const strip = () => screen.getByRole('tablist', { name: copy.summaryLabel })
/** The summary tiles' names, which carry the strip's sentences ("5 with their own config"). */
const stripText = () =>
  within(strip())
    .getAllByRole('tab')
    .map((b) => b.getAttribute('aria-label'))
    .join(' · ')
/** The Model providers page, once its list is drawn. */
const providersReady = async () => {
  await screen.findByRole('heading', { level: 1, name: copy.providersPageTitle })
  await screen.findByRole('region', { name: copy.providersTitle })
}
/** Picks an option from a shadcn Select (it opens a listbox; there is no native select to target). */
const choose = async (combobox: HTMLElement, option: string) => {
  await userEvent.click(combobox)
  await userEvent.click(await screen.findByRole('option', { name: option }))
}
const configsList = () => screen.getByRole('list', { name: copy.configsTitle })
const configItem = (name: string) =>
  within(configsList()).getByText(name, { exact: true }).closest('li') as HTMLElement
const openMenu = async (name: string) => {
  await userEvent.click(screen.getByRole('button', { name: copy.configActions(name) }))
}

describe('layout', () => {
  it('shows your configs, then the agents, with filter tabs that count the rows', async () => {
    renderApp('/router')
    await ready()
    // No tabs to pick between: both sections are on the page, configs first. Budgets are Enterprise only.
    const headings = screen.getAllByRole('heading', { level: 2 }).map((h) => h.textContent)
    expect(headings.indexOf(copy.configsTitle)).toBeGreaterThan(-1)
    expect(headings.indexOf(copy.agentsTitle)).toBeGreaterThan(headings.indexOf(copy.configsTitle))
    // All counts the viewer's 19 and the 119 shared with them; the four tabs after it split that.
    expect(stripText()).toContain('138 agents')
    expect(stripText()).toContain('119 shared with you')
    expect(stripText()).toContain('14 on your default (anthropic, your key)')
    expect(stripText()).toContain('5 with their own config')
    expect(stripText()).toContain('0 not set up (platform key)')
  })

  it('opens "How routing works" on a first visit with no configs and remembers a choice', async () => {
    configureMocks({ routerVariants: ['router-empty'] })
    renderApp('/router')
    const toggle = await screen.findByRole('button', { name: copy.howItWorks })
    await waitFor(() => expect(toggle).toHaveAttribute('aria-expanded', 'true'))
    await userEvent.click(toggle)
    expect(toggle).toHaveAttribute('aria-expanded', 'false')
    expect(localStorage.getItem('openruntime.router.howItWorks')).toBe('closed')
  })

  it('rows show source, the routing sentence and the key source', async () => {
    renderApp('/router?source=attached')
    await ready()
    const research = rowFor('Research Agent')
    // One line per agent: the config, the model (tagged when an override fixes it) and whose key pays.
    expect(research).toHaveTextContent('research-tiers')
    expect(research).toHaveTextContent(`gpt-4o${copy.rowOverride}`)
    expect(within(research).getByText(copy.paidYourKey).closest('[title]')).toHaveAttribute(
      'title',
      'OPENAI_API_KEY',
    )
    const reviewer = rowFor('Code Reviewer')
    expect(reviewer).toHaveTextContent(`gpt-4o-mini${copy.rowPinned}`)
    expect(reviewer).toHaveTextContent(copy.platformKey)
    // A provider someone added pays with the key saved with it, not the platform's.
    expect(rowFor('SQL Analyst')).toHaveTextContent(copy.providersKey)
    expect(rowFor('Claude Code (admin@example.com)')).toHaveTextContent(copy.codingHarness)
  })

  it('says where a coding agent runs: your machine, or a coding session in Nasiko', async () => {
    // The mock's agents have no harness agent; add one as the server lists it (`workload_kind: harness`).
    const me = (await (await fetch(new URL('/api/me', location.origin))).json()) as { sub: string }
    const res = await fetch(new URL(`/api/agents?owner=${me.sub}&limit=200`, location.origin))
    const agents = (await res.json()) as { id: string; name: string }[]
    const base = agents.find((a) => a.name !== 'claude-code') ?? agents[0]!
    const sandbox = {
      ...base,
      id: '5eed0023-0000-4000-8000-0000000000aa',
      name: 'harness-claude-code',
      display_name: 'Claude Code sessions',
      workload_kind: 'harness',
      tags: [],
      metadata: {},
      is_coding_agent: false,
      coding_agent_integration_id: null,
    }
    server.use(
      http.get('/api/agents', ({ request }) =>
        HttpResponse.json(
          Number(new URL(request.url).searchParams.get('offset') ?? 0) > 0
            ? []
            : [...agents, sandbox],
        ),
      ),
    )
    renderApp('/router')
    await ready()
    expect(rowFor('Claude Code (admin@example.com)')).toHaveTextContent(
      'Coding harness · your machine',
    )
    const session = rowFor('Claude Code sessions')
    expect(session).toHaveTextContent('Coding sessions · in Nasiko')
    expect(session).not.toHaveTextContent(copy.codingHarness)
  })

  it('reads routing at most 4 at a time', async () => {
    let inFlight = 0
    let peak = 0
    // Count, then fall through to the mock (a resolver that returns nothing passes the request on).
    server.use(
      http.get('/api/agents/:id/llm-config', async () => {
        inFlight++
        peak = Math.max(peak, inFlight)
        await delay(20)
        inFlight--
      }),
    )
    renderApp('/router')
    await ready()
    expect(peak).toBeGreaterThan(1)
    expect(peak).toBeLessThanOrEqual(4)
  })
})

describe('agents section states', () => {
  it('a failed row read shows Retry, and the strip says "at least"', async () => {
    const failing = seed.agents.find((a) => a.display_name === 'Doc Writer')!
    let fail = true
    server.use(
      http.get(`/api/agents/${failing.id}/llm-config`, () =>
        fail ? new HttpResponse('internal error', { status: 500 }) : undefined,
      ),
    )
    renderApp('/router')
    await screen.findByText(copy.couldntRead)
    await waitFor(() => expect(stripText()).toContain('at least 13 on your default'))
    fail = false
    server.resetHandlers()
    await userEvent.click(within(rowFor('Doc Writer')).getByRole('button', { name: copy.retry }))
    await waitFor(() => expect(stripText()).toContain('14 on your default'))
  })

  it('filter tabs narrow the rows and All clears them', async () => {
    const { router } = renderApp('/router')
    await ready()
    await userEvent.click(within(strip()).getByRole('tab', { name: /5 with their own config/ }))
    expect(router.state.location.search).toEqual({ source: 'attached' })
    expect(agentRows()).toHaveLength(1 + 5)
    await userEvent.click(within(strip()).getByRole('tab', { name: /not set up/ }))
    expect(await screen.findByText(copy.noneInFilter)).toBeInTheDocument()
    await userEvent.click(within(strip()).getByRole('tab', { name: /^\d+ agents$/ }))
    await waitFor(() => expect(router.state.location.search).toEqual({}))
  })

  it('an unknown ?source falls back to all rows', async () => {
    renderApp('/router?source=bogus')
    await ready()
    // The header and the first page of the viewer's 19.
    expect(agentRows()).toHaveLength(1 + 10)
  })

  it('no owned agents shows the empty state with a way to Agents', async () => {
    server.use(http.get('/api/agents', () => HttpResponse.json([])))
    renderApp('/router')
    expect(await screen.findByText(copy.noAgents)).toBeInTheDocument()
    expect(screen.getByRole('link', { name: copy.toAgents })).toHaveAttribute('href', '/agents')
  })
})

describe('the default config', () => {
  it('"Edit default config" sits beside New config and opens the default', async () => {
    renderApp('/router')
    await ready()
    const config = routerMockState().configs.find((c) => c.is_default && !c.deleted)!
    const configs = screen.getByRole('heading', { name: copy.configsTitle }).closest('section')!
    expect(within(configs).getByRole('button', { name: copy.newConfig })).toBeInTheDocument()
    await userEvent.click(within(configs).getByRole('button', { name: copy.editDefault }))
    expect(
      await screen.findByRole('dialog', { name: copy.editorEdit(config.name) }),
    ).toBeInTheDocument()
  })

  it('with no configs there is no default to edit, only a way to make the first', async () => {
    configureMocks({ seed, now, loggedIn: true, superuser: null, routerVariants: ['router-empty'] })
    renderApp('/router')
    await ready()
    expect(screen.queryByRole('button', { name: copy.editDefault })).toBeNull()
    await userEvent.click(screen.getByRole('button', { name: copy.createFirst }))
    expect(await screen.findByRole('dialog', { name: copy.editorNew })).toBeInTheDocument()
  })

  it('a provider and model in the URL open a new config on them, and leave the URL', async () => {
    const { router } = renderApp('/router?provider=openai&model=gpt-4o-mini')
    const sheet = await screen.findByRole('dialog', { name: copy.editorNew })
    expect(await within(sheet).findByLabelText(copy.fieldModel)).toHaveValue('gpt-4o-mini')
    await waitFor(() => expect(router.state.location.search).toEqual({}))
  })
})

describe('several agents at once', () => {
  it('ticked agents get one config in a single request, and the bar goes away', async () => {
    const rec = recordRequestBodies()
    renderApp('/router?source=attached')
    await ready()
    expect(screen.queryByRole('region', { name: copy.bulkLabel })).not.toBeInTheDocument()
    await userEvent.click(
      screen.getByRole('checkbox', { name: copy.selectAgent('Research Agent') }),
    )
    await userEvent.click(screen.getByRole('checkbox', { name: copy.selectAgent('Code Reviewer') }))
    const bar = screen.getByRole('region', { name: copy.bulkLabel })
    expect(bar).toHaveTextContent(copy.bulkCount(2))
    // Nothing to apply until a config is chosen.
    expect(within(bar).getByRole('button', { name: copy.bulkApply(2) })).toBeDisabled()
    await choose(within(bar).getByRole('combobox', { name: copy.bulkPick }), copy.bulkDefault)
    await userEvent.click(within(bar).getByRole('button', { name: copy.bulkApply(2) }))
    await waitFor(() =>
      expect(screen.queryByRole('region', { name: copy.bulkLabel })).not.toBeInTheDocument(),
    )
    await rec.flush()
    const writes = rec.requests.filter((r) => r.method === 'PATCH')
    expect(writes.map((r) => r.url.pathname)).toEqual(['/api/agents/llm-config'])
    const body = writes[0]?.body as { agent_ids: string[]; llm_config_id: string | null }
    expect(body.llm_config_id).toBeNull()
    expect(body.agent_ids).toHaveLength(2)
    // Both now follow the default, so they left the Attached filter.
    await waitFor(() => expect(stripText()).toMatch(/3 with their own config/))
  })

  it('"Select all" ticks every agent on the page that can change', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(screen.getByRole('checkbox', { name: copy.selectAll }))
    // Every row on the page but the harness the router can't route.
    const boxes = screen.getAllByRole('checkbox', { name: /^Select (?!all )/ })
    const counted = Number(
      /(\d+) agents selected/.exec(
        screen.getByRole('region', { name: copy.bulkLabel }).textContent ?? '',
      )?.[1],
    )
    expect(counted).toBe(boxes.filter((b) => b.getAttribute('aria-checked') === 'true').length)
    expect(counted).toBe(boxes.filter((b) => !b.hasAttribute('disabled')).length)
    expect(boxes.some((b) => b.hasAttribute('disabled'))).toBe(true)
    expect(counted).toBeGreaterThan(5)
    await userEvent.click(screen.getByRole('button', { name: copy.bulkClear }))
    expect(screen.queryByRole('region', { name: copy.bulkLabel })).not.toBeInTheDocument()
  })

  it('an agent of the viewer’s and one shared with them change in the same single request', async () => {
    const rec = recordRequestBodies()
    renderApp('/router')
    await ready()
    // The second page ends the viewer's agents and starts the shared ones.
    await userEvent.click(screen.getByRole('link', { name: 'Go to next page' }))
    const table = screen.getByRole('table', { name: copy.agentsTitle })
    const shared = await waitFor(() => {
      const row = table.querySelector<HTMLElement>('tr[data-shared]')
      expect(row).not.toBeNull()
      return row!
    })
    const mine = table.querySelector<HTMLElement>('tr[data-agent]:not([data-shared])')!
    await userEvent.click(within(mine).getByRole('checkbox'))
    await userEvent.click(within(shared).getByRole('checkbox'))
    const bar = screen.getByRole('region', { name: copy.bulkLabel })
    await choose(within(bar).getByRole('combobox', { name: copy.bulkPick }), 'research-tiers')
    await userEvent.click(within(bar).getByRole('button', { name: copy.bulkApply(2) }))
    await waitFor(() =>
      expect(screen.queryByRole('region', { name: copy.bulkLabel })).not.toBeInTheDocument(),
    )
    await rec.flush()
    const writes = rec.requests.filter((r) => r.method === 'PATCH' || r.method === 'PUT')
    expect(writes.map((r) => [r.method, r.url.pathname])).toEqual([
      ['PATCH', '/api/agents/llm-config'],
    ])
    const sharedId = shared.getAttribute('data-agent')!
    expect((writes[0]?.body as { agent_ids: string[] }).agent_ids.sort()).toEqual(
      [mine.getAttribute('data-agent')!, sharedId].sort(),
    )
    // The shared agent took it as the viewer's own choice, and its row says so.
    const config = routerMockState().configs.find((c) => c.name === 'research-tiers')!
    expect(routerMockState().mine.get(sharedId)).toBe(config.id)
    await waitFor(() => expect(shared).toHaveTextContent('research-tiers'))
    rec.stop()
  })
})

describe('spend', () => {
  it('shows 30-day router spend, "No routed calls" and the dropped-calls note', async () => {
    const calls = recordRequests()
    renderApp('/router')
    await ready()
    await waitFor(() => expect(rowFor('Code Reviewer')).toHaveTextContent(/\$[\d.,]+/))
    expect(rowFor('Claude Code (admin@example.com)')).toHaveTextContent(copy.spendNone)
    expect(screen.getByText(/calls from deleted or other agents not shown/)).toBeInTheDocument()
    const usage = calls.urls.filter((u) => u.pathname === '/api/usage/by-agent')
    expect(usage).toHaveLength(1)
    expect(usage[0]!.searchParams.get('limit')).toBe('1000')
    expect(usage[0]!.searchParams.get('days')).toBe('30')
    calls.stop()
  })

  it('a full page says the list may be partial', async () => {
    configureMocks({ routerVariants: ['router-usage-full'] })
    renderApp('/router')
    await ready()
    expect(await screen.findByText(copy.partialNote)).toBeInTheDocument()
  })

  it('a failed spend read says so in every row, and the rest of the page works', async () => {
    configureMocks({ routerVariants: ['router-usage-fail'] })
    renderApp('/router')
    await ready()
    // Said once, visibly, under the table; each cell marks the gap (with the reason for screen readers).
    expect(await screen.findByText(copy.spendFailed, { selector: 'p' })).toBeInTheDocument()
    expect(rowFor('Code Reviewer')).toHaveTextContent(copy.spendFailed)
    expect(stripText()).toContain('14 on your default')
  })
})

describe('configs', () => {
  it('lists configs with the Default badge and Used by counts', async () => {
    renderApp('/router')
    await ready()
    const def = configItem('anthropic-default')
    expect(def).toHaveTextContent(copy.defaultBadge)
    await waitFor(() => expect(def).toHaveTextContent(copy.usedBy('15')))
    expect(configItem('research-tiers')).toHaveTextContent(copy.usedBy('2'))
  })

  it('the first config sends one POST with is_default and the strip counts it', async () => {
    configureMocks({ routerVariants: ['router-empty'] })
    const rec = recordRequestBodies()
    renderApp('/router')
    await screen.findByText(copy.noConfigs)
    await userEvent.click(screen.getByRole('button', { name: copy.createFirst }))
    const sheet = await screen.findByRole('dialog', { name: copy.editorNew })
    await userEvent.type(within(sheet).getByLabelText(copy.fieldName), 'my-default')
    await choose(within(sheet).getByLabelText(copy.fieldProvider), 'Anthropic')
    await userEvent.type(within(sheet).getByLabelText(copy.fieldModel), 'claude-sonnet-4{Tab}')
    expect(within(sheet).getByRole('checkbox', { name: copy.useAsDefault })).toBeChecked()
    const save = within(sheet).getByRole('button', { name: copy.save })
    await userEvent.dblClick(save)
    // It affects every agent, so the sheet closes (no follow-through panel).
    await waitFor(() => expect(screen.queryByRole('dialog', { name: copy.editorNew })).toBeNull())
    await rec.flush()
    const posts = rec.requests.filter(
      (r) => r.method === 'POST' && r.url.pathname === '/api/llm-configs',
    )
    expect(posts).toHaveLength(1)
    expect(posts[0]!.body).toMatchObject({
      name: 'my-default',
      provider: 'anthropic',
      model: 'claude-sonnet-4',
      is_default: true,
    })
    // The counts are the Agents table's filter tabs.
    await waitFor(() =>
      expect(stripText()).toContain('19 on your default (anthropic, platform key)'),
    )
  })

  it('edit sends only changed fields and shows Affects N', async () => {
    const rec = recordRequestBodies()
    renderApp('/router')
    await ready()
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.edit }))
    const sheet = await screen.findByRole('dialog', { name: copy.editorEdit('research-tiers') })
    expect(within(sheet).getByText((t) => t.startsWith(copy.affects('2')))).toBeInTheDocument()
    // Advanced is a disclosure; open it when the field is hidden.
    if (!within(sheet).queryByLabelText(copy.temperature))
      await userEvent.click(within(sheet).getByRole('button', { name: copy.advanced }))
    const temp = within(sheet).getByLabelText(copy.temperature)
    await userEvent.clear(temp)
    await userEvent.type(temp, '0.7')
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await waitFor(() => expect(sheet).not.toBeInTheDocument())
    await rec.flush()
    const patch = rec.requests.find(
      (r) => r.method === 'PATCH' && r.url.pathname === `/api/llm-configs/${configId(2)}`,
    )!
    expect(patch.body).toEqual({ temperature: 0.7 })
  })

  it('removing a fallback sends an empty list', async () => {
    const rec = recordRequestBodies()
    renderApp('/router')
    await ready()
    await openMenu('anthropic-default')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.edit }))
    const sheet = await screen.findByRole('dialog', { name: copy.editorEdit('anthropic-default') })
    await userEvent.click(
      within(sheet).getByRole('button', { name: copy.removeFallback('openai/gpt-4o-mini') }),
    )
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await waitFor(() => expect(sheet).not.toBeInTheDocument())
    await rec.flush()
    expect(rec.requests.find((r) => r.method === 'PATCH')!.body).toEqual({ fallback_models: [] })
  })

  it('set and remove the default', async () => {
    renderApp('/router')
    await ready()
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.setDefault }))
    await waitFor(() => expect(configItem('research-tiers')).toHaveTextContent(copy.defaultBadge))
    expect(configItem('anthropic-default')).not.toHaveTextContent(copy.defaultBadge)
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.removeDefault }))
    await waitFor(() =>
      expect(configItem('research-tiers')).not.toHaveTextContent(copy.defaultBadge),
    )
    await waitFor(() => expect(stripText()).toContain('14 not set up (platform key)'))
  })

  it('duplicate prefills a unique name and saves a new config', async () => {
    const rec = recordRequestBodies()
    renderApp('/router')
    await ready()
    await openMenu('fast-openai')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.duplicate }))
    const sheet = await screen.findByRole('dialog', { name: copy.editorDuplicate('fast-openai') })
    expect(within(sheet).getByLabelText(copy.fieldName)).toHaveValue('fast-openai copy')
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await within(sheet).findByText(copy.duplicateSaved('1'))
    await rec.flush()
    const post = rec.requests.find(
      (r) => r.method === 'POST' && r.url.pathname === '/api/llm-configs',
    )!
    expect(post.body).toMatchObject({
      name: 'fast-openai copy',
      provider: 'openai',
      pinned: true,
      pinned_model: 'gpt-4o-mini',
    })
    expect(post.body).not.toHaveProperty('is_default', true)
  })

  it('deletes an unused config', async () => {
    renderApp('/router')
    await ready()
    // Detach both research-tiers agents first through the mock, so this one is unused.
    for (const [id, r] of routerMockState().routing)
      if (r.llm_config_id === configId(2))
        routerMockState().routing.set(id, { ...r, llm_config_id: null, pinned_model: null })
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.delete }))
    const dialog = await screen.findByRole('alertdialog')
    await userEvent.click(within(dialog).getByRole('button', { name: copy.delete }))
    await waitFor(() => expect(within(configsList()).queryByText('research-tiers')).toBeNull())
  })

  it('an in-use delete lists the attached agents with Change routing', async () => {
    renderApp('/router')
    await ready()
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.delete }))
    const dialog = await screen.findByRole('alertdialog')
    await userEvent.click(within(dialog).getByRole('button', { name: copy.delete }))
    expect(await within(dialog).findByText(copy.deleteInUse('2'))).toBeInTheDocument()
    expect(within(dialog).getByText('Support Bot')).toBeInTheDocument()
    expect(within(dialog).getByText('Research Agent')).toBeInTheDocument()
    await userEvent.click(within(dialog).getAllByRole('button', { name: copy.changeRouting })[0]!)
    await waitFor(() => expect(screen.queryByRole('alertdialog')).toBeNull())
    expect(await screen.findByRole('dialog', { name: /Change routing · / })).toBeInTheDocument()
  })

  it('deleting the default warns what it moves', async () => {
    renderApp('/router')
    await ready()
    await openMenu('anthropic-default')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.delete }))
    const dialog = await screen.findByRole('alertdialog')
    expect(dialog).toHaveTextContent(copy.affectsDeleteDefault('14'))
  })

  it('each router-legacy config shows its warning', async () => {
    configureMocks({ routerVariants: ['router-legacy'] })
    renderApp('/router')
    await ready()
    await waitFor(() => expect(configItem('cli-openrouter')).toHaveTextContent(copy.notInCatalog))
    expect(configItem('lost-key')).toHaveTextContent(copy.missingKey('DELETED_KEY'))
    expect(configItem('old-endpoint')).toHaveTextContent(copy.providerGone)
    expect(configItem('off-catalog')).toHaveTextContent(copy.notInCatalog)
  })

  it('a failed configs read shows the section error and the agents still render', async () => {
    server.use(
      http.get('/api/llm-configs', () => new HttpResponse('internal error', { status: 500 })),
    )
    renderApp('/router')
    await ready()
    const configs = screen.getByRole('heading', { name: copy.configsTitle }).closest('section')!
    expect(await within(configs).findByRole('button', { name: copy.retry })).toBeInTheDocument()
  })
})

describe('models', () => {
  const modelRows = () =>
    within(screen.getByRole('table', { name: copy.modelsTitle }))
      .getAllByRole('row')
      .slice(1)

  it('lists every provider\u2019s models in one table, cheapest input first, and narrows by provider', async () => {
    renderApp('/providers')
    await providersReady()
    await screen.findByRole('heading', { name: copy.modelsTitle })
    const prices = modelRows()
      .map((r) => /\$(\d+\.\d+)/.exec(r.textContent ?? '')?.[1])
      .filter(Boolean)
      .map(Number)
    expect(prices.length).toBeGreaterThan(2)
    expect(prices).toEqual([...prices].sort((x, y) => x - y))
    const all = modelRows().length
    const filter = screen.getByRole('tablist', { name: copy.modelsProviderFilter })
    await userEvent.click(within(filter).getByRole('tab', { name: /^OpenAI/ }))
    expect(modelRows().length).toBeLessThan(all)
    for (const row of modelRows()) expect(row).toHaveTextContent('OpenAI')
  })

  it('"Use in a config" opens a new config on that provider and model', async () => {
    const { router } = renderApp('/providers')
    await providersReady()
    await userEvent.type(
      await screen.findByRole('searchbox', { name: copy.modelsSearch }),
      'gpt-4o-mini',
    )
    await userEvent.click(
      await screen.findByRole('button', { name: `${copy.modelsUse}: gpt-4o-mini` }),
    )
    // The config is made on the LLM router page: the editor opens there.
    const sheet = await screen.findByRole('dialog', { name: copy.editorNew })
    expect(router.state.location.pathname).toBe('/router')
    expect(within(sheet).getByLabelText(copy.fieldProvider)).toHaveTextContent('OpenAI')
    expect(within(sheet).getByLabelText(copy.fieldModel)).toHaveValue('gpt-4o-mini')
    // The pick shows what it costs before it is saved.
    expect(sheet).toHaveTextContent(/\$\d+\.\d\d in \/ \$\d+\.\d\d out per 1M tokens/)
  })

  it('lists a model with no confirmed price, and marks one that can’t use tools', async () => {
    configureMocks({
      seed,
      now,
      loggedIn: true,
      superuser: null,
      routerVariants: ['router-price-gate'],
    })
    renderApp('/providers')
    await providersReady()
    // Every model a provider serves is listed, priced or not: the custom provider's has no price.
    const table = await screen.findByRole('table', { name: copy.modelsTitle })
    const row = within(table).getByText('custom-local').closest('tr')!
    expect(row).toHaveTextContent(copy.modelsNoPrice)
    expect(within(row).getByText(copy.modelsNoTools)).toBeInTheDocument()
    expect(
      within(row).getByRole('button', { name: `${copy.modelsUse}: custom-local` }),
    ).toBeEnabled()
  })
})

describe('providers', () => {
  it('lists what the platform includes, leaves out what the router can’t call, and shows the registry', async () => {
    const model = (name: string) => ({ model: name, pricing_available: true, is_voice: false })
    server.use(
      http.get('/api/llm-router/providers', () =>
        HttpResponse.json({
          data: [
            { provider: 'gemini', models: [model('gemini-2.0-flash')] },
            // A price row kept for spend reports (the MAF branch classifier), not a provider a config can use.
            { provider: 'typesafe', models: [model('jev-1.13.0')] },
          ],
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/providers')
    await providersReady()
    const providers = screen.getByRole('heading', { name: copy.providersTitle }).closest('section')!
    const included = await within(providers).findByRole('list', { name: copy.groups.builtIn })
    expect(within(included).getByText('Google Gemini')).toBeInTheDocument()
    expect(within(providers).queryByText(/typesafe/i)).toBeNull()
    expect(within(providers).getByText(copy.registryTitle)).toBeInTheDocument()
    expect(within(providers).getByText(copy.registryWayOut)).toBeInTheDocument()
  })

  it('explains a provider: models with no price, a speech model, a failed price update, a model without tools', async () => {
    const together = {
      id: '00000000-0000-4000-8000-0000000000aa',
      label: 'together',
      display_name: 'Together AI',
      base_url: 'https://api.together.xyz/v1',
      default_model: null,
      catalog_sync_enabled: true,
      api_key_set: true,
      last_sync_at: null,
      last_sync_status: null,
      last_sync_error: null,
      last_pricing_sync_at: new Date(now()).toISOString(),
      last_pricing_sync_status: 'failed',
      last_pricing_sync_error: 'price book unreachable',
      last_pricing_success_at: null,
      last_pricing_success_models: null,
      created_at: new Date(now()).toISOString(),
    }
    const entry = (model: string, supports_tools?: boolean) => ({
      model,
      input_price_per_1m: 1,
      output_price_per_1m: 2,
      pricing_available: true,
      is_voice: false,
      supports_tools,
    })
    server.use(
      http.get('/api/custom-providers', () =>
        HttpResponse.json({ data: [together], status_code: 200, message: 'ok' }),
      ),
      http.get('/api/llm-router/providers', () =>
        HttpResponse.json({
          data: [
            {
              provider: 'together',
              provider_id: together.id,
              display_name: 'Together AI',
              models: [
                entry('with-tools', true),
                entry('chat-only', false),
                { model: 'never-priced', pricing_available: false, is_voice: false },
                {
                  model: 'whisper-v3',
                  pricing_available: false,
                  is_voice: true,
                  unit_price: 0.0015,
                  price_unit: 'audio_minute',
                },
              ],
            },
          ],
          status_code: 200,
          message: 'ok',
        }),
      ),
    )
    renderApp('/providers')
    await providersReady()
    // A provider that needs the viewer starts open.
    const row = (await within(providers()).findByText('Together AI')).closest('li')!
    expect(row).toHaveTextContent(copy.needsAttention)
    // Everything the provider serves is listed; the two with no token price are counted and explained.
    expect(row).toHaveTextContent(copy.providerModels(4, 2))
    expect(row).toHaveTextContent(copy.unpricedModels(2))
    expect(row).toHaveTextContent(copy.unpricedWhy)
    const speech = within(row).getByText('whisper-v3').closest('tr')!
    expect(speech).toHaveTextContent(copy.voice)
    expect(speech).toHaveTextContent(`$0.0015 / ${copy.priceUnit.audio_minute}`)
    expect(within(row).getByText('never-priced').closest('tr')).toHaveTextContent(copy.noPrice)
    expect(row).toHaveTextContent(copy.prices.failedNone('price book unreachable'))
    expect(within(row).getAllByText(copy.noTools)).toHaveLength(1)
  })

  it('a preset fills the name and the base URL the server recognises', async () => {
    renderApp('/providers')
    await providersReady()
    await userEvent.click(screen.getByRole('button', { name: copy.addCustom }))
    await userEvent.click(await screen.findByRole('combobox', { name: copy.cpPresets }))
    await userEvent.click(await screen.findByRole('option', { name: /^Fireworks/ }))
    expect(screen.getByLabelText(copy.cpBaseUrl)).toHaveValue(
      'https://api.fireworks.ai/inference/v1',
    )
    expect(screen.getByLabelText(copy.cpName)).toHaveValue('Fireworks')
    // A preset's name and address fold into a summary until asked for.
    expect(screen.getByLabelText(copy.cpName)).not.toBeVisible()
    expect(screen.getByText(copy.cpFilled)).toBeVisible()
    await userEvent.click(screen.getByRole('button', { name: copy.cpChangeFilled }))
    expect(screen.getByLabelText(copy.cpName)).toBeVisible()
    // Other is the blank form: it clears what the preset filled.
    await userEvent.click(screen.getByRole('combobox', { name: copy.cpPresets }))
    await userEvent.click(
      await screen.findByRole('option', { name: new RegExp(`^${copy.cpPresetOther}`) }),
    )
    expect(screen.getByLabelText(copy.cpBaseUrl)).toHaveValue('')
    expect(screen.getByLabelText(copy.cpName)).toHaveValue('')
  })

  it('groups providers, and offers a config for one of yours that nothing uses', async () => {
    renderApp('/providers')
    await providersReady()
    const list = await screen.findByRole('region', { name: copy.providersTitle })
    expect(await within(list).findByText(copy.groups.builtIn)).toBeInTheDocument()
    // The seeded custom provider is the viewer's own, and no seeded config names it... or one does.
    const state = routerMockState()
    const mine = state.custom.find((c) => !c.deleted)!
    const used = state.configs.some((c) => !c.deleted && c.provider === mine.label)
    const row = within(list).getByText(mine.display_name).closest('li')!
    // One line until opened, unless it needs the viewer.
    const toggle = row.querySelector<HTMLElement>('button[aria-expanded]')!
    if (toggle.getAttribute('aria-expanded') !== 'true') await userEvent.click(toggle)
    expect(row).toHaveTextContent(new URL(mine.base_url).host)
    if (used) {
      expect(within(row).queryByRole('button', { name: copy.cpReadyUse })).toBeNull()
      return
    }
    await userEvent.click(within(row).getByRole('button', { name: copy.cpReadyUse }))
    const editor = await screen.findByRole('dialog', { name: copy.editorNew })
    expect(within(editor).getByLabelText(copy.fieldProvider)).toHaveTextContent(mine.display_name)
  })

  it('with no added provider, says so where Yours would be and offers to add the first', async () => {
    configureMocks({ routerVariants: ['router-no-custom'] })
    renderApp('/providers')
    await providersReady()
    expect(await within(providers()).findByText(copy.noProvidersTitle)).toBeInTheDocument()
    // Only the built-in providers are listed, and no group of anyone's own.
    expect(within(providers()).getByRole('list', { name: copy.groups.builtIn })).toBeInTheDocument()
    expect(within(providers()).queryByRole('list', { name: copy.groups.shared })).toBeNull()
    await userEvent.click(within(providers()).getByRole('button', { name: copy.noProvidersAdd }))
    expect(await screen.findByRole('dialog', { name: copy.cpNew })).toBeInTheDocument()
  })

  it('the browser’s mock starts with no added provider, and one added there is then listed', async () => {
    configureMocks({ routerFirstRun: true })
    renderApp('/providers')
    await providersReady()
    expect(await within(providers()).findByText(copy.noProvidersTitle)).toBeInTheDocument()
    await userEvent.click(within(providers()).getByRole('button', { name: copy.noProvidersAdd }))
    const sheet = await screen.findByRole('dialog', { name: copy.cpNew })
    await userEvent.type(within(sheet).getByLabelText(copy.cpName), 'Team vLLM')
    await userEvent.type(within(sheet).getByLabelText(copy.cpBaseUrl), 'https://llm.example.com/v1')
    await userEvent.type(within(sheet).getByLabelText(copy.cpKey), 'sk-test-0123456789abcdef')
    await userEvent.click(within(sheet).getByRole('button', { name: copy.save }))
    await userEvent.click(await within(sheet).findByRole('button', { name: copy.done }))
    // It is the viewer's own now, and the first-run note is gone.
    const mine = await within(providers()).findByRole('list', { name: copy.groups.yours })
    expect(within(mine).getByText('Team vLLM')).toBeInTheDocument()
    expect(within(providers()).queryByText(copy.noProvidersTitle)).toBeNull()
  })

  it('from that start, a variant about the seed’s added provider brings it back', async () => {
    configureMocks({ routerFirstRun: true, routerVariants: ['router-custom'] })
    renderApp('/providers')
    await providersReady()
    expect(await within(providers()).findByText('Custom')).toBeInTheDocument()
    expect(within(providers()).queryByText(copy.noProvidersTitle)).toBeNull()
  })

  it('with an added provider to show, there is no such note', async () => {
    renderApp('/providers')
    await providersReady()
    await within(providers()).findByRole('list', { name: copy.groups.builtIn })
    expect(within(providers()).queryByText(copy.noProvidersTitle)).toBeNull()
  })

  it('a failed catalog read shows its error without breaking the page', async () => {
    configureMocks({ routerVariants: ['router-catalog-fail'] })
    renderApp('/providers')
    await providersReady()
    expect(await within(providers()).findByText(copy.catalogFailed)).toBeInTheDocument()
  })
})

describe('never', () => {
  it('reads a secret by name', async () => {
    const calls = recordRequests()
    renderApp('/router')
    await ready()
    await openMenu('anthropic-default')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.edit }))
    await screen.findByRole('dialog', { name: copy.editorEdit('anthropic-default') })
    expect(calls.urls.filter((u) => /^\/api\/secrets\/.+/.test(u.pathname))).toEqual([])
    calls.stop()
  })
})

describe('axe', () => {
  const check = async () => {
    const result = await axe.run(document.body, {
      rules: { 'color-contrast': { enabled: false }, region: { enabled: false } },
    })
    expect(
      result.violations.map((v) => `${v.id}: ${v.nodes.map((n) => n.target.join(' ')).join(', ')}`),
    ).toEqual([])
  }
  it('the page', async () => {
    renderApp('/router')
    await ready()
    await check()
  })
  it('the routing sheet and the delete dialog', async () => {
    renderApp('/router?source=attached')
    await ready()
    await userEvent.click(
      screen.getByRole('button', { name: `${copy.changeRouting}: Research Agent` }),
    )
    await screen.findByRole('radio', { name: copy.useMyDefault })
    await check()
    await userEvent.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.delete }))
    await screen.findByRole('alertdialog')
    await check()
  })
  it('the Model providers page and its add-a-provider sheet', async () => {
    renderApp('/providers')
    await providersReady()
    await check()
    await userEvent.click(screen.getByRole('button', { name: copy.addCustom }))
    await screen.findByRole('dialog', { name: copy.cpNew })
    await check()
  })
  it('the config editor', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(screen.getByRole('button', { name: copy.newConfig }))
    await screen.findByRole('dialog', { name: copy.editorNew })
    await check()
  })
})

describe('review fixes', () => {
  it('a 409 count that differs from the listed agents re-reads their routing', async () => {
    configureMocks({ routerVariants: ['router-409'] })
    const calls = recordRequests()
    renderApp('/router')
    await ready()
    const before = calls.urls.filter((u) => u.pathname.endsWith('/llm-config')).length
    await openMenu('research-tiers')
    await userEvent.click(await screen.findByRole('menuitem', { name: copy.delete }))
    const dialog = await screen.findByRole('alertdialog')
    await userEvent.click(within(dialog).getByRole('button', { name: copy.delete }))
    expect(await within(dialog).findByText(copy.deleteInUse('3'))).toBeInTheDocument()
    await waitFor(() =>
      expect(calls.urls.filter((u) => u.pathname.endsWith('/llm-config')).length).toBeGreaterThan(
        before,
      ),
    )
    calls.stop()
  })

  it('agent rows link their config to its row in Your configs', async () => {
    renderApp('/router')
    await ready()
    await userEvent.click(
      within(rowFor('Code Reviewer')).getByRole('button', { name: 'fast-openai' }),
    )
    await waitFor(() => expect(configItem('fast-openai')).toHaveFocus())
  })

  it('an empty or failed model registry says so', async () => {
    server.use(
      http.get('/api/model-registry', () =>
        HttpResponse.json({ data: [], status_code: 200, message: 'ok' }),
      ),
    )
    renderApp('/providers')
    await providersReady()
    await userEvent.click(
      await screen.findByRole('button', { name: new RegExp(copy.registryTitle) }),
    )
    expect(await screen.findByText(copy.registryEmpty)).toBeInTheDocument()
  })

  it('a default changed in another tab re-reads the rows that use it', async () => {
    const calls = recordRequests()
    const { queryClient } = renderApp('/router')
    await ready()
    const before = calls.urls.filter((u) => u.pathname.endsWith('/llm-config')).length
    const s = routerMockState()
    for (const c of s.configs) c.is_default = c.id === configId(2)
    s.configs.find((c) => c.id === configId(2))!.updated_at = new Date(now() + 60_000).toISOString()
    s.configs.find((c) => c.id === configId(1))!.updated_at = new Date(now() + 60_000).toISOString()
    await queryClient.refetchQueries({ queryKey: ['router', 'configs'] })
    await waitFor(() => expect(stripText()).toContain('on your default (openai, your key)'))
    expect(calls.urls.filter((u) => u.pathname.endsWith('/llm-config')).length).toBeGreaterThan(
      before,
    )
    calls.stop()
  })
})

// Regression: ISSUE-002 (/qa 2026-09-28, .gstack/qa-reports/qa-report-localhost-2026-09-28.md): a default count
// with no default config.
describe('How routing works', () => {
  it('with no default config, it does not count agents on it', async () => {
    configureMocks({ routerVariants: ['router-empty'] })
    renderApp('/router')
    await screen.findByRole('table', { name: copy.agentsTitle })
    await waitFor(() => expect(screen.queryAllByText(copy.readingRouting)).toHaveLength(0))
    const how = await screen.findByRole('region', { name: copy.howTitle })
    expect(how).toHaveTextContent(copy.howSteps[0]!.title)
    expect(how).not.toHaveTextContent(/of your 19 agents use your default/)
  })
})

describe('the custom-provider sheet from a link (?custom=)', () => {
  const theirs = {
    id: '00000000-0000-4000-8000-0000000000bb',
    label: 'acme',
    display_name: 'Acme LLM',
    base_url: 'https://llm.acme.test/v1',
    default_model: null,
    catalog_sync_enabled: false,
    api_key_set: true,
    last_sync_at: null,
    last_sync_status: null,
    created_by: '00000000-0000-4000-8000-00000000beef',
    created_at: new Date(now()).toISOString(),
  }
  const serveTheirs = () =>
    server.use(
      http.get('/api/custom-providers', () =>
        HttpResponse.json({ data: [theirs], status_code: 200, message: 'ok' }),
      ),
    )

  it('?custom=new opens Add a provider, and closing it drops the param', async () => {
    const { router } = renderApp('/providers?custom=new')
    expect(await screen.findByRole('dialog', { name: copy.cpNew })).toBeInTheDocument()
    await userEvent.keyboard('{Escape}')
    await waitFor(() => expect(screen.queryByRole('dialog')).toBeNull())
    expect(router.state.location.search).not.toHaveProperty('custom')
  })

  it('?custom=<id> opens that provider for a superuser', async () => {
    serveTheirs()
    renderApp(`/providers?custom=${theirs.id}`)
    expect(await screen.findByRole('dialog', { name: copy.cpEdit('Acme LLM') })).toBeInTheDocument()
  })

  it("?custom=<id> doesn't open someone else's provider for a member", async () => {
    configureMocks({ superuser: false })
    serveTheirs()
    renderApp(`/providers?custom=${theirs.id}`)
    await providersReady()
    expect(await within(providers()).findByText('Acme LLM')).toBeInTheDocument()
    expect(screen.queryByRole('dialog')).toBeNull()
  })
})
